use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::UnixStream;

use super::tools::Daemon;
use crate::ipc::{
    self, AutomationOutcome, AutomationView, ClientMsg, HandshakeReq, HandshakeResp, ProjectInfo,
    SupervisorMsg, WorktreeView, PROTOCOL_VERSION,
};
use crate::scheduler::trigger::Trigger;
use crate::worktree::WorktreeStatus;

#[derive(Debug, thiserror::Error)]
#[error("the daemon reported: {0}")]
pub struct DaemonRefused(pub String);

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);

/// DISCLAIMER: unlike `client::connect`, this never starts or restarts the
/// daemon, because a restart ends every terminal session, including the one
/// whose Claude is calling this server.
pub struct Socket {
    rt: tokio::runtime::Runtime,
    path: PathBuf,
}

struct Conn {
    read: OwnedReadHalf,
    write: OwnedWriteHalf,
    projects: Vec<ProjectInfo>,
    worktrees: Vec<WorktreeView>,
}

impl Socket {
    pub fn new(path: PathBuf) -> Result<Self> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        Ok(Self { rt, path })
    }

    fn request<T>(
        &self,
        msg: ClientMsg,
        wait: Duration,
        mut done: impl FnMut(&[WorktreeView], &SupervisorMsg) -> Option<Result<T>>,
    ) -> Result<Option<T>> {
        self.rt.block_on(async {
            let mut conn = attach(&self.path).await?;
            ipc::write_frame_async(&mut conn.write, &msg).await?;
            let wait_for_reply = async {
                loop {
                    let reply: SupervisorMsg = ipc::read_frame_async(&mut conn.read).await?;
                    if let Some(r) = done(&conn.worktrees, &reply) {
                        return r;
                    }
                }
            };
            match tokio::time::timeout(wait, wait_for_reply).await {
                Ok(r) => r.map(Some),
                Err(_) => Ok(None),
            }
        })
    }
}

async fn attach(path: &Path) -> Result<Conn> {
    let stream = match UnixStream::connect(path).await {
        Ok(s) => s,
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused) => {
            bail!(
                "the karazhan daemon is not running (nothing listens on {}); open karazhan to start it",
                path.display()
            )
        }
        Err(e) => bail!(
            "cannot reach the karazhan daemon at {}: {e}",
            path.display()
        ),
    };
    let (mut read, mut write) = stream.into_split();
    ipc::write_frame_async(
        &mut write,
        &HandshakeReq {
            protocol: PROTOCOL_VERSION,
            client_pid: std::process::id(),
        },
    )
    .await?;
    let reply = tokio::time::timeout(HANDSHAKE_TIMEOUT, ipc::read_frame_async(&mut read))
        .await
        .map_err(|_| anyhow!("the karazhan daemon did not answer the handshake in time"))?;
    let mismatch = |daemon: String| {
        anyhow!(
            "the karazhan daemon speaks protocol {daemon}, this binary speaks v{PROTOCOL_VERSION}; \
             it needs a restart, which ends its terminal sessions, so this server leaves that to you"
        )
    };
    match reply {
        Ok(HandshakeResp::Ok {
            projects,
            worktrees,
            ..
        }) => Ok(Conn {
            read,
            write,
            projects,
            worktrees,
        }),
        Ok(HandshakeResp::ProtocolMismatch { supervisor }) => {
            Err(mismatch(format!("v{supervisor}")))
        }
        Err(e) => Err(mismatch(format!("an older version ({e})"))),
    }
}

impl Daemon for Socket {
    fn state(&mut self) -> Result<(Vec<ProjectInfo>, Vec<WorktreeView>)> {
        self.rt.block_on(async {
            let c = attach(&self.path).await?;
            Ok((c.projects, c.worktrees))
        })
    }

    fn rename(&mut self, path: &Path, name: &str) -> Result<()> {
        let renamed = self.request(
            ClientMsg::SetWorktreeName {
                worktree_path: path.to_path_buf(),
                name: name.to_string(),
            },
            Duration::from_secs(10),
            |_, m| match m {
                SupervisorMsg::Snapshot { worktrees, .. }
                    if worktrees.iter().any(|v| v.path == path && v.name == name) =>
                {
                    Some(Ok(()))
                }
                _ => None,
            },
        )?;
        renamed.ok_or_else(|| anyhow!("the daemon did not confirm the rename within 10s"))
    }

