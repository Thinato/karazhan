use chrono::{DateTime, FixedOffset, Local};
use serde_json::json;

use super::edit::{apply, write_atomic, Op};
use super::resolve::resolve;
use super::tools::{
    daemon_error, schema, state, str_arg, Args, Ctx, Tool, ToolError, WORKTREE_ARG,
};
use crate::ipc::{AutomationOutcome, AutomationView};
use crate::prompts::store::PromptStore;
use crate::scheduler::config::Automation;
use crate::scheduler::trigger::Trigger;
use crate::ui::automations::{days_short, times};
use crate::worktree::WorktreeStatus;

pub fn tools() -> Vec<Tool> {
    vec![
        Tool {
            name: "list_prompts",
            description: "List the prompt library of each project (slug and title), read from <project>/.karazhan/prompts/.",
            schema: schema(
                json!({ "project": { "type": "string", "description": "Only this project." } }),
                &[],
            ),
            read_only: true,
            destructive: false,
            call: list_prompts,
        },
        Tool {
            name: "send_prompt",
            description: "Send a prompt to the agent of another worktree, the same way the TUI's custom prompt does. Refuses the caller's own worktree and worktrees whose agent is running a turn.",
            schema: schema(
                json!({
                    "worktree": { "type": "string", "description": WORKTREE_ARG },
                    "prompt": { "type": "string", "description": "Prompt text." },
                }),
                &["worktree", "prompt"],
            ),
            read_only: false,
            destructive: false,
            call: send_prompt,
        },
        Tool {
            name: "list_automations",
            description: "List the automations: project, prompt, schedule (or on trigger), whether a `when` check gates it, next run, last fired and last outcome.",
            schema: schema(json!({}), &[]),
            read_only: true,
            destructive: false,
            call: list_automations,
        },
        Tool {
            name: "run_automation",
            description: "Run an automation now, ignoring its schedule but still checking its `when`. Starts a new worktree when it runs; with a `key` seen within the automation's key_hours, sends a follow-up to that key's worktree instead. A run that cannot start yet (the key's worktree is busy, max_running is reached, or `when` fails with wait_for_when) is queued and starts on its own later.",
            schema: schema(
                json!({
                    "name": { "type": "string", "description": "Automation name (see list_automations)." },
                    "input": { "type": "string", "description": "Text appended to the prompt as data, at most 64 KiB. Never shown back." },
                    "key": { "type": "string", "description": "Conversation key: runs with the same key continue the same worktree." },
                }),
                &["name"],
            ),
            read_only: false,
            destructive: false,
            call: run_automation,
        },
        Tool {
            name: "add_automation",
            description: "Add an [[automations]] entry to the global karazhan config. The daemon picks it up within 30s.",
            schema: schema(automation_props(), &["name", "project", "prompt"]),
            read_only: false,
            destructive: false,
            call: add_automation,
        },
        Tool {
            name: "update_automation",
            description: "Change fields of an automation in the global karazhan config; other fields, comments and the rest of the file stay as they are. Pass null to drop an optional field (days, at, when, when_timeout_seconds, catch_up_minutes, keep_days, key_hours, enabled, agent_args, agent_continue_args, karazhan_mcp, setup, max_running, wait_for_when, wait_hours) back to its default. The daemon picks it up within 30s.",
            schema: schema(automation_props(), &["name"]),
            read_only: false,
            destructive: true,
            call: update_automation,
        },
        Tool {
            name: "remove_automation",
            description: "Remove an automation (its [[automations]] table, with any comment right above it) from the global karazhan config. Worktrees it started are kept.",
            schema: schema(
                json!({ "name": { "type": "string", "description": "Automation name." } }),
                &["name"],
            ),
            read_only: false,
            destructive: true,
            call: remove_automation,
        },
    ]
}

