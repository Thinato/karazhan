---
title: The daemon holds an exclusive flock on supervisor.lock for its whole life; the pidfile alone cannot stop two daemons
tags: [daemon, scheduler]
---
# One daemon at a time: the flock, not the pidfile

## Context
Changing daemon startup in `serve()` (`src/daemon.rs`), the auto-spawn path in `src/client.rs`, or anything that runs once per daemon (the scheduler, the PR status poller).

## Rule
`serve()` calls `try_lock_instance(<sock dir>/supervisor.lock)` before it reads the pidfile or touches the socket. On `Ok(None)` (lock held) it logs and exits 0. The returned `Flock<File>` is bound to `_instance_lock` and lives until the process exits. Don't bind it to `_`, which drops it immediately. The file is opened with `std::fs::OpenOptions`, which sets `O_CLOEXEC`. Agents, pty shells and hooks the daemon starts therefore don't inherit the lock. If they did, the lock would outlive a dead daemon and block its restart. The pidfile check stays: it still stops a new daemon from starting next to a pre-lock (≤ 0.6.0) daemon, and `--stop-daemon` reads the pidfile.

## Why
The pidfile check is check-then-act: read the pidfile, write it, remove the socket, bind. Two starts racing (TUI auto-spawn while launchd `KeepAlive` relaunches `--supervisor`, or the CLI and the TUI both auto-spawning) both passed it. The later one deleted the earlier one's socket. The earlier one kept running, unreachable, with its own scheduler, so automations fired twice (issue #18). Six simultaneous `--supervisor` starts used to leave three running. `flock` is atomic across processes, and the kernel drops it when the holder dies, so there is no stale lock to clean up.

The standalone watcher (`watcher_proc::run_watcher`) takes the same lock on `watcher.lock` through `daemon::try_lock_instance`, because the TUI (`ensure_watcher_running` on launch) and the daemon (startup and each hourly sweep) can both start one at the same moment.

## How to apply
Anything that must run once per machine belongs after the lock in `serve()`. A losing start must not touch the socket or pidfile; the client's `wait_for_socket` then reaches the winner's socket. `daemon::tests::instance_lock_admits_one_daemon_at_a_time` checks the lock (8 threads, one winner).
