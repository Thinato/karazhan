use std::path::Path;

use crate::ipc::WorktreeView;

pub const NOT_INSIDE: &str = "not running inside karazhan (KARAZHAN_WORKTREE is not set and the current directory is in no known worktree)";

pub fn folder(view: &WorktreeView) -> String {
    view.path
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// DISCLAIMER: unlike `ui::grid::short_id`, a folder with no uuid tail has no
/// short id, so `karazhan` never matches a root checkout named `karazhan-checkout`.
fn short_id(folder: &str) -> Option<&str> {
    let tail = folder.get(folder.len().checked_sub(36)?..)?;
    uuid::Uuid::parse_str(tail).ok()?;
    tail.get(..8)
}

pub fn resolve<'a>(
    query: &str,
    worktrees: &'a [WorktreeView],
    self_path: Option<&Path>,
) -> Result<&'a WorktreeView, String> {
    if query == "self" {
        let Some(me) = self_path else {
            return Err(NOT_INSIDE.into());
        };
        return worktrees.iter().find(|v| v.path == me).ok_or_else(|| {
            format!(
                "the daemon does not know this session's worktree {}",
                me.display()
            )
        });
    }
    let as_path = Path::new(query);
    if let Some(v) = worktrees.iter().find(|v| v.path == as_path) {
        return Ok(v);
    }
    if let Ok(canonical) = as_path.canonicalize() {
        if let Some(v) = worktrees.iter().find(|v| v.path == canonical) {
            return Ok(v);
        }
    }
    let matches: Vec<&WorktreeView> = worktrees
        .iter()
        .filter(|v| {
            let f = folder(v);
            f == query || short_id(&f) == Some(query) || v.name == query
        })
        .collect();
    match matches.as_slice() {
        [] => Err(format!(
            "no worktree matches `{query}` (use a path, folder, short id or exact name)"
        )),
        [one] => Ok(one),
        many => {
            let list: Vec<String> = many
                .iter()
                .map(|v| format!("- {} [{}] {}", v.name, v.project, v.path.display()))
                .collect();
            Err(format!(
                "`{query}` matches {} worktrees; pass a path instead:\n{}",
                many.len(),
                list.join("\n")
            ))
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::worktree::model::PrStatus;
    use crate::worktree::WorktreeStatus;
    use std::path::PathBuf;

    pub(crate) fn view(path: &str, project: &str, name: &str) -> WorktreeView {
        let now = chrono::Utc::now();
        WorktreeView {
            path: PathBuf::from(path),
            project: project.into(),
            name: name.into(),
            branch: String::new(),
            prompt_slug: None,
            pr_number: None,
            pr_url: None,
            pr_title: None,
            auto_continue_on_merge: false,
            status: WorktreeStatus::Idle,
            pr_status: PrStatus::NoPr,
            unresolved_comments: None,
            last_summary: None,
            activity: None,
            turns: 0,
            tokens: 0,
            run_started_at: None,
            session_id: None,
            created_at: now,
            updated_at: now,
            parent: None,
        }
    }

    const A: &str = "1a2b3c4d-0000-4000-8000-000000000000";
    const B: &str = "1a2b3c4d-1111-4000-8000-000000000000";

    fn fixture() -> Vec<WorktreeView> {
        vec![
            view("/repo/core", "core", "Unnamed"),
            view(&format!("/wt/core/kara-{A}"), "core", "Fix login"),
            view(
                "/wt/core/auto-scout-9f9f9f9f-0000-4000-8000-000000000000",
                "core",
                "Unnamed",
            ),
            view(&format!("/wt/web/{B}"), "web", "Fix login"),
        ]
    }

    #[test]
    fn resolves_by_path_folder_short_id_and_name() {
        let wts = fixture();
        let path = format!("/wt/core/kara-{A}");
        assert_eq!(
            resolve(&path, &wts, None).unwrap().path,
            PathBuf::from(&path)
        );
        assert_eq!(
            resolve(&format!("kara-{A}"), &wts, None).unwrap().path,
            PathBuf::from(&path)
        );
        assert_eq!(resolve("9f9f9f9f", &wts, None).unwrap().project, "core");
        assert_eq!(
            resolve("core", &wts, None).unwrap().path,
            PathBuf::from("/repo/core")
        );
        assert!(resolve("nope", &wts, None)
            .unwrap_err()
            .contains("no worktree matches"));
    }

    #[test]
    fn ambiguous_matches_list_every_candidate() {
        let wts = fixture();
        let err = resolve("Fix login", &wts, None).unwrap_err();
        assert!(err.contains("matches 2 worktrees"), "{err}");
        assert!(
            err.contains(&format!("kara-{A}")) && err.contains(B),
            "{err}"
        );
        let err = resolve("1a2b3c4d", &wts, None).unwrap_err();
        assert!(err.contains("matches 2 worktrees"), "{err}");
        assert!(resolve("Unnamed", &wts, None).is_err());
    }

    #[test]
    fn root_checkout_has_no_short_id() {
        let wts = vec![view("/repo/karazhan-checkout", "k", "Unnamed")];
        assert!(resolve("karazhan", &wts, None).is_err());
    }

    #[test]
    fn self_uses_the_session_worktree() {
        let wts = fixture();
        let me = PathBuf::from(format!("/wt/web/{B}"));
        assert_eq!(resolve("self", &wts, Some(&me)).unwrap().project, "web");
        assert!(resolve("self", &wts, None)
            .unwrap_err()
            .contains("not running inside karazhan"));
        let gone = PathBuf::from("/wt/gone");
        assert!(resolve("self", &wts, Some(&gone))
            .unwrap_err()
            .contains("does not know"));
    }
}
