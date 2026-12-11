---
title: In this repo, only `--version` may be run against a karazhan binary; any client command can restart the owner's daemon
tags: [daemon, agent, prompts]
---
# Dev builds never talk to the live daemon

## Context
An agent working in a karazhan worktree that the owner's daemon started (an automation such as `feedback-fix`, or any session in the TUI), or writing a prompt for one.

## Rule
Run `./scripts/check.sh`, `cargo test` and `<binary> --version` only. Never `cargo run`, `target/*/karazhan` with any other argument, the installed `karazhan` with a subcommand that connects (TUI, `automations`, `--supervisor`, `--stop-daemon`), `cargo install` or `install.sh`. Prompts that run in this repo say so in their own words (`.karazhan/prompts/feedback-fix.md`, "Never talk to the running karazhan daemon").

## Why
`client::attach` (`src/client.rs`) stops and respawns a daemon that answers the handshake with another protocol version. A binary built from a branch that bumped `PROTOCOL_VERSION`, or the installed one after an upgrade, therefore kills every PTY session on the machine, including the agent's own and the owner's. With the same protocol it attaches to the owner's daemon and can act on the owner's worktrees. The MCP server avoids this on purpose (`kb/notes/mcp-never-restarts-the-daemon.md`), the CLI does not.

## How to apply
Check behaviour through tests (fakes, temp dirs, injected paths), not by running the binary. A dry run that must run `karazhan` points `XDG_RUNTIME_DIR`, `XDG_STATE_HOME` and `XDG_CONFIG_HOME` at temp dirs and puts a `karazhan` shim on `PATH` that allows only `--version`.
