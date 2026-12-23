---
name: tickets
description: create and update tickets for tasks in the context or backlog
---

Turn the open tasks in this session — the project's backlog and anything
unfinished in the conversation — into tickets on its issue tracker. Never
duplicate: an existing ticket covering the task gets the new information as a
**comment**.

1. **Pick the tracker.** The repo's remote decides — `git remote -v`, or the
   README/CONTRIBUTING when there is no remote: `github.com` → GitHub's `gh`;
   `gitlab.com` or a self-hosted GitLab remote → GitLab's `glab`; a JIRA project
   → `acli`. Confirm the CLI is installed AND authenticated (`gh auth status`,
   `glab auth status`, acli's equivalent); if not, stop and name the missing
   login. No remote, or several plausible trackers? Ask which to use.

2. **Learn the tool, don't recall it.** Run `:cli <tool>` (gh, glab, acli) and
   follow it: confirm the create/search/comment commands exist on THIS
   installation before running them, and read the project's open issue list
   (`gh issue list`, `glab issue list`, acli's search) so the dedup step has the
   real state, not a guess. For `acli` in particular, do not write its
   subcommands from memory — its interface varies by installation; read its
   help.

3. **List the candidates.** Read the backlog in the project's own layout: its
   `AGENTS.md` or docs index, else whichever exists, followed as found:
   `docs/backlog/README.md`, `docs/backlog.md` or a root `backlog.md`. With none
   there is no backlog to read: use only what the conversation raised. Open each
   item that has its own file. Collect actual open work — skip anything that is
   not work (a dated record, a declined idea, a standing rule). Add unfinished
   items from the conversation not tracked. If there is nothing, say so and
   stop; do not invent tasks.

4. **Check each candidate against existing tickets.** Search by the task's
   distinctive words — title keywords, the file or symbol it names — with
   `gh search issues "<words>" --repo <owner>/<repo>`,
   `glab issue list --search "<words>"`, or acli's search, and skim the open
   list for a match. A ticket is a match when it covers the same task, not
   merely similar wording.
   - **Match found** → do NOT create. If the new material adds anything the
     ticket does not already say (a status change, a repro, a decision, a link),
     add it as a comment on that ticket (`gh issue comment <n> --body "…"`,
     `glab issue note <n> -m "…"`, acli's comment). If the existing ticket
     already says it all, add nothing and note the match.
   - **No match** → create a ticket. Title: the task in one line. Body: what the
     backlog or conversation says — the failure or ask, the mechanism,
     acceptance criteria — plus a pointer to the item when the task came from
     the backlog.
   - When the task came from a backlog item, put the ticket's issue number on
     its line in the layout's form (for `docs/backlog/README.md`:
     `- [Title](kebab-name.md) (#123)`); with no backlog, write nothing.

5. **Report what happened, ticket by ticket**: created (with the URL or id read
   back from the CLI's output — a success exit code is not proof; the created
   ticket must be visible in the output), commented on (which ticket, what was
   added), or matched-and-skipped (which ticket). Name anything you could not
   create or comment on and why.