fn automation_props() -> serde_json::Value {
    let strings = |d: &str| json!({ "type": ["array", "null"], "items": { "type": "string" }, "description": d });
    let count = |d: &str| json!({ "type": ["integer", "null"], "minimum": 0, "description": d });
    json!({
        "name": { "type": "string", "description": "Unique automation name." },
        "project": { "type": "string", "description": "Project name (see list_projects)." },
        "prompt": { "type": "string", "description": "Prompt slug in the project's library (see list_prompts)." },
        "days": strings("Weekdays such as [\"mon\", \"fri\"]; default every day."),
        "at": strings("Local times HH:MM. Leave out, with days, for an automation that only runs on run_automation."),
        "when": { "type": ["string", "null"], "description": "Shell check run in the project root before firing; exit 0 = go. Never shown back." },
        "when_timeout_seconds": count("Timeout of the `when` check; default 10."),
        "catch_up_minutes": count("How late a missed time may still fire; default 120."),
        "keep_days": count("Days a finished worktree it started is kept; default 3."),
        "key_hours": count("Hours a run `key` keeps going to the worktree it started; default 4."),
        "enabled": { "type": ["boolean", "null"], "description": "Default true." },
        "agent_args": strings("Replace the project's [agent] args for this automation's runs."),
        "agent_continue_args": strings("Replace the project's [agent] continue_args for this automation's runs."),
        "karazhan_mcp": { "type": ["boolean", "null"], "description": "false: its runs get no karazhan MCP. Default true." },
        "setup": { "type": ["boolean", "null"], "description": "false: skip the project's setup_command. Default true." },
        "max_running": { "type": ["integer", "null"], "minimum": 1, "description": "At most this many of its worktrees Running; more runs wait." },
        "wait_for_when": { "type": ["boolean", "null"], "description": "A run_automation whose `when` fails waits instead of being skipped. Default false." },
        "wait_hours": count("Hours a waiting run is kept before it expires; default 24."),
    })
}

fn config_rules(ctx: &Ctx) -> Vec<Automation> {
    ctx.config_path
        .as_deref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|t| toml::from_str::<crate::config::Config>(&t).ok())
        .map(|c| crate::scheduler::config::compile(&c.automations))
        .unwrap_or_default()
}

fn describe(r: &Automation) -> String {
    let mut line = if r.on_trigger() {
        format!(" prompt={} schedule=on trigger", r.prompt)
    } else {
        format!(
            " prompt={} schedule={} at {}",
            r.prompt,
            days_short(&r.days),
            times(&r.at)
        )
    };
    if r.when.is_some() {
        line += " gated by a `when` check";
    }
    line
}

fn edit_config(
    ctx: &mut Ctx,
    op: Op,
    project_check: Option<(&str, &str)>,
) -> Result<String, ToolError> {
    let path = ctx
        .config_path
        .clone()
        .ok_or("cannot find the global config (neither XDG_CONFIG_HOME nor HOME is set)")?;
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            return Err(ToolError::Internal(format!(
                "cannot read {}: {e}",
                path.display()
            )))
        }
    };
    let (new_text, edited) = apply(&text, op)?;
    let mut note = String::new();
    if let Some((project, prompt)) = project_check {
        match state(ctx) {
            Err(_) => note = "\n(project and prompt not checked: the daemon is unreachable)".into(),
            Ok((projects, _)) => {
                let Some(p) = projects.iter().find(|p| p.name == project) else {
                    return Err(format!("not saved: unknown project `{project}`").into());
                };
                let file =
                    PromptStore::new(p.path.join(".karazhan").join("prompts")).path_for(prompt);
                if !file.exists() {
                    return Err(
                        format!("not saved: no prompt `{prompt}` in {}", file.display()).into(),
                    );
                }
            }
        }
    }
    write_atomic(&path, &new_text).map_err(ToolError::Internal)?;
    let what = match edited {
        Some(a) => format!(
            "{} [{}] {}{}",
            a.name,
            a.project,
            if a.enabled { "enabled" } else { "disabled" },
            describe(&a)
        ),
        None => "removed".into(),
    };
    Ok(format!(
        "saved {}: {what}\nthe daemon applies it within 30s{note}",
        path.display()
    ))
}

fn name_arg(args: &Args) -> Result<&str, String> {
    str_arg(args, "name")?
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .ok_or_else(|| "`name` is required".to_string())
}

fn add_automation(ctx: &mut Ctx, args: &Args) -> Result<String, ToolError> {
    name_arg(args)?;
    let project = str_arg(args, "project")?.unwrap_or_default().to_string();
    let prompt = str_arg(args, "prompt")?.unwrap_or_default().to_string();
    edit_config(ctx, Op::Add(args), Some((&project, &prompt)))
}

fn update_automation(ctx: &mut Ctx, args: &Args) -> Result<String, ToolError> {
    let name = name_arg(args)?.to_string();
    let rules = config_rules(ctx);
    let current = rule(&rules, &name);
    let project = str_arg(args, "project")?
        .map(str::to_string)
        .or(current.map(|r| r.project.clone()));
    let prompt = str_arg(args, "prompt")?
        .map(str::to_string)
        .or(current.map(|r| r.prompt.clone()));
    let check = (args.contains_key("project") || args.contains_key("prompt"))
        .then_some(())
        .and(project.as_deref().zip(prompt.as_deref()));
    edit_config(ctx, Op::Update(&name, args), check)
}

