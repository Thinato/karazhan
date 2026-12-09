---
title: The daemon orders a project's worktrees by the automation marker; git's own order is alphabetical by path
tags: [daemon, worktree, tui]
---
# Worktree order and folder names

## Context
Changing `Shared::rebuild_registry` (`src/daemon.rs`), `WorktreeManager::list`, `worktree_folder`, or how the grid labels cards.

## Rule
`rebuild_registry` stable-sorts each project's `manager.list()` by `automation.is_some()`. The result is root (git lists the main worktree first) → worktrees with no marker → automation worktrees. `Registry.order` and so every snapshot and the grid follow it. `WorktreeManager::list` must copy `automation` from state.toml in its overlay, or the sort sees no markers. Folders are `kara-<uuid>` (TUI) and `auto-<sanitised automation>-<uuid>` (`worktree_folder`); older worktrees keep a bare `<uuid>`. Automation worktrees are named `<Ddd HH:MM> <automation>` (`scheduler::fire`), time first because a card shows about 18 characters and the run time must survive truncation. Nothing reads the folder name to decide anything: cleanup and ordering use the persisted `automation` marker.

## Why
`git worktree list` returns linked worktrees sorted by path. With the new prefixes, `auto-…` sorts before `kara-…`, so without the explicit sort automation worktrees would come first (`daemon::tests::project_order_is_root_then_manual_then_automation` fails that way). Within a group the order is still git's, alphabetical by folder: random uuids, not creation time. It is stable between snapshots, which is what keeps the squares in place.

## How to apply
Order by markers and fields, never by folder name. The grid's 8-character card suffix comes from the uuid at the end of the folder (`short_id` in `src/ui/grid.rs`); otherwise every automation card would read `auto-sco`.
