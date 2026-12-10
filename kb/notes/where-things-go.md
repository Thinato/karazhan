---
title: Each area label owns a fixed set of files; parallel work stays inside its area
tags: [infrastructure, layout]
---
# Where things go

## Context
Planning a change, or splitting a feature into issues that can be built in parallel without merge conflicts.

## Rule

| Area label | Files |
|---|---|
| `tui` | `src/app.rs`, `src/ui/*`, `src/commands.rs` (command registry + palette), `src/client.rs` (thin client to the daemon) |
| `daemon` | `src/daemon.rs`, `src/ipc.rs` (wire contract shared with the TUI), `src/main.rs` (process entry flags: `--supervisor`, `--watcher`, `--agent-event`, `--stop-*`) |
| `github` | `src/github/*`, `src/watcher.rs`, `src/watcher_proc.rs` (standalone `--watcher` process), `src/pr_status_store.rs` |
| `agent` | `src/agent/*` (backend trait, configured Claude backend, mock), `src/pty.rs` (daemon-owned terminal sessions) |
| `worktree` | `src/worktree/*`, `src/projects.rs` (global project registry) |
| `prompts` | `src/prompts/*`, `.karazhan/prompts/` |
| `hooks` | `src/hooks.rs` |
| `scheduler` | `src/scheduler/*` (new) |
| `mcp` | `src/mcp/*` (`karazhan mcp` stdio server: JSON-RPC in `mod.rs`, tool table in `tools.rs` (prompt and automation tools in `automations.rs`, config edits in `edit.rs`), worktree matching in `resolve.rs`, daemon socket in `socket.rs`) |
| config (shared) | `src/config.rs` (global `~/.config/karazhan/config.toml`), `src/project_config.rs` (`<repo>/.karazhan/config.toml`), `.karazhan/config.example.toml` |
| `infrastructure` | `.github/*`, `scripts/*`, `CONTRIBUTING.md`, `kb/notes/*`, `Cargo.toml` |

Hot spots: `src/daemon.rs`, `src/ipc.rs`, `src/app.rs`, `src/config.rs` and `Cargo.toml` (version bump) are touched by most features. Two parallel issues that both need one of them are sequenced, or one of them owns the shared change and the other builds on it.

## Why
Parallel agents each work in their own worktree; two of them editing the same file produce conflicting PRs, and the daemon/IPC files are big enough that conflicts there are slow to untangle.

## How to apply
List the files each issue will touch before starting a round. New code for a new area goes in its own module (as `src/scheduler/` does) rather than growing `src/daemon.rs`, which only gets the wiring.
