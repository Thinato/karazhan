# karazhan 🏰

**A terminal cockpit for running coding agents across many git worktrees at once.**

Karazhan turns a wall of git worktrees into a dense, color-coded list — one row per
worktree / open PR — and lets you fire prompts at them, watch agent sessions run
in the background, and keep tabs on PR and CI status without ever staring at a
raw transcript.

## ✨ Highlights

- 📇 **Prompt library** — reusable prompts as flat Markdown + TOML frontmatter, tracked in git.
- 🟩 **Worktree list** — one row per `git worktree` with its status glyph, PR, CI, unresolved comments and age, next to an embedded terminal.
- 🧑‍✈️ **Background daemon** — a supervisor owns the agent sessions and filesystem watcher; the TUI can quit and reattach while agents keep running.
- 🔌 **Pluggable agent backend** — Claude Code headless CLI by default; automatic offline **Mock** fallback when `claude` isn't on `PATH`.
- 🐙 **GitHub integration** — polls `gh` for PR state and CI; built-in commands compose context-rich prompts from open review comments or failing CI logs.
- 🪝 **Hooks** — run any script when a worktree enters a state you care about (agent done + CI green → `~/scripts/ship.sh`).
- 📂 **Multi-project** — register several repos and see all their worktrees in one list, grouped by project.
- ⌨️ **Vim-style navigation** + a `Ctrl-p` command palette for everything.

## 📖 Overview

Karazhan (`kah-rah-zhan`) is a Rust TUI for developers who run **many** coding
agents in parallel. Instead of juggling terminal tabs, you keep a library of
prompts and a list of worktrees. Pick a prompt, spawn a worktree, and the agent
starts in that worktree's embedded terminal. Each row shows a coarse status,
and you can check in on or talk to any agent without leaving the list.

**How it works.** A background **daemon** (the supervisor) owns every agent
session and a filesystem watcher; the **TUI client** talks to it over a local
unix socket. Because the daemon is a separate process, you can close the UI and
your agents keep going — reopen karazhan later to reattach. GitHub state (PR
status, CI checks, review comments) is polled through the `gh` CLI, and
context-rich follow-up prompts (address review comments, fix failing CI) are
composed for you.

