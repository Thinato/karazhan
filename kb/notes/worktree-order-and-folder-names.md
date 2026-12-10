---
title: The daemon orders a project's worktrees by the automation marker; git's own order is alphabetical by path
tags: [daemon, worktree, tui]
---
# Worktree order and folder names

## Context
Changing `Shared::rebuild_registry` (`src/daemon.rs`), `WorktreeManager::list`, `worktree_folder`, or how the worktree list labels rows.

## Rule
`rebuild_registry` stable-sorts each project's `manager.list()` by `automation.is_some()`. The result is root (git lists the main worktree first) → worktrees with no marker → automation worktrees. `Registry.order` and so every snapshot and the worktree list follow it. `WorktreeManager::list` must copy `automation` from state.toml in its overlay, or the sort sees no markers. Folders are `kara-<uuid>` (TUI) and `auto-<sanitised automation>-<uuid>` (`worktree_folder`); older worktrees keep a bare `<uuid>`. Automation worktrees are named `<Ddd HH:MM> <automation>` (`scheduler::fire`), time first so the run time survives truncation of the name column. Nothing reads the folder name to decide anything: cleanup and ordering use the persisted `automation` marker. The one display-only exception: `WorktreeView` carries no marker (adding one is a protocol bump), so the list's `⏱` glyph comes from the `auto-` folder prefix, and older bare-`<uuid>` automation worktrees show as plain idle.


The TUI then nests by lineage: in the unfiltered list, `nest` in `src/ui/grid.rs` emits each top-level worktree followed by its children (`Worktree.parent`, set by MCP `new_worktree`), depth first. A parent that is missing or in another project leaves the child top level. A folded parent marks its descendants seen without rows, because a final pass lists every unseen worktree flat (that pass exists for parent cycles). Filtered tabs skip `nest` and stay flat.

## Why
`git worktree list` returns linked worktrees sorted by path. With the new prefixes, `auto-…` sorts before `kara-…`, so without the explicit sort automation worktrees would come first (`daemon::tests::project_order_is_root_then_manual_then_automation` fails that way). Within a group the order is still git's, alphabetical by folder: random uuids, not creation time. It is stable between snapshots, which is what keeps the rows in place.

## How to apply
Order by markers and fields, never by folder name. The list's 8-character folder column comes from the uuid at the end of the folder (`short_id` in `src/ui/grid.rs`); otherwise every automation row would read `auto-sco`.
