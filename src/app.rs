use anyhow::Result;
use chrono::{DateTime, Utc};
use crossterm::event::{
    DisableBracketedPaste, EnableBracketedPaste, Event, EventStream, KeyCode, KeyEvent,
    KeyModifiers,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use futures::StreamExt;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout};
use ratatui::widgets::{Block, Paragraph};
use ratatui::{Frame, Terminal};
use std::collections::{HashMap, HashSet};
use std::io::Stdout;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

use crate::client::SupervisorClient;
use crate::commands::{self, CommandId, NewWorktreeModal, Palette, WorktreeChoice};
use crate::config::Config;
use crate::ipc::{AutomationView, BuiltinKind, ClientMsg, ProjectInfo, TermCmd, WorktreeView};
use crate::ui::automations::{AutomationsData, AutomationsView};
use crate::ui::grid::{self, GridView, ListRow};
use crate::ui::keymap::{clamp_selection, Motion};
use crate::ui::library::{LibraryMode, LibraryView, SelectedPrompt};
use crate::ui::needs_you;
use crate::ui::tabs::{self, Tab, TabCounts};
use crate::ui::terminal::{grid_areas, key_to_bytes};
use crate::worktree::WorktreeStatus;

#[derive(Debug)]
pub enum AppEvent {
    Tick,
    #[allow(dead_code)] // reserved for background-task shutdown requests
    Quit,
    /// Full state snapshot from the daemon (handshake / Refresh / create / remove).
    Snapshot {
        /// Ordered projects (name + path); drives grid grouping, the project
        /// picker, and the per-project prompt stores in the library.
        projects: Vec<ProjectInfo>,
        worktrees: Vec<WorktreeView>,
    },
    /// Incremental status update for a single worktree from the daemon.
    WorktreeStatusChanged {
        worktree_path: PathBuf,
        status: WorktreeStatus,
        summary: Option<String>,
        /// Live agent action while Running (e.g. "Editing foo.rs").
        activity: Option<String>,
        /// Assistant turns so far in this run.
        turns: u32,
        /// Cumulative output tokens so far in this run.
        tokens: u64,
        /// Run start time; `Some` only while Running (drives the elapsed timer).
        run_started_at: Option<DateTime<Utc>>,
    },
    /// Non-fatal error surfaced by the daemon (gh failures, etc.).
    DaemonError {
        worktree_path: Option<PathBuf>,
        message: String,
    },
    /// The daemon connection dropped (daemon died or socket closed).
    DaemonDisconnected,
    /// The background watcher observed a change in a worktree's PR status.
    ///
    /// Emitted only by the daemon-side watcher → handled inside the daemon; the
    /// client never receives this variant, but the watcher → daemon channel is
    /// typed as `AppEvent`, so it stays defined here.
    PrStatusChanged {
        worktree_path: PathBuf,
        pr_status: crate::worktree::model::PrStatus,
        pr_number: Option<u64>,
        pr_url: Option<String>,
        pr_title: Option<String>,
        /// Count of UNRESOLVED PR review threads (open PRs only); `None` when no
        /// open PR or the count could not be fetched this tick.
        unresolved_comments: Option<u64>,
    },
    /// Full screen of the attached terminal session (see `SupervisorMsg::TermScreen`).
    TermScreen {
        worktree_path: PathBuf,
        slot: u8,
        rows: u16,
        cols: u16,
        bytes: Vec<u8>,
    },
    /// Screen diff for the attached terminal session.
    TermDiff {
        worktree_path: PathBuf,
        slot: u8,
        bytes: Vec<u8>,
    },
    /// Live terminal slots + bell attention for one worktree.
    TermSessions {
        worktree_path: PathBuf,
        slots: Vec<u8>,
        attention: bool,
    },
    /// Per-connection terminal error.
    TermError {
        worktree_path: PathBuf,
        message: String,
    },
    /// A newer release tag exists on GitHub (startup check).
    UpdateAvailable(String),
    Automations(Vec<AutomationView>),
    AutomationRun {
        name: String,
        outcome: crate::ipc::AutomationOutcome,
    },
}

/// Grid input sub-mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GridMode {
    /// Normal vim-motion navigation.
    Normal,
    /// Typing a free-text prompt to run against the selected worktree.
    PromptInput,
    /// Typing a new name for the selected worktree.
    NameInput,
}

/// Which side of the Grid view receives keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    /// The worktree grid (vim motions, commands).
    Nav,
    /// The terminal pane: every key except the prefix goes to the PTY.
    Term,
}

/// What a key resolves to after prefix handling (see [`route_key`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyAction {
    /// Forward the key to the PTY.
    Pty(KeyEvent),
    /// Forward a literal prefix key to the PTY (`prefix prefix`).
    PtyPrefix,
    FocusNav,
    FocusTerm,
    /// Create a session in the lowest free slot.
    Create,
    /// Kill the attached session.
    Kill,
    /// Switch to session slot `n` (1–9).
    Select(u8),
    /// Handle the key as a normal grid key.
    Nav(KeyEvent),
    /// Consume the key and do nothing.
    Swallow,
}

/// Route a key through the tmux-style prefix state machine.  `prefix` is the
/// letter of the Ctrl+letter prefix chord.  A pending prefix is cleared by
/// whatever key follows it.
pub fn route_key(focus: Focus, pending: &mut bool, key: KeyEvent, prefix: char) -> KeyAction {
    let is_prefix = key.code == KeyCode::Char(prefix) && key.modifiers == KeyModifiers::CONTROL;
    let term = focus == Focus::Term;
    if !std::mem::take(pending) {
        return if is_prefix {
            *pending = true;
            KeyAction::Swallow
        } else if term {
            KeyAction::Pty(key)
        } else if key.code == KeyCode::Enter {
            KeyAction::FocusTerm
        } else {
            KeyAction::Nav(key)
        };
    }
    if is_prefix {
        return if term {
            KeyAction::PtyPrefix
        } else {
            KeyAction::Swallow
        };
    }
    if key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
    {
        return KeyAction::Swallow;
    }
    match key.code {
        KeyCode::Char('h') if term => KeyAction::FocusNav,
        KeyCode::Char('l') => KeyAction::FocusTerm,
        KeyCode::Char('c') => KeyAction::Create,
        KeyCode::Char('x') if term => KeyAction::Kill,
        KeyCode::Char(ch @ '1'..='9') => KeyAction::Select(ch as u8 - b'0'),
        _ => KeyAction::Swallow,
    }
}

/// The worktree pending deletion, held while the (y/N) confirmation modal is open.
pub struct DeleteTarget {
    /// Canonical filesystem path of the worktree to delete.
    pub path: PathBuf,
    /// Human-facing name shown in the confirmation modal.
    pub name: String,
}

/// State held while the "new worktree from prompt" confirm modal is open.
pub struct ConfirmNewWorktree {
    pub project: String,
    pub slug: String,
    pub title: String,
    pub body: String,
}

impl ConfirmNewWorktree {
    fn from_selected(sp: SelectedPrompt) -> Self {
        Self {
            project: sp.project,
            slug: sp.slug,
            title: sp.title,
            body: sp.body,
        }
    }
}

pub struct App {
    pub running: bool,
    pub tab: Tab,
    event_rx: mpsc::Receiver<AppEvent>,
    library: LibraryView,
    grid: GridView,
    grid_mode: GridMode,
    prompt_input: String,
    /// Local cache of worktree views pushed by the daemon.
    worktrees: Vec<WorktreeView>,
    /// Authoritative ordered project list pushed by the daemon.  Drives grid
    /// grouping (so zero-worktree projects still get a header), the new-worktree
    /// modal's project picker, and the library's per-project prompt stores.
    projects: Vec<ProjectInfo>,
    /// Transient status message shown in the footer.
    /// Persists until replaced or explicitly cleared.
    status_message: Option<String>,
    /// Newer release tag, shown in the top bar until restart.
    update_available: Option<String>,
    /// Thin-client handle to the supervisor daemon.
    client: SupervisorClient,
    /// Loaded application config (prompt_dir + colors).
    #[allow(dead_code)] // retained for future color wiring
    config: Config,
    /// Whether the help overlay is currently shown.
    show_help: bool,
    /// Path of a prompt file queued to open in `$EDITOR` (set by the `e` key,
    /// drained by the run loop so the editor runs outside the event stream).
    pending_edit: Option<PathBuf>,
    /// Command palette modal; `Some` while open (Ctrl-P).  Intercepts all keys.
    palette: Option<Palette>,
    /// New-worktree modal; `Some` while open (`n` in Grid).  Intercepts all
    /// keys.  The modal itself owns project + choice selection.
    new_worktree: Option<NewWorktreeModal>,
    /// Add-project path input overlay; `Some` while open (`A`).  Holds the
    /// in-progress path string (prefilled with the cwd).  Intercepts all keys.
    add_project_input: Option<String>,
    /// Pending worktree deletion awaiting (y/N) confirmation.  `Some` while the
    /// confirmation modal is open; `None` otherwise.
    pending_delete: Option<DeleteTarget>,
    /// Pending "new worktree from prompt" awaiting (Y/n) confirmation.  `Some`
    /// while the modal is open; `None` otherwise.
    confirm_new_worktree: Option<ConfirmNewWorktree>,
    /// Monotonic counter advanced on every tick; drives the Running spinner
    /// animation.  Wraps harmlessly.
    spinner_frame: usize,
    list_width: u16,
    repos: HashMap<PathBuf, Option<String>>,
    automations: Vec<AutomationView>,
    automations_polled: Option<Instant>,
    dismissed: needs_you::Dismissed,
    automations_view: AutomationsView,
    rules: Vec<crate::scheduler::config::Automation>,
    config_path: Option<PathBuf>,
    rules_stamp: Option<crate::scheduler::Stamp>,
    /// Which Grid-view side receives keys.
    focus: Focus,
    /// The prefix key was pressed and the next key is a pane command.
    prefix_pending: bool,
    /// Letter of the Ctrl+letter terminal prefix (`a` → `^a`).
    prefix: char,
    /// Live terminal slots per worktree (from `TermSessions`).
    term_slots: HashMap<PathBuf, Vec<u8>>,
    /// Worktrees whose unwatched session rang the bell.
    attention: HashSet<PathBuf>,
    /// Slot last viewed per worktree; reattached on reselect.
    last_slot: HashMap<PathBuf, u8>,
    /// Session this connection views; slot `None` = awaiting a create reply.
    attached: Option<(PathBuf, Option<u8>)>,
    /// Local emulator fed only with daemon-synthesised frames.
    term: Option<vt100::Parser>,
    /// Inner (rows, cols) of the terminal pane, captured each draw.
    pane_inner: (u16, u16),
    /// Size last sent to the daemon for the attached session.
    sent_size: Option<(u16, u16)>,
}

impl App {
    pub fn new(
        event_rx: mpsc::Receiver<AppEvent>,
        config: Config,
        config_path: Option<PathBuf>,
        client: SupervisorClient,
    ) -> Self {
        // The library starts empty and fills per-project on the first Snapshot
        // (same as the grid) — prompts now live at <project>/.karazhan/prompts/.
        let library = LibraryView::new();
        let prefix = crate::config::parse_prefix(&config.terminal_prefix);
        let rules = crate::scheduler::config::compile(&config.automations);

        Self {
            running: true,
            tab: Tab::Worktrees,
            event_rx,
            library,
            grid: GridView::new(),
            grid_mode: GridMode::Normal,
            prompt_input: String::new(),
            worktrees: Vec::new(),
            projects: Vec::new(),
            status_message: None,
            update_available: None,
            client,
            config,
            show_help: false,
            pending_edit: None,
            palette: None,
            new_worktree: None,
            add_project_input: None,
            pending_delete: None,
            confirm_new_worktree: None,
            spinner_frame: 0,
            list_width: grid::DEFAULT_LIST_WIDTH,
            repos: HashMap::new(),
            automations: Vec::new(),
            automations_polled: None,
            dismissed: needs_you::Dismissed::new(),
            automations_view: AutomationsView::default(),
            rules,
            rules_stamp: config_path.as_deref().and_then(crate::scheduler::stamp),
            config_path,
            focus: Focus::Nav,
            prefix_pending: false,
            prefix,
            term_slots: HashMap::new(),
            attention: HashSet::new(),
            last_slot: HashMap::new(),
            attached: None,
            term: None,
            pane_inner: (24, 80),
            sent_size: None,
        }
    }

    /// Display form of the terminal prefix, e.g. `^a`.
    fn prefix_label(&self) -> String {
        format!("^{}", self.prefix)
    }

    /// Set the transient status message (replaces any previous message).
    pub fn set_status(&mut self, msg: impl Into<String>) {
        self.status_message = Some(msg.into());
    }

