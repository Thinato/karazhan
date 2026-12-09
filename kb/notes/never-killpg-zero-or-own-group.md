---
title: Signal a PTY's process groups only through signal_foreign_group, never killpg directly
tags: [agent, pty, testing, ci]
---
# Never `killpg` group 0 or our own group

## Context
Code that signals a terminal session's processes: `src/pty.rs` session teardown, or anything new that hangs up or kills a shell or its foreground job.

## Rule
Use `signal_foreign_group(pgid, signal)` in `src/pty.rs`. It refuses pgid ≤ 1 and the caller's own process group. In tests that read `tcgetpgrp`, treat a value ≤ 0 as "no foreground job yet" and keep waiting.

## Why
On Linux, `tcgetpgrp` on a PTY master returns 0 when the terminal has no foreground group: the shell hasn't taken the terminal yet, or has already exited. `killpg(0, sig)` signals the caller's own group. In the daemon that's the daemon itself; in `cargo test` it's the test runner. CI runs hung or died at random (#14). With `timeout` wrapping `cargo test`, the run died at once with exit 137 from our own SIGKILL. Without it, the SIGHUP/SIGKILL hit the CI step's process group and the job hung. macOS returns an error instead of 0, so it never reproduced locally.

## How to apply
Never call `killpg`/`kill(-pgid)` with a pgid read from the terminal or a child without going through the guard. When a test waits for a foreground job, require `pgid > 0` as well as `pgid != shell`.
