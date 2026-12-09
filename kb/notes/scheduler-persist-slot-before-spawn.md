---
title: The scheduler records a slot as fired before it starts the worktree
tags: [scheduler, daemon]
---
# Persist the slot before spawning

## Context
Changing how `src/scheduler/mod.rs` fires an automation, or adding another way to run one (e.g. a manual "run now").

## Rule
`fire` calls `state::record(..., "started", ...)` and only then `daemon::new_worktree`. If the record fails, the worktree is NOT started. A failing `when` records nothing; an unknown project or missing prompt records the slot with an `error: ...` outcome.

## Why
State is reloaded from disk on every 30 s tick. Starting first and recording after would let a crash, a slow `new_worktree`, or a write error re-fire the same slot on every tick of the catch-up window (up to 240 worktrees for the default 120 minutes). Errors are recorded so a typo in `project` doesn't log an error every 30 s.

## How to apply
Keep the order record → start. Test with `daemon::tests::scheduled_automation_same_slot_twice_starts_one`, which fails with 2 worktrees if the slot comparison or the record goes away.
