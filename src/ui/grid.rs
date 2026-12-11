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
use crate::ui::needs_you::{self, Group};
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
const TREE_NAME_W: usize = 22;
/// Ancestor guide columns drawn before a nested row's own connector; deeper
/// rows drop the outermost ones so names stay readable.
const MAX_GUIDES: u8 = 3;

pub struct ListData<'a> {
    pub projects: &'a [ProjectInfo],
    pub worktrees: &'a [WorktreeView],
    pub repos: &'a HashMap<PathBuf, Option<String>>,
    pub attention: &'a HashSet<PathBuf>,
    pub spinner_frame: usize,
    pub now: DateTime<Utc>,
    pub compact: bool,
    pub filter: Filter,
}

pub struct GridView {
    pub selected: usize,
    /// Digit prefix accumulated while the user types a count before `G`.
    pub pending_count: Option<usize>,
    pub scroll: usize,
    pub folded: HashSet<String>,
    /// Worktrees whose children are hidden (`z` on a parent row).
    pub folded_parents: HashSet<PathBuf>,
}

impl GridView {
    pub fn new() -> Self {
        Self {
            selected: 0,
            pending_count: None,
            scroll: 0,
            folded: HashSet::new(),
            folded_parents: HashSet::new(),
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

    pub fn render(&mut self, frame: &mut Frame, area: Rect, data: &ListData, rows: &[ListRow]) {
        let empty = match data.filter {
            _ if data.projects.is_empty() => Some(" No worktrees found.  Add a project with `A`."),
            Filter::Running if rows.is_empty() => Some(" No running worktrees."),
            Filter::CiFailing if rows.is_empty() => Some(" No worktrees with failing CI."),
            _ => None,
        };
        if let Some(msg) = empty {
            frame.render_widget(
                Paragraph::new(msg).style(Style::default().fg(Color::DarkGray)),
                area,
            );
            return;
        }
        let (lines, selected) = list_lines(data, rows, self.selected, area.width as usize);
        self.scroll = scroll_offset(self.scroll, selected, lines.len(), area.height as usize);
        frame.render_widget(Paragraph::new(lines).scroll((self.scroll as u16, 0)), area);
    }
}

impl Default for GridView {
    fn default() -> Self {
        Self::new()
    }
}

pub fn scroll_offset(
    prev: usize,
    (start, end): (usize, usize),
    total: usize,
    height: usize,
) -> usize {
    if height == 0 {
        return 0;
    }
    let offset = prev.min(total.saturating_sub(height)).min(start);
    offset.max((end + 1).saturating_sub(height))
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Filter {
    All,
    Running,
    CiFailing,
}

impl Filter {
    pub fn matches(self, wt: &WorktreeView) -> bool {
        match self {
            Filter::All => true,
            Filter::Running => wt.status == WorktreeStatus::Running,
            Filter::CiFailing => {
                wt.status == WorktreeStatus::CIFailing || wt.pr_status == PrStatus::ChecksFailing
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListRow {
    Header {
        project: usize,
        count: usize,
        folded: bool,
    },
    Empty(&'static str),
    Worktree(usize, Tree),
    Group {
        group: Group,
        count: usize,
    },
    NeedsYou {
        idx: usize,
        group: Group,
    },
}

impl ListRow {
    pub fn selectable(&self) -> bool {
        matches!(
            self,
            ListRow::Worktree(..) | ListRow::NeedsYou { .. } | ListRow::Header { folded: true, .. }
        )
    }

    pub fn worktree(&self) -> Option<usize> {
        match *self {
            ListRow::Worktree(i, _) | ListRow::NeedsYou { idx: i, .. } => Some(i),
            _ => None,
        }
    }
}

/// Where a worktree row sits in its lineage tree (all zero for flat lists).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Tree {
    /// 0 for top-level rows, 1 for their children, and so on.
    pub depth: u8,
    /// Bit `d - 1` is set when the ancestor at depth `d` has later siblings,
    /// so its column carries a `│` guide.
    pub guides: u32,
    /// The last child of its parent (`└` rather than `├`).
    pub last: bool,
    /// Direct children listed under this row.
    pub children: u16,
    /// Its children are hidden.
    pub folded: bool,
}

impl Tree {
    fn prefix(&self) -> String {
        let Some(own) = self.depth.checked_sub(1) else {
            return String::new();
        };
        let mut s: String = (own.saturating_sub(MAX_GUIDES)..own)
            .map(|d| match self.guides.checked_shr(d.into()) {
                Some(bits) if bits & 1 == 1 => "│ ",
                _ => "  ",
            })
            .collect();
        s += if self.last { "└ " } else { "├ " };
        s
    }

    /// The prefix for a line continuing this row (its activity line): its
    /// own connector becomes the guide later siblings still need.
    fn continuation(&self) -> String {
        let mut s = self.prefix();
        if s.ends_with("├ ") {
            s.replace_range(s.len() - "├ ".len().., "│ ");
        } else if s.ends_with("└ ") {
            s.replace_range(s.len() - "└ ".len().., "  ");
        }
        s
    }

    fn count(&self) -> String {
        match (self.children, self.folded) {
            (0, _) => String::new(),
            (n, false) => format!(" {n} ↓"),
            (n, true) => format!(" {n} ▸"),
        }
    }
}

/// Emits `members` (one project's worktrees, in list order) with each one's
/// children right after it.  A worktree whose parent is not among `members`
/// (removed, or in another project) is top level.
struct Nest<'a> {
    worktrees: &'a [WorktreeView],
    children: HashMap<usize, Vec<usize>>,
    folded: &'a HashSet<PathBuf>,
    seen: HashSet<usize>,
    rows: Vec<ListRow>,
}

impl Nest<'_> {
    fn walk(&mut self, i: usize, depth: u8, guides: u32, last: bool) {
        if !self.seen.insert(i) {
            return;
        }
        let kids = self.children.get(&i).cloned().unwrap_or_default();
        let folded = !kids.is_empty() && self.folded.contains(&self.worktrees[i].path);
        self.rows.push(ListRow::Worktree(
            i,
            Tree {
                depth,
                guides,
                last,
                children: kids.len().try_into().unwrap_or(u16::MAX),
                folded,
            },
        ));
        if folded {
            kids.into_iter().for_each(|k| self.hide(k));
            return;
        }
        let guides = match depth.checked_sub(1) {
            Some(d) if !last => guides | 1u32.checked_shl(d.into()).unwrap_or(0),
            _ => guides,
        };
        for (n, &k) in kids.iter().enumerate() {
            self.walk(k, depth.saturating_add(1), guides, n + 1 == kids.len());
        }
    }

    fn hide(&mut self, i: usize) {
        if self.seen.insert(i) {
            for k in self.children.get(&i).cloned().unwrap_or_default() {
                self.hide(k);
            }
        }
    }
}

fn nest(worktrees: &[WorktreeView], members: &[usize], folded: &HashSet<PathBuf>) -> Vec<ListRow> {
    let parent_of = |i: usize| {
        let p = worktrees[i].parent.as_ref()?;
        members
            .iter()
            .copied()
            .find(|&m| m != i && worktrees[m].path == *p)
    };
    let mut nest = Nest {
        worktrees,
        children: HashMap::new(),
        folded,
        seen: HashSet::new(),
        rows: Vec::new(),
    };
    for &i in members {
        if let Some(p) = parent_of(i) {
            nest.children.entry(p).or_default().push(i);
        }
    }
    for &i in members {
        if parent_of(i).is_none() {
            nest.walk(i, 0, 0, false);
        }
    }
    // A parent cycle has no top-level row; list what is left flat.
    for &i in members {
        nest.walk(i, 0, 0, false);
    }
    nest.rows
}

pub fn list_rows(
    projects: &[ProjectInfo],
    worktrees: &[WorktreeView],
    filter: Filter,
    folded: &HashSet<String>,
    folded_parents: &HashSet<PathBuf>,
) -> Vec<ListRow> {
    let mut rows = Vec::new();
    for (project, info) in projects.iter().enumerate() {
        let members: Vec<usize> = worktrees
            .iter()
            .enumerate()
            .filter(|(_, wt)| wt.project == info.name && filter.matches(wt))
            .map(|(i, _)| i)
            .collect();
        if filter != Filter::All && members.is_empty() {
            continue;
        }
        let folded = folded.contains(&info.name);
        rows.push(ListRow::Header {
            project,
            count: members.len(),
            folded,
        });
        if folded {
            continue;
        }
        if members.is_empty() {
            rows.push(ListRow::Empty("(no worktrees)"));
        }
        if filter == Filter::All {
            rows.extend(nest(worktrees, &members, folded_parents));
        } else {
            rows.extend(
                members
                    .into_iter()
                    .map(|i| ListRow::Worktree(i, Tree::default())),
            );
        }
    }
    rows
}

pub fn selectable_rows(rows: &[ListRow]) -> Vec<ListRow> {
    rows.iter().copied().filter(ListRow::selectable).collect()
}

pub fn list_lines(
    data: &ListData,
    rows: &[ListRow],
    selected: usize,
    width: usize,
) -> (Vec<Line<'static>>, (usize, usize)) {
    let mut lines = Vec::new();
    let mut selected_lines = (0, 0);
    let mut item = 0;
    let mut header = 0;
    for (i, row) in rows.iter().enumerate() {
        let is_selected = row.selectable() && item == selected;
        let start = lines.len();
        match *row {
            ListRow::Header {
                project,
                count,
                folded,
            } => {
                header = start;
                let info = &data.projects[project];
                let repo = data
                    .repos
                    .get(&info.path)
                    .and_then(|r| r.as_deref())
                    .filter(|_| !data.compact);
                lines.push(header_line(
                    &info.name,
                    repo,
                    count,
                    folded,
                    is_selected,
                    width,
                ));
            }
            ListRow::Empty(text) => lines.push(Line::styled(
                format!("   {text}"),
                Style::default().fg(Color::DarkGray),
            )),
            ListRow::Group { group, count } => {
                header = start;
                lines.push(header_line(group.label(), None, count, false, false, width));
            }
            ListRow::NeedsYou { idx, group } => {
                let wt = &data.worktrees[idx];
                let row = Row {
                    wt,
                    is_root: data.projects.iter().any(|p| p.path == wt.path),
                    selected: is_selected,
                    attention: data.attention.contains(&wt.path),
                    spinner_frame: data.spinner_frame,
                    now: data.now,
                    tree: Tree::default(),
                };
                lines.push(if data.compact {
                    row.tree_line(width)
                } else {
                    row.why_line(&needs_you::why(wt, group), group.color(), width)
                });
            }
            ListRow::Worktree(idx, tree) => {
                let wt = &data.worktrees[idx];
                let row = Row {
                    wt,
                    is_root: data.projects.iter().any(|p| p.path == wt.path),
                    selected: is_selected,
                    attention: data.attention.contains(&wt.path),
                    spinner_frame: data.spinner_frame,
                    now: data.now,
                    tree,
                };
                if data.compact {
                    lines.push(row.tree_line(width));
                } else {
                    lines.extend(row.lines(width));
                }
            }
        }
        if is_selected {
            let first_in_group =
                i > 0 && matches!(rows[i - 1], ListRow::Header { .. } | ListRow::Group { .. });
            let start = if first_in_group { header } else { start };
            selected_lines = (start, lines.len() - 1);
        }
        item += row.selectable() as usize;
    }
    (lines, selected_lines)
}

pub(crate) fn header_line(
    name: &str,
    repo: Option<&str>,
    count: usize,
    folded: bool,
    selected: bool,
    width: usize,
) -> Line<'static> {
    let dim = Style::default().fg(Color::DarkGray);
    let marker = match (selected, folded) {
        (true, _) => "› ▸ ",
        (false, true) => "▸ ",
        (false, false) => "▾ ",
    };
    let mut spans = vec![
        Span::styled(marker, Style::default().fg(Color::Cyan)),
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
    let line = Line::from(cut_spans(spans, width));
    if selected {
        line.style(Style::default().bg(Color::DarkGray))
    } else {
        line
    }
}

struct Row<'a> {
    wt: &'a WorktreeView,
    is_root: bool,
    selected: bool,
    attention: bool,
    spinner_frame: usize,
    now: DateTime<Utc>,
    tree: Tree,
}

impl Row<'_> {
    fn base(&self) -> Style {
        if self.selected {
            Style::default().bg(Color::DarkGray)
        } else {
            Style::default()
        }
    }

    fn dim(&self) -> Style {
        self.base().fg(if self.selected {
            Color::Gray
        } else {
            Color::DarkGray
        })
    }

    fn lead(&self, name_w: usize) -> Vec<Span<'static>> {
        let base = self.base();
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
        let (glyph, glyph_color) = row_glyph(self.wt, self.spinner_frame);
        let name_style = if self.selected {
            base.fg(Color::White).add_modifier(Modifier::BOLD)
        } else {
            base
        };
        let prefix = self.tree.prefix();
        let count = self.tree.count();
        let fixed = prefix.chars().count() + count.chars().count();
        let name = truncate(&self.wt.name, name_w.saturating_sub(fixed));
        let fill = name_w.saturating_sub(fixed + name.chars().count());
        vec![
            marker,
            Span::styled(" ", base),
            Span::styled(prefix, self.dim()),
            Span::styled(format!("{glyph} "), base.fg(glyph_color)),
            Span::styled(name, name_style),
            Span::styled(count, self.dim()),
            Span::styled(" ".repeat(fill), base),
        ]
    }

    fn tree_line(&self, width: usize) -> Line<'static> {
        let wt = self.wt;
        let base = self.base();
        let tail = match wt.unresolved_comments {
            Some(n) if n > 0 => Span::styled(
                format!(" {:>AGE_W$}", format!("!{n}")),
                base.fg(Color::LightRed).add_modifier(Modifier::BOLD),
            ),
            _ => Span::styled(
                format!(
                    " {:>AGE_W$}",
                    format_age((self.now - wt.updated_at).num_seconds())
                ),
                self.dim(),
            ),
        };
        let mut spans = cut_spans(self.lead(TREE_NAME_W), width.saturating_sub(AGE_W + 1));
        let used: usize = spans.iter().map(|s| s.content.chars().count()).sum();
        spans.push(Span::styled(
            " ".repeat(width.saturating_sub(used + AGE_W + 1)),
            base,
        ));
        spans.push(tail);
        Line::from(cut_spans(spans, width))
    }

    fn why_line(&self, why: &str, color: Color, width: usize) -> Line<'static> {
        let base = self.base();
        let mut spans = self.lead(NAME_W);
        spans.push(Span::styled(format!(" {why}"), base.fg(color)));
        let mut spans = cut_spans(spans, width.saturating_sub(AGE_W + 1));
        let used: usize = spans.iter().map(|s| s.content.chars().count()).sum();
        spans.push(Span::styled(
            " ".repeat(width.saturating_sub(used + AGE_W)),
            base,
        ));
        spans.push(Span::styled(
            format!(
                "{:>AGE_W$}",
                format_age((self.now - self.wt.updated_at).num_seconds())
            ),
            self.dim(),
        ));
        Line::from(cut_spans(spans, width))
    }

