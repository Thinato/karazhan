---
title: Automation cleanup treats needs_review as finished, a Loading PR status as open, and ages by updated_at
tags: [scheduler, daemon, worktree]
---
# What "finished" means for automation cleanup

## Context
Changing `scheduler::cleanup::expired` / `sweep` (`src/scheduler/cleanup.rs`) or how worktree status, PR status and `updated_at` are written.

## Rule
A worktree is removed when all of these hold:
- `Worktree::automation` names a configured automation;
- `status` is not `Running` or `Deleting`;
- `pr_status` is `NoPr`, `Merged` or `Closed`;
- `now - updated_at > keep_for`.

Everything is read from the project's `.karazhan/state.toml`, not the registry. Removal goes through `daemon::remove_worktree`.

## Why
- An interactive agent (`runs_interactive`) stays alive in the daemon PTY after its turn, and its hook reports `Done`/`Idle`/`Waiting` as `NeedsReview`. "Process alive" therefore can't mean "running". Only `Running` (a turn or setup in progress) does.
- `Loading` means the watcher hasn't fetched the PR yet. The watcher is started by the TUI, not the daemon, so a worktree whose PR is unknown is kept rather than risk deleting one that has an open PR.
- `updated_at` is bumped by status, name, flag and PR-number changes (`State::set_status` etc.) but not by polling (the `_no_touch` setters). That makes it "last activity": a worktree someone picked up and is still working in is not removed just because it was created more than `keep_days` ago.
- `Shared::set_status` and `set_pr_status` both persist to state.toml, so state is as fresh as the registry.

## How to apply
New code that writes worktree fields from polling must use the `_no_touch` setters, or idle automation worktrees will never expire. A new `WorktreeStatus` that means "agent busy" must be added to the `agent_done` check in `expired`. Tests: `scheduler::cleanup::tests::*` and `daemon::tests::cleanup_removes_only_finished_old_automation_worktrees`.