fn remove_automation(ctx: &mut Ctx, args: &Args) -> Result<String, ToolError> {
    let name = name_arg(args)?.to_string();
    edit_config(ctx, Op::Remove(&name), None)
}

fn list_prompts(ctx: &mut Ctx, args: &Args) -> Result<String, ToolError> {
    let project = str_arg(args, "project")?;
    let (projects, _) = state(ctx)?;
    let mut out = Vec::new();
    for p in projects
        .iter()
        .filter(|p| project.is_none_or(|n| p.name == n))
    {
        let dir = p.path.join(".karazhan").join("prompts");
        let mut prompts = PromptStore::new(&dir).load_all().unwrap_or_default();
        prompts.sort_by(|a, b| a.slug.cmp(&b.slug));
        out.push(format!("{} ({} prompts)", p.name, prompts.len()));
        out.extend(prompts.iter().map(|x| format!("- {}: {}", x.slug, x.title)));
    }
    if out.is_empty() {
        return Err(match project {
            Some(name) => format!("unknown project `{name}`").into(),
            None => "no projects".into(),
        });
    }
    Ok(out.join("\n"))
}

fn send_prompt(ctx: &mut Ctx, args: &Args) -> Result<String, ToolError> {
    let query = str_arg(args, "worktree")?.ok_or("`worktree` is required")?;
    let prompt = str_arg(args, "prompt")?
        .filter(|p| !p.trim().is_empty())
        .ok_or("`prompt` is required")?;
    let (_, worktrees) = state(ctx)?;
    let me = ctx.me(&worktrees);
    let v = resolve(query, &worktrees, me.as_deref())?;
    if me.as_deref() == Some(v.path.as_path()) {
        return Err("that is this session's own worktree; just do the work here".into());
    }
    match v.status {
        WorktreeStatus::Running => {
            return Err(format!(
                "the agent in {} is running a turn; send again once it finishes",
                v.path.display()
            )
            .into())
        }
        WorktreeStatus::Deleting => return Err("that worktree is being deleted".into()),
        _ => {}
    }
    let path = v.path.clone();
    ctx.daemon.send_prompt(&path, prompt).map_err(daemon_error)
}

/// DISCLAIMER: a failed `when` is reported as "`when` exited with status N:
/// <stderr tail>", and stderr can name the hosts or tokens in the command, so
/// everything after the status is dropped, as is any copy of the command.
pub(super) fn scrub(text: &str, when: Option<&str>) -> String {
    let mut text = match when.map(str::trim).filter(|w| !w.is_empty()) {
        Some(cmd) => text.replace(cmd, "<when command>"),
        None => text.to_string(),
    };
    if let Some(i) = text.find("`when` ") {
        if let Some(j) = text[i..].find(": ") {
            text.truncate(i + j);
            text.push_str(" (output hidden)");
        }
    }
    text
}

fn rule<'a>(rules: &'a [Automation], name: &str) -> Option<&'a Automation> {
    rules.iter().find(|r| r.name == name)
}

