//! Supervisor daemon (Stage 8b).
//!
//! The daemon OWNS the agent processes, the watcher, the worktree/session
//! registry, the `gh` integration, and all `.karazhan/state.toml` writes.  It
//! serves connected thin clients over a Unix domain socket and survives the TUI
//! closing.  Because the watcher and agent tasks live here, auto-continue-on-merge
//! fires with no client connected.
//!
//! Module layout:
//! - [`Registry`]  — authoritative in-memory worktree state + summaries.
//! - [`Shared`]    — everything a connection / internal emitter needs, behind `Arc`.
//! - [`run_supervisor`] — builds a multi-thread runtime, blocks on [`serve`].
//! - [`serve`]     — binds the socket, spawns the watcher, accepts connections.
//! - [`handle_conn`] — per-connection handshake + bidirectional select loop.
//! - command handlers — apply each [`ipc::ClientMsg`] to [`Shared`] and broadcast.
//! - [`spawn_supervisor`] — double-fork autostart helper (used by 8c).
//! - [`wait_for_socket`]  — poll-connect helper (used by 8c).
//!
//! PR/CI status: the daemon no longer polls GitHub itself.  The standalone
//! `--watcher` process (see [`crate::watcher_proc`]) shells `gh` and writes each
//! project's `pr_status.toml`.  Here, [`spawn_pr_status_poller`] reads those
//! files on an interval and feeds changes through [`handle_watch_event`] — the
//! same daemon-side handler (PR-merged auto-continue, snapshot broadcast) that
//! the in-daemon watcher used to drive.

#![allow(dead_code)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use nix::errno::Errno;
use nix::fcntl::{Flock, FlockArg};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, mpsc, Mutex};

use crate::agent::session::{run_session, StatusUpdate};
use crate::agent::{
    agent_status_to_worktree_status,
    configured::{self, ConfiguredBackend, McpInject},
    mock::MockBackend,
    AgentBackend, AgentStatus,
};
use crate::app::AppEvent;
use crate::config::Config;
use crate::github::commands::{build_address_pr_comments_prompt, build_check_ci_prompt};
use crate::github::pr::pr_for_current_branch;
use crate::github::{GhRunner, RealGh};
use crate::hooks::{self, Hook};
use crate::ipc::{
    self, AgentEvent, BuiltinKind, ClientMsg, HandshakeReq, HandshakeResp, SupervisorMsg,
};
use crate::pr_status_store;
use crate::project_config::{AgentConfig, AgentSettings, ProjectConfig, WorktreeSettings};
use crate::projects;
use crate::pty::{self, PtyHost};
use crate::scheduler;
use crate::worktree::model::PrStatus;
use crate::worktree::{state, WorktreeManager, WorktreeStatus};

/// Capacity of the broadcast channel that fans `SupervisorMsg`s out to clients.
const BROADCAST_CAP: usize = 256;

// ---------------------------------------------------------------------------
// Registry — authoritative in-memory state
// ---------------------------------------------------------------------------

/// One managed project (git repo) with its own worktree manager, agent config,
/// and agent backend.  Each repo may configure a different agent.
pub struct ProjectRuntime {
    pub name: String,
    pub root: PathBuf,
    pub manager: WorktreeManager,
    pub project_config: ProjectConfig,
    pub backend: Arc<dyn AgentBackend>,
    pub backend_name: &'static str,
    /// Validated `[[hooks]]` from this project's `.karazhan/config.toml`.
    /// Compiled once at load so a bad rule warns once, not on every transition.
    pub hooks: Vec<Hook>,
}

impl ProjectRuntime {
    /// Build a runtime for `project`: load its per-repo `.karazhan/config.toml`
    /// and select its agent backend (Mock fallback when the configured command
    /// is not on PATH).
    fn from_project(project: &projects::Project) -> Self {
        let root = project.path.clone();
        let project_config = ProjectConfig::load(&root);
        let (backend, backend_name) = select_backend(project_config.clone());
        let hooks = hooks::compile(
            &project_config.hooks,
            &root
                .join(".karazhan")
                .join("config.toml")
                .display()
                .to_string(),
        );
        tracing::info!(
            project = %project.name,
            root = %root.display(),
            "daemon: project backend = {backend_name}"
        );
        Self {
            name: project.name.clone(),
            root: root.clone(),
            manager: WorktreeManager::new(root),
            project_config,
            backend,
            backend_name,
            hooks,
        }
    }
}

/// Ephemeral per-run progress carried from the agent stream to the client.
#[derive(Default, Clone)]
pub struct Progress {
    pub activity: Option<String>,
    pub turns: u32,
    pub tokens: u64,
}

/// Authoritative worktree state held by the daemon.
///
/// `worktrees` is the live set keyed by canonical path; `summaries` holds the
/// most recent agent summary line per worktree.  `project_of` maps each
/// worktree path to its owning project's name, and `order` records the flat
/// snapshot order (project order, then per-project list order).
pub struct Registry {
    pub worktrees: HashMap<PathBuf, ipc::WorktreeView>,
    pub summaries: HashMap<PathBuf, String>,
    pub project_of: HashMap<PathBuf, String>,
    pub order: Vec<PathBuf>,
    /// The interactive claude karazhan launched per worktree, while its hooks
    /// report it running.
    pub interactive: HashMap<PathBuf, Claude>,
    /// Session id chosen for a launched claude, persisted once it starts (so
    /// `R` never resumes a session that never ran).
    pub pending_session: HashMap<PathBuf, String>,
}

/// An interactive claude in a terminal session.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Claude {
    pub slot: u8,
    /// claude's process group, read from the terminal when a hook fired.  A
    /// paste goes in only while it still holds the foreground, never into the
    /// shell or another program (Ctrl-Z, crash, slot reused).
    pub pgrp: u32,
    /// Showing a permission dialog, where a paste + Enter would answer it.
    pub waiting: bool,
}

impl Registry {
    /// An empty registry.
    fn empty() -> Self {
        Self {
            worktrees: HashMap::new(),
            summaries: HashMap::new(),
            project_of: HashMap::new(),
            order: Vec::new(),
            interactive: HashMap::new(),
            pending_session: HashMap::new(),
        }
    }

    /// Snapshot the current views in flat project order.
    fn snapshot(&self) -> Vec<ipc::WorktreeView> {
        self.order
            .iter()
            .filter_map(|p| self.worktrees.get(p).cloned())
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Shared — everything connections + emitters need
// ---------------------------------------------------------------------------

/// Shared state passed (behind `Arc`) to every connection task and internal
/// emitter (watcher handler, agent tasks).
pub struct Shared {
    /// All managed projects.  `AddProject` mutates this, so it is behind a Mutex.
    pub projects: Mutex<Vec<ProjectRuntime>>,
    pub registry: Mutex<Registry>,
    pub gh: Arc<dyn GhRunner>,
    pub config: Config,
    pub events: broadcast::Sender<SupervisorMsg>,
    /// Validated global `[[hooks]]`, concatenated with each project's own.
    pub hooks: Vec<Hook>,
    /// Embedded terminal sessions.
    pub pty: PtyHost,
    /// Validated global `[[automations]]`; the scheduler swaps them when the
    /// config file changes.
    pub automations: std::sync::RwLock<Vec<scheduler::config::Automation>>,
    /// Where automation last-fired state lives; `None` without a home dir.
    pub automations_state: Option<PathBuf>,
    pub runs_lock: Mutex<()>,
}

impl Shared {
    /// Assemble the shared daemon state, compiling the global `[[hooks]]` once.
    fn new(
        projects: Vec<ProjectRuntime>,
        gh: Arc<dyn GhRunner>,
        config: Config,
        events: broadcast::Sender<SupervisorMsg>,
    ) -> Self {
        let hooks = hooks::compile(&config.hooks, "config.toml");
        let automations = scheduler::config::compile(&config.automations);
        Self {
            projects: Mutex::new(projects),
            registry: Mutex::new(Registry::empty()),
            gh,
            config,
            pty: PtyHost::new(events.clone()),
            events,
            hooks,
            automations: std::sync::RwLock::new(automations),
            automations_state: scheduler::state::default_path(),
            runs_lock: Mutex::new(()),
        }
    }

    /// Broadcast a `SupervisorMsg` to all connected clients + internal listeners.
    ///
    /// A send error simply means there are no subscribers right now; that is
    /// fine (the daemon runs headless).
    fn broadcast(&self, msg: SupervisorMsg) {
        let _ = self.events.send(msg);
    }

    /// The hooks that apply to `path`: the global ones followed by those of
    /// the OWNING project.  Both lists run — hooks are additive rules, unlike
    /// the single-slot `setup_command`, which uses project-over-global.
    async fn hooks_for(&self, path: &Path) -> Vec<Hook> {
        if self.hooks.is_empty() && !self.any_project_hooks().await {
            return Vec::new();
        }
        let mut out = self.hooks.clone();
        let name = {
            let reg = self.registry.lock().await;
            reg.project_of.get(path).cloned()
        };
        let projects = self.projects.lock().await;
        let owner = if let Some(name) = name {
            projects.iter().find(|p| p.name == name)
        } else {
            projects
                .iter()
                .filter(|p| path.starts_with(&p.root))
                .max_by_key(|p| p.root.as_os_str().len())
        };
        if let Some(p) = owner {
            out.extend(p.hooks.iter().cloned());
        }
        out
    }

    /// Cheap check so the common "nobody configured hooks" case costs one
    /// registry-free scan instead of a clone + two lock acquisitions.
    async fn any_project_hooks(&self) -> bool {
        self.projects
            .lock()
            .await
            .iter()
            .any(|p| !p.hooks.is_empty())
    }

    /// Run every configured hook whose predicate flipped `false → true` across
    /// the transition `before` → `after` for `path`.
    ///
    /// Each hook is spawned detached, so a slow command never blocks the
    /// registry, the poller, or another worktree.  A hook that fails is logged
    /// and surfaced to clients; it NEVER changes the worktree's status.
    async fn fire_hooks(
        &self,
        path: &Path,
        before: Option<(WorktreeStatus, PrStatus)>,
        after: (WorktreeStatus, PrStatus),
    ) {
        let all = self.hooks_for(path).await;
        if all.is_empty() {
            return;
        }
        let fired: Vec<Hook> = all
            .into_iter()
            .filter(|h| h.fires(before.as_ref(), &after))
            .collect();
        if fired.is_empty() {
            return;
        }

        // Snapshot the worktree once so every hook gets the same environment.
        let view = {
            let reg = self.registry.lock().await;
            reg.worktrees.get(path).cloned()
        };
        let Some(view) = view else {
            tracing::warn!(
                "hooks: {} is not in the registry — skipping {} hook(s)",
                path.display(),
                fired.len()
            );
            return;
        };

        for hook in fired {
            let env: Vec<(&'static str, String)> = vec![
                ("KARAZHAN_WORKTREE", view.path.display().to_string()),
                ("KARAZHAN_PROJECT", view.project.clone()),
                ("KARAZHAN_BRANCH", view.branch.clone()),
                ("KARAZHAN_STATUS", hooks::name_of(&after.0)),
                ("KARAZHAN_PR_STATUS", hooks::name_of(&after.1)),
                (
                    "KARAZHAN_PR_NUMBER",
                    view.pr_number.map(|n| n.to_string()).unwrap_or_default(),
                ),
                ("KARAZHAN_PR_URL", view.pr_url.clone().unwrap_or_default()),
                ("KARAZHAN_HOOK", hook.name.clone()),
            ];
            let cwd = view.path.clone();
            let events = self.events.clone();
            tracing::info!(
                worktree = %cwd.display(),
                hook = %hook.name,
                "hooks: firing `{}`",
                hook.run
            );
            tokio::spawn(async move {
                match run_shell(&hook.run, &cwd, hook.timeout, &env).await {
                    Ok(()) => tracing::info!(
                        worktree = %cwd.display(),
                        hook = %hook.name,
                        "hooks: exited 0"
                    ),
                    Err(e) => {
                        let message = format!("hook `{}` failed: {}", hook.name, e.message);
                        tracing::warn!(worktree = %cwd.display(), "hooks: {message}");
                        let _ = events.send(SupervisorMsg::Error {
                            worktree_path: Some(cwd.clone()),
                            message,
                        });
                    }
                }
            });
        }
    }

    /// Log **and** broadcast a `SupervisorMsg::Error`.
    ///
    /// Every daemon error goes to BOTH the daemon log file (via `tracing::error!`)
    /// and the connected clients' status line (via broadcast).  Calling this
    /// helper guarantees neither channel is missed — errors vanish from the client
    /// toast when it clears but remain in `~/.cache/karazhan/supervisor.log`.
    pub(crate) fn error(&self, worktree_path: Option<PathBuf>, message: String) {
        tracing::error!(?worktree_path, %message, "daemon error");
        self.broadcast(SupervisorMsg::Error {
            worktree_path,
            message,
        });
    }

    /// Broadcast a full `Snapshot` of `worktrees` tagged with the current ordered
    /// project list (so clients can render zero-worktree projects too).
    async fn broadcast_snapshot(&self, worktrees: Vec<ipc::WorktreeView>) {
        let projects = self.project_infos().await;
        self.broadcast(SupervisorMsg::Snapshot {
            projects,
            worktrees,
        });
    }

    /// Resolve the owning project's root for a worktree `path`.
    ///
    /// First consults the registry's `project_of` map; falls back to matching
    /// the deepest project root that is an ancestor of `path`.
    async fn project_root_for(&self, path: &Path) -> Option<PathBuf> {
        let name = {
            let reg = self.registry.lock().await;
            reg.project_of.get(path).cloned()
        };
        let projects = self.projects.lock().await;
        if let Some(name) = name {
            if let Some(p) = projects.iter().find(|p| p.name == name) {
                return Some(p.root.clone());
            }
        }
        // Fallback: longest ancestor match.
        projects
            .iter()
            .filter(|p| path.starts_with(&p.root))
            .max_by_key(|p| p.root.as_os_str().len())
            .map(|p| p.root.clone())
    }

    /// Resolve the owning project's agent backend for a worktree `path`.
    async fn backend_for(
        &self,
        path: &Path,
        explicit: Option<&AgentSettings>,
    ) -> Result<Arc<dyn AgentBackend>, String> {
        let name = {
            let reg = self.registry.lock().await;
            reg.project_of.get(path).cloned()
        };
        let projects = self.projects.lock().await;
        let runtime = if let Some(name) = name {
            projects.iter().find(|p| p.name == name)
        } else {
            projects
                .iter()
                .filter(|p| path.starts_with(&p.root))
                .max_by_key(|p| p.root.as_os_str().len())
        };
        let backend = Arc::clone(
            &runtime
                .ok_or_else(|| "no owning project for this worktree".to_string())?
                .backend,
        );
        drop(projects);
        let settings = match explicit {
            Some(s) => Some(s.clone()),
            None => self.agent_settings_for(path).await?,
        };
        match settings {
            None => Ok(backend),
            Some(s) => backend.with_settings(&s).ok_or_else(|| {
                "agent not started: its backend cannot apply this automation's agent settings"
                    .to_string()
            }),
        }
    }

    /// DISCLAIMER: a state file that cannot be read is an error, never "no
    /// settings", which would launch a locked-down worktree with the project's
    /// defaults.
    async fn agent_settings_for(&self, path: &Path) -> Result<Option<AgentSettings>, String> {
        let Some(root) = self.project_root_for(path).await else {
            return Ok(None);
        };
        let st = state::load(&root)
            .map_err(|e| format!("agent not started: cannot read its agent settings: {e:#}"))?;
        let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        Ok(st
            .worktrees
            .into_iter()
            .find(|w| w.path == path || w.path == canonical)
            .and_then(|w| w.agent))
    }

    async fn refuse(&self, path: &Path, why: String) {
        self.error(Some(path.to_path_buf()), why.clone());
        self.set_status(path, WorktreeStatus::Error, Some(why), None)
            .await;
    }

    /// Persist a worktree status change to the OWNING project's `state.toml`.
    async fn persist_status(&self, path: &Path, status: &WorktreeStatus) {
        let Some(root) = self.project_root_for(path).await else {
            tracing::warn!("daemon: no owning project for {} (status)", path.display());
            return;
        };
        if let Err(e) = state::update(&root, |st| st.set_status(path, status.clone())) {
            tracing::warn!("daemon: failed to persist worktree status: {e}");
        }
    }

    /// Update registry + persist + broadcast a `StatusChanged` for one worktree.
    ///
    /// `progress` carries the live agent action / turn / token counters parsed
    /// from the stream.  On the FIRST transition into `Running` the run timer is
    /// stamped and the counters reset; on any terminal status the timer + live
    /// activity are cleared (counters are retained for post-run display).
    async fn set_status(
        &self,
        path: &Path,
        status: WorktreeStatus,
        summary: Option<String>,
        progress: Option<Progress>,
    ) {
        let now = chrono::Utc::now();
        let (activity, turns, tokens, run_started_at);
        // State pair before/after this transition, for hook edge detection.
        // `None` when the worktree is not in the registry (nothing to fire on).
        let mut hook_before: Option<(WorktreeStatus, PrStatus)> = None;
        let mut hook_after: Option<(WorktreeStatus, PrStatus)> = None;
        {
            let mut reg = self.registry.lock().await;
            if let Some(view) = reg.worktrees.get_mut(path) {
                hook_before = Some((view.status.clone(), view.pr_status));
                hook_after = Some((status.clone(), view.pr_status));
                let was_running = matches!(view.status, WorktreeStatus::Running);
                view.status = status.clone();
                if let Some(s) = &summary {
                    view.last_summary = Some(s.clone());
                }
                if matches!(status, WorktreeStatus::Running) {
                    if !was_running {
                        // Fresh run: stamp the timer and reset live counters.
                        view.run_started_at = Some(now);
                        view.turns = 0;
                        view.tokens = 0;
                        view.activity = None;
                    }
                    if let Some(p) = &progress {
                        view.activity = p.activity.clone();
                        view.turns = p.turns;
                        view.tokens = p.tokens;
                    }
                } else {
                    view.run_started_at = None;
                    view.activity = None;
                    if let Some(p) = &progress {
                        view.turns = p.turns;
                        view.tokens = p.tokens;
                    }
                }
                activity = view.activity.clone();
                turns = view.turns;
                tokens = view.tokens;
                run_started_at = view.run_started_at;
            } else {
                activity = None;
                turns = 0;
                tokens = 0;
                run_started_at = None;
            }
            if let Some(s) = &summary {
                reg.summaries.insert(path.to_path_buf(), s.clone());
            }
        }
        self.persist_status(path, &status).await;
        self.broadcast(SupervisorMsg::StatusChanged {
            worktree_path: path.to_path_buf(),
            status,
            summary,
            activity,
            turns,
            tokens,
            run_started_at,
        });
        if let Some(after) = hook_after {
            self.fire_hooks(path, hook_before, after).await;
        }
    }

    /// Persist the agent `session_id` for a worktree to its project's state.toml
    /// (no `updated_at` bump — captured mid-run, not a user action).  Used so the
    /// session can later be resumed deterministically via `--resume <id>`.
    async fn persist_session_id(&self, path: &Path, session_id: &str) {
        let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        if let Some(root) = self.project_root_for(path).await {
            let result = state::update(&root, |st| {
                st.set_session_id_no_touch(&canonical, Some(session_id.to_string()));
                st.set_session_id_no_touch(path, Some(session_id.to_string()));
            });
            if let Err(e) = result {
                tracing::warn!("daemon: failed to persist session_id: {e}");
            }
        }

        // Reflect in the in-memory view + push a Snapshot so the client's "copy
        // resume command" (`s`) can build a `--resume <id>` line promptly, without
        // waiting for the next registry rebuild.
        let snapshot = {
            let mut reg = self.registry.lock().await;
            for key in [path, canonical.as_path()] {
                if let Some(view) = reg.worktrees.get_mut(key) {
                    view.session_id = Some(session_id.to_string());
                }
            }
            reg.snapshot()
        };
        self.broadcast_snapshot(snapshot).await;
    }

    /// Read the last persisted agent `session_id` for a worktree (for `--resume`).
    async fn session_id_for(&self, path: &Path) -> Option<String> {
        let root = self.project_root_for(path).await?;
        let st = state::load(&root).ok()?;
        let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        st.worktrees
            .iter()
            .find(|w| w.path == path || w.path == canonical)
            .and_then(|w| w.session_id.clone())
    }

    /// Update a worktree's `pr_status` (+ optional `pr_number` + optional `pr_url`)
    /// in the registry and the OWNING project's `state.toml`, then broadcast a
    /// fresh Snapshot.
    ///
    /// Polling is NOT user/agent activity, so `updated_at` is deliberately left
    /// untouched.  Returns the PREVIOUS `pr_status` so the caller can detect the
    /// transition edge (e.g. `…→Merged`) for auto-continue.
    async fn set_pr_status(
        &self,
        path: &Path,
        pr_status: PrStatus,
        pr_number: Option<u64>,
        pr_url: Option<String>,
        pr_title: Option<String>,
        unresolved: Option<u64>,
    ) -> Option<PrStatus> {
        // No meaningful unresolved-comment count when there is no open PR.
        let unresolved = match pr_status {
            PrStatus::NoPr | PrStatus::Merged | PrStatus::Closed => None,
            _ => unresolved,
        };

        let mut hook_before: Option<(WorktreeStatus, PrStatus)> = None;
        let mut hook_after: Option<(WorktreeStatus, PrStatus)> = None;
        let prev = {
            let mut reg = self.registry.lock().await;
            if let Some(view) = reg.worktrees.get_mut(path) {
                let prev = view.pr_status;
                hook_before = Some((view.status.clone(), prev));
                hook_after = Some((view.status.clone(), pr_status));
                view.pr_status = pr_status;
                if let Some(n) = pr_number {
                    view.pr_number = Some(n);
                }
                // Always update pr_url (clears it when NoPr passes None).
                view.pr_url = pr_url.clone();
                // Always update pr_title (clears it when NoPr passes None).
                view.pr_title = pr_title.clone();
                // Always update the unresolved count (cleared for non-open PRs above).
                view.unresolved_comments = unresolved;
                Some(prev)
            } else {
                None
            }
        };

        if let Some(root) = self.project_root_for(path).await {
            let result = state::update(&root, |st| {
                st.set_pr_status(path, pr_status);
                if let Some(n) = pr_number {
                    st.set_pr_number_no_touch(path, Some(n));
                }
                st.set_pr_url_no_touch(path, pr_url);
                st.set_pr_title_no_touch(path, pr_title);
                st.set_unresolved_no_touch(path, unresolved);
            });
            if let Err(e) = result {
                tracing::warn!("daemon: failed to persist pr_status: {e}");
            }
        } else {
            tracing::warn!(
                "daemon: no owning project for {} (pr_status)",
                path.display()
            );
        }

        let snapshot = {
            let reg = self.registry.lock().await;
            reg.snapshot()
        };
        self.broadcast_snapshot(snapshot).await;

        if let Some(after) = hook_after {
            self.fire_hooks(path, hook_before, after).await;
        }

        prev
    }

    /// The ordered list of managed projects (name + root path), in the same
    /// order the daemon uses for the registry/grid grouping (the `projects` vec
    /// order).
    async fn project_infos(&self) -> Vec<ipc::ProjectInfo> {
        self.projects
            .lock()
            .await
            .iter()
            .map(|p| ipc::ProjectInfo {
                name: p.name.clone(),
                path: p.root.clone(),
            })
            .collect()
    }

    /// Re-scan worktrees across ALL projects and overlay into the registry,
    /// tagging each view with its owning project's name and concatenating in
    /// project order (projects vec order, then per-project list order).
    /// Preserves cached summaries.  Returns the resulting snapshot.
    async fn rebuild_registry(&self) -> Vec<ipc::WorktreeView> {
        // Collect (project_name, worktree-list) per project, in project order.
        let listed: Vec<(String, Vec<crate::worktree::model::Worktree>)> = {
            let projects = self.projects.lock().await;
            projects
                .iter()
                .map(|p| {
                    let mut list = match p.manager.list() {
                        Ok(l) => l,
                        Err(e) => {
                            tracing::warn!(
                                project = %p.name,
                                "daemon: worktree list failed: {e}"
                            );
                            Vec::new()
                        }
                    };
                    // Root (git lists it first) and hand-made worktrees before
                    // automation ones; the stable sort keeps git's order within
                    // each group so squares don't move between snapshots.
                    list.sort_by_key(|w| w.automation.is_some());
                    (p.name.clone(), list)
                })
                .collect()
        };

        let mut reg = self.registry.lock().await;
        let mut next: HashMap<PathBuf, ipc::WorktreeView> = HashMap::new();
        let mut project_of: HashMap<PathBuf, String> = HashMap::new();
        let mut order: Vec<PathBuf> = Vec::new();

        for (project_name, list) in &listed {
            for wt in list {
                let summary = reg.summaries.get(&wt.path).cloned();
                let mut view = ipc::WorktreeView::from_worktree(wt, project_name.clone(), summary);
                // `from_worktree` defaults the ephemeral progress fields, which
                // would wipe a worktree mid-run.  Preserve them when the previous
                // view was Running so the spinner/activity/timer survive a rebuild.
                if let Some(prev) = reg.worktrees.get(&wt.path) {
                    if matches!(prev.status, WorktreeStatus::Running) {
                        view.activity = prev.activity.clone();
                        view.turns = prev.turns;
                        view.tokens = prev.tokens;
                        view.run_started_at = prev.run_started_at;
                    }
                }
                next.insert(wt.path.clone(), view);
                project_of.insert(wt.path.clone(), project_name.clone());
                order.push(wt.path.clone());
            }
        }

        reg.worktrees = next;
        reg.project_of = project_of;
        reg.order = order;
        // Drop summaries for worktrees that no longer exist.
        let live: std::collections::HashSet<PathBuf> = reg.worktrees.keys().cloned().collect();
        reg.summaries.retain(|p, _| live.contains(p));
        reg.snapshot()
    }
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// Build a multi-thread tokio runtime and run [`serve`] to completion.
///
/// Called from `fn main()` BEFORE any client-side tokio runtime exists, so it
/// is free to construct its own runtime.
pub fn run_supervisor() -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("failed to build supervisor tokio runtime")?;
    runtime.block_on(serve())
}

// ---------------------------------------------------------------------------
// serve — bind, spawn watcher, accept loop
// ---------------------------------------------------------------------------

async fn serve() -> Result<()> {
    // Resolve paths and ensure the socket directory exists.
    let sock_dir = ipc::ensure_sock_dir().context("failed to create socket directory")?;
    let sock_path = sock_dir.join("sock");
    let pidfile = ipc::pidfile_path(&sock_path);
    let logfile = ipc::logfile_path(&sock_path);

    // Init tracing to the logfile (the daemon has no TTY).  The non-blocking
    // worker guard must live for the whole `serve()` scope.
    let _tracing_guard = init_daemon_tracing(&logfile)?;

    tracing::info!(pid = std::process::id(), "supervisor daemon starting");

    // Taken before the pidfile and socket are touched, and held until the
    // process exits: the pidfile check below is check-then-act, so two
    // racing starts could both pass it and both run a scheduler.
    let lockfile = sock_dir.join("supervisor.lock");
    let _instance_lock = match try_lock_instance(&lockfile)
        .with_context(|| format!("failed to lock {}", lockfile.display()))?
    {
        Some(lock) => lock,
        None => {
            tracing::warn!(
                lockfile = %lockfile.display(),
                "daemon: another supervisor holds the lock — exiting without binding"
            );
            drop(_tracing_guard);
            std::process::exit(0);
        }
    };

    // Boot guard: refuse to start (and refuse to steal the socket) if another
    // daemon is already alive.  We test the pidfile's PID with signal 0 — if it
    // is still running, a healthy daemon owns the socket, so we exit cleanly
    // WITHOUT touching the socket or pidfile.
    if let Some(pid) = ipc::read_pidfile(&pidfile) {
        if pid_is_alive(pid) && pid != std::process::id() as i32 {
            tracing::warn!(
                existing_pid = pid,
                "daemon: another supervisor is already running — exiting without binding"
            );
            // Flush tracing before exit.
            drop(_tracing_guard);
            std::process::exit(0);
        }
    }

    // Write the pidfile.
    if let Err(e) = std::fs::write(&pidfile, std::process::id().to_string()) {
        tracing::warn!("daemon: failed to write pidfile {}: {e}", pidfile.display());
    }

    // Remove a stale socket file (no live daemon owns it), then bind.
    if sock_path.exists() {
        let _ = std::fs::remove_file(&sock_path);
    }
    let listener = UnixListener::bind(&sock_path)
        .with_context(|| format!("failed to bind unix socket at {}", sock_path.display()))?;
    tracing::info!(socket = %sock_path.display(), "supervisor listening");

    // Construct Shared.
    let config = Config::load();
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));

