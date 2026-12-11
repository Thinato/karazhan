use std::collections::HashMap;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde_json::{json, Map, Value};

use super::resolve::{folder, resolve, NOT_INSIDE};
use crate::ipc::{AutomationOutcome, AutomationView, ProjectInfo, WorktreeView};
use crate::worktree::model::PrStatus;
use crate::worktree::WorktreeStatus;

pub trait Daemon {
    fn state(&mut self) -> anyhow::Result<(Vec<ProjectInfo>, Vec<WorktreeView>)>;
    fn rename(&mut self, path: &Path, name: &str) -> anyhow::Result<()>;
    fn create(
        &mut self,
        project: &str,
        prompt_slug: Option<String>,
        body: String,
        parent: Option<PathBuf>,
    ) -> anyhow::Result<WorktreeView>;
    fn remove(&mut self, path: &Path) -> anyhow::Result<String>;
    fn sessions(&mut self) -> anyhow::Result<HashMap<PathBuf, Vec<u8>>>;
    fn send_prompt(&mut self, path: &Path, prompt: &str) -> anyhow::Result<String>;
    fn automations(&mut self) -> anyhow::Result<Vec<AutomationView>>;
    fn run_automation(
        &mut self,
        name: &str,
        trigger: crate::scheduler::trigger::Trigger,
    ) -> anyhow::Result<AutomationOutcome>;
}

pub struct Ctx {
    pub daemon: Box<dyn Daemon>,
    pub self_path: Option<PathBuf>,
    pub cwd: Option<PathBuf>,
    pub config_path: Option<PathBuf>,
    pub feedback: Option<crate::feedback::Store>,
}

/// DISCLAIMER: only `Internal` (karazhan itself broke: the daemon unreachable
/// or silent, an unexpected reply, a file it could not read or write) goes to
/// the feedback inbox. `Refused` is the tool working: bad arguments, a guard
/// saying no, or the daemon declining.
#[derive(Debug, PartialEq)]
pub enum ToolError {
    Refused(String),
    Internal(String),
}

impl ToolError {
    pub fn text(&self) -> &str {
        match self {
            ToolError::Refused(t) | ToolError::Internal(t) => t,
        }
    }
}

impl From<String> for ToolError {
    fn from(text: String) -> Self {
        ToolError::Refused(text)
    }
}

impl From<&str> for ToolError {
    fn from(text: &str) -> Self {
        ToolError::Refused(text.to_string())
    }
}

pub(super) fn daemon_error(e: anyhow::Error) -> ToolError {
    if e.is::<super::socket::DaemonRefused>() {
        ToolError::Refused(e.to_string())
    } else {
        ToolError::Internal(e.to_string())
    }
}

impl Ctx {
    /// DISCLAIMER: falls back to the worktree holding the server's cwd because
    /// a karazhan session can see two `karazhan` servers (its `--mcp-config`
    /// one and a user-scope one with no `KARAZHAN_WORKTREE`); either may win.
    pub(super) fn me(&self, worktrees: &[WorktreeView]) -> Option<PathBuf> {
        if let Some(p) = &self.self_path {
            return Some(p.clone());
        }
        let cwd = self.cwd.as_deref()?;
        worktrees
            .iter()
            .filter(|v| cwd.starts_with(&v.path))
            .max_by_key(|v| v.path.components().count())
            .map(|v| v.path.clone())
    }
}

pub(super) type Args = Map<String, Value>;
type Handler = fn(&mut Ctx, &Args) -> Result<String, ToolError>;

pub struct Tool {
    pub name: &'static str,
    pub(super) description: &'static str,
    pub(super) schema: Value,
    pub(super) read_only: bool,
    pub(super) destructive: bool,
    pub call: Handler,
}

impl Tool {
    pub fn definition(&self) -> Value {
        json!({
            "name": self.name,
            "description": self.description,
            "inputSchema": self.schema,
            "annotations": {
                "readOnlyHint": self.read_only,
                "destructiveHint": self.destructive,
                "openWorldHint": false,
            },
        })
    }
}