    pub async fn run(mut self, terminal: &mut Terminal<CrosstermBackend<Stdout>>) -> Result<()> {
        let mut crossterm_events = EventStream::new();

        while self.running {
            self.sync_attachment().await;
            self.poll_automations().await;
            terminal.draw(|frame| self.draw(frame))?;

            tokio::select! {
                maybe_event = crossterm_events.next() => {
                    match maybe_event {
                        Some(Ok(event)) => self.handle_crossterm_event(event).await,
                        Some(Err(e)) => {
                            tracing::error!("crossterm event error: {e}");
                        }
                        None => {
                            self.running = false;
                        }
                    }
                }
                maybe_app_event = self.event_rx.recv() => {
                    match maybe_app_event {
                        Some(event) => self.handle_app_event(event),
                        None => {
                            self.running = false;
                        }
                    }
                }
            }
            // Coalesce queued daemon events (e.g. a burst of frames) into one draw.
            while let Ok(event) = self.event_rx.try_recv() {
                self.handle_app_event(event);
            }

            // Open the external editor outside the select! so the EventStream's
            // stdin reader does not compete with the editor for terminal input.
            // The stream is dropped before launching and recreated afterwards.
            if let Some(path) = self.pending_edit.take() {
                drop(crossterm_events);
                self.run_editor(terminal, &path).await;
                crossterm_events = EventStream::new();
            }
        }

        // Clean quit: just drop the client (closing the socket).  The daemon
        // keeps running — agent sessions and the watcher survive.
        Ok(())
    }

    fn draw(&mut self, frame: &mut Frame) {
        let area = frame.area();
        needs_you::prune(&mut self.dismissed, &self.worktrees, &self.attention);
        let [top, main, bar] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .areas(area);
        frame.render_widget(self.tab_bar(top.width as usize), top);
        frame.render_widget(self.footer(), bar);
        let areas = grid_areas(main, self.list_width);
        let now = Utc::now();
        match self.tab {
            Tab::Library => {
                let preview = areas.detail.map_or(areas.pane, |d| d.union(areas.pane));
                self.library.render_tab(frame, areas.list, preview);
            }
            Tab::Automations => {
                let detail = areas.detail.map_or(areas.pane, |d| d.union(areas.pane));
                self.automations_view.render(
                    frame,
                    areas.list,
                    detail,
                    &AutomationsData {
                        automations: &self.automations,
                        rules: &self.rules,
                        worktrees: &self.worktrees,
                        compact: areas.detail.is_some(),
                        tz: chrono::Local,
                    },
                );
            }
            Tab::Worktrees | Tab::Running | Tab::NeedsYou | Tab::CiFailing => {
                let pane_area = areas.pane;
                let rows = self.rows();
                self.grid.render(
                    frame,
                    areas.list,
                    &grid::ListData {
                        projects: &self.projects,
                        worktrees: &self.worktrees,
                        repos: &self.repos,
                        attention: &self.attention,
                        spinner_frame: self.spinner_frame,
                        now,
                        compact: areas.detail.is_some(),
                        filter: self.tab.filter().unwrap_or(grid::Filter::All),
                    },
                    &rows,
                );
                if let (Some(detail), Some(wt)) = (areas.detail, self.selected_wt()) {
                    let is_root = self.projects.iter().any(|p| p.path == wt.path);
                    frame.render_widget(
                        Paragraph::new(grid::detail_lines(
                            wt,
                            is_root,
                            now,
                            self.spinner_frame,
                            detail.width as usize,
                        )),
                        detail,
                    );
                }

                let inner = Block::bordered().inner(pane_area);
                self.pane_inner = (inner.height, inner.width);
                match &self.attached {
                    Some((path, slot)) => crate::ui::terminal::render_term(
                        frame,
                        pane_area,
                        self.term.as_ref().map(|t| t.screen()),
                        &crate::ui::terminal::pane_title(
                            self.term_slots.get(path).map_or(&[], Vec::as_slice),
                            *slot,
                        ),
                        self.focus == Focus::Term,
                    ),
                    None => {
                        crate::ui::terminal::render_hint(frame, pane_area, &self.prefix_label())
                    }
                }
            }
        }

        // Render help overlay on top of whatever view is active.
        if self.show_help {
            crate::ui::help::render_help(frame, area, &self.prefix_label());
        }

        // Render the command palette on top of everything else.
        if let Some(palette) = &self.palette {
            crate::ui::palette::render_palette(frame, area, palette);
        }

        // Render the new-worktree modal last (above palette/help).
        if let Some(modal) = &self.new_worktree {
            crate::ui::palette::render_new_worktree(frame, area, modal);
        }

        // Render the add-project path input on top of everything.
        if let Some(input) = &self.add_project_input {
            crate::ui::palette::render_add_project(frame, area, input);
        }

        // Render the delete-confirmation modal last (topmost).
        if let Some(target) = &self.pending_delete {
            crate::ui::palette::render_confirm_delete(frame, area, &target.name);
        }

        // Render the new-worktree-from-prompt confirmation modal (topmost).
        if let Some(cnw) = &self.confirm_new_worktree {
            crate::ui::palette::render_confirm_new_worktree(frame, area, &cnw.title, &cnw.project);
        }
    }

    /// Suspend the TUI, run `$EDITOR <path>` against the terminal, then restore
    /// the TUI and reload the prompt library.  Falls back to `$VISUAL`.
    async fn run_editor(&mut self, terminal: &mut Terminal<CrosstermBackend<Stdout>>, path: &Path) {
        let editor = std::env::var("EDITOR")
            .or_else(|_| std::env::var("VISUAL"))
            .unwrap_or_default();
        let editor = editor.trim();
        let config = Config::config_path().as_deref() == Some(path);
        if editor.is_empty() {
            self.library.status = Some("set $EDITOR to edit prompts".to_string());
            self.status_message = self.library.status.clone().filter(|_| config);
            return;
        }

        // $EDITOR may carry arguments (e.g. "code -w"); the program is the first
        // whitespace-separated token, the rest are leading args before the path.
        let mut parts = editor.split_whitespace();
        let program = parts.next().unwrap_or(editor);
        let extra_args: Vec<&str> = parts.collect();

        // Leave the alternate screen + raw mode so the editor owns the terminal.
        let _ = disable_raw_mode();
        let _ = execute!(
            std::io::stdout(),
            DisableBracketedPaste,
            LeaveAlternateScreen
        );

        let status = tokio::process::Command::new(program)
            .args(&extra_args)
            .arg(path)
            .status()
            .await;

        // Re-enter the TUI.  The editor left the terminal in an unknown state
        // and ratatui caches the pre-edit frame, so a plain clear() can leave
        // stale cells.  Rebuild the Terminal from a fresh backend so its buffers
        // are empty and sized to the current screen, then force a full repaint.
        let _ = enable_raw_mode();
        let _ = execute!(
            std::io::stdout(),
            EnterAlternateScreen,
            EnableBracketedPaste
        );
        if let Ok(new_terminal) = Terminal::new(CrosstermBackend::new(std::io::stdout())) {
            *terminal = new_terminal;
        }
        let _ = terminal.clear();

        let msg = match status {
            Ok(s) if s.success() && config => {
                "config saved; the daemon applies it within 30s".into()
            }
            Ok(s) if s.success() => "prompt saved".to_string(),
            Ok(s) => format!("editor exited with status {s}"),
            Err(e) => format!("could not launch editor '{program}': {e}"),
        };
        if config {
            self.config = Config::load();
            self.rules = crate::scheduler::config::compile(&self.config.automations);
            self.status_message = Some(msg);
        } else {
            self.library.reload_keep_selection();
            self.library.status = Some(msg);
        }
    }

    // -----------------------------------------------------------------------
    // Footer
    // -----------------------------------------------------------------------