    // Auto-register the launch cwd if it is a git repo and not already present.
    if projects::is_git_repo(&cwd) {
        match projects::add(&cwd) {
            Ok(p) => tracing::info!(project = %p.name, "daemon: auto-registered cwd project"),
            Err(e) => tracing::warn!("daemon: failed to auto-register cwd: {e}"),
        }
    } else {
        tracing::info!("daemon: launch cwd is not a git repo — not auto-registering");
    }

    // Build ProjectRuntimes from the persisted registry.
    let registry_file = projects::load();
    let runtimes: Vec<ProjectRuntime> = registry_file
        .projects
        .iter()
        .map(ProjectRuntime::from_project)
        .collect();
    tracing::info!(count = runtimes.len(), "daemon: managing projects");

    let gh: Arc<dyn GhRunner> = Arc::new(RealGh {
        bin: config.gh_bin.clone(),
    });
    let (events, _initial_rx) = broadcast::channel::<SupervisorMsg>(BROADCAST_CAP);

    let shared = Arc::new(Shared::new(runtimes, gh, config, events));

    // Build the initial registry across all projects.
    shared.rebuild_registry().await;

    // The daemon no longer polls GitHub itself — that lives in the standalone
    // `--watcher` process, which writes each project's `pr_status.toml`.  Here we
    // poll THOSE files (cheap local reads) and feed changes through the same
    // `handle_watch_event` path the in-daemon watcher used to drive.
    let (watch_event_tx, mut watch_event_rx) = mpsc::channel::<AppEvent>(64);
    let (watcher_shutdown_tx, watcher_shutdown_rx) = tokio::sync::watch::channel(false);
    let watcher_handle = spawn_pr_status_poller(
        Arc::clone(&shared),
        watch_event_tx,
        std::time::Duration::from_secs(shared.config.poll_interval_secs),
        watcher_shutdown_rx,
    );
    scheduler::spawn(Arc::clone(&shared), watcher_shutdown_tx.subscribe());
    ensure_github_watcher();

    // Shutdown signalling: a ClientMsg::Shutdown handler sets this; the select
    // loop observes it, aborts the watcher, flushes, and exits the process.
    let (shutdown_tx, mut shutdown_rx) = mpsc::channel::<()>(1);

    // OS signal streams for clean stop (SIGTERM from `--stop-daemon` /
    // `kill <pid>`, SIGINT from Ctrl-C if attached to a terminal).
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .context("failed to install SIGTERM handler")?;
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
        .context("failed to install SIGINT handler")?;

    loop {
        tokio::select! {
            // New client connection.
            accept = listener.accept() => {
                match accept {
                    Ok((stream, _addr)) => {
                        let conn_shared = Arc::clone(&shared);
                        let conn_shutdown = shutdown_tx.clone();
                        tokio::spawn(async move {
                            if let Err(e) = handle_conn(conn_shared, stream, conn_shutdown).await {
                                tracing::debug!("daemon: connection ended: {e}");
                            }
                        });
                    }
                    Err(e) => {
                        tracing::warn!("daemon: accept error: {e}");
                    }
                }
            }

            // Watcher event → daemon-side handler.
            Some(ev) = watch_event_rx.recv() => {
                handle_watch_event(&shared, ev).await;
            }

            // Shutdown requested by a client.
            _ = shutdown_rx.recv() => {
                graceful_shutdown(
                    "client request",
                    &watcher_shutdown_tx,
                    &watcher_handle,
                    &sock_path,
                    &pidfile,
                    _tracing_guard,
                );
            }

            // SIGTERM → clean stop.
            _ = sigterm.recv() => {
                graceful_shutdown(
                    "SIGTERM",
                    &watcher_shutdown_tx,
                    &watcher_handle,
                    &sock_path,
                    &pidfile,
                    _tracing_guard,
                );
            }

            // SIGINT → clean stop.
            _ = sigint.recv() => {
                graceful_shutdown(
                    "SIGINT",
                    &watcher_shutdown_tx,
                    &watcher_handle,
                    &sock_path,
                    &pidfile,
                    _tracing_guard,
                );
            }
        }
    }
}

/// Start the standalone `--watcher` if none runs, so PR statuses are polled
/// even when no TUI has been opened (the daemon running as a service).
pub(crate) fn ensure_github_watcher() {
    if let Err(e) = crate::watcher_proc::ensure_watcher_running() {
        tracing::warn!("daemon: could not start the GitHub watcher: {e:#}");
    }
}

/// Take the single-instance lock: an exclusive, non-blocking `flock` on
/// `path`.  `Ok(None)` means another process holds it.  The lock lasts as
/// long as the returned value, and the kernel releases it if the process dies.
pub(crate) fn try_lock_instance(path: &Path) -> Result<Option<Flock<std::fs::File>>> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
        Ok(lock) => Ok(Some(lock)),
        Err((_, Errno::EWOULDBLOCK)) => Ok(None),
        Err((_, errno)) => Err(errno.into()),
    }
}

/// Test whether `pid` is alive by sending signal 0 (`kill(pid, None)`), which
/// performs permission/existence checks without delivering a signal.
fn pid_is_alive(pid: i32) -> bool {
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok()
}

/// Perform the daemon's graceful shutdown and terminate the process.
///
/// Single reusable routine for every shutdown trigger (client `Shutdown`,
/// SIGTERM, SIGINT): signal the watcher to stop, abort its task, remove the
/// socket + pidfile, flush tracing by consuming the guard, then `exit(0)`.
/// Diverges (`-> !`) so `select!` arms need no fallthrough.
fn graceful_shutdown(
    reason: &str,
    watcher_shutdown_tx: &tokio::sync::watch::Sender<bool>,
    watcher_handle: &tokio::task::JoinHandle<()>,
    sock_path: &Path,
    pidfile: &Path,
    tracing_guard: tracing_appender::non_blocking::WorkerGuard,
) -> ! {
    tracing::info!("daemon: shutdown requested ({reason}) — stopping");
    let _ = watcher_shutdown_tx.send(true);
    watcher_handle.abort();
    // Best-effort cleanup of socket + pidfile.
    let _ = std::fs::remove_file(sock_path);
    let _ = std::fs::remove_file(pidfile);
    // Flush tracing by dropping the guard, then exit.
    drop(tracing_guard);
    std::process::exit(0);
}

/// Initialise tracing to a single (non-rolling) logfile for the daemon.
fn init_daemon_tracing(logfile: &Path) -> Result<tracing_appender::non_blocking::WorkerGuard> {
    use tracing_subscriber::{fmt, prelude::*, EnvFilter};

    let parent = logfile.parent().unwrap_or_else(|| Path::new("."));
    let file_name = logfile
        .file_name()
        .map(|f| f.to_owned())
        .unwrap_or_else(|| std::ffi::OsString::from("supervisor.log"));
    let appender = tracing_appender::rolling::never(parent, file_name);
    let (non_blocking, guard) = tracing_appender::non_blocking(appender);

    let _ = tracing_subscriber::registry()
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .with(fmt::layer().with_writer(non_blocking).with_ansi(false))
        .try_init();

    Ok(guard)
}

// ---------------------------------------------------------------------------
// Watcher event handling (rehomed from app.rs)
// ---------------------------------------------------------------------------

/// Poll every project's `pr_status.toml` (written by the standalone `--watcher`
/// process) on `interval`, emitting an [`AppEvent::PrStatusChanged`] for each
/// worktree whose PR state has changed since the last tick.
///
/// This replaces the in-daemon GitHub watcher: instead of shelling `gh`, the
/// daemon reads cheap local files.  A per-path `known` map suppresses no-op
/// re-emits so the client only repaints on real changes (and `handle_watch_event`
/// only fires auto-continue on the actual merge edge).  The first tick fires
/// immediately so badges populate promptly on startup.
fn spawn_pr_status_poller(
    shared: Arc<Shared>,
    tx: mpsc::Sender<AppEvent>,
    interval: std::time::Duration,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    type Observed = (
        PrStatus,
        Option<u64>,
        Option<String>,
        Option<String>,
        Option<u64>,
    );
    tokio::spawn(async move {
        let mut known: HashMap<PathBuf, Observed> = HashMap::new();
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    let roots: Vec<PathBuf> = {
                        let projects = shared.projects.lock().await;
                        projects.iter().map(|p| p.root.clone()).collect()
                    };
                    for root in roots {
                        let file = pr_status_store::load(&root);
                        for e in file.worktree {
                            let obs: Observed = (
                                e.pr_status,
                                e.pr_number,
                                e.pr_url.clone(),
                                e.pr_title.clone(),
                                e.unresolved_comments,
                            );
                            if known.get(&e.path) == Some(&obs) {
                                continue; // unchanged since last tick — no repaint.
                            }
                            known.insert(e.path.clone(), obs);
                            let _ = tx
                                .send(AppEvent::PrStatusChanged {
                                    worktree_path: e.path,
                                    pr_status: e.pr_status,
                                    pr_number: e.pr_number,
                                    pr_url: e.pr_url,
                                    pr_title: e.pr_title,
                                    unresolved_comments: e.unresolved_comments,
                                })
                                .await;
                        }
                    }
                }
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        tracing::info!("pr_status poller: shutdown signal received, exiting");
                        break;
                    }
                }
            }
        }
    })
}

/// Apply a watcher [`AppEvent`] to the daemon's registry + state, broadcasting
/// the resulting Snapshot.  This is the daemon-side handler for the watcher's
/// `PrStatusChanged` events.
///
/// The PR status is a SEPARATE axis from the agent-activity [`WorktreeStatus`]
/// (which the grid border still reflects), so this only touches `pr_status` /
/// `pr_number` and never clobbers `status`.  Auto-continue fires on the
/// `…→Merged` transition edge only (detected via the previous `pr_status`).
async fn handle_watch_event(shared: &Arc<Shared>, event: AppEvent) {
    match event {
        AppEvent::PrStatusChanged {
            worktree_path,
            pr_status,
            pr_number,
            pr_url,
            pr_title,
            unresolved_comments,
        } => {
            tracing::info!(
                worktree = %worktree_path.display(),
                ?pr_status,
                ?pr_number,
                ?unresolved_comments,
                "daemon: PR status changed"
            );
            let prev = shared
                .set_pr_status(
                    &worktree_path,
                    pr_status,
                    pr_number,
                    pr_url,
                    pr_title,
                    unresolved_comments,
                )
                .await;

            // Auto-continue ONLY on the transition edge into Merged (not every
            // tick while it stays Merged), and only when the flag is set.
            let merged_edge = pr_status == PrStatus::Merged && prev != Some(PrStatus::Merged);
            if merged_edge {
                let auto_continue = {
                    let reg = shared.registry.lock().await;
                    reg.worktrees
                        .get(&worktree_path)
                        .map(|v| v.auto_continue_on_merge)
                        .unwrap_or(false)
                };
                if auto_continue {
                    tracing::info!(
                        worktree = %worktree_path.display(),
                        "daemon: PR merged + auto_continue_on_merge=true — starting continue session"
                    );
                    run_continue_session(
                        Arc::clone(shared),
                        worktree_path,
                        shared.config.auto_continue_prompt.clone(),
                        None,
                    );
                }
            }
        }
        // The daemon never receives the other variants from the watcher; ignore.
        other => {
            tracing::trace!("daemon: ignoring non-watcher AppEvent: {other:?}");
        }
    }
}

// ---------------------------------------------------------------------------
// handle_conn — per-connection task
// ---------------------------------------------------------------------------

async fn handle_conn(
    shared: Arc<Shared>,
    stream: UnixStream,
    shutdown_tx: mpsc::Sender<()>,
) -> Result<()> {
    let (mut read_half, mut write_half) = stream.into_split();

    // Handshake first.
    let req: HandshakeReq = ipc::read_frame_async(&mut read_half).await?;
    if req.protocol != ipc::PROTOCOL_VERSION {
        tracing::warn!(
            client = req.client_pid,
            client_proto = req.protocol,
            our_proto = ipc::PROTOCOL_VERSION,
            "daemon: protocol mismatch — rejecting client"
        );
        ipc::write_frame_async(
            &mut write_half,
            &HandshakeResp::ProtocolMismatch {
                supervisor: ipc::PROTOCOL_VERSION,
            },
        )
        .await?;
        return Ok(());
    }

    let projects = shared.project_infos().await;
    let snapshot = {
        let reg = shared.registry.lock().await;
        reg.snapshot()
    };
    ipc::write_frame_async(
        &mut write_half,
        &HandshakeResp::Ok {
            supervisor_pid: std::process::id(),
            projects,
            worktrees: snapshot,
        },
    )
    .await?;
    tracing::info!(client = req.client_pid, "daemon: client attached");

    // Subscribe to the broadcast AFTER the handshake snapshot so the client's
    // baseline is the snapshot and every later delta is delivered exactly once.
    let mut sub = shared.events.subscribe();
    for msg in shared.pty.sessions_msgs() {
        ipc::write_frame_async(&mut write_half, &msg).await?;
    }

    // The only reader of the socket, so `read_frame_async` is never cancelled
    // mid-frame.  EOF / read error closes `cmd_rx`.
    let (cmd_tx, mut cmd_rx) = mpsc::channel::<ClientMsg>(64);
    let reader = tokio::spawn(async move {
        while let Ok(msg) = ipc::read_frame_async::<_, ClientMsg>(&mut read_half).await {
            if cmd_tx.send(msg).await.is_err() {
                break;
            }
        }
    });

    let mut conn = pty::Conn::default();
    let result = conn_loop(
        &shared,
        &mut write_half,
        &mut sub,
        &mut cmd_rx,
        &mut conn,
        &shutdown_tx,
    )
    .await;
    shared.pty.detach(&mut conn);
    reader.abort();
    if let Err(e) = result {
        tracing::debug!(client = req.client_pid, "daemon: write failed: {e}");
    }
    tracing::info!(client = req.client_pid, "daemon: client disconnected");
    Ok(())
}

/// The single writer of a connection.  Biased so control-plane broadcasts
/// always go before terminal frames.
async fn conn_loop(
    shared: &Arc<Shared>,
    write_half: &mut tokio::net::unix::OwnedWriteHalf,
    sub: &mut broadcast::Receiver<SupervisorMsg>,
    cmd_rx: &mut mpsc::Receiver<ClientMsg>,
    conn: &mut pty::Conn,
    shutdown_tx: &mpsc::Sender<()>,
) -> Result<()> {
    loop {
        tokio::select! {
            biased;

            // Daemon → client delta.
            broadcasted = sub.recv() => match broadcasted {
                Ok(msg) => ipc::write_frame_async(write_half, &msg).await?,
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    // Dropped deltas: resync with a fresh full state.
                    tracing::warn!("daemon: client lagged {n} messages; resending snapshot");
                    // Skip the stale backlog; the snapshot supersedes it.
                    *sub = sub.resubscribe();
                    let projects = shared.project_infos().await;
                    let worktrees = shared.registry.lock().await.snapshot();
                    let snapshot = SupervisorMsg::Snapshot { projects, worktrees };
                    ipc::write_frame_async(write_half, &snapshot).await?;
                    for msg in shared.pty.sessions_msgs() {
                        ipc::write_frame_async(write_half, &msg).await?;
                    }
                }
                Err(broadcast::error::RecvError::Closed) => return Ok(()),
            },

            // Client → daemon command.
            cmd = cmd_rx.recv() => match cmd {
                None => return Ok(()),
                Some(ClientMsg::Term(cmd)) => {
                    if let Some(reply) = shared.pty.handle(conn, cmd) {
                        ipc::write_frame_async(write_half, &reply).await?;
                    }
                }
                Some(ClientMsg::ListAutomations) => {
                    let automations = scheduler::list(shared, chrono::Local::now());
                    let reply = SupervisorMsg::Automations { automations };
                    ipc::write_frame_async(write_half, &reply).await?;
                }
                Some(ClientMsg::RunAutomation { name, input, key }) => {
                    let trigger = scheduler::trigger::Trigger { input, key };
                    let outcome =
                        scheduler::run_now(shared, &name, &trigger, chrono::Local::now()).await;
                    let reply = SupervisorMsg::AutomationRun { name, outcome };
                    ipc::write_frame_async(write_half, &reply).await?;
                }
                Some(msg) => {
                    let is_shutdown = matches!(msg, ClientMsg::Shutdown);
                    handle_client_msg(shared, msg).await;
                    if is_shutdown {
                        // Signal the serve() loop to exit the process.
                        let _ = shutdown_tx.send(()).await;
                        return Ok(());
                    }
                }
            },

            // Attached terminal session → frame (gated, coalesced).
            frame = conn.next_frame() => ipc::write_frame_async(write_half, &frame).await?,
        }
    }
}

// ---------------------------------------------------------------------------
// ClientMsg handlers
// ---------------------------------------------------------------------------

/// Dispatch a single [`ClientMsg`], mutating [`Shared`] and broadcasting results.
async fn handle_client_msg(shared: &Arc<Shared>, msg: ClientMsg) {
    match msg {
        ClientMsg::Refresh => {
            let snapshot = shared.rebuild_registry().await;
            shared.broadcast_snapshot(snapshot).await;
        }
        ClientMsg::RunPrompt {
            worktree_path,
            prompt,
        } => {
            run_prompt(Arc::clone(shared), worktree_path, prompt, None).await;
        }
        ClientMsg::RunBuiltin {
            worktree_path,
            kind,
        } => {
            run_builtin(Arc::clone(shared), worktree_path, kind);
        }
        ClientMsg::SetAutoContinue {
            worktree_path,
            enabled,
        } => {
            set_auto_continue(shared, &worktree_path, enabled).await;
        }
        ClientMsg::SetPrNumber { worktree_path, pr } => {
            set_pr_number(shared, &worktree_path, pr).await;
        }
        ClientMsg::NewWorktree {
            project,
            prompt_slug,
            prompt_body,
            parent,
        } => {
            new_worktree(
                shared,
                project,
                prompt_slug,
                prompt_body,
                None,
                None,
                parent,
            )
            .await;
        }
        ClientMsg::AddProject { path } => {
            add_project(shared, &path).await;
        }
        ClientMsg::SetWorktreeName {
            worktree_path,
            name,
        } => {
            set_worktree_name(shared, &worktree_path, name).await;
        }
        ClientMsg::RemoveWorktree { path, force } => {
            // Detach: worktree removal can be slow (git + `rm -rf` of e.g.
            // node_modules).  Running it inline would freeze this connection's
            // message loop for the whole teardown — and a client that quits
            // mid-delete would leave a wedged handler.  The spawned task owns its
            // own `Arc<Shared>` clone, broadcasts "Deleting…" immediately, and
            // emits the final snapshot when done — independent of this client.
            let shared = Arc::clone(shared);
            tokio::spawn(async move {
                remove_worktree(&shared, &path, force).await;
            });
        }
        ClientMsg::ResumeSession { worktree_path } => {
            run_continue_session(
                Arc::clone(shared),
                worktree_path,
                shared.config.resume_prompt.clone(),
                None,
            );
        }
        ClientMsg::Shutdown => {
            // Handled by the caller (signals serve() to exit); nothing here.
        }
        // Per-connection: handled by `conn_loop`, which replies to the sender.
        ClientMsg::Term(_) | ClientMsg::ListAutomations | ClientMsg::RunAutomation { .. } => {}
        ClientMsg::AgentEvent {
            worktree_path,
            slot,
            event,
        } => {
            agent_event(shared, worktree_path, slot, event).await;
        }
    }
}

/// `RunPrompt` — set Running, then spawn a task that drives the agent session,
/// mirroring `App::run_agent` but writing to the registry + broadcast.
async fn run_prompt(
    shared: Arc<Shared>,
    worktree_path: PathBuf,
    prompt: String,
    settings: Option<AgentSettings>,
) {
    if paste_into_claude(&shared, &worktree_path, &prompt).await {
        return;
    }
    let backend = match shared.backend_for(&worktree_path, settings.as_ref()).await {
        Ok(backend) => backend,
        Err(why) => return shared.refuse(&worktree_path, why).await,
    };
    // Clear any stale summary and mark Running.
    {
        let mut reg = shared.registry.lock().await;
        reg.summaries.remove(&worktree_path);
    }
    shared
        .set_status(&worktree_path, WorktreeStatus::Running, None, None)
        .await;

    let task_shared = Arc::clone(&shared);
    let path = worktree_path.clone();

    tracing::info!(worktree = %worktree_path.display(), "daemon: running agent");

    tokio::spawn(async move {
        match backend.start(&path, &prompt).await {
            Ok(handle) => {
                // Resumes (on recoverable failure) use the continue prompt, not
                // the original instruction — the session already has the context.
                let continue_prompt = task_shared.config.resume_prompt.clone();
                drive_with_retries(
                    &task_shared,
                    &path,
                    &continue_prompt,
                    backend.as_ref(),
                    handle,
                )
                .await
            }
            Err(e) => {
                tracing::error!("daemon: failed to start agent: {e}");
                task_shared
                    .set_status(
                        &path,
                        agent_status_to_worktree_status(&AgentStatus::Error(format!("{e}"))),
                        None,
                        None,
                    )
                    .await;
            }
        }
    });
}

pub(crate) async fn follow_up_target(shared: &Shared, path: &Path) -> scheduler::trigger::Target {
    use scheduler::trigger::Target;
    let reg = shared.registry.lock().await;
    let claude_busy = reg.interactive.get(path).is_some_and(|c| {
        shared.pty.foreground(path, c.slot) == Some(c.pgrp)
            && (c.waiting || !shared.pty.bracketed_paste(path, c.slot))
    });
    match reg.worktrees.get(path).map(|v| &v.status) {
        None | Some(WorktreeStatus::Deleting) => Target::Gone,
        Some(WorktreeStatus::Running) => Target::Busy,
        Some(_) if claude_busy => Target::Busy,
        Some(_) => Target::Ready,
    }
}

pub(crate) async fn running_runs(shared: &Shared, project: &str, automation: &str) -> usize {
    let root = {
        let projects = shared.projects.lock().await;
        projects
            .iter()
            .find(|p| p.name == project)
            .map(|p| p.root.clone())
    };
    let Some(ours) = root.and_then(|r| state::load(&r).ok()).map(|st| {
        st.worktrees
            .into_iter()
            .filter(|w| w.automation.as_deref() == Some(automation))
            .map(|w| w.path)
            .collect::<Vec<_>>()
    }) else {
        return 0;
    };
    let reg = shared.registry.lock().await;
    ours.iter()
        .filter(|p| {
            reg.worktrees
                .get(*p)
                .is_some_and(|v| v.status == WorktreeStatus::Running)
        })
        .count()
}

pub(crate) async fn send_follow_up(
    shared: &Arc<Shared>,
    path: PathBuf,
    prompt: String,
    settings: Option<AgentSettings>,
) {
    shared
        .set_status(
            &path,
            WorktreeStatus::Running,
            Some("follow-up".to_string()),
            None,
        )
        .await;
    run_continue_session(Arc::clone(shared), path, prompt, settings);
}

/// Continue the most recent session (auto-continue on merge) — mirrors
/// `App::run_agent_continue`.
fn run_continue_session(
    shared: Arc<Shared>,
    worktree_path: PathBuf,
    prompt: String,
    settings: Option<AgentSettings>,
) {
    let path = worktree_path.clone();

    tokio::spawn(async move {
        if paste_into_claude(&shared, &path, &prompt).await {
            return;
        }
        let backend = match shared.backend_for(&path, settings.as_ref()).await {
            Ok(backend) => backend,
            Err(why) => return shared.refuse(&path, why).await,
        };
        // Mark Running + clear summary.
        {
            let mut reg = shared.registry.lock().await;
            reg.summaries.remove(&path);
        }
        shared
            .set_status(&path, WorktreeStatus::Running, None, None)
            .await;

        // Resume the exact prior session when we have its id (deterministic);
        // otherwise fall back to bare `-c` (most recent in the dir).
        let session_id = shared.session_id_for(&path).await;
        match backend
            .continue_session(&path, session_id.as_deref(), &prompt)
            .await
        {
            Ok(handle) => {
                drive_with_retries(&shared, &path, &prompt, backend.as_ref(), handle).await
            }
            Err(e) => {
                tracing::error!("daemon: failed to start auto-continue session: {e}");
                shared
                    .set_status(
                        &path,
                        agent_status_to_worktree_status(&AgentStatus::Error(format!("{e}"))),
                        None,
                        None,
                    )
                    .await;
            }
        }
    });
}

