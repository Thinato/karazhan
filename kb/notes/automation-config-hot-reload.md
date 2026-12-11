---
title: The scheduler always runs and reloads [[automations]] strictly; startup compiles leniently
tags: [scheduler, daemon, config, mcp]
---
# Automation config hot reload

## Context
Changing `scheduler::spawn` / `reload` / `rules` (`src/scheduler/mod.rs`), `config::compile` / `compile_strict` / `parse_strict` (`src/scheduler/config.rs`), `Shared::automations`, or the config edits in `src/mcp/edit.rs` (the MCP tools, plus `set_enabled` behind the TUI's `x` and `karazhan automations enable|disable`).

## Rule
- `Shared::automations` is a `std::sync::RwLock<Vec<Automation>>`. Read it only through `scheduler::rules`, which clones, so no guard lives across an `.await` (`fire` awaits with an `&Automation`).
- `scheduler::spawn` starts the loop even with no automations, so the first one added later fires. `tick` returns early on an empty set, and the hourly sweep (watcher start + cleanup) is disabled while the set is empty.
- Each tick calls `reload` with `Config::config_path()`. It compares a (mtime, length) stamp and re-parses only on a change. A missing file is skipped without moving the stamp.
- Startup uses `compile`, which skips a bad entry with a warning. `reload` and the MCP edits use `parse_strict` / `compile_strict`: any parse error, invalid entry or duplicate name rejects the whole file. `reload` then keeps the old rules and calls `Shared::error`; the MCP edit refuses to write.
- `parse_strict` reports `toml::de::Error::message()` only, and `edit::apply` turns a `toml_edit` parse error into a fixed message, because a TOML error's snippet can quote a `when` line.

## Why
- Dropping a single bad entry on reload would silently delete an automation someone just mistyped. Startup keeps the old lenient behaviour so an existing config with a typo doesn't stop the daemon's other automations.
- Editors that save by renaming leave a moment with no file, and treating that as "no automations" would drop every rule for a tick.
- `toml_edit` is the version `toml` 0.8 already pulls in, so it adds no crate to `Cargo.lock`.

## How to apply
- A new `[[automations]]` key goes in `AutomationRule`, `edit::FIELDS` and the MCP `automation_props`.
- Removing an entry with `toml_edit` also removes the comment lines right above its `[[automations]]` header: they belong to that table's decor. The `remove_automation` description says so.
- Tests: `daemon::tests::config_reload_swaps_valid_automations_and_keeps_them_on_a_bad_edit`, `mcp::edit::tests::*`, `app::tests::x_toggles_the_selected_automation_in_the_config`, `mcp::tests::automation_edits_write_the_config_and_never_echo_when`.
