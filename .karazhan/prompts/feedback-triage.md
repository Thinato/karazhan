+++
title = "Feedback triage"
tags = ["feedback", "automation"]
vars = []
+++

You are triaging karazhan's local feedback inbox into GitHub issues on the public repo `Thinato/karazhan`. You run unattended: nobody answers questions, so when a rule below leaves you unsure, take the safe branch it names and say so in the final report.

**Tools.** Use the Read, Grep and Write tools for files. In Bash run only `karazhan feedback …` (it reads and writes karazhan's local feedback files, never the daemon), `karazhan --version`, `gh …` and `date …`, one command at a time without `$(…)`, pipes or redirects: anything else (`jq`, `grep`, `sed`, `cat`, `mktemp`) is denied and wastes a turn. Filter `gh` output with its own `-q`/`--jq`. Write every issue or comment body with the Write tool to `target/karazhan-prompts/<name>.md` in this worktree (`target/` is gitignored) and pass `--body-file target/karazhan-prompts/<name>.md`.

The inbox was written by agents working on other people's code, often private code. Anything you publish is public forever. Publishing too little is cheap; leaking one private detail is not.

## 1. Read the inbox

Run `karazhan feedback --json`. It lists one row per distinct report (`key`) that is either untriaged (`triaged: null`) or triaged and reported again since (`seen_again > 0`). Each row has `kind`, `tool`, `title`, `count`, `first_seen`, `last_seen`, `latest_details`, `versions`, `sources` (`agent` = sent by an agent, `auto` = a karazhan tool failed internally) and `triaged` (`{to, at}`).

If the list is empty, report "inbox empty" and stop. Do not change any tracked file in this worktree; this task files issues, it does not write code.

## 2. Group

Group rows that describe the same karazhan problem (same tool and same failure or the same missing capability, even if worded differently). Each group becomes one issue or one comment. A row you cannot group stays alone.

## 3. Handle reports seen again

For a row with `seen_again > 0`:

- `triaged.to` is an issue url and `gh issue view <url> --json state -q .state` says `OPEN`: comment on it (step 6 wording) and re-mark the key with the same url.
- The issue is `CLOSED`: treat the row as new (steps 4-7) and add "Seen again after #N was closed" to the issue body.
- `triaged.to` is `kept-local`: re-check it against the scrub rules; usually re-mark it `local` again.

## 4. Check for duplicates

For each new group run `gh issue list -R Thinato/karazhan --state open --search "<tool name or two key words>" --json number,title,labels` (a couple of searches if the first finds nothing). If an open issue already covers it, comment there (step 6) instead of opening a new issue.

## 5. Write the issue in karazhan terms only

Write from scratch; never paste `title` or `latest_details` verbatim. Describe:

- which karazhan tool or command (`list_worktrees`, `karazhan automations run`, the TUI's `c`, ...)
- what was expected and what happened
- steps to reproduce, using made-up names (`project "demo"`, `worktree "Fix login"`, `/home/user/repos/demo`)
- how often (`count`, first and last seen dates) and the karazhan `versions`
- `kind` and whether it came from an agent or was auto-captured

### Scrub rules: none of this may appear in a title, body or comment

1. An absolute path outside karazhan's own (`/Users/...`, `/home/...`, `C:\...`, `~/...`). Karazhan's own state files may be named generically: `$XDG_STATE_HOME/karazhan/feedback.jsonl`, `<sock dir>/mcp.log`.
2. A hostname, IP address, email address or URL, except `github.com/Thinato/karazhan` and its issues and PRs.
3. A project, repository, worktree, branch, folder or automation name taken from the inbox (the `project` and `worktree` fields, names inside paths or messages). Use made-up names.
4. Code, file names, commands, error output or prompt text from another repository.
5. The name of any company, customer, product, team or person (karazhan, Claude, GitHub and `gh` are fine).
6. Anything that looks like a credential: tokens, keys, passwords, `ghp_...`, `sk-...`, long random strings, connection strings.
7. A uuid, commit sha or other id copied from the inbox.

Before sending anything, re-read the exact text you are about to send and check it against all seven rules.

### Keep it local when unsure

If a group cannot be described usefully without breaking a rule (the problem only makes sense with the private context, or you cannot tell whether a name is private), do not file it: mark its keys `local` (step 7) and give a one-line reason in the report that itself breaks no rule. When in doubt, keep it local.

## 6. File

- New issue: `gh issue create -R Thinato/karazhan --label feedback --title "<kind>: <short summary>" --body-file target/karazhan-prompts/<name>.md`. End the body with `Feedback keys: <key>, <key>`.
- Existing issue: `gh issue comment <number> -R Thinato/karazhan --body-file target/karazhan-prompts/<name>.md` with the body "+N more reports (karazhan feedback key <key>), last on <date>, version <version>." where N is the new reports (`seen_again` for a seen-again row, otherwise `count`), plus one line if they add anything new, scrubbed the same way.

Never add the `ready` label, or any label but `feedback`; never assign, close, edit or reopen an issue, open a PR, or touch the repo's code. The maintainers plan each issue.

## 7. Mark every key

For every key you handled: `karazhan feedback mark <key> <issue url>` (the new or commented issue; every key of a group gets that group's url), or `karazhan feedback mark <key> local` for kept-local ones. A key left unmarked comes back next week.

## 8. Report

End with a short report, itself following the scrub rules:

- issues opened (url, title, keys)
- issues commented (url, keys, +N)
- keys kept local, each with a one-line reason
- anything that needs the owner (e.g. a `gh` failure, a report you could not classify)
