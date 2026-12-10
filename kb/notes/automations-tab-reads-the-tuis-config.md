---
title: The Automations tab joins the daemon's ListAutomations with the TUI's own config load, and never shows a `when` command
tags: [tui, scheduler, config]
---
# Where the Automations tab gets its data

## Context
Changing the Automations tab (`src/ui/automations.rs`, `App::handle_automations_key`) or what `AutomationView` carries.

## Rule
Names, next run and last outcome come from the daemon (`ClientMsg::ListAutomations`, polled every 60s, on entering the tab and after `r`). Prompt, days, times, `when`, catch-up and `keep_days` come from `App::rules`, compiled from the TUI's own `Config::load()` at startup and after `e` edits the config. Each `Automations` poll reply also calls `App::refresh_rules`, which re-reads the config (path injected through `App::new`, `None` in tests) when its (mtime, length) stamp changed and keeps the old rules if it fails `parse_strict`. Runs are worktrees whose folder is `daemon::worktree_folder(Some(name), _)` with a uuid tail. `enabled` comes from `App::rules` when the automation is in it (`ui::automations::is_enabled`), else from the daemon, and a disabled one shows next run `off`: after `x` writes the toggle (`mcp::set_enabled`) the TUI resets its stamp and re-reads at once, while the daemon only catches up at its next 30s reload. The detail pane says only "a shell check passes (timeout Ns)" for `when`, never the command.

## Why
Showing settings without a wire change (no `PROTOCOL_VERSION` bump, no forced daemon restart). The daemon re-reads the config within one 30s scheduler tick (`scheduler::reload`), so after `e` the footer says it applies within 30s. An automation added from elsewhere (the MCP `add_automation`, another editor) shows up in the pane at the next poll, at most 60s later. A parse failure says nothing in the TUI because the daemon's reload already reports it. A `when` command can hold private hosts or tokens, and the TUI is often on screen or shared.

## How to apply
If the tab ever needs settings the daemon resolved (e.g. after hot reload), add them to `AutomationView` and bump `PROTOCOL_VERSION`. Keep any `when` text out of the UI, logs shown in the footer, and test fixtures' expected output (`detail_shows_settings_without_the_when_command_and_lists_runs`).
