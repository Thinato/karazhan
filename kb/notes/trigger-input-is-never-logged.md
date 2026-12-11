---
title: Trigger input reaches only the prompt; keyed routing is serialised by one lock and marks Running before releasing it
tags: [scheduler, daemon, privacy]
---
# Trigger input stays in the prompt

## Context
Touching `karazhan automations run --input/--key`, the MCP `run_automation` tool, or `scheduler::fire` (`src/scheduler/mod.rs`, `src/scheduler/trigger.rs`).

## Rule
- The input goes into exactly one place: the prompt built by `trigger::prompt`. Never put it in a `tracing` call, an `AutomationOutcome`, the automations state file, an error message or an MCP reply. The 64 KiB cap is checked by `Trigger::check` in the CLI, the MCP tool and the daemon (`run_now`), since anything can talk to the socket.
- `automation-keys.toml` (next to `automations.toml`, written with `mcp::write_atomic`, so mode 0600) holds only automation → key → worktree path + time of the last run (the window slides on each follow-up).
- Key lookup, routing and `trigger::remember` run under the static `KEYED` mutex in `scheduler/mod.rs`, so two runs with one key never both start a worktree. `when` runs before the lock.

## Why
Issue #63: the input can hold other people's chat messages. The lock exists because `new_worktree` takes about a second of git work between the lookup and the moment the key is remembered, and because the agent task that would flip the status to Running starts only after the routing returns.

## How to apply
Keep the lock covering lookup through the moment the target worktree reads as Running: `daemon::send_follow_up` and `daemon::new_worktree` (when it gets a prompt) set Running before they return, so a run right behind gets `Busy` instead of a second follow-up or a follow-up into a session that doesn't exist yet. Tests: `a_run_right_after_a_new_keyed_worktree_is_busy`, `a_run_right_after_a_follow_up_is_busy`.
