---
title: claude's --mcp-config takes several values, so a flag must follow it, never the prompt
tags: [agent, daemon, mcp]
---
# --mcp-config must be followed by a flag

## Context
Changing how the daemon builds a `claude` command line: `claude_command` in `src/daemon.rs` (interactive terminal) or `ConfiguredBackend::argv` in `src/agent/configured.rs` (headless runs and resumes).

## Rule
`--mcp-config <configs...>` is variadic: claude reads every following word as another config file until it meets a word starting with `-`. Both builders put `--mcp-config <file>` before another flag (`--session-id`, or the first of `AgentConfig::build_args`), never right before the prompt. The file is `<sock dir>/mcp/<folder>-<hash of the path>.json` (`mcp_config_path`), written only when its content changes, and `remove_worktree` deletes it. Only a real `claude` (`is_claude`) gets it; the Mock backend and custom agent commands never do.

## Why
`claude --mcp-config x.json "$(cat prompt.md)"` would treat the prompt as a second config and fail. Without `--strict-mcp-config` the servers from `--mcp-config` are added to the user's own MCP servers, which is what we want.

## How to apply
Keep a flag after `--mcp-config` when reordering arguments. A custom `agent.args` for claude that starts with a positional word would break the headless run; `-p`, `--output-format` and `--resume` are all flags.
