use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};

use crate::ui::grid::Filter;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Worktrees,
    Running,
    NeedsYou,
    CiFailing,
    Automations,
    Library,
}

const ORDER: [Tab; 6] = [
    Tab::Worktrees,
    Tab::Running,
    Tab::NeedsYou,
    Tab::CiFailing,
    Tab::Automations,
    Tab::Library,
];

impl Tab {
    pub fn next(self) -> Tab {
        ORDER[(self.index() + 1) % ORDER.len()]
    }

    pub fn prev(self) -> Tab {
        ORDER[(self.index() + ORDER.len() - 1) % ORDER.len()]
    }

    fn index(self) -> usize {
        ORDER.iter().position(|t| *t == self).unwrap_or(0)
    }

    pub fn label(self) -> &'static str {
        match self {
            Tab::Worktrees => "Worktrees",
            Tab::Running => "Running",
            Tab::NeedsYou => "Needs you",
            Tab::CiFailing => "CI failing",
            Tab::Automations => "Automations",
            Tab::Library => "Library",
        }
    }

    pub fn filter(self) -> Option<Filter> {
        match self {
            Tab::Worktrees => Some(Filter::All),
            Tab::Running => Some(Filter::Running),
            Tab::CiFailing => Some(Filter::CiFailing),
            Tab::NeedsYou | Tab::Automations | Tab::Library => None,
        }
    }

    pub fn has_terminal(self) -> bool {
        matches!(
            self,
            Tab::Worktrees | Tab::Running | Tab::NeedsYou | Tab::CiFailing
        )
    }

    fn count_color(self) -> Color {
        match self {
            Tab::Running => Color::Yellow,
            Tab::NeedsYou => Color::Magenta,
            Tab::CiFailing => Color::Red,
            Tab::Automations => Color::Cyan,
            Tab::Worktrees | Tab::Library => Color::Gray,
        }
    }
}

