---
title: The MCP send_prompt refuses a Running worktree because RunPrompt starts a second headless agent there
tags: [mcp, daemon, agent]
---
# send_prompt and Running worktrees

## Context
Changing `send_prompt` in `src/mcp/automations.rs`, or what `RunPrompt` does in `run_prompt` / `paste_into_claude` (`src/daemon.rs`).

## Rule
`send_prompt` refuses when the worktree's status is `Running` or `Deleting`, and the caller's own worktree. Otherwise it sends `RunPrompt` and waits 5s for a `StatusChanged` to `Running` (sent) or an `Error` for that path (refused, e.g. "claude in terminal N is waiting for you; prompt not sent"). With neither, it says it sent the prompt but saw no turn start.

## Why
`RunPrompt` has no busy check. With an interactive claude in a terminal it pastes the prompt, which claude queues behind the current turn. Without one (headless backend, or after a daemon restart lost the terminal) it calls `backend.start` again, so two agents edit the same tree at once. `WorktreeView` doesn't say which case applies, so the MCP can't tell them apart without a wire change. The TUI's `c` has the same gap; a person can see the terminal, Claude can't.

## How to apply
If `WorktreeView` ever carries "interactive claude attached", allow `Running` for that case only. Keep the 5s wait short: the paste is followed by Enter after 200ms and the `UserPromptSubmit` hook reports `Running`.