    fn create(
        &mut self,
        project: &str,
        prompt_slug: Option<String>,
        body: String,
        parent: Option<PathBuf>,
    ) -> Result<WorktreeView> {
        let created = self.request(
            ClientMsg::NewWorktree {
                project: project.to_string(),
                prompt_slug,
                prompt_body: Some(body),
                parent,
            },
            Duration::from_secs(120),
            |before, m| match m {
                SupervisorMsg::Snapshot { worktrees, .. } => worktrees
                    .iter()
                    .find(|v| v.project == project && !before.iter().any(|b| b.path == v.path))
                    .map(|v| Ok(v.clone())),
                SupervisorMsg::Error {
                    worktree_path: None,
                    message,
                } => Some(Err(DaemonRefused(message.clone()).into())),
                _ => None,
            },
        )?;
        created.ok_or_else(|| {
            anyhow!("no new worktree appeared within 120s; check list_worktrees before retrying")
        })
    }

    /// DISCLAIMER: the daemon writes a `TermSessions` per worktree with live
    /// sessions right after the handshake, before it reads any command, so the
    /// side-effect-free `ListAutomations` reply marks the end of that list.
    fn sessions(&mut self) -> Result<HashMap<PathBuf, Vec<u8>>> {
        let mut sessions = HashMap::new();
        let done = self.request(
            ClientMsg::ListAutomations,
            Duration::from_secs(10),
            |_, m| match m {
                SupervisorMsg::TermSessions {
                    worktree_path,
                    slots,
                    ..
                } => {
                    sessions.insert(worktree_path.clone(), slots.clone());
                    None
                }
                SupervisorMsg::Automations { .. } => Some(Ok(())),
                _ => None,
            },
        )?;
        done.ok_or_else(|| anyhow!("the daemon did not list its terminal sessions within 10s"))?;
        Ok(sessions)
    }

    fn send_prompt(&mut self, path: &Path, prompt: &str) -> Result<String> {
        let running = self.request(
            ClientMsg::RunPrompt {
                worktree_path: path.to_path_buf(),
                prompt: prompt.to_string(),
            },
            Duration::from_secs(5),
            |_, m| match m {
                SupervisorMsg::StatusChanged {
                    worktree_path,
                    status: WorktreeStatus::Running,
                    ..
                } if worktree_path == path => Some(Ok(())),
                SupervisorMsg::Error {
                    worktree_path: Some(p),
                    message,
                } if p == path => Some(Err(DaemonRefused(message.clone()).into())),
                _ => None,
            },
        )?;
        Ok(match running {
            Some(()) => format!("sent; the agent in {} is running", path.display()),
            None => format!(
                "sent to {}, but it did not report a running turn within 5s; check get_worktree",
                path.display()
            ),
        })
    }

    fn automations(&mut self) -> Result<Vec<AutomationView>> {
        let list = self.request(
            ClientMsg::ListAutomations,
            Duration::from_secs(10),
            |_, m| match m {
                SupervisorMsg::Automations { automations } => Some(Ok(automations.clone())),
                _ => None,
            },
        )?;
        list.ok_or_else(|| anyhow!("the daemon did not list its automations within 10s"))
    }

    fn run_automation(&mut self, name: &str, trigger: Trigger) -> Result<AutomationOutcome> {
        let outcome = self.request(
            ClientMsg::RunAutomation {
                name: name.to_string(),
                input: trigger.input,
                key: trigger.key,
            },
            Duration::from_secs(300),
            |_, m| match m {
                SupervisorMsg::AutomationRun { name: n, outcome } if n == name => {
                    Some(Ok(outcome.clone()))
                }
                _ => None,
            },
        )?;
        outcome.ok_or_else(|| anyhow!("the daemon did not report the run within 300s"))
    }

    fn remove(&mut self, path: &Path) -> Result<String> {
        let done = self.request(
            ClientMsg::RemoveWorktree {
                path: path.to_path_buf(),
                force: true,
            },
            Duration::from_secs(60),
            |_, m| match m {
                SupervisorMsg::Snapshot { worktrees, .. }
                    if !worktrees.iter().any(|v| v.path == path) =>
                {
                    Some(Ok(()))
                }
                SupervisorMsg::StatusChanged {
                    worktree_path,
                    status: WorktreeStatus::Error,
                    summary,
                    ..
                } if worktree_path == path => Some(Err(anyhow!(
                    "remove failed: {}",
                    summary.as_deref().unwrap_or("unknown error")
                ))),
                SupervisorMsg::Error {
                    worktree_path: Some(p),
                    message,
                } if p == path => Some(Err(DaemonRefused(message.clone()).into())),
                _ => None,
            },
        )?;
        Ok(match done {
            Some(()) => format!("removed {}", path.display()),
            None => format!(
                "removal of {} is still running after 60s; it continues in the daemon",
                path.display()
            ),
        })
    }
}
