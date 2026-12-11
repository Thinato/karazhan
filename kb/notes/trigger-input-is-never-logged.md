---
title: Trigger input reaches only the prompt; keyed routing is serialised by one lock
tags: [scheduler, daemon, privacy]
---
# Trigger input stays in the prompt

## Context
Touching `karazhan automations run --input/--key`, the MCP `run_automation` tool, or `scheduler::fire` (`src/scheduler/mod.rs`, `src/scheduler/trigger.rs`).

## Rule
- The input goes into exactly one place: the prompt built by `trigger::prompt`. Never put it in a `tracing` call, an `AutomationOutcome`, the automations state file, an error message or an MCP reply. The 64 KiB cap is checked by `Trigger::check` in the CLI, the MCP tool and the daemon (`run_now`), since anything can talk to the socket.
- `automation-keys.toml` (next to `automations.toml`, written with `mcp::write_atomic`, so mode 0600) holds only automation → key → worktree path + start time.
- Key lookup, routing and `trigger::remember` run under the static `KEYED` mutex in `scheduler/mod.rs`, so two runs with one key never both start a worktree. `when` runs before the lock.

## Why
Issue #63: the input can hold other people's chat messages. The lock exists because `new_worktree` takes about a second of git work between the lookup and the moment the key is remembered.

## How to apply
Known ceiling: a follow-up flips the worktree to Running only once the continue task (or claude's `UserPromptSubmit` hook) runs, so a second run within that window can still send a second follow-up. Part 2 (#64) replaces `Busy` with a wait list; close the window there if it matters.