pub fn hints(tab: Tab, term: bool, prefix: &str) -> Vec<(String, &'static str)> {
    let pairs: &[(&str, &'static str)] = match tab {
        _ if term => {
            return vec![
                (format!("{prefix} h"), "list"),
                (format!("{prefix} c"), "new session"),
                (format!("{prefix} 1-9"), "switch"),
                (format!("{prefix} x"), "kill"),
            ]
        }
        Tab::Worktrees | Tab::Running | Tab::CiFailing => &[
            ("j/k", "move"),
            ("⏎", "attach"),
            ("n", "new"),
            ("c", "prompt"),
            ("p", "comments"),
            ("i", "fix CI"),
            ("d", "delete"),
            ("z", "fold"),
            ("⇥", "tabs"),
            ("?", "help"),
        ],
        Tab::Library => &[
            ("j/k", "move"),
            ("⏎", "new worktree"),
            ("/", "filter"),
            ("n", "new prompt"),
            ("e", "edit"),
            ("r", "reload"),
            ("⇥", "tabs"),
            ("?", "help"),
        ],
        Tab::NeedsYou => &[
            ("j/k", "move"),
            ("⏎", "attach"),
            ("p", "comments"),
            ("i", "fix CI"),
            ("o", "open PR"),
            ("x", "dismiss"),
            ("⇥", "tabs"),
            ("?", "help"),
        ],
        Tab::Automations => &[
            ("j/k", "move"),
            ("r", "run now"),
            ("⏎", "open run"),
            ("e", "edit config"),
            ("⇥", "tabs"),
            ("?", "help"),
        ],
    };
    let mut hints: Vec<(String, &'static str)> =
        pairs.iter().map(|(k, d)| (k.to_string(), *d)).collect();
    if tab.has_terminal() {
        hints.push((prefix.to_string(), "prefix"));
    }
    hints
}

pub struct TabCounts(pub [usize; 6]);

pub fn tab_bar_line(
    active: Tab,
    counts: &TabCounts,
    right: Option<&str>,
    width: usize,
) -> Line<'static> {
    let mut spans = vec![Span::styled(
        " karazhan ",
        Style::default()
            .fg(Color::Black)
            .bg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    )];
    for (tab, count) in ORDER.iter().zip(counts.0) {
        spans.push(Span::raw(" "));
        if *tab == active {
            spans.push(Span::styled(
                format!(" {} {count} ", tab.label()),
                Style::default()
                    .fg(Color::White)
                    .bg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD),
            ));
        } else {
            spans.push(Span::styled(
                format!(" {} ", tab.label()),
                Style::default().fg(Color::Gray),
            ));
            spans.push(Span::styled(
                format!("{count} "),
                Style::default().fg(tab.count_color()),
            ));
        }
    }
    if let Some(right) = right {
        let used: usize = spans.iter().map(|s| s.content.chars().count()).sum();
        let text = format!("{right} ");
        let gap = width.saturating_sub(used + text.chars().count());
        if gap > 0 {
            spans.push(Span::raw(" ".repeat(gap)));
            spans.push(Span::styled(text, Style::default().fg(Color::Cyan)));
        }
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(line: &Line) -> String {
        line.spans.iter().map(|s| s.content.to_string()).collect()
    }

    #[test]
    fn tab_and_shift_tab_cycle_through_every_tab() {
        let mut tab = Tab::Worktrees;
        let mut seen = vec![tab];
        for _ in 0..5 {
            tab = tab.next();
            seen.push(tab);
        }
        assert_eq!(seen, ORDER);
        assert_eq!(Tab::Library.next(), Tab::Worktrees);
        assert_eq!(Tab::Worktrees.prev(), Tab::Library);
        assert_eq!(Tab::Running.prev(), Tab::Worktrees);
    }

    #[test]
    fn tab_bar_shows_counts_highlights_the_active_tab_and_right_aligns_the_next_run() {
        let counts = TabCounts([11, 2, 2, 1, 1, 14]);
        let line = tab_bar_line(Tab::Running, &counts, Some("⏱ next scout Wed 09:00"), 120);
        let bar = text(&line);
        assert!(
            bar.starts_with(
                " karazhan   Worktrees 11   Running 2   Needs you 2   CI failing 1   Automations 1   Library 14 "
            ),
            "{bar}"
        );
        assert!(bar.ends_with("⏱ next scout Wed 09:00 "), "{bar}");
        assert_eq!(bar.chars().count(), 120);
        let active = line
            .spans
            .iter()
            .find(|s| s.content.contains("Running"))
            .unwrap();
        assert_eq!(active.style.bg, Some(Color::DarkGray));
        let ci = line.spans.iter().find(|s| s.content == "1 ").unwrap();
        assert_eq!(ci.style.fg, Some(Color::Red));
    }

    #[test]
    fn footer_hints_change_per_tab() {
        let keys = |tab, term| -> Vec<String> {
            hints(tab, term, "^a")
                .into_iter()
                .map(|(k, d)| format!("{k} {d}"))
                .collect()
        };
        assert!(keys(Tab::Running, false).contains(&"z fold".to_string()));
        assert!(keys(Tab::Running, false).contains(&"^a prefix".to_string()));
        assert!(keys(Tab::Library, false).contains(&"/ filter".to_string()));
        assert!(!keys(Tab::Library, false).contains(&"z fold".to_string()));
        assert!(keys(Tab::Automations, false).contains(&"r run now".to_string()));
        assert!(!keys(Tab::Automations, false).contains(&"^a prefix".to_string()));
        assert!(keys(Tab::NeedsYou, false).contains(&"x dismiss".to_string()));
        assert!(keys(Tab::NeedsYou, false).contains(&"^a prefix".to_string()));
        assert_eq!(keys(Tab::Library, true)[0], "^a h list");
    }

    #[test]
    fn next_run_is_dropped_when_it_does_not_fit() {
        let counts = TabCounts([1, 0, 0, 0, 0, 0]);
        let bar = text(&tab_bar_line(Tab::Worktrees, &counts, Some("⏱ next x"), 60));
        assert!(!bar.contains("next"), "{bar}");
    }
}