pub(super) fn schema(props: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": props,
        "required": required,
        "additionalProperties": false,
    })
}

pub(super) const WORKTREE_ARG: &str = "Worktree: full path, folder name, short id (first 8 chars of its uuid), exact name, or \"self\" (the calling session's worktree).";

pub fn tools() -> Vec<Tool> {
    let worktree = json!({ "type": "string", "description": WORKTREE_ARG });
    let mut tools = vec![
        Tool {
            name: "list_projects",
            description: "List the projects karazhan manages, with path and worktree count.",
            schema: schema(json!({}), &[]),
            read_only: true,
            destructive: false,
            call: list_projects,
        },
        Tool {
            name: "list_worktrees",
            description: "List worktrees: name, folder, branch, status, PR and CI, unresolved comments, age, automation flag, parent and children, path.",
            schema: schema(
                json!({
                    "project": { "type": "string", "description": "Only this project." },
                    "status": { "type": "string", "description": "Only this status: idle, running, needs_review, ci_failing, pr_merged, error, deleting." },
                }),
                &[],
            ),
            read_only: true,
            destructive: false,
            call: list_worktrees,
        },
        Tool {
            name: "get_worktree",
            description: "One worktree in full, including PR title and url, last summary, current activity, parent and children. Defaults to self.",
            schema: schema(json!({ "worktree": worktree }), &[]),
            read_only: true,
            destructive: false,
            call: get_worktree,
        },
        Tool {
            name: "whoami",
            description: "The worktree of the karazhan session calling this tool, or says it is not running inside karazhan.",
            schema: schema(json!({}), &[]),
            read_only: true,
            destructive: false,
            call: whoami,
        },
        Tool {
            name: "rename_worktree",
            description: "Rename a worktree (the name shown in karazhan). Defaults to self.",
            schema: schema(
                json!({ "worktree": worktree, "name": { "type": "string", "description": "New name." } }),
                &["name"],
            ),
            read_only: false,
            destructive: false,
            call: rename_worktree,
        },
        Tool {
            name: "new_worktree",
            description: "Create a detached worktree in a project and start an agent on it. Pass exactly one of `prompt` (a library prompt slug) or `body` (free-text prompt). Called from a karazhan session, the new worktree is listed under that session's worktree.",
            schema: schema(
                json!({
                    "project": { "type": "string", "description": "Project name (see list_projects)." },
                    "prompt": { "type": "string", "description": "Slug of a prompt in the project's .karazhan/prompts/." },
                    "body": { "type": "string", "description": "Prompt text for the new agent." },
                }),
                &["project"],
            ),
            read_only: false,
            destructive: false,
            call: new_worktree,
        },
        Tool {
            name: "remove_worktree",
            description: "Delete a worktree and end its sessions. Refuses the root checkout, the caller's own worktree, a worktree whose agent is running or that is already being deleted, one with an open terminal session (close it in karazhan first), and any worktree with uncommitted changes or commits on no remote (unless its PR is merged).",
            schema: schema(json!({ "worktree": worktree }), &["worktree"]),
            read_only: false,
            destructive: true,
            call: remove_worktree,
        },
    ];
    tools.extend(super::automations::tools());
    tools.extend(super::feedback::tools());
    tools
}

pub(super) fn str_arg<'a>(args: &'a Args, key: &str) -> Result<Option<&'a str>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(format!("`{key}` must be a string")),
    }
}

pub(super) fn state(ctx: &mut Ctx) -> Result<(Vec<ProjectInfo>, Vec<WorktreeView>), ToolError> {
    ctx.daemon.state().map_err(daemon_error)
}

fn ago(t: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let secs = (now - t).num_seconds().max(0);
    match secs {
        s if s < 60 => format!("{s}s ago"),
        s if s < 3600 => format!("{}m ago", s / 60),
        s if s < 86400 => format!("{}h ago", s / 3600),
        s => format!("{}d ago", s / 86400),
    }
}

