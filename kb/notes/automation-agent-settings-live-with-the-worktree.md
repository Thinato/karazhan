---
title: An automation's agent settings are copied into each worktree's state and applied in Shared::backend_for and new_worktree
tags: [scheduler, daemon, agent]
---
# Automation agent settings live with the worktree

## Context
Touching `agent_args`, `agent_continue_args` or `karazhan_mcp` of `[[automations]]`, `Shared::backend_for`, `AgentBackend::with_settings`, or any new path that launches an agent in an existing worktree.

## Rule
- `new_worktree` writes the automation's `AgentSettings` (`project_config.rs`) into the worktree's `state.toml` entry (`Worktree::agent`). It is `None` when the automation keeps the project's defaults.
- Every headless launch goes through `Shared::backend_for`, which reads that entry and wraps the project backend with `AgentBackend::with_settings`. `ConfiguredBackend` returns a copy with the args replaced and, when `karazhan_mcp` is false, no `McpInject`.
- The interactive claude a new worktree starts in its terminal is built in `new_worktree` / `prepare_claude`, which take the settings and `karazhan_mcp` directly. A paste only reaches a claude karazhan launched that way.
- A missing `karazhan_mcp` in a hand-edited entry reads as false.

## Why
Issue #64: a locked-down automation (for example a read-only drafting agent) must not get its default args or the karazhan MCP back after a config edit or a daemon restart. Looking the automation up by name at launch time would do exactly that.

## How to apply
A new way to start or resume an agent in an existing worktree must get its backend from `Shared::backend_for`, never from `ProjectRuntime::backend` directly. Tests: `agent_settings_stay_with_the_worktree_for_follow_ups`, `settings_replace_args_and_can_drop_the_mcp_config`.
