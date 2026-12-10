use chrono::{DateTime, Utc};
use ratatui::style::Color;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use crate::ipc::WorktreeView;
use crate::ui::grid::{is_automation, ListRow};
use crate::worktree::{PrStatus, WorktreeStatus};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Group {
    Review,
    CiFailing,
    Waiting,
}

const GROUPS: [Group; 3] = [Group::Review, Group::CiFailing, Group::Waiting];

impl Group {
    pub fn label(self) -> &'static str {
        match self {
            Group::Review => "Review",
            Group::CiFailing => "CI failing",
            Group::Waiting => "Waiting for input",
        }
    }

    pub fn color(self) -> Color {
        match self {
            Group::Review => Color::Magenta,
            Group::CiFailing => Color::Red,
            Group::Waiting => Color::LightMagenta,
        }
    }

    fn empty(self) -> &'static str {
        match self {
            Group::Review => "nothing to review",
            Group::CiFailing => "no failing CI",
            Group::Waiting => "no session waiting",
        }
    }

    fn holds(self, wt: &WorktreeView, attention: &HashSet<PathBuf>) -> bool {
        if wt.status == WorktreeStatus::Running {
            return false;
        }
        match self {
            Group::Review => wt.status == WorktreeStatus::NeedsReview || unresolved(wt) > 0,
            Group::CiFailing => {
                wt.status == WorktreeStatus::CIFailing || wt.pr_status == PrStatus::ChecksFailing
            }
            Group::Waiting => attention.contains(&wt.path),
        }
    }
}

fn unresolved(wt: &WorktreeView) -> u64 {
    wt.unresolved_comments.unwrap_or(0)
}

pub fn why(wt: &WorktreeView, group: Group) -> String {
    match group {
        Group::Review => {
            let mut parts = Vec::new();
            if wt.status == WorktreeStatus::NeedsReview {
                parts.push(if is_automation(&wt.path) {
                    "automation finished".to_string()
                } else {
                    "agent finished".to_string()
                });
            }
            if unresolved(wt) > 0 {
                parts.push(format!("!{} unresolved", unresolved(wt)));
            }
            parts.join(" · ")
        }
        Group::CiFailing => match wt.pr_number {
            Some(n) => format!("checks failing on #{n}"),
            None => "checks failing".to_string(),
        },
        Group::Waiting => "terminal rang the bell".to_string(),
    }
}

type Fingerprint = (WorktreeStatus, PrStatus, Option<u64>, DateTime<Utc>);

pub type Dismissed = HashMap<(PathBuf, Group), Fingerprint>;

fn fingerprint(wt: &WorktreeView) -> Fingerprint {
    (
        wt.status.clone(),
        wt.pr_status,
        wt.unresolved_comments,
        wt.updated_at,
    )
}

fn candidates(worktrees: &[WorktreeView], attention: &HashSet<PathBuf>) -> Vec<(usize, Group)> {
    let mut items = Vec::new();
    for group in GROUPS {
        let mut members: Vec<usize> = (0..worktrees.len())
            .filter(|&i| group.holds(&worktrees[i], attention))
            .collect();
        members.sort_by_key(|&i| std::cmp::Reverse(worktrees[i].updated_at));
        items.extend(members.into_iter().map(|i| (i, group)));
    }
    items
}

fn is_dismissed(dismissed: &Dismissed, wt: &WorktreeView, group: Group) -> bool {
    dismissed.get(&(wt.path.clone(), group)) == Some(&fingerprint(wt))
}

pub fn items(
    worktrees: &[WorktreeView],
    attention: &HashSet<PathBuf>,
    dismissed: &Dismissed,
) -> Vec<(usize, Group)> {
    candidates(worktrees, attention)
        .into_iter()
        .filter(|&(i, group)| !is_dismissed(dismissed, &worktrees[i], group))
        .collect()
}

pub fn dismiss(dismissed: &mut Dismissed, wt: &WorktreeView, group: Group) {
    dismissed.insert((wt.path.clone(), group), fingerprint(wt));
}

/// DISCLAIMER: a dismissal only lasts while its item is unchanged; once the
/// worktree changes or leaves the group it is forgotten, so the same reason
/// coming back (e.g. a second bell) shows again.
pub fn prune(dismissed: &mut Dismissed, worktrees: &[WorktreeView], attention: &HashSet<PathBuf>) {
    let live: HashSet<(PathBuf, Group)> = candidates(worktrees, attention)
        .into_iter()
        .filter(|&(i, group)| is_dismissed(dismissed, &worktrees[i], group))
        .map(|(i, group)| (worktrees[i].path.clone(), group))
        .collect();
    dismissed.retain(|key, _| live.contains(key));
}

