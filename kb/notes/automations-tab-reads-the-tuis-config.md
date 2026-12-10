---
title: The Automations tab joins the daemon's ListAutomations with the TUI's own config load, and never shows a `when` command
tags: [tui, scheduler, config]
---
# Where the Automations tab gets its data

## Context
Changing the Automations tab (`src/ui/automations.rs`, `App::handle_automations_key`) or what `AutomationView` carries.

## Rule
Names, next run and last outcome come from the daemon (`ClientMsg::ListAutomations`, polled every 60s, on entering the tab and after `r`). Prompt, days, times, `when`, catch-up and `keep_days` come from `App::rules`, compiled from the TUI's own `Config::load()` at startup and again after `e` edits the config. Runs are worktrees whose folder is `daemon::worktree_folder(Some(name), _)` with a uuid tail. The detail pane says only "a shell check passes (timeout Ns)" for `when`, never the command.

## Why
Showing settings without a wire change (no `PROTOCOL_VERSION` bump, no forced daemon restart). The daemon reads the config only at startup, so after an edit the pane shows the new settings while the daemon still runs the old ones until it restarts; the footer says so. A `when` command can hold private hosts or tokens, and the TUI is often on screen or shared.

## How to apply
If the tab ever needs settings the daemon resolved (e.g. after hot reload), add them to `AutomationView` and bump `PROTOCOL_VERSION`. Keep any `when` text out of the UI, logs shown in the footer, and test fixtures' expected output (`detail_shows_settings_without_the_when_command_and_lists_runs`).