    fn lines(&self, width: usize) -> Vec<Line<'static>> {
        let wt = self.wt;
        let base = self.base();
        let dim = self.dim();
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

        let mut spans = self.lead(NAME_W);
        spans.extend([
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
        ]);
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
            let text = format!(
                "  {}   └ {}",
                self.tree.continuation(),
                wt.activity.as_deref().unwrap_or("working…")
            );
            lines.push(Line::from(Span::styled(pad(&text, width), dim)));
        }
        lines
    }
}

pub(crate) fn row_glyph(wt: &WorktreeView, spinner_frame: usize) -> (char, Color) {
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
pub(crate) fn is_automation(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|n| n.to_string_lossy().starts_with("auto-"))
}

pub(crate) fn status_label(status: &WorktreeStatus) -> &'static str {
    match status {
        WorktreeStatus::Idle => "idle",
        WorktreeStatus::Running => "running",
        WorktreeStatus::NeedsReview => "needs review",
        WorktreeStatus::CIFailing => "CI failing",
        WorktreeStatus::PRMerged => "merged",
        WorktreeStatus::Error => "error",
        WorktreeStatus::Deleting => "deleting",
    }
}

fn pr_state_label(pr: &PrStatus) -> &'static str {
    match pr {
        PrStatus::Loading => "loading…",
        PrStatus::NoPr => "no PR",
        PrStatus::Draft => "draft",
        PrStatus::Open => "open",
        PrStatus::ChecksRunning => "checks running",
        PrStatus::ChecksFailing => "checks failing",
        PrStatus::ChecksPassing => "checks passing",
        PrStatus::Approved => "approved",
        PrStatus::Merged => "merged",
        PrStatus::Closed => "closed",
    }
}

