use chrono::{DateTime, Utc};
use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
    Frame,
};

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::ipc::{AutomationView, ProjectInfo, WorktreeView};
use crate::ui::spinner_glyph;
use crate::worktree::{PrStatus, WorktreeStatus};

use super::keymap::Motion;

pub const DEFAULT_LIST_WIDTH: u16 = 70;
pub const MIN_LIST_WIDTH: u16 = 31;
pub const MAX_LIST_WIDTH: u16 = 100;

const NAME_W: usize = 26;
const FOLDER_W: usize = 10;
const PR_W: usize = 8;
const BADGE_W: usize = 4;
const AGE_W: usize = 4;

pub struct ListData<'a> {
    pub projects: &'a [ProjectInfo],
    pub worktrees: &'a [WorktreeView],
    pub repos: &'a HashMap<PathBuf, Option<String>>,
    pub attention: &'a HashSet<PathBuf>,
    pub spinner_frame: usize,
    pub now: DateTime<Utc>,
}

pub struct GridView {
    pub selected: usize,
    /// Digit prefix accumulated while the user types a count before `G`.
    pub pending_count: Option<usize>,
}

impl GridView {
    pub fn new() -> Self {
        Self {
            selected: 0,
            pending_count: None,
        }
    }

    pub fn push_digit(&mut self, d: u8) {
        let v = self.pending_count.unwrap_or(0);
        self.pending_count = Some(v * 10 + d as usize);
    }

    pub fn clear_pending_count(&mut self) {
        self.pending_count = None;
    }

    pub fn apply(&mut self, motion: Motion, total: usize) {
        let motion = match motion {
            Motion::Last { .. } => Motion::Last {
                count: self.pending_count,
            },
            other => other,
        };
        self.selected = move_in_list(self.selected, total, motion);
        self.pending_count = None;
    }

    pub fn render(&self, frame: &mut Frame, area: Rect, data: &ListData) {
        if data.projects.is_empty() {
            let msg = Paragraph::new(" No worktrees found.  Add a project with `A`.")
                .style(Style::default().fg(Color::DarkGray));
            frame.render_widget(msg, area);
            return;
        }
        let (lines, selected_end) = list_lines(data, self.selected, area.width as usize);
        let scroll = (selected_end + 1).saturating_sub(area.height as usize);
        frame.render_widget(Paragraph::new(lines).scroll((scroll as u16, 0)), area);
    }
}

impl Default for GridView {
    fn default() -> Self {
        Self::new()
    }
}

pub fn move_in_list(selected: usize, total: usize, motion: Motion) -> usize {
    if total == 0 {
        return 0;
    }
    let last = total - 1;
    match motion {
        Motion::Up => selected.min(last).saturating_sub(1),
        Motion::Down => (selected + 1).min(last),
        Motion::First => 0,
        Motion::Last { count: None } => last,
        Motion::Last { count: Some(n) } => n.clamp(1, total) - 1,
    }
}

pub struct ProjectGroup<'a> {
    pub project: &'a ProjectInfo,
    pub worktrees: Vec<&'a WorktreeView>,
}

pub fn group_by_project<'a>(
    projects: &'a [ProjectInfo],
    worktrees: &'a [WorktreeView],
) -> Vec<ProjectGroup<'a>> {
    projects
        .iter()
        .map(|project| ProjectGroup {
            project,
            worktrees: worktrees
                .iter()
                .filter(|wt| wt.project == project.name)
                .collect(),
        })
        .collect()
}

pub fn list_lines(data: &ListData, selected: usize, width: usize) -> (Vec<Line<'static>>, usize) {
    let mut lines = Vec::new();
    let mut selected_end = 0;
    let mut flat = 0;
    for group in group_by_project(data.projects, data.worktrees) {
        let repo = data
            .repos
            .get(&group.project.path)
            .and_then(|r| r.as_deref());
        lines.push(header_line(
            &group.project.name,
            repo,
            group.worktrees.len(),
            width,
        ));
        if group.worktrees.is_empty() {
            lines.push(Line::styled(
                "   (no worktrees)",
                Style::default().fg(Color::DarkGray),
            ));
        }
        for wt in group.worktrees {
            let is_selected = flat == selected;
            let row = Row {
                wt,
                is_root: wt.path == group.project.path,
                selected: is_selected,
                attention: data.attention.contains(&wt.path),
                spinner_frame: data.spinner_frame,
                now: data.now,
            };
            lines.extend(row.lines(width));
            if is_selected {
                selected_end = lines.len() - 1;
            }
            flat += 1;
        }
    }
    (lines, selected_end)
}

