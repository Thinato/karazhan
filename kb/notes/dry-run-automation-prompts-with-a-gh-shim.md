---
title: Dry-run a prompt that publishes to GitHub with a fixture XDG_STATE_HOME and a gh shim on PATH
tags: [prompts, feedback, testing]
---
# Dry-running publishing prompts

## Context
Changing a prompt in `.karazhan/prompts/` that writes to GitHub (`feedback-triage.md`, `feedback-fix.md`), and the PR needs a dry run.

## Rule
Run the prompt once with `XDG_STATE_HOME` pointing at a temp dir holding a made-up `karazhan/feedback.jsonl`, and a temp `bin/` first on `PATH` holding a link to the freshly built `karazhan` and a `gh` shell script. The shim `exec`s the real `gh` only for `issue list` / `issue view`, and for anything else writes its arguments plus any `--body-file` contents to a log file and prints a fake issue url. Then grep the logs for every private string the fixture contains. Include one fixture entry with a fake private hostname, path, email and token so the keep-local path is exercised. `src/prompts/store.rs` has a test that the repo's own prompts parse.

A prompt that works on issues and opens PRs (`feedback-fix.md`) needs more: its fixture issues don't exist on the repo, so the shim fakes every read too (`issue list`/`issue view` from a fixture JSON, applying `-q` with `jq`; `pr list` returns `[]`; `pr checks` prints a pass) and appends logged `issue comment` bodies to the fixture so the agent's re-read sees its own claim. Run it in a `git clone` of the repo, not a worktree, with the push url set to a path that doesn't exist and a `git` shim that logs `push`, so its branches and pushes never reach the shared repo or GitHub. Run it as `claude -p` with the shims and temp `XDG_*` dirs in the process environment, so every shell the agent opens inherits them; a subagent told to prefix each command can forget once.

## Why
The triage files issues on a public repo, and the real inbox can hold private details, so neither a real run nor the real inbox can be used to check a prompt change. Telling the agent "don't create issues" isn't a safeguard; with the shim, a write never reaches GitHub even if the prompt goes wrong.

## How to apply
Never run it against `~/.local/state/karazhan`. The README's `when` gate (`karazhan feedback --json | grep -q '"key"'`) needs no `jq`: the JSON is `[]` when there is nothing to triage.