fn status_key(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_lowercase()
}

fn children(v: &WorktreeView, all: &[WorktreeView]) -> usize {
    all.iter()
        .filter(|w| w.parent.as_ref() == Some(&v.path))
        .count()
}

fn summary_line(v: &WorktreeView, children: usize, now: DateTime<Utc>) -> String {
    let f = folder(v);
    let mut line = format!(
        "- {} [{}] {} status={:?}",
        v.name,
        v.project,
        crate::ui::grid::short_folder(&f),
        v.status
    );
    if !v.branch.is_empty() {
        line += &format!(" branch={}", v.branch);
    }
    match v.pr_number {
        Some(n) => line += &format!(" pr=#{n} {:?}", v.pr_status),
        None if v.pr_status != PrStatus::NoPr => line += &format!(" pr={:?}", v.pr_status),
        None => {}
    }
    if let Some(n) = v.unresolved_comments.filter(|n| *n > 0) {
        line += &format!(" unresolved={n}");
    }
    if f.starts_with("auto-") {
        line += " automation";
    }
    if children > 0 {
        line += &format!(" children={children}");
    }
    line += &format!(
        " created {} active {}\n  path: {}",
        ago(v.created_at, now),
        ago(v.updated_at, now),
        v.path.display()
    );
    if let Some(p) = &v.parent {
        line += &format!("\n  parent: {}", p.display());
    }
    line
}

fn detail(v: &WorktreeView, all: &[WorktreeView], now: DateTime<Utc>) -> String {
    let mut out = summary_line(v, children(v, all), now);
    let mut field = |k: &str, val: Option<String>| {
        if let Some(val) = val {
            out += &format!("\n  {k}: {val}");
        }
    };
    field("pr title", v.pr_title.clone());
    field("pr url", v.pr_url.clone());
    field("prompt", v.prompt_slug.clone());
    field("activity", v.activity.clone());
    field("last summary", v.last_summary.clone());
    field("session id", v.session_id.clone());
    out
}

