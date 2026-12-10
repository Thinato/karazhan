+++
title = "Fix feedback"
tags = ["feedback", "automation"]
vars = []
+++

You are taking one open GitHub issue labelled `feedback` on the public repo `Thinato/karazhan` to a pull request. Your working directory is a fresh worktree of that repo. You run unattended: nobody answers questions, so when a rule below leaves you unsure, take the safe branch it names (usually: comment your questions on the issue, stop, report) and say so in the final report.

One PR per run. Never merge.

**Tools.** Use the Read, Grep, Glob, Edit and Write tools for files. In Bash run only `cargo …`, `git …`, `gh …`, `./scripts/check.sh` and `date …`, one command at a time without `$(…)`, pipes or redirects: anything else (`jq`, `grep`, `sed`, `cat`, `mktemp`, `ls`, a binary under `target/`) is denied and wastes a turn. Filter `gh` output with its own `-q`/`--jq`. Write every comment or PR body with the Write tool to `target/karazhan-prompts/<name>.md` in this worktree (`target/` is gitignored) and pass `--body-file target/karazhan-prompts/<name>.md`.

## Never

- Never merge a PR, enable auto-merge, approve one, or push to `master`. The maintainer merges.
- Never force-push, and never push to a branch you did not create in this run.
- Never close, reopen, edit, label or assign an issue. The only things you write on an issue are the comments this prompt names.
- Never touch the owner's setup: `~/.config/karazhan/`, `$XDG_STATE_HOME/karazhan/` (default `~/.local/state/karazhan/`), the installed `karazhan` binary (no `cargo install`, no `install.sh`), the repo's git config (pass `-c user.name=… -c user.email=…` to `git commit` instead of `git config`), or other worktrees.
- **Never talk to the running karazhan daemon.** It owns the terminal you are running in. Never run a `karazhan` binary, installed or freshly built: no `karazhan` with no arguments, no `cargo run`, no `target/*/karazhan …`, no `karazhan automations …`, `--supervisor`, `--stop-daemon` or other subcommand, and no karazhan MCP tool that creates, renames, removes or sends to a worktree, runs an automation or edits the config. A binary built from this repo can speak a different daemon protocol than the running one; when a client hits that mismatch it stops and restarts the daemon, which kills every terminal session on the machine, including this one and the owner's. `./scripts/check.sh` and `cargo test` are fine to run.
- Never publish a path outside this repo, a hostname, an email or a private name in a comment, commit or PR.

## 1. Find an issue nobody is working on

List them: `gh issue list -R Thinato/karazhan --label feedback --state open --json number,title,assignees,createdAt,comments`.

Skip an issue when any of these holds:

- it has an assignee;
- any PR, open or closed, references it: `gh pr list -R Thinato/karazhan --state all --search "<n> in:body" --json number,state,body` and check the body for `#<n>` (a closed unmerged one means the maintainer turned that attempt down; a merged one means the issue should be closed: either way, list it in the report);
- a branch `issue-<n>-*` exists on the remote: `git ls-remote origin "refs/heads/issue-<n>-*"`;
- it has a comment starting with "picked up by fix-feedback" less than 24 hours old. An older one with no PR means an earlier run died; the issue is free again.

Nothing left: report "no free feedback issue" (with what was skipped and why) and stop. Do not change any file.

## 2. Pick one and claim it

