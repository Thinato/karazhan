---
title: karazhan mcp never starts or restarts the daemon, and finds a new worktree by diffing snapshots
tags: [mcp, daemon]
---
# The MCP server is a polite daemon client

## Context
Changing `src/mcp/socket.rs`, or adding an MCP tool that sends a `ClientMsg`.

## Rule
`mcp::socket::attach` connects and handshakes once per tool call. A missing socket, a `ProtocolMismatch`, an undecodable handshake reply or a handshake timeout is a tool error; it never calls `client::connect`/`attach`, `spawn_supervisor` or `stop_running_daemon`. Actions with no per-connection reply (`NewWorktree`, `SetWorktreeName`, `RemoveWorktree`) are confirmed by reading the broadcasts on the same connection: `new_worktree` takes the first `Snapshot` holding a worktree of that project whose path was not in the handshake snapshot, `rename` waits for the new name, `remove` waits for the path to disappear (or a `StatusChanged` to `Error`). Each has a timeout; `remove` reports "still running" instead of failing, because the daemon keeps deleting.

## Why
`client::connect` stops and respawns a daemon that speaks another protocol, which kills every PTY session. The MCP server runs inside those sessions and is started by Claude, so an upgrade of the binary would make the first tool call kill the session that made it. A wire change (a reply carrying the new path) would bump `PROTOCOL_VERSION` and force that same restart on everyone.

## How to apply
New tools reuse `Socket::request` with a predicate over `SupervisorMsg`. A path-less `SupervisorMsg::Error` during `new_worktree` is taken as its failure; it can in rare cases be another client's error. Tests drive tools through the `tools::Daemon` trait with a fake, not the socket.
