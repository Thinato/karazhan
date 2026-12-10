use serde_json::{json, Value};

use super::automations::scrub;
use super::tools::{schema, str_arg, Args, Ctx, Tool, ToolError};
use crate::feedback::{Entry, Kind, Source, Store};

pub fn tools() -> Vec<Tool> {
    vec![
        Tool {
            name: "send_feedback",
            description: "Report a problem with karazhan itself: a karazhan tool that is missing, confusing or returned something unexpected, or something you had to work around. Not for problems in the user's own code. Goes to a local inbox the karazhan maintainers triage; returns the report's key and how many times it has been reported.",
            schema: schema(
                json!({
                    "kind": { "type": "string", "enum": ["bug", "feature", "friction", "unexpected"] },
                    "title": { "type": "string", "description": "One line, in karazhan terms." },
                    "details": { "type": "string", "description": "What you expected, what happened, how to reproduce." },
                    "tool": { "type": "string", "description": "The karazhan tool it is about, if any." },
                }),
                &["kind", "title", "details"],
            ),
            read_only: false,
            destructive: false,
            call: send_feedback,
        },
        Tool {
            name: "list_feedback",
            description: "List the feedback inbox, one row per distinct report with count, first and last seen and the latest details. Shows untriaged reports and triaged ones seen again, unless include_triaged.",
            schema: schema(
                json!({ "include_triaged": { "type": "boolean", "description": "Also list reports already triaged." } }),
                &[],
            ),
            read_only: true,
            destructive: false,
            call: list_feedback,
        },
    ]
}

fn store(ctx: &Ctx) -> Result<&Store, ToolError> {
    ctx.feedback
        .as_ref()
        .ok_or("cannot find the state directory (neither XDG_STATE_HOME nor HOME is set)".into())
}

fn required<'a>(args: &'a Args, key: &str) -> Result<&'a str, ToolError> {
    str_arg(args, key)?
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("`{key}` is required").into())
}

fn send_feedback(ctx: &mut Ctx, args: &Args) -> Result<String, ToolError> {
    let kind = required(args, "kind")?;
    let kind = Kind::parse(kind).ok_or_else(|| {
        format!("unknown kind `{kind}`; use bug, feature, friction or unexpected")
    })?;
    let mut entry = Entry::new(
        kind,
        Source::Agent,
        required(args, "title")?,
        required(args, "details")?,
    );
    entry.tool = str_arg(args, "tool")?
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string);
    match ctx.daemon.state() {
        Ok((_, worktrees)) => {
            let me = ctx.me(&worktrees);
            entry.project = worktrees
                .iter()
                .find(|v| Some(&v.path) == me.as_ref())
                .map(|v| v.project.clone());
            entry.worktree = me.map(|p| p.display().to_string());
        }
        Err(_) => entry.worktree = ctx.self_path.as_ref().map(|p| p.display().to_string()),
    }
    let store = store(ctx)?;
    let internal = |e: std::io::Error| ToolError::Internal(format!("feedback inbox: {e}"));
    store.append(&entry).map_err(internal)?;
    let key = entry.key();
    let seen = store
        .entries()
        .map_err(internal)?
        .iter()
        .filter(|e| e.key() == key)
        .count();
    Ok(format!(
        "recorded feedback {key}; reported {seen} time(s). Thanks."
    ))
}

fn list_feedback(ctx: &mut Ctx, args: &Args) -> Result<String, ToolError> {
    let all = match args.get("include_triaged") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err("`include_triaged` must be a boolean".into()),
    };
    let rows = store(ctx)?.rows(all).map_err(ToolError::Internal)?;
    Ok(crate::feedback::render(&rows))
}

pub(super) fn capture(ctx: &Ctx, tool: &str, args: &Args, error: &str) {
    let Some(store) = &ctx.feedback else {
        return;
    };
    let when = str_arg(args, "when").ok().flatten();
    let mut entry = Entry::auto(tool, &scrub(error, when));
    entry.worktree = ctx.self_path.as_ref().map(|p| p.display().to_string());
    if let Err(e) = store.append(&entry) {
        tracing::warn!("mcp: could not record feedback: {e}");
    }
}