pub fn rows(items: &[(usize, Group)]) -> Vec<ListRow> {
    let mut rows = Vec::new();
    for group in GROUPS {
        let members: Vec<usize> = items
            .iter()
            .filter(|(_, g)| *g == group)
            .map(|(i, _)| *i)
            .collect();
        rows.push(ListRow::Group {
            group,
            count: members.len(),
        });
        if members.is_empty() {
            rows.push(ListRow::Empty(group.empty()));
        }
        rows.extend(
            members
                .into_iter()
                .map(|idx| ListRow::NeedsYou { idx, group }),
        );
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::grid::tests::wv;

    fn sample() -> Vec<WorktreeView> {
        let t0 = Utc::now();
        let at = |mins: i64, wt: WorktreeView| WorktreeView {
            updated_at: t0 - chrono::Duration::minutes(mins),
            ..wt
        };
        vec![
            at(1, wv("p", "idle")),
            at(
                5,
                WorktreeView {
                    status: WorktreeStatus::NeedsReview,
                    ..wv("p", "older review")
                },
            ),
            at(
                2,
                WorktreeView {
                    unresolved_comments: Some(3),
                    pr_number: Some(9),
                    pr_status: PrStatus::ChecksFailing,
                    ..wv("p", "comments and red CI")
                },
            ),
            at(
                0,
                WorktreeView {
                    status: WorktreeStatus::Running,
                    unresolved_comments: Some(1),
                    ..wv("p", "being handled")
                },
            ),
            at(
                3,
                WorktreeView {
                    status: WorktreeStatus::NeedsReview,
                    path: PathBuf::from("/wt/p/auto-scout-1a2b3c4d-0000-4000-8000-000000000000"),
                    ..wv("p", "Mon 09:00 scout")
                },
            ),
        ]
    }

    #[test]
    fn items_are_grouped_newest_first_and_skip_running_worktrees() {
        let wts = sample();
        let attention = HashSet::from([wts[0].path.clone()]);
        let got = items(&wts, &attention, &Dismissed::new());
        assert_eq!(
            got,
            [
                (2, Group::Review),
                (4, Group::Review),
                (1, Group::Review),
                (2, Group::CiFailing),
                (0, Group::Waiting),
            ]
        );
        assert_eq!(why(&wts[2], Group::Review), "!3 unresolved");
        assert_eq!(why(&wts[4], Group::Review), "automation finished");
        assert_eq!(why(&wts[1], Group::Review), "agent finished");
        assert_eq!(why(&wts[2], Group::CiFailing), "checks failing on #9");
    }

    #[test]
    fn rows_have_a_header_per_group_and_a_line_for_empty_groups() {
        let rows = rows(&[(3, Group::CiFailing)]);
        assert_eq!(
            rows,
            [
                ListRow::Group {
                    group: Group::Review,
                    count: 0
                },
                ListRow::Empty("nothing to review"),
                ListRow::Group {
                    group: Group::CiFailing,
                    count: 1
                },
                ListRow::NeedsYou {
                    idx: 3,
                    group: Group::CiFailing
                },
                ListRow::Group {
                    group: Group::Waiting,
                    count: 0
                },
                ListRow::Empty("no session waiting"),
            ]
        );
    }

    #[test]
    fn dismissed_items_stay_hidden_until_the_worktree_changes() {
        let mut wts = sample();
        let none = HashSet::new();
        let mut dismissed = Dismissed::new();
        dismiss(&mut dismissed, &wts[2], Group::Review);
        let got = items(&wts, &none, &dismissed);
        assert!(!got.contains(&(2, Group::Review)));
        assert!(got.contains(&(2, Group::CiFailing)), "only that group");

        prune(&mut dismissed, &wts, &none);
        assert_eq!(dismissed.len(), 1, "still unchanged, still dismissed");

        wts[2].unresolved_comments = Some(4);
        assert!(items(&wts, &none, &dismissed).contains(&(2, Group::Review)));
        prune(&mut dismissed, &wts, &none);
        assert!(dismissed.is_empty(), "a changed item forgets its dismissal");
    }

    #[test]
    fn a_new_bell_after_a_dismissed_one_shows_again() {
        let wts = sample();
        let rung = HashSet::from([wts[0].path.clone()]);
        let mut dismissed = Dismissed::new();
        dismiss(&mut dismissed, &wts[0], Group::Waiting);
        assert!(!items(&wts, &rung, &dismissed).contains(&(0, Group::Waiting)));
        prune(&mut dismissed, &wts, &HashSet::new());
        assert!(items(&wts, &rung, &dismissed).contains(&(0, Group::Waiting)));
    }
}