/// Drive a [`SessionHandle`] to completion.
///
/// Broadcasts every LIVE (`Running`/progress) update via `set_status` so the
/// spinner/activity stay current, but does NOT broadcast the TERMINAL
/// (`Done`/`Error`) status — it returns it instead, so the caller can decide
/// whether to retry (transient failure) or commit the final status.  Also
/// persists the `session_id` once, the first time the stream reports it.
async fn drive_session(
    shared: &Arc<Shared>,
    handle: crate::agent::SessionHandle,
) -> (AgentStatus, Option<String>) {
    let (status_tx, mut status_rx) = mpsc::channel::<StatusUpdate>(16);

    let runner = tokio::spawn(async move { run_session(handle, status_tx).await });

    let mut persisted_sid: Option<String> = None;
    let mut terminal: Option<(AgentStatus, Option<String>)> = None;

    while let Some(update) = status_rx.recv().await {
        if let Some(sid) = &update.session_id {
            if persisted_sid.as_deref() != Some(sid.as_str()) {
                shared.persist_session_id(&update.worktree_path, sid).await;
                persisted_sid = Some(sid.clone());
            }
        }
        tracing::info!(
            worktree = %update.worktree_path.display(),
            "daemon: agent status: {:?}",
            update.status
        );
        match update.status {
            // Terminal: hold it; the caller commits or retries.  Do not broadcast.
            AgentStatus::Done | AgentStatus::Error(_) => {
                terminal = Some((update.status.clone(), update.summary.clone()));
            }
            // Live: broadcast progress so the UI stays alive.
            _ => {
                let progress = Progress {
                    activity: update.activity.clone(),
                    turns: update.turns,
                    tokens: update.tokens,
                };
                shared
                    .set_status(
                        &update.worktree_path,
                        agent_status_to_worktree_status(&update.status),
                        update.summary.clone(),
                        Some(progress),
                    )
                    .await;
            }
        }
    }

    if let Some(t) = terminal {
        return t;
    }
    // No terminal update arrived (stream closed early) — derive from the runner.
    match runner.await {
        Ok(Err(e)) => {
            tracing::error!("daemon: session runner failed: {e}");
            (AgentStatus::Error(format!("{e}")), None)
        }
        _ => (AgentStatus::Done, None),
    }
}

/// Max automatic retries for a session that ends in a TRANSIENT error.
const MAX_AGENT_RETRIES: u32 = 2;

/// Backoff before retry `attempt` (1-based).
fn retry_backoff(attempt: u32) -> std::time::Duration {
    let secs = match attempt {
        1 => 3,
        _ => 10,
    };
    std::time::Duration::from_secs(secs)
}

/// Heuristic: is this agent error worth an automatic retry?
///
/// Retries TRANSIENT infrastructure failures (rate limits, 5xx, connection /
/// network blips, dropped streams).  Never retries PERMANENT failures — auth
/// problems and context-limit errors, where a retry cannot help (context-limit
/// is handled separately by resuming, which compacts).
fn is_transient_error(msg: &str) -> bool {
    let m = msg.to_lowercase();
    const PERMANENT: &[&str] = &[
        "context",
        "too long",
        "maximum context",
        "401",
        "403",
        "unauthorized",
        "invalid api key",
        "authentication",
        "permission",
    ];
    if PERMANENT.iter().any(|p| m.contains(p)) {
        return false;
    }
    const TRANSIENT: &[&str] = &[
        "429",
        "rate limit",
        "rate_limit",
        "overloaded",
        "529",
        "502",
        "503",
        "504",
        "internal server error",
        "bad gateway",
        "service unavailable",
        "gateway timeout",
        "timeout",
        "timed out",
        "connection reset",
        "connection refused",
        "connection error",
        "econnreset",
        "broken pipe",
        "network",
        "temporarily unavailable",
        "fetch failed",
        "stream disconnected",
        "unexpected eof",
    ];
    TRANSIENT.iter().any(|t| m.contains(t))
}

/// Max automatic resumes after a CONTEXT-LIMIT error (claude compacts on resume).
const MAX_CONTEXT_RETRIES: u32 = 2;

/// Why a finished session is being auto-resumed.
enum RetryKind {
    /// Transient infra failure (rate limit / 5xx / network) — back off + resume.
    Transient,
    /// Ran out of context window — resume so the agent compacts and continues.
    ContextLimit,
}

/// Heuristic: did the agent fail because it ran out of context window?
///
/// Resuming compacts the session, so these are recoverable — distinct from the
/// transient infra errors handled by [`is_transient_error`] (which excludes
/// context errors) and from genuinely permanent failures.
fn is_context_limit_error(msg: &str) -> bool {
    let m = msg.to_lowercase();
    m.contains("prompt is too long")
        || m.contains("maximum context")
        || m.contains("context_length_exceeded")
        || m.contains("context window")
        || (m.contains("context")
            && (m.contains("too long") || m.contains("exceed") || m.contains("limit")))
}

/// Drive a session through `drive_session`, auto-resuming on RECOVERABLE failures.
///
/// The initial `handle` was created by the caller (a fresh `start` for
/// `run_prompt`, or a `--resume` for `run_continue_session`).  When a run ends in
/// a recoverable error it is resumed via `continue_session` (with `continue_prompt`)
/// so context is preserved:
/// - TRANSIENT infra errors (rate limit / 5xx / network) → back off, up to
///   [`MAX_AGENT_RETRIES`] times.
/// - CONTEXT-LIMIT errors → resume immediately (claude compacts on resume), up to
///   [`MAX_CONTEXT_RETRIES`] times.
///
/// Any other terminal status (success, permanent error, or budget exhausted) is
/// committed via `set_status`.
async fn drive_with_retries(
    shared: &Arc<Shared>,
    path: &Path,
    continue_prompt: &str,
    backend: &dyn AgentBackend,
    mut handle: crate::agent::SessionHandle,
) {
    let mut transient_attempt: u32 = 0;
    let mut context_attempt: u32 = 0;

    loop {
        let (terminal, summary) = drive_session(shared, handle).await;

        let kind = if let AgentStatus::Error(msg) = &terminal {
            if transient_attempt < MAX_AGENT_RETRIES && is_transient_error(msg) {
                Some((RetryKind::Transient, msg.clone()))
            } else if context_attempt < MAX_CONTEXT_RETRIES && is_context_limit_error(msg) {
                Some((RetryKind::ContextLimit, msg.clone()))
            } else {
                None
            }
        } else {
            None
        };

        let Some((kind, err)) = kind else {
            // Commit the terminal status (success, non-recoverable, or exhausted).
            shared
                .set_status(
                    path,
                    agent_status_to_worktree_status(&terminal),
                    summary,
                    None,
                )
                .await;
            return;
        };

        let (delay, status_msg) = match kind {
            RetryKind::Transient => {
                transient_attempt += 1;
                (
                    retry_backoff(transient_attempt),
                    format!(
                        "transient error — retrying ({transient_attempt}/{MAX_AGENT_RETRIES})…"
                    ),
                )
            }
            RetryKind::ContextLimit => {
                context_attempt += 1;
                (
                    std::time::Duration::from_secs(1),
                    format!(
                        "context limit — compacting & continuing ({context_attempt}/{MAX_CONTEXT_RETRIES})…"
                    ),
                )
            }
        };

        tracing::warn!(
            worktree = %path.display(),
            "daemon: recoverable agent error, resuming in {}s: {err}",
            delay.as_secs()
        );
        shared
            .set_status(path, WorktreeStatus::Running, Some(status_msg), None)
            .await;
        tokio::time::sleep(delay).await;

        // Resume the (now-captured) session so the retry keeps full context.
        let session_id = shared.session_id_for(path).await;
        match backend
            .continue_session(path, session_id.as_deref(), continue_prompt)
            .await
        {
            Ok(h) => handle = h,
            Err(e) => {
                shared
                    .set_status(
                        path,
                        agent_status_to_worktree_status(&AgentStatus::Error(format!("{e}"))),
                        None,
                        None,
                    )
                    .await;
                return;
            }
        }
    }
}

/// `RunBuiltin` — resolve a PR number, compose the prompt via `gh`, then run it
/// through the same path as `RunPrompt`.  Mirrors `App::spawn_gh_command`.
fn run_builtin(shared: Arc<Shared>, worktree_path: PathBuf, kind: BuiltinKind) {
    tokio::spawn(async move {
        let pr_opt = resolve_pr_number(&shared, &worktree_path).await;

        let result: Result<String> = match pr_opt {
            None => Err(anyhow::anyhow!(
                "no open PR found for worktree {}",
                worktree_path.display()
            )),
            Some(pr) => match kind {
                BuiltinKind::AddressPrComments => {
                    build_address_pr_comments_prompt(shared.gh.as_ref(), &worktree_path, pr).await
                }
                BuiltinKind::CheckCi => {
                    build_check_ci_prompt(shared.gh.as_ref(), &worktree_path, pr).await
                }
            },
        };

        match result {
            Ok(prompt) => run_prompt(Arc::clone(&shared), worktree_path, prompt, None).await,
            Err(e) => {
                shared.error(Some(worktree_path), format!("gh command error: {e}"));
            }
        }
    });
}

/// Resolve the PR number for a worktree: registry value, else `gh` lookup
/// (persisting + registry-updating on discovery).  Mirrors `App::resolve_pr_number`.
async fn resolve_pr_number(shared: &Arc<Shared>, worktree_path: &Path) -> Option<u64> {
    {
        let reg = shared.registry.lock().await;
        if let Some(view) = reg.worktrees.get(worktree_path) {
            if let Some(n) = view.pr_number {
                return Some(n);
            }
        }
    }

    match pr_for_current_branch(shared.gh.as_ref(), worktree_path).await {
        Ok(Some(n)) => {
            // Persist + reflect in registry.
            set_pr_number(shared, worktree_path, Some(n)).await;
            Some(n)
        }
        Ok(None) => None,
        Err(e) => {
            tracing::warn!("daemon: pr_for_current_branch failed: {e}");
            None
        }
    }
}

/// `SetAutoContinue` — update registry + persist + broadcast a fresh Snapshot.
async fn set_auto_continue(shared: &Arc<Shared>, path: &Path, enabled: bool) {
    {
        let mut reg = shared.registry.lock().await;
        if let Some(view) = reg.worktrees.get_mut(path) {
            view.auto_continue_on_merge = enabled;
        }
    }
    if let Some(root) = shared.project_root_for(path).await {
        if let Err(e) = state::update(&root, |st| st.set_auto_continue(path, enabled)) {
            tracing::warn!("daemon: failed to persist auto_continue: {e}");
        }
    } else {
        tracing::warn!(
            "daemon: no owning project for {} (auto_continue)",
            path.display()
        );
    }
    let snapshot = {
        let reg = shared.registry.lock().await;
        reg.snapshot()
    };
    shared.broadcast_snapshot(snapshot).await;
}

/// `SetPrNumber` — update registry + persist + refresh watch-set + Snapshot.
async fn set_pr_number(shared: &Arc<Shared>, path: &Path, pr: Option<u64>) {
    {
        let mut reg = shared.registry.lock().await;
        if let Some(view) = reg.worktrees.get_mut(path) {
            view.pr_number = pr;
        }
    }
    if let Some(root) = shared.project_root_for(path).await {
        if let Err(e) = state::update(&root, |st| st.set_pr_number(path, pr)) {
            tracing::warn!("daemon: failed to persist pr_number: {e}");
        }
    } else {
        tracing::warn!(
            "daemon: no owning project for {} (pr_number)",
            path.display()
        );
    }
    let snapshot = {
        let reg = shared.registry.lock().await;
        reg.snapshot()
    };
    shared.broadcast_snapshot(snapshot).await;
}

/// `NewWorktree` — generate a fresh UUID directory under the configured base,
/// namespaced as `<base>/<owner>/<project>/<uuid>`, create a detached worktree
/// there, record the prompt slug + name, refresh the registry, and broadcast.
/// When `prompt_body` is `Some`, additionally drive the agent on the new
/// worktree (same path as `RunPrompt`).  `automation` names the
/// `[[automations]]` entry starting it, recorded for cleanup and used in the
/// folder name; `name` replaces the default "Unnamed"; `parent` is the
/// worktree of the session that asked for it.
pub(crate) async fn new_worktree(
    shared: &Arc<Shared>,
    project: String,
    prompt_slug: Option<String>,
    prompt_body: Option<String>,
    automation: Option<&scheduler::config::Automation>,
    name: Option<String>,
    parent: Option<PathBuf>,
) -> Option<PathBuf> {
    let settings = automation.and_then(|a| a.agent.clone());
    // Resolve the target project's base dir + worktree settings up-front (clone
    // what we need so we don't hold the projects lock across git/state I/O).
    let resolved: Option<(PathBuf, PathBuf, WorktreeSettings, Option<AgentConfig>)> = {
        let projects = shared.projects.lock().await;
        projects.iter().find(|p| p.name == project).map(|p| {
            let agent = &p.project_config.agent;
            (
                p.root.clone(),
                p.project_config.worktrees_base(&p.root),
                p.project_config.worktree.clone(),
                runs_interactive(agent, p.backend_name).then(|| match &settings {
                    Some(s) => s.apply(agent),
                    None => agent.clone(),
                }),
            )
        })
    };
    let Some((root, base, project_worktree, interactive_agent)) = resolved else {
        shared.error(None, format!("unknown project: {project}"));
        return None;
    };

    // Resolve the effective setup command + timeout (project over global over
    // built-in default).
    let (setup_command, setup_timeout) = resolve_setup(&project_worktree, &shared.config.worktree);
    let setup_command = setup_command.filter(|_| automation.is_none_or(|a| a.setup));
    let karazhan_mcp = settings.as_ref().is_none_or(|s| s.karazhan_mcp);

    // Build `<base>/<owner>/<project>/<folder>` — consistent whether the base
    // comes from the XDG default or an explicit `worktrees_dir` override.
    let owner = projects::git_owner(&root);
    let path = base.join(&owner).join(&project).join(worktree_folder(
        automation.map(|a| a.name.as_str()),
        uuid::Uuid::new_v4(),
    ));
    let dir = path.parent().expect("path always has a parent");

    if let Err(e) = std::fs::create_dir_all(dir) {
        shared.error(
            None,
            format!("cannot create worktrees dir {}: {e}", dir.display()),
        );
        return None;
    }

    // Create the detached worktree using a fresh manager bound to this project's
    // root (manager is cheap; avoids holding the projects lock across git I/O).
    let manager = WorktreeManager::new(root.clone());
    let created = match manager.create_detached(&path) {
        Ok(wt) => wt,
        Err(e) => {
            shared.error(None, format!("create detached worktree failed: {e}"));
            return None;
        }
    };
    let canonical = created.path.clone();

    if prompt_slug.is_some() || automation.is_some() || name.is_some() || parent.is_some() {
        let result = state::update(&root, |st| {
            if let Some(w) = st.worktrees.iter_mut().find(|w| w.path == canonical) {
                w.prompt_slug = prompt_slug.clone();
                w.automation = automation.map(|a| a.name.clone());
                w.parent = parent;
                w.agent = settings.clone();
                if let Some(name) = name {
                    w.name = name;
                }
            }
        });
        let saved = match result {
            Ok(st) => st
                .worktrees
                .iter()
                .any(|w| w.path == canonical && w.agent == settings),
            Err(e) => {
                tracing::warn!("daemon: failed to persist new worktree metadata: {e}");
                false
            }
        };
        if settings.is_some() && !saved {
            let snapshot = shared.rebuild_registry().await;
            shared.broadcast_snapshot(snapshot).await;
            shared.error(
                Some(canonical),
                "agent not started: cannot save this automation's agent settings".to_string(),
            );
            return None;
        }
    }

    let snapshot = shared.rebuild_registry().await;
    shared.broadcast_snapshot(snapshot).await;

    let prompt_body = prompt_body.filter(|b| !b.trim().is_empty());
    if let Some(agent) = interactive_agent {
        launch_in_terminal(
            shared,
            &canonical,
            setup_command,
            prompt_body,
            &agent,
            karazhan_mcp,
        )
        .await;
        return Some(canonical);
    }
    if let Err(e) = shared.pty.create(&canonical, Vec::new()) {
        shared.error(Some(canonical.clone()), format!("terminal: {e}"));
    }

    // Setup-then-prompt sequence, in a spawned task so the daemon isn't blocked.
    //
    // 1. If a setup command is configured, run it non-interactively to
    //    completion or until the timeout (status → Running "running setup: …").
    //    On failure/timeout: surface an error but STILL proceed.
    // 2. Then, if a prompt was supplied, drive the agent on it; otherwise set
    //    the worktree back to Idle.
    if setup_command.is_some() || prompt_body.is_some() {
        let summary = setup_command
            .as_deref()
            .map(|c| format!("running setup: {}", truncate_command(c)));
        shared
            .set_status(&canonical, WorktreeStatus::Running, summary, None)
            .await;
    }
    let task_shared = Arc::clone(shared);
    let started = canonical.clone();
    tokio::spawn(async move {
        if let Some(command) = setup_command {
            tracing::info!(
                worktree = %canonical.display(),
                "daemon: running worktree setup ({}s timeout)",
                setup_timeout.as_secs()
            );
            match run_shell(&command, &canonical, setup_timeout, &[]).await {
                Ok(()) => {
                    tracing::info!(
                        worktree = %canonical.display(),
                        "daemon: worktree setup succeeded"
                    );
                }
                Err(e) => {
                    // Log + surface, but continue to the prompt regardless.
                    task_shared.error(Some(canonical.clone()), format!("setup failed: {e}"));
                }
            }
        }

        match prompt_body {
            Some(body) => run_prompt(task_shared, canonical, body, settings).await,
            None => {
                // No prompt → leave the worktree Idle once setup is done.
                task_shared
                    .set_status(&canonical, WorktreeStatus::Idle, None, None)
                    .await;
            }
        }
    });
    Some(started)
}

/// `AddProject` — validate + register the git repo at `path`, build a
/// `ProjectRuntime`, push it into `Shared.projects`, rebuild the registry +
/// watch-set, and broadcast a Snapshot.  On failure broadcast an Error.
async fn add_project(shared: &Arc<Shared>, path: &Path) {
    match projects::add(path) {
        Ok(project) => {
            // Skip if this project is already managed (dedupe by canonical path).
            let already = {
                let runtimes = shared.projects.lock().await;
                runtimes.iter().any(|p| p.root == project.path)
            };
            if !already {
                let runtime = ProjectRuntime::from_project(&project);
                shared.projects.lock().await.push(runtime);
            }
            tracing::info!(project = %project.name, "daemon: added project");
            let snapshot = shared.rebuild_registry().await;
            shared.broadcast_snapshot(snapshot).await;
        }
        Err(e) => {
            shared.error(None, format!("add project failed: {e}"));
        }
    }
}

/// `SetWorktreeName` — update the supervisor name dictionary (registry + state),
/// then broadcast a fresh Snapshot.
async fn set_worktree_name(shared: &Arc<Shared>, path: &Path, name: String) {
    {
        let mut reg = shared.registry.lock().await;
        if let Some(view) = reg.worktrees.get_mut(path) {
            view.name = name.clone();
        }
    }
    if let Some(root) = shared.project_root_for(path).await {
        if let Err(e) = state::update(&root, |st| st.set_name(path, name)) {
            tracing::warn!("daemon: failed to persist worktree name: {e}");
        }
    } else {
        tracing::warn!("daemon: no owning project for {} (name)", path.display());
    }
    let snapshot = {
        let reg = shared.registry.lock().await;
        reg.snapshot()
    };
    shared.broadcast_snapshot(snapshot).await;
}

/// `RemoveWorktree` — remove via the manager (always force), drop state + registry,
/// rebuild watch-set, and broadcast a fresh Snapshot.
pub(crate) async fn remove_worktree(shared: &Arc<Shared>, path: &Path, _force: bool) {
    let Some(root) = shared.project_root_for(path).await else {
        shared.error(
            Some(path.to_path_buf()),
            "no owning project for this worktree".to_string(),
        );
        return;
    };

    // Flip the card to "Deleting…" before the (potentially slow) git + fs
    // removal so the user sees the teardown is underway.  Broadcast happens
    // before the blocking remove call below.
    shared
        .set_status(
            path,
            WorktreeStatus::Deleting,
            Some("removing worktree".to_string()),
            None,
        )
        .await;
    // Fire-and-forget: frees the slots now, shells are reaped in the background.
    shared.registry.lock().await.interactive.remove(path);
    shared.pty.kill_worktree(path);
    if let Ok(canonical) = path.canonicalize() {
        shared.pty.kill_worktree(&canonical);
    }

    // The manager handles git + fs removal (always force per the spec).  This is
    // blocking I/O (git subprocess + recursive directory delete), so run it on
    // the blocking pool — never inline on an async worker — so it cannot stall
    // the runtime (handshakes, the watcher, other agents).
    let manager = WorktreeManager::new(root.clone());
    let rm_path = path.to_path_buf();
    let removal = tokio::task::spawn_blocking(move || manager.remove(&rm_path, true)).await;
    let remove_result = match removal {
        Ok(r) => r,
        Err(join_err) => Err(anyhow::anyhow!("removal task failed: {join_err}")),
    };
    match remove_result {
        Ok(()) => {
            tracing::info!("daemon: worktree removed from disk: {}", path.display());
            if let Ok(dir) = ipc::ensure_sock_dir() {
                let _ = std::fs::remove_file(configured::mcp_config_path(&dir, path));
            }
        }
        Err(e) => {
            // Removal failed — don't leave the card stuck on "Deleting…".
            shared
                .set_status(
                    path,
                    WorktreeStatus::Error,
                    Some(format!("remove failed: {e}")),
                    None,
                )
                .await;
            shared.error(
                Some(path.to_path_buf()),
                format!("remove worktree failed: {e}"),
            );
            return;
        }
    }

    // Drop the entry from the owning project's state.toml.  Use the canonical
    // path if possible; fall back to the raw path so stale entries are pruned.
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let result = state::update(&root, |st| {
        st.remove_worktree(&canonical);
        // Also try the raw path in case canonicalization diverged.
        st.remove_worktree(path);
    });
    if let Err(e) = result {
        tracing::warn!("daemon: failed to persist worktree removal: {e}");
    }

    // Drop from in-memory registry maps so the snapshot is clean even before
    // rebuild_registry() re-scans git.
    {
        let mut reg = shared.registry.lock().await;
        reg.worktrees.remove(path);
        reg.worktrees.remove(&canonical);
        reg.project_of.remove(path);
        reg.project_of.remove(&canonical);
        reg.order.retain(|p| p != path && p != &canonical);
        reg.summaries.remove(path);
        reg.summaries.remove(&canonical);
    }

    let snapshot = shared.rebuild_registry().await;
    shared.broadcast_snapshot(snapshot).await;
}

// ---------------------------------------------------------------------------
// Interactive claude in the terminal pane
// ---------------------------------------------------------------------------

/// Folder name for a new worktree: `auto-<automation>-<uuid>` for one an
/// automation starts (the name reduced to `[A-Za-z0-9_-]`), `kara-<uuid>`
/// otherwise.  Only the persisted `automation` marker identifies automation
/// worktrees; the folder name is for people.
pub(crate) fn worktree_folder(automation: Option<&str>, uuid: uuid::Uuid) -> String {
    let Some(name) = automation else {
        return format!("kara-{uuid}");
    };
    let safe: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .take(40)
        .collect();
    match safe.trim_matches('-') {
        "" => format!("auto-{uuid}"),
        safe => format!("auto-{safe}-{uuid}"),
    }
}

/// Whether new worktrees run `agent` interactively in their first terminal.
/// Only a real claude (not the Mock fallback) takes the session-id/settings
/// flags and hooks that keep karazhan's status in sync.
fn runs_interactive(agent: &AgentConfig, backend_name: &str) -> bool {
    backend_name == "Configured"
        && Path::new(&agent.command)
            .file_name()
            .is_some_and(|n| n == "claude")
}

/// `agent.args` without the headless-only (`-p`) flags.
fn interactive_args(agent: &AgentConfig) -> Vec<String> {
    let mut out = Vec::new();
    let mut args = agent.args.iter();
    while let Some(a) = args.next() {
        match a.as_str() {
            "--output-format" | "--input-format" | "--max-turns" => {
                args.next();
            }
            "-p"
            | "--print"
            | "--verbose"
            | "--include-partial-messages"
            | "--replay-user-messages" => {}
            _ if a.starts_with("--output-format=") || a.starts_with("--input-format=") => {}
            _ => out.push(a.clone()),
        }
    }
    out
}

/// Quote `s` as one POSIX shell word (left bare when that is safe).
fn sh_word(s: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "_-./=:,+@%".contains(c);
    if !s.is_empty() && s.chars().all(safe) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// The line typed into a new worktree's first terminal: setup (via `sh -c`,
/// as the background runner did), then claude, which only starts if setup
/// succeeded, then `end`, which reports the end however claude exited (or
/// never started).  Empty when there is nothing to run.
fn launch_line(setup: Option<&str>, claude: Option<&str>, end: &str) -> String {
    let setup = setup.map(|c| format!("sh -c {}", sh_word(c)));
    let run = [setup.as_deref(), claude]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" && ");
    if run.is_empty() {
        run
    } else {
        format!("{run}; {end}")
    }
}

/// `<karazhan> --agent-event <event>`, as run by claude's hooks.
fn agent_event_command(exe: &Path, event: AgentEvent) -> String {
    format!(
        "{} --agent-event {}",
        sh_word(&exe.to_string_lossy()),
        event.as_arg()
    )
}

