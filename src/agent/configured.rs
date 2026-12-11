//! Project-config-driven agent backend.
//!
//! [`ConfiguredBackend`] reads the invocation recipe from [`AgentConfig`] and
//! assembles the argv via [`AgentConfig::build_args`].  It is a drop-in
//! replacement for the old `ClaudeCodeBackend` and supersedes it exactly when
//! the default [`AgentConfig`] is used.
//!
//! Spawned as:
//! ```text
//! command  args...  [prompt_arg]  prompt
//! ```
//! stdout/stderr are piped (never inherited) so agent output cannot corrupt
//! the TUI; the [`session`](super::session) runner consumes stdout for status.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result};
use tokio::process::Command;

use crate::project_config::{AgentConfig, AgentSettings};

use super::{AgentBackend, SessionHandle};

/// Backend driven by a project-scoped [`AgentConfig`].
pub struct ConfiguredBackend {
    pub agent: AgentConfig,
    /// Where to write each worktree's `--mcp-config` file; `None` passes none.
    pub mcp: Option<McpInject>,
}

/// The karazhan MCP server handed to every real `claude` karazhan starts.
#[derive(Clone)]
pub struct McpInject {
    /// Directory holding the per-worktree config files (`<dir>/mcp/`).
    pub dir: PathBuf,
    /// The karazhan executable the server runs as (`<exe> mcp`).
    pub exe: PathBuf,
}

/// Whether `command` is Claude Code (bare name or a path ending in `claude`).
pub fn is_claude(command: &str) -> bool {
    Path::new(command)
        .file_name()
        .is_some_and(|n| n == "claude")
}

/// `<dir>/mcp/<folder>-<hash of the full path>.json`: readable, and two
/// projects' root checkouts sharing a folder name still get separate files.
pub fn mcp_config_path(dir: &Path, worktree: &Path) -> PathBuf {
    let mut h = DefaultHasher::new();
    worktree.hash(&mut h);
    let folder = worktree
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    dir.join("mcp")
        .join(format!("{folder}-{:016x}.json", h.finish()))
}

/// `--mcp-config` content: a `karazhan` stdio server that knows its worktree.
pub fn mcp_config(exe: &Path, worktree: &Path) -> serde_json::Value {
    serde_json::json!({ "mcpServers": { "karazhan": {
        "type": "stdio",
        "command": exe,
        "args": ["mcp"],
        "env": { "KARAZHAN_WORKTREE": worktree },
    }}})
}

/// Write `worktree`'s MCP config under `dir` and return its path.
pub fn write_mcp_config(dir: &Path, exe: &Path, worktree: &Path) -> std::io::Result<PathBuf> {
    let file = mcp_config_path(dir, worktree);
    let content = mcp_config(exe, worktree).to_string();
    // DISCLAIMER: only on change, a claude starting in this worktree may be reading it.
    if std::fs::read(&file).ok().as_deref() != Some(content.as_bytes()) {
        std::fs::create_dir_all(dir.join("mcp"))?;
        std::fs::write(&file, content)?;
    }
    Ok(file)
}

impl ConfiguredBackend {
    fn tuned(&self, settings: &AgentSettings) -> Self {
        Self {
            agent: settings.apply(&self.agent),
            mcp: self.mcp.clone().filter(|_| settings.karazhan_mcp),
        }
    }

    /// argv after `command`: the MCP config first (`--mcp-config` takes several
    /// values, so it must be followed by a flag, never the prompt), then
    /// [`AgentConfig::build_args`].
    fn argv(
        &self,
        worktree_path: &Path,
        resume: bool,
        session_id: Option<&str>,
        prompt: &str,
    ) -> Result<Vec<String>> {
        let mut out = Vec::new();
        if let Some(mcp) = self.mcp.as_ref().filter(|_| is_claude(&self.agent.command)) {
            let file = write_mcp_config(&mcp.dir, &mcp.exe, worktree_path)
                .context("failed to write the karazhan MCP config")?;
            out.push("--mcp-config".to_string());
            out.push(file.to_string_lossy().into_owned());
        }
        out.extend(self.agent.build_args(resume, session_id, prompt));
        Ok(out)
    }

    /// The [`Command`] shared by `start` / `continue_session`.
    fn command(&self, worktree_path: &Path, args: Vec<String>) -> Command {
        let mut cmd = Command::new(&self.agent.command);
        cmd.args(args)
            .current_dir(worktree_path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        cmd
    }
}

#[async_trait::async_trait]
impl AgentBackend for ConfiguredBackend {
    async fn start(&self, worktree_path: &Path, prompt: &str) -> Result<SessionHandle> {
        let mut cmd = self.command(
            worktree_path,
            self.argv(worktree_path, false, None, prompt)?,
        );

        tracing::info!(
            worktree = %worktree_path.display(),
            "spawning agent session ({} ...)",
            self.agent.command
        );

        let child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn `{}`", self.agent.command))?;

        Ok(SessionHandle {
            worktree_path: worktree_path.to_path_buf(),
            child: Some(child),
            sim: None,
        })
    }

    async fn continue_session(
        &self,
        worktree_path: &Path,
        session_id: Option<&str>,
        prompt: &str,
    ) -> Result<SessionHandle> {
        let mut cmd = self.command(
            worktree_path,
            self.argv(worktree_path, true, session_id, prompt)?,
        );

        tracing::info!(
            worktree = %worktree_path.display(),
            "continuing agent session ({} ...)",
            self.agent.command
        );

        let child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn `{}`", self.agent.command))?;

        Ok(SessionHandle {
            worktree_path: worktree_path.to_path_buf(),
            child: Some(child),
            sim: None,
        })
    }