fn header_line(name: &str, repo: Option<&str>, count: usize, width: usize) -> Line<'static> {
    let dim = Style::default().fg(Color::DarkGray);
    let mut spans = vec![
        Span::styled("▾ ", Style::default().fg(Color::Cyan)),
        Span::styled(
            name.to_string(),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
    ];
    if let Some(repo) = repo {
        spans.push(Span::styled(format!(" {repo}"), dim));
    }
    let count = format!(" {count}");
    let used: usize = spans
        .iter()
        .map(|s| s.content.chars().count())
        .sum::<usize>()
        + 1
        + count.chars().count();
    spans.push(Span::styled(
        format!(" {}", "─".repeat(width.saturating_sub(used).max(2))),
        dim,
    ));
    spans.push(Span::styled(count, dim));
    Line::from(cut_spans(spans, width))
}

struct Row<'a> {
    wt: &'a WorktreeView,
    is_root: bool,
    selected: bool,
    attention: bool,
    spinner_frame: usize,
    now: DateTime<Utc>,
}

impl Row<'_> {
    fn lines(&self, width: usize) -> Vec<Line<'static>> {
        let wt = self.wt;
        let base = if self.selected {
            Style::default().bg(Color::DarkGray)
        } else {
            Style::default()
        };
        let dim = base.fg(if self.selected {
            Color::Gray
        } else {
            Color::DarkGray
        });

        let marker = if self.attention {
            Span::styled(
                "◆",
                base.fg(Color::LightMagenta).add_modifier(Modifier::BOLD),
            )
        } else if self.selected {
            Span::styled("›", base.fg(Color::White).add_modifier(Modifier::BOLD))
        } else {
            Span::styled(" ", base)
        };
        let (glyph, glyph_color) = row_glyph(wt, self.spinner_frame);
        let name_style = if self.selected {
            base.fg(Color::White).add_modifier(Modifier::BOLD)
        } else {
            base
        };
        let (folder, pr, pr_style) = if self.is_root {
            ("root".to_string(), wt.branch.clone(), base)
        } else {
            let folder = wt
                .path
                .file_name()
                .map(|n| short_id(&n.to_string_lossy()))
                .unwrap_or_default();
            let (pr, pr_style) = pr_label(wt);
            (folder, pr, pr_style.map_or(dim, |c| base.fg(c)))
        };
        let (ci, ci_color) = ci_glyph(&wt.pr_status);
        let badge = match wt.unresolved_comments {
            Some(n) if n > 0 => format!("!{n}"),
            _ => String::new(),
        };

        let mut spans = vec![
            marker,
            Span::styled(" ", base),
            Span::styled(format!("{glyph} "), base.fg(glyph_color)),
            Span::styled(pad(&wt.name, NAME_W), name_style),
            Span::styled(" ", base),
            Span::styled(pad(&folder, FOLDER_W), dim),
            Span::styled(" ", base),
            Span::styled(pad(&pr, PR_W), pr_style),
            Span::styled(" ", base),
            Span::styled(format!("{ci} "), base.fg(ci_color)),
            Span::styled(
                pad(&badge, BADGE_W),
                base.fg(Color::LightRed).add_modifier(Modifier::BOLD),
            ),
        ];
        spans = cut_spans(spans, width.saturating_sub(AGE_W + 1));
        let used: usize = spans.iter().map(|s| s.content.chars().count()).sum();
        let age = format!(
            "{:>AGE_W$}",
            format_age((self.now - wt.updated_at).num_seconds())
        );
        spans.push(Span::styled(
            " ".repeat(width.saturating_sub(used + AGE_W)),
            base,
        ));
        spans.push(Span::styled(age, dim));
        let mut lines = vec![Line::from(cut_spans(spans, width))];

        if wt.status == WorktreeStatus::Running {
            let text = format!("     └ {}", wt.activity.as_deref().unwrap_or("working…"));
            lines.push(Line::from(Span::styled(pad(&text, width), dim)));
        }
        lines
    }
}

