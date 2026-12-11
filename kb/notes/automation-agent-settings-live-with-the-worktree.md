---
title: An automation's agent settings are copied into each worktree's state and applied in Shared::backend_for and new_worktree
tags: [scheduler, daemon, agent]
---
# Automation agent settings live with the worktree

## Context
Touching `agent_args`, `agent_continue_args` or `karazhan_mcp` of `[[automations]]`, `Shared::backend_for`, `AgentBackend::with_settings`, or any new path that launches an agent in an existing worktree.

## Rule
- `new_worktree` writes the automation's `AgentSettings` (`project_config.rs`) into the worktree's `state.toml` entry (`Worktree::agent`). It is `None` when the automation keeps the project's defaults.
- Every headless launch goes through `Shared::backend_for(path, explicit)`, which wraps the project backend with `AgentBackend::with_settings`. `ConfiguredBackend` returns a copy with the args replaced and, when `karazhan_mcp` is false, no `McpInject`.
- Runs the automation drives (`scheduler::start`: a new worktree, a keyed follow-up, a wait-list retry) pass the current config's settings as `explicit` through `new_worktree` / `send_follow_up` → `run_prompt` / `run_continue_session`; they win over the persisted copy. Launches the automation doesn't drive (`R`, TUI and MCP prompts, auto-continue) pass `None` and read the persisted copy.
- Fail closed: a `state.toml` that can't be read is an error from `agent_settings_for`, not "no settings", and a backend whose `with_settings` returns `None` (the mock) can't run a worktree that has settings. Both go through `Shared::refuse`: an error, status Error, nothing launched.
- The interactive claude a new worktree starts in its terminal is built in `new_worktree` / `prepare_claude`, which take the settings and `karazhan_mcp` directly. A paste only reaches a claude karazhan launched that way.
- A missing `karazhan_mcp` in a hand-edited entry reads as false.

## Why
Issue #64: a locked-down automation (for example a read-only drafting agent reading other people's messages, in a project whose default args skip permissions) must not get its default args or the karazhan MCP back after a config edit, a daemon restart or a lost state entry. Any quiet fallback to the project defaults hands that text a full-permission agent.

## How to apply
A new way to start or resume an agent in an existing worktree must get its backend from `Shared::backend_for`, never from `ProjectRuntime::backend` directly. Never turn a settings lookup failure into the project defaults. Tests: `agent_settings_stay_with_the_worktree_for_follow_ups`, `settings_replace_args_and_can_drop_the_mcp_config`, `an_unreadable_state_file_refuses_the_launch`, `a_backend_that_cannot_apply_the_settings_refuses_the_launch`, `a_keyed_follow_up_keeps_the_settings_after_its_state_entry_is_wiped`.