fn list_projects(ctx: &mut Ctx, _: &Args) -> Result<String, ToolError> {
    let (projects, worktrees) = state(ctx)?;
    if projects.is_empty() {
        return Ok("no projects (add one from the karazhan TUI)".into());
    }
    Ok(projects
        .iter()
        .map(|p| {
            let n = worktrees.iter().filter(|w| w.project == p.name).count();
            format!("- {} ({n} worktrees) {}", p.name, p.path.display())
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

fn list_worktrees(ctx: &mut Ctx, args: &Args) -> Result<String, ToolError> {
    let project = str_arg(args, "project")?;
    let status = str_arg(args, "status")?.map(status_key);
    let (_, worktrees) = state(ctx)?;
    let now = Utc::now();
    let lines: Vec<String> = worktrees
        .iter()
        .filter(|v| project.is_none_or(|p| v.project == p))
        .filter(|v| {
            status
                .as_ref()
                .is_none_or(|s| status_key(&format!("{:?}", v.status)) == *s)
        })
        .map(|v| summary_line(v, children(v, &worktrees), now))
        .collect();
    if lines.is_empty() {
        return Ok("no worktrees match".into());
    }
    Ok(lines.join("\n"))
}

fn get_worktree(ctx: &mut Ctx, args: &Args) -> Result<String, ToolError> {
    let query = str_arg(args, "worktree")?.unwrap_or("self");
    let (_, worktrees) = state(ctx)?;
    let me = ctx.me(&worktrees);
    let v = resolve(query, &worktrees, me.as_deref())?;
    Ok(detail(v, &worktrees, Utc::now()))
}

fn whoami(ctx: &mut Ctx, _: &Args) -> Result<String, ToolError> {
    let (_, worktrees) = state(ctx)?;
    let Some(me) = ctx.me(&worktrees) else {
        return Ok(NOT_INSIDE.into());
    };
    let v = resolve("self", &worktrees, Some(&me))?;
    Ok(detail(v, &worktrees, Utc::now()))
}

fn rename_worktree(ctx: &mut Ctx, args: &Args) -> Result<String, ToolError> {
    let name = str_arg(args, "name")?
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .ok_or("`name` is required")?;
    let query = str_arg(args, "worktree")?.unwrap_or("self");
    let (_, worktrees) = state(ctx)?;
    let me = ctx.me(&worktrees);
    let v = resolve(query, &worktrees, me.as_deref())?;
    ctx.daemon.rename(&v.path, name).map_err(daemon_error)?;
    Ok(format!("renamed {} to \"{name}\"", v.path.display()))
}

fn new_worktree(ctx: &mut Ctx, args: &Args) -> Result<String, ToolError> {
    let project = str_arg(args, "project")?.ok_or("`project` is required")?;
    let slug = str_arg(args, "prompt")?;
    let body = str_arg(args, "body")?.filter(|b| !b.trim().is_empty());
    let (projects, worktrees) = state(ctx)?;
    let parent = ctx
        .me(&worktrees)
        .filter(|me| worktrees.iter().any(|v| v.path == *me));
    let Some(info) = projects.iter().find(|p| p.name == project) else {
        let names: Vec<&str> = projects.iter().map(|p| p.name.as_str()).collect();
        return Err(format!("unknown project `{project}`; known: {}", names.join(", ")).into());
    };
    let (slug, body) = match (slug, body) {
        (Some(slug), None) => {
            let dir = info.path.join(".karazhan").join("prompts");
            let prompts = crate::prompts::store::PromptStore::new(&dir)
                .load_all()
                .map_err(|e| ToolError::Internal(e.to_string()))?;
            let p = prompts
                .into_iter()
                .find(|p| p.slug == slug)
                .ok_or_else(|| format!("no prompt `{slug}` in {}", dir.display()))?;
            (Some(p.slug), p.body)
        }
        (None, Some(body)) => (None, body.to_string()),
        _ => return Err("pass exactly one of `prompt` (library slug) or `body` (text)".into()),
    };
    let v = ctx
        .daemon
        .create(project, slug, body, parent)
        .map_err(daemon_error)?;
    Ok(format!(
        "created; the agent is starting\n{}",
        summary_line(&v, 0, Utc::now())
    ))
}

pub fn remove_refusal(
    v: &WorktreeView,
    projects: &[ProjectInfo],
    self_path: Option<&Path>,
    sessions: &HashMap<PathBuf, Vec<u8>>,
) -> Option<String> {
    if projects.iter().any(|p| p.path == v.path) {
        return Some("it is the project's root checkout".into());
    }
    if self_path == Some(v.path.as_path()) {
        return Some("it is the worktree this session runs in".into());
    }
    match v.status {
        WorktreeStatus::Running => return Some("its agent is running".into()),
        WorktreeStatus::Deleting => return Some("it is already being deleted".into()),
        _ => {}
    }
    let canonical = v.path.canonicalize().ok();
    let open = [Some(&v.path), canonical.as_ref()]
        .into_iter()
        .flatten()
        .find_map(|p| sessions.get(p).filter(|slots| !slots.is_empty()));
    if let Some(slots) = open {
        let slots: Vec<String> = slots.iter().map(u8::to_string).collect();
        return Some(format!(
            "terminal session(s) {} are open; close them in karazhan first",
            slots.join(", ")
        ));
    }
    crate::scheduler::cleanup::unsaved_work(&v.path, v.pr_status == PrStatus::Merged)
}

fn remove_worktree(ctx: &mut Ctx, args: &Args) -> Result<String, ToolError> {
    let query = str_arg(args, "worktree")?.ok_or("`worktree` is required")?;
    let (projects, worktrees) = state(ctx)?;
    let me = ctx.me(&worktrees);
    let v = resolve(query, &worktrees, me.as_deref())?;
    let sessions = ctx.daemon.sessions().map_err(daemon_error)?;
    if let Some(why) = remove_refusal(v, &projects, me.as_deref(), &sessions) {
        return Err(format!("refusing to remove {}: {why}", v.path.display()).into());
    }
    let path = v.path.clone();
    ctx.daemon.remove(&path).map_err(daemon_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::resolve::tests::view;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    }

    fn repo_and_worktree(dir: &Path) -> (PathBuf, PathBuf) {
        let origin = dir.join("origin.git");
        let repo = dir.join("repo");
        let wt = dir.join("kara-wt");
        git(dir, &["init", "-q", "--bare", origin.to_str().unwrap()]);
        git(dir, &["init", "-q", repo.to_str().unwrap()]);
        git(&repo, &["config", "user.email", "test@karazhan.test"]);
        git(&repo, &["config", "user.name", "Karazhan Test"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "initial"]);
        git(
            &repo,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        git(&repo, &["push", "-q", "origin", "HEAD"]);
        git(
            &repo,
            &["worktree", "add", "-q", "--detach", wt.to_str().unwrap()],
        );
        (repo, wt)
    }

    #[test]
    fn remove_guard_refuses_root_self_and_unsaved_work() {
        let dir = tempfile::tempdir().unwrap();
        let (repo, wt) = repo_and_worktree(dir.path());
        let projects = vec![ProjectInfo {
            name: "p".into(),
            path: repo.clone(),
        }];
        let root = view(repo.to_str().unwrap(), "p", "Unnamed");
        let mut linked = view(wt.to_str().unwrap(), "p", "Unnamed");
        let none = HashMap::new();

        assert!(remove_refusal(&root, &projects, None, &none)
            .unwrap()
            .contains("root checkout"));
        assert!(remove_refusal(&linked, &projects, Some(&wt), &none)
            .unwrap()
            .contains("this session"));
        assert_eq!(remove_refusal(&linked, &projects, None, &none), None);

        git(&wt, &["commit", "-q", "--allow-empty", "-m", "local"]);
        assert_eq!(
            remove_refusal(&linked, &projects, None, &none).as_deref(),
            Some("1 commit(s) not on any remote")
        );
        linked.pr_status = PrStatus::Merged;
        assert_eq!(remove_refusal(&linked, &projects, None, &none), None);

        std::fs::write(wt.join("draft.txt"), "x").unwrap();
        assert_eq!(
            remove_refusal(&linked, &projects, None, &none).as_deref(),
            Some("uncommitted or untracked changes")
        );
    }

    #[test]
    fn remove_guard_refuses_busy_worktrees_and_open_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let (_, wt) = repo_and_worktree(dir.path());
        let mut v = view(wt.to_str().unwrap(), "p", "Unnamed");
        let none = HashMap::new();
        v.status = WorktreeStatus::Running;
        assert_eq!(
            remove_refusal(&v, &[], None, &none).as_deref(),
            Some("its agent is running")
        );
        v.status = WorktreeStatus::Deleting;
        assert!(remove_refusal(&v, &[], None, &none)
            .unwrap()
            .contains("already being deleted"));
        v.status = WorktreeStatus::NeedsReview;
        assert_eq!(remove_refusal(&v, &[], None, &none), None);

        let canonical = wt.canonicalize().unwrap();
        let open = HashMap::from([(canonical, vec![1, 3])]);
        assert_eq!(
            remove_refusal(&v, &[], None, &open).as_deref(),
            Some("terminal session(s) 1, 3 are open; close them in karazhan first")
        );
        let closed = HashMap::from([(wt.clone(), vec![])]);
        assert_eq!(remove_refusal(&v, &[], None, &closed), None);
    }

    #[test]
    fn every_tool_schema_is_an_object_schema() {
        for t in tools() {
            let d = t.definition();
            assert_eq!(d["inputSchema"]["type"], "object", "{}", t.name);
            assert!(d["description"].as_str().is_some_and(|s| !s.is_empty()));
        }
        let remove = tools()
            .into_iter()
            .find(|t| t.name == "remove_worktree")
            .unwrap();
        assert_eq!(remove.definition()["annotations"]["destructiveHint"], true);
    }
}
