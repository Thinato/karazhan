//! Removal of finished worktrees that automations started.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use chrono::{DateTime, TimeDelta, Utc};

use crate::daemon::{self, Shared};
use crate::worktree::model::{PrStatus, Worktree, WorktreeStatus};
use crate::worktree::state;

/// Whether an automation's worktree is finished and has gone `keep_for`
/// without activity: its agent isn't mid-turn (an interactive agent waiting
/// after its turn is `needs_review`, which counts as finished), its PR is
/// absent, merged or closed (a status the watcher hasn't fetched yet counts as
/// open), and nothing has changed its status, name or PR number for longer
/// than `keep_for`.
pub fn expired(wt: &Worktree, keep_for: TimeDelta, now: DateTime<Utc>) -> bool {
    let agent_done = !matches!(
        wt.status,
        WorktreeStatus::Running | WorktreeStatus::Deleting
    );
    let no_open_pr = matches!(
        wt.pr_status,
        PrStatus::NoPr | PrStatus::Merged | PrStatus::Closed
    );
    agent_done && no_open_pr && now.signed_duration_since(wt.updated_at) > keep_for
}

/// Remove every expired worktree started by a configured automation, through
/// the same path as the TUI's delete (which also ends its terminal sessions).
pub async fn sweep(shared: &Arc<Shared>, now: DateTime<Utc>) {
    let roots: Vec<_> = {
        let projects = shared.projects.lock().await;
        projects.iter().map(|p| p.root.clone()).collect()
    };
    let rules = super::rules(shared);
    let mut expired_paths = Vec::new();
    for root in roots {
        let Ok(st) = state::load(&root) else {
            continue;
        };
        for wt in st.worktrees {
            let automation = wt
                .automation
                .as_ref()
                .and_then(|name| rules.iter().find(|a| &a.name == name));
            if automation.is_some_and(|a| expired(&wt, a.keep_for, now)) {
                let merged = wt.pr_status == PrStatus::Merged;
                let name = wt.automation.unwrap_or_default();
                expired_paths.push((name, wt.path, merged));
            }
        }
    }
    for (name, path, merged) in expired_paths {
        let check = path.clone();
        let unsaved = tokio::task::spawn_blocking(move || unsaved_work(&check, merged))
            .await
            .unwrap_or_else(|e| Some(format!("check failed: {e}")));
        if let Some(why) = unsaved {
            tracing::warn!(automation = %name, worktree = %path.display(), "automations: keeping expired worktree: {why}");
            continue;
        }
        tracing::info!(automation = %name, worktree = %path.display(), "automations: removing finished worktree");
        daemon::remove_worktree(shared, &path, true).await;
    }
}

