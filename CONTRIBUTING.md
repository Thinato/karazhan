# Contributing to karazhan

## Work starts from an issue

Every change has an issue with a plain-language problem statement and a **Done when:** checklist that can be tested. A bug found while working on something else gets its own issue; it does not grow the current PR.

A settled plan is posted on the issue as a comment starting with `Plan (settled, ready to build)`, and the issue gets the `ready` label. Big features get an umbrella issue holding the plan, with one sub-issue per piece ("Part of #N").

### Labels

| Label | Meaning |
|---|---|
| `ready` | Plan settled; a person or agent can pick it up |
| `needs-human-check` | Someone must look at, use or feel it before it merges (UI, keybindings, UX flows) |
| `priority: high` | Do next |
| `infrastructure` | Build, CI, repo structure, agent environment |
| area labels | `tui`, `daemon`, `github`, `prompts`, `hooks`, `scheduler`, `agent`, `worktree` — see [`kb/notes/where-things-go.md`](kb/notes/where-things-go.md) |

## Branches and PRs

- One issue = one branch = one PR. Branch name: `issue-<n>-<short-name>`.
- `master` changes only through PRs, squash-merged, with a conventional commit title (`feat:`, `fix:`, `chore:`, `docs:`, `test:` …).
- Multi-issue features use an integration branch `issue-<umbrella>-<name>` cut from `master`. Sub-PRs target it; one final PR takes it to `master` and lists every issue it closes (sub-issues do not auto-close when their PR targets a non-default branch).

## Definition of done

All of these hold before a PR is opened:

- `./scripts/check.sh` passes (the same steps CI runs: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`, `cargo build`).
- New logic has a test.
- UI changes are verified by rendering them (ratatui `TestBackend` / buffer assertions), not by guessing.
- Docs are updated for any behaviour change, and the README if install or usage changed.
- The version is bumped as [`CLAUDE.md`](CLAUDE.md) says, from the **current** `master`.
- No secrets, `.env` files, personal paths, names or emails in commits, PRs or issues.
- Anything non-obvious learned along the way is a note in `kb/notes/` ([format](kb/notes/README.md)), in the same PR.

## PR body

Use the template: `Closes #N`, **Why**, **What**, **Verified** (commands run and what they showed, real output when something failed), **Files touched**.

## Review and merge

- Every PR is reviewed by reading its diff and running `./scripts/check.sh` on the branch; an author's own report is not evidence.
- Internal, non-user-facing PRs (refactors, tests, CI, docs, infrastructure, sub-PRs into an integration branch) merge once CI is green, the review passes and comments are resolved.
- A PR that changes what the user sees or feels, or carries `needs-human-check`, waits for the maintainer's explicit "merge N" for that exact PR.
- Merging several PRs: merge one, `gh pr update-branch` the next, and wait for CI on its new head before merging it.
- A CI job that never got a runner (no steps, no log, cancelled before starting) is rerun with `gh run rerun <id> --failed`; a real failure is read with `gh run view --log-failed` and fixed on the branch.
- No tags, releases or repo-setting changes without the maintainer.