pub fn detail_lines(
    wt: &WorktreeView,
    is_root: bool,
    now: DateTime<Utc>,
    spinner_frame: usize,
    width: usize,
) -> Vec<Line<'static>> {
    let dim = Style::default().fg(Color::DarkGray);
    let age = |t: DateTime<Utc>| format_age((now - t).num_seconds());
    let (glyph, color) = row_glyph(wt, spinner_frame);

    let mut status = status_label(&wt.status).to_string();
    if let Some(started) = wt.run_started_at {
        status.push_str(&format!(" {}", age(started)));
    }
    let title = vec![
        Span::styled(format!("{glyph} "), Style::default().fg(color)),
        Span::styled(
            wt.name.clone(),
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!("  {status}"), Style::default().fg(color)),
    ];

    let folder = if is_root {
        "root".to_string()
    } else {
        wt.path
            .file_name()
            .map(|n| short_folder(&n.to_string_lossy()))
            .unwrap_or_default()
    };
    let mut where_parts = vec![folder, wt.branch.clone()];
    where_parts.extend(wt.prompt_slug.as_ref().map(|p| format!("p:{p}")));
    where_parts.push(match age(wt.created_at).as_str() {
        "now" => "started just now".to_string(),
        ago => format!("started {ago} ago"),
    });
    let place = vec![Span::styled(where_parts.join(" · "), dim)];

    let pr = match wt.pr_number {
        None => vec![Span::styled(pr_state_label(&wt.pr_status), dim)],
        Some(n) => {
            let mut spans = vec![Span::raw(format!("#{n}"))];
            if let Some(title) = &wt.pr_title {
                spans.push(Span::raw(format!(" {title}")));
            }
            spans.push(Span::styled(
                format!(" · {}", pr_state_label(&wt.pr_status)),
                Style::default().fg(pr_status_colors(&wt.pr_status)),
            ));
            if let Some(c) = wt.unresolved_comments.filter(|c| *c > 0) {
                spans.push(Span::styled(
                    format!(" · !{c} unresolved"),
                    Style::default()
                        .fg(Color::LightRed)
                        .add_modifier(Modifier::BOLD),
                ));
            }
            spans
        }
    };

    let last = match (&wt.status, &wt.activity, &wt.last_summary) {
        (WorktreeStatus::Running, activity, _) => Span::styled(
            format!("└ {}", activity.as_deref().unwrap_or("working…")),
            Style::default().fg(Color::Yellow),
        ),
        (_, _, Some(summary)) => Span::styled(format!("└ {summary}"), dim),
        _ => Span::styled("└ no activity yet", dim),
    };

    [title, place, pr, vec![last]]
        .into_iter()
        .map(|spans| Line::from(fit_spans(spans, width)))
        .collect()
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