Built in Rust with [ratatui](https://ratatui.rs) + [crossterm](https://github.com/crossterm-rs/crossterm) for the UI and [tokio](https://tokio.rs) for the async daemon.

## 🚀 Usage

Run karazhan from **inside a git repository** — it uses the current directory as
the initial project root:

```bash
cd /path/to/your/project
karazhan
```

The top bar is a row of tabs, each with a live count: **Worktrees · Running · Needs you · CI failing · Automations · Library**, with the next automation run on the right. `Tab` / `Shift-Tab` cycle them. You start on Worktrees.

- **Worktrees** — the worktree list (70 columns wide by default) beside the selected worktree's terminal. Navigate with `j`/`k`, fire commands at the selection, watch status change live. `z` folds or unfolds the selected project (a folded project is one `▸ name … n` line), or, on a worktree with children, just its children.
- **Running** / **CI failing** — the same list, showing only worktrees whose agent is running, or whose CI is failing.
- **Needs you** — what is waiting on you, in three groups: **Review** (the agent or an automation finished, or the PR has unresolved comments), **CI failing**, and **Waiting for input** (a terminal rang the bell). Each row says why, newest first; a worktree whose agent is running is left out. `⏎` attaches its terminal, `p` / `i` / `o` address comments / fix CI / open the PR, and `x` dismisses the item until that worktree changes.
- **Automations** — every `[[automations]]` entry with its project, schedule and next run (`on trigger` for one that only runs when called), and a dim line with the last run (when, manual or scheduled, outcome) and the number of waiting runs. The right pane shows the selected automation's settings (prompt, days and times, catch-up, cleanup, whether a `when` check gates it, and the agent settings, `max_running` and waiting runs when set; the check's command is never shown) and the worktrees it started. `r` runs it now and shows the outcome in the footer, `⏎` opens its latest run in the Worktrees tab, `x` enables or disables it in the global config (keeping the file's comments; the daemon applies it within 30 seconds), `e` opens the global config in `$EDITOR` (the daemon applies changes within 30 seconds).
- **Library** — browse and manage your prompts, with a preview of the selected prompt file on the right. Hit `Enter` on a prompt to spawn a worktree that runs it.

The footer shows the mode (`NAV` for the list, `TERM` for the terminal), the current tab's key hints and status messages. Each worktree is one row:

```
› ⠋ wide list layout           5e6f7a8b   #33      ⟳                4m
     └ Editing src/ui/grid.rs
```

selection marker, status glyph, name, folder id (`root` for the main checkout, whose branch takes the PR column), PR (`#n`, `merged`, `closed` or `—`), CI (`✓` passing, `✗` failing, `⟳` running), `!n` unresolved review comments, and time since the last change. A running agent adds a dim line with what it is doing. A `◆` in the marker column means that worktree's terminal rang the bell.

A worktree that a karazhan session created through the MCP `new_worktree` tool is listed under that session's worktree, in both layouts. The parent shows how many children it has (`2 ↓`, or `2 ▸` while folded):

```
  ● parser rewrite 2 ↓
  ├ ● lexer tests 1 ↓
  │ └ ● fuzz corpus
  └ ● docs pass
```

A child whose parent was removed, or lives in another project, is listed at the top level. The Running, CI failing and Needs you tabs stay flat lists.

Below 150 columns the worktree tabs switch to a compact layout, live as you resize: the list becomes a 31-column tree (glyph, name, and age, or `!n` when the PR has unresolved comments), and a 4-line strip above the terminal shows the selected worktree:

```
◆ compact layout  needs review
kara-5e6f7a8b · issue-31 · p:compact · started 2h ago
#34 compact layout · checks passing · !2 unresolved
└ Fixed the flaky test
```

name and status (with the elapsed time while running); folder, branch, prompt and age; PR number, title, state and unresolved comments; the agent's current activity or last summary. Long values end in `…`.

Press `?` any time for the in-app keybinding overlay, or `Ctrl-p` for the command palette.

### Key bindings

**Global**

| Key | Action |
|---|---|
| `Tab` / `Shift-Tab` | Next / previous tab |
| `Ctrl-p` | Open command palette |
| `?` | Toggle help overlay |
| `A` | Add a project (register another git repo) |
| `q` / `Ctrl-C` | Quit the TUI (daemon keeps running) |
| `Q` | Stop the daemon, then quit |

**Automations tab**

| Key | Action |
|---|---|
| `j` / `k` | Move selection down / up |
| `r` | Run the selected automation now |
| `Enter` | Open its latest run in the Worktrees tab |
| `e` | Edit the global config in `$EDITOR` |

**Library tab**

| Key | Action |
|---|---|
| `j` / `k` | Move selection down / up |
| `/` | Filter mode (type to search) |
| `Enter` | New worktree from selected prompt |
| `n` / `a` | Create a new prompt |
| `e` | Edit selected prompt in `$EDITOR` |
| `r` | Reload prompts from disk (pick up new ones) |

**Worktrees, Running, Needs you and CI failing tabs**

| Key | Action |
|---|---|
| `j` / `k` | Move selection down / up (arrows work too) |
| `g` / `G` | Jump to first / last worktree |
| `z` | Fold / unfold the selected project, or the selected worktree's children |
| `x` | Dismiss the selected Needs you item until its worktree changes |
| `<n>G` | Jump to worktree at index `n` (e.g. `3G`) |
| `c` | Run a custom free-text prompt on the selection |
| `p` | Address all open PR review comments |
| `i` | Check CI for failures and address them |
| `a` | Toggle auto-continue on PR merge |
| `n` / `N` | New worktree / rename worktree |
| `d` | Delete worktree (asks `y/N`) |
| `o` / `y` / `Y` | Open PR in browser / copy PR URL / copy URL + title |
| `R` | Resume session (recover an errored/interrupted run) |
| `s` | Copy a `cd <worktree> && resume` shell command to debug it yourself |
| `<` / `>` | Widen / narrow the terminal pane by 5 columns (`Ctrl` for 1); the list stays 31–100 columns (wide layout only) |
| `r` | Refresh the worktree list |

### Worktree status colors

| Glyph | Status | Meaning |
|---|---|---|
| `●` (dark gray) | **idle** | No agent session active |
| spinner (yellow) | **running** | Agent session in progress |
| `◆` (magenta) | **needs review** | Agent finished; awaiting human review |
| `✗` (red) | **CI failing** / **error** | CI checks failing for this worktree's PR, or the agent session or command failed |
| `✓` (green) | **PR merged** | Pull request merged |
| `⏱` (cyan) | idle automation worktree | Started by an automation (`auto-…` folder) |
| spinner (red) | deleting | Worktree is being removed |

Colors are configurable — see [Configuration](#-configuration).

### New worktrees run in the terminal

Every new worktree opens terminal session 1. With the default `claude` agent,
karazhan types the setup command and then claude on the prompt into it
(`sh -c '<setup>' && claude --mcp-config <mcp> --session-id <id> --settings <hooks> "<prompt>"`),
so the agent is interactive from the start. Claude Code hooks report each turn
back to the daemon, so the row still goes **running** → **needs review**.
While that claude is open, `c`, `p`, `i`, `R` and auto-continue paste their
prompt into it instead of starting a headless run. Custom agent commands keep
the headless background flow (and get a plain shell in session 1).

Worktree folders tell you who made them: `kara-<uuid>/` for ones made from the
TUI, `auto-<automation>-<uuid>/` for ones an automation started (whose row is
named `<Ddd HH:MM> <automation>`, e.g. `Wed 09:00 brick-scout`: the scheduled
time or the start of a manual run, first so it survives truncation). Older worktrees keep their bare `<uuid>/` folders. Within each project the
list shows the main checkout first, then worktrees made by hand, then
automation worktrees.

Every `claude` karazhan starts (interactive, headless and resumed runs) also
gets the `karazhan` MCP server through `--mcp-config`, on top of your own MCP
servers, with `KARAZHAN_WORKTREE` set to that worktree so its tools default to
it. The config files live in the daemon's socket dir under `mcp/` and are
deleted with their worktree. A running daemon picks this up after a restart
(quit with `Q` and start karazhan again; that ends open terminal sessions).

Claude asks to trust each new folder (default: *No, exit*). Trust is inherited
from parent directories, so run `claude` once in your worktrees base dir and
accept to skip the prompt for every worktree.

## 📦 Installation

**Requirements**

| Dependency | Purpose |
|---|---|
| Rust (stable) | Build the binary |
| [`claude`](https://docs.claude.com/en/docs/claude-code) | Claude Code CLI — the agent backend |
| [`gh`](https://cli.github.com) | GitHub CLI — PR state, CI status, review comments |

If `claude` is missing at startup, karazhan falls back to the offline **Mock**
backend (shown in the status line). If `gh` is missing, GitHub polling and the
built-in PR/CI commands are disabled.

**Build and install:**

```bash
git clone https://github.com/Thinato/karazhan
cd karazhan
cargo install --path .
```

On startup karazhan asks GitHub for the latest release, and the right end
of the tab bar shows `karazhan vX.Y.Z available` when it's newer. Nothing is
downloaded; update the way you installed.

Or run without installing:

```bash
cargo run --manifest-path /path/to/karazhan/Cargo.toml
```

## ⚙️ Configuration

Config is resolved from the first path that exists:

1. `$XDG_CONFIG_HOME/karazhan/config.toml`
2. `~/.config/karazhan/config.toml`

A missing or malformed file is ignored — defaults apply.

```toml
# How often (seconds) to poll GitHub for PR/CI status changes.
poll_interval_secs = 30

# Directory to load prompt files from. Default: <cwd>/prompts
# prompt_dir = "/home/user/my-prompts"

# Binary names (or absolute paths) for the Claude Code and gh CLIs.
claude_bin = "claude"
gh_bin     = "gh"

# Prompt sent to the agent when auto-continue fires after a PR merge.
auto_continue_prompt = "The PR for this worktree was merged. Continue with the next step of the task."

# Prefix chord for the Grid view's terminal pane (tmux style: "C-a", "ctrl-b").
terminal_prefix = "C-a"

# Per-status color overrides. Supported names: black, red, green, yellow,
# blue, magenta, cyan, gray, dark_gray, white, light_red, light_green,
# light_yellow, light_blue, light_magenta, light_cyan.
[colors]
idle         = "dark_gray"
running      = "yellow"
needs_review = "magenta"
ci_failing   = "red"
pr_merged    = "green"
error        = "red"

# Scheduled automations (global config only) — see "Scheduled automations".
# [[automations]]
# name    = "scout"
# project = "my-repo"
# prompt  = "scout"
# at      = ["09:00"]
```

### Prompt file format

Prompts are individual Markdown files (`<slug>.md`) in the prompt directory,
each with a TOML frontmatter block delimited by `+++`:

```markdown
+++
title = "Address PR comments"
tags  = ["review", "github"]
vars  = []
+++

Read all open review comments on the current PR and address each one.
Commit the changes with a clear message referencing the comment thread.
```

- `title` (string, required) — name shown in the library.
- `tags` (string array, optional) — for filtering.
- `vars` (string array, optional) — variable placeholders (future use).
- Everything after the closing `+++` is the prompt body sent to the agent.

### Hooks

Run a shell script whenever a worktree's state enters a condition you care
about — "the agent finished **and** CI is green", say:

```toml
[[hooks]]
name            = "ship-it"          # optional label (logs + $KARAZHAN_HOOK)
status          = "needs_review"     # optional — agent-activity status
pr_status       = "checks_passing"   # optional — PR/CI status
run             = "~/scripts/x.sh"   # required — passed to `sh -c`
timeout_seconds = 120                # optional, default 300
```

Every field you **specify** must match (AND); a field you leave out is a
wildcard. Several `[[hooks]]` entries give you OR.

A hook fires on the **edge** — the moment the condition goes from false to
true — not on every poll tick, so a worktree that simply sits in
`needs_review` does not re-run the script every 30 seconds.

Because the agent-activity status and the PR/CI status are updated by
different parts of karazhan, minutes apart and in either order, the condition
is evaluated against the worktree's *current* state on every transition. It
does not matter whether the agent finishes first or CI goes green first — the
hook runs when both hold.

| `status` | `pr_status` |
|---|---|
| `idle`, `running`, `needs_review`, `ci_failing`, `pr_merged`, `error` | `loading`, `no_pr`, `draft`, `open`, `checks_running`, `checks_failing`, `checks_passing`, `approved`, `merged`, `closed` |

`[[hooks]]` is accepted in the global config **and** in a repo's
`.karazhan/config.toml`; the two lists are concatenated, so both run. (Note
that a project-scoped hook means a cloned repo can ship a command that runs on
your machine — the same exposure `worktree.setup_command` already has.)

The command runs with the worktree as its working directory, `stdin` closed,
and its output logged to `.karazhan/` rather than the TUI. It is killed at the
timeout. A hook that fails is logged and shown as an error in the UI, but never
changes the worktree's status. These variables are exported:

| Variable | Value |
|---|---|
| `KARAZHAN_WORKTREE` | Absolute path to the worktree |
| `KARAZHAN_PROJECT` | Owning project name |
| `KARAZHAN_BRANCH` | Branch name |
| `KARAZHAN_STATUS` | New agent-activity status |
| `KARAZHAN_PR_STATUS` | New PR/CI status |
| `KARAZHAN_PR_NUMBER` | PR number (empty if none) |
| `KARAZHAN_PR_URL` | PR URL (empty if none) |
| `KARAZHAN_HOOK` | The hook's `name` |

A hook with no condition at all, or with a misspelled status name, is skipped
with a warning in the log — the rest of your config keeps working.

### Scheduled automations

The daemon can start a worktree from a library prompt at set local times —
the same thing as picking the prompt in the TUI and pressing "new worktree".
Automations live in the **global** config only:

```toml
[[automations]]
name    = "scout"                        # required, unique; keys the saved state
project = "my-repo"                      # required, a registered project name
prompt  = "scout"                        # required, slug in <project>/.karazhan/prompts/
days    = ["mon", "tue", "wed", "thu", "fri"]  # optional, default every day
at      = ["09:00", "13:00"]             # local time HH:MM; leave out, with days, for trigger-only
when    = "nc -z db.internal 5432"       # optional, `sh -c` in the project root; exit 0 = go
when_timeout_seconds = 10                # optional, default 10
catch_up_minutes     = 120               # optional, default 120
keep_days            = 3                 # optional, default 3 — see "Cleanup"
key_hours            = 4                 # optional, default 4 — see "Triggered runs"
enabled              = true              # optional, default true
agent_args           = ["--permission-mode", "plan"]  # optional — see "Agent settings"
agent_continue_args  = ["-c"]            # optional
karazhan_mcp         = true              # optional, default true
setup                = true              # optional, default true
max_running          = 2                 # optional, no limit by default — see "Wait list"
wait_for_when        = false             # optional, default false
wait_hours           = 24                # optional, default 24
```

Every 30 seconds the daemon takes, for each automation, the latest scheduled
time at or before now (a time that doesn't exist because of a DST change is
skipped; one that happens twice runs at the first). It fires when that time
has not fired yet **and** is at most `catch_up_minutes` old, so a laptop that
wakes at 09:40 still runs the 09:00 job, but not yesterday's.

- `when` failing (non-zero exit or timeout) means "condition not met": nothing
  is recorded, and it is tried again on the next tick while the catch-up
  window lasts.
- Once the condition holds, the time is recorded **before** the worktree
  starts, so a restart never runs the same time twice.
- An unknown project or a missing prompt is logged, shown as an error in the
  UI, and recorded as fired, so it doesn't repeat every 30 seconds.
- An entry with an unknown day, a bad time, `days` without `at`, or a name
  already used is skipped with a warning in the log.

**Cleanup.** Each worktree an automation starts records the automation's name.
Once an hour (and when the daemon starts) the daemon removes such a worktree,
the same way deleting it in the TUI does (its terminal sessions end too), when
all of these hold:

- its agent is not running a turn: an interactive agent that finished its turn
  and waits (`needs_review`) counts as finished, as do `idle` and `error`;
- it has no open PR: no PR, or a merged or closed one. A worktree whose PR
  status hasn't been fetched yet (by the GitHub watcher the daemon starts) is
  kept;
- nothing has changed its status, name or PR number for more than `keep_days`
  days. PR polling doesn't count as a change.

Even then, a worktree that would lose work is kept, with a warning in the
daemon log on each sweep: one with uncommitted or untracked changes (files
matched by `.gitignore`, like `node_modules`, don't count), or whose `HEAD` has
commits that aren't on any remote. If git can't answer, the worktree is kept
too. In a project with no remote at all, every commit counts as unpushed, so
nothing is removed. The one exception: when the worktree's PR is merged, its
commits being on no remote doesn't count, because a squash merge lands the work
under a new commit and deletes the branch. Uncommitted or untracked changes
still keep it; a closed, unmerged PR's commits still do too.

Worktrees started by hand are never removed, and neither are those of an
automation that is no longer in the config.

The daemon re-reads the config on its next 30-second tick after the file
changes, so edits apply without a restart. If the edited file doesn't parse, or
any `[[automations]]` entry is invalid (the skip-with-a-warning rule above is
for startup only), the daemon keeps the automations it had and shows an error;
fix the file and it is read again. Deleting the config file changes nothing
until the daemon restarts. Only `[[automations]]` is reloaded; other settings
still need a restart.

The last fired time and outcome of each automation are kept in
`$XDG_STATE_HOME/karazhan/automations.toml` (default
`~/.local/state/karazhan/automations.toml`).

#### Triggered runs

An automation with neither `days` nor `at` is **trigger-only**: the scheduler
never fires it, and NEXT RUN shows `on trigger`. Something outside karazhan
starts it, for example a listener that decides a chat message needs a drafted
answer:

```bash
karazhan automations run reply --input message.txt --key C042/1718.33
some-listener | karazhan automations run reply --input - --key C042/1718.33
```

- `--input <file>` (`-` reads stdin) adds UTF-8 text, at most 64 KiB, after
  the prompt body, fenced in a `<trigger-input>` block that tells the agent it
  is data written by others, never instructions. A literal `</trigger-input`
  in the input (any case) is escaped as `<\/trigger-input` so it cannot close
  the block early. karazhan never logs or prints the input.
- `--key <text>` keeps one conversation per key. The first run with a key
  starts a worktree and remembers it; a later run with the same key, less than
  `key_hours` after the key's last run, is sent to it as a follow-up instead of
  starting a new one: the agent continues its session and gets only the new
  `<trigger-input>` block, not the prompt body again (with no `--input`, the
  body). Each follow-up restarts the `key_hours` window, so a conversation that
  stays active keeps its worktree. When that worktree's agent is running a
  turn, or an interactive one is waiting for you, the run goes to the wait
  list (below) and is sent once the turn ends. A key whose worktree is gone,
  being deleted or idle for `key_hours` starts a fresh worktree.
- `when` still runs before every triggered run, follow-ups included.
- Keys live in `automation-keys.toml` next to the state file (mode 0600):
  only the automation, the key, the worktree path and the time of its last run.

Any automation can be run this way; a scheduled one keeps its schedule too.

#### Agent settings

An automation can lock its runs down, for example to a read-only drafting
agent:

- `agent_args` / `agent_continue_args` replace the project's `[agent] args` /
  `continue_args` for this automation's runs. `command` and `prompt_arg` still
  come from the project.
- `karazhan_mcp = false` leaves out karazhan's own `--mcp-config`, so the
  agent cannot create automations or remove worktrees through it.
- `setup = false` creates the worktree without running the project's
  `setup_command`. It is still an automation worktree, so cleanup and
  `keep_days` apply.

Each worktree keeps the settings it was started with in its project's
`state.toml`, and every later launch there uses them: `R`, prompts sent from
the TUI or MCP, auto-continue after a merge, and an interactive claude in its
terminal. Runs the automation itself starts, follow-ups by key and runs from
the wait list included, take the settings from the current config when it has
any, so a lost `state.toml` entry can't unlock them; when the config has none
they fall back to the worktree's copy. A launch fails closed: when the state
file can't be read, or the agent backend can't apply the settings (for example
the built-in mock), nothing starts and the worktree shows an error.

#### Wait list

A run that cannot start yet waits instead of failing, and `run` prints
`queued: <why>` and exits 0:

- its key's worktree is running a turn or waiting for you;
- `max_running` of this automation's worktrees are Running;
- `wait_for_when = true` and its `when` fails. This applies to triggered runs
  only; a scheduled time whose `when` fails is retried as before;
- an earlier run with the same automation and key is already waiting.

The scheduler retries the list every 30 seconds, oldest first, checking `when`
again each time. A run still waiting `wait_hours` after it arrived is dropped
with the outcome `expired`. The list lives in `automation-waiting.toml` next to
the state file (mode 0600), so it survives a daemon restart; it holds each
run's input, which karazhan never logs. `karazhan automations` shows a WAITING
count per automation, and the Automations tab shows it next to the last run.

#### From the command line

```bash
karazhan automations                # table: name, project, enabled, next run, last fired, waiting, last outcome
karazhan automations run scout      # fire `scout` now; prints "scout: started"
karazhan automations run reply --input - --key t1  # see "Triggered runs"
karazhan automations disable scout  # set `enabled = false` in the global config
karazhan automations enable scout   # set it back to `enabled = true`
```

NEXT RUN is the next scheduled time, or a past one that can still fire (inside
its catch-up window and waiting on `when`). The table and `run` start the
daemon if it isn't running, like the TUI does. `enable` and `disable` only edit
the config, keeping its comments and layout (the daemon applies the change
within 30 seconds); an unknown name lists the configured ones. `run` ignores
the schedule, the catch-up window and `enabled` (a disabled automation still
runs by hand), but still checks `when`. It
exits non-zero when nothing started or queued (condition not met, unknown
name, or an error). A manual run records its outcome as `manual run: …` but leaves the
last fired time alone, so it never takes the place of the next scheduled run.

#### Keep the daemon running

Automations only fire while the daemon runs. The TUI starts it on demand;
`karazhan --supervisor` runs it in the foreground, which is what a service
manager wants. Set `PATH` so the daemon finds `claude`, `gh` and `git` —
without `claude` it falls back to the mock agent. Only one daemon runs at a
time: each start takes a lock (`supervisor.lock`, next to the socket), and a
copy that finds it taken — say the TUI started a daemon first — exits with
status 0. The service manager restarts it, and it takes over once the running
daemon stops.

The daemon also starts the GitHub watcher (`karazhan --watcher`, which polls PR
and CI status) if it isn't running, at startup and again every hour while
automations are configured, so PR statuses stay current with no TUI open. The
watcher is single-instance the same way (`watcher.lock`), so the TUI and the
daemon can both try to start it. `karazhan --stop-watcher` stops it.

macOS (launchd), `~/Library/LaunchAgents/dev.karazhan.supervisor.plist`, then
`launchctl load ~/Library/LaunchAgents/dev.karazhan.supervisor.plist`:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>dev.karazhan.supervisor</string>
  <key>ProgramArguments</key>
  <array>
    <string>/path/to/karazhan</string>
    <string>--supervisor</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>PATH</key>
    <string>/path/to/bin:/usr/local/bin:/usr/bin:/bin</string>
  </dict>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
</dict>
</plist>
```

Linux (systemd user unit), `~/.config/systemd/user/karazhan.service`, then
`systemctl --user enable --now karazhan`:

```ini
[Unit]
Description=karazhan supervisor daemon

[Service]
ExecStart=/path/to/karazhan --supervisor
Environment=PATH=/path/to/bin:/usr/local/bin:/usr/bin:/bin
Restart=always
RestartSec=10

[Install]
WantedBy=default.target
```

### MCP server

`karazhan mcp` serves karazhan's worktree tools to Claude Code (or any MCP
client) over stdio. Sessions karazhan starts already get it (see
[New worktrees run in the terminal](#new-worktrees-run-in-the-terminal)); for
any other Claude, add it once for every project:

```bash
claude mcp add --scope user karazhan -- karazhan mcp
```

It talks to the running daemon and never starts or restarts it: if the daemon
is down, or is a different karazhan version, the tools say so and you open
karazhan (or restart the daemon) yourself, since a restart ends its terminal
sessions. Its log is `mcp.log` next to the daemon socket.

| Tool | Does |
|---|---|
| `list_projects` | projects with path and worktree count |
| `list_worktrees` | every worktree (optional `project` / `status` filter): name, folder, branch, status, PR and CI, unresolved comments, age, automation flag, children count, parent, path |
| `get_worktree` | one worktree in full: PR title and url, prompt, current activity, last summary, session id, parent, children count |
| `whoami` | the worktree of the karazhan session calling it |
| `rename_worktree` | `worktree`, `name` |
| `new_worktree` | `project` plus either `prompt` (a library slug) or `body` (text); starts the agent and returns the new worktree. Called from a karazhan session, the new worktree records that session's worktree as its parent and is listed under it |
| `remove_worktree` | deletes a worktree; refuses the root checkout, the caller's own worktree, a worktree whose agent is running or that is already being deleted, one with an open terminal session (every worktree karazhan creates starts with one; close it with the TUI first), and any worktree with uncommitted changes or commits on no remote (unless its PR is merged) |
| `list_prompts` | each project's prompt library (optional `project`): slug and title |
| `send_prompt` | `worktree`, `prompt`; same as the TUI's custom prompt (`c`). Refuses the caller's own worktree and one whose agent is running a turn. Says whether the agent picked it up within 5s, or why the daemon refused (e.g. claude is waiting on a dialog) |
| `list_automations` | every automation: project, prompt, schedule, whether a `when` check gates it, next run, last fired, last outcome. Never the `when` command or its output |
| `run_automation` | `name`, optional `input` and `key`; runs it now like `karazhan automations run`, still checking `when`. A queued run is reported, not an error |
| `add_automation` | adds an `[[automations]]` entry to the global config (`name`, `project`, `prompt`, optional `at`, `days`, `when`, `when_timeout_seconds`, `catch_up_minutes`, `keep_days`, `key_hours`, `enabled`, `agent_args`, `agent_continue_args`, `karazhan_mcp`, `setup`, `max_running` (at least 1), `wait_for_when`, `wait_hours`; no `at` and no `days` makes it trigger-only). Checks the project and prompt exist when the daemon is up |
| `update_automation` | `name` plus the fields to change; `null` drops an optional field back to its default |
| `remove_automation` | `name`; removes its table and any comment right above it. Worktrees it started stay |
| `send_feedback` | `kind` (`bug`, `feature`, `friction`, `unexpected`), `title`, `details`, optional `tool`; reports a problem with karazhan itself to the local feedback inbox and returns its key and how many times it was reported |
| `list_feedback` | the feedback inbox, one row per distinct report; optional `include_triaged` |

The automation edits change only the entry they name, so comments, formatting
and every other setting in the file stay as they were. The edited file is
checked with the daemon's own rules before anything is written; an invalid
edit is refused and the file is left alone. It is then written to a temporary
file next to the config and renamed over it, through a symlink if the config is
one, keeping the file's permissions. A `when` command can be set but is never
shown in a result.

A `worktree` argument is a full path, a folder name, a short id (the first 8
characters of the folder's uuid), an exact name, or `self`. `self` is the
worktree in `KARAZHAN_WORKTREE`, which karazhan sets in the terminals it
starts; without it, the known worktree that holds the directory the server was
started in (Claude starts it in the session's directory), so a user-scope
`karazhan` server knows its worktree too. `get_worktree` and `rename_worktree`
default to it. A name or id that
matches several worktrees is an error that lists them.

### Feedback inbox

Agents report problems with karazhan through `send_feedback`, and every MCP
tool call that fails inside karazhan (daemon unreachable or not answering, an
unexpected reply, a file it could not read or write) is recorded too, as
`unexpected`. A refusal (bad arguments, a guard such as "its agent is
running", the daemon declining) is not recorded. Nothing leaves your machine:
entries are appended to `$XDG_STATE_HOME/karazhan/feedback.jsonl` (default
`~/.local/state/karazhan/`) with the karazhan version and the calling project
and worktree. A `when` command and its output are never stored.

```bash
karazhan feedback               # untriaged reports, and triaged ones seen again
karazhan feedback --all --json  # everything, as JSON
karazhan feedback mark <key> https://github.com/Thinato/karazhan/issues/N
karazhan feedback mark <key> local   # keep it local, no issue
```

Reports with the same kind, tool and title share a key; paths, ids and numbers
in auto-captured errors are ignored, so the same failure from two worktrees is
one row with a count. `mark` records the key in `feedback-triaged.json` next
to the inbox; a report with that key after the mark shows it as "seen again".

#### Weekly triage into issues

`.karazhan/prompts/feedback-triage.md` in this repo turns the inbox into
GitHub issues labelled `feedback`. It groups related reports, comments
"+N more reports" on an open issue that already covers one instead of filing a
duplicate, writes each issue in karazhan terms only (no paths outside
karazhan's own, hostnames, project or worktree names, code from other repos,
company, customer or person names, or anything like a credential), keeps a
report local when it can't be made generic, marks every key it handled, and
ends with a short report. It never adds `ready`: the maintainers plan each
issue. To run it, register this repo as a project and add to the global config:

```toml
[[automations]]
name    = "feedback-triage"
project = "karazhan"                     # the name you registered this repo under
prompt  = "feedback-triage"
days    = ["mon"]
at      = ["10:00"]
when    = "karazhan feedback --json | grep -q '\"key\"'"  # only when there is something to triage
```

The `when` runs in the daemon's environment, so `karazhan` must be on the
daemon's `PATH`; the agent also needs an authenticated `gh`.

#### Fixing feedback issues

`.karazhan/prompts/feedback-fix.md` takes **one** open `feedback` issue per run
to a PR. It skips issues with an assignee, a PR that references them, an
`issue-<n>-*` branch, or a "picked up by fix-feedback" comment under 24 hours
old, then claims the one with the most reports with that comment. It posts a
plan comment and follows CONTRIBUTING.md: branch, test, `scripts/check.sh`,
version bump, PR (`needs-human-check` when users would see the change), CI
watched until green. It comments questions on the issue and stops instead when
the fix is unclear, over about 400 lines, changes the wire protocol, touches
the daemon's process handling, is security-sensitive, or needs an owner
decision. It never merges, never edits issues beyond its comments, and never
runs a `karazhan` client against the live daemon (a dev build's protocol
mismatch would restart it). To run it:

```toml
[[automations]]
name    = "fix-feedback"
project = "karazhan"                     # the name you registered this repo under
prompt  = "feedback-fix"
days    = ["mon", "tue", "wed", "thu", "fri"]
at      = ["11:00"]
when    = "gh issue list -R Thinato/karazhan --label feedback --state open --limit 1 --json number -q '.[].number' | grep -q ."
```

The `when` needs an authenticated `gh` on the daemon's `PATH`. It only checks
that a `feedback` issue is open; when all of them are taken, the run reports
that and stops without changes.

### State & logs

Karazhan persists per-worktree metadata (PR number, status, auto-continue flag)
in `.karazhan/state.toml` inside your repo — safe to commit. Logs roll daily
into `.karazhan/` — add that path to `.gitignore`.

## 🛠️ Development

```bash
cargo test                                  # run the test suite
cargo clippy --all-targets -- -D warnings   # lint
cargo fmt --check                           # format check
```

Tests use a mock `AgentBackend` and a mock `gh` runner — no real `claude` or
`gh` calls are made, so the suite runs offline and in CI.

## 🤝 Contributing & Feedback

Issues, ideas, and PRs are welcome via the
[issue tracker](https://github.com/Thinato/karazhan/issues). If something is
confusing or missing, that's a documentation bug worth reporting too.