    fn with_settings(&self, settings: &AgentSettings) -> Option<std::sync::Arc<dyn AgentBackend>> {
        Some(std::sync::Arc::new(self.tuned(settings)))
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// Verify the assembled argv for a fresh session using the default config
    /// (mirrors the old ClaudeCodeBackend invocation exactly).
    #[test]
    fn default_config_fresh_argv() {
        let agent = AgentConfig::default();
        let args = agent.build_args(false, None, "do the thing");
        assert_eq!(
            args,
            vec![
                "--output-format",
                "stream-json",
                "--verbose",
                "-p",
                "do the thing",
            ]
        );
    }

    /// Verify the assembled argv for a resumed session using the default config.
    #[test]
    fn default_config_continue_argv() {
        let agent = AgentConfig::default();
        let args = agent.build_args(true, None, "keep going");
        assert_eq!(
            args,
            vec![
                "-c",
                "--output-format",
                "stream-json",
                "--verbose",
                "-p",
                "keep going",
            ]
        );
    }

    /// A custom config with positional prompt (no prompt_arg).
    #[test]
    fn custom_config_positional_prompt() {
        let agent = AgentConfig {
            command: "myagent".to_string(),
            args: vec!["--json".to_string(), "--verbose".to_string()],
            prompt_arg: None,
            continue_args: vec!["--resume".to_string(), "--json".to_string()],
        };
        let fresh = agent.build_args(false, None, "fresh prompt");
        assert_eq!(fresh, vec!["--json", "--verbose", "fresh prompt"]);

        let resume = agent.build_args(true, None, "resume prompt");
        assert_eq!(resume, vec!["--resume", "--json", "resume prompt"]);
    }

    fn backend(command: &str, dir: &Path) -> ConfiguredBackend {
        ConfiguredBackend {
            agent: AgentConfig {
                command: command.to_string(),
                ..AgentConfig::default()
            },
            mcp: Some(McpInject {
                dir: dir.to_path_buf(),
                exe: PathBuf::from("/my bin/karazhan"),
            }),
        }
    }

    #[test]
    fn claude_gets_the_mcp_config_first() {
        let tmp = tempfile::tempdir().unwrap();
        let wt = Path::new("/w/it's here");
        let file = mcp_config_path(tmp.path(), wt);
        let fresh = backend("/opt/claude", tmp.path())
            .argv(wt, false, None, "go")
            .unwrap();
        assert_eq!(
            fresh[..3],
            ["--mcp-config", &*file.to_string_lossy(), "--output-format"]
        );
        let resumed = backend("claude", tmp.path())
            .argv(wt, true, Some("ID"), "go")
            .unwrap();
        assert_eq!(
            resumed[..3],
            ["--mcp-config", &*file.to_string_lossy(), "--resume"]
        );

        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        let server = &v["mcpServers"]["karazhan"];
        assert_eq!(server["type"], "stdio");
        assert_eq!(server["command"], "/my bin/karazhan");
        assert_eq!(server["args"], serde_json::json!(["mcp"]));
        assert_eq!(server["env"]["KARAZHAN_WORKTREE"], "/w/it's here");
    }

    #[test]
    fn other_agents_get_no_mcp_config() {
        let tmp = tempfile::tempdir().unwrap();
        let args = backend("codex", tmp.path())
            .argv(Path::new("/w/a"), false, None, "go")
            .unwrap();
        assert!(!args.iter().any(|a| a == "--mcp-config"));
        assert!(!tmp.path().join("mcp").exists());
    }

    #[test]
    fn settings_replace_args_and_can_drop_the_mcp_config() {
        let tmp = tempfile::tempdir().unwrap();
        let base = backend("claude", tmp.path());
        let wt = Path::new("/w/locked");
        let settings = AgentSettings {
            args: Some(vec!["--permission-mode".into(), "plan".into()]),
            continue_args: None,
            karazhan_mcp: false,
        };
        assert!(base.with_settings(&settings).is_some());
        let tuned = base.tuned(&settings);
        assert_eq!(
            tuned.argv(wt, false, None, "go").unwrap(),
            ["--permission-mode", "plan", "-p", "go"]
        );
        assert_eq!(
            tuned.argv(wt, true, Some("ID"), "go").unwrap(),
            [
                "--resume",
                "ID",
                "--output-format",
                "stream-json",
                "--verbose",
                "-p",
                "go"
            ]
        );
        assert!(!tmp.path().join("mcp").exists());

        let kept = AgentSettings {
            karazhan_mcp: true,
            ..settings
        };
        assert_eq!(
            base.tuned(&kept).argv(wt, false, None, "go").unwrap()[0],
            "--mcp-config"
        );
    }

    #[test]
    fn mcp_config_path_is_per_worktree() {
        let dir = Path::new("/k");
        let a = mcp_config_path(dir, Path::new("/one/core"));
        assert_eq!(a, mcp_config_path(dir, Path::new("/one/core")));
        assert_ne!(a, mcp_config_path(dir, Path::new("/two/core")));
        assert!(a.to_string_lossy().starts_with("/k/mcp/core-"));
    }
}