/// Why the worktree at `path` must not be deleted: uncommitted or untracked
/// changes (ignored files don't count), or a `HEAD` with commits on no remote.
/// A git failure is a reason too.  `None` means nothing would be lost.
///
/// With `pr_merged`, commits on no remote are allowed: a squash merge lands
/// the work under a new commit and deletes the branch, so the originals are
/// on no remote even though nothing is lost.
pub(crate) fn unsaved_work(path: &Path, pr_merged: bool) -> Option<String> {
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(path)
            .args(args)
            .output()
            .map_err(|e| format!("cannot run git: {e}"))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(format!(
                "`git {}` failed: {}",
                args.join(" "),
                stderr.trim()
            ));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    };
    match git(&["status", "--porcelain"]) {
        Err(why) => return Some(why),
        Ok(out) if !out.trim().is_empty() => {
            return Some("uncommitted or untracked changes".to_string())
        }
        Ok(_) => {}
    }
    if pr_merged {
        return None;
    }
    match git(&["rev-list", "--count", "HEAD", "--not", "--remotes"]) {
        Err(why) => Some(why),
        Ok(out) => match out.trim().parse::<u64>() {
            Ok(0) => None,
            Ok(n) => Some(format!("{n} commit(s) not on any remote")),
            Err(_) => Some(format!("unexpected `git rev-list` output: {}", out.trim())),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    /// A repo with one commit pushed to a bare `origin`, both in `dir`.
    fn pushed_repo(dir: &Path) -> PathBuf {
        let origin = dir.join("origin.git");
        let repo = dir.join("repo");
        git(dir, &["init", "-q", "--bare", origin.to_str().unwrap()]);
        git(dir, &["init", "-q", repo.to_str().unwrap()]);
        git(&repo, &["config", "user.email", "test@karazhan.test"]);
        git(&repo, &["config", "user.name", "Karazhan Test"]);
        std::fs::write(repo.join(".gitignore"), "node_modules/\n").unwrap();
        git(&repo, &["add", ".gitignore"]);
        git(&repo, &["commit", "-q", "-m", "initial"]);
        git(
            &repo,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        git(&repo, &["push", "-q", "origin", "HEAD"]);
        repo
    }

    #[test]
    fn clean_and_pushed_has_nothing_unsaved() {
        let dir = tempfile::tempdir().unwrap();
        let repo = pushed_repo(dir.path());
        std::fs::create_dir(repo.join("node_modules")).unwrap();
        std::fs::write(repo.join("node_modules").join("big.js"), "x").unwrap();
        assert_eq!(
            unsaved_work(&repo, false),
            None,
            "ignored files don't count"
        );
        git(&repo, &["checkout", "-q", "--detach"]);
        assert_eq!(
            unsaved_work(&repo, false),
            None,
            "a detached HEAD on a pushed commit"
        );
    }

    #[test]
    fn dirty_worktree_is_unsaved() {
        let dir = tempfile::tempdir().unwrap();
        let repo = pushed_repo(dir.path());
        std::fs::write(repo.join("notes.txt"), "draft").unwrap();
        assert_eq!(
            unsaved_work(&repo, false).as_deref(),
            Some("uncommitted or untracked changes")
        );
        git(&repo, &["add", "notes.txt"]);
        assert!(
            unsaved_work(&repo, false).is_some(),
            "staged but not committed"
        );
    }

    #[test]
    fn unpushed_commit_is_unsaved() {
        let dir = tempfile::tempdir().unwrap();
        let repo = pushed_repo(dir.path());
        git(&repo, &["checkout", "-q", "--detach"]);
        git(
            &repo,
            &["commit", "-q", "--allow-empty", "-m", "local work"],
        );
        assert_eq!(
            unsaved_work(&repo, false).as_deref(),
            Some("1 commit(s) not on any remote")
        );
    }

    #[test]
    fn merged_pr_allows_commits_on_no_remote_but_not_changes() {
        let dir = tempfile::tempdir().unwrap();
        let repo = pushed_repo(dir.path());
        git(&repo, &["checkout", "-q", "--detach"]);
        git(
            &repo,
            &["commit", "-q", "--allow-empty", "-m", "squash-merged work"],
        );
        assert_eq!(unsaved_work(&repo, true), None);
        assert!(
            unsaved_work(&repo, false).is_some(),
            "a closed, unmerged PR still keeps them"
        );
        std::fs::write(repo.join("notes.txt"), "draft").unwrap();
        assert_eq!(
            unsaved_work(&repo, true).as_deref(),
            Some("uncommitted or untracked changes")
        );
    }

    #[test]
    fn git_failure_counts_as_unsaved() {
        let dir = tempfile::tempdir().unwrap();
        assert!(unsaved_work(&dir.path().join("missing"), true).is_some());
    }

    fn wt(status: WorktreeStatus, pr_status: PrStatus, idle_days: i64) -> Worktree {
        let now = Utc::now();
        Worktree {
            status,
            pr_status,
            updated_at: now - TimeDelta::days(idle_days),
            automation: Some("scout".to_string()),
            ..Worktree::from_git(PathBuf::from("/wt"), "HEAD".to_string())
        }
    }

    #[test]
    fn finished_means_not_running_and_no_open_pr() {
        let now = Utc::now();
        let keep = TimeDelta::days(3);
        for status in [
            WorktreeStatus::Idle,
            WorktreeStatus::NeedsReview,
            WorktreeStatus::CIFailing,
            WorktreeStatus::PRMerged,
            WorktreeStatus::Error,
        ] {
            assert!(
                expired(&wt(status.clone(), PrStatus::NoPr, 4), keep, now),
                "{status:?}"
            );
        }
        for status in [WorktreeStatus::Running, WorktreeStatus::Deleting] {
            assert!(
                !expired(&wt(status.clone(), PrStatus::NoPr, 4), keep, now),
                "{status:?}"
            );
        }
        for pr in [PrStatus::Merged, PrStatus::Closed] {
            assert!(
                expired(&wt(WorktreeStatus::Idle, pr, 4), keep, now),
                "{pr:?}"
            );
        }
        for pr in [
            PrStatus::Loading,
            PrStatus::Draft,
            PrStatus::Open,
            PrStatus::ChecksRunning,
            PrStatus::ChecksFailing,
            PrStatus::ChecksPassing,
            PrStatus::Approved,
        ] {
            assert!(
                !expired(&wt(WorktreeStatus::Idle, pr, 30), keep, now),
                "{pr:?}"
            );
        }
    }

    #[test]
    fn keep_days_counts_from_last_activity() {
        let now = Utc::now();
        let keep = TimeDelta::days(3);
        let mut w = wt(WorktreeStatus::NeedsReview, PrStatus::NoPr, 0);
        w.updated_at = now - TimeDelta::days(3);
        assert!(!expired(&w, keep, now), "exactly keep_days is kept");
        w.updated_at = now - TimeDelta::days(3) - TimeDelta::seconds(1);
        assert!(expired(&w, keep, now));
        w.created_at = now - TimeDelta::days(30);
        w.updated_at = now - TimeDelta::days(1);
        assert!(
            !expired(&w, keep, now),
            "an old worktree used yesterday is kept"
        );
    }
}