fn automations_text(views: &[AutomationView], rules: &[Automation]) -> String {
    if views.is_empty() {
        return "no automations configured ([[automations]] in the global config.toml)".into();
    }
    let time = |t: Option<DateTime<FixedOffset>>| {
        t.map_or("-".to_string(), |t| {
            t.with_timezone(&Local)
                .format("%a %Y-%m-%d %H:%M")
                .to_string()
        })
    };
    views
        .iter()
        .map(|v| {
            let r = rule(rules, &v.name);
            let mut line = format!(
                "- {} [{}] {}",
                v.name,
                v.project,
                if v.enabled { "enabled" } else { "disabled" }
            );
            if let Some(r) = r {
                line += &describe(r);
            }
            line += &format!(
                "\n  next run: {}  last fired: {}",
                time(v.next_run),
                time(v.last_fired)
            );
            if v.waiting > 0 {
                line += &format!("  waiting: {}", v.waiting);
            }
            if let Some(o) = &v.last_outcome {
                let when = r.and_then(|r| r.when.as_deref());
                line += &format!(
                    "\n  last outcome: {} ({})",
                    scrub(o, when),
                    time(v.last_outcome_at)
                );
            }
            line
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn list_automations(ctx: &mut Ctx, _: &Args) -> Result<String, ToolError> {
    let views = ctx.daemon.automations().map_err(daemon_error)?;
    Ok(automations_text(&views, &config_rules(ctx)))
}

fn outcome_text(
    name: &str,
    outcome: &AutomationOutcome,
    when: Option<&str>,
) -> Result<String, String> {
    match outcome {
        AutomationOutcome::Started => Ok(format!(
            "{name}: started; its worktree is being created (see list_worktrees)"
        )),
        AutomationOutcome::ConditionNotMet(why) => Ok(format!(
            "{name}: not started, condition not met: {}",
            scrub(why, when)
        )),
        AutomationOutcome::Error(why) => Err(format!("{name}: {}", scrub(why, when))),
        AutomationOutcome::Queued(why) => Ok(format!(
            "{name}: queued, {why}; it starts on its own once it can, or expires after the automation's wait_hours"
        )),
        AutomationOutcome::Expired => Ok(format!("{name}: {outcome}")),
    }
}

fn run_automation(ctx: &mut Ctx, args: &Args) -> Result<String, ToolError> {
    let name = str_arg(args, "name")?
        .filter(|n| !n.trim().is_empty())
        .ok_or("`name` is required")?;
    let trigger = Trigger {
        input: str_arg(args, "input")?.map(str::to_string),
        key: str_arg(args, "key")?.map(str::to_string),
    };
    trigger.check()?;
    let outcome = ctx
        .daemon
        .run_automation(name, trigger)
        .map_err(daemon_error)?;
    let rules = config_rules(ctx);
    let when = rule(&rules, name).and_then(|r| r.when.as_deref());
    Ok(outcome_text(name, &outcome, when)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    const WHEN: &str = "curl -sf https://ci.internal.example/health";

    fn rules() -> Vec<Automation> {
        let raw = crate::scheduler::config::AutomationRule {
            name: "scout".into(),
            project: "core".into(),
            prompt: "scout".into(),
            days: vec![
                "mon".into(),
                "tue".into(),
                "wed".into(),
                "thu".into(),
                "fri".into(),
            ],
            at: vec!["09:00".into()],
            when: Some(WHEN.into()),
            ..Default::default()
        };
        crate::scheduler::config::compile(&[raw])
    }

    #[test]
    fn automation_list_never_shows_the_when_command_or_its_output() {
        let views = [AutomationView {
            name: "scout".into(),
            project: "core".into(),
            enabled: true,
            on_trigger: false,
            next_run: None,
            last_fired: None,
            last_outcome: Some(format!(
                "manual run: condition not met: `when` exited with status 6: curl: (6) Could not resolve host: ci.internal.example ({WHEN})"
            )),
            last_outcome_at: None,
            waiting: 1,
        }];
        let text = automations_text(&views, &rules());
        assert!(text.contains("waiting: 1"), "{text}");
        assert!(!text.contains("ci.internal.example"), "{text}");
        assert!(text.contains("gated by a `when` check"), "{text}");
        assert!(text.contains("schedule=weekdays at 09:00"), "{text}");
        assert!(
            text.contains("`when` exited with status 6 (output hidden)"),
            "{text}"
        );
    }

    #[test]
    fn run_outcomes_map_to_results_and_errors() {
        let ok = outcome_text("scout", &AutomationOutcome::Started, Some(WHEN)).unwrap();
        assert!(ok.contains("started"));
        let gated = outcome_text(
            "scout",
            &AutomationOutcome::ConditionNotMet(format!("`when` exited with status 1: {WHEN}")),
            Some(WHEN),
        )
        .unwrap();
        assert!(gated.contains("condition not met: `when` exited with status 1"));
        assert!(!gated.contains("ci.internal.example"), "{gated}");
        let err = outcome_text(
            "nope",
            &AutomationOutcome::Error("unknown automation".into()),
            None,
        );
        assert_eq!(err.unwrap_err(), "nope: unknown automation");
        let queued = outcome_text(
            "reply",
            &AutomationOutcome::Queued("earlier runs are waiting".into()),
            None,
        )
        .unwrap();
        assert!(
            queued.starts_with("reply: queued, earlier runs are waiting"),
            "{queued}"
        );
    }

    #[test]
    fn a_trigger_only_rule_is_described_as_on_trigger() {
        let raw = crate::scheduler::config::AutomationRule {
            name: "reply".into(),
            project: "core".into(),
            prompt: "draft".into(),
            ..Default::default()
        };
        let r = &crate::scheduler::config::compile(&[raw])[0];
        assert_eq!(describe(r), " prompt=draft schedule=on trigger");
    }

    #[test]
    fn scrub_hides_a_command_copy_even_without_the_when_prefix() {
        assert_eq!(
            scrub(&format!("error: {WHEN} failed"), Some(WHEN)),
            "error: <when command> failed"
        );
        assert_eq!(scrub("started", None), "started");
    }
}
