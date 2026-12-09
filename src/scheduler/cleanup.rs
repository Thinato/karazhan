//! Removal of finished worktrees that automations started.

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
    let mut expired_paths = Vec::new();
    for root in roots {
        let Ok(st) = state::load(&root) else {
            continue;
        };
        for wt in st.worktrees {
            let automation = wt
                .automation
                .as_ref()
                .and_then(|name| shared.automations.iter().find(|a| &a.name == name));
            if automation.is_some_and(|a| expired(&wt, a.keep_for, now)) {
                expired_paths.push((wt.automation.clone().unwrap_or_default(), wt.path));
            }
        }
    }
    for (name, path) in expired_paths {
        tracing::info!(automation = %name, worktree = %path.display(), "automations: removing finished worktree");
        daemon::remove_worktree(shared, &path, true).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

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
