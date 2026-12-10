---
title: MCP tool handlers return ToolError; only Internal failures go to the feedback inbox
tags: [mcp, feedback]
---
# Which MCP errors are auto-captured

## Context
Writing or changing an MCP tool in `src/mcp/`, or the feedback store in `src/feedback.rs`.

## Rule
Handlers return `Result<String, ToolError>` (`src/mcp/tools.rs`). A `String` or `&str` error converts to `ToolError::Refused` through `?`, so argument checks and guards need nothing special. Errors from a `Daemon` call go through `daemon_error`: `Internal`, unless the socket wrapped a `SupervisorMsg::Error` in `socket::DaemonRefused` (the daemon's own answer). A file karazhan fails to read or write is `ToolError::Internal`. `call_tool` in `src/mcp/mod.rs` hands only `Internal` to `feedback::capture`, which scrubs `when` output and appends an `unexpected` entry. Keys are a stable FNV-1a hash (`feedback::key`) of kind, tool and the `normalize`d, lowercased title; `DefaultHasher` is not stable across Rust releases and the keys are persisted in `feedback-triaged.json`. A triaged mark stores `{to, at}` so a report after `at` counts as "seen again".

## Why
The inbox is triaged into public GitHub issues. An agent's bad argument is not a karazhan bug and would bury the real failures; a timeout or protocol mismatch is exactly what the maintainer wants to see.

## How to apply
New tool: use `?` on validation errors, `map_err(daemon_error)` on daemon calls, `ToolError::Internal` for IO. A new daemon refusal path in `socket.rs` returns `DaemonRefused`, not a plain `anyhow!`. Tests use `Store::in_dir(tempdir)` and `feedback: None` in `Ctx`; never the real state dir.