fn row_glyph(wt: &WorktreeView, spinner_frame: usize) -> (char, Color) {
    match wt.status {
        WorktreeStatus::Running => (spinner_glyph(spinner_frame), Color::Yellow),
        WorktreeStatus::Deleting => (spinner_glyph(spinner_frame), Color::Red),
        WorktreeStatus::NeedsReview => ('◆', Color::Magenta),
        WorktreeStatus::CIFailing | WorktreeStatus::Error => ('✗', Color::Red),
        WorktreeStatus::PRMerged => ('✓', Color::Green),
        WorktreeStatus::Idle if is_automation(&wt.path) => ('⏱', Color::Cyan),
        WorktreeStatus::Idle => ('●', Color::DarkGray),
    }
}

/// DISCLAIMER: `WorktreeView` carries no automation marker (adding one is a
/// protocol bump), so the list reads the `auto-` folder prefix the scheduler
/// gives new automation worktrees; older bare-uuid ones show as plain idle.
fn is_automation(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|n| n.to_string_lossy().starts_with("auto-"))
}

fn pr_label(wt: &WorktreeView) -> (String, Option<Color>) {
    match (wt.pr_status, wt.pr_number) {
        (PrStatus::Merged, _) => ("merged".into(), Some(pr_status_colors(&wt.pr_status))),
        (PrStatus::Closed, _) => ("closed".into(), Some(pr_status_colors(&wt.pr_status))),
        (_, Some(n)) => (format!("#{n}"), Some(Color::Reset)),
        (_, None) => ("—".into(), None),
    }
}

fn ci_glyph(pr: &PrStatus) -> (char, Color) {
    match pr {
        PrStatus::ChecksPassing | PrStatus::Approved => ('✓', pr_status_colors(pr)),
        PrStatus::ChecksFailing => ('✗', pr_status_colors(pr)),
        PrStatus::ChecksRunning => ('⟳', pr_status_colors(pr)),
        _ => ('·', Color::DarkGray),
    }
}

fn pr_status_colors(pr: &PrStatus) -> Color {
    match pr {
        PrStatus::Loading => Color::Cyan,
        PrStatus::NoPr => Color::DarkGray,
        PrStatus::Draft => Color::DarkGray,
        PrStatus::Open => Color::Yellow,
        PrStatus::ChecksRunning => Color::Yellow,
        PrStatus::ChecksFailing => Color::Red,
        PrStatus::ChecksPassing => Color::LightGreen,
        PrStatus::Approved => Color::Green,
        PrStatus::Merged => Color::Magenta,
        PrStatus::Closed => Color::Red,
    }
}

pub fn format_age(secs: i64) -> String {
    match secs {
        ..=59 => "now".to_string(),
        60..=3599 => format!("{}m", secs / 60),
        3600..=86_399 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86_400),
    }
}

pub fn top_bar_line(
    worktrees: &[WorktreeView],
    attention: &HashSet<PathBuf>,
    spinner_frame: usize,
    next_run: Option<&str>,
    update: Option<&str>,
) -> Line<'static> {
    let count = |f: &dyn Fn(&WorktreeView) -> bool| worktrees.iter().filter(|w| f(w)).count();
    let running = count(&|w| w.status == WorktreeStatus::Running);
    let needs_you =
        count(&|w| w.status == WorktreeStatus::NeedsReview || attention.contains(&w.path));
    let ci_failing =
        count(&|w| w.status == WorktreeStatus::CIFailing || w.pr_status == PrStatus::ChecksFailing);

    let mut spans = vec![
        Span::styled(
            " karazhan ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!("  {} worktrees", worktrees.len())),
    ];
    let items = [
        (running > 0).then(|| {
            (
                format!("{} {running} running", spinner_glyph(spinner_frame)),
                Color::Yellow,
            )
        }),
        (needs_you > 0).then(|| (format!("◆ {needs_you} needs you"), Color::Magenta)),
        (ci_failing > 0).then(|| (format!("✗ {ci_failing} CI failing"), Color::Red)),
        next_run.map(|next| (format!("⏱ next {next}"), Color::Cyan)),
        update.map(|tag| (format!("karazhan {tag} available"), Color::DarkGray)),
    ];
    for (text, color) in items.into_iter().flatten() {
        spans.push(Span::styled(
            format!("  {text}"),
            Style::default().fg(color),
        ));
    }
    Line::from(spans)
}