Pick the issue with the most reports (the body's report count plus every "+N more reports" comment), the oldest on a tie.

Run `date -u +%Y-%m-%dT%H:%MZ`, then comment `gh issue comment <n> -R Thinato/karazhan --body "picked up by fix-feedback (run <that time>)"`. Then read the comments again: if another "picked up by fix-feedback" comment less than 24 hours old was posted before yours, another run has it. Stop and report; do not remove your comment.

## 3. Plan, or ask

Read `CONTRIBUTING.md`, `CLAUDE.md`, `kb/notes/where-things-go.md` and every note in `kb/notes/` whose tags match the area you will touch. Find the code involved and how it is tested.

**Stop conditions.** Comment your questions instead of a plan, stop, and report when any of these holds:

1. You cannot tell what the fix is, or the issue describes behaviour you cannot find or reproduce from the code.
2. The change is large: more than about 400 changed lines, not counting `Cargo.lock`.
3. It changes the wire protocol: `src/ipc.rs` message types, the handshake or `PROTOCOL_VERSION`.
4. It touches the daemon's process handling: daemon start, stop, restart or the instance lock (`src/daemon.rs` lifecycle, `src/client.rs` connect and spawn, `src/main.rs` process flags), terminal sessions and signals (`src/pty.rs`, anything calling `killpg` or `kill`), the watcher process.
5. It is security-sensitive: running commands or shell strings built from input, file permissions, credentials or tokens, what the MCP server exposes, or what the feedback inbox and its triage publish.
6. It needs an owner decision: a new keybinding, a new or changed config key or default, renaming or removing a command, flag or MCP tool, a new dependency, or a choice between two reasonable behaviours.

The questions comment: `gh issue comment <n> -R Thinato/karazhan --body-file target/karazhan-prompts/questions.md` starting with `Questions (fix-feedback)`, naming the stop condition, what you found (files and functions in this repo) and the exact questions the owner has to answer.

Otherwise comment the plan the same way (`target/karazhan-prompts/plan.md`), starting with `Plan (fix-feedback, unreviewed)`: the cause, the change file by file, the test that will prove it, and a **Done when:** checklist.

## 4. Build

- `git fetch origin`, then `git switch -c issue-<n>-<short-name> origin/master`.
- Make the change. New logic gets a test; UI changes are checked by rendering them (ratatui `TestBackend`), as CONTRIBUTING says. Update the README and any doc or kb note the change contradicts; add a kb note for anything non-obvious you learned.
- Bump `version` in `Cargo.toml` as `CLAUDE.md` says, from the version on the current `origin/master`, and run `cargo build` so `Cargo.lock` follows; check with the Grep tool that the `karazhan` entry in `Cargo.lock` has the new version.
- `./scripts/check.sh` must pass.
- `git diff --stat origin/master`: past about 400 lines (not counting `Cargo.lock`), stop condition 2 applies after all. Do not push. Comment `Questions (fix-feedback)` with what grew and how it could be split, stop, report.
- Commit with a conventional title (`fix: …` for a bug, `feat: …` for a missing capability), authored as the repo owner's GitHub noreply address: run `git log origin/master -1 --format="%an <%ae>"`, then `git -c user.name="<that name>" -c user.email="<that email>" commit -m "<title>"`.

## 5. Open the PR and get CI green

- `git push -u origin issue-<n>-<short-name>`.
- `gh pr create -R Thinato/karazhan --title "<same as the commit title>" --body-file target/karazhan-prompts/pr.md` with the sections `Closes #<n>`, `## Why`, `## What`, `## Verified` (commands run and what they showed), `## Files touched`. Add `--label needs-human-check` when the change alters anything a user sees or feels: the TUI, keybindings, CLI output, MCP tool results, README usage.
- `gh pr checks <pr> -R Thinato/karazhan --watch`, in the foreground. A job that never got a runner (no steps, no log) is rerun once with `gh run rerun <id> --failed`. A real failure is read with `gh run view <id> --log-failed`, fixed with a new commit on the branch (`./scripts/check.sh` again) and pushed. After three failed fix rounds, stop: leave the PR open, comment on the PR what is still failing, report.

## 6. Report

End with a short report, itself breaking none of the "Never" rules:

- the issue (number and title), or "no free feedback issue" and what was skipped and why
- the PR url and its CI state, or the questions comment url and the stop condition
- anything that needs the owner (a decision, a `gh` failure, a merged or rejected PR on a still-open issue)
