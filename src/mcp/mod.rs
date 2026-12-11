mod automations;
mod edit;
mod feedback;
mod resolve;
mod socket;
mod tools;

use std::io::{BufRead, Write};
use std::path::PathBuf;

use anyhow::Result;
use serde_json::{json, Value};

pub(crate) use edit::{set_enabled, write_atomic};
use tools::{Ctx, ToolError};

const PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

pub fn run() -> Result<()> {
    let logfile = crate::ipc::ensure_sock_dir()?.join("mcp.log");
    let _guard = init_tracing(&logfile);
    let self_path = std::env::var_os("KARAZHAN_WORKTREE")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from);
    let cwd = std::env::current_dir().and_then(|d| d.canonicalize()).ok();
    tracing::info!(self_path = ?self_path, cwd = ?cwd, "mcp: starting");
    let mut ctx = Ctx {
        daemon: Box::new(socket::Socket::new(crate::ipc::resolve_socket_path())?),
        self_path,
        cwd,
        config_path: crate::config::Config::config_path(),
        feedback: crate::feedback::Store::default_location(),
    };
    serve(std::io::stdin().lock(), std::io::stdout().lock(), &mut ctx)
}

fn init_tracing(logfile: &std::path::Path) -> tracing_appender::non_blocking::WorkerGuard {
    use tracing_subscriber::{fmt, prelude::*, EnvFilter};
    let appender = tracing_appender::rolling::never(
        logfile.parent().unwrap_or(std::path::Path::new(".")),
        logfile.file_name().unwrap_or_default(),
    );
    let (writer, guard) = tracing_appender::non_blocking(appender);
    let _ = tracing_subscriber::registry()
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .with(fmt::layer().with_writer(writer).with_ansi(false))
        .try_init();
    guard
}

fn serve(input: impl BufRead, mut output: impl Write, ctx: &mut Ctx) -> Result<()> {
    for line in input.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if let Some(reply) = handle(ctx, &line) {
            writeln!(output, "{reply}")?;
            output.flush()?;
        }
    }
    Ok(())
}

fn error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message.into() } })
}

fn handle(ctx: &mut Ctx, line: &str) -> Option<Value> {
    let msg: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => return Some(error(Value::Null, -32700, format!("parse error: {e}"))),
    };
    let Some(method) = msg.get("method").and_then(Value::as_str) else {
        if msg.get("result").is_some() || msg.get("error").is_some() {
            return None;
        }
        let id = msg.get("id").cloned().unwrap_or(Value::Null);
        return Some(error(id, -32600, "invalid request"));
    };
    let id = msg.get("id").cloned()?;
    let params = msg.get("params").cloned().unwrap_or(json!({}));
    tracing::debug!(method, "mcp: request");
    let result = match method {
        "initialize" => Ok(initialize(&params)),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({
            "tools": tools::tools().iter().map(tools::Tool::definition).collect::<Vec<_>>()
        })),
        "tools/call" => call_tool(ctx, &params),
        _ => Err((-32601, format!("method not found: {method}"))),
    };
    Some(match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err((code, message)) => error(id, code, message),
    })
}

fn initialize(params: &Value) -> Value {
    let requested = params.get("protocolVersion").and_then(Value::as_str);
    let version = PROTOCOL_VERSIONS
        .iter()
        .find(|v| Some(**v) == requested)
        .unwrap_or(&PROTOCOL_VERSIONS[0]);
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": { "listChanged": false } },
        "serverInfo": { "name": "karazhan", "version": env!("CARGO_PKG_VERSION") },
    })
}