    fn tab_bar(&self, width: usize) -> ratatui::text::Line<'static> {
        let next_run = grid::next_automation(&self.automations).and_then(|a| {
            a.next_run.map(|t| {
                format!(
                    "⏱ next {} {}",
                    a.name,
                    t.with_timezone(&chrono::Local).format("%a %H:%M")
                )
            })
        });
        let update = self
            .update_available
            .as_ref()
            .map(|tag| format!("karazhan {tag} available"));
        let right: Vec<String> = next_run.into_iter().chain(update).collect();
        let count = |f: grid::Filter| self.worktrees.iter().filter(|w| f.matches(w)).count();
        let needs_you = needs_you::items(&self.worktrees, &self.attention, &self.dismissed).len();
        let counts = TabCounts([
            self.worktrees.len(),
            count(grid::Filter::Running),
            needs_you,
            count(grid::Filter::CiFailing),
            self.automations.len(),
            self.library.prompt_count(),
        ]);
        let right = (!right.is_empty()).then(|| right.join(" · "));
        tabs::tab_bar_line(self.tab, &counts, right.as_deref(), width)
    }

    fn footer(&self) -> ratatui::text::Line<'static> {
        let input = if self.tab == Tab::Library {
            match self.library.mode {
                LibraryMode::Filter => Some(format!("filter: {}█  Esc: clear", self.library.input)),
                LibraryMode::NewPromptProject => {
                    Some("pick a project for the new prompt  Enter: select  Esc: cancel".into())
                }
                LibraryMode::NewPrompt => Some(format!(
                    "new prompt title: {}█  Enter: confirm  Esc: cancel",
                    self.library.input
                )),
                LibraryMode::Normal => self.library.status.clone(),
            }
        } else {
            match self.grid_mode {
                GridMode::NameInput => Some(format!(
                    "rename worktree: {}█  Enter: save  Esc: cancel",
                    self.prompt_input
                )),
                GridMode::PromptInput => Some(format!(
                    "prompt: {}█  Enter: run  Esc: cancel",
                    self.prompt_input
                )),
                GridMode::Normal => None,
            }
        };
        let term = self.focus == Focus::Term;
        let body = match input.as_deref().or(self.status_message.as_deref()) {
            Some(msg) => grid::FooterBody::Message(msg),
            None => grid::FooterBody::Hints(tabs::hints(self.tab, term, &self.prefix_label())),
        };
        grid::footer_line(term, body)
    }

    fn list_tab(&self) -> bool {
        self.tab.has_terminal()
    }

    fn rows(&self) -> Vec<ListRow> {
        match self.tab.filter() {
            Some(f) => grid::list_rows(
                &self.projects,
                &self.worktrees,
                f,
                &self.grid.folded,
                &self.grid.folded_parents,
            ),
            None if self.tab == Tab::NeedsYou => needs_you::rows(&needs_you::items(
                &self.worktrees,
                &self.attention,
                &self.dismissed,
            )),
            None => Vec::new(),
        }
    }

    fn selected_row(&self) -> Option<ListRow> {
        grid::selectable_rows(&self.rows())
            .get(self.grid.selected)
            .copied()
    }

    fn selected_wt(&self) -> Option<&WorktreeView> {
        self.worktrees.get(self.selected_row()?.worktree()?)
    }

    fn set_tab(&mut self, tab: Tab) {
        if tab == Tab::Automations {
            self.automations_polled = None;
        }
        let path = self.selected_wt().map(|w| w.path.clone());
        self.tab = tab;
        self.focus = Focus::Nav;
        self.grid.selected = grid::selectable_rows(&self.rows())
            .iter()
            .position(|r| r.worktree().map(|i| &self.worktrees[i].path) == path.as_ref())
            .unwrap_or(0);
    }

    fn show_worktrees(&mut self) {
        if !self.list_tab() {
            self.set_tab(Tab::Worktrees);
        }
    }

    fn dismiss_selected(&mut self) {
        if let Some(ListRow::NeedsYou { idx, group }) = self.selected_row() {
            needs_you::dismiss(&mut self.dismissed, &self.worktrees[idx], group);
            let total = grid::selectable_rows(&self.rows()).len();
            self.grid.selected = clamp_selection(self.grid.selected, total);
        }
    }

    fn toggle_fold(&mut self) {
        if let Some(ListRow::Worktree(i, tree)) = self.selected_row() {
            if tree.children > 0 {
                let path = self.worktrees[i].path.clone();
                if !self.grid.folded_parents.remove(&path) {
                    self.grid.folded_parents.insert(path);
                }
                self.grid.selected = grid::selectable_rows(&self.rows())
                    .iter()
                    .position(|r| r.worktree() == Some(i))
                    .unwrap_or(0);
                return;
            }
        }
        let project = match self.selected_row() {
            Some(ListRow::Worktree(i, _)) => self.worktrees[i].project.clone(),
            Some(ListRow::Header { project, .. }) => self.projects[project].name.clone(),
            _ => return,
        };
        if !self.grid.folded.remove(&project) {
            self.grid.folded.insert(project.clone());
        }
        self.grid.selected = grid::selectable_rows(&self.rows())
            .iter()
            .position(|r| match *r {
                ListRow::Header { project: p, .. } => self.projects[p].name == project,
                ListRow::Worktree(i, _) => self.worktrees[i].project == project,
                _ => false,
            })
            .unwrap_or(0);
    }

    // -----------------------------------------------------------------------
    // Crossterm event routing
    // -----------------------------------------------------------------------

    async fn handle_crossterm_event(&mut self, event: Event) {
        if let Event::Paste(text) = event {
            self.handle_paste(text).await;
            return;
        }
        if let Event::Key(key) = event {
            // A focused terminal routes every key itself, ahead of Ctrl-C, so
            // Ctrl-C reaches the shell instead of quitting.
            if self.list_tab() && self.focus == Focus::Term {
                let action = route_key(self.focus, &mut self.prefix_pending, key, self.prefix);
                self.handle_key_action(action).await;
                return;
            }
            let KeyEvent {
                code, modifiers, ..
            } = key;

            // Ctrl-C always quits regardless of mode/view.  Daemon survives.
            if code == KeyCode::Char('c') && modifiers.contains(KeyModifiers::CONTROL) {
                tracing::info!("quit requested via Ctrl-C");
                self.running = false;
                return;
            }

            // Add-project input: while open it intercepts ALL keys (any view).
            if self.add_project_input.is_some() {
                self.handle_add_project_key(code).await;
                return;
            }

            // Command palette: while open it intercepts ALL keys.
            if self.palette.is_some() {
                self.handle_palette_key(code, modifiers).await;
                return;
            }

            // New-worktree modal: while open it intercepts ALL keys.
            if self.new_worktree.is_some() {
                self.handle_new_worktree_key(code, modifiers).await;
                return;
            }

            // Delete-confirmation modal: while open intercepts ALL keys.
            // Only y/Y confirms; everything else (including N/n/Esc) cancels.
            if self.pending_delete.is_some() {
                match code {
                    KeyCode::Char('y') | KeyCode::Char('Y') => {
                        if let Some(target) = self.pending_delete.take() {
                            self.client
                                .send(ClientMsg::RemoveWorktree {
                                    path: target.path,
                                    force: true,
                                })
                                .await;
                            self.set_status("deleting worktree…");
                        }
                    }
                    _ => {
                        self.pending_delete = None;
                        self.set_status("delete cancelled");
                    }
                }
                return;
            }

            // Confirm-new-worktree modal: while open intercepts ALL keys.
            // Enter/y/Y confirms (default YES); n/N/Esc cancels.
            if self.confirm_new_worktree.is_some() {
                match code {
                    KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => {
                        if let Some(cnw) = self.confirm_new_worktree.take() {
                            self.client
                                .send(ClientMsg::NewWorktree {
                                    project: cnw.project,
                                    prompt_slug: Some(cnw.slug),
                                    prompt_body: Some(cnw.body),
                                    parent: None,
                                })
                                .await;
                            self.set_status("creating worktree…");
                            self.show_worktrees();
                        }
                    }
                    KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                        self.confirm_new_worktree = None;
                        self.set_status("cancelled");
                    }
                    _ => {} // other keys: modal stays open
                }
                return;
            }

            // Help overlay: ? toggles it; Esc/q close it while open.
            if self.show_help {
                match code {
                    KeyCode::Char('?') | KeyCode::Esc | KeyCode::Char('q') => {
                        self.show_help = false;
                    }
                    _ => {}
                }
                return;
            }

            // Global `?` opens help from any view/mode.
            if code == KeyCode::Char('?') {
                self.prefix_pending = false;
                self.show_help = true;
                return;
            }

            // Global Ctrl-P opens the command palette — but only from Normal
            // modes, so it does not steal a character from an active text input.
            if code == KeyCode::Char('p') && modifiers.contains(KeyModifiers::CONTROL) {
                let in_input =
                    self.library.mode != LibraryMode::Normal || self.grid_mode != GridMode::Normal;
                if !in_input {
                    self.prefix_pending = false;
                    self.palette = Some(commands::Palette::open(self.tab != Tab::Library));
                    return;
                }
            }

            if self.tab == Tab::Library {
                self.handle_library_key(code, modifiers).await;
            } else if self.tab == Tab::Automations {
                self.handle_automations_key(code).await;
            } else {
                self.handle_grid_key(code, modifiers).await;
            }
        }
    }

    // -----------------------------------------------------------------------
    // Command palette
    // -----------------------------------------------------------------------

    /// Handle a key while the command palette is open.  The palette intercepts
    /// every key: navigation, query editing, run (Enter), cancel (Esc).
    async fn handle_palette_key(&mut self, code: KeyCode, modifiers: KeyModifiers) {
        let ctrl = modifiers.contains(KeyModifiers::CONTROL);

        // Ctrl-N / Ctrl-P move the cursor down / up.
        if ctrl {
            match code {
                KeyCode::Char('n') => {
                    if let Some(p) = self.palette.as_mut() {
                        p.move_cursor(1);
                    }
                    return;
                }
                KeyCode::Char('p') => {
                    if let Some(p) = self.palette.as_mut() {
                        p.move_cursor(-1);
                    }
                    return;
                }
                _ => {}
            }
        }

        match code {
            KeyCode::Esc => {
                self.palette = None;
            }
            KeyCode::Down => {
                if let Some(p) = self.palette.as_mut() {
                    p.move_cursor(1);
                }
            }
            KeyCode::Up => {
                if let Some(p) = self.palette.as_mut() {
                    p.move_cursor(-1);
                }
            }
            KeyCode::Enter => {
                let selected = self.palette.take().and_then(|p| p.selected());
                if let Some(id) = selected {
                    self.execute_command(id).await;
                }
            }
            KeyCode::Backspace => {
                if let Some(p) = self.palette.as_mut() {
                    p.query.pop();
                    p.refilter();
                }
            }
            KeyCode::Char(ch) if !ctrl => {
                if let Some(p) = self.palette.as_mut() {
                    p.query.push(ch);
                    p.refilter();
                }
            }
            _ => {}
        }
    }

    /// Handle a key while the new-worktree modal is open.  Mirrors the palette:
    /// navigation, query editing, create (Enter), cancel (Esc).
    async fn handle_new_worktree_key(&mut self, code: KeyCode, modifiers: KeyModifiers) {
        let ctrl = modifiers.contains(KeyModifiers::CONTROL);

        if ctrl {
            match code {
                KeyCode::Char('n') => {
                    if let Some(m) = self.new_worktree.as_mut() {
                        m.move_cursor(1);
                    }
                    return;
                }
                KeyCode::Char('p') => {
                    if let Some(m) = self.new_worktree.as_mut() {
                        m.move_cursor(-1);
                    }
                    return;
                }
                _ => {}
            }
        }

        match code {
            KeyCode::Esc => {
                // Esc in PickChoice (with a project step) goes back to the
                // project picker; otherwise it closes the modal.
                let went_back = self
                    .new_worktree
                    .as_mut()
                    .map(|m| m.back_to_project())
                    .unwrap_or(false);
                if !went_back {
                    self.new_worktree = None;
                }
            }
            KeyCode::Down => {
                if let Some(m) = self.new_worktree.as_mut() {
                    m.move_cursor(1);
                }
            }
            KeyCode::Up => {
                if let Some(m) = self.new_worktree.as_mut() {
                    m.move_cursor(-1);
                }
            }
            KeyCode::Enter => {
                self.new_worktree_enter().await;
            }
            KeyCode::Backspace => {
                if let Some(m) = self.new_worktree.as_mut() {
                    m.query.pop();
                    m.refilter();
                }
            }
            KeyCode::Char(ch) if !ctrl => {
                if let Some(m) = self.new_worktree.as_mut() {
                    m.query.push(ch);
                    m.refilter();
                }
            }
            _ => {}
        }
    }

    /// Handle `Enter` in the new-worktree modal: in `PickProject` advance to the
    /// choice phase; in `PickChoice` send `NewWorktree` and close.
    async fn new_worktree_enter(&mut self) {
        use commands::NewWorktreePhase;

        let phase = match self.new_worktree.as_ref() {
            Some(m) => m.phase(),
            None => return,
        };

        match phase {
            NewWorktreePhase::PickProject => {
                // Resolve the highlighted project's prompts, then advance the
                // modal into PickChoice scoped to ONLY that project's prompts.
                let picked = self
                    .new_worktree
                    .as_ref()
                    .and_then(|m| m.selected_project_row().map(str::to_string));
                if let Some(project) = picked {
                    let choices = self.library.prompts_for_project(&project);
                    if let Some(m) = self.new_worktree.as_mut() {
                        m.set_choices(choices);
                        m.advance_to_choice();
                    }
                }
            }
            NewWorktreePhase::PickChoice => {
                let modal = self.new_worktree.take();
                let Some(modal) = modal else { return };
                let project = modal.selected_project().map(str::to_string);
                let choice = modal.selected_choice().cloned();
                if let (Some(project), Some(choice)) = (project, choice) {
                    let (prompt_slug, prompt_body) = match choice {
                        WorktreeChoice::Blank => (None, None),
                        WorktreeChoice::Prompt { slug, body, .. } => (Some(slug), Some(body)),
                    };
                    self.client
                        .send(ClientMsg::NewWorktree {
                            project,
                            prompt_slug,
                            prompt_body,
                            parent: None,
                        })
                        .await;
                    self.set_status("creating worktree…");
                }
            }
        }
    }

    /// Handle a key while the add-project path input is open.  Enter submits the
    /// `AddProject` command with the typed path; Esc cancels; typing/Backspace
    /// edit the path.
    async fn handle_add_project_key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Esc => {
                self.add_project_input = None;
            }
            KeyCode::Enter => {
                if let Some(path) = self.add_project_input.take() {
                    let path = path.trim().to_string();
                    if path.is_empty() {
                        self.set_status("add project: empty path");
                    } else {
                        self.client
                            .send(ClientMsg::AddProject {
                                path: PathBuf::from(path),
                            })
                            .await;
                        self.set_status("adding project…");
                    }
                }
            }
            KeyCode::Backspace => {
                if let Some(s) = self.add_project_input.as_mut() {
                    s.pop();
                }
            }
            KeyCode::Char(ch) => {
                if let Some(s) = self.add_project_input.as_mut() {
                    s.push(ch);
                }
            }
            _ => {}
        }
    }

    /// Run a command.  Single implementation per command, shared by both the
    /// palette and the inline key handlers.
    ///
    /// The `match` is *exhaustive* (no wildcard): adding a [`CommandId`] variant
    /// without a handler here is a compile error, which is what forces every
    /// new command into the palette.
    async fn execute_command(&mut self, id: CommandId) {
        match id {
            CommandId::SwitchView => self.set_tab(self.tab.next()),
            CommandId::ToggleHelp => {
                self.show_help = !self.show_help;
            }
            CommandId::Quit => {
                tracing::info!("quit requested via command");
                self.running = false;
            }
            CommandId::StopDaemon => {
                tracing::info!("daemon shutdown requested via command");
                self.client.send(ClientMsg::Shutdown).await;
                self.running = false;
            }
            CommandId::NewPrompt => {
                self.set_tab(Tab::Library);
                self.library.enter_new_prompt();
            }
            CommandId::EditPrompt => {
                if self.tab == Tab::Library {
                    match self.library.selected_prompt_path() {
                        Some(path) => self.pending_edit = Some(path),
                        None => self.library.status = Some("no prompt selected".to_string()),
                    }
                } else {
                    self.set_status("edit prompt: switch to Library view first");
                }
            }
            CommandId::FilterPrompts => {
                self.set_tab(Tab::Library);
                self.library.enter_filter();
            }
            CommandId::RefreshWorktrees => {
                self.client.send(ClientMsg::Refresh).await;
                self.set_status("refreshing…");
            }
            CommandId::RefreshPrompts => {
                self.set_tab(Tab::Library);
                let before = self.library.prompt_count();
                self.library.reload_keep_selection();
                let after = self.library.prompt_count();
                let msg = match after.cmp(&before) {
                    std::cmp::Ordering::Greater => {
                        format!("prompts refreshed — {} new ({after} total)", after - before)
                    }
                    std::cmp::Ordering::Less => {
                        format!(
                            "prompts refreshed — {} removed ({after} total)",
                            before - after
                        )
                    }
                    std::cmp::Ordering::Equal => {
                        format!("prompts refreshed — no change ({after} total)")
                    }
                };
                self.library.status = Some(msg);
            }
            CommandId::RunCustomPrompt => {
                self.show_worktrees();
                if self.selected_worktree_path().is_some() {
                    self.grid_mode = GridMode::PromptInput;
                    self.prompt_input.clear();
                } else {
                    self.set_status("no worktree selected");
                }
            }
            CommandId::AddressPrComments => {
                self.show_worktrees();
                self.send_run_builtin(BuiltinKind::AddressPrComments).await;
            }
            CommandId::CheckCi => {
                self.show_worktrees();
                self.send_run_builtin(BuiltinKind::CheckCi).await;
            }
            CommandId::ResumeSession => {
                self.show_worktrees();
                self.send_resume_session().await;
            }
            CommandId::ToggleAutoContinue => {
                self.show_worktrees();
                self.send_toggle_auto_continue().await;
            }
            CommandId::NewWorktree => {
                self.show_worktrees();
                if self.projects.is_empty() {
                    self.set_status("add a project first (A)");
                } else {
                    // The modal owns project + choice selection.  With one
                    // project it opens straight to that project's choice list;
                    // with more it opens the project picker first and the
                    // choices are filled once a project is picked.
                    let names: Vec<String> = self.projects.iter().map(|p| p.name.clone()).collect();
                    let choices = if names.len() == 1 {
                        self.library.prompts_for_project(&names[0])
                    } else {
                        Vec::new()
                    };
                    self.new_worktree = Some(NewWorktreeModal::new(names, choices));
                }
            }
            CommandId::AddProject => {
                let cwd = std::env::current_dir()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default();
                self.add_project_input = Some(cwd);
            }
            CommandId::RenameWorktree => {
                self.show_worktrees();
                if self.selected_worktree_path().is_some() {
                    self.grid_mode = GridMode::NameInput;
                    self.prompt_input.clear();
                } else {
                    self.set_status("no worktree selected");
                }
            }
            CommandId::DeleteWorktree => {
                self.show_worktrees();
                if let Some(wt) = self.selected_wt() {
                    self.pending_delete = Some(DeleteTarget {
                        path: wt.path.clone(),
                        name: wt.name.clone(),
                    });
                } else {
                    self.set_status("no worktree selected");
                }
            }
            CommandId::OpenPr => {
                self.show_worktrees();
                match self.selected_wt() {
                    None => self.set_status("no worktree selected"),
                    Some(wt) => match &wt.pr_url {
                        None => self.set_status("no PR for this worktree"),
                        Some(url) => {
                            if let Err(e) = open::that(url) {
                                tracing::warn!("open PR in browser failed: {e}");
                                self.set_status(format!("could not open browser: {e}"));
                            }
                        }
                    },
                }
            }
            CommandId::CopyPrUrl => {
                self.show_worktrees();
                match self.selected_wt() {
                    None => self.set_status("no worktree selected"),
                    Some(wt) => match wt.pr_url.clone() {
                        None => self.set_status("no PR for this worktree"),
                        Some(url) => {
                            // Note: on X11/Wayland, arboard's clipboard contents may not
                            // survive after the process exits unless a clipboard manager
                            // holds them; while karazhan is running it works fine.
                            match arboard::Clipboard::new().and_then(|mut cb| cb.set_text(url)) {
                                Ok(()) => self.set_status("PR URL copied to clipboard"),
                                Err(e) => {
                                    tracing::warn!("clipboard error: {e}");
                                    self.set_status(format!("clipboard error: {e}"));
                                }
                            }
                        }
                    },
                }
            }
            CommandId::CopyPrUrlWithTitle => {
                self.show_worktrees();
                match self.selected_wt() {
                    None => self.set_status("no worktree selected"),
                    Some(wt) => match wt.pr_url.clone() {
                        None => self.set_status("no PR for this worktree"),
                        Some(url) => {
                            let text = match &wt.pr_title {
                                Some(t) => format!("{url} - {t}"),
                                None => url.clone(),
                            };
                            match arboard::Clipboard::new().and_then(|mut cb| cb.set_text(text)) {
                                Ok(()) => self.set_status("PR URL + title copied to clipboard"),
                                Err(e) => {
                                    tracing::warn!("clipboard error: {e}");
                                    self.set_status(format!("clipboard error: {e}"));
                                }
                            }
                        }
                    },
                }
            }
            CommandId::WidenDetail => {
                self.show_worktrees();
                self.adjust_list_width(-5);
            }
            CommandId::NarrowDetail => {
                self.show_worktrees();
                self.adjust_list_width(5);
            }
            CommandId::CopyResumeCommand => {
                self.show_worktrees();
                match self.selected_wt() {
                    None => self.set_status("no worktree selected"),
                    Some(wt) => {
                        let path = wt.path.display().to_string();
                        let bin = &self.config.claude_bin;
                        // `--resume <id>` when we know the session; else bare `-c`
                        // (most recent session in that directory).
                        let resume = match &wt.session_id {
                            Some(id) => format!("{bin} --resume {id}"),
                            None => format!("{bin} -c"),
                        };
                        let cmd = format!("cd '{path}' && {resume}");
                        match arboard::Clipboard::new().and_then(|mut cb| cb.set_text(cmd)) {
                            Ok(()) => {
                                self.set_status("resume command copied — paste it in a terminal")
                            }
                            Err(e) => {
                                tracing::warn!("clipboard error: {e}");
                                self.set_status(format!("clipboard error: {e}"));
                            }
                        }
                    }
                }
            }
            CommandId::NewWorktreeFromPrompt => match self.library.selected_prompt() {
                Some(sp) => {
                    self.confirm_new_worktree = Some(ConfirmNewWorktree::from_selected(sp));
                }
                None => {
                    self.set_status("no prompt selected");
                }
            },
        }
    }

    /// Filesystem path of the currently selected worktree, if any.
    fn selected_worktree_path(&self) -> Option<PathBuf> {
        self.selected_wt().map(|wt| wt.path.clone())
    }

    // -----------------------------------------------------------------------
    // Library key handling
    // -----------------------------------------------------------------------

    async fn handle_library_key(&mut self, code: KeyCode, _modifiers: KeyModifiers) {
        // Clear transient status on any keypress.
        self.status_message = None;
        self.library.status = None;

        if code == KeyCode::Tab {
            self.execute_command(CommandId::SwitchView).await;
            return;
        }
        if code == KeyCode::BackTab {
            self.set_tab(self.tab.prev());
            return;
        }

        match self.library.mode {
            LibraryMode::Normal => match code {
                KeyCode::Enter => self.execute_command(CommandId::NewWorktreeFromPrompt).await,
                KeyCode::Char('q') => self.execute_command(CommandId::Quit).await,
                KeyCode::Char('j') | KeyCode::Down => self.library.move_down(),
                KeyCode::Char('k') | KeyCode::Up => self.library.move_up(),
                KeyCode::Char('/') => self.execute_command(CommandId::FilterPrompts).await,
                KeyCode::Char('n') | KeyCode::Char('a') => {
                    self.execute_command(CommandId::NewPrompt).await
                }
                KeyCode::Char('e') => self.execute_command(CommandId::EditPrompt).await,
                KeyCode::Char('r') => self.execute_command(CommandId::RefreshPrompts).await,
                KeyCode::Char('A') => self.execute_command(CommandId::AddProject).await,
                _ => {}
            },
            LibraryMode::Filter => match code {
                KeyCode::Esc => self.library.clear_filter(),
                KeyCode::Backspace => self.library.filter_pop(),
                KeyCode::Char(ch) => self.library.filter_push(ch),
                _ => {}
            },
            LibraryMode::NewPromptProject => match code {
                KeyCode::Esc => self.library.cancel_input(),
                KeyCode::Enter => self.library.confirm_new_prompt_project(),
                KeyCode::Char('j') | KeyCode::Down => self.library.new_prompt_project_move(1),
                KeyCode::Char('k') | KeyCode::Up => self.library.new_prompt_project_move(-1),
                _ => {}
            },
            LibraryMode::NewPrompt => match code {
                KeyCode::Esc => self.library.cancel_input(),
                KeyCode::Enter => {
                    if let Err(e) = self.library.confirm_new_prompt() {
                        tracing::warn!("new prompt error: {e}");
                        self.library.status = Some(format!("error: {e}"));
                        self.library.cancel_input();
                    }
                }
                KeyCode::Backspace => self.library.new_prompt_pop(),
                KeyCode::Char(ch) => self.library.new_prompt_push(ch),
                _ => {}
            },
        }
    }

    async fn handle_automations_key(&mut self, code: KeyCode) {
        self.status_message = None;
        let total = self.automations.len();
        let view = &mut self.automations_view;
        match code {
            KeyCode::Tab => self.execute_command(CommandId::SwitchView).await,
            KeyCode::BackTab => self.set_tab(self.tab.prev()),
            KeyCode::Char('j') | KeyCode::Down => {
                view.selected = grid::move_in_list(view.selected, total, Motion::Down)
            }
            KeyCode::Char('k') | KeyCode::Up => {
                view.selected = grid::move_in_list(view.selected, total, Motion::Up)
            }
            KeyCode::Char('g') => view.selected = 0,
            KeyCode::Char('G') => view.selected = total.saturating_sub(1),
            KeyCode::Char('r') => {
                if let Some(a) = self.automations.get(view.selected) {
                    let name = a.name.clone();
                    self.set_status(format!("{name}: running…"));
                    self.client
                        .send(ClientMsg::RunAutomation {
                            name,
                            input: None,
                            key: None,
                        })
                        .await;
                }
            }
            KeyCode::Enter => self.open_latest_run(),
            KeyCode::Char('x') => self.toggle_automation(),
            KeyCode::Char('e') => match Config::config_path() {
                Some(path) => self.pending_edit = Some(path),
                None => self.set_status("no config path: set $HOME or $XDG_CONFIG_HOME"),
            },
            KeyCode::Char('A') => self.execute_command(CommandId::AddProject).await,
            KeyCode::Char('Q') => self.execute_command(CommandId::StopDaemon).await,
            KeyCode::Char('q') => self.execute_command(CommandId::Quit).await,
            _ => {}
        }
    }

    fn toggle_automation(&mut self) {
        let Some(a) = self.automations.get(self.automations_view.selected) else {
            return;
        };
        let Some(path) = self.config_path.clone() else {
            return self.set_status("no config path: set $HOME or $XDG_CONFIG_HOME");
        };
        let name = a.name.clone();
        let enabled = !crate::ui::automations::is_enabled(&self.rules, a);
        match crate::mcp::set_enabled(&path, &name, enabled) {
            Ok(msg) => {
                self.rules_stamp = None;
                self.refresh_rules();
                self.set_status(msg);
            }
            Err(why) => self.set_status(format!("{name}: {why}")),
        }
    }

    fn open_latest_run(&mut self) {
        let Some(a) = self.automations.get(self.automations_view.selected) else {
            return;
        };
        let Some(&idx) = crate::ui::automations::runs(&a.name, &self.worktrees).first() else {
            let msg = format!("{}: no runs yet", a.name);
            return self.set_status(msg);
        };
        self.grid.folded.remove(&self.worktrees[idx].project);
        self.set_tab(Tab::Worktrees);
        self.grid.selected = grid::selectable_rows(&self.rows())
            .iter()
            .position(|r| r.worktree() == Some(idx))
            .unwrap_or(0);
    }

    // -----------------------------------------------------------------------
    // Grid key handling
    // -----------------------------------------------------------------------

    async fn handle_grid_key(&mut self, code: KeyCode, modifiers: KeyModifiers) {
        // Name-input sub-mode intercepts all keys first.
        if self.grid_mode == GridMode::NameInput {
            match code {
                KeyCode::Esc => {
                    self.grid_mode = GridMode::Normal;
                    self.prompt_input.clear();
                }
                KeyCode::Enter => {
                    let name = std::mem::take(&mut self.prompt_input);
                    self.grid_mode = GridMode::Normal;
                    if !name.trim().is_empty() {
                        self.send_set_worktree_name(name).await;
                    }
                }
                KeyCode::Backspace => {
                    self.prompt_input.pop();
                }
                KeyCode::Char(ch) => self.prompt_input.push(ch),
                _ => {}
            }
            return;
        }

        // Prompt-input sub-mode intercepts all keys first.
        if self.grid_mode == GridMode::PromptInput {
            match code {
                KeyCode::Esc => {
                    self.grid_mode = GridMode::Normal;
                    self.prompt_input.clear();
                }
                KeyCode::Enter => {
                    let prompt = std::mem::take(&mut self.prompt_input);
                    self.grid_mode = GridMode::Normal;
                    if !prompt.trim().is_empty() {
                        self.send_run_prompt(prompt).await;
                    }
                }
                KeyCode::Backspace => {
                    self.prompt_input.pop();
                }
                KeyCode::Char(ch) => self.prompt_input.push(ch),
                _ => {}
            }
            return;
        }

        // Clear transient status on any grid key.
        self.status_message = None;

        // Prefix routing runs before every grid binding (Ctrl-a would
        // otherwise hit the modifier-blind `a`).
        let key = KeyEvent::new(code, modifiers);
        let (code, modifiers) =
            match route_key(self.focus, &mut self.prefix_pending, key, self.prefix) {
                KeyAction::Nav(key) => (key.code, key.modifiers),
                action => return self.handle_key_action(action).await,
            };

        if code == KeyCode::Tab {
            self.execute_command(CommandId::SwitchView).await;
            return;
        }
        if code == KeyCode::BackTab {
            self.set_tab(self.tab.prev());
            return;
        }

        if !self.list_tab() && !matches!(code, KeyCode::Char('q' | 'Q' | 'A' | 'r')) {
            return;
        }

        let total = grid::selectable_rows(&self.rows()).len();

        match code {
            KeyCode::Char(ch @ '0'..='9') => {
                let d = ch as u8 - b'0';
                self.grid.push_digit(d);
            }

            KeyCode::Char('j') | KeyCode::Down => {
                self.grid.clear_pending_count();
                self.grid.apply(Motion::Down, total);
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.grid.clear_pending_count();
                self.grid.apply(Motion::Up, total);
            }
            KeyCode::Char('g') => {
                self.grid.clear_pending_count();
                self.grid.apply(Motion::First, total);
            }
            KeyCode::Char('G') => {
                self.grid.apply(Motion::Last { count: None }, total);
            }

            KeyCode::Char('r') => {
                self.grid.clear_pending_count();
                self.execute_command(CommandId::RefreshWorktrees).await;
            }

            KeyCode::Char('z') => {
                self.grid.clear_pending_count();
                self.toggle_fold();
            }

            KeyCode::Char('x') => {
                self.grid.clear_pending_count();
                self.dismiss_selected();
            }

            KeyCode::Char('c') => {
                self.grid.clear_pending_count();
                self.execute_command(CommandId::RunCustomPrompt).await;
            }

            KeyCode::Char('p') => {
                self.grid.clear_pending_count();
                self.execute_command(CommandId::AddressPrComments).await;
            }

            KeyCode::Char('i') => {
                self.grid.clear_pending_count();
                self.execute_command(CommandId::CheckCi).await;
            }

            KeyCode::Char('a') => {
                self.grid.clear_pending_count();
                self.execute_command(CommandId::ToggleAutoContinue).await;
            }

            KeyCode::Char('n') => {
                self.grid.clear_pending_count();
                self.execute_command(CommandId::NewWorktree).await;
            }

            KeyCode::Char('N') => {
                self.grid.clear_pending_count();
                self.execute_command(CommandId::RenameWorktree).await;
            }

            KeyCode::Char('d') => {
                self.grid.clear_pending_count();
                self.execute_command(CommandId::DeleteWorktree).await;
            }

            KeyCode::Char('o') => {
                self.grid.clear_pending_count();
                self.execute_command(CommandId::OpenPr).await;
            }

            KeyCode::Char('y') => {
                self.grid.clear_pending_count();
                self.execute_command(CommandId::CopyPrUrl).await;
            }

            KeyCode::Char('Y') => {
                self.grid.clear_pending_count();
                self.execute_command(CommandId::CopyPrUrlWithTitle).await;
            }

            KeyCode::Char('R') => {
                self.grid.clear_pending_count();
                self.execute_command(CommandId::ResumeSession).await;
            }

            KeyCode::Char('s') => {
                self.grid.clear_pending_count();
                self.execute_command(CommandId::CopyResumeCommand).await;
            }

            KeyCode::Char('<') => {
                self.grid.clear_pending_count();
                if modifiers.contains(KeyModifiers::CONTROL) {
                    self.adjust_list_width(-1);
                } else {
                    self.execute_command(CommandId::WidenDetail).await;
                }
            }
            KeyCode::Char('>') => {
                self.grid.clear_pending_count();
                if modifiers.contains(KeyModifiers::CONTROL) {
                    self.adjust_list_width(1);
                } else {
                    self.execute_command(CommandId::NarrowDetail).await;
                }
            }

            KeyCode::Char('A') => {
                self.grid.clear_pending_count();
                self.execute_command(CommandId::AddProject).await;
            }

            // Shift-Q stops the daemon entirely (sessions + watcher), then quits.
            KeyCode::Char('Q') => {
                self.grid.clear_pending_count();
                self.execute_command(CommandId::StopDaemon).await;
            }

            KeyCode::Char('q') => {
                self.grid.clear_pending_count();
                self.execute_command(CommandId::Quit).await;
            }

            _ => {
                self.grid.clear_pending_count();
            }
        }
    }

    /// Act on a routed terminal-pane key.
    async fn handle_key_action(&mut self, action: KeyAction) {
        match action {
            KeyAction::FocusNav => self.focus = Focus::Nav,
            KeyAction::FocusTerm => self.focus_term(),
            KeyAction::Select(n) => match self.selected_worktree_path() {
                Some(path) if self.term_slots.get(&path).is_some_and(|s| s.contains(&n)) => {
                    self.last_slot.insert(path, n);
                }
                _ => self.set_status(format!("no session {n}")),
            },
            KeyAction::Create => {
                let Some(path) = self.selected_worktree_path() else {
                    self.set_status("no worktree selected");
                    return;
                };
                let (rows, cols) = self.pane_inner;
                self.client
                    .send(ClientMsg::Term(TermCmd::Attach {
                        worktree_path: path.clone(),
                        slot: None,
                        rows,
                        cols,
                    }))
                    .await;
                self.attached = Some((path, None));
                self.term = None;
                self.sent_size = Some(self.pane_inner);
            }
            KeyAction::Kill => {
                if let Some((worktree_path, Some(slot))) = self.attached.clone() {
                    self.client
                        .send(ClientMsg::Term(TermCmd::Kill {
                            worktree_path,
                            slot,
                        }))
                        .await;
                }
            }
            KeyAction::Pty(key) => {
                let app_cursor = self
                    .term
                    .as_ref()
                    .is_some_and(|t| t.screen().application_cursor());
                self.send_input(key_to_bytes(key, app_cursor)).await;
            }
            KeyAction::PtyPrefix => {
                let prefix = KeyEvent::new(KeyCode::Char(self.prefix), KeyModifiers::CONTROL);
                self.send_input(key_to_bytes(prefix, false)).await;
            }
            KeyAction::Nav(_) | KeyAction::Swallow => {}
        }
    }

    async fn send_input(&mut self, bytes: Vec<u8>) {
        if !bytes.is_empty() {
            self.client
                .send(ClientMsg::Term(TermCmd::Input(bytes)))
                .await;
        }
    }

    /// A paste goes to the focused terminal (bracketed if the inner app asked
    /// for it) or to the active text input; anywhere else it is dropped, so
    /// pasted text never runs grid or library commands.
    async fn handle_paste(&mut self, text: String) {
        if self.list_tab() && self.focus == Focus::Term {
            let text = text.replace("\r\n", "\n").replace('\n', "\r");
            let bracketed = self
                .term
                .as_ref()
                .is_some_and(|t| t.screen().bracketed_paste());
            let bytes = if bracketed {
                format!("\x1b[200~{text}\x1b[201~")
            } else {
                text
            };
            self.send_input(bytes.into_bytes()).await;
        } else if self.key_text_input() {
            // These inputs edit on keys: replay the paste as typed keys, and
            // stop if one (e.g. Enter) closes the input.
            for ch in text.replace("\r\n", "\n").chars() {
                if !self.key_text_input() {
                    break;
                }
                let code = match ch {
                    '\n' | '\r' => KeyCode::Enter,
                    ch => KeyCode::Char(ch),
                };
                let key = KeyEvent::new(code, KeyModifiers::NONE);
                Box::pin(self.handle_crossterm_event(Event::Key(key))).await;
            }
        } else if self.list_tab()
            && matches!(self.grid_mode, GridMode::PromptInput | GridMode::NameInput)
        {
            self.prompt_input.push_str(&text);
        }
    }

    /// A text input that edits through key events is open.
    fn key_text_input(&self) -> bool {
        self.add_project_input.is_some()
            || self.palette.is_some()
            || self.new_worktree.is_some()
            || (self.tab == Tab::Library
                && matches!(
                    self.library.mode,
                    LibraryMode::Filter | LibraryMode::NewPrompt
                ))
    }

    /// Focus the terminal pane, but only onto a live session, so a dead pane
    /// can never swallow Ctrl-C.
    fn focus_term(&mut self) {
        if matches!(self.attached, Some((_, Some(_)))) {
            self.focus = Focus::Term;
        } else {
            let msg = format!("no session — press {} c to create one", self.prefix_label());
            self.set_status(msg);
        }
    }

    /// Point this connection at the selected worktree's session (its last
    /// viewed slot, else its lowest live one), and keep the daemon told of the
    /// pane size.  Runs before every draw; never overrides a pending create.
    async fn sync_attachment(&mut self) {
        if matches!(self.attached, Some((_, None))) {
            return;
        }
        let desired = self
            .selected_worktree_path()
            .filter(|_| self.list_tab())
            .and_then(|path| {
                let slots = self.term_slots.get(&path)?;
                let slot = self
                    .last_slot
                    .get(&path)
                    .filter(|s| slots.contains(s))
                    .or(slots.first())?;
                Some((path, Some(*slot)))
            });
        let (rows, cols) = self.pane_inner;
        if desired != self.attached {
            let cmd = match &desired {
                Some((path, slot)) => TermCmd::Attach {
                    worktree_path: path.clone(),
                    slot: *slot,
                    rows,
                    cols,
                },
                None => TermCmd::Detach,
            };
            self.client.send(ClientMsg::Term(cmd)).await;
            self.sent_size = desired.as_ref().map(|_| self.pane_inner);
            self.attached = desired;
            self.term = None;
        } else if self.attached.is_some() && self.sent_size != Some(self.pane_inner) {
            self.client
                .send(ClientMsg::Term(TermCmd::Resize { rows, cols }))
                .await;
            self.sent_size = Some(self.pane_inner);
        }
        if self.attached.is_none() {
            self.focus = Focus::Nav;
        }
    }

    // -----------------------------------------------------------------------
    // Command senders (client → daemon)
    // -----------------------------------------------------------------------

    async fn send_run_prompt(&mut self, prompt: String) {
        let Some(wt) = self.selected_wt() else {
            return;
        };
        let worktree_path = wt.path.clone();
        self.client
            .send(ClientMsg::RunPrompt {
                worktree_path,
                prompt,
            })
            .await;
    }

    async fn send_run_builtin(&mut self, kind: BuiltinKind) {
        let Some(wt) = self.selected_wt() else {
            return;
        };
        let worktree_path = wt.path.clone();
        self.client
            .send(ClientMsg::RunBuiltin {
                worktree_path,
                kind,
            })
            .await;
    }

    /// Ask the daemon to resume the selected worktree's session (`R`).
    async fn send_resume_session(&mut self) {
        let Some(wt) = self.selected_wt() else {
            return;
        };
        let worktree_path = wt.path.clone();
        self.client
            .send(ClientMsg::ResumeSession { worktree_path })
            .await;
        self.set_status("resuming session…");
    }

    fn adjust_list_width(&mut self, delta: i16) {
        self.list_width = (self.list_width as i16 + delta)
            .clamp(grid::MIN_LIST_WIDTH as i16, grid::MAX_LIST_WIDTH as i16)
            as u16;
        self.set_status(format!("list width: {}", self.list_width));
    }

    async fn poll_automations(&mut self) {
        if self
            .automations_polled
            .is_some_and(|t| t.elapsed() < Duration::from_secs(60))
        {
            return;
        }
        self.automations_polled = Some(Instant::now());
        self.client.send(ClientMsg::ListAutomations).await;
    }

    async fn send_set_worktree_name(&mut self, name: String) {
        let Some(wt) = self.selected_wt() else {
            return;
        };
        let worktree_path = wt.path.clone();
        self.client
            .send(ClientMsg::SetWorktreeName {
                worktree_path,
                name,
            })
            .await;
    }

    async fn send_toggle_auto_continue(&mut self) {
        let Some(wt) = self.selected_wt() else {
            return;
        };
        let worktree_path = wt.path.clone();
        let enabled = !wt.auto_continue_on_merge;
        self.client
            .send(ClientMsg::SetAutoContinue {
                worktree_path,
                enabled,
            })
            .await;
        let label = if enabled { "on" } else { "off" };
        self.set_status(format!("auto-continue: {label}"));
    }

    // -----------------------------------------------------------------------
    // App event handler (daemon → client)
    // -----------------------------------------------------------------------

    /// DISCLAIMER: a config that fails to parse keeps the old rules without a
    /// message, because the daemon already reports it.
    fn refresh_rules(&mut self) {
        let Some(path) = self.config_path.as_deref() else {
            return;
        };
        let stamp = crate::scheduler::stamp(path);
        if stamp.is_none() || stamp == self.rules_stamp {
            return;
        }
        self.rules_stamp = stamp;
        let parsed = std::fs::read_to_string(path)
            .map_err(|e| e.to_string())
            .and_then(|text| crate::scheduler::config::parse_strict(&text));
        if let Ok(rules) = parsed {
            self.rules = rules;
        }
    }

    fn handle_app_event(&mut self, event: AppEvent) {
        match event {
            AppEvent::Quit => {
                self.running = false;
            }
            AppEvent::Tick => {
                self.spinner_frame = self.spinner_frame.wrapping_add(1);
            }
            AppEvent::Snapshot {
                projects,
                worktrees,
            } => {
                for p in &projects {
                    self.repos.entry(p.path.clone()).or_insert_with(|| {
                        crate::projects::git_owner_repo(&p.path).map(|(o, r)| format!("{o}/{r}"))
                    });
                }
                self.projects = projects;
                // Rebuild the library's per-project prompt stores from the new
                // project list (reads <project>/.karazhan/prompts/ per project).
                self.library.set_projects(&self.projects);
                self.worktrees = worktrees;
                let total = grid::selectable_rows(&self.rows()).len();
                self.grid.selected = clamp_selection(self.grid.selected, total);
            }
            AppEvent::WorktreeStatusChanged {
                worktree_path,
                status,
                summary,
                activity,
                turns,
                tokens,
                run_started_at,
            } => {
                if let Some(view) = self.worktrees.iter_mut().find(|w| w.path == worktree_path) {
                    view.status = status;
                    if summary.is_some() {
                        view.last_summary = summary;
                    }
                    view.activity = activity;
                    view.turns = turns;
                    view.tokens = tokens;
                    view.run_started_at = run_started_at;
                }
            }
            AppEvent::DaemonError {
                worktree_path,
                message,
            } => {
                match &worktree_path {
                    Some(p) => {
                        tracing::warn!(worktree = %p.display(), "daemon error: {message}")
                    }
                    None => tracing::warn!("daemon error: {message}"),
                }
                self.set_status(format!("error: {message}"));
            }
            AppEvent::DaemonDisconnected => {
                tracing::warn!("daemon disconnected");
                self.set_status("daemon disconnected — restart karazhan to reconnect");
                self.term_slots.clear();
                self.attention.clear();
                self.last_slot.clear();
                self.attached = None;
                self.term = None;
                self.sent_size = None;
                self.focus = Focus::Nav;
            }
            // Watcher-only variant the client never receives.
            AppEvent::PrStatusChanged { .. } => {}
            AppEvent::TermScreen {
                worktree_path,
                slot,
                rows,
                cols,
                bytes,
            } => {
                // A pending create takes the first screen for its path as the
                // reply; otherwise a mismatch is a desync (see `desynced`).
                let Some((path, want)) = &self.attached else {
                    return;
                };
                if *path != worktree_path {
                    if want.is_some() {
                        self.desynced();
                    }
                    return;
                }
                match want {
                    Some(w) if *w != slot => return self.desynced(),
                    Some(_) => {}
                    // Focus the new session unless an overlay or input owns keys.
                    None => {
                        let busy = !self.list_tab()
                            || self.grid_mode != GridMode::Normal
                            || self.show_help
                            || self.palette.is_some()
                            || self.new_worktree.is_some()
                            || self.add_project_input.is_some()
                            || self.pending_delete.is_some()
                            || self.confirm_new_worktree.is_some();
                        if !busy {
                            self.focus = Focus::Term;
                        }
                    }
                }
                let mut parser = vt100::Parser::new(rows, cols, 0);
                parser.process(&bytes);
                self.term = Some(parser);
                self.last_slot.insert(worktree_path.clone(), slot);
                self.attached = Some((worktree_path, Some(slot)));
            }
            AppEvent::TermDiff {
                worktree_path,
                slot,
                bytes,
            } => {
                // During a pending create a diff is a stale frame: drop it.
                match &self.attached {
                    Some((path, Some(s))) if *path == worktree_path && *s == slot => {
                        if let Some(term) = self.term.as_mut() {
                            term.process(&bytes);
                        }
                    }
                    Some((_, Some(_))) => self.desynced(),
                    _ => {}
                }
            }
            AppEvent::TermSessions {
                worktree_path,
                slots,
                attention,
            } => {
                if attention {
                    self.attention.insert(worktree_path.clone());
                } else {
                    self.attention.remove(&worktree_path);
                }
                // The attached session exited or was killed: drop it, and let
                // sync_attachment pick the next slot.
                if let Some((path, Some(slot))) = &self.attached {
                    if *path == worktree_path && !slots.contains(slot) {
                        self.attached = None;
                        self.term = None;
                    }
                }
                if slots.is_empty() {
                    self.term_slots.remove(&worktree_path);
                } else {
                    self.term_slots.insert(worktree_path, slots);
                }
            }
            AppEvent::TermError {
                worktree_path,
                message,
            } => {
                if self.attached == Some((worktree_path, None)) {
                    self.attached = None;
                }
                self.set_status(message);
            }
            AppEvent::UpdateAvailable(tag) => self.update_available = Some(tag),
            AppEvent::Automations(automations) => {
                self.automations = automations;
                self.refresh_rules();
            }
            AppEvent::AutomationRun { name, outcome } => {
                self.set_status(format!("{name}: {outcome}"));
                self.automations_polled = None;
            }
        }
    }

    // -----------------------------------------------------------------------
    // Helpers
    // -----------------------------------------------------------------------

    /// A frame for another session arrived while attached: the daemon's view
    /// and ours disagree (e.g. a stale screen was taken as a create reply).
    /// Drop the attachment so `sync_attachment` re-sends `Attach`; frames for
    /// that attach match, so this settles once in-flight frames drain.
    fn desynced(&mut self) {
        self.attached = None;
        self.term = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(ch: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
    }

    /// Route `k` with the prefix already pending.
    fn after_prefix(focus: Focus, k: KeyEvent) -> KeyAction {
        route_key(focus, &mut true, k, 'a')
    }

    fn grid_app() -> (App, mpsc::Receiver<ClientMsg>) {
        let (client, rx) = SupervisorClient::test_pair();
        let (_tx, event_rx) = mpsc::channel(1);
        let mut app = App::new(event_rx, Config::default(), None, client);
        app.tab = Tab::Worktrees;
        (app, rx)
    }

    #[test]
    fn automations_poll_reloads_rules_when_the_config_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let entry = |name: &str| {
            format!("[[automations]]\nname = \"{name}\"\nproject = \"p\"\nprompt = \"x\"\nat = [\"09:00\"]\n")
        };
        std::fs::write(&path, entry("scout")).unwrap();
        let (client, _rx) = SupervisorClient::test_pair();
        let (_tx, event_rx) = mpsc::channel(1);
        let mut app = App::new(event_rx, Config::default(), Some(path.clone()), client);
        let names = |app: &App| app.rules.iter().map(|r| r.name.clone()).collect::<Vec<_>>();

        app.handle_app_event(AppEvent::Automations(Vec::new()));
        assert!(
            names(&app).is_empty(),
            "the stamp taken at startup counts as loaded"
        );

        std::fs::write(&path, entry("scout") + "\n" + &entry("nightly")).unwrap();
        app.handle_app_event(AppEvent::Automations(Vec::new()));
        assert_eq!(names(&app), ["scout", "nightly"]);

        std::fs::write(&path, entry("scout") + "days = [\"funday\"]\n").unwrap();
        app.handle_app_event(AppEvent::Automations(Vec::new()));
        assert_eq!(
            names(&app),
            ["scout", "nightly"],
            "a bad config keeps the old rules"
        );
        assert_eq!(
            app.status_message, None,
            "the daemon reports it, not the TUI"
        );
    }

    #[tokio::test]
    async fn x_toggles_the_selected_automation_in_the_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let config = "# mine\n[[automations]]\nname = \"scout\"\nproject = \"p\"\nprompt = \"x\"\nat = [\"09:00\"]\n";
        std::fs::write(&path, config).unwrap();
        let (client, _rx) = SupervisorClient::test_pair();
        let (_tx, event_rx) = mpsc::channel(1);
        let mut app = App::new(event_rx, Config::default(), Some(path.clone()), client);
        app.tab = Tab::Automations;
        app.automations = vec![crate::ipc::AutomationView {
            name: "scout".into(),
            project: "p".into(),
            enabled: true,
            on_trigger: false,
            next_run: None,
            last_fired: None,
            last_outcome: None,
            last_outcome_at: None,
            waiting: 0,
        }];

        app.handle_automations_key(KeyCode::Char('x')).await;
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("{config}enabled = false\n")
        );
        assert!(!app.rules[0].enabled, "rules refresh right after the write");
        assert_eq!(
            app.status_message.as_deref(),
            Some("scout disabled — the daemon applies it within 30s")
        );

        app.handle_automations_key(KeyCode::Char('x')).await;
        assert!(app.rules[0].enabled);
        assert_eq!(
            app.status_message.as_deref(),
            Some("scout enabled — the daemon applies it within 30s")
        );
    }

    #[tokio::test]
    async fn ctrl_c_forwarded_when_term_focused() {
        let mut pending = false;
        assert_eq!(
            route_key(Focus::Term, &mut pending, ctrl('c'), 'a'),
            KeyAction::Pty(ctrl('c'))
        );

        let (mut app, _rx) = grid_app();
        app.focus = Focus::Term;
        app.handle_crossterm_event(Event::Key(ctrl('c'))).await;
        assert!(
            app.running,
            "Ctrl-C must not quit while the terminal is focused"
        );
    }

    #[test]
    fn prefix_prefix_literal_only_in_term() {
        assert_eq!(after_prefix(Focus::Term, ctrl('a')), KeyAction::PtyPrefix);
        assert_eq!(after_prefix(Focus::Nav, ctrl('a')), KeyAction::Swallow);
    }

    #[test]
    fn prefix_h_focuses_nav() {
        let h = key(KeyCode::Char('h'));
        assert_eq!(after_prefix(Focus::Term, h), KeyAction::FocusNav);
        assert_eq!(after_prefix(Focus::Nav, h), KeyAction::Swallow);
        let l = key(KeyCode::Char('l'));
        assert_eq!(after_prefix(Focus::Term, l), KeyAction::FocusTerm);
        assert_eq!(after_prefix(Focus::Nav, l), KeyAction::FocusTerm);
        let c = key(KeyCode::Char('c'));
        assert_eq!(after_prefix(Focus::Term, c), KeyAction::Create);
        assert_eq!(after_prefix(Focus::Nav, c), KeyAction::Create);
        let three = key(KeyCode::Char('3'));
        assert_eq!(after_prefix(Focus::Term, three), KeyAction::Select(3));
        assert_eq!(after_prefix(Focus::Nav, three), KeyAction::Select(3));
    }

    #[test]
    fn prefix_x_ignored_in_nav() {
        let x = key(KeyCode::Char('x'));
        assert_eq!(after_prefix(Focus::Nav, x), KeyAction::Swallow);
        assert_eq!(after_prefix(Focus::Term, x), KeyAction::Kill);
    }

    #[test]
    fn unknown_prefix_key_swallowed() {
        for focus in [Focus::Nav, Focus::Term] {
            for k in [key(KeyCode::Char('z')), key(KeyCode::Char('0')), ctrl('c')] {
                assert_eq!(
                    after_prefix(focus, k),
                    KeyAction::Swallow,
                    "{focus:?} {k:?}"
                );
            }
        }
    }

    #[test]
    fn pending_cleared_after_any_key() {
        for focus in [Focus::Nav, Focus::Term] {
            let mut pending = false;
            assert_eq!(
                route_key(focus, &mut pending, ctrl('a'), 'a'),
                KeyAction::Swallow
            );
            assert!(pending);
            for k in [
                key(KeyCode::Char('z')),
                key(KeyCode::Char('c')),
                ctrl('a'),
                key(KeyCode::Enter),
            ] {
                pending = true;
                route_key(focus, &mut pending, k, 'a');
                assert!(!pending, "{focus:?} {k:?}");
            }
        }
        // Without a pending prefix, plain keys pass straight through.
        let mut pending = false;
        let j = key(KeyCode::Char('j'));
        assert_eq!(
            route_key(Focus::Nav, &mut pending, j, 'a'),
            KeyAction::Nav(j)
        );
        assert_eq!(
            route_key(Focus::Term, &mut pending, j, 'a'),
            KeyAction::Pty(j)
        );
    }

    #[tokio::test]
    async fn enter_without_session_stays_nav_with_hint() {
        let (mut app, mut rx) = grid_app();
        app.handle_crossterm_event(Event::Key(key(KeyCode::Enter)))
            .await;
        assert_eq!(app.focus, Focus::Nav);
        assert_eq!(
            app.status_message.as_deref(),
            Some("no session — press ^a c to create one")
        );
        assert!(rx.try_recv().is_err(), "nothing is sent to the daemon");
    }

    /// A Grid app with one selected worktree at `/wt/p/a`.
    fn app_with_worktree() -> (App, mpsc::Receiver<ClientMsg>, PathBuf) {
        let (mut app, rx) = grid_app();
        let wt = crate::ui::grid::tests::wv("p", "a");
        let path = wt.path.clone();
        app.projects = crate::ui::grid::tests::projs(&["p"]);
        app.worktrees = vec![wt];
        (app, rx, path)
    }

    fn sessions(path: &Path, slots: &[u8]) -> AppEvent {
        AppEvent::TermSessions {
            worktree_path: path.to_path_buf(),
            slots: slots.to_vec(),
            attention: false,
        }
    }

    fn screen(path: &Path, slot: u8) -> AppEvent {
        AppEvent::TermScreen {
            worktree_path: path.to_path_buf(),
            slot,
            rows: 24,
            cols: 80,
            bytes: b"hi".to_vec(),
        }
    }

    #[tokio::test]
    async fn prefix_c_sends_create_then_focuses_on_reply() {
        let (mut app, mut rx, path) = app_with_worktree();
        app.handle_crossterm_event(Event::Key(ctrl('a'))).await;
        app.handle_crossterm_event(Event::Key(key(KeyCode::Char('c'))))
            .await;
        match rx.try_recv() {
            Ok(ClientMsg::Term(TermCmd::Attach {
                worktree_path,
                slot: None,
                ..
            })) => assert_eq!(worktree_path, path),
            other => panic!("expected a create Attach, got {other:?}"),
        }
        assert_eq!(app.focus, Focus::Nav, "focus waits for the reply");

        app.handle_app_event(screen(&path, 1));
        assert_eq!(app.focus, Focus::Term);
        assert_eq!(app.attached, Some((path.clone(), Some(1))));
        assert_eq!(app.last_slot.get(&path), Some(&1));
        assert!(app
            .term
            .as_ref()
            .unwrap()
            .screen()
            .contents()
            .starts_with("hi"));
    }

    #[tokio::test]
    async fn pending_create_not_detached_by_sync() {
        let (mut app, mut rx, path) = app_with_worktree();
        app.handle_key_action(KeyAction::Create).await;
        rx.try_recv().unwrap();
        // The daemon broadcasts the new slot before the first frame.
        app.handle_app_event(sessions(&path, &[1]));
        app.sync_attachment().await;
        assert!(
            rx.try_recv().is_err(),
            "sync must not touch a pending create"
        );
        assert_eq!(app.attached, Some((path.clone(), None)));

        app.handle_app_event(screen(&path, 1));
        app.sync_attachment().await;
        assert!(
            rx.try_recv().is_err(),
            "already attached to the desired slot"
        );
        assert_eq!(app.attached, Some((path, Some(1))));
    }

    /// Attach `app` to `slot` of `path` the way the daemon flow does.
    async fn attach(app: &mut App, rx: &mut mpsc::Receiver<ClientMsg>, path: &Path, slots: &[u8]) {
        app.handle_app_event(sessions(path, slots));
        app.sync_attachment().await;
        while rx.try_recv().is_ok() {}
        let slot = app.attached.as_ref().unwrap().1.unwrap();
        app.handle_app_event(screen(path, slot));
        app.focus = Focus::Term;
    }

    #[tokio::test]
    async fn next_attachment_after_exit_picks_lowest() {
        let (mut app, mut rx, path) = app_with_worktree();
        attach(&mut app, &mut rx, &path, &[1, 2, 3]).await;
        app.handle_key_action(KeyAction::Select(2)).await;
        app.sync_attachment().await;
        assert!(matches!(
            rx.try_recv(),
            Ok(ClientMsg::Term(TermCmd::Attach { slot: Some(2), .. }))
        ));
        app.handle_app_event(screen(&path, 2));

        // Slot 2 exits: the pane falls back to the lowest remaining slot.
        app.handle_app_event(sessions(&path, &[1, 3]));
        assert_eq!(app.attached, None);
        app.sync_attachment().await;
        assert!(matches!(
            rx.try_recv(),
            Ok(ClientMsg::Term(TermCmd::Attach { slot: Some(1), .. }))
        ));
        assert_eq!(app.focus, Focus::Term);

        app.handle_key_action(KeyAction::Select(7)).await;
        assert_eq!(app.status_message.as_deref(), Some("no session 7"));
    }

    #[tokio::test]
    async fn exit_of_last_session_returns_focus_to_nav() {
        let (mut app, mut rx, path) = app_with_worktree();
        attach(&mut app, &mut rx, &path, &[1]).await;
        app.handle_key_action(KeyAction::Kill).await;
        assert!(matches!(
            rx.try_recv(),
            Ok(ClientMsg::Term(TermCmd::Kill { slot: 1, .. }))
        ));
        app.handle_app_event(sessions(&path, &[]));
        app.sync_attachment().await;
        assert_eq!(app.attached, None);
        assert!(app.term.is_none());
        assert_eq!(app.focus, Focus::Nav);
        assert!(
            rx.try_recv().is_err(),
            "the daemon already dropped the view"
        );
    }

    #[tokio::test]
    async fn daemon_disconnect_clears_term_state() {
        let (mut app, mut rx, path) = app_with_worktree();
        attach(&mut app, &mut rx, &path, &[1]).await;
        app.attention.insert(path.clone());
        app.handle_app_event(AppEvent::DaemonDisconnected);
        app.sync_attachment().await;
        assert!(app.term_slots.is_empty());
        assert!(app.attention.is_empty());
        assert_eq!(app.attached, None);
        assert!(app.term.is_none());
        assert_eq!(app.focus, Focus::Nav);
        assert!(rx.try_recv().is_err(), "nothing is sent to a dead daemon");
    }

    fn diff(path: &Path, slot: u8) -> AppEvent {
        AppEvent::TermDiff {
            worktree_path: path.to_path_buf(),
            slot,
            bytes: b"x".to_vec(),
        }
    }

    #[tokio::test]
    async fn mismatched_frame_resyncs_without_looping() {
        let (mut app, mut rx, path) = app_with_worktree();
        attach(&mut app, &mut rx, &path, &[1, 2]).await;
        app.handle_app_event(diff(&path, 2));
        assert_eq!(app.attached, None, "a frame for slot 2 while on slot 1");
        app.sync_attachment().await;
        assert!(matches!(
            rx.try_recv(),
            Ok(ClientMsg::Term(TermCmd::Attach { slot: Some(1), .. }))
        ));
        app.handle_app_event(screen(&path, 1));
        app.handle_app_event(diff(&path, 1));
        app.sync_attachment().await;
        assert!(rx.try_recv().is_err(), "the re-attach reply matches");
        assert_eq!(app.attached, Some((path, Some(1))));
        assert_eq!(app.focus, Focus::Term);
    }

    #[tokio::test]
    async fn stale_screen_taken_as_create_reply_is_corrected() {
        let (mut app, mut rx, path) = app_with_worktree();
        attach(&mut app, &mut rx, &path, &[1]).await;
        app.handle_key_action(KeyAction::Create).await;
        rx.try_recv().unwrap();
        app.handle_app_event(diff(&path, 1));
        assert_eq!(
            app.attached,
            Some((path.clone(), None)),
            "stale diff dropped"
        );
        // A stale slot-1 screen is taken as the reply, then slot 2's frame
        // exposes it; the pane re-attaches and agrees with the daemon again.
        app.handle_app_event(screen(&path, 1));
        app.handle_app_event(diff(&path, 2));
        app.handle_app_event(sessions(&path, &[1, 2]));
        app.sync_attachment().await;
        assert!(matches!(
            rx.try_recv(),
            Ok(ClientMsg::Term(TermCmd::Attach { slot: Some(_), .. }))
        ));
    }

    #[tokio::test]
    async fn create_whose_shell_exited_settles_back_to_nav() {
        let (mut app, mut rx, path) = app_with_worktree();
        app.handle_key_action(KeyAction::Create).await;
        rx.try_recv().unwrap();
        // The shell exited before its first frame: the slot is already gone
        // when the daemon's final screen arrives.
        app.handle_app_event(sessions(&path, &[1]));
        app.handle_app_event(sessions(&path, &[]));
        app.handle_app_event(screen(&path, 1));
        app.sync_attachment().await;
        assert!(matches!(
            rx.try_recv(),
            Ok(ClientMsg::Term(TermCmd::Detach))
        ));
        assert_eq!(app.attached, None);
        assert_eq!(app.focus, Focus::Nav);
    }

    #[tokio::test]
    async fn create_reply_does_not_steal_focus_from_an_overlay() {
        let (mut app, mut rx, path) = app_with_worktree();
        app.handle_key_action(KeyAction::Create).await;
        rx.try_recv().unwrap();
        app.show_help = true;
        app.handle_app_event(screen(&path, 1));
        assert_eq!(app.attached, Some((path, Some(1))));
        assert_eq!(app.focus, Focus::Nav);
    }

    #[tokio::test]
    async fn paste_replays_into_key_inputs_and_stops_when_they_close() {
        let (mut app, mut rx) = grid_app();
        app.add_project_input = Some(String::new());
        app.handle_crossterm_event(Event::Paste("/a b\nQ".into()))
            .await;
        match rx.try_recv() {
            Ok(ClientMsg::AddProject { path }) => assert_eq!(path, PathBuf::from("/a b")),
            other => panic!("expected AddProject, got {other:?}"),
        }
        assert!(app.add_project_input.is_none());
        assert!(
            app.running,
            "the Q after Enter is not replayed into the grid"
        );
        assert!(rx.try_recv().is_err());

        // Grid navigation never runs pasted text as commands.
        app.handle_crossterm_event(Event::Paste("Q".into())).await;
        assert!(app.running);
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn resize_keys_change_the_list_width_in_columns() {
        let (mut app, _rx) = grid_app();
        let press = |ch, mods| Event::Key(KeyEvent::new(KeyCode::Char(ch), mods));
        let none = KeyModifiers::NONE;
        let ctrl = KeyModifiers::CONTROL;
        assert_eq!(app.list_width, 70);
        app.handle_crossterm_event(press('<', none)).await;
        assert_eq!(app.list_width, 65, "< widens the terminal");
        app.handle_crossterm_event(press('>', none)).await;
        assert_eq!(app.list_width, 70);
        app.handle_crossterm_event(press('<', ctrl)).await;
        assert_eq!(app.list_width, 69);
        app.handle_crossterm_event(press('>', ctrl)).await;
        assert_eq!(app.list_width, 70);
        app.list_width = 98;
        app.handle_crossterm_event(press('>', none)).await;
        assert_eq!(app.list_width, 100);
        app.list_width = 33;
        app.handle_crossterm_event(press('<', none)).await;
        assert_eq!(app.list_width, 31);
        assert_eq!(app.status_message.as_deref(), Some("list width: 31"));
    }

    #[tokio::test]
    async fn list_keys_move_through_every_project() {
        let (mut app, _rx) = grid_app();
        app.projects = crate::ui::grid::tests::projs(&["a", "b"]);
        app.worktrees = vec![
            crate::ui::grid::tests::wv("a", "1"),
            crate::ui::grid::tests::wv("b", "2"),
            crate::ui::grid::tests::wv("b", "3"),
        ];
        let press = |ch| Event::Key(key(KeyCode::Char(ch)));
        app.handle_crossterm_event(press('j')).await;
        app.handle_crossterm_event(press('j')).await;
        assert_eq!(app.grid.selected, 2);
        app.handle_crossterm_event(press('l')).await;
        assert_eq!(app.grid.selected, 2, "l no longer moves");
        app.handle_crossterm_event(press('k')).await;
        assert_eq!(app.grid.selected, 1);
        app.handle_crossterm_event(press('g')).await;
        assert_eq!(app.grid.selected, 0);
        app.handle_crossterm_event(press('G')).await;
        assert_eq!(app.grid.selected, 2);
        app.handle_crossterm_event(press('2')).await;
        app.handle_crossterm_event(press('G')).await;
        assert_eq!(app.grid.selected, 1);
    }

    #[test]
    fn grid_view_switches_layout_with_the_width() {
        use ratatui::{backend::TestBackend, Terminal};
        let (mut app, _rx) = grid_app();
        app.projects = crate::ui::grid::tests::projs(&["core"]);
        let mut running = crate::ui::grid::tests::wv("core", "wide list layout");
        running.status = WorktreeStatus::Running;
        app.worktrees = vec![crate::ui::grid::tests::wv("core", "docs"), running];
        let mut terminal = Terminal::new(TestBackend::new(150, 8)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let lines = crate::ui::grid::tests::buffer_lines(&terminal);
        assert!(
            lines[0].starts_with(" karazhan   Worktrees 2   Running 1   Needs you 0"),
            "{lines:#?}"
        );
        assert!(lines[1].starts_with("▾ core ───"), "{lines:#?}");
        assert!(lines[2].starts_with("› ● docs"), "{lines:#?}");
        assert_eq!(
            lines[1].chars().nth(71),
            Some('╭'),
            "pane after a 1-column gap"
        );
        assert!(lines[7].starts_with(" NAV   j/k move"), "{lines:#?}");
        assert_eq!(app.pane_inner, (4, 77));

        terminal.backend_mut().resize(120, 12);
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let lines = crate::ui::grid::tests::buffer_lines(&terminal);
        assert_eq!(lines[1], "▾ core ────────────────────── 2  ● docs  idle");
        assert_eq!(
            lines[2],
            "› ● docs                    now  docs · HEAD · started just now"
        );
        assert_eq!(
            lines[4],
            "                                 └ no activity yet"
        );
        assert_eq!(lines[5].chars().nth(32), Some('╭'), "pane under the strip");
        assert_eq!(app.pane_inner, (4, 86));
    }

    fn press(code: KeyCode) -> Event {
        Event::Key(key(code))
    }

    fn tabs_app() -> (App, mpsc::Receiver<ClientMsg>) {
        use crate::ui::grid::tests::{projs, wv};
        let (mut app, rx) = grid_app();
        app.projects = projs(&["alpha", "beta"]);
        let running = |p: &str, n: &str| WorktreeView {
            status: WorktreeStatus::Running,
            ..wv(p, n)
        };
        app.worktrees = vec![
            wv("alpha", "a1"),
            running("alpha", "a2"),
            wv("beta", "b1"),
            running("beta", "b2"),
        ];
        (app, rx)
    }

    fn selected_name(app: &App) -> Option<&str> {
        app.selected_wt().map(|w| w.name.as_str())
    }

    #[tokio::test]
    async fn tab_and_shift_tab_cycle_the_tabs() {
        let (mut app, _rx) = tabs_app();
        assert_eq!(app.tab, Tab::Worktrees);
        for want in [
            Tab::Running,
            Tab::NeedsYou,
            Tab::CiFailing,
            Tab::Automations,
            Tab::Library,
            Tab::Worktrees,
        ] {
            app.handle_crossterm_event(press(KeyCode::Tab)).await;
            assert_eq!(app.tab, want);
        }
        app.handle_crossterm_event(press(KeyCode::BackTab)).await;
        assert_eq!(app.tab, Tab::Library);
        app.handle_crossterm_event(press(KeyCode::BackTab)).await;
        assert_eq!(app.tab, Tab::Automations);
    }

    #[tokio::test]
    async fn running_tab_selection_maps_to_the_right_worktree() {
        let (mut app, _rx) = tabs_app();
        app.handle_crossterm_event(press(KeyCode::Char('j'))).await;
        assert_eq!(selected_name(&app), Some("a2"));
        app.handle_crossterm_event(press(KeyCode::Tab)).await;
        assert_eq!(
            selected_name(&app),
            Some("a2"),
            "the selection follows the worktree"
        );
        app.handle_crossterm_event(press(KeyCode::Char('j'))).await;
        assert_eq!(selected_name(&app), Some("b2"));
        app.handle_crossterm_event(press(KeyCode::Char('j'))).await;
        assert_eq!(selected_name(&app), Some("b2"), "only running worktrees");
        app.handle_crossterm_event(press(KeyCode::Char('d'))).await;
        assert_eq!(
            app.pending_delete.as_ref().map(|t| t.name.as_str()),
            Some("b2")
        );
        app.pending_delete = None;

        app.handle_crossterm_event(press(KeyCode::Tab)).await;
        assert_eq!(app.tab, Tab::NeedsYou);
        assert_eq!(selected_name(&app), None, "placeholder tabs select nothing");
        app.handle_crossterm_event(press(KeyCode::Char('d'))).await;
        assert!(app.pending_delete.is_none());
    }

    #[tokio::test]
    async fn z_folds_and_unfolds_the_selected_project() {
        let (mut app, _rx) = tabs_app();
        app.handle_crossterm_event(press(KeyCode::Char('z'))).await;
        assert!(app.grid.folded.contains("alpha"));
        assert_eq!(
            app.selected_row(),
            Some(ListRow::Header {
                project: 0,
                count: 2,
                folded: true
            })
        );
        app.handle_crossterm_event(press(KeyCode::Char('j'))).await;
        assert_eq!(
            selected_name(&app),
            Some("b1"),
            "folded worktrees are skipped"
        );
        app.handle_crossterm_event(press(KeyCode::Char('k'))).await;
        app.handle_crossterm_event(press(KeyCode::Char('z'))).await;
        assert!(app.grid.folded.is_empty());
        assert_eq!(selected_name(&app), Some("a1"));
    }

    #[tokio::test]
    async fn z_on_a_parent_folds_its_children() {
        let (mut app, _rx) = grid_app();
        (app.projects, app.worktrees) = crate::ui::grid::tests::lineage();
        assert_eq!(selected_name(&app), Some("lead"));
        app.handle_crossterm_event(press(KeyCode::Char('z'))).await;
        assert!(app.grid.folded_parents.contains(Path::new("/wt/core/lead")));
        assert!(app.grid.folded.is_empty(), "the project stays open");
        assert_eq!(selected_name(&app), Some("lead"));
        app.handle_crossterm_event(press(KeyCode::Char('j'))).await;
        assert_eq!(selected_name(&app), Some("orphan"), "children are skipped");
        app.handle_crossterm_event(press(KeyCode::Char('k'))).await;
        app.handle_crossterm_event(press(KeyCode::Char('z'))).await;
        assert!(app.grid.folded_parents.is_empty());
        app.handle_crossterm_event(press(KeyCode::Char('j'))).await;
        app.handle_crossterm_event(press(KeyCode::Char('j'))).await;
        assert_eq!(selected_name(&app), Some("grand"));
        app.handle_crossterm_event(press(KeyCode::Char('z'))).await;
        assert!(app.grid.folded.contains("core"), "a leaf folds its project");
    }

    #[tokio::test]
    async fn library_tab_keeps_its_keys_and_renders_a_preview() {
        use ratatui::{backend::TestBackend, Terminal};
        let (_dir, info) = crate::ui::library::tests::project_with("core", &["fix-ci", "scout"]);
        let (mut app, _rx) = grid_app();
        app.handle_app_event(AppEvent::Snapshot {
            projects: vec![info],
            worktrees: vec![],
        });
        app.set_tab(Tab::Library);
        app.handle_crossterm_event(press(KeyCode::Char('j'))).await;
        assert_eq!(app.library.selected_prompt().unwrap().slug, "scout");
        app.handle_crossterm_event(press(KeyCode::Char('/'))).await;
        assert_eq!(app.library.mode, LibraryMode::Filter);
        app.handle_crossterm_event(press(KeyCode::Esc)).await;
        assert_eq!(app.library.mode, LibraryMode::Normal);

        let mut terminal = Terminal::new(TestBackend::new(150, 14)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let lines = crate::ui::grid::tests::buffer_lines(&terminal);
        assert!(lines[0].contains(" Library 2"), "{lines:#?}");
        assert!(lines[1].starts_with("/ filter"), "{lines:#?}");
        assert!(lines[2].starts_with("▾ core ───"), "{lines:#?}");
        assert!(lines[4].starts_with("› scout "), "{lines:#?}");
        assert!(lines[1].contains("scout.md"), "preview title: {lines:#?}");
        assert!(
            lines.iter().any(|l| l.contains("body of scout")),
            "{lines:#?}"
        );
        assert!(lines[12].contains("⏎ new worktree · e edit"), "{lines:#?}");
        assert!(lines[13].contains("/ filter"), "library hints: {lines:#?}");
    }

    #[test]
    fn running_tab_renders_in_the_compact_layout() {
        use ratatui::{backend::TestBackend, Terminal};
        let (mut app, _rx) = tabs_app();
        app.set_tab(Tab::Running);
        let mut terminal = Terminal::new(TestBackend::new(120, 8)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let lines = crate::ui::grid::tests::buffer_lines(&terminal);
        assert!(lines[1].starts_with("▾ alpha ───"), "{lines:#?}");
        assert!(lines[2].starts_with("› ⠋ a2 "), "{lines:#?}");
        assert!(lines[3].starts_with("▾ beta ───"), "{lines:#?}");
        assert!(lines[4].starts_with("  ⠋ b2 "), "{lines:#?}");
        assert!(
            lines[1].contains("⠋ a2  running"),
            "detail strip: {lines:#?}"
        );
    }

    fn needs_you_app() -> (App, mpsc::Receiver<ClientMsg>) {
        use crate::ui::grid::tests::{projs, wv};
        use crate::worktree::PrStatus;
        let (mut app, rx) = grid_app();
        app.projects = projs(&["p"]);
        app.worktrees = vec![
            wv("p", "quiet"),
            WorktreeView {
                status: WorktreeStatus::NeedsReview,
                ..wv("p", "review me")
            },
            WorktreeView {
                pr_status: PrStatus::ChecksFailing,
                pr_number: Some(7),
                ..wv("p", "red CI")
            },
        ];
        app.attention.insert(app.worktrees[0].path.clone());
        app.set_tab(Tab::NeedsYou);
        assert_eq!(
            app.selected_wt().map(|w| w.name.as_str()),
            Some("quiet"),
            "the selection follows the worktree into the tab"
        );
        app.grid.selected = 0;
        (app, rx)
    }

    #[tokio::test]
    async fn needs_you_keys_act_on_the_selected_item_and_x_dismisses_it() {
        let (mut app, mut rx) = needs_you_app();
        assert_eq!(selected_name(&app), Some("review me"));
        app.handle_crossterm_event(press(KeyCode::Char('j'))).await;
        assert_eq!(selected_name(&app), Some("red CI"));
        app.handle_crossterm_event(press(KeyCode::Char('i'))).await;
        assert!(matches!(
            rx.try_recv(),
            Ok(ClientMsg::RunBuiltin { worktree_path, kind: BuiltinKind::CheckCi })
                if worktree_path == app.worktrees[2].path
        ));
        assert_eq!(app.tab, Tab::NeedsYou, "acting keeps the tab");

        app.handle_crossterm_event(press(KeyCode::Char('x'))).await;
        assert_eq!(
            selected_name(&app),
            Some("quiet"),
            "next item after dismiss"
        );
        let names: Vec<_> = grid::selectable_rows(&app.rows())
            .iter()
            .filter_map(|r| r.worktree())
            .map(|i| app.worktrees[i].name.clone())
            .collect();
        assert_eq!(names, ["review me", "quiet"]);

        app.worktrees[2].updated_at += chrono::Duration::seconds(1);
        assert_eq!(
            grid::selectable_rows(&app.rows()).len(),
            3,
            "a change brings it back"
        );
    }

    #[test]
    fn needs_you_tab_renders_groups_with_the_count_in_the_tab_bar() {
        use ratatui::{backend::TestBackend, Terminal};
        let (mut app, _rx) = needs_you_app();
        let mut terminal = Terminal::new(TestBackend::new(150, 12)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let lines = crate::ui::grid::tests::buffer_lines(&terminal);
        assert!(lines[0].contains(" Needs you 3 "), "{lines:#?}");
        assert!(lines[1].starts_with("▾ Review ───"), "{lines:#?}");
        assert!(lines[1].contains("── 1 "), "{lines:#?}");
        assert!(lines[2].starts_with("› ◆ review me"), "{lines:#?}");
        assert!(lines[2].contains("agent finished"), "{lines:#?}");
        assert!(lines[3].starts_with("▾ CI failing ───"), "{lines:#?}");
        assert!(lines[4].contains("checks failing on #7"), "{lines:#?}");
        assert!(
            lines[5].starts_with("▾ Waiting for input ───"),
            "{lines:#?}"
        );
        assert!(lines[6].starts_with("◆ ● quiet"), "{lines:#?}");
        assert!(lines[6].contains("terminal rang the bell"), "{lines:#?}");
        assert!(
            lines[1].contains("terminal"),
            "the pane is beside the list: {lines:#?}"
        );
        assert!(lines[11].contains("x dismiss"), "{lines:#?}");
    }

    fn automations_app() -> (App, mpsc::Receiver<ClientMsg>) {
        use crate::ui::grid::tests::{projs, wv};
        let (mut app, rx) = grid_app();
        app.projects = projs(&["core"]);
        let run = |folder: &str, mins: i64| WorktreeView {
            path: PathBuf::from(format!("/wt/core/{folder}")),
            created_at: Utc::now() - chrono::Duration::minutes(mins),
            ..wv("core", folder)
        };
        app.worktrees = vec![
            wv("core", "by hand"),
            run("auto-scout-1a2b3c4d-0000-4000-8000-000000000000", 60),
            run("auto-scout-2a2b3c4d-0000-4000-8000-000000000000", 5),
        ];
        app.rules =
            crate::scheduler::config::compile(&[crate::scheduler::config::AutomationRule {
                name: "scout".into(),
                project: "core".into(),
                prompt: "scout".into(),
                at: vec!["09:00".into()],
                ..Default::default()
            }]);
        app.automations = vec![crate::ipc::AutomationView {
            name: "scout".into(),
            project: "core".into(),
            enabled: true,
            on_trigger: false,
            next_run: None,
            last_fired: None,
            last_outcome: None,
            last_outcome_at: None,
            waiting: 0,
        }];
        app.set_tab(Tab::Automations);
        (app, rx)
    }

    #[tokio::test]
    async fn automations_r_runs_now_and_reports_the_outcome_in_the_footer() {
        let (mut app, mut rx) = automations_app();
        app.automations_polled = Some(Instant::now());
        app.handle_crossterm_event(press(KeyCode::Char('r'))).await;
        assert!(matches!(
            rx.try_recv(),
            Ok(ClientMsg::RunAutomation { name, input: None, key: None }) if name == "scout"
        ));
        assert_eq!(app.status_message.as_deref(), Some("scout: running…"));
        app.handle_app_event(AppEvent::AutomationRun {
            name: "scout".into(),
            outcome: crate::ipc::AutomationOutcome::Started,
        });
        assert_eq!(app.status_message.as_deref(), Some("scout: started"));
        assert!(app.automations_polled.is_none(), "the list refreshes");
    }

    #[tokio::test]
    async fn automations_enter_opens_the_latest_run_and_e_edits_the_config() {
        let (mut app, _rx) = automations_app();
        app.grid.folded.insert("core".into());
        app.handle_crossterm_event(press(KeyCode::Enter)).await;
        assert_eq!(app.tab, Tab::Worktrees);
        assert_eq!(
            app.selected_wt().map(|w| w.path.clone()),
            Some(app.worktrees[2].path.clone())
        );
        assert!(app.grid.folded.is_empty(), "its project unfolds");

        app.set_tab(Tab::Automations);
        app.handle_crossterm_event(press(KeyCode::Char('e'))).await;
        assert_eq!(app.pending_edit, Config::config_path());
    }

    #[test]
    fn automations_tab_renders_the_list_and_the_detail_pane() {
        use ratatui::{backend::TestBackend, Terminal};
        let (mut app, _rx) = automations_app();
        let mut terminal = Terminal::new(TestBackend::new(150, 18)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let lines = crate::ui::grid::tests::buffer_lines(&terminal);
        assert!(lines[0].contains(" Automations 1 "), "{lines:#?}");
        assert!(
            lines[1].starts_with("› ⏱ scout            core      daily 09:00"),
            "{lines:#?}"
        );
        assert!(lines[2].starts_with("     └ never run"), "{lines:#?}");
        assert!(lines[1].contains("─ scout ─"), "detail title: {lines:#?}");
        assert!(
            lines
                .iter()
                .any(|l| l.contains("schedule     mon tue wed thu fri sat sun at 09:00")),
            "{lines:#?}"
        );
        assert!(lines.iter().any(|l| l.contains("RUNS")), "{lines:#?}");
        assert_eq!(
            lines.iter().filter(|l| l.contains("auto-scout-")).count(),
            2,
            "{lines:#?}"
        );
        assert!(
            lines[16].contains("r run now · ⏎ open the run's worktree · e edit config"),
            "{lines:#?}"
        );
        assert!(
            lines[17].contains("r run now") && lines[17].contains("e edit config"),
            "{lines:#?}"
        );
    }

    #[tokio::test]
    async fn enter_with_live_session_focuses_term() {
        let (mut app, mut rx, path) = app_with_worktree();
        attach(&mut app, &mut rx, &path, &[1]).await;
        app.focus = Focus::Nav;
        app.handle_crossterm_event(Event::Key(key(KeyCode::Enter)))
            .await;
        assert_eq!(app.focus, Focus::Term);
    }

    #[tokio::test]
    async fn help_key_clears_prefix_pending() {
        let (mut app, _rx) = grid_app();
        app.handle_crossterm_event(Event::Key(ctrl('a'))).await;
        assert!(app.prefix_pending);
        app.handle_crossterm_event(Event::Key(key(KeyCode::Char('?'))))
            .await;
        assert!(app.show_help);
        assert!(!app.prefix_pending);
    }
}
