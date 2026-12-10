---
title: Tests that go through an IPC handler run on the real clock; assert presence, not time relations
tags: [testing, scheduler, daemon]
---
# IPC tests run on the real clock

## Context
Writing a daemon test that sends a `ClientMsg` (e.g. `ListAutomations`) over a real connection and checks a time field in the reply.

## Rule
The handlers in `conn_loop` (`src/daemon.rs`) call `chrono::Local::now()` themselves, so such a test cannot pick the time. Assert only what holds at any time of day (`next_run.is_some()`), and test the time math in the pure functions that take `now` as a parameter (`scheduler::slot::due`, `next_slot`, `scheduler::list`).

## Why
`list_automations_replies_with_next_run_and_last_outcome` asserted `next_run > now`. Between 09:00 and 11:00 local time, the fixture's 09:00 slot is due but has not fired (120-minute catch-up window), and `scheduler::list` reports it as `next_run` on purpose (the CLI shows "due now"). The test failed on CI only at those hours (issue #35).

## How to apply
Do not add a clock abstraction to make IPC tests deterministic. Pass a literal `now` to the pure function when the exact value matters.