fn call_tool(ctx: &mut Ctx, params: &Value) -> Result<Value, (i64, String)> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or((-32602, "tools/call needs a string `name`".to_string()))?;
    let args = match params.get("arguments") {
        None | Some(Value::Null) => serde_json::Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => return Err((-32602, "`arguments` must be an object".into())),
    };
    let tool = tools::tools()
        .into_iter()
        .find(|t| t.name == name)
        .ok_or((-32602, format!("unknown tool: {name}")))?;
    let (text, is_error) = match (tool.call)(ctx, &args) {
        Ok(text) => (text, false),
        Err(e) => {
            tracing::info!(tool = name, "mcp: tool error: {}", e.text());
            if let ToolError::Internal(text) = &e {
                feedback::capture(ctx, name, &args, text);
            }
            (e.text().to_string(), true)
        }
    };
    Ok(json!({ "content": [{ "type": "text", "text": text }], "isError": is_error }))
}

#[cfg(test)]
mod tests {
    use super::resolve::tests::view;
    use super::tools::Daemon;
    use super::*;
    use crate::ipc::{ProjectInfo, WorktreeView};
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Fake {
        projects: Vec<ProjectInfo>,
        worktrees: Vec<WorktreeView>,
        sessions: std::collections::HashMap<PathBuf, Vec<u8>>,
        sent: Arc<Mutex<Vec<String>>>,
        down: Option<&'static str>,
    }

    impl Daemon for Fake {
        fn state(&mut self) -> Result<(Vec<ProjectInfo>, Vec<WorktreeView>)> {
            if let Some(sock) = self.down {
                anyhow::bail!("the karazhan daemon is not running (nothing listens on {sock})");
            }
            Ok((self.projects.clone(), self.worktrees.clone()))
        }
        fn rename(&mut self, path: &Path, name: &str) -> Result<()> {
            self.sent
                .lock()
                .unwrap()
                .push(format!("rename {} {name}", path.display()));
            Ok(())
        }
        fn create(
            &mut self,
            project: &str,
            slug: Option<String>,
            body: String,
            parent: Option<PathBuf>,
        ) -> Result<WorktreeView> {
            self.sent.lock().unwrap().push(format!(
                "create {project} {slug:?} {body} parent={parent:?}"
            ));
            Ok(view("/wt/core/kara-new", project, "Unnamed"))
        }
        fn remove(&mut self, path: &Path) -> Result<String> {
            self.sent
                .lock()
                .unwrap()
                .push(format!("remove {}", path.display()));
            Ok("removed".into())
        }
        fn sessions(&mut self) -> Result<std::collections::HashMap<PathBuf, Vec<u8>>> {
            Ok(self.sessions.clone())
        }
        fn send_prompt(&mut self, path: &Path, prompt: &str) -> Result<String> {
            if prompt == "refuse" {
                return Err(socket::DaemonRefused("claude is waiting for you".into()).into());
            }
            self.sent
                .lock()
                .unwrap()
                .push(format!("prompt {} {prompt}", path.display()));
            Ok("sent".into())
        }
        fn automations(&mut self) -> Result<Vec<crate::ipc::AutomationView>> {
            Ok(Vec::new())
        }
        fn run_automation(
            &mut self,
            name: &str,
            trigger: crate::scheduler::trigger::Trigger,
        ) -> Result<crate::ipc::AutomationOutcome> {
            self.sent
                .lock()
                .unwrap()
                .push(format!("run {name} {trigger:?}"));
            Ok(crate::ipc::AutomationOutcome::Started)
        }
    }

    fn ctx(self_path: Option<&str>) -> (Ctx, Arc<Mutex<Vec<String>>>) {
        let fake = Fake {
            projects: vec![ProjectInfo {
                name: "core".into(),
                path: "/repo/core".into(),
            }],
            worktrees: vec![
                view("/repo/core", "core", "Unnamed"),
                view(
                    "/wt/core/kara-1a2b3c4d-0000-4000-8000-000000000000",
                    "core",
                    "Fix login",
                ),
            ],
            sessions: [(
                PathBuf::from("/wt/core/kara-1a2b3c4d-0000-4000-8000-000000000000"),
                vec![2],
            )]
            .into(),
            ..Fake::default()
        };
        let sent = Arc::clone(&fake.sent);
        let ctx = Ctx {
            daemon: Box::new(fake),
            self_path: self_path.map(PathBuf::from),
            cwd: None,
            config_path: None,
            feedback: None,
        };
        (ctx, sent)
    }