/// `claude ... --mcp-config <mcp> --session-id <id> --settings <hooks> "$(cat <prompt file>)"`.
/// The prompt goes through a file: typed input before the shell starts is
/// subject to the tty's line limit (1024 bytes on macOS).  `--mcp-config`
/// takes several values, so a flag must follow it, never the prompt.
fn claude_command(
    agent: &AgentConfig,
    session_id: &str,
    settings: &Path,
    mcp: Option<&Path>,
    prompt: &Path,
) -> String {
    let mut words = vec![sh_word(&agent.command)];
    words.extend(interactive_args(agent).iter().map(|a| sh_word(a)));
    if let Some(mcp) = mcp {
        words.push(format!("--mcp-config {}", sh_word(&mcp.to_string_lossy())));
    }
    words.push(format!("--session-id {session_id}"));
    words.push(format!(
        "--settings {}",
        sh_word(&settings.to_string_lossy())
    ));
    words.push(format!("\"$(cat {})\"", sh_word(&prompt.to_string_lossy())));
    words.join(" ")
}

/// Claude Code settings whose hooks report to the daemon via
/// `karazhan --agent-event` (the worktree + slot come from the env the
/// terminal sets).
fn hooks_settings(exe: &Path) -> serde_json::Value {
    let hook = |matcher: &str, event: AgentEvent| {
        serde_json::json!({ "matcher": matcher, "hooks": [{
            "type": "command",
            "command": agent_event_command(exe, event),
            "timeout": 10,
        }]})
    };
    serde_json::json!({ "hooks": {
        "SessionStart": [hook("", AgentEvent::Start)],
        "UserPromptSubmit": [hook("", AgentEvent::Running)],
        "Stop": [hook("", AgentEvent::Done)],
        "Notification": [
            hook("permission_prompt", AgentEvent::Waiting),
            hook("idle_prompt", AgentEvent::Idle),
        ],
        "SessionEnd": [hook("", AgentEvent::End)],
    }})
}

/// Write the hooks settings, MCP config + `prompt` to the socket dir, pick the session id
/// (persisted on `SessionStart`), and return the claude command.
async fn prepare_claude(
    shared: &Arc<Shared>,
    path: &Path,
    agent: &AgentConfig,
    prompt: &str,
    exe: &Path,
    karazhan_mcp: bool,
) -> Result<String> {
    let dir = ipc::ensure_sock_dir()?;
    let settings = dir.join("claude-hooks.json");
    let content = hooks_settings(exe).to_string();
    // Only on change: a claude starting elsewhere may be reading it.
    if std::fs::read(&settings).ok().as_deref() != Some(content.as_bytes()) {
        std::fs::write(&settings, content)?;
    }
    let mcp = match karazhan_mcp {
        true => Some(configured::write_mcp_config(&dir, exe, path)?),
        false => None,
    };
    let session_id = uuid::Uuid::new_v4().to_string();
    // ponytail: prompt files are never deleted (a few KB per worktree); clean
    // them up on SessionStart if the dir ever grows.
    let prompt_file = dir.join("prompts").join(format!("{session_id}.md"));
    std::fs::create_dir_all(dir.join("prompts"))?;
    std::fs::write(&prompt_file, prompt)?;
    shared
        .registry
        .lock()
        .await
        .pending_session
        .insert(path.to_path_buf(), session_id.clone());
    Ok(claude_command(
        agent,
        &session_id,
        &settings,
        mcp.as_deref(),
        &prompt_file,
    ))
}

/// New worktree, interactive agent: open terminal 1 and type setup + claude.
async fn launch_in_terminal(
    shared: &Arc<Shared>,
    path: &Path,
    setup: Option<String>,
    prompt: Option<String>,
    agent: &AgentConfig,
    karazhan_mcp: bool,
) {
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => {
            shared.error(
                Some(path.to_path_buf()),
                format!("cannot locate karazhan: {e}"),
            );
            return;
        }
    };
    let claude = match prompt {
        Some(body) => match prepare_claude(shared, path, agent, &body, &exe, karazhan_mcp).await {
            Ok(c) => Some(c),
            Err(e) => {
                shared.error(
                    Some(path.to_path_buf()),
                    format!("cannot start claude: {e}"),
                );
                None
            }
        },
        None => None,
    };
    let end = agent_event_command(&exe, AgentEvent::End);
    let line = launch_line(setup.as_deref(), claude.as_deref(), &end);
    let input = if line.is_empty() {
        Vec::new()
    } else {
        // Running until `end` (or claude's hooks) say otherwise.
        let summary = setup.map(|c| format!("running setup: {}", truncate_command(&c)));
        shared
            .set_status(path, WorktreeStatus::Running, summary, None)
            .await;
        format!("{line}\r").into_bytes()
    };
    tracing::info!(worktree = %path.display(), "daemon: launching in terminal: {line}");
    if let Err(e) = shared.pty.create(path, input) {
        shared.error(Some(path.to_path_buf()), format!("terminal: {e}"));
        shared
            .set_status(path, WorktreeStatus::Idle, None, None)
            .await;
    }
}

/// Type `prompt` into the worktree's live interactive claude.  False when
/// there is none (run headless instead); true when it was pasted or refused.
async fn paste_into_claude(shared: &Arc<Shared>, path: &Path, prompt: &str) -> bool {
    let Some(claude) = shared.registry.lock().await.interactive.get(path).copied() else {
        return false;
    };
    let slot = claude.slot;
    if shared.pty.foreground(path, slot) != Some(claude.pgrp) {
        shared.registry.lock().await.interactive.remove(path);
        return false;
    }
    let refused = if claude.waiting {
        Some("is waiting for you")
    } else if !shared.pty.bracketed_paste(path, slot) {
        Some("is not ready for input")
    } else {
        None
    };
    if let Some(why) = refused {
        shared.error(
            Some(path.to_path_buf()),
            format!("claude in terminal {slot} {why}; prompt not sent"),
        );
        return true;
    }
    // No ESC, so the prompt cannot end the paste early.
    let text = format!("\x1b[200~{}\x1b[201~", prompt.replace('\x1b', ""));
    if !shared.pty.send(path, slot, text.into_bytes()) {
        shared.registry.lock().await.interactive.remove(path);
        return false;
    }
    tracing::info!(worktree = %path.display(), slot, "daemon: pasted prompt into claude");
    // ponytail: fixed delay so claude has taken the paste before Enter
    // submits it; watch the screen if it ever proves flaky.
    let pty = shared.pty.clone();
    let path = path.to_path_buf();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        pty.send(&path, slot, b"\r".to_vec());
    });
    true
}

/// A hook of the interactive claude in terminal `slot` of `path` fired.
async fn agent_event(shared: &Arc<Shared>, path: PathBuf, slot: u8, event: AgentEvent) {
    // A hook runs in claude's process group, so this is claude's.
    let pgrp = shared.pty.foreground(&path, slot);
    let (status, session_id) = {
        let mut reg = shared.registry.lock().await;
        let Some(view) = reg.worktrees.get_mut(&path) else {
            return;
        };
        if matches!(view.status, WorktreeStatus::Deleting) {
            return;
        }
        let running = matches!(view.status, WorktreeStatus::Running);
        if event == AgentEvent::Running {
            view.last_summary = None;
            reg.summaries.remove(&path);
        }
        match (event, pgrp) {
            (AgentEvent::End, _) => {
                if reg.interactive.get(&path).is_some_and(|c| c.slot == slot) {
                    reg.interactive.remove(&path);
                }
            }
            (_, Some(pgrp)) => {
                // Only a new turn or its end clears a waiting dialog.
                let waiting = match event {
                    AgentEvent::Waiting => true,
                    AgentEvent::Running | AgentEvent::Done => false,
                    _ => reg.interactive.get(&path).is_some_and(|c| c.waiting),
                };
                reg.interactive.insert(
                    path.clone(),
                    Claude {
                        slot,
                        pgrp,
                        waiting,
                    },
                );
            }
            (_, None) => {}
        }
        let session_id = if event == AgentEvent::Start {
            reg.pending_session.remove(&path)
        } else {
            None
        };
        let status = match event {
            AgentEvent::Start => None,
            AgentEvent::Running => Some(WorktreeStatus::Running),
            AgentEvent::Done | AgentEvent::Waiting | AgentEvent::Idle => {
                Some(WorktreeStatus::NeedsReview)
            }
            AgentEvent::End => running.then_some(WorktreeStatus::Idle),
        };
        (status, session_id)
    };
    if let Some(id) = session_id {
        shared.persist_session_id(&path, &id).await;
    }
    if let Some(status) = status {
        shared.set_status(&path, status, None, None).await;
    }
}

// ---------------------------------------------------------------------------
// Worktree setup: precedence resolver + non-interactive timed runner
// ---------------------------------------------------------------------------

/// Built-in default timeout (seconds) for the worktree setup command.
const DEFAULT_SETUP_TIMEOUT_SECS: u64 = 300;

/// Maximum number of stderr lines to retain from a setup command for error
/// reporting (mirrors the agent-session bound).
const SETUP_STDERR_MAX_LINES: usize = 100;
/// Maximum total bytes of setup stderr to retain (older lines dropped first).
const SETUP_STDERR_MAX_BYTES: usize = 8 * 1024;

/// Resolve the effective worktree-setup config for one project, applying
/// project-over-global-over-default precedence:
///
/// - `setup_command`  = `project.setup_command.or(global.setup_command)`
/// - `setup_timeout`  = `project.setup_timeout_seconds.or(global.setup_timeout_seconds)
///   .unwrap_or(300)` seconds.
fn resolve_setup(
    project: &WorktreeSettings,
    global: &WorktreeSettings,
) -> (Option<String>, std::time::Duration) {
    let command = project
        .setup_command
        .clone()
        .or_else(|| global.setup_command.clone());
    let timeout_secs = project
        .setup_timeout_seconds
        .or(global.setup_timeout_seconds)
        .unwrap_or(DEFAULT_SETUP_TIMEOUT_SECS);
    (command, std::time::Duration::from_secs(timeout_secs))
}

/// Failure from [`run_shell`]: carries a human-readable message (a stderr tail
/// for a non-zero exit, or a timeout notice).
#[derive(Debug)]
pub(crate) struct SetupError {
    message: String,
}

impl std::fmt::Display for SetupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// Run a worktree setup command NON-INTERACTIVELY to completion or until
/// `timeout`.
///
/// The command is launched as `sh -c "<command>"` with `cwd` as the working
/// directory.  STDIN is closed (`/dev/null`) so an interactive/TUI command can
/// never block waiting on input.  stdout + stderr are PIPED and drained
/// concurrently (logged; a bounded stderr tail is retained, mirroring
/// [`crate::agent::session`]).  `kill_on_drop(true)` plus an explicit kill on
/// timeout guarantee no orphaned child survives.
///
/// stdout/stderr are NEVER inherited to the terminal.
///
/// Error messages have no subject ("exited with status 3", "timed out after
/// 10s") so each caller can name what it ran.
///
/// - non-zero exit → `Err("exited with status N: <stderr tail>")`.
/// - timeout       → child is killed; `Err("timed out after {secs}s")`.
/// - success       → `Ok(())`.
pub(crate) async fn run_shell(
    command: &str,
    cwd: &Path,
    timeout: std::time::Duration,
    env: &[(&str, String)],
) -> std::result::Result<(), SetupError> {
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, BufReader};

    let mut child = match tokio::process::Command::new("sh")
        .arg("-c")
        .arg(command)
        .current_dir(cwd)
        .envs(env.iter().map(|(k, v)| (*k, v)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            return Err(SetupError {
                message: format!("failed to spawn: {e}"),
            });
        }
    };

    let cwd_owned = cwd.to_path_buf();

    // Drain stdout concurrently (logged at debug; not retained).
    let stdout_task = child.stdout.take().map(|stdout| {
        let cwd = cwd_owned.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                tracing::debug!(worktree = %cwd.display(), "stdout: {line}");
            }
        })
    });

    // Drain stderr concurrently into a bounded tail.
    let stderr_task = child.stderr.take().map(|stderr| {
        let cwd = cwd_owned.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stderr).lines();
            let mut lines: std::collections::VecDeque<String> = std::collections::VecDeque::new();
            let mut total_bytes: usize = 0;
            while let Ok(Some(line)) = reader.next_line().await {
                tracing::debug!(worktree = %cwd.display(), "stderr: {line}");
                total_bytes += line.len() + 1;
                lines.push_back(line);
                while lines.len() > SETUP_STDERR_MAX_LINES || total_bytes > SETUP_STDERR_MAX_BYTES {
                    if let Some(evicted) = lines.pop_front() {
                        total_bytes = total_bytes.saturating_sub(evicted.len() + 1);
                    } else {
                        break;
                    }
                }
            }
            lines.into_iter().collect::<Vec<_>>().join("\n")
        })
    });

    // Wait for exit, enforcing the timeout.
    match tokio::time::timeout(timeout, child.wait()).await {
        Err(_elapsed) => {
            // Timed out: kill the child (kill_on_drop also covers this) and fail.
            let _ = child.start_kill();
            let _ = child.wait().await;
            if let Some(t) = stdout_task {
                t.abort();
            }
            if let Some(t) = stderr_task {
                t.abort();
            }
            Err(SetupError {
                message: format!("timed out after {}s", timeout.as_secs()),
            })
        }
        Ok(wait_result) => {
            if let Some(t) = stdout_task {
                let _ = t.await;
            }
            let stderr_tail = if let Some(t) = stderr_task {
                t.await.unwrap_or_default()
            } else {
                String::new()
            };
            match wait_result {
                Ok(status) if status.success() => Ok(()),
                Ok(status) => Err(SetupError {
                    message: compose_setup_error(describe_exit(status), &stderr_tail),
                }),
                Err(e) => Err(SetupError {
                    message: format!("failed to wait: {e}"),
                }),
            }
        }
    }
}

/// "exited with status 3" or "killed by signal 9", without the std
/// `ExitStatus` Display's own "exit status:" prefix.
fn describe_exit(status: std::process::ExitStatus) -> String {
    use std::os::unix::process::ExitStatusExt;
    match (status.code(), status.signal()) {
        (Some(code), _) => format!("exited with status {code}"),
        (None, Some(signal)) => format!("killed by signal {signal}"),
        (None, None) => status.to_string(),
    }
}

/// Compose a setup error from a base reason + optional stderr tail.
fn compose_setup_error(base: String, stderr_tail: &str) -> String {
    let tail = stderr_tail.trim();
    if tail.is_empty() {
        base
    } else {
        format!("{base}: {tail}")
    }
}

/// Truncate a command for a status summary line (keeps the UI legible).
fn truncate_command(command: &str) -> String {
    const MAX: usize = 80;
    let one_line = command.replace('\n', " ");
    if one_line.chars().count() > MAX {
        let t: String = one_line.chars().take(MAX).collect();
        format!("{t}…")
    } else {
        one_line
    }
}

// ---------------------------------------------------------------------------
// Backend selection
// ---------------------------------------------------------------------------

/// Choose the active agent backend at startup.
///
/// Uses the project config's `agent.command`.  If that command is runnable
/// (found on PATH via `--version` probe), returns a [`ConfiguredBackend`];
/// otherwise falls back to [`MockBackend`] with a warning.
fn select_backend(project_cfg: ProjectConfig) -> (Arc<dyn AgentBackend>, &'static str) {
    let command = &project_cfg.agent.command;
    if command_on_path(command) {
        tracing::info!("daemon: agent backend ConfiguredBackend ({command} found on PATH)");
        (
            Arc::new(ConfiguredBackend {
                mcp: ipc::ensure_sock_dir()
                    .ok()
                    .zip(std::env::current_exe().ok())
                    .map(|(dir, exe)| McpInject { dir, exe }),
                agent: project_cfg.agent,
            }),
            "Configured",
        )
    } else {
        tracing::warn!("daemon: agent backend MockBackend ({command} not found on PATH)");
        (Arc::new(MockBackend::new()), "Mock")
    }
}