pub fn next_automation(automations: &[AutomationView]) -> Option<&AutomationView> {
    automations
        .iter()
        .filter(|a| a.enabled)
        .filter_map(|a| a.next_run.map(|t| (t, a)))
        .min_by_key(|(t, _)| *t)
        .map(|(_, a)| a)
}

pub enum FooterBody<'a> {
    Hints { term: bool, prefix: &'a str },
    Message(&'a str),
}

pub fn footer_line(term: bool, body: FooterBody) -> Line<'static> {
    let (chip, chip_bg) = if term {
        (" TERM ", Color::Green)
    } else {
        (" NAV ", Color::Blue)
    };
    let mut spans = vec![
        Span::styled(
            chip,
            Style::default()
                .fg(Color::Black)
                .bg(chip_bg)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
    ];
    match body {
        FooterBody::Message(msg) => spans.push(Span::raw(format!(" {msg}"))),
        FooterBody::Hints { term, prefix } => {
            let hints: Vec<(String, &str)> = if term {
                vec![
                    (format!("{prefix} h"), "list"),
                    (format!("{prefix} c"), "new session"),
                    (format!("{prefix} 1-9"), "switch"),
                    (format!("{prefix} x"), "kill"),
                ]
            } else {
                [
                    ("j/k", "move"),
                    ("⏎", "attach"),
                    ("n", "new"),
                    ("c", "prompt"),
                    ("p", "comments"),
                    ("i", "fix CI"),
                    ("d", "delete"),
                    ("?", "help"),
                    (prefix, "prefix"),
                ]
                .into_iter()
                .map(|(k, d)| (k.to_string(), d))
                .collect()
            };
            for (key, desc) in hints {
                spans.push(Span::styled(
                    format!(" {key}"),
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                ));
                spans.push(Span::styled(
                    format!(" {desc} "),
                    Style::default().fg(Color::DarkGray),
                ));
            }
        }
    }
    Line::from(spans)
}

fn cut_spans(spans: Vec<Span<'static>>, max: usize) -> Vec<Span<'static>> {
    let mut left = max;
    let mut out = Vec::new();
    for span in spans {
        if left == 0 {
            break;
        }
        let n = span.content.chars().count();
        if n <= left {
            left -= n;
            out.push(span);
        } else {
            let text: String = span.content.chars().take(left).collect();
            out.push(Span::styled(text, span.style));
            left = 0;
        }
    }
    out
}

fn pad(s: &str, w: usize) -> String {
    format!("{:<w$}", truncate(s, w))
}

/// The first 8 characters of the uuid a worktree folder ends with (`<uuid>`,
/// `kara-<uuid>`, `auto-<name>-<uuid>`), so the prefix doesn't crowd it out;
/// other folders give their own first 8.
fn short_id(folder: &str) -> String {
    let id = folder
        .len()
        .checked_sub(36)
        .and_then(|start| folder.get(start..))
        .filter(|tail| uuid::Uuid::parse_str(tail).is_ok())
        .unwrap_or(folder);
    id.chars().take(8).collect()
}

/// Truncate a string to at most `max` characters, appending `…` if truncated.
fn truncate(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max {
        s.to_string()
    } else {
        let take = max.saturating_sub(1);
        chars[..take].iter().collect::<String>() + "…"
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use ratatui::{backend::TestBackend, Terminal};
    use std::path::PathBuf;

    pub(crate) fn wv(project: &str, name: &str) -> WorktreeView {
        let now = chrono::Utc::now();
        WorktreeView {
            path: PathBuf::from(format!("/wt/{project}/{name}")),
            project: project.to_string(),
            name: name.to_string(),
            branch: "HEAD".to_string(),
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
        }
    }

    pub(crate) fn projs(items: &[&str]) -> Vec<ProjectInfo> {
        items
            .iter()
            .map(|name| ProjectInfo {
                name: name.to_string(),
                path: PathBuf::from(format!("/wt/{name}/root")),
            })
            .collect()
    }

    fn render_list(
        projects: &[ProjectInfo],
        worktrees: &[WorktreeView],
        repos: &HashMap<PathBuf, Option<String>>,
        attention: &HashSet<PathBuf>,
        selected: usize,
        (w, h): (u16, u16),
    ) -> Terminal<TestBackend> {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        let now = worktrees.first().map_or_else(Utc::now, |wt| wt.updated_at);
        let data = ListData {
            projects,
            worktrees,
            repos,
            attention,
            spinner_frame: 0,
            now,
        };
        terminal
            .draw(|frame| {
                let mut grid = GridView::new();
                grid.selected = selected;
                grid.render(frame, frame.area(), &data)
            })
            .unwrap();
        terminal
    }

    pub(crate) fn buffer_lines(terminal: &Terminal<TestBackend>) -> Vec<String> {
        let buf = terminal.backend().buffer();
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    #[test]
    fn list_renders_rows_headers_and_activity() {
        let t0 = chrono::Utc::now();
        let ago = |mins: i64| t0 - chrono::Duration::minutes(mins);
        let at = |name: &str, folder: &str| WorktreeView {
            path: PathBuf::from(format!("/wt/core/{folder}")),
            updated_at: t0,
            ..wv("core", name)
        };
        let wts = vec![
            WorktreeView {
                branch: "master".into(),
                ..at("Unnamed", "root")
            },
            WorktreeView {
                status: WorktreeStatus::Running,
                activity: Some("Editing grid.rs".into()),
                pr_number: Some(123),
                pr_status: PrStatus::ChecksRunning,
                updated_at: ago(4),
                ..at(
                    "wide list layout",
                    "kara-5e6f7a8b-0000-4000-8000-000000000000",
                )
            },
            WorktreeView {
                status: WorktreeStatus::NeedsReview,
                pr_number: Some(98),
                pr_status: PrStatus::ChecksFailing,
                unresolved_comments: Some(3),
                updated_at: ago(180),
                ..at(
                    "a name that is much too long to fit",
                    "kara-9a8b7c6d-0000-4000-8000-000000000000",
                )
            },
            WorktreeView {
                pr_number: Some(77),
                pr_status: PrStatus::Merged,
                status: WorktreeStatus::PRMerged,
                updated_at: ago(2 * 24 * 60),
                ..at("shipped", "kara-11112222-0000-4000-8000-000000000000")
            },
            at(
                "Mon 09:00 scout",
                "auto-scout-1a2b3c4d-0000-4000-8000-000000000000",
            ),
        ];
        let mut projects = projs(&["core", "empty"]);
        projects[0].path = PathBuf::from("/wt/core/root");
        let repos = HashMap::from([(projects[0].path.clone(), Some("owner/core".to_string()))]);
        let terminal = render_list(&projects, &wts, &repos, &HashSet::new(), 1, (70, 9));
        let lines = buffer_lines(&terminal);
        let expected = [
            "▾ core owner/core ────────────────────────────────────────────────── 5",
            "  ● Unnamed                    root       master   ·               now",
            "› ⠋ wide list layout           5e6f7a8b   #123     ⟳                4m",
            "     └ Editing grid.rs",
            "  ◆ a name that is much too l… 9a8b7c6d   #98      ✗ !3             3h",
            "  ✓ shipped                    11112222   merged   ·                2d",
            "  ⏱ Mon 09:00 scout            1a2b3c4d   —        ·               now",
            "▾ empty ──────────────────────────────────────────────────────────── 0",
            "   (no worktrees)",
        ];
        assert_eq!(lines, expected, "\n{}", lines.join("\n"));

        let buf = terminal.backend().buffer();
        for x in 0..70 {
            assert_eq!(buf[(x, 2)].bg, Color::DarkGray, "selected row x={x}");
            assert_eq!(buf[(x, 3)].bg, Color::DarkGray, "activity line x={x}");
            assert_ne!(buf[(x, 4)].bg, Color::DarkGray, "unselected row x={x}");
        }
        assert_eq!(buf[(2, 2)].fg, Color::Yellow, "running spinner");
        assert_eq!(buf[(2, 6)].fg, Color::Cyan, "automation glyph");
    }

    #[test]
    fn narrow_list_keeps_age_at_the_right_edge() {
        let mut wt = wv("p", "a long worktree name here");
        wt.pr_number = Some(5);
        let terminal = render_list(
            &projs(&["p"]),
            &[wt],
            &HashMap::new(),
            &HashSet::new(),
            usize::MAX,
            (MIN_LIST_WIDTH, 2),
        );
        let lines = buffer_lines(&terminal);
        assert_eq!(lines[1], "  ● a long worktree name h  now");
        assert_eq!(lines[1].chars().count(), MIN_LIST_WIDTH as usize);
    }

    #[test]
    fn row_shows_attention_marker() {
        let wts = vec![wv("p", "rung"), wv("p", "quiet")];
        let attention = HashSet::from([wts[0].path.clone()]);
        let terminal = render_list(
            &projs(&["p"]),
            &wts,
            &HashMap::new(),
            &attention,
            1,
            (70, 4),
        );
        let buf = terminal.backend().buffer();
        assert_eq!(buf[(0, 1)].symbol(), "◆");
        assert_eq!(buf[(0, 1)].fg, Color::LightMagenta);
        assert_eq!(buf[(0, 2)].symbol(), "›");
    }

    #[test]
    fn list_scrolls_to_keep_selection_visible() {
        let wts: Vec<_> = (0..10).map(|i| wv("p", &format!("w{i}"))).collect();
        let terminal = render_list(
            &projs(&["p"]),
            &wts,
            &HashMap::new(),
            &HashSet::new(),
            9,
            (40, 4),
        );
        let lines = buffer_lines(&terminal);
        assert!(lines[3].starts_with("› ● w9"), "{lines:?}");
    }

    #[test]
    fn deleting_keeps_a_red_spinner() {
        let wt = WorktreeView {
            status: WorktreeStatus::Deleting,
            ..wv("p", "x")
        };
        assert_eq!(row_glyph(&wt, 0), (spinner_glyph(0), Color::Red));
    }

    #[test]
    fn pr_column_labels() {
        let pr = |pr_status, pr_number| {
            pr_label(&WorktreeView {
                pr_status,
                pr_number,
                ..wv("p", "x")
            })
            .0
        };
        assert_eq!(pr(PrStatus::Open, Some(12)), "#12");
        assert_eq!(pr(PrStatus::Merged, Some(12)), "merged");
        assert_eq!(pr(PrStatus::Closed, Some(12)), "closed");
        assert_eq!(pr(PrStatus::NoPr, None), "—");
    }

    #[test]
    fn ci_glyphs() {
        assert_eq!(ci_glyph(&PrStatus::Approved).0, '✓');
        assert_eq!(ci_glyph(&PrStatus::ChecksPassing).0, '✓');
        assert_eq!(ci_glyph(&PrStatus::ChecksFailing).0, '✗');
        assert_eq!(ci_glyph(&PrStatus::ChecksRunning).0, '⟳');
        assert_eq!(ci_glyph(&PrStatus::Open).0, '·');
    }

    #[test]
    fn age_formats() {
        assert_eq!(format_age(-5), "now");
        assert_eq!(format_age(59), "now");
        assert_eq!(format_age(4 * 60), "4m");
        assert_eq!(format_age(3 * 3600 + 59), "3h");
        assert_eq!(format_age(2 * 86_400), "2d");
        assert_eq!(format_age(400 * 86_400), "400d");
    }

    #[test]
    fn list_motion() {
        assert_eq!(move_in_list(0, 3, Motion::Down), 1);
        assert_eq!(move_in_list(2, 3, Motion::Down), 2);
        assert_eq!(move_in_list(1, 3, Motion::Up), 0);
        assert_eq!(move_in_list(0, 3, Motion::Up), 0);
        assert_eq!(move_in_list(9, 3, Motion::Up), 1, "stale index clamps");
        assert_eq!(move_in_list(2, 3, Motion::First), 0);
        assert_eq!(move_in_list(0, 3, Motion::Last { count: None }), 2);
        assert_eq!(move_in_list(0, 3, Motion::Last { count: Some(2) }), 1);
        assert_eq!(move_in_list(0, 3, Motion::Last { count: Some(0) }), 0);
        assert_eq!(move_in_list(0, 3, Motion::Last { count: Some(99) }), 2);
        assert_eq!(move_in_list(5, 0, Motion::Down), 0);
    }

    #[test]
    fn g_consumes_pending_count() {
        let mut grid = GridView::new();
        grid.push_digit(1);
        grid.push_digit(2);
        grid.apply(Motion::Last { count: None }, 20);
        assert_eq!(grid.selected, 11);
        assert_eq!(grid.pending_count, None);
        grid.apply(Motion::Last { count: None }, 20);
        assert_eq!(grid.selected, 19);
    }

    #[test]
    fn short_id_skips_folder_prefixes() {
        let uuid = "1a2b3c4d-0000-4000-8000-000000000000";
        assert_eq!(short_id(uuid), "1a2b3c4d");
        assert_eq!(short_id(&format!("kara-{uuid}")), "1a2b3c4d");
        assert_eq!(short_id(&format!("auto-nightly-scout-{uuid}")), "1a2b3c4d");
        assert_eq!(short_id("my-repo"), "my-repo");
        assert_eq!(short_id("karazhan-checkout"), "karazhan");
    }

    #[test]
    fn top_bar_hides_zero_counts() {
        let text = |line: Line| {
            line.spans
                .iter()
                .map(|s| s.content.to_string())
                .collect::<String>()
        };
        let mut wts = vec![wv("p", "a"), wv("p", "b"), wv("p", "c")];
        assert_eq!(
            text(top_bar_line(&wts, &HashSet::new(), 0, None, None)),
            " karazhan   3 worktrees"
        );
        wts[0].status = WorktreeStatus::Running;
        wts[1].pr_status = PrStatus::ChecksFailing;
        let attention = HashSet::from([wts[2].path.clone()]);
        assert_eq!(
            text(top_bar_line(&wts, &attention, 0, Some("scout Wed 09:00"), None)),
            " karazhan   3 worktrees  ⠋ 1 running  ◆ 1 needs you  ✗ 1 CI failing  ⏱ next scout Wed 09:00"
        );
    }

    #[test]
    fn next_automation_is_the_soonest_enabled() {
        let t = |h| {
            chrono::FixedOffset::east_opt(0)
                .unwrap()
                .with_ymd_and_hms(2026, 1, 1, h, 0, 0)
                .unwrap()
        };
        let a = |name: &str, enabled, next_run| AutomationView {
            name: name.into(),
            project: "p".into(),
            enabled,
            next_run,
            last_fired: None,
            last_outcome: None,
            last_outcome_at: None,
        };
        use chrono::TimeZone;
        let list = vec![
            a("later", true, Some(t(9))),
            a("off", false, Some(t(1))),
            a("soon", true, Some(t(3))),
            a("never", true, None),
        ];
        assert_eq!(
            next_automation(&list).map(|a| a.name.as_str()),
            Some("soon")
        );
        assert!(next_automation(&[]).is_none());
    }

    #[test]
    fn footer_shows_mode_and_hints_or_message() {
        let text = |line: Line| {
            line.spans
                .iter()
                .map(|s| s.content.to_string())
                .collect::<String>()
        };
        let nav = text(footer_line(
            false,
            FooterBody::Hints {
                term: false,
                prefix: "^a",
            },
        ));
        assert!(nav.starts_with(" NAV   j/k move"), "{nav}");
        assert!(
            nav.contains("⏎ attach") && nav.contains("^a prefix"),
            "{nav}"
        );
        let term = text(footer_line(
            true,
            FooterBody::Hints {
                term: true,
                prefix: "^a",
            },
        ));
        assert!(term.starts_with(" TERM   ^a h list"), "{term}");
        assert_eq!(
            text(footer_line(false, FooterBody::Message("PR URL copied"))),
            " NAV   PR URL copied"
        );
    }

    #[test]
    fn group_by_project_includes_empty_project() {
        let projects = projs(&["alpha", "beta", "gamma"]);
        let wts = vec![wv("alpha", "a1"), wv("gamma", "g1"), wv("gamma", "g2")];
        let groups = group_by_project(&projects, &wts);
        let sizes: Vec<_> = groups
            .iter()
            .map(|g| (g.project.name.as_str(), g.worktrees.len()))
            .collect();
        assert_eq!(sizes, [("alpha", 1), ("beta", 0), ("gamma", 2)]);
    }
}