    fn call(ctx: &mut Ctx, req: Value) -> Value {
        handle(ctx, &req.to_string()).expect("a reply")
    }

    #[test]
    fn initialize_echoes_a_supported_version_else_offers_the_latest() {
        let (mut c, _) = ctx(None);
        let init = |v: &str| json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":v,"capabilities":{},"clientInfo":{"name":"t","version":"0"}}});
        let r = call(&mut c, init("2025-06-18"));
        assert_eq!(r["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(r["result"]["serverInfo"]["name"], "karazhan");
        assert!(r["result"]["capabilities"]["tools"].is_object());
        let r = call(&mut c, init("1999-01-01"));
        assert_eq!(r["result"]["protocolVersion"], PROTOCOL_VERSIONS[0]);
    }

    #[test]
    fn notifications_and_responses_get_no_reply() {
        let (mut c, _) = ctx(None);
        assert_eq!(
            handle(
                &mut c,
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#
            ),
            None
        );
        assert_eq!(
            handle(
                &mut c,
                r#"{"jsonrpc":"2.0","method":"tools/call","params":{}}"#
            ),
            None
        );
        assert_eq!(
            handle(&mut c, r#"{"jsonrpc":"2.0","id":3,"result":{}}"#),
            None
        );
    }

    #[test]
    fn protocol_errors_use_json_rpc_codes() {
        let (mut c, _) = ctx(None);
        assert_eq!(
            handle(&mut c, "{not json").unwrap()["error"]["code"],
            -32700
        );
        assert_eq!(
            call(&mut c, json!({"jsonrpc":"2.0","id":1,"method":"nope"}))["error"]["code"],
            -32601
        );
        let bad = [
            json!({}),
            json!({"name": 3}),
            json!({"name": "list_projects", "arguments": [1]}),
            json!({"name": "no_such_tool"}),
        ];
        for params in bad {
            let r = call(
                &mut c,
                json!({"jsonrpc":"2.0","id":"x","method":"tools/call","params":params}),
            );
            assert_eq!(r["error"]["code"], -32602, "{r}");
            assert_eq!(r["id"], "x");
        }
        let r = call(&mut c, json!({"jsonrpc":"2.0","id":2,"method":"ping"}));
        assert_eq!(r["result"], json!({}));
    }

    #[test]
    fn tool_failures_are_is_error_results() {
        let (mut c, sent) = ctx(None);
        let r = call(
            &mut c,
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"remove_worktree","arguments":{"worktree":"core"}}}),
        );
        assert_eq!(r["result"]["isError"], true);
        assert!(r["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("root checkout"));
        let r = call(
            &mut c,
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"remove_worktree","arguments":{"worktree":"Fix login"}}}),
        );
        assert!(r["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("terminal session(s) 2 are open"));
        let r = call(
            &mut c,
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"new_worktree","arguments":{"project":"core","prompt":"a","body":"b"}}}),
        );
        assert!(r["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("exactly one"));
        assert!(sent.lock().unwrap().is_empty());
    }

    fn tool(ctx: &mut Ctx, name: &str, args: Value) -> (bool, String) {
        let r = call(
            ctx,
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":args}}),
        );
        let text = r["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_string();
        (r["result"]["isError"] == true, text)
    }

    #[test]
    fn send_prompt_refuses_self_running_and_empty_prompts() {
        let me = "/wt/core/kara-1a2b3c4d-0000-4000-8000-000000000000";
        let (mut c, sent) = ctx(Some(me));
        let (err, text) = tool(
            &mut c,
            "send_prompt",
            json!({"worktree":"self","prompt":"hi"}),
        );
        assert!(err && text.contains("own worktree"), "{text}");
        let (err, text) = tool(
            &mut c,
            "send_prompt",
            json!({"worktree":"core","prompt":"  "}),
        );
        assert!(err && text.contains("`prompt` is required"), "{text}");
        let (err, text) = tool(&mut c, "send_prompt", json!({"worktree":"core"}));
        assert!(err && text.contains("`prompt` is required"), "{text}");

        let mut running = view("/wt/core/busy", "core", "Busy");
        running.status = crate::worktree::WorktreeStatus::Running;
        let fake = Fake {
            worktrees: vec![running, view("/wt/core/free", "core", "Free")],
            ..Fake::default()
        };
        let sent2 = Arc::clone(&fake.sent);
        let mut c2 = Ctx {
            daemon: Box::new(fake),
            self_path: None,
            cwd: None,
            config_path: None,
            feedback: None,
        };
        let (err, text) = tool(
            &mut c2,
            "send_prompt",
            json!({"worktree":"Busy","prompt":"hi"}),
        );
        assert!(err && text.contains("running a turn"), "{text}");
        let (err, _) = tool(
            &mut c2,
            "send_prompt",
            json!({"worktree":"Free","prompt":"hi"}),
        );
        assert!(!err);
        assert!(sent.lock().unwrap().is_empty());
        assert_eq!(*sent2.lock().unwrap(), ["prompt /wt/core/free hi"]);
    }

    #[test]
    fn self_falls_back_to_the_worktree_holding_the_cwd() {
        let fake = Fake {
            worktrees: vec![
                view("/repo/core", "core", "Root"),
                view("/repo/core/.wt/nested", "core", "Nested"),
                view("/wt/core/kara-x", "core", "Linked"),
            ],
            ..Fake::default()
        };
        let mut c = Ctx {
            daemon: Box::new(fake),
            self_path: None,
            cwd: Some("/repo/core/.wt/nested/src".into()),
            config_path: None,
            feedback: None,
        };
        let (_, text) = tool(&mut c, "whoami", json!({}));
        assert!(text.contains("Nested"), "{text}");
        let (err, text) = tool(
            &mut c,
            "send_prompt",
            json!({"worktree":"Nested","prompt":"hi"}),
        );
        assert!(err && text.contains("own worktree"), "{text}");

        c.cwd = Some("/repo/core".into());
        assert!(tool(&mut c, "whoami", json!({})).1.contains("Root"));
        c.cwd = Some("/repo/core-other".into());
        assert_eq!(tool(&mut c, "whoami", json!({})).1, resolve::NOT_INSIDE);
        c.self_path = Some("/wt/core/kara-x".into());
        assert!(
            tool(&mut c, "whoami", json!({})).1.contains("Linked"),
            "env wins"
        );
    }

    #[test]
    fn new_worktree_records_the_caller_as_parent() {
        let me = "/wt/core/kara-1a2b3c4d-0000-4000-8000-000000000000";
        let (mut c, sent) = ctx(None);
        tool(&mut c, "new_worktree", json!({"project":"core","body":"a"}));
        c.self_path = Some("/wt/core/kara-gone".into());
        tool(&mut c, "new_worktree", json!({"project":"core","body":"b"}));
        c.self_path = None;
        c.cwd = Some(format!("{me}/src").into());
        tool(&mut c, "new_worktree", json!({"project":"core","body":"c"}));
        assert_eq!(
            *sent.lock().unwrap(),
            [
                "create core None a parent=None".to_string(),
                "create core None b parent=None".to_string(),
                format!("create core None c parent=Some({me:?})"),
            ],
            "only a worktree the daemon knows becomes the parent"
        );
    }

    #[test]
    fn list_and_get_show_parent_and_children() {
        let me = "/wt/core/kara-1a2b3c4d-0000-4000-8000-000000000000";
        let mut child = view("/wt/core/kara-child", "core", "Child");
        child.parent = Some(me.into());
        let fake = Fake {
            worktrees: vec![view(me, "core", "Fix login"), child],
            ..Fake::default()
        };
        let mut c = Ctx {
            daemon: Box::new(fake),
            self_path: None,
            cwd: None,
            config_path: None,
            feedback: None,
        };
        let (_, list) = tool(&mut c, "list_worktrees", json!({}));
        let lines: Vec<&str> = list.lines().collect();
        assert!(
            lines[0].contains("Fix login") && lines[0].contains("children=1"),
            "{list}"
        );
        assert_eq!(lines[4], format!("  parent: {me}"), "{list}");
        let (_, get) = tool(&mut c, "get_worktree", json!({"worktree": me}));
        assert!(
            get.contains("children=1") && !get.contains("parent:"),
            "{get}"
        );
        let (_, get) = tool(&mut c, "get_worktree", json!({"worktree": "Child"}));
        assert!(get.contains(&format!("parent: {me}")), "{get}");
    }

    #[test]
    fn automation_edits_write_the_config_and_never_echo_when() {
        let dir = tempfile::tempdir().unwrap();
        let prompts = dir.path().join("core/.karazhan/prompts");
        std::fs::create_dir_all(&prompts).unwrap();
        std::fs::write(
            prompts.join("scout.md"),
            "+++\ntitle = \"Scout\"\n+++\nlook\n",
        )
        .unwrap();
        let config = dir.path().join("config.toml");
        std::fs::write(&config, "# mine\npoll_interval_secs = 45\n").unwrap();
        let fake = Fake {
            projects: vec![ProjectInfo {
                name: "core".into(),
                path: dir.path().join("core"),
            }],
            ..Fake::default()
        };
        let mut c = Ctx {
            daemon: Box::new(fake),
            self_path: None,
            cwd: None,
            config_path: Some(config.clone()),
            feedback: None,
        };
        let secret = "curl -sf https://ci.internal.example/health";
        let (err, text) = tool(
            &mut c,
            "add_automation",
            json!({
                "name": "scout", "project": "core", "prompt": "scout", "at": ["09:00"], "when": secret
            }),
        );
        assert!(!err, "{text}");
        assert!(
            text.contains("gated by a `when` check") && text.contains("within 30s"),
            "{text}"
        );
        assert!(!text.contains("ci.internal.example"), "{text}");
        let saved = std::fs::read_to_string(&config).unwrap();
        assert!(saved.starts_with("# mine\npoll_interval_secs = 45\n") && saved.contains(secret));

        let (err, text) = tool(
            &mut c,
            "update_automation",
            json!({"name": "scout", "days": ["sat", "sun"]}),
        );
        assert!(
            !err && text.contains("schedule=weekends at 09:00"),
            "{text}"
        );
        assert!(!text.contains("ci.internal.example"), "{text}");

        let (err, text) = tool(
            &mut c,
            "update_automation",
            json!({"name": "scout", "project": "web"}),
        );
        assert!(err && text.contains("unknown project `web`"), "{text}");
        let (err, text) = tool(
            &mut c,
            "add_automation",
            json!({
                "name": "other", "project": "core", "prompt": "nope", "at": ["09:00"]
            }),
        );
        assert!(err && text.contains("no prompt `nope`"), "{text}");
        assert!(std::fs::read_to_string(&config)
            .unwrap()
            .contains("project = \"core\""));

        let (err, text) = tool(&mut c, "list_automations", json!({}));
        assert!(!err && !text.contains("ci.internal.example"), "{text}");

        let (err, text) = tool(&mut c, "remove_automation", json!({"name": "scout"}));
        assert!(!err && text.contains("removed"), "{text}");
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            "# mine\npoll_interval_secs = 45\n"
        );
    }

    #[test]
    fn list_prompts_reads_each_project_library() {
        let dir = tempfile::tempdir().unwrap();
        let prompts = dir.path().join("core/.karazhan/prompts");
        std::fs::create_dir_all(&prompts).unwrap();
        std::fs::write(
            prompts.join("fix-ci.md"),
            "+++\ntitle = \"Fix CI\"\n+++\n\nFix it.\n",
        )
        .unwrap();
        let fake = Fake {
            projects: vec![
                ProjectInfo {
                    name: "core".into(),
                    path: dir.path().join("core"),
                },
                ProjectInfo {
                    name: "web".into(),
                    path: dir.path().join("web"),
                },
            ],
            ..Fake::default()
        };
        let mut c = Ctx {
            daemon: Box::new(fake),
            self_path: None,
            cwd: None,
            config_path: None,
            feedback: None,
        };
        let (err, text) = tool(&mut c, "list_prompts", json!({}));
        assert!(!err);
        assert_eq!(text, "core (1 prompts)\n- fix-ci: Fix CI\nweb (0 prompts)");
        let (err, text) = tool(&mut c, "list_prompts", json!({"project":"nope"}));
        assert!(err && text.contains("unknown project"), "{text}");
        let (err, text) = tool(&mut c, "run_automation", json!({"name": 3}));
        assert!(err && text.contains("must be a string"), "{text}");
        let (err, text) = tool(&mut c, "run_automation", json!({"name": "scout"}));
        assert!(!err && text.contains("scout: started"), "{text}");
    }

    #[test]
    fn run_automation_passes_input_and_key_and_caps_the_input() {
        let (mut c, sent) = ctx(None);
        let (err, text) = tool(
            &mut c,
            "run_automation",
            json!({"name": "reply", "input": "secret-msg", "key": "t1"}),
        );
        assert!(!err && text.contains("reply: started"), "{text}");
        assert!(!text.contains("secret-msg"), "{text}");
        let big = "a".repeat(crate::scheduler::trigger::MAX_INPUT + 1);
        let (err, text) = tool(
            &mut c,
            "run_automation",
            json!({"name": "reply", "input": big}),
        );
        assert!(err && text.contains("64 KiB"), "{text}");
        assert_eq!(
            *sent.lock().unwrap(),
            [r#"run reply Trigger { input: Some("secret-msg"), key: Some("t1") }"#]
        );
    }

    #[test]
    fn internal_failures_are_captured_and_refusals_are_not() {
        let me = "/wt/core/kara-1a2b3c4d-0000-4000-8000-000000000000";
        let dir = tempfile::tempdir().unwrap();
        let (mut c, _) = ctx(Some(me));
        c.feedback = Some(crate::feedback::Store::in_dir(dir.path()));
        let inbox = crate::feedback::Store::in_dir(dir.path());

        let (err, _) = tool(&mut c, "remove_worktree", json!({"worktree": "core"}));
        assert!(err);
        let (err, text) = tool(
            &mut c,
            "send_prompt",
            json!({"worktree": "core", "prompt": "refuse"}),
        );
        assert!(
            err && text == "the daemon reported: claude is waiting for you",
            "{text}"
        );
        let (err, _) = tool(&mut c, "get_worktree", json!({"worktree": "nope"}));
        assert!(err);
        assert!(
            inbox.entries().unwrap().is_empty(),
            "refusals are the agent's business"
        );

        for sock in ["/run/a/k.sock", "/run/b/k.sock"] {
            let fake = Fake {
                down: Some(sock),
                ..Fake::default()
            };
            c.daemon = Box::new(fake);
            let (err, _) = tool(&mut c, "list_worktrees", json!({}));
            assert!(err);
        }
        let entries = inbox.entries().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].source, crate::feedback::Source::Auto);
        assert_eq!(entries[0].tool.as_deref(), Some("list_worktrees"));
        assert_eq!(entries[0].worktree.as_deref(), Some(me));
        assert_eq!(
            entries[0].key(),
            entries[1].key(),
            "paths do not split the key"
        );
        assert!(entries[1].details.contains("/run/b/"));

        let when = "curl -sf https://ci.internal.example/health";
        let args = json!({"when": when}).as_object().unwrap().clone();
        feedback::capture(
            &c,
            "add_automation",
            &args,
            &format!("cannot run {when}: `when` exited with status 6: curl: ci.internal.example"),
        );
        let saved = std::fs::read_to_string(dir.path().join("feedback.jsonl")).unwrap();
        assert!(!saved.contains("ci.internal.example"), "{saved}");
    }

    #[test]
    fn send_feedback_records_context_and_list_feedback_dedupes() {
        let me = "/wt/core/kara-1a2b3c4d-0000-4000-8000-000000000000";
        let dir = tempfile::tempdir().unwrap();
        let (mut c, _) = ctx(Some(me));
        let (err, text) = tool(&mut c, "list_feedback", json!({}));
        assert!(err && text.contains("XDG_STATE_HOME"), "{text}");
        c.feedback = Some(crate::feedback::Store::in_dir(dir.path()));

        let report = json!({"kind": "friction", "title": "get_worktree hides CI", "details": "had to run gh", "tool": "get_worktree"});
        let (err, text) = tool(
            &mut c,
            "send_feedback",
            json!({"kind": "rant", "title": "t", "details": "d"}),
        );
        assert!(err && text.contains("unknown kind `rant`"), "{text}");
        let (err, text) = tool(
            &mut c,
            "send_feedback",
            json!({"kind": "bug", "title": " ", "details": "d"}),
        );
        assert!(err && text.contains("`title` is required"), "{text}");
        let (err, text) = tool(&mut c, "send_feedback", report.clone());
        assert!(!err && text.contains("reported 1 time(s)"), "{text}");
        c.daemon = Box::new(Fake {
            down: Some("/s"),
            ..Fake::default()
        });
        let (err, text) = tool(&mut c, "send_feedback", report);
        assert!(!err && text.contains("reported 2 time(s)"), "{text}");

        let entries = crate::feedback::Store::in_dir(dir.path())
            .entries()
            .unwrap();
        assert_eq!(entries[0].project.as_deref(), Some("core"));
        assert_eq!(entries[0].worktree.as_deref(), Some(me));
        assert_eq!(
            entries[1].project, None,
            "daemon down: worktree from the env only"
        );
        assert_eq!(entries[1].worktree.as_deref(), Some(me));
        assert_eq!(entries[0].karazhan_version, env!("CARGO_PKG_VERSION"));

        let (err, text) = tool(&mut c, "list_feedback", json!({"include_triaged": "yes"}));
        assert!(err && text.contains("boolean"), "{text}");
        let (err, text) = tool(&mut c, "list_feedback", json!({}));
        assert!(!err, "{text}");
        assert!(
            text.contains("friction 2x [get_worktree] \"get_worktree hides CI\""),
            "{text}"
        );
    }

    #[test]
    fn serves_a_session_over_stdio() {
        let me = "/wt/core/kara-1a2b3c4d-0000-4000-8000-000000000000";
        let (mut c, sent) = ctx(Some(me));
        let input = [
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"list_worktrees","arguments":{"status":"idle"}}}),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"whoami"}}),
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"rename_worktree","arguments":{"name":"Fix auth"}}}),
            json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"remove_worktree","arguments":{"worktree":"self"}}}),
            json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"new_worktree","arguments":{"project":"core","body":"do it"}}}),
            json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"list_projects"}}),
        ]
        .map(|v| v.to_string())
        .join("\n");
        let mut out = Vec::new();
        serve(input.as_bytes(), &mut out, &mut c).unwrap();
        let replies: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(
            replies
                .iter()
                .map(|r| r["id"].as_i64().unwrap())
                .collect::<Vec<_>>(),
            [1, 2, 3, 4, 5, 6, 7, 8]
        );
        let text = |i: usize| {
            replies[i]["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_string()
        };
        assert_eq!(replies[1]["result"]["tools"].as_array().unwrap().len(), 16);
        assert!(
            text(2).contains("Fix login") && text(2).contains("kara-1a2b3c4d"),
            "{}",
            text(2)
        );
        assert!(text(3).contains(me));
        assert!(text(4).contains("Fix auth"));
        assert_eq!(replies[5]["result"]["isError"], true);
        assert!(text(5).contains("this session"));
        assert!(text(6).contains("kara-new"));
        assert!(text(7).contains("core (2 worktrees)"));
        assert_eq!(
            *sent.lock().unwrap(),
            [
                format!("rename {me} Fix auth"),
                format!("create core None do it parent=Some({me:?})")
            ]
        );
    }
}
