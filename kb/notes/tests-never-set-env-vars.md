---
title: Tests pass env-derived values into pure functions instead of calling std::env::set_var
tags: [testing, config]
---
# Tests never mutate environment variables

## Context
Testing code that reads `XDG_*`, `HOME` or any other environment variable.

## Rule
Split the function: a thin wrapper reads the environment and passes the values to a pure function (`karazhan_data_root` → `data_root_from`, `ProjectConfig::worktrees_base` → `worktrees_base_in` in `src/project_config.rs`). Tests call the pure function with literal values. New code that resolves a directory takes the directory as a parameter all the way down, so tests use a tempdir.

## Why
`cargo test` runs tests on parallel threads in one process, so environment variables are shared. The `project_config` tests used to `set_var("XDG_DATA_HOME", "/fake/xdg")`, and a sibling test reading the real value intermittently got the fake one (issue #12). `src/ipc.rs` still guards its socket-path tests with `ENV_LOCK`, which only protects tests that remember to take the lock.

## How to apply
If a test needs a different environment, refactor the code under test so it doesn't. Only use a lock like `ENV_LOCK` when the environment read can't be moved out (e.g. a third-party crate reads it).