/// Best-effort check: run `<command> --version` and see if it exits cleanly.
fn command_on_path(command: &str) -> bool {
    use std::process::Command;
    Command::new(command)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Autostart: double-fork helper
// ---------------------------------------------------------------------------

/// Spawn a detached supervisor daemon via the classic double-fork dance.
///
/// 1. `fork()` → parent waits for the intermediate child and returns `Ok`.
/// 2. Intermediate child `setsid()` (new session, no controlling terminal),
///    then `fork()` again and exits, orphaning the grandchild to init.
/// 3. Grandchild redirects stdin from `/dev/null` and stdout/stderr to the
///    daemon logfile, then `exec`s the current executable with `--supervisor`.
///    `exec` replaces the process image, so this branch never returns.
///
/// Unix-only (the whole app targets unix / macOS).
pub fn spawn_supervisor() -> Result<()> {
    use nix::sys::wait::waitpid;
    use nix::unistd::{fork, ForkResult};

    // Resolve the logfile path up-front (cheap, no fork in between).
    let sock_dir = ipc::ensure_sock_dir().context("failed to create socket directory")?;
    let logfile = ipc::logfile_path(&sock_dir.join("sock"));

    // SAFETY: between fork() and exec()/_exit() in the children we only call
    // async-signal-safe operations (fork, setsid, open, dup2, exec) plus the
    // pre-resolved owned paths.  No allocation-heavy or lock-taking code runs in
    // the child before exec.
    match unsafe { fork() }.context("first fork failed")? {
        ForkResult::Parent { child } => {
            // Reap the intermediate child so it does not become a zombie.
            let _ = waitpid(child, None);
            Ok(())
        }
        ForkResult::Child => {
            // Intermediate child: detach into a new session.
            if nix::unistd::setsid().is_err() {
                // Cannot recover in the child; bail hard.
                unsafe { libc_exit(1) };
            }

            match unsafe { fork() } {
                Ok(ForkResult::Parent { .. }) => {
                    // Parent-of-grandchild exits immediately, orphaning the grandchild.
                    unsafe { libc_exit(0) };
                }
                Ok(ForkResult::Child) => {
                    // Grandchild: redirect std streams, then exec self.
                    redirect_std_to_log(&logfile);
                    let _ = exec_self_supervisor();
                    // exec only returns on error.
                    unsafe { libc_exit(1) };
                }
                Err(_) => unsafe { libc_exit(1) },
            }
        }
    }
}

/// Redirect stdin←/dev/null and stdout/stderr→logfile in the current process.
fn redirect_std_to_log(logfile: &Path) {
    use std::os::unix::io::AsRawFd;

    if let Ok(devnull) = std::fs::OpenOptions::new().read(true).open("/dev/null") {
        let _ = nix::unistd::dup2(devnull.as_raw_fd(), 0);
    }
    if let Ok(log) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(logfile)
    {
        let fd = log.as_raw_fd();
        let _ = nix::unistd::dup2(fd, 1);
        let _ = nix::unistd::dup2(fd, 2);
        // Keep `log` alive long enough for the dup2 calls; leaking is fine since
        // we are about to exec (the new image inherits fds 1/2 already dup'd).
        std::mem::forget(log);
    }
}

/// `exec` the current executable with the `--supervisor` flag.  Returns only on
/// error (success replaces the process image).
fn exec_self_supervisor() -> Result<()> {
    use std::os::unix::process::CommandExt;

    let exe = std::env::current_exe().context("cannot resolve current_exe")?;
    let err = std::process::Command::new(exe).arg("--supervisor").exec();
    Err(anyhow::anyhow!("exec --supervisor failed: {err}"))
}

/// Minimal `_exit` wrapper (async-signal-safe) for child branches.
unsafe fn libc_exit(code: i32) -> ! {
    // `std::process::exit` runs atexit handlers / flushes; in a forked child we
    // want the raw `_exit`.  nix re-exports libc, so use it directly.
    nix::libc::_exit(code)
}

// ---------------------------------------------------------------------------
// wait_for_socket — used by the client (8c)
// ---------------------------------------------------------------------------

/// Poll-connect to `path` until it accepts a connection or `timeout` elapses.
pub async fn wait_for_socket(path: &Path, timeout: std::time::Duration) -> Result<()> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match UnixStream::connect(path).await {
            Ok(_) => return Ok(()),
            Err(_) if std::time::Instant::now() < deadline => {
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            Err(e) => {
                return Err(anyhow::anyhow!(
                    "timed out waiting for socket {}: {e}",
                    path.display()
                ));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::mock::MockGh;
    use crate::ipc::AutomationOutcome;
    use std::process::Command;
    use std::time::Duration;

    // -- Test fixtures --------------------------------------------------------

    /// Create a real temporary git repository (mirrors the worktree-test fixture).
    fn make_temp_repo() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        let run = |args: &[&str]| {
            let status = Command::new("git")
                .args(args)
                .current_dir(&root)
                .status()
                .unwrap_or_else(|e| panic!("git {args:?} failed: {e}"));
            assert!(status.success(), "git {args:?} non-zero");
        };
        run(&["init"]);
        run(&["config", "user.email", "test@karazhan.test"]);
        run(&["config", "user.name", "Karazhan Test"]);
        std::fs::write(root.join("README.md"), "karazhan test\n").expect("write README");
        run(&["add", "README.md"]);
        run(&["commit", "-m", "initial"]);
        (dir, root)
    }

    /// Build a `ProjectRuntime` over a temp repo with a fast MockBackend.
    fn make_runtime(name: &str, root: PathBuf) -> ProjectRuntime {
        ProjectRuntime {
            name: name.to_string(),
            root: root.clone(),
            manager: WorktreeManager::new(root),
            project_config: ProjectConfig::default(),
            backend: Arc::new(MockBackend {
                delay: Duration::from_millis(5),
            }),
            backend_name: "Mock",
            hooks: Vec::new(),
        }
    }

    /// Build a `Shared` over one or more temp-repo projects with a MockGh.
    /// The registry is built across all supplied projects.
    async fn make_shared_with(projects: Vec<ProjectRuntime>, gh: Arc<dyn GhRunner>) -> Arc<Shared> {
        make_shared_with_config(projects, gh, Config::default(), BROADCAST_CAP).await
    }

    /// `make_shared_with`, with an explicit global [`Config`] (for hook tests)
    /// and broadcast capacity (for lag tests).
    async fn make_shared_with_config(
        projects: Vec<ProjectRuntime>,
        gh: Arc<dyn GhRunner>,
        config: Config,
        cap: usize,
    ) -> Arc<Shared> {
        let (events, _rx) = broadcast::channel::<SupervisorMsg>(cap);
        let shared = Arc::new(Shared::new(projects, gh, config, events));
        shared.rebuild_registry().await;
        shared
    }

    /// Convenience: single-project `Shared` named "proj" over `root`.
    async fn make_shared(root: PathBuf, gh: Arc<dyn GhRunner>) -> Arc<Shared> {
        make_shared_with(vec![make_runtime("proj", root)], gh).await
    }

    /// The root of the first managed project (used by seed-based tests).
    async fn primary_root(shared: &Arc<Shared>) -> PathBuf {
        shared.projects.lock().await[0].root.clone()
    }

    /// The name of the first managed project.
    async fn primary_name(shared: &Arc<Shared>) -> String {
        shared.projects.lock().await[0].name.clone()
    }

    /// Seed a single worktree directly into the registry + the owning project's
    /// state for tests that don't want to spin a real `git worktree add`.  The
    /// worktree is tagged with the first project and registered in `project_of`
    /// so state-write resolution finds the right repo.
    async fn seed_worktree(
        shared: &Arc<Shared>,
        path: &Path,
        auto_continue: bool,
        pr: Option<u64>,
    ) {
        let project_name = primary_name(shared).await;
        let root = primary_root(shared).await;
        let now = chrono::Utc::now();
        let wt = crate::worktree::model::Worktree {
            path: path.to_path_buf(),
            name: "Unnamed".to_string(),
            branch: "feat".to_string(),
            prompt_slug: None,
            pr_number: pr,
            pr_url: None,
            pr_title: None,
            auto_continue_on_merge: auto_continue,
            status: WorktreeStatus::Idle,
            pr_status: crate::worktree::model::PrStatus::NoPr,
            unresolved_comments: None,
            created_at: now,
            updated_at: now,
            session_id: None,
            automation: None,
            parent: None,
            agent: None,
        };
        {
            let mut reg = shared.registry.lock().await;
            reg.worktrees.insert(
                path.to_path_buf(),
                ipc::WorktreeView::from_worktree(&wt, project_name.clone(), None),
            );
            reg.project_of
                .insert(path.to_path_buf(), project_name.clone());
            if !reg.order.iter().any(|p| p == path) {
                reg.order.push(path.to_path_buf());
            }
        }
        let mut st = state::load(&root).expect("load state");
        st.upsert_worktree(wt);
        state::save(&root, &st).expect("save state");
    }

    // -- RunPrompt ------------------------------------------------------------

    #[tokio::test]
    async fn run_prompt_sets_running_then_needs_review() {
        let (_dir, root) = make_temp_repo();
        let gh: Arc<dyn GhRunner> = Arc::new(MockGh::new(vec![]));
        let shared = make_shared(root, gh).await;

        let path = PathBuf::from("/tmp/run-prompt-wt");
        seed_worktree(&shared, &path, false, None).await;

        let mut sub = shared.events.subscribe();

        handle_client_msg(
            &shared,
            ClientMsg::RunPrompt {
                worktree_path: path.clone(),
                prompt: "do the thing".to_string(),
            },
        )
        .await;

        // First broadcast: Running.
        let first = tokio::time::timeout(Duration::from_secs(2), sub.recv())
            .await
            .expect("timeout")
            .expect("recv");
        assert!(matches!(
            first,
            SupervisorMsg::StatusChanged {
                status: WorktreeStatus::Running,
                ..
            }
        ));

        // Collect subsequent updates; expect to eventually reach NeedsReview (Done).
        let mut reached_review = false;
        for _ in 0..5 {
            match tokio::time::timeout(Duration::from_secs(2), sub.recv()).await {
                Ok(Ok(SupervisorMsg::StatusChanged { status, .. })) => {
                    if status == WorktreeStatus::NeedsReview {
                        reached_review = true;
                        break;
                    }
                }
                Ok(Ok(_)) => {}
                _ => break,
            }
        }
        assert!(reached_review, "expected NeedsReview after mock session");

        let reg = shared.registry.lock().await;
        assert_eq!(
            reg.worktrees.get(&path).map(|v| v.status.clone()),
            Some(WorktreeStatus::NeedsReview)
        );
    }

    #[test]
    fn transient_error_classifier() {
        // Transient infra failures → retry.
        for m in [
            "API Error: 429 rate_limit_exceeded",
            "Overloaded",
            "API Error: 529",
            "503 Service Unavailable",
            "fetch failed: ECONNRESET",
            "connection reset by peer",
            "stream disconnected unexpectedly",
            "request timed out",
        ] {
            assert!(is_transient_error(m), "expected transient: {m}");
        }
        // Permanent failures → never retry.
        for m in [
            "prompt is too long: exceeds maximum context window",
            "401 Unauthorized",
            "invalid api key",
            "permission denied",
            "the agent did the wrong thing",
        ] {
            assert!(!is_transient_error(m), "expected NOT transient: {m}");
        }
    }

    #[test]
    fn context_limit_classifier() {
        for m in [
            "prompt is too long: 250000 tokens > 200000 maximum",
            "maximum context length exceeded",
            "context_length_exceeded",
            "the context window is full",
            "context limit reached",
        ] {
            assert!(is_context_limit_error(m), "expected context-limit: {m}");
            // Context-limit must NOT also be treated as a transient infra error
            // (they take different recovery paths).
            assert!(
                !is_transient_error(m),
                "context-limit must not be transient: {m}"
            );
        }
        // Non-context errors.
        for m in ["429 rate limit", "the agent failed the task"] {
            assert!(!is_context_limit_error(m), "not context-limit: {m}");
        }
    }

    #[tokio::test]
    async fn resume_session_drives_running_then_needs_review() {
        let (_dir, root) = make_temp_repo();
        let gh: Arc<dyn GhRunner> = Arc::new(MockGh::new(vec![]));
        let shared = make_shared(root, gh).await;

        let path = PathBuf::from("/tmp/resume-wt");
        seed_worktree(&shared, &path, false, None).await;

        let mut sub = shared.events.subscribe();

        handle_client_msg(
            &shared,
            ClientMsg::ResumeSession {
                worktree_path: path.clone(),
            },
        )
        .await;

        // First broadcast: Running.
        let first = tokio::time::timeout(Duration::from_secs(2), sub.recv())
            .await
            .expect("timeout")
            .expect("recv");
        assert!(matches!(
            first,
            SupervisorMsg::StatusChanged {
                status: WorktreeStatus::Running,
                ..
            }
        ));

        // Eventually reaches NeedsReview (mock continue_session → Done).
        let mut reached_review = false;
        for _ in 0..5 {
            match tokio::time::timeout(Duration::from_secs(2), sub.recv()).await {
                Ok(Ok(SupervisorMsg::StatusChanged { status, .. })) => {
                    if status == WorktreeStatus::NeedsReview {
                        reached_review = true;
                        break;
                    }
                }
                Ok(Ok(_)) => {}
                _ => break,
            }
        }
        assert!(reached_review, "expected NeedsReview after resumed session");
    }

    // -- SetAutoContinue ------------------------------------------------------

    #[tokio::test]
    async fn set_auto_continue_persists_and_reflects() {
        let (_dir, root) = make_temp_repo();
        let gh: Arc<dyn GhRunner> = Arc::new(MockGh::new(vec![]));
        let shared = make_shared(root.clone(), gh).await;

        let path = PathBuf::from("/tmp/ac-wt");
        seed_worktree(&shared, &path, false, None).await;

        handle_client_msg(
            &shared,
            ClientMsg::SetAutoContinue {
                worktree_path: path.clone(),
                enabled: true,
            },
        )
        .await;

        // Registry reflects it.
        {
            let reg = shared.registry.lock().await;
            assert!(reg.worktrees.get(&path).unwrap().auto_continue_on_merge);
        }
        // State persists it.
        let st = state::load(&root).expect("load");
        assert!(
            st.worktrees
                .iter()
                .find(|w| w.path == path)
                .unwrap()
                .auto_continue_on_merge
        );
    }

    // -- pr_status poller reads pr_status.toml and emits changes -------------

    #[tokio::test]
    async fn pr_status_poller_emits_from_file_then_suppresses_noop() {
        let (_dir, root) = make_temp_repo();
        let gh: Arc<dyn GhRunner> = Arc::new(MockGh::new(vec![]));
        let shared = make_shared(root.clone(), gh).await;

        let wt_path = PathBuf::from("/tmp/poller-wt");
        seed_worktree(&shared, &wt_path, false, None).await;

        // The standalone watcher would have written this file; emulate it.
        let mut file = crate::pr_status_store::PrStatusFile::default();
        file.upsert(crate::pr_status_store::PrStatusEntry {
            path: wt_path.clone(),
            pr_status: PrStatus::Open,
            pr_number: Some(42),
            pr_url: Some("https://github.com/o/r/pull/42".to_string()),
            pr_title: Some("A PR".to_string()),
            unresolved_comments: Some(2),
            updated_at: chrono::Utc::now(),
        });
        crate::pr_status_store::save(&root, &file).expect("save pr_status.toml");

        let (tx, mut rx) = mpsc::channel::<AppEvent>(16);
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let handle = spawn_pr_status_poller(
            Arc::clone(&shared),
            tx,
            std::time::Duration::from_millis(10),
            shutdown_rx,
        );

        // First tick emits the file's contents.
        let ev = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("timeout waiting for poller emit")
            .expect("channel closed");
        match ev {
            AppEvent::PrStatusChanged {
                worktree_path,
                pr_status,
                pr_number,
                unresolved_comments,
                ..
            } => {
                assert_eq!(worktree_path, wt_path);
                assert_eq!(pr_status, PrStatus::Open);
                assert_eq!(pr_number, Some(42));
                assert_eq!(unresolved_comments, Some(2));
            }
            other => panic!("expected PrStatusChanged, got {other:?}"),
        }

        // The file is unchanged, so subsequent ticks must NOT re-emit.
        let noop = tokio::time::timeout(std::time::Duration::from_millis(80), rx.recv()).await;
        assert!(
            noop.is_err(),
            "unchanged pr_status.toml must not produce a repeat emit"
        );

        let _ = shutdown_tx.send(true);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), handle).await;
    }

    // -- Refresh rebuilds from a real temp repo ------------------------------

    #[tokio::test]
    async fn refresh_rebuilds_registry_from_repo() {
        let (_dir, root) = make_temp_repo();
        let wt_dir = tempfile::tempdir().expect("wt tempdir");
        let gh: Arc<dyn GhRunner> = Arc::new(MockGh::new(vec![]));
        let shared = make_shared(root.clone(), gh).await;

        // Create a real worktree on disk via a manager bound to the project root.
        WorktreeManager::new(root.clone())
            .create(Some("slug".to_string()), "feat-x", wt_dir.path())
            .expect("create worktree");
        let canonical = wt_dir.path().canonicalize().expect("canonicalize");

        handle_client_msg(&shared, ClientMsg::Refresh).await;

        let reg = shared.registry.lock().await;
        assert!(
            reg.worktrees.contains_key(&canonical),
            "refresh should pick up the created worktree; got {:?}",
            reg.worktrees.keys().collect::<Vec<_>>()
        );
    }

    // -- NewWorktree ----------------------------------------------------------

    #[tokio::test]
    async fn new_worktree_blank_creates_detached_unnamed_under_base() {
        let (_dir, root) = make_temp_repo();
        let gh: Arc<dyn GhRunner> = Arc::new(MockGh::new(vec![]));
        let shared = make_shared(root.clone(), gh).await;

        handle_client_msg(
            &shared,
            ClientMsg::NewWorktree {
                project: "proj".to_string(),
                prompt_slug: None,
                prompt_body: None,
                parent: None,
            },
        )
        .await;

        let reg = shared.registry.lock().await;
        // Filter for the newly-created detached worktree (path contains /local/proj/).
        let created: Vec<_> = reg
            .worktrees
            .values()
            .filter(|v| v.path.to_string_lossy().contains("/local/proj/"))
            .collect();
        assert_eq!(
            created.len(),
            1,
            "exactly one new detached worktree under /local/proj/"
        );
        let wt = created[0];
        assert_eq!(wt.name, "Unnamed");
        assert_eq!(wt.branch, "HEAD");
        assert!(wt.prompt_slug.is_none());

        // A worktree made from the TUI lives in `kara-<uuid>`.
        let dir_name = wt.path.file_name().unwrap().to_string_lossy();
        assert!(
            dir_name
                .strip_prefix("kara-")
                .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok()),
            "leaf dir name should be kara-<uuid>, got {dir_name}"
        );
    }

    #[tokio::test]
    async fn new_worktree_records_its_parent_across_a_restart() {
        let (_dir, root) = make_temp_repo();
        let gh: Arc<dyn GhRunner> = Arc::new(MockGh::new(vec![]));
        let shared = make_shared(root.clone(), gh).await;
        let parent = root.canonicalize().unwrap();

        handle_client_msg(
            &shared,
            ClientMsg::NewWorktree {
                project: "proj".to_string(),
                prompt_slug: None,
                prompt_body: None,
                parent: Some(parent.clone()),
            },
        )
        .await;

        let created = {
            let reg = shared.registry.lock().await;
            let v = reg
                .worktrees
                .values()
                .find(|v| v.path.to_string_lossy().contains("/local/proj/"))
                .expect("the new worktree")
                .clone();
            assert_eq!(v.parent.as_ref(), Some(&parent));
            v.path
        };
        let reloaded = WorktreeManager::new(root).list().unwrap();
        let wt = reloaded.iter().find(|w| w.path == created).unwrap();
        assert_eq!(wt.parent, Some(parent), "read back from state.toml");
    }

    #[tokio::test]
    async fn new_worktree_with_prompt_drives_agent_to_running() {
        let (_dir, root) = make_temp_repo();
        let gh: Arc<dyn GhRunner> = Arc::new(MockGh::new(vec![]));
        let shared = make_shared(root.clone(), gh).await;

        let mut sub = shared.events.subscribe();

        handle_client_msg(
            &shared,
            ClientMsg::NewWorktree {
                project: "proj".to_string(),
                prompt_slug: Some("refactor".to_string()),
                prompt_body: Some("do the refactor".to_string()),
                parent: None,
            },
        )
        .await;

        // Expect: the Snapshot after creation, then a Running StatusChanged.
        let mut saw_running = false;
        for _ in 0..6 {
            match tokio::time::timeout(Duration::from_secs(2), sub.recv()).await {
                Ok(Ok(SupervisorMsg::StatusChanged {
                    status: WorktreeStatus::Running,
                    ..
                })) => {
                    saw_running = true;
                    break;
                }
                Ok(Ok(_)) => {}
                _ => break,
            }
        }
        assert!(saw_running, "expected Running status from the new worktree");

        // The prompt slug is recorded on the new worktree.
        let reg = shared.registry.lock().await;
        let slug = reg.worktrees.values().find_map(|v| v.prompt_slug.clone());
        assert_eq!(slug.as_deref(), Some("refactor"));
    }

    // -- SetWorktreeName ------------------------------------------------------

    #[tokio::test]
    async fn set_worktree_name_updates_registry_and_state() {
        let (_dir, root) = make_temp_repo();
        let gh: Arc<dyn GhRunner> = Arc::new(MockGh::new(vec![]));
        let shared = make_shared(root.clone(), gh).await;

        let path = PathBuf::from("/tmp/name-wt");
        seed_worktree(&shared, &path, false, None).await;

        handle_client_msg(
            &shared,
            ClientMsg::SetWorktreeName {
                worktree_path: path.clone(),
                name: "renamed".to_string(),
            },
        )
        .await;

        {
            let reg = shared.registry.lock().await;
            assert_eq!(reg.worktrees.get(&path).unwrap().name, "renamed");
        }
        let st = state::load(&root).expect("load");
        assert_eq!(
            st.worktrees.iter().find(|w| w.path == path).unwrap().name,
            "renamed"
        );
    }

    // -- RemoveWorktree -------------------------------------------------------

    #[tokio::test]
    async fn remove_worktree_kills_sessions() {
        let (_dir, root) = make_temp_repo();
        let wt_dir = tempfile::tempdir().expect("wt tempdir");
        let gh: Arc<dyn GhRunner> = Arc::new(MockGh::new(vec![]));
        let shared = make_shared(root.clone(), gh).await;

        // Create a real worktree on disk.
        let manager = WorktreeManager::new(root.clone());
        manager
            .create_detached(wt_dir.path())
            .expect("create_detached");
        let canonical = wt_dir.path().canonicalize().expect("canonicalize");

        // Rebuild registry so the daemon knows about it.
        shared.rebuild_registry().await;
        {
            let reg = shared.registry.lock().await;
            assert!(
                reg.worktrees.contains_key(&canonical),
                "worktree should be in registry before removal"
            );
        }

        // Drive the removal directly.  (The `RemoveWorktree` dispatch arm now
        // just spawns this as a detached task so the connection loop stays
        // responsive; awaiting it here keeps the assertion deterministic while
        // still exercising the full git + fs + registry teardown path.)
        let mut conn = pty::Conn::default();
        for _ in 0..2 {
            let attach = ipc::TermCmd::Attach {
                worktree_path: canonical.clone(),
                slot: None,
                rows: 24,
                cols: 80,
            };
            assert!(shared.pty.handle(&mut conn, attach).is_none());
        }
        assert_eq!(shared.pty.sessions_msgs().len(), 1);
        let start = std::time::Instant::now();
        remove_worktree(&shared, &canonical, true).await;
        // Sessions are gone at once; the kill's 2 s reap grace is not awaited.
        assert!(
            shared.pty.sessions_msgs().is_empty(),
            "sessions survived removal"
        );
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "removal waited on the kill"
        );

        // Registry must no longer contain the worktree.
        {
            let reg = shared.registry.lock().await;
            assert!(
                !reg.worktrees.contains_key(&canonical),
                "worktree must be absent from registry after removal"
            );
        }

        // state.toml must not list it.
        let st = state::load(&root).expect("load state");
        assert!(
            st.worktrees.iter().all(|w| w.path != canonical),
            "removed worktree must not appear in state.toml"
        );

        // git worktree list must not contain the path.
        let output = std::process::Command::new("git")
            .args(["worktree", "list", "--porcelain"])
            .current_dir(&root)
            .output()
            .expect("git worktree list");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            !stdout.contains(canonical.to_string_lossy().as_ref()),
            "removed worktree must not appear in git worktree list"
        );
    }

    // -- Single-instance lock -------------------------------------------------

    #[test]
    fn instance_lock_admits_one_daemon_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("supervisor.lock");
        let barrier = std::sync::Barrier::new(8);
        let locks: Vec<_> = std::thread::scope(|s| {
            let starts: Vec<_> = (0..8)
                .map(|_| {
                    s.spawn(|| {
                        barrier.wait();
                        try_lock_instance(&path).unwrap()
                    })
                })
                .collect();
            starts.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(locks.iter().filter(|l| l.is_some()).count(), 1);
        assert!(try_lock_instance(&path).unwrap().is_none());

        drop(locks);
        assert!(
            try_lock_instance(&path).unwrap().is_some(),
            "a start after the holder exits takes over"
        );
    }

    // -- Connection loop: lag resync -----------------------------------------

    #[tokio::test]
    async fn lagged_client_receives_fresh_snapshot() {
        let (_dir, root) = make_temp_repo();
        let shared = make_shared_with_config(
            vec![make_runtime("proj", root)],
            Arc::new(MockGh::new(vec![])),
            Config::default(),
            2,
        )
        .await;
        let (mut client, server) = UnixStream::pair().expect("socket pair");
        let (shutdown_tx, _shutdown_rx) = mpsc::channel(1);
        tokio::spawn(handle_conn(Arc::clone(&shared), server, shutdown_tx));

        ipc::write_frame_async(
            &mut client,
            &HandshakeReq {
                protocol: ipc::PROTOCOL_VERSION,
                client_pid: 1,
            },
        )
        .await
        .unwrap();
        let resp: HandshakeResp = ipc::read_frame_async(&mut client).await.unwrap();
        assert!(matches!(resp, HandshakeResp::Ok { .. }));
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while shared.events.receiver_count() == 0 {
            assert!(std::time::Instant::now() < deadline, "never subscribed");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // Without reading: far more than `cap` deltas, big enough to fill the
        // socket buffer so the writer blocks and the subscriber lags.
        for i in 0..50 {
            shared.broadcast(SupervisorMsg::StatusChanged {
                worktree_path: PathBuf::from(format!("/wt/{i}")),
                status: WorktreeStatus::Idle,
                summary: Some("x".repeat(4096)),
                activity: None,
                turns: 0,
                tokens: 0,
                run_started_at: None,
            });
        }

        // Any deltas written before the lag was noticed, then the resync.
        loop {
            let msg: SupervisorMsg =
                tokio::time::timeout(Duration::from_secs(10), ipc::read_frame_async(&mut client))
                    .await
                    .expect("snapshot after lag")
                    .unwrap();
            match msg {
                SupervisorMsg::StatusChanged { .. } => {}
                SupervisorMsg::Snapshot { .. } => break,
                other => panic!("unexpected {other:?}"),
            }
        }
        // The stale backlog is skipped, not replayed after the snapshot.
        let stale = tokio::time::timeout(
            Duration::from_millis(300),
            ipc::read_frame_async::<_, SupervisorMsg>(&mut client),
        )
        .await;
        assert!(stale.is_err(), "replayed after snapshot: {stale:?}");
    }

    #[tokio::test]
    async fn write_failure_on_disconnect_is_not_an_error() {
        let (_dir, root) = make_temp_repo();
        let shared = make_shared(root, Arc::new(MockGh::new(vec![]))).await;
        let (mut client, server) = UnixStream::pair().expect("socket pair");
        let (shutdown_tx, _shutdown_rx) = mpsc::channel(1);
        let conn = tokio::spawn(handle_conn(Arc::clone(&shared), server, shutdown_tx));
        ipc::write_frame_async(
            &mut client,
            &HandshakeReq {
                protocol: ipc::PROTOCOL_VERSION,
                client_pid: 1,
            },
        )
        .await
        .unwrap();
        let _: HandshakeResp = ipc::read_frame_async(&mut client).await.unwrap();
        while shared.events.receiver_count() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        drop(client);
        // Biased: the broadcast write (to a closed peer) goes before the EOF.
        shared.broadcast(SupervisorMsg::Error {
            worktree_path: None,
            message: "x".into(),
        });
        let result = tokio::time::timeout(Duration::from_secs(10), conn)
            .await
            .expect("conn ends")
            .unwrap();
        assert!(result.is_ok(), "{result:?}");
    }

    // -- Watcher PrStatusChanged → pr_status update + merge-edge auto-continue --

    #[tokio::test]
    async fn watcher_pr_status_changed_updates_registry_and_state() {
        let (_dir, root) = make_temp_repo();
        let gh: Arc<dyn GhRunner> = Arc::new(MockGh::new(vec![]));
        let shared = make_shared(root.clone(), gh).await;

        let path = PathBuf::from("/tmp/pr-status-wt");
        seed_worktree(&shared, &path, false, None).await;

        handle_watch_event(
            &shared,
            AppEvent::PrStatusChanged {
                worktree_path: path.clone(),
                pr_status: PrStatus::ChecksPassing,
                pr_number: Some(123),
                pr_url: Some("https://github.com/owner/repo/pull/123".to_string()),
                pr_title: None,
                unresolved_comments: None,
            },
        )
        .await;

        // Registry reflects the new pr_status + pr_number + pr_url; agent status untouched.
        {
            let reg = shared.registry.lock().await;
            let v = reg.worktrees.get(&path).unwrap();
            assert_eq!(v.pr_status, PrStatus::ChecksPassing);
            assert_eq!(v.pr_number, Some(123));
            assert_eq!(
                v.pr_url,
                Some("https://github.com/owner/repo/pull/123".to_string())
            );
            assert_eq!(v.status, WorktreeStatus::Idle);
        }
        // Persisted to state.toml.
        let st = state::load(&root).expect("load");
        let w = st.worktrees.iter().find(|w| w.path == path).unwrap();
        assert_eq!(w.pr_status, PrStatus::ChecksPassing);
        assert_eq!(w.pr_number, Some(123));
        assert_eq!(
            w.pr_url,
            Some("https://github.com/owner/repo/pull/123".to_string())
        );
    }

    #[tokio::test]
    async fn set_pr_status_stores_unresolved_and_clears_for_non_open() {
        let (_dir, root) = make_temp_repo();
        let gh: Arc<dyn GhRunner> = Arc::new(MockGh::new(vec![]));
        let shared = make_shared(root.clone(), gh).await;

        let path = PathBuf::from("/tmp/unresolved-wt");
        seed_worktree(&shared, &path, false, None).await;

        // Open PR with 3 unresolved comments → stored in registry + state.
        shared
            .set_pr_status(&path, PrStatus::Open, Some(7), None, None, Some(3))
            .await;
        {
            let reg = shared.registry.lock().await;
            assert_eq!(
                reg.worktrees.get(&path).unwrap().unresolved_comments,
                Some(3)
            );
        }
        let st = state::load(&root).expect("load");
        assert_eq!(
            st.worktrees
                .iter()
                .find(|w| w.path == path)
                .unwrap()
                .unresolved_comments,
            Some(3)
        );

        // Merged → unresolved is cleared to None even if a count is passed.
        shared
            .set_pr_status(&path, PrStatus::Merged, Some(7), None, None, Some(9))
            .await;
        {
            let reg = shared.registry.lock().await;
            assert_eq!(reg.worktrees.get(&path).unwrap().unresolved_comments, None);
        }

        // NoPr → also cleared.
        shared
            .set_pr_status(&path, PrStatus::Open, Some(7), None, None, Some(5))
            .await;
        shared
            .set_pr_status(&path, PrStatus::NoPr, None, None, None, Some(5))
            .await;
        {
            let reg = shared.registry.lock().await;
            assert_eq!(reg.worktrees.get(&path).unwrap().unresolved_comments, None);
        }
        let st = state::load(&root).expect("load");
        assert_eq!(
            st.worktrees
                .iter()
                .find(|w| w.path == path)
                .unwrap()
                .unresolved_comments,
            None
        );
    }

    #[tokio::test]
    async fn watcher_nopr_clears_pr_url() {
        let (_dir, root) = make_temp_repo();
        let gh: Arc<dyn GhRunner> = Arc::new(MockGh::new(vec![]));
        let shared = make_shared(root.clone(), gh).await;

        let path = PathBuf::from("/tmp/nopr-clears-url-wt");
        seed_worktree(&shared, &path, false, None).await;

        // First: set a pr_url via a ChecksPassing event.
        handle_watch_event(
            &shared,
            AppEvent::PrStatusChanged {
                worktree_path: path.clone(),
                pr_status: PrStatus::ChecksPassing,
                pr_number: Some(7),
                pr_url: Some("https://github.com/owner/repo/pull/7".to_string()),
                pr_title: None,
                unresolved_comments: None,
            },
        )
        .await;
        {
            let reg = shared.registry.lock().await;
            assert_eq!(
                reg.worktrees.get(&path).unwrap().pr_url,
                Some("https://github.com/owner/repo/pull/7".to_string())
            );
        }

        // Now NoPr (no url) should clear pr_url.
        handle_watch_event(
            &shared,
            AppEvent::PrStatusChanged {
                worktree_path: path.clone(),
                pr_status: PrStatus::NoPr,
                pr_number: None,
                pr_url: None,
                pr_title: None,
                unresolved_comments: None,
            },
        )
        .await;
        {
            let reg = shared.registry.lock().await;
            assert_eq!(reg.worktrees.get(&path).unwrap().pr_url, None);
        }
        let st = state::load(&root).expect("load");
        let w = st.worktrees.iter().find(|w| w.path == path).unwrap();
        assert_eq!(w.pr_url, None);
    }

    #[tokio::test]
    async fn watcher_pr_title_stored_and_cleared_on_nopr() {
        let (_dir, root) = make_temp_repo();
        let gh: Arc<dyn GhRunner> = Arc::new(MockGh::new(vec![]));
        let shared = make_shared(root.clone(), gh).await;

        let path = PathBuf::from("/tmp/pr-title-wt");
        seed_worktree(&shared, &path, false, None).await;

        // Set pr_title via a PrStatusChanged event.
        handle_watch_event(
            &shared,
            AppEvent::PrStatusChanged {
                worktree_path: path.clone(),
                pr_status: PrStatus::Open,
                pr_number: Some(42),
                pr_url: Some("https://github.com/owner/repo/pull/42".to_string()),
                pr_title: Some("My shiny PR".to_string()),
                unresolved_comments: Some(3),
            },
        )
        .await;

        // Registry reflects the title.
        {
            let reg = shared.registry.lock().await;
            let v = reg.worktrees.get(&path).unwrap();
            assert_eq!(v.pr_title, Some("My shiny PR".to_string()));
        }
        // Persisted to state.toml.
        let st = state::load(&root).expect("load");
        let w = st.worktrees.iter().find(|w| w.path == path).unwrap();
        assert_eq!(w.pr_title, Some("My shiny PR".to_string()));

        // NoPr clears the title.
        handle_watch_event(
            &shared,
            AppEvent::PrStatusChanged {
                worktree_path: path.clone(),
                pr_status: PrStatus::NoPr,
                pr_number: None,
                pr_url: None,
                pr_title: None,
                unresolved_comments: None,
            },
        )
        .await;

        {
            let reg = shared.registry.lock().await;
            assert_eq!(reg.worktrees.get(&path).unwrap().pr_title, None);
        }
        let st = state::load(&root).expect("load after nopr");
        let w = st.worktrees.iter().find(|w| w.path == path).unwrap();
        assert_eq!(w.pr_title, None);
    }

    #[tokio::test]
    async fn watcher_merge_edge_triggers_continue_for_auto_worktree() {
        let (_dir, root) = make_temp_repo();
        let gh: Arc<dyn GhRunner> = Arc::new(MockGh::new(vec![]));
        let shared = make_shared(root, gh).await;

        let path = PathBuf::from("/tmp/auto-merge-wt");
        seed_worktree(&shared, &path, /* auto_continue */ true, Some(5)).await;

        let mut sub = shared.events.subscribe();

        // Transition into Merged → continue session starts.
        handle_watch_event(
            &shared,
            AppEvent::PrStatusChanged {
                worktree_path: path.clone(),
                pr_status: PrStatus::Merged,
                pr_number: Some(5),
                pr_url: None,
                pr_title: None,
                unresolved_comments: None,
            },
        )
        .await;

        // The continue session broadcasts Running then NeedsReview (mock Done).
        let mut saw_running = false;
        let mut saw_review = false;
        for _ in 0..8 {
            match tokio::time::timeout(Duration::from_secs(2), sub.recv()).await {
                Ok(Ok(SupervisorMsg::StatusChanged { status, .. })) => match status {
                    WorktreeStatus::Running => saw_running = true,
                    WorktreeStatus::NeedsReview => {
                        saw_review = true;
                        break;
                    }
                    _ => {}
                },
                Ok(Ok(_)) => {}
                _ => break,
            }
        }
        assert!(
            saw_running,
            "expected Running status from auto-continue session"
        );
        assert!(saw_review, "expected NeedsReview after continue session");
    }

    #[tokio::test]
    async fn watcher_merge_no_continue_when_flag_off() {
        let (_dir, root) = make_temp_repo();
        let gh: Arc<dyn GhRunner> = Arc::new(MockGh::new(vec![]));
        let shared = make_shared(root, gh).await;

        let path = PathBuf::from("/tmp/no-auto-wt");
        seed_worktree(&shared, &path, /* auto_continue */ false, Some(9)).await;

        handle_watch_event(
            &shared,
            AppEvent::PrStatusChanged {
                worktree_path: path.clone(),
                pr_status: PrStatus::Merged,
                pr_number: Some(9),
                pr_url: None,
                pr_title: None,
                unresolved_comments: None,
            },
        )
        .await;

        // pr_status is Merged but agent status stays Idle (no continue session).
        let reg = shared.registry.lock().await;
        let v = reg.worktrees.get(&path).unwrap();
        assert_eq!(v.pr_status, PrStatus::Merged);
        assert_eq!(v.status, WorktreeStatus::Idle);
    }

    #[tokio::test]
    async fn watcher_no_reissue_continue_while_staying_merged() {
        let (_dir, root) = make_temp_repo();
        let gh: Arc<dyn GhRunner> = Arc::new(MockGh::new(vec![]));
        let shared = make_shared(root, gh).await;

        let path = PathBuf::from("/tmp/stay-merged-wt");
        seed_worktree(&shared, &path, /* auto_continue */ true, Some(11)).await;

        // First merge edge fires the continue session.
        handle_watch_event(
            &shared,
            AppEvent::PrStatusChanged {
                worktree_path: path.clone(),
                pr_status: PrStatus::Merged,
                pr_number: Some(11),
                pr_url: None,
                pr_title: None,
                unresolved_comments: None,
            },
        )
        .await;

        // Drain everything the first event produced.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let mut sub = shared.events.subscribe();

        // A second Merged observation (no transition) must NOT re-trigger a
        // continue session → no Running broadcast follows.
        handle_watch_event(
            &shared,
            AppEvent::PrStatusChanged {
                worktree_path: path.clone(),
                pr_status: PrStatus::Merged,
                pr_number: Some(11),
                pr_url: None,
                pr_title: None,
                unresolved_comments: None,
            },
        )
        .await;

        let mut saw_running = false;
        for _ in 0..4 {
            match tokio::time::timeout(Duration::from_millis(200), sub.recv()).await {
                Ok(Ok(SupervisorMsg::StatusChanged {
                    status: WorktreeStatus::Running,
                    ..
                })) => {
                    saw_running = true;
                    break;
                }
                Ok(Ok(_)) => {}
                _ => break,
            }
        }
        assert!(
            !saw_running,
            "must not re-trigger continue while staying Merged"
        );
    }

    // -- Multi-project --------------------------------------------------------

    #[tokio::test]
    async fn rebuild_registry_tags_and_orders_by_project() {
        let (_d1, root1) = make_temp_repo();
        let (_d2, root2) = make_temp_repo();
        let wt1 = tempfile::tempdir().expect("wt1");
        let wt2 = tempfile::tempdir().expect("wt2");
        let gh: Arc<dyn GhRunner> = Arc::new(MockGh::new(vec![]));

        // Create a worktree in each project's repo.
        WorktreeManager::new(root1.clone())
            .create(None, "feat-a", wt1.path())
            .expect("create in p1");
        WorktreeManager::new(root2.clone())
            .create(None, "feat-b", wt2.path())
            .expect("create in p2");

        let shared = make_shared_with(
            vec![
                make_runtime("alpha", root1.clone()),
                make_runtime("beta", root2.clone()),
            ],
            gh,
        )
        .await;

        let snapshot = shared.rebuild_registry().await;

        // Each created worktree is tagged with the right project.
        let c1 = wt1.path().canonicalize().unwrap();
        let c2 = wt2.path().canonicalize().unwrap();
        let v1 = snapshot.iter().find(|v| v.path == c1).expect("wt1 present");
        let v2 = snapshot.iter().find(|v| v.path == c2).expect("wt2 present");
        assert_eq!(v1.project, "alpha");
        assert_eq!(v2.project, "beta");

        // Ordering: all of alpha's worktrees come before all of beta's.
        let first_beta = snapshot.iter().position(|v| v.project == "beta").unwrap();
        let last_alpha = snapshot.iter().rposition(|v| v.project == "alpha").unwrap();
        assert!(last_alpha < first_beta, "alpha must precede beta in order");
    }

    #[tokio::test]
    async fn project_infos_carries_name_and_path_in_order() {
        let (_d1, root1) = make_temp_repo();
        let (_d2, root2) = make_temp_repo();
        let gh: Arc<dyn GhRunner> = Arc::new(MockGh::new(vec![]));
        let shared = make_shared_with(
            vec![
                make_runtime("alpha", root1.clone()),
                make_runtime("beta", root2.clone()),
            ],
            gh,
        )
        .await;

        let infos = shared.project_infos().await;
        assert_eq!(infos.len(), 2);
        assert_eq!(infos[0].name, "alpha");
        assert_eq!(infos[0].path, root1);
        assert_eq!(infos[1].name, "beta");
        assert_eq!(infos[1].path, root2);
    }

    #[tokio::test]
    async fn state_write_goes_to_owning_project() {
        let (_d1, root1) = make_temp_repo();
        let (_d2, root2) = make_temp_repo();
        let gh: Arc<dyn GhRunner> = Arc::new(MockGh::new(vec![]));
        let shared = make_shared_with(
            vec![
                make_runtime("alpha", root1.clone()),
                make_runtime("beta", root2.clone()),
            ],
            gh,
        )
        .await;

        // Seed a worktree owned by "beta" (second project).
        let path = PathBuf::from("/tmp/beta-owned-wt");
        let now = chrono::Utc::now();
        let wt = crate::worktree::model::Worktree {
            path: path.clone(),
            name: "Unnamed".to_string(),
            branch: "feat".to_string(),
            prompt_slug: None,
            pr_number: None,
            pr_url: None,
            pr_title: None,
            auto_continue_on_merge: false,
            status: WorktreeStatus::Idle,
            pr_status: crate::worktree::model::PrStatus::NoPr,
            unresolved_comments: None,
            created_at: now,
            updated_at: now,
            session_id: None,
            automation: None,
            parent: None,
            agent: None,
        };
        {
            let mut reg = shared.registry.lock().await;
            reg.worktrees.insert(
                path.clone(),
                ipc::WorktreeView::from_worktree(&wt, "beta".to_string(), None),
            );
            reg.project_of.insert(path.clone(), "beta".to_string());
            reg.order.push(path.clone());
        }
        // Pre-seed beta's state so set_name has an entry to update.
        let mut st = state::load(&root2).expect("load beta state");
        st.upsert_worktree(wt);
        state::save(&root2, &st).expect("save beta state");

        handle_client_msg(
            &shared,
            ClientMsg::SetWorktreeName {
                worktree_path: path.clone(),
                name: "renamed".to_string(),
            },
        )
        .await;

        // The rename lands in beta's state.toml, NOT alpha's.
        let beta = state::load(&root2).expect("load beta");
        assert_eq!(
            beta.worktrees.iter().find(|w| w.path == path).unwrap().name,
            "renamed"
        );
        let alpha = state::load(&root1).expect("load alpha");
        assert!(
            alpha.worktrees.iter().all(|w| w.path != path),
            "alpha state must not contain beta's worktree"
        );
    }

    #[tokio::test]
    async fn new_worktree_creates_under_named_project() {
        let (_d1, root1) = make_temp_repo();
        let (_d2, root2) = make_temp_repo();
        let gh: Arc<dyn GhRunner> = Arc::new(MockGh::new(vec![]));
        let shared = make_shared_with(
            vec![
                make_runtime("alpha", root1.clone()),
                make_runtime("beta", root2.clone()),
            ],
            gh,
        )
        .await;

        handle_client_msg(
            &shared,
            ClientMsg::NewWorktree {
                project: "beta".to_string(),
                prompt_slug: None,
                prompt_body: None,
                parent: None,
            },
        )
        .await;

        // The new worktree is tagged "beta" and the path contains /local/beta/
        // (no remote → owner = "local", project = "beta").
        let reg = shared.registry.lock().await;
        let created: Vec<_> = reg
            .worktrees
            .values()
            .filter(|v| v.path.to_string_lossy().contains("/local/beta/"))
            .collect();
        assert_eq!(
            created.len(),
            1,
            "exactly one new worktree under /local/beta/"
        );
        assert_eq!(created[0].project, "beta");
    }

    // -- NewWorktree path shape with a real remote ----------------------------

    #[tokio::test]
    async fn new_worktree_path_contains_owner_project_uuid() {
        let (_dir, root) = make_temp_repo();
        // Add a fake remote so git_owner can parse it.
        let status = std::process::Command::new("git")
            .args([
                "remote",
                "add",
                "origin",
                "git@github.com:TestOrg/testrepo.git",
            ])
            .current_dir(&root)
            .status()
            .expect("git remote add");
        assert!(status.success());

        let gh: Arc<dyn GhRunner> = Arc::new(MockGh::new(vec![]));
        let shared = make_shared(root.clone(), gh).await;

        handle_client_msg(
            &shared,
            ClientMsg::NewWorktree {
                project: "proj".to_string(),
                prompt_slug: None,
                prompt_body: None,
                parent: None,
            },
        )
        .await;

        let reg = shared.registry.lock().await;
        // Filter for the new detached worktree — path contains /TestOrg/proj/.
        let created: Vec<_> = reg
            .worktrees
            .values()
            .filter(|v| v.path.to_string_lossy().contains("/TestOrg/proj/"))
            .collect();
        assert_eq!(
            created.len(),
            1,
            "exactly one new worktree under /TestOrg/proj/"
        );
        let wt = created[0];

        // `kara-<uuid>` leaf.
        let leaf = wt.path.file_name().unwrap().to_string_lossy();
        assert!(
            leaf.strip_prefix("kara-")
                .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok()),
            "leaf should be kara-<uuid>, got {leaf}"
        );
    }

    #[tokio::test]
    async fn add_project_rejects_non_git_path() {
        let (_d1, root1) = make_temp_repo();
        let gh: Arc<dyn GhRunner> = Arc::new(MockGh::new(vec![]));
        let shared = make_shared_with(vec![make_runtime("alpha", root1)], gh).await;

        let plain = tempfile::tempdir().expect("plain dir");
        let mut sub = shared.events.subscribe();

        handle_client_msg(
            &shared,
            ClientMsg::AddProject {
                path: plain.path().to_path_buf(),
            },
        )
        .await;

        // Expect an Error broadcast (not a Snapshot).
        let msg = tokio::time::timeout(Duration::from_secs(2), sub.recv())
            .await
            .expect("timeout")
            .expect("recv");
        match msg {
            SupervisorMsg::Error {
                worktree_path,
                message,
            } => {
                assert!(worktree_path.is_none());
                assert!(
                    message.contains("not a git repository") || message.contains("git"),
                    "unexpected error message: {message}"
                );
            }
            other => panic!("expected Error, got {other:?}"),
        }

        // The project count is unchanged (still just alpha).
        assert_eq!(shared.projects.lock().await.len(), 1);
    }

    // -- Interactive claude in the terminal ----------------------------------

    #[test]
    fn interactive_args_drop_streaming_flags() {
        assert!(interactive_args(&AgentConfig::default()).is_empty());
        let agent = AgentConfig {
            args: ["--model", "opus", "--output-format=json", "-p", "--verbose"]
                .map(String::from)
                .to_vec(),
            ..AgentConfig::default()
        };
        assert_eq!(interactive_args(&agent), ["--model", "opus"]);
    }

    #[test]
    fn runs_interactive_only_for_real_claude() {
        let claude = AgentConfig::default();
        assert!(runs_interactive(&claude, "Configured"));
        assert!(!runs_interactive(&claude, "Mock"));
        let abs = AgentConfig {
            command: "/opt/bin/claude".into(),
            ..AgentConfig::default()
        };
        assert!(runs_interactive(&abs, "Configured"));
        let other = AgentConfig {
            command: "codex".into(),
            ..AgentConfig::default()
        };
        assert!(!runs_interactive(&other, "Configured"));
    }

    #[test]
    fn launch_line_chains_setup_then_claude() {
        let claude = claude_command(
            &AgentConfig::default(),
            "ID",
            Path::new("/k/hooks.json"),
            Some(Path::new("/k/my mcp/it's.json")),
            Path::new("/k/it's.md"),
        );
        assert_eq!(
            claude,
            r#"claude --mcp-config '/k/my mcp/it'\''s.json' --session-id ID --settings /k/hooks.json "$(cat '/k/it'\''s.md')""#
        );
        let locked = AgentSettings {
            args: Some(vec!["--permission-mode".into(), "plan".into()]),
            continue_args: None,
            karazhan_mcp: false,
        };
        assert_eq!(
            claude_command(
                &locked.apply(&AgentConfig::default()),
                "ID",
                Path::new("/k/hooks.json"),
                None,
                Path::new("/k/p.md"),
            ),
            r#"claude --permission-mode plan --session-id ID --settings /k/hooks.json "$(cat /k/p.md)""#
        );
        assert_eq!(
            launch_line(Some("npm i; make"), Some("claude x"), "end"),
            "sh -c 'npm i; make' && claude x; end"
        );
        assert_eq!(launch_line(Some("make"), None, "end"), "sh -c make; end");
        assert_eq!(launch_line(None, Some("claude x"), "end"), "claude x; end");
        assert_eq!(launch_line(None, None, "end"), "");
        assert_eq!(
            agent_event_command(Path::new("/my bin/karazhan"), AgentEvent::End),
            "'/my bin/karazhan' --agent-event end"
        );
    }

    #[test]
    fn hooks_settings_report_each_event() {
        let v = hooks_settings(Path::new("/bin/karazhan"));
        let cmd = |e: &str, i: usize| v["hooks"][e][i]["hooks"][0]["command"].clone();
        assert_eq!(cmd("SessionStart", 0), "/bin/karazhan --agent-event start");
        assert_eq!(
            cmd("UserPromptSubmit", 0),
            "/bin/karazhan --agent-event running"
        );
        assert_eq!(cmd("Stop", 0), "/bin/karazhan --agent-event done");
        assert_eq!(cmd("SessionEnd", 0), "/bin/karazhan --agent-event end");
        assert_eq!(
            v["hooks"]["Notification"][0]["matcher"],
            "permission_prompt"
        );
        assert_eq!(
            cmd("Notification", 0),
            "/bin/karazhan --agent-event waiting"
        );
        assert_eq!(v["hooks"]["Notification"][1]["matcher"], "idle_prompt");
        assert_eq!(cmd("Notification", 1), "/bin/karazhan --agent-event idle");
    }

    async fn status_of(shared: &Arc<Shared>, path: &Path) -> WorktreeStatus {
        shared.registry.lock().await.worktrees[path].status.clone()
    }

    async fn claude_of(shared: &Arc<Shared>, path: &Path) -> Option<Claude> {
        shared.registry.lock().await.interactive.get(path).copied()
    }

    /// A seeded worktree whose terminal 1 runs `cat` in the foreground with
    /// bracketed paste on: a stand-in for claude, so pastes never reach a shell.
    async fn worktree_with_job(shared: &Arc<Shared>, dir: &tempfile::TempDir) -> (PathBuf, u8) {
        let path = dir.path().canonicalize().unwrap();
        seed_worktree(shared, &path, false, None).await;
        let input = b"printf '\\033[?2004h'; cat\r".to_vec();
        let slot = shared.pty.create(&path, input).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while shared.pty.foreground(&path, slot).is_none()
            || !shared.pty.bracketed_paste(&path, slot)
        {
            assert!(std::time::Instant::now() < deadline, "cat never started");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        (path, slot)
    }

    #[tokio::test]
    async fn agent_events_drive_status_and_liveness() {
        let (_dir, root) = make_temp_repo();
        let shared = make_shared(root, Arc::new(MockGh::new(vec![]))).await;
        let wt = tempfile::tempdir().unwrap();
        let (path, slot) = worktree_with_job(&shared, &wt).await;
        shared
            .registry
            .lock()
            .await
            .pending_session
            .insert(path.clone(), "sid-1".into());

        agent_event(&shared, path.clone(), slot, AgentEvent::Start).await;
        let claude = claude_of(&shared, &path).await.expect("recorded");
        assert_eq!((claude.slot, claude.waiting), (slot, false));
        assert_eq!(status_of(&shared, &path).await, WorktreeStatus::Idle);
        assert_eq!(
            shared.registry.lock().await.worktrees[&path]
                .session_id
                .as_deref(),
            Some("sid-1"),
            "session id persisted once claude started"
        );
        agent_event(&shared, path.clone(), slot, AgentEvent::Running).await;
        assert_eq!(status_of(&shared, &path).await, WorktreeStatus::Running);
        agent_event(&shared, path.clone(), slot, AgentEvent::Waiting).await;
        assert!(claude_of(&shared, &path).await.unwrap().waiting);
        agent_event(&shared, path.clone(), slot, AgentEvent::Idle).await;
        assert!(
            claude_of(&shared, &path).await.unwrap().waiting,
            "idle keeps a dialog waiting"
        );
        assert_eq!(status_of(&shared, &path).await, WorktreeStatus::NeedsReview);
        agent_event(&shared, path.clone(), slot, AgentEvent::Done).await;
        assert!(!claude_of(&shared, &path).await.unwrap().waiting);
        // Quitting mid-turn leaves it Idle, not stuck Running.
        agent_event(&shared, path.clone(), slot, AgentEvent::Running).await;
        agent_event(&shared, path.clone(), slot, AgentEvent::End).await;
        assert_eq!(claude_of(&shared, &path).await, None);
        assert_eq!(status_of(&shared, &path).await, WorktreeStatus::Idle);

        // Events for unknown or deleting worktrees are ignored.
        let gone = PathBuf::from("/tmp/no-such-wt");
        agent_event(&shared, gone.clone(), 1, AgentEvent::Running).await;
        assert!(shared.registry.lock().await.interactive.is_empty());
        shared
            .set_status(&path, WorktreeStatus::Deleting, None, None)
            .await;
        agent_event(&shared, path.clone(), slot, AgentEvent::Done).await;
        assert_eq!(status_of(&shared, &path).await, WorktreeStatus::Deleting);
    }

    #[tokio::test]
    async fn prompts_paste_into_live_claude_else_run_headless() {
        let (_dir, root) = make_temp_repo();
        let shared = make_shared(root, Arc::new(MockGh::new(vec![]))).await;
        let wt = tempfile::tempdir().unwrap();
        let (path, slot) = worktree_with_job(&shared, &wt).await;
        agent_event(&shared, path.clone(), slot, AgentEvent::Start).await;
        let claude = claude_of(&shared, &path).await.expect("recorded");

        // Pasted into the live claude: no headless run.
        run_prompt(Arc::clone(&shared), path.clone(), "hello".into(), None).await;
        assert_eq!(status_of(&shared, &path).await, WorktreeStatus::Idle);
        assert_eq!(claude_of(&shared, &path).await, Some(claude));

        // A waiting dialog: refused, and no headless run either.
        shared.registry.lock().await.interactive.insert(
            path.clone(),
            Claude {
                waiting: true,
                ..claude
            },
        );
        assert!(paste_into_claude(&shared, &path, "hello").await);
        assert!(claude_of(&shared, &path).await.is_some());

        // A recorded claude whose shell is back in the foreground (Ctrl-Z,
        // crash) or whose slot holds another shell: dropped, run headless.
        shared.registry.lock().await.interactive.insert(
            path.clone(),
            Claude {
                pgrp: claude.pgrp + 1,
                waiting: false,
                ..claude
            },
        );
        run_prompt(Arc::clone(&shared), path.clone(), "hello".into(), None).await;
        assert_eq!(status_of(&shared, &path).await, WorktreeStatus::Running);
        assert_eq!(claude_of(&shared, &path).await, None);
    }

    // -- Worktree setup: precedence resolver ----------------------------------

    #[test]
    fn resolve_setup_project_wins_over_global() {
        let project = WorktreeSettings {
            setup_command: Some("project cmd".to_string()),
            setup_timeout_seconds: Some(42),
        };
        let global = WorktreeSettings {
            setup_command: Some("global cmd".to_string()),
            setup_timeout_seconds: Some(99),
        };
        let (cmd, timeout) = resolve_setup(&project, &global);
        assert_eq!(cmd.as_deref(), Some("project cmd"));
        assert_eq!(timeout, Duration::from_secs(42));
    }

    #[test]
    fn resolve_setup_global_is_fallback_when_project_unset() {
        let project = WorktreeSettings::default();
        let global = WorktreeSettings {
            setup_command: Some("global cmd".to_string()),
            setup_timeout_seconds: Some(150),
        };
        let (cmd, timeout) = resolve_setup(&project, &global);
        assert_eq!(cmd.as_deref(), Some("global cmd"));
        assert_eq!(timeout, Duration::from_secs(150));
    }

    #[test]
    fn resolve_setup_neither_set_yields_none_and_default_timeout() {
        let project = WorktreeSettings::default();
        let global = WorktreeSettings::default();
        let (cmd, timeout) = resolve_setup(&project, &global);
        assert!(cmd.is_none());
        assert_eq!(timeout, Duration::from_secs(DEFAULT_SETUP_TIMEOUT_SECS));
        assert_eq!(timeout, Duration::from_secs(300));
    }

    #[test]
    fn resolve_setup_mixed_command_global_timeout_project() {
        // Command only on global, timeout only on project.
        let project = WorktreeSettings {
            setup_command: None,
            setup_timeout_seconds: Some(10),
        };
        let global = WorktreeSettings {
            setup_command: Some("global cmd".to_string()),
            setup_timeout_seconds: None,
        };
        let (cmd, timeout) = resolve_setup(&project, &global);
        assert_eq!(cmd.as_deref(), Some("global cmd"));
        assert_eq!(timeout, Duration::from_secs(10));
    }

    // -- Worktree setup: non-interactive timed runner -------------------------

    #[tokio::test]
    #[cfg(unix)]
    async fn hook_fires_when_both_conditions_hold() {
        let (_tmp, root) = make_temp_repo();
        let cfg = Config {
            hooks: vec![crate::hooks::HookRule {
                name: Some("ship".to_string()),
                status: Some("needs_review".to_string()),
                pr_status: Some("checks_passing".to_string()),
                run: "touch \"$KARAZHAN_WORKTREE/fired\"".to_string(),
                timeout_seconds: Some(5),
            }],
            ..Config::default()
        };
        let shared = make_shared_with_config(
            vec![make_runtime("proj", root.clone())],
            Arc::new(MockGh::new(vec![])),
            cfg,
            BROADCAST_CAP,
        )
        .await;

        let wt = root.join("wt-hook");
        std::fs::create_dir_all(&wt).unwrap();
        seed_worktree(&shared, &wt, false, None).await;

        // Checks go green first: the agent is still Running, so nothing fires.
        shared
            .set_pr_status(&wt, PrStatus::ChecksPassing, None, None, None, None)
            .await;
        assert!(
            !wt.join("fired").exists(),
            "hook must not fire while only one condition holds"
        );

        // Agent finishes -> predicate flips false->true.
        shared
            .set_status(&wt, WorktreeStatus::NeedsReview, None, None)
            .await;
        assert!(
            wait_for_file(&wt.join("fired"), Duration::from_secs(5)).await,
            "hook did not run within 5s"
        );
    }

    #[tokio::test]
    async fn hook_does_not_refire_while_state_holds() {
        let (_tmp, root) = make_temp_repo();
        let cfg = Config {
            hooks: vec![crate::hooks::HookRule {
                name: None,
                status: Some("needs_review".to_string()),
                pr_status: None,
                run: "echo x >> \"$KARAZHAN_WORKTREE/count\"".to_string(),
                timeout_seconds: Some(5),
            }],
            ..Config::default()
        };
        let shared = make_shared_with_config(
            vec![make_runtime("proj", root.clone())],
            Arc::new(MockGh::new(vec![])),
            cfg,
            BROADCAST_CAP,
        )
        .await;

        let wt = root.join("wt-edge");
        std::fs::create_dir_all(&wt).unwrap();
        seed_worktree(&shared, &wt, false, None).await;

        shared
            .set_status(&wt, WorktreeStatus::NeedsReview, None, None)
            .await;
        assert!(wait_for_file(&wt.join("count"), Duration::from_secs(5)).await);

        // Two more transitions that leave the predicate TRUE throughout: a
        // repeated set_status and a PR poll tick.  Neither is a rising edge.
        shared
            .set_status(&wt, WorktreeStatus::NeedsReview, None, None)
            .await;
        shared
            .set_pr_status(&wt, PrStatus::ChecksPassing, None, None, None, None)
            .await;
        tokio::time::sleep(Duration::from_millis(300)).await;

        let runs = std::fs::read_to_string(wt.join("count")).unwrap();
        assert_eq!(runs.lines().count(), 1, "hook re-fired: {runs:?}");
    }

    #[tokio::test]
    async fn hook_receives_worktree_environment() {
        let (_tmp, root) = make_temp_repo();
        let cfg = Config {
            hooks: vec![crate::hooks::HookRule {
                name: Some("env".to_string()),
                status: Some("needs_review".to_string()),
                pr_status: None,
                // Written via mv so `env` only appears complete: `>` alone
                // creates it empty and wait_for_file can read it too early.
                run: "printenv | grep ^KARAZHAN_ | sort > \"$KARAZHAN_WORKTREE/env.tmp\" && mv \"$KARAZHAN_WORKTREE/env.tmp\" \"$KARAZHAN_WORKTREE/env\"".to_string(),
                timeout_seconds: Some(5),
            }],
            ..Config::default()
        };
        let shared = make_shared_with_config(
            vec![make_runtime("proj", root.clone())],
            Arc::new(MockGh::new(vec![])),
            cfg,
            BROADCAST_CAP,
        )
        .await;

        let wt = root.join("wt-env");
        std::fs::create_dir_all(&wt).unwrap();
        seed_worktree(&shared, &wt, false, Some(42)).await;
        shared
            .set_pr_status(&wt, PrStatus::ChecksPassing, Some(42), None, None, None)
            .await;
        shared
            .set_status(&wt, WorktreeStatus::NeedsReview, None, None)
            .await;
        assert!(wait_for_file(&wt.join("env"), Duration::from_secs(5)).await);

        let env = std::fs::read_to_string(wt.join("env")).unwrap();
        for expected in [
            format!("KARAZHAN_WORKTREE={}", wt.display()),
            "KARAZHAN_PROJECT=proj".to_string(),
            "KARAZHAN_BRANCH=feat".to_string(),
            "KARAZHAN_STATUS=needs_review".to_string(),
            "KARAZHAN_PR_STATUS=checks_passing".to_string(),
            "KARAZHAN_PR_NUMBER=42".to_string(),
            "KARAZHAN_HOOK=env".to_string(),
        ] {
            assert!(env.contains(&expected), "missing {expected} in:\n{env}");
        }
    }

    #[tokio::test]
    async fn failing_hook_does_not_change_worktree_status() {
        let (_tmp, root) = make_temp_repo();
        let cfg = Config {
            hooks: vec![crate::hooks::HookRule {
                name: Some("boom".to_string()),
                status: Some("needs_review".to_string()),
                pr_status: None,
                run: "touch \"$KARAZHAN_WORKTREE/ran\"; exit 3".to_string(),
                timeout_seconds: Some(5),
            }],
            ..Config::default()
        };
        let shared = make_shared_with_config(
            vec![make_runtime("proj", root.clone())],
            Arc::new(MockGh::new(vec![])),
            cfg,
            BROADCAST_CAP,
        )
        .await;

        let wt = root.join("wt-fail");
        std::fs::create_dir_all(&wt).unwrap();
        seed_worktree(&shared, &wt, false, None).await;
        shared
            .set_status(&wt, WorktreeStatus::NeedsReview, None, None)
            .await;
        assert!(wait_for_file(&wt.join("ran"), Duration::from_secs(5)).await);
        tokio::time::sleep(Duration::from_millis(200)).await;

        let reg = shared.registry.lock().await;
        assert_eq!(
            reg.worktrees.get(&wt).unwrap().status,
            WorktreeStatus::NeedsReview,
            "a failing hook must never rewrite the worktree status"
        );
    }

    #[tokio::test]
    async fn no_hooks_configured_is_a_no_op() {
        let (_tmp, root) = make_temp_repo();
        let shared = make_shared(root.clone(), Arc::new(MockGh::new(vec![]))).await;
        let wt = root.join("wt-none");
        std::fs::create_dir_all(&wt).unwrap();
        seed_worktree(&shared, &wt, false, None).await;
        shared
            .set_status(&wt, WorktreeStatus::NeedsReview, None, None)
            .await;
        let reg = shared.registry.lock().await;
        assert_eq!(
            reg.worktrees.get(&wt).unwrap().status,
            WorktreeStatus::NeedsReview
        );
    }

    /// Poll for `path` to appear, up to `limit`.  Hooks are spawned detached,
    /// so the assertion cannot be made synchronously after the transition.
    async fn wait_for_file(path: &Path, limit: Duration) -> bool {
        let deadline = std::time::Instant::now() + limit;
        while std::time::Instant::now() < deadline {
            if path.exists() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        false
    }

    #[tokio::test]
    async fn run_setup_success_is_ok() {
        let dir = tempfile::tempdir().expect("tempdir");
        let r = run_shell("exit 0", dir.path(), Duration::from_secs(5), &[]).await;
        assert!(r.is_ok(), "expected Ok, got {r:?}");
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn run_setup_nonzero_exit_carries_stderr() {
        let dir = tempfile::tempdir().expect("tempdir");
        let r = run_shell(
            "echo boom 1>&2; exit 1",
            dir.path(),
            Duration::from_secs(5),
            &[],
        )
        .await;
        match r {
            Err(e) => assert_eq!(e.message, "exited with status 1: boom"),
            Ok(()) => panic!("expected Err for non-zero exit"),
        }
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn run_shell_failure_messages_have_no_subject() {
        let dir = tempfile::tempdir().expect("tempdir");
        let exit = run_shell("exit 3", dir.path(), Duration::from_secs(5), &[]).await;
        assert_eq!(exit.unwrap_err().message, "exited with status 3");
        let killed = run_shell("kill -9 $$", dir.path(), Duration::from_secs(5), &[]).await;
        assert_eq!(killed.unwrap_err().message, "killed by signal 9");
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn run_setup_times_out_promptly_and_kills() {
        let dir = tempfile::tempdir().expect("tempdir");
        let start = std::time::Instant::now();
        // `sleep 2` with a 150ms timeout must fail quickly (well under 2s).
        let r = run_shell("sleep 2", dir.path(), Duration::from_millis(150), &[]).await;
        let elapsed = start.elapsed();
        match r {
            Err(e) => assert!(
                e.message.contains("timed out"),
                "expected timeout error, got: {}",
                e.message
            ),
            Ok(()) => panic!("expected timeout Err"),
        }
        assert!(
            elapsed < Duration::from_millis(1500),
            "run_shell should return promptly on timeout, took {elapsed:?}"
        );
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn run_setup_runs_in_cwd() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join("setup-ran");
        // Write a marker file in the cwd; succeeds only if cwd is correct.
        let r = run_shell("touch setup-ran", dir.path(), Duration::from_secs(5), &[]).await;
        assert!(r.is_ok(), "expected Ok, got {r:?}");
        assert!(
            marker.exists(),
            "setup command should run in the worktree cwd"
        );
    }

    // -- NewWorktree runs setup before the (mock) agent ----------------------

    #[tokio::test]
    async fn new_worktree_runs_setup_before_prompt() {
        let (_dir, root) = make_temp_repo();
        let gh: Arc<dyn GhRunner> = Arc::new(MockGh::new(vec![]));

        // Configure a setup command on the project that drops a marker file.
        // The marker path is derived per-worktree below; here we use a command
        // that records the running-setup summary ordering via the broadcast.
        let mut runtime = make_runtime("proj", root.clone());
        runtime.project_config.worktree = WorktreeSettings {
            setup_command: Some("true".to_string()),
            setup_timeout_seconds: Some(5),
        };
        let shared = make_shared_with(vec![runtime], gh).await;

        let mut sub = shared.events.subscribe();

        handle_client_msg(
            &shared,
            ClientMsg::NewWorktree {
                project: "proj".to_string(),
                prompt_slug: Some("refactor".to_string()),
                prompt_body: Some("do the refactor".to_string()),
                parent: None,
            },
        )
        .await;

        // The first StatusChanged must be the "running setup: …" Running update,
        // BEFORE the agent's own Running update (setup-first, agent-second).
        let mut saw_setup_summary = false;
        let mut saw_running = false;
        for _ in 0..10 {
            match tokio::time::timeout(Duration::from_secs(3), sub.recv()).await {
                Ok(Ok(SupervisorMsg::StatusChanged {
                    status: WorktreeStatus::Running,
                    summary,
                    ..
                })) => {
                    if let Some(s) = summary {
                        if s.starts_with("running setup:") {
                            saw_setup_summary = true;
                            continue;
                        }
                    }
                    // A Running with no setup summary = the agent run.
                    saw_running = true;
                    break;
                }
                Ok(Ok(_)) => {}
                _ => break,
            }
        }
        assert!(
            saw_setup_summary,
            "expected a 'running setup:' Running status first"
        );
        assert!(saw_running, "expected the agent Running status after setup");
    }

    #[tokio::test]
    async fn new_worktree_setup_no_prompt_ends_idle() {
        let (_dir, root) = make_temp_repo();
        let gh: Arc<dyn GhRunner> = Arc::new(MockGh::new(vec![]));

        let mut runtime = make_runtime("proj", root.clone());
        runtime.project_config.worktree = WorktreeSettings {
            setup_command: Some("true".to_string()),
            setup_timeout_seconds: Some(5),
        };
        let shared = make_shared_with(vec![runtime], gh).await;

        let mut sub = shared.events.subscribe();

        handle_client_msg(
            &shared,
            ClientMsg::NewWorktree {
                project: "proj".to_string(),
                prompt_slug: None,
                prompt_body: None,
                parent: None,
            },
        )
        .await;

        // After setup (no prompt) the worktree must end Idle.
        let mut saw_idle = false;
        for _ in 0..10 {
            match tokio::time::timeout(Duration::from_secs(3), sub.recv()).await {
                Ok(Ok(SupervisorMsg::StatusChanged {
                    status: WorktreeStatus::Idle,
                    ..
                })) => {
                    saw_idle = true;
                    break;
                }
                Ok(Ok(_)) => {}
                _ => break,
            }
        }
        assert!(saw_idle, "expected Idle status after setup with no prompt");
    }

    // -- Shared::error helper -------------------------------------------------

    /// `Shared::error` must BOTH broadcast the Error message and log it (i.e.
    /// a subscriber sees exactly one Error variant with the expected fields).
    #[tokio::test]
    async fn shared_error_broadcasts_and_logs() {
        let (_dir, root) = make_temp_repo();
        let gh: Arc<dyn GhRunner> = Arc::new(MockGh::new(vec![]));
        let shared = make_shared(root, gh).await;

        let mut sub = shared.events.subscribe();

        let wt_path = PathBuf::from("/tmp/error-test-wt");
        shared.error(Some(wt_path.clone()), "something went wrong".to_string());

        let msg = tokio::time::timeout(Duration::from_secs(2), sub.recv())
            .await
            .expect("timeout waiting for broadcast")
            .expect("recv error");

        match msg {
            SupervisorMsg::Error {
                worktree_path,
                message,
            } => {
                assert_eq!(worktree_path.as_deref(), Some(wt_path.as_path()));
                assert_eq!(message, "something went wrong");
            }
            other => panic!("expected SupervisorMsg::Error, got {other:?}"),
        }
    }

    // -- Scheduled automations ------------------------------------------------

    struct SchedulerFixture {
        _dirs: Vec<tempfile::TempDir>,
        shared: Arc<Shared>,
        state_path: PathBuf,
    }

    /// One project "proj" with a `scout` prompt and worktrees in a tempdir, an
    /// automation at 09:00 every day for `project`, and state in a tempdir.
    async fn scheduler_fixture(project: &str, when: Option<&str>) -> SchedulerFixture {
        let (repo, root) = make_temp_repo();
        let prompts = root.join(".karazhan").join("prompts");
        std::fs::create_dir_all(&prompts).unwrap();
        std::fs::write(
            prompts.join("scout.md"),
            "+++\ntitle = \"Scout\"\n+++\nlook around\n",
        )
        .unwrap();
        let worktrees = tempfile::tempdir().unwrap();
        let mut runtime = make_runtime("proj", root);
        runtime.project_config.worktrees_dir = Some(worktrees.path().to_path_buf());
        let config = Config {
            automations: vec![scheduler::config::AutomationRule {
                name: "scout".to_string(),
                project: project.to_string(),
                prompt: "scout".to_string(),
                at: vec!["09:00".to_string()],
                when: when.map(str::to_string),
                ..Default::default()
            }],
            ..Config::default()
        };
        let state_dir = tempfile::tempdir().unwrap();
        let state_path = state_dir.path().join("automations.toml");
        let (events, _rx) = broadcast::channel::<SupervisorMsg>(BROADCAST_CAP);
        let gh: Arc<dyn GhRunner> = Arc::new(MockGh::new(vec![]));
        let mut shared = Shared::new(vec![runtime], gh, config, events);
        shared.automations_state = Some(state_path.clone());
        let shared = Arc::new(shared);
        shared.rebuild_registry().await;
        SchedulerFixture {
            _dirs: vec![repo, worktrees, state_dir],
            shared,
            state_path,
        }
    }

    /// Send `msg` over a real connection and return the per-connection
    /// automation reply, skipping broadcasts.
    async fn ask_automations(shared: &Arc<Shared>, msg: ClientMsg) -> SupervisorMsg {
        let (mut client, server) = UnixStream::pair().expect("socket pair");
        let (shutdown_tx, _shutdown_rx) = mpsc::channel(1);
        tokio::spawn(handle_conn(Arc::clone(shared), server, shutdown_tx));
        let hello = HandshakeReq {
            protocol: ipc::PROTOCOL_VERSION,
            client_pid: 1,
        };
        ipc::write_frame_async(&mut client, &hello).await.unwrap();
        let resp: HandshakeResp = ipc::read_frame_async(&mut client).await.unwrap();
        assert!(matches!(resp, HandshakeResp::Ok { .. }));
        ipc::write_frame_async(&mut client, &msg).await.unwrap();
        loop {
            let reply: SupervisorMsg =
                tokio::time::timeout(Duration::from_secs(10), ipc::read_frame_async(&mut client))
                    .await
                    .expect("automation reply")
                    .unwrap();
            if matches!(
                reply,
                SupervisorMsg::Automations { .. } | SupervisorMsg::AutomationRun { .. }
            ) {
                return reply;
            }
        }
    }

    fn local_at(h: u32, m: u32) -> chrono::DateTime<chrono::Local> {
        use chrono::TimeZone;
        chrono::Local
            .with_ymd_and_hms(2026, 6, 15, h, m, 0)
            .single()
            .unwrap()
    }

    async fn scheduled_worktrees(shared: &Arc<Shared>) -> usize {
        let reg = shared.registry.lock().await;
        reg.worktrees
            .values()
            .filter(|v| v.prompt_slug.as_deref() == Some("scout"))
            .count()
    }

    #[tokio::test]
    async fn scheduled_automation_due_starts_one_worktree() {
        let f = scheduler_fixture("proj", Some("true")).await;
        scheduler::tick(&f.shared, local_at(9, 5)).await;
        assert_eq!(scheduled_worktrees(&f.shared).await, 1);
        let root = primary_root(&f.shared).await;
        let started = state::load(&root).unwrap().worktrees;
        let started = started
            .iter()
            .find(|w| w.automation.as_deref() == Some("scout"))
            .expect("the worktree records the automation that started it");
        assert_eq!(started.name, "Mon 09:00 scout", "named after the slot");
        let folder = started.path.file_name().unwrap().to_string_lossy();
        assert!(
            folder
                .strip_prefix("auto-scout-")
                .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok()),
            "folder should be auto-scout-<uuid>, got {folder}"
        );
        let state = scheduler::state::load(&f.state_path);
        assert_eq!(state["scout"].last_outcome, "started");
        assert_eq!(
            state["scout"].last_fired,
            Some(local_at(9, 0).fixed_offset())
        );
    }

    #[tokio::test]
    async fn scheduled_automation_failing_when_starts_nothing() {
        let f = scheduler_fixture("proj", Some("false")).await;
        scheduler::tick(&f.shared, local_at(9, 5)).await;
        assert_eq!(scheduled_worktrees(&f.shared).await, 0);
        assert!(
            scheduler::state::load(&f.state_path).is_empty(),
            "an unmet condition must not use up the slot"
        );
    }

    #[tokio::test]
    async fn scheduled_automation_same_slot_twice_starts_one() {
        let f = scheduler_fixture("proj", None).await;
        scheduler::tick(&f.shared, local_at(9, 5)).await;
        scheduler::tick(&f.shared, local_at(9, 6)).await;
        assert_eq!(scheduled_worktrees(&f.shared).await, 1);
    }

    #[tokio::test]
    async fn scheduled_automation_unknown_project_records_error() {
        let f = scheduler_fixture("nope", None).await;
        let mut sub = f.shared.events.subscribe();
        scheduler::tick(&f.shared, local_at(9, 5)).await;
        assert!(matches!(
            sub.try_recv(),
            Ok(SupervisorMsg::Error { message, .. }) if message.contains("unknown project")
        ));
        let state = scheduler::state::load(&f.state_path);
        assert!(state["scout"]
            .last_outcome
            .starts_with("error: unknown project"));
        assert_eq!(scheduled_worktrees(&f.shared).await, 0);
    }

    #[tokio::test]
    async fn list_automations_replies_with_next_run_and_last_outcome() {
        let f = scheduler_fixture("proj", None).await;
        let SupervisorMsg::Automations { automations } =
            ask_automations(&f.shared, ClientMsg::ListAutomations).await
        else {
            panic!("expected Automations");
        };
        assert_eq!(automations.len(), 1);
        let view = &automations[0];
        assert_eq!(
            (view.name.as_str(), view.project.as_str()),
            ("scout", "proj")
        );
        assert!(view.enabled);
        assert!(view.next_run.is_some());
        assert_eq!(view.last_outcome, None);

        scheduler::tick(&f.shared, local_at(9, 5)).await;
        let SupervisorMsg::Automations { automations } =
            ask_automations(&f.shared, ClientMsg::ListAutomations).await
        else {
            panic!("expected Automations");
        };
        assert_eq!(automations[0].last_outcome.as_deref(), Some("started"));
        assert_eq!(
            automations[0].last_fired,
            Some(local_at(9, 0).fixed_offset())
        );
    }

    #[tokio::test]
    async fn run_automation_starts_a_worktree_and_replies_started() {
        let f = scheduler_fixture("proj", Some("true")).await;
        let reply = ask_automations(
            &f.shared,
            ClientMsg::RunAutomation {
                name: "scout".to_string(),
                input: None,
                key: None,
            },
        )
        .await;
        assert_eq!(
            reply,
            SupervisorMsg::AutomationRun {
                name: "scout".to_string(),
                outcome: AutomationOutcome::Started,
            }
        );
        assert_eq!(scheduled_worktrees(&f.shared).await, 1);
        let state = scheduler::state::load(&f.state_path);
        assert_eq!(state["scout"].last_outcome, "manual run: started");
        assert_eq!(state["scout"].last_fired, None);
    }

    #[tokio::test]
    async fn run_automation_unknown_name_replies_error() {
        let f = scheduler_fixture("proj", None).await;
        let reply = ask_automations(
            &f.shared,
            ClientMsg::RunAutomation {
                name: "nope".to_string(),
                input: None,
                key: None,
            },
        )
        .await;
        assert_eq!(
            reply,
            SupervisorMsg::AutomationRun {
                name: "nope".to_string(),
                outcome: AutomationOutcome::Error("unknown automation".to_string()),
            }
        );
        assert_eq!(scheduled_worktrees(&f.shared).await, 0);
    }

    #[tokio::test]
    async fn run_automation_failing_when_replies_condition_not_met() {
        let f = scheduler_fixture("proj", Some("false")).await;
        let reply = ask_automations(
            &f.shared,
            ClientMsg::RunAutomation {
                name: "scout".to_string(),
                input: None,
                key: None,
            },
        )
        .await;
        assert_eq!(
            reply,
            SupervisorMsg::AutomationRun {
                name: "scout".to_string(),
                outcome: AutomationOutcome::ConditionNotMet(
                    "`when` exited with status 1".to_string()
                ),
            }
        );
        assert_eq!(scheduled_worktrees(&f.shared).await, 0);
        let state = scheduler::state::load(&f.state_path);
        assert!(state["scout"]
            .last_outcome
            .starts_with("manual run: condition not met"));
        assert_eq!(state["scout"].last_fired, None);
    }

    #[tokio::test]
    async fn list_shows_a_due_slot_waiting_on_when_as_next_run() {
        let f = scheduler_fixture("proj", Some("false")).await;
        scheduler::tick(&f.shared, local_at(9, 5)).await;
        let view = &scheduler::list(&f.shared, local_at(9, 5))[0];
        assert_eq!(
            view.next_run,
            Some(local_at(9, 0).fixed_offset()),
            "09:00 can still fire while inside catch-up"
        );
        let later = &scheduler::list(&f.shared, local_at(11, 1))[0];
        assert_eq!(
            later.next_run.map(|t| t.naive_local()),
            Some(local_at(9, 0).naive_local() + chrono::Days::new(1)),
            "once catch-up is over the next run is tomorrow's"
        );
    }

    #[tokio::test]
    async fn config_reload_swaps_valid_automations_and_keeps_them_on_a_bad_edit() {
        let f = scheduler_fixture("proj", None).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let names = |shared: &Shared| -> Vec<String> {
            scheduler::rules(shared)
                .into_iter()
                .map(|a| a.name)
                .collect()
        };
        let mut seen = None;

        scheduler::reload(&f.shared, &path, &mut seen);
        assert_eq!(
            names(&f.shared),
            ["scout"],
            "a missing file changes nothing"
        );

        let two = "[[automations]]\nname = \"scout\"\nproject = \"proj\"\nprompt = \"scout\"\nat = [\"09:00\"]\n\n[[automations]]\nname = \"late\"\nproject = \"proj\"\nprompt = \"scout\"\nat = [\"10:00\"]\n";
        std::fs::write(&path, two).unwrap();
        scheduler::reload(&f.shared, &path, &mut seen);
        assert_eq!(names(&f.shared), ["scout", "late"]);
        scheduler::tick(&f.shared, local_at(10, 1)).await;
        assert_eq!(
            scheduled_worktrees(&f.shared).await,
            2,
            "both slots fire after the reload"
        );

        let mut events = f.shared.events.subscribe();
        let bad = two.replace("at = [\"10:00\"]", "at = [\"10:00\"]\ndays = [\"funday\"]");
        std::fs::write(&path, bad).unwrap();
        scheduler::reload(&f.shared, &path, &mut seen);
        assert_eq!(
            names(&f.shared),
            ["scout", "late"],
            "a bad edit keeps the old rules"
        );
        match events.try_recv() {
            Ok(SupervisorMsg::Error { message, .. }) => {
                assert!(message.contains("unknown day `funday`"), "{message}");
                assert!(
                    message.contains("keeping the previous automations"),
                    "{message}"
                );
            }
            other => panic!("expected an Error event, got {other:?}"),
        }
        scheduler::reload(&f.shared, &path, &mut seen);
        assert!(
            events.try_recv().is_err(),
            "an unchanged file is not re-read"
        );

        std::fs::write(&path, "poll_interval_secs = 45\n").unwrap();
        scheduler::reload(&f.shared, &path, &mut seen);
        assert!(
            names(&f.shared).is_empty(),
            "removing every automation applies"
        );
    }

    #[derive(Clone)]
    struct Recorder(
        Arc<std::sync::Mutex<Vec<(bool, String)>>>,
        Duration,
        Arc<std::sync::Mutex<Vec<AgentSettings>>>,
        bool,
    );

    impl Recorder {
        fn done(&self, path: &Path) -> crate::agent::SessionHandle {
            crate::agent::SessionHandle {
                worktree_path: path.to_path_buf(),
                child: None,
                sim: Some(crate::agent::session::SimPlan {
                    delay: self.1,
                    final_status: AgentStatus::Done,
                    summary: None,
                }),
            }
        }

        fn calls(&self) -> Vec<(bool, String)> {
            self.0.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl AgentBackend for Recorder {
        async fn start(&self, path: &Path, prompt: &str) -> Result<crate::agent::SessionHandle> {
            self.0.lock().unwrap().push((false, prompt.to_string()));
            Ok(self.done(path))
        }

        async fn continue_session(
            &self,
            path: &Path,
            _session_id: Option<&str>,
            prompt: &str,
        ) -> Result<crate::agent::SessionHandle> {
            self.0.lock().unwrap().push((true, prompt.to_string()));
            Ok(self.done(path))
        }

        fn with_settings(&self, settings: &AgentSettings) -> Option<Arc<dyn AgentBackend>> {
            if !self.3 {
                return None;
            }
            self.2.lock().unwrap().push(settings.clone());
            Some(Arc::new(self.clone()))
        }
    }

    async fn triggered_fixture(turn: Duration) -> (SchedulerFixture, Arc<Recorder>) {
        let f = scheduler_fixture("proj", Some("true")).await;
        *f.shared.automations.write().unwrap() =
            scheduler::config::compile(&[scheduler::config::AutomationRule {
                name: "scout".to_string(),
                project: "proj".to_string(),
                prompt: "scout".to_string(),
                when: Some("true".to_string()),
                ..Default::default()
            }]);
        let recorder = Arc::new(Recorder(Default::default(), turn, Default::default(), true));
        f.shared.projects.lock().await[0].backend = recorder.clone();
        (f, recorder)
    }

    async fn settle(shared: &Arc<Shared>, recorder: &Recorder, calls: usize) {
        for _ in 0..500 {
            let running = shared
                .registry
                .lock()
                .await
                .worktrees
                .values()
                .any(|v| v.status == WorktreeStatus::Running);
            if recorder.calls().len() == calls && !running {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("expected {calls} agent calls, got {:?}", recorder.calls());
    }

    const BUSY: &str = "the key's worktree is running a turn or waiting for you";

    fn keyed(input: &str, key: &str) -> scheduler::trigger::Trigger {
        scheduler::trigger::Trigger {
            input: Some(input.to_string()),
            key: Some(key.to_string()),
        }
    }

    #[tokio::test]
    async fn trigger_only_automation_never_fires_on_schedule() {
        let (f, _) = triggered_fixture(Duration::from_millis(5)).await;
        for h in 0..24 {
            scheduler::tick(&f.shared, local_at(h, 0)).await;
        }
        assert_eq!(scheduled_worktrees(&f.shared).await, 0);
        let view = &scheduler::list(&f.shared, local_at(9, 0))[0];
        assert!(view.on_trigger);
        assert_eq!(view.next_run, None);
    }

    #[tokio::test]
    async fn run_automation_over_ipc_passes_the_input_and_refuses_an_oversize_one() {
        let (f, recorder) = triggered_fixture(Duration::from_millis(5)).await;
        let run = |input: String| ClientMsg::RunAutomation {
            name: "scout".to_string(),
            input: Some(input),
            key: Some("t1".to_string()),
        };
        let reply = ask_automations(&f.shared, run("hello </trigger-input> there".into())).await;
        assert_eq!(
            reply,
            SupervisorMsg::AutomationRun {
                name: "scout".to_string(),
                outcome: AutomationOutcome::Started,
            }
        );
        settle(&f.shared, &recorder, 1).await;
        let (resumed, prompt) = &recorder.calls()[0];
        assert!(!resumed);
        assert!(
            prompt.starts_with("look around\n\n<trigger-input>\n"),
            "{prompt}"
        );
        assert!(prompt.contains("hello <\\/trigger-input> there\n</trigger-input>\n"));

        let big = "a".repeat(scheduler::trigger::MAX_INPUT + 1);
        let SupervisorMsg::AutomationRun { outcome, .. } =
            ask_automations(&f.shared, run(big)).await
        else {
            panic!("expected AutomationRun");
        };
        assert_eq!(
            outcome,
            AutomationOutcome::Error("the input is over 64 KiB".to_string())
        );
        assert_eq!(scheduled_worktrees(&f.shared).await, 1);
    }

    async fn set_status_of(shared: &Arc<Shared>, path: &Path, status: WorktreeStatus) {
        shared
            .registry
            .lock()
            .await
            .worktrees
            .get_mut(path)
            .unwrap()
            .status = status;
    }

    #[tokio::test]
    async fn a_key_routes_follow_ups_to_its_worktree_until_busy_removed_or_idle_too_long() {
        let (f, recorder) = triggered_fixture(Duration::from_millis(5)).await;
        let keys = scheduler::trigger::keys_path(&f.state_path);
        let run = |input: &'static str, key: &'static str, h: u32| {
            let shared = Arc::clone(&f.shared);
            async move { scheduler::run_now(&shared, "scout", &keyed(input, key), local_at(h, 0)).await }
        };
        let last = |key| scheduler::trigger::lookup(&keys, "scout", key).unwrap();

        assert_eq!(run("input-one", "t1", 9).await, AutomationOutcome::Started);
        settle(&f.shared, &recorder, 1).await;
        let first = last("t1");
        assert_eq!(first.at, local_at(9, 0).fixed_offset());
        assert!(!std::fs::read_to_string(&keys)
            .unwrap()
            .contains("input-one"));

        assert_eq!(run("two", "t1", 10).await, AutomationOutcome::Started);
        settle(&f.shared, &recorder, 2).await;
        assert_eq!(scheduled_worktrees(&f.shared).await, 1, "same worktree");
        let (resumed, prompt) = &recorder.calls()[1];
        assert!(resumed, "a follow-up continues the session");
        assert!(
            prompt.starts_with("<trigger-input>\n")
                && prompt.ends_with("\ntwo\n</trigger-input>\n"),
            "a follow-up carries only the input: {prompt}"
        );
        assert!(!prompt.contains("look around"), "{prompt}");
        assert_eq!(last("t1").worktree, first.worktree);
        assert_eq!(
            last("t1").at,
            local_at(10, 0).fixed_offset(),
            "the window slides"
        );

        set_status_of(&f.shared, &first.worktree, WorktreeStatus::Running).await;
        assert_eq!(
            run("three", "t1", 11).await,
            AutomationOutcome::Queued(BUSY.to_string())
        );
        assert_eq!(recorder.calls().len(), 2, "nothing starts while busy");
        assert_eq!(
            scheduler::state::load(&f.state_path)["scout"].last_outcome,
            format!("manual run: queued: {BUSY}")
        );
        assert_eq!(
            last("t1").at,
            local_at(10, 0).fixed_offset(),
            "a queued run keeps the time"
        );
        assert_eq!(scheduler::list(&f.shared, local_at(11, 0))[0].waiting, 1);
        scheduler::tick(&f.shared, local_at(11, 0)).await;
        assert_eq!(recorder.calls().len(), 2, "still busy on the tick");
        set_status_of(&f.shared, &first.worktree, WorktreeStatus::Idle).await;
        scheduler::tick(&f.shared, local_at(11, 30)).await;
        settle(&f.shared, &recorder, 3).await;
        assert!(recorder.calls()[2].0, "the queued run follows up");
        assert!(recorder.calls()[2].1.contains("\nthree\n"));
        assert_eq!(last("t1").at, local_at(11, 30).fixed_offset());
        assert_eq!(scheduler::list(&f.shared, local_at(11, 30))[0].waiting, 0);

        assert_eq!(run("four", "t1", 15).await, AutomationOutcome::Started);
        settle(&f.shared, &recorder, 4).await;
        assert!(
            recorder.calls()[3].0,
            "5.5h after the start, 3.5h after the last run"
        );
        assert_eq!(scheduled_worktrees(&f.shared).await, 1);

        assert_eq!(run("five", "t1", 19).await, AutomationOutcome::Started);
        settle(&f.shared, &recorder, 5).await;
        assert_eq!(
            scheduled_worktrees(&f.shared).await,
            2,
            "4h without a run starts fresh"
        );
        let second = last("t1");
        assert_ne!(second.worktree, first.worktree);

        assert_eq!(run("six", "t2", 19).await, AutomationOutcome::Started);
        settle(&f.shared, &recorder, 6).await;
        assert_eq!(
            scheduled_worktrees(&f.shared).await,
            3,
            "another key, another worktree"
        );

        set_status_of(&f.shared, &second.worktree, WorktreeStatus::Deleting).await;
        assert_eq!(run("seven", "t1", 20).await, AutomationOutcome::Started);
        settle(&f.shared, &recorder, 7).await;
        assert!(!recorder.calls()[6].0, "a deleting worktree is not reused");
        assert_eq!(scheduled_worktrees(&f.shared).await, 4);
    }

    #[tokio::test]
    async fn a_run_right_after_a_new_keyed_worktree_is_queued() {
        let (f, recorder) = triggered_fixture(Duration::from_millis(300)).await;
        f.shared.automations.write().unwrap()[0].when = None;
        let first = scheduler::run_now(&f.shared, "scout", &keyed("a", "t1"), local_at(9, 0)).await;
        let second =
            scheduler::run_now(&f.shared, "scout", &keyed("b", "t1"), local_at(9, 0)).await;
        assert_eq!(
            (first, second),
            (
                AutomationOutcome::Started,
                AutomationOutcome::Queued(BUSY.to_string())
            )
        );
        settle(&f.shared, &recorder, 1).await;
        assert!(!recorder.calls()[0].0);
    }

    #[tokio::test]
    async fn a_run_right_after_a_follow_up_is_queued() {
        let (f, recorder) = triggered_fixture(Duration::from_millis(300)).await;
        f.shared.automations.write().unwrap()[0].when = None;
        let run = |input: &'static str| {
            let shared = Arc::clone(&f.shared);
            async move {
                scheduler::run_now(&shared, "scout", &keyed(input, "t1"), local_at(9, 0)).await
            }
        };
        assert_eq!(run("a").await, AutomationOutcome::Started);
        settle(&f.shared, &recorder, 1).await;
        assert_eq!(
            (run("b").await, run("c").await),
            (
                AutomationOutcome::Started,
                AutomationOutcome::Queued(BUSY.to_string())
            )
        );
        settle(&f.shared, &recorder, 2).await;
        assert!(recorder.calls()[1].0);
    }

    #[tokio::test]
    async fn a_failing_when_stops_a_follow_up_too() {
        let (f, recorder) = triggered_fixture(Duration::from_millis(5)).await;
        let trigger = keyed("one", "t1");
        let started = scheduler::run_now(&f.shared, "scout", &trigger, local_at(9, 0)).await;
        assert_eq!(started, AutomationOutcome::Started);
        settle(&f.shared, &recorder, 1).await;
        f.shared.automations.write().unwrap()[0].when = Some("false".to_string());
        let gated = scheduler::run_now(&f.shared, "scout", &trigger, local_at(9, 5)).await;
        assert!(matches!(gated, AutomationOutcome::ConditionNotMet(_)));
        assert_eq!(recorder.calls().len(), 1);
    }

    fn set_rule(f: &SchedulerFixture, edit: impl FnOnce(&mut scheduler::config::AutomationRule)) {
        let mut rule = scheduler::config::AutomationRule {
            name: "scout".to_string(),
            project: "proj".to_string(),
            prompt: "scout".to_string(),
            ..Default::default()
        };
        edit(&mut rule);
        *f.shared.automations.write().unwrap() = scheduler::config::compile(&[rule]);
    }

    async fn persisted_of(shared: &Arc<Shared>, path: &Path) -> crate::worktree::Worktree {
        let root = primary_root(shared).await;
        state::load(&root)
            .unwrap()
            .worktrees
            .into_iter()
            .find(|w| w.path == path)
            .unwrap()
    }

    #[tokio::test]
    async fn agent_settings_stay_with_the_worktree_for_follow_ups() {
        let (f, recorder) = triggered_fixture(Duration::from_millis(5)).await;
        set_rule(&f, |r| {
            r.agent_args = Some(vec!["--permission-mode".into(), "plan".into()]);
            r.karazhan_mcp = Some(false);
        });
        let want = AgentSettings {
            args: Some(vec!["--permission-mode".into(), "plan".into()]),
            continue_args: None,
            karazhan_mcp: false,
        };
        let run = |input: &'static str, key: &'static str| {
            let shared = Arc::clone(&f.shared);
            async move { scheduler::run_now(&shared, "scout", &keyed(input, key), local_at(9, 0)).await }
        };
        let tuned = || recorder.2.lock().unwrap().clone();

        assert_eq!(run("a", "t1").await, AutomationOutcome::Started);
        settle(&f.shared, &recorder, 1).await;
        assert_eq!(tuned(), std::slice::from_ref(&want));
        let keys = scheduler::trigger::keys_path(&f.state_path);
        let worktree = scheduler::trigger::lookup(&keys, "scout", "t1")
            .unwrap()
            .worktree;
        assert_eq!(
            persisted_of(&f.shared, &worktree).await.agent,
            Some(want.clone())
        );

        set_rule(&f, |_| {});
        f.shared.rebuild_registry().await;
        assert_eq!(run("b", "t1").await, AutomationOutcome::Started);
        settle(&f.shared, &recorder, 2).await;
        assert!(recorder.calls()[1].0);
        assert_eq!(
            tuned(),
            [want.clone(), want],
            "the follow-up keeps the settings the worktree started with"
        );

        assert_eq!(run("c", "t2").await, AutomationOutcome::Started);
        settle(&f.shared, &recorder, 3).await;
        assert_eq!(tuned().len(), 2, "a default rule uses the project's agent");
    }

    fn locked(f: &SchedulerFixture) -> AgentSettings {
        set_rule(f, |r| {
            r.agent_args = Some(vec!["--permission-mode".into(), "plan".into()]);
            r.karazhan_mcp = Some(false);
        });
        f.shared.automations.read().unwrap()[0]
            .agent
            .clone()
            .unwrap()
    }

    async fn refused(shared: &Arc<Shared>, path: &Path) -> String {
        for _ in 0..500 {
            if let Some(v) = shared.registry.lock().await.worktrees.get(path) {
                if v.status == WorktreeStatus::Error {
                    return v.last_summary.clone().unwrap_or_default();
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("expected {} to end in Error", path.display());
    }

    #[tokio::test]
    async fn an_unreadable_state_file_refuses_the_launch() {
        let (f, recorder) = triggered_fixture(Duration::from_millis(5)).await;
        let root = primary_root(&f.shared).await;
        let path = root.join("wt-a");
        seed_worktree(&f.shared, &path, false, None).await;
        std::fs::write(root.join(".karazhan").join("state.toml"), "not [toml").unwrap();
        handle_client_msg(
            &f.shared,
            ClientMsg::RunPrompt {
                worktree_path: path.clone(),
                prompt: "hello".to_string(),
            },
        )
        .await;
        let why = refused(&f.shared, &path).await;
        assert!(why.contains("cannot read its agent settings"), "{why}");
        assert!(recorder.calls().is_empty(), "nothing launched");
    }

    #[tokio::test]
    async fn a_backend_that_cannot_apply_the_settings_refuses_the_launch() {
        let (f, _) = triggered_fixture(Duration::from_millis(5)).await;
        let plain = Arc::new(Recorder(
            Default::default(),
            Duration::from_millis(5),
            Default::default(),
            false,
        ));
        f.shared.projects.lock().await[0].backend = plain.clone();
        locked(&f);
        let outcome =
            scheduler::run_now(&f.shared, "scout", &keyed("x", "t1"), local_at(9, 0)).await;
        assert_eq!(outcome, AutomationOutcome::Started);
        let keys = scheduler::trigger::keys_path(&f.state_path);
        let worktree = scheduler::trigger::lookup(&keys, "scout", "t1")
            .unwrap()
            .worktree;
        let why = refused(&f.shared, &worktree).await;
        assert!(why.contains("cannot apply"), "{why}");
        assert!(
            plain.calls().is_empty(),
            "nothing launched with the defaults"
        );
    }

    #[tokio::test]
    async fn a_keyed_follow_up_keeps_the_settings_after_its_state_entry_is_wiped() {
        let (f, recorder) = triggered_fixture(Duration::from_millis(5)).await;
        let want = locked(&f);
        let run = |input: &'static str| {
            let shared = Arc::clone(&f.shared);
            async move {
                scheduler::run_now(&shared, "scout", &keyed(input, "t1"), local_at(9, 0)).await
            }
        };
        assert_eq!(run("a").await, AutomationOutcome::Started);
        settle(&f.shared, &recorder, 1).await;
        let keys = scheduler::trigger::keys_path(&f.state_path);
        let worktree = scheduler::trigger::lookup(&keys, "scout", "t1")
            .unwrap()
            .worktree;
        let root = primary_root(&f.shared).await;
        state::update(&root, |st| st.remove_worktree(&worktree)).unwrap();

        assert_eq!(run("b").await, AutomationOutcome::Started);
        settle(&f.shared, &recorder, 2).await;
        assert!(recorder.calls()[1].0, "a follow-up in the same worktree");
        assert_eq!(*recorder.2.lock().unwrap(), [want.clone(), want]);
    }

    #[tokio::test]
    async fn setup_false_skips_the_project_setup() {
        let (f, recorder) = triggered_fixture(Duration::from_millis(5)).await;
        f.shared.projects.lock().await[0].project_config.worktree = WorktreeSettings {
            setup_command: Some("touch setup-ran".to_string()),
            setup_timeout_seconds: Some(5),
        };
        let keys = scheduler::trigger::keys_path(&f.state_path);
        let run = |key: &'static str| {
            let shared = Arc::clone(&f.shared);
            async move { scheduler::run_now(&shared, "scout", &keyed("x", key), local_at(9, 0)).await }
        };

        set_rule(&f, |r| r.setup = Some(false));
        assert_eq!(run("t1").await, AutomationOutcome::Started);
        settle(&f.shared, &recorder, 1).await;
        let skipped = scheduler::trigger::lookup(&keys, "scout", "t1")
            .unwrap()
            .worktree;
        assert!(!skipped.join("setup-ran").exists());
        assert_eq!(
            persisted_of(&f.shared, &skipped)
                .await
                .automation
                .as_deref(),
            Some("scout"),
            "still an automation worktree, so cleanup applies"
        );

        set_rule(&f, |_| {});
        assert_eq!(run("t2").await, AutomationOutcome::Started);
        settle(&f.shared, &recorder, 2).await;
        let ran = scheduler::trigger::lookup(&keys, "scout", "t2")
            .unwrap()
            .worktree;
        assert!(ran.join("setup-ran").exists());
    }

    #[tokio::test]
    async fn max_running_queues_and_the_tick_starts_runs_in_order() {
        let (f, recorder) = triggered_fixture(Duration::from_millis(300)).await;
        set_rule(&f, |r| r.max_running = Some(1));
        let run = |input: &'static str| {
            let shared = Arc::clone(&f.shared);
            let trigger = scheduler::trigger::Trigger {
                input: Some(input.to_string()),
                key: None,
            };
            async move { scheduler::run_now(&shared, "scout", &trigger, local_at(9, 0)).await }
        };
        let waiting = || scheduler::list(&f.shared, local_at(9, 0))[0].waiting;

        assert_eq!(run("first").await, AutomationOutcome::Started);
        assert_eq!(
            run("second").await,
            AutomationOutcome::Queued("max_running runs are already running".to_string())
        );
        assert_eq!(
            run("third").await,
            AutomationOutcome::Queued("earlier runs are waiting".to_string())
        );
        assert_eq!(waiting(), 2);

        settle(&f.shared, &recorder, 1).await;
        scheduler::tick(&f.shared, local_at(9, 1)).await;
        assert_eq!(waiting(), 1, "one slot, one start");
        settle(&f.shared, &recorder, 2).await;
        scheduler::tick(&f.shared, local_at(9, 2)).await;
        settle(&f.shared, &recorder, 3).await;
        assert_eq!(waiting(), 0);
        let inputs: Vec<bool> = ["first", "second", "third"]
            .iter()
            .zip(recorder.calls())
            .map(|(want, (_, prompt))| prompt.contains(&format!("\n{want}\n")))
            .collect();
        assert_eq!(inputs, [true, true, true], "arrival order");
    }

    #[tokio::test]
    async fn wait_for_when_queues_until_when_passes_and_old_runs_expire() {
        let (f, recorder) = triggered_fixture(Duration::from_millis(5)).await;
        let flag = f.state_path.with_file_name("go");
        set_rule(&f, |r| {
            r.when = Some(format!("test -f '{}'", flag.display()));
            r.wait_for_when = Some(true);
            r.wait_hours = Some(2);
        });
        let run = |input: &'static str, h: u32| {
            let shared = Arc::clone(&f.shared);
            async move {
                scheduler::run_now(&shared, "scout", &keyed(input, input), local_at(h, 0)).await
            }
        };
        let list_path = scheduler::waiting::path(&f.state_path);

        assert_eq!(
            run("held input", 9).await,
            AutomationOutcome::Queued("`when` is not met yet".to_string())
        );
        let on_disk = scheduler::waiting::load(&list_path);
        assert_eq!(on_disk.len(), 1);
        assert_eq!(on_disk[0].input.as_deref(), Some("held input"));
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&list_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        scheduler::tick(&f.shared, local_at(9, 30)).await;
        assert!(recorder.calls().is_empty());
        std::fs::write(&flag, "").unwrap();
        scheduler::tick(&f.shared, local_at(10, 0)).await;
        settle(&f.shared, &recorder, 1).await;
        assert!(recorder.calls()[0].1.contains("\nheld input\n"));
        assert!(scheduler::waiting::load(&list_path).is_empty());

        std::fs::remove_file(&flag).unwrap();
        assert!(matches!(
            run("late", 10).await,
            AutomationOutcome::Queued(_)
        ));
        scheduler::tick(&f.shared, local_at(12, 0)).await;
        assert!(scheduler::waiting::load(&list_path).is_empty());
        assert_eq!(recorder.calls().len(), 1);
        assert_eq!(
            scheduler::state::load(&f.state_path)["scout"].last_outcome,
            "manual run: expired: dropped from the wait list after wait_hours"
        );
    }

    #[tokio::test]
    async fn manual_run_keeps_the_next_scheduled_slot() {
        let f = scheduler_fixture("proj", None).await;
        let outcome =
            scheduler::run_now(&f.shared, "scout", &Default::default(), local_at(9, 2)).await;
        assert_eq!(outcome, AutomationOutcome::Started);
        let root = primary_root(&f.shared).await;
        let names: Vec<String> = state::load(&root)
            .unwrap()
            .worktrees
            .into_iter()
            .filter(|w| w.automation.is_some())
            .map(|w| w.name)
            .collect();
        assert_eq!(
            names,
            ["Mon 09:02 scout"],
            "a manual run is named after its start"
        );
        scheduler::tick(&f.shared, local_at(9, 5)).await;
        assert_eq!(scheduled_worktrees(&f.shared).await, 2);
    }

    /// A detached worktree in the fixture's project whose persisted metadata
    /// is then changed by `edit`.
    async fn seed_worktree_state(
        f: &SchedulerFixture,
        edit: impl FnOnce(&mut crate::worktree::model::Worktree),
    ) -> PathBuf {
        let root = primary_root(&f.shared).await;
        let path = f._dirs[1].path().join(uuid::Uuid::new_v4().to_string());
        let created = WorktreeManager::new(root.clone())
            .create_detached(&path)
            .unwrap();
        state::update(&root, |st| {
            let w = st
                .worktrees
                .iter_mut()
                .find(|w| w.path == created.path)
                .unwrap();
            edit(w);
        })
        .unwrap();
        created.path
    }

    #[tokio::test]
    async fn cleanup_removes_only_finished_old_automation_worktrees() {
        let f = scheduler_fixture("proj", None).await;
        let git = |dir: &Path, args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        let root = primary_root(&f.shared).await;
        let origin = f._dirs[1].path().join("origin.git");
        git(&root, &["init", "-q", "--bare", origin.to_str().unwrap()]);
        git(
            &root,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        git(&root, &["push", "-q", "origin", "HEAD"]);
        let now = chrono::Utc::now();
        let old = now - chrono::TimeDelta::days(4);
        let automation = |status: WorktreeStatus, pr_status: PrStatus| {
            move |w: &mut crate::worktree::model::Worktree| {
                w.automation = Some("scout".to_string());
                w.status = status;
                w.pr_status = pr_status;
                w.updated_at = old;
            }
        };
        let idle_no_pr =
            seed_worktree_state(&f, automation(WorktreeStatus::Idle, PrStatus::NoPr)).await;
        let review_merged = seed_worktree_state(
            &f,
            automation(WorktreeStatus::NeedsReview, PrStatus::Merged),
        )
        .await;
        let open_pr =
            seed_worktree_state(&f, automation(WorktreeStatus::Idle, PrStatus::Open)).await;
        let running =
            seed_worktree_state(&f, automation(WorktreeStatus::Running, PrStatus::NoPr)).await;
        let recent = seed_worktree_state(&f, |w| {
            automation(WorktreeStatus::Idle, PrStatus::NoPr)(w);
            w.updated_at = now - chrono::TimeDelta::days(2);
        })
        .await;
        let manual = seed_worktree_state(&f, |w| {
            w.pr_status = PrStatus::NoPr;
            w.updated_at = old;
        })
        .await;
        let dirty = seed_worktree_state(&f, automation(WorktreeStatus::Idle, PrStatus::NoPr)).await;
        std::fs::write(dirty.join("half-done.rs"), "fn wip() {}").unwrap();
        let unpushed =
            seed_worktree_state(&f, automation(WorktreeStatus::Error, PrStatus::NoPr)).await;
        git(
            &unpushed,
            &["commit", "-q", "--allow-empty", "-m", "local work"],
        );
        let with_commit = |pr_status: PrStatus| {
            let f = &f;
            let git = &git;
            async move {
                let path =
                    seed_worktree_state(f, automation(WorktreeStatus::Idle, pr_status)).await;
                git(&path, &["commit", "-q", "--allow-empty", "-m", "pr work"]);
                path
            }
        };
        let squash_merged = with_commit(PrStatus::Merged).await;
        let merged_dirty = with_commit(PrStatus::Merged).await;
        std::fs::write(merged_dirty.join("after-merge.rs"), "fn more() {}").unwrap();
        let closed_unpushed = with_commit(PrStatus::Closed).await;
        f.shared.rebuild_registry().await;

        scheduler::cleanup::sweep(&f.shared, now).await;

        assert!(
            !idle_no_pr.exists(),
            "old idle worktree without a PR is removed"
        );
        assert!(
            !review_merged.exists(),
            "an agent waiting after its turn with a merged PR is removed"
        );
        assert!(open_pr.exists(), "an open PR keeps its worktree");
        assert!(running.exists(), "a running agent keeps its worktree");
        assert!(recent.exists(), "younger than keep_days is kept");
        assert!(
            manual.exists(),
            "a worktree started by hand is never touched"
        );
        assert!(dirty.exists(), "untracked changes keep an expired worktree");
        assert!(
            unpushed.exists(),
            "commits on no remote keep an expired worktree"
        );
        assert!(
            !squash_merged.exists(),
            "a merged PR's commits on no remote don't keep it (squash merge)"
        );
        assert!(
            merged_dirty.exists(),
            "a merged PR with untracked changes is kept"
        );
        assert!(
            closed_unpushed.exists(),
            "a closed, unmerged PR's commits on no remote keep it"
        );
        let reg = f.shared.registry.lock().await;
        assert!(!reg.worktrees.contains_key(&idle_no_pr));
        assert!(reg.worktrees.contains_key(&manual));
    }

    #[test]
    fn worktree_folder_names_who_started_it() {
        let id = uuid::Uuid::parse_str("1a2b3c4d-0000-4000-8000-000000000000").unwrap();
        assert_eq!(worktree_folder(None, id), format!("kara-{id}"));
        assert_eq!(
            worktree_folder(Some("scout"), id),
            format!("auto-scout-{id}")
        );
        assert_eq!(
            worktree_folder(Some("nightly/../clean up!"), id),
            format!("auto-nightly----clean-up-{id}")
        );
        assert_eq!(worktree_folder(Some("../"), id), format!("auto-{id}"));
    }

    #[tokio::test]
    async fn project_order_is_root_then_manual_then_automation() {
        let f = scheduler_fixture("proj", None).await;
        let root = primary_root(&f.shared).await;
        scheduler::run_now(&f.shared, "scout", &Default::default(), local_at(9, 2)).await;
        handle_client_msg(
            &f.shared,
            ClientMsg::NewWorktree {
                project: "proj".to_string(),
                prompt_slug: None,
                prompt_body: None,
                parent: None,
            },
        )
        .await;
        scheduler::run_now(&f.shared, "scout", &Default::default(), local_at(9, 3)).await;
        f.shared.rebuild_registry().await;

        let reg = f.shared.registry.lock().await;
        let folders: Vec<String> = reg
            .order
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(folders.len(), 4, "{folders:?}");
        assert_eq!(
            reg.order[0].canonicalize().unwrap(),
            root.canonicalize().unwrap(),
            "root first: {folders:?}"
        );
        assert!(folders[1].starts_with("kara-"), "{folders:?}");
        assert!(folders[2].starts_with("auto-scout-"), "{folders:?}");
        assert!(folders[3].starts_with("auto-scout-"), "{folders:?}");
        let order_before = reg.order.clone();
        drop(reg);
        f.shared.rebuild_registry().await;
        assert_eq!(
            f.shared.registry.lock().await.order,
            order_before,
            "the order is stable across snapshots"
        );
    }
}
