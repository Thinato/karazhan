---
title: A manual automation run records its outcome but never moves last_fired
tags: [scheduler, daemon]
---
# Manual runs keep last_fired

## Context
Changing `scheduler::run_now` / `fire` in `src/scheduler/mod.rs` or `state::record` in `src/scheduler/state.rs`.

## Rule
`fire` takes `slot: Option<DateTime<FixedOffset>>`: `Some` for a scheduled tick, `None` for `karazhan automations run`. With `None`, `state::record` keeps the previous `last_fired` (and `Entry::last_fired` is an `Option`, absent until the first scheduled fire) and the outcome is saved as `manual run: …`. A manual run also records "condition not met"; a scheduled tick does not, so it can retry. `state::record` holds `WRITE_LOCK` around its read-modify-write.

## Why
`slot::due` fires only when the latest slot is newer than `last_fired`. If a manual run at 08:55 wrote `last_fired = now`, the 09:00 slot would be newer and still fire, but a manual run at 09:10 would swallow the 09:00 slot. Keeping `last_fired` for scheduled slots only makes the two independent (`daemon::tests::manual_run_keeps_the_next_scheduled_slot`). The lock exists because the scheduler task and a connection handler can call `record` at the same time on different threads, and a lost `last_fired` write means a double fire.

## How to apply
Never pass a manual run's time as `slot`. Any new writer of the state file goes through `state::record`, and `state::tests::concurrent_manual_records_never_restore_a_stale_last_fired` fails if the lock goes. The state file can't be downgraded: an entry with no `last_fired` (written by a manual run) makes 0.5.x, where the field is required, read the whole file as empty.
