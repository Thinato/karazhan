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

Everything is read from the project's `.karazhan/state.toml`, not the registry. Before removing, `sweep` runs `unsaved_work` on a blocking thread and keeps the worktree, logging one warn line, if any of these is true:
- `git status --porcelain` is non-empty (`.gitignore` is respected);
- `git rev-list --count HEAD --not --remotes` is greater than 0, unless `pr_status` is `Merged`;
- either command fails.

Removal goes through `daemon::remove_worktree`, which always force-removes.

## Why
- An interactive agent (`runs_interactive`) stays alive in the daemon PTY after its turn, and its hook reports `Done`/`Idle`/`Waiting` as `NeedsReview`. "Process alive" therefore can't mean "running". Only `Running` (a turn or setup in progress) does.
- `Loading` means the watcher hasn't fetched the PR yet (the daemon starts it at startup and on each sweep since #22, and the TUI starts it too), so a worktree whose PR is unknown is kept rather than risk deleting one that has an open PR.
- `updated_at` is bumped by status, name, flag and PR-number changes (`State::set_status` etc.) but not by polling (the `_no_touch` setters). That makes it "last activity": a worktree someone picked up and is still working in is not removed just because it was created more than `keep_days` ago.
- `Shared::set_status` and `set_pr_status` both persist to state.toml, so state is as fresh as the registry.
- `remove_worktree` uses `git worktree remove --force` with a `remove_dir_all` fallback, so without the git check an expired worktree would lose a run that died mid-implementation (no PR yet), or anything typed in its shell, which doesn't move `updated_at`. The check uses `HEAD`, not a branch, because automation worktrees are usually detached. A project with no remote never passes the unpushed check, by design: when unsure, keep.
- Merged skips the unpushed check (issue #25). A squash merge creates a new commit on the default branch and the PR branch is deleted, so once the remote-tracking ref is pruned the worktree's original commits are on no remote, and every automation that ships PRs would be kept forever. `Closed` (unmerged) still gets the check, because that work may exist nowhere else.

## How to apply
New code that writes worktree fields from polling must use the `_no_touch` setters, or idle automation worktrees will never expire. A new `WorktreeStatus` that means "agent busy" must be added to the `agent_done` check in `expired`. Never call `remove_worktree` from new cleanup code without `unsaved_work` first. Tests: `scheduler::cleanup::tests::*` (real temp repos with a bare `origin`) and `daemon::tests::cleanup_removes_only_finished_old_automation_worktrees`.