pub fn next_automation(automations: &[AutomationView]) -> Option<&AutomationView> {
    automations
        .iter()
        .filter(|a| a.enabled)
        .filter_map(|a| a.next_run.map(|t| (t, a)))
        .min_by_key(|(t, _)| *t)
        .map(|(_, a)| a)
}

pub enum FooterBody<'a> {
    Hints(Vec<(String, &'static str)>),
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
        FooterBody::Hints(hints) => {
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

pub(crate) fn cut_spans(spans: Vec<Span<'static>>, max: usize) -> Vec<Span<'static>> {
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

pub(crate) fn fit_spans(spans: Vec<Span<'static>>, max: usize) -> Vec<Span<'static>> {
    let total: usize = spans.iter().map(|s| s.content.chars().count()).sum();
    if total <= max || max == 0 {
        return cut_spans(spans, max);
    }
    let mut out = cut_spans(spans, max - 1);
    let style = out.last().map_or_else(Style::default, |s| s.style);
    out.push(Span::styled("…", style));
    out
}

pub(crate) fn pad(s: &str, w: usize) -> String {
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
pub(crate) fn short_folder(folder: &str) -> String {
    match folder.len().checked_sub(36) {
        Some(i)
            if folder
                .get(i..)
                .is_some_and(|t| uuid::Uuid::parse_str(t).is_ok()) =>
        {
            format!("{}{}", &folder[..i], &folder[i..i + 8])
        }
        _ => folder.to_string(),
    }
}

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
            parent: None,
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
        let data = ListData {
            projects,
            worktrees,
            repos,
            attention,
            spinner_frame: 0,
            now: worktrees.first().map_or_else(Utc::now, |wt| wt.updated_at),
            compact: false,
            filter: Filter::All,
        };
        let mut grid = GridView::new();
        grid.selected = selected;
        draw(&mut grid, &data, (w, h))
    }

    fn draw(grid: &mut GridView, data: &ListData, size: (u16, u16)) -> Terminal<TestBackend> {
        let rows = list_rows(
            data.projects,
            data.worktrees,
            data.filter,
            &HashSet::new(),
            &HashSet::new(),
        );
        draw_rows(grid, data, &rows, size)
    }

    fn draw_rows(
        grid: &mut GridView,
        data: &ListData,
        rows: &[ListRow],
        (w, h): (u16, u16),
    ) -> Terminal<TestBackend> {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| grid.render(frame, frame.area(), data, rows))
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
    fn compact_tree_rows_show_age_or_comments() {
        let t0 = Utc::now();
        let wts = vec![
            WorktreeView {
                updated_at: t0 - chrono::Duration::minutes(4),
                ..wv("core", "wide list layout")
            },
            WorktreeView {
                status: WorktreeStatus::NeedsReview,
                unresolved_comments: Some(12),
                updated_at: t0,
                ..wv("core", "a name that is much too long to fit")
            },
        ];
        let data = ListData {
            projects: &projs(&["core"]),
            worktrees: &wts,
            repos: &HashMap::from([(PathBuf::from("/wt/core/root"), Some("o/core".into()))]),
            attention: &HashSet::new(),
            spinner_frame: 0,
            now: t0,
            compact: true,
            filter: Filter::All,
        };
        let mut grid = GridView::new();
        let terminal = draw(&mut grid, &data, (MIN_LIST_WIDTH, 3));
        assert_eq!(
            buffer_lines(&terminal),
            [
                "▾ core ────────────────────── 2",
                "› ● wide list layout         4m",
                "  ◆ a name that is much t…  !12",
            ]
        );
    }

    #[test]
    fn scroll_moves_only_when_the_selection_leaves_the_window() {
        assert_eq!(scroll_offset(0, (9, 9), 12, 4), 6, "down past the bottom");
        assert_eq!(scroll_offset(6, (8, 8), 12, 4), 6, "up inside the window");
        assert_eq!(scroll_offset(6, (5, 5), 12, 4), 5, "up past the top");
        assert_eq!(scroll_offset(6, (7, 8), 12, 4), 6, "two-line item fits");
        assert_eq!(scroll_offset(6, (1, 1), 3, 4), 0, "list shrank");
        assert_eq!(scroll_offset(3, (0, 0), 12, 0), 0);
    }

    #[test]
    fn moving_up_keeps_the_scroll_and_shows_the_project_header() {
        let wts: Vec<_> = (0..10).map(|i| wv("p", &format!("w{i}"))).collect();
        let data = ListData {
            projects: &projs(&["p"]),
            worktrees: &wts,
            repos: &HashMap::new(),
            attention: &HashSet::new(),
            spinner_frame: 0,
            now: wts[0].updated_at,
            compact: false,
            filter: Filter::All,
        };
        let mut grid = GridView::new();
        grid.selected = 9;
        draw(&mut grid, &data, (40, 4));
        grid.selected = 8;
        let lines = buffer_lines(&draw(&mut grid, &data, (40, 4)));
        assert!(lines[2].starts_with("› ● w8"), "{lines:?}");
        grid.selected = 0;
        let lines = buffer_lines(&draw(&mut grid, &data, (40, 4)));
        assert!(lines[0].starts_with("▾ p"), "{lines:?}");
    }

    #[test]
    fn detail_strip_lines() {
        let t0 = Utc::now();
        let text = |lines: Vec<Line>| -> Vec<String> {
            lines
                .iter()
                .map(|l| l.spans.iter().map(|s| s.content.to_string()).collect())
                .collect()
        };
        let running = WorktreeView {
            path: PathBuf::from("/wt/core/kara-5e6f7a8b-0000-4000-8000-000000000000"),
            branch: "issue-31".into(),
            prompt_slug: Some("compact".into()),
            status: WorktreeStatus::Running,
            run_started_at: Some(t0 - chrono::Duration::minutes(4)),
            created_at: t0 - chrono::Duration::hours(2),
            activity: Some("Editing grid.rs".into()),
            pr_number: Some(33),
            pr_title: Some("wide list layout".into()),
            pr_status: PrStatus::ChecksRunning,
            unresolved_comments: Some(2),
            ..wv("core", "compact layout")
        };
        assert_eq!(
            text(detail_lines(&running, false, t0, 0, 100)),
            [
                "⠋ compact layout  running 4m",
                "kara-5e6f7a8b · issue-31 · p:compact · started 2h ago",
                "#33 wide list layout · checks running · !2 unresolved",
                "└ Editing grid.rs",
            ]
        );
        let narrow = text(detail_lines(&running, false, t0, 0, 30));
        assert_eq!(narrow[1], "kara-5e6f7a8b · issue-31 · p:…");
        assert!(narrow.iter().all(|l| l.chars().count() <= 30), "{narrow:?}");

        let root = WorktreeView {
            branch: "master".into(),
            last_summary: Some("Fixed the flaky test".into()),
            created_at: t0,
            ..wv("core", "Unnamed")
        };
        assert_eq!(
            text(detail_lines(&root, true, t0, 0, 100)),
            [
                "● Unnamed  idle",
                "root · master · started just now",
                "no PR",
                "└ Fixed the flaky test",
            ]
        );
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
    fn short_folder_keeps_the_prefix() {
        let uuid = "1a2b3c4d-0000-4000-8000-000000000000";
        assert_eq!(short_folder(uuid), "1a2b3c4d");
        assert_eq!(short_folder(&format!("kara-{uuid}")), "kara-1a2b3c4d");
        assert_eq!(
            short_folder(&format!("auto-scout-{uuid}")),
            "auto-scout-1a2b3c4d"
        );
        assert_eq!(
            short_folder("karazhan-checkout-with-a-long-folder-name"),
            "karazhan-checkout-with-a-long-folder-name"
        );
        assert_eq!(short_folder("my-repo"), "my-repo");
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
            on_trigger: false,
            next_run,
            last_fired: None,
            last_outcome: None,
            last_outcome_at: None,
            waiting: 0,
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
        let hints = FooterBody::Hints(vec![("j/k".into(), "move"), ("⏎".into(), "attach")]);
        assert_eq!(
            text(footer_line(false, hints)),
            " NAV   j/k move  ⏎ attach "
        );
        assert_eq!(
            text(footer_line(true, FooterBody::Message("PR URL copied"))),
            " TERM   PR URL copied"
        );
    }

    fn rows_text(data: &ListData, rows: &[ListRow], selected: usize) -> Vec<String> {
        let mut grid = GridView::new();
        grid.selected = selected;
        buffer_lines(&draw_rows(
            &mut grid,
            data,
            rows,
            (40, rows.len() as u16 + 1),
        ))
    }

    fn sample() -> (Vec<ProjectInfo>, Vec<WorktreeView>) {
        let running = |p: &str, n: &str| WorktreeView {
            status: WorktreeStatus::Running,
            ..wv(p, n)
        };
        let failing = |p: &str, n: &str| WorktreeView {
            pr_status: PrStatus::ChecksFailing,
            ..wv(p, n)
        };
        (
            projs(&["alpha", "beta", "gamma"]),
            vec![
                wv("alpha", "a1"),
                running("alpha", "a2"),
                failing("gamma", "g1"),
                running("gamma", "g2"),
            ],
        )
    }

    #[test]
    fn rows_group_by_project_and_keep_empty_projects_in_the_full_list() {
        let (projects, wts) = sample();
        let rows = list_rows(
            &projects,
            &wts,
            Filter::All,
            &HashSet::new(),
            &HashSet::new(),
        );
        let header = |project, count| ListRow::Header {
            project,
            count,
            folded: false,
        };
        assert_eq!(
            rows,
            [
                header(0, 2),
                ListRow::Worktree(0, Tree::default()),
                ListRow::Worktree(1, Tree::default()),
                header(1, 0),
                ListRow::Empty("(no worktrees)"),
                header(2, 2),
                ListRow::Worktree(2, Tree::default()),
                ListRow::Worktree(3, Tree::default()),
            ]
        );
    }

    #[test]
    fn filtered_rows_keep_only_matching_worktrees_and_their_projects() {
        let (projects, wts) = sample();
        let running = list_rows(
            &projects,
            &wts,
            Filter::Running,
            &HashSet::new(),
            &HashSet::new(),
        );
        assert_eq!(
            selectable_rows(&running),
            [
                ListRow::Worktree(1, Tree::default()),
                ListRow::Worktree(3, Tree::default())
            ],
            "selection indexes map back to the right worktrees"
        );
        assert_eq!(running.len(), 4, "alpha and gamma headers only");
        let failing = list_rows(
            &projects,
            &wts,
            Filter::CiFailing,
            &HashSet::new(),
            &HashSet::new(),
        );
        assert_eq!(
            selectable_rows(&failing),
            [ListRow::Worktree(2, Tree::default())]
        );
        assert!(list_rows(
            &projects,
            &[],
            Filter::Running,
            &HashSet::new(),
            &HashSet::new()
        )
        .is_empty());
    }

    #[test]
    fn folded_project_is_one_selectable_header_with_its_count() {
        let (projects, wts) = sample();
        let folded = HashSet::from(["alpha".to_string()]);
        let rows = list_rows(&projects, &wts, Filter::All, &folded, &HashSet::new());
        assert_eq!(
            selectable_rows(&rows),
            [
                ListRow::Header {
                    project: 0,
                    count: 2,
                    folded: true
                },
                ListRow::Worktree(2, Tree::default()),
                ListRow::Worktree(3, Tree::default()),
            ]
        );
        let data = ListData {
            projects: &projects,
            worktrees: &wts,
            repos: &HashMap::new(),
            attention: &HashSet::new(),
            spinner_frame: 0,
            now: wts[0].updated_at,
            compact: true,
            filter: Filter::All,
        };
        let lines = rows_text(&data, &rows, 0);
        assert!(lines[0].starts_with("› ▸ alpha ───"), "{lines:?}");
        assert!(lines[1].starts_with("▾ beta ───"), "{lines:?}");
        let lines = rows_text(&data, &rows, 1);
        assert!(lines[0].starts_with("▸ alpha ───"), "{lines:?}");
        for line in &lines[..2] {
            assert_eq!(line.chars().count(), 40, "{line}");
            assert!(line.ends_with(" 2") || line.ends_with(" 0"), "{line}");
        }
    }

    #[test]
    fn empty_filtered_tab_says_so() {
        let (projects, _) = sample();
        let data = ListData {
            projects: &projects,
            worktrees: &[],
            repos: &HashMap::new(),
            attention: &HashSet::new(),
            spinner_frame: 0,
            now: Utc::now(),
            compact: false,
            filter: Filter::Running,
        };
        assert_eq!(rows_text(&data, &[], 0)[0], " No running worktrees.");
    }

    pub(crate) fn lineage() -> (Vec<ProjectInfo>, Vec<WorktreeView>) {
        let child = |p: &str, n: &str, parent: &str| WorktreeView {
            parent: Some(PathBuf::from(format!("/wt/core/{parent}"))),
            ..wv(p, n)
        };
        (
            projs(&["core", "web"]),
            vec![
                wv("core", "lead"),
                child("core", "orphan", "gone"),
                child("core", "child1", "lead"),
                child("core", "grand", "child1"),
                child("core", "child2", "lead"),
                child("web", "elsewhere", "lead"),
            ],
        )
    }

    #[test]
    fn children_follow_their_parent_and_orphans_stay_top_level() {
        let (projects, wts) = lineage();
        let rows = list_rows(
            &projects,
            &wts,
            Filter::All,
            &HashSet::new(),
            &HashSet::new(),
        );
        let t = |depth, guides, last, children| Tree {
            depth,
            guides,
            last,
            children,
            folded: false,
        };
        let header = |project, count| ListRow::Header {
            project,
            count,
            folded: false,
        };
        assert_eq!(
            rows,
            [
                header(0, 5),
                ListRow::Worktree(0, t(0, 0, false, 2)),
                ListRow::Worktree(2, t(1, 0, false, 1)),
                ListRow::Worktree(3, t(2, 1, true, 0)),
                ListRow::Worktree(4, t(1, 0, true, 0)),
                ListRow::Worktree(1, t(0, 0, false, 0)),
                header(1, 1),
                ListRow::Worktree(5, t(0, 0, false, 0)),
            ],
            "a parent in another project does not pull the row over"
        );

        let folded = HashSet::from([PathBuf::from("/wt/core/lead")]);
        let rows = list_rows(&projects, &wts, Filter::All, &HashSet::new(), &folded);
        assert_eq!(
            selectable_rows(&rows),
            [
                ListRow::Worktree(
                    0,
                    Tree {
                        folded: true,
                        ..t(0, 0, false, 2)
                    }
                ),
                ListRow::Worktree(1, Tree::default()),
                ListRow::Worktree(5, Tree::default()),
            ],
            "folded descendants are hidden, not moved to the top level"
        );

        let mut running = wts.clone();
        running[3].status = WorktreeStatus::Running;
        let rows = list_rows(
            &projects,
            &running,
            Filter::Running,
            &HashSet::new(),
            &folded,
        );
        assert_eq!(
            selectable_rows(&rows),
            [ListRow::Worktree(3, Tree::default())],
            "filtered tabs stay flat and ignore folds"
        );
    }

    #[test]
    fn a_parent_cycle_still_lists_every_worktree() {
        let mut a = wv("core", "a");
        a.parent = Some(PathBuf::from("/wt/core/b"));
        let mut b = wv("core", "b");
        b.parent = Some(PathBuf::from("/wt/core/a"));
        let rows = list_rows(
            &projs(&["core"]),
            &[a, b],
            Filter::All,
            &HashSet::new(),
            &HashSet::new(),
        );
        let mut listed: Vec<usize> = rows.iter().filter_map(ListRow::worktree).collect();
        listed.sort();
        assert_eq!(listed, [0, 1]);
    }

    #[test]
    fn deep_rows_cap_their_guides() {
        let deep = Tree {
            depth: 6,
            guides: 0b11100,
            last: true,
            children: 0,
            folded: false,
        };
        assert_eq!(deep.prefix(), "│ │ │ └ ");
        let mid = Tree {
            depth: 3,
            guides: 0b10,
            ..deep
        };
        assert_eq!(mid.prefix(), "  │ └ ");
        assert_eq!(Tree::default().prefix(), "");
        let not_last = Tree {
            depth: 2,
            guides: 1,
            last: false,
            ..deep
        };
        assert_eq!(not_last.continuation(), "│ │ ");
        assert_eq!(mid.continuation(), "  │   ");
        assert_eq!(Tree::default().continuation(), "");
    }

    #[test]
    fn nested_rows_render_connectors_and_child_counts() {
        let (projects, wts) = lineage();
        let mut folded = HashSet::new();
        for compact in [true, false] {
            let data = ListData {
                projects: &projects,
                worktrees: &wts,
                repos: &HashMap::new(),
                attention: &HashSet::new(),
                spinner_frame: 0,
                now: wts[0].updated_at,
                compact,
                filter: Filter::All,
            };
            let rows = list_rows(&projects, &wts, Filter::All, &HashSet::new(), &folded);
            let lines = rows_text(&data, &rows, 1);
            let names: Vec<&str> = lines[1..6]
                .iter()
                .map(|l| l.get(..26).unwrap_or(l).trim_end())
                .collect();
            assert_eq!(
                names,
                [
                    "  ● lead 2 ↓",
                    "› ├ ● child1 1 ↓",
                    "  │ └ ● grand",
                    "  └ ● child2",
                    "  ● orphan",
                ],
                "compact={compact}: {lines:?}"
            );
            for line in &lines[..7] {
                assert!(line.chars().count() <= 40, "{line}");
            }
            folded.insert(PathBuf::from("/wt/core/lead"));
            let rows = list_rows(&projects, &wts, Filter::All, &HashSet::new(), &folded);
            let lines = rows_text(&data, &rows, 0);
            assert!(lines[1].starts_with("› ● lead 2 ▸"), "{lines:?}");
            assert!(lines[2].starts_with("  ● orphan"), "{lines:?}");
            folded.clear();
        }
    }
}
