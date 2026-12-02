# AGENTS.md

Project instructions for agents working on hrdr itself. The global
`~/.config/agents/AGENTS.md` still applies; this file adds what a session
working **on** hrdr needs to know and the harness cannot infer.

## Self-update: working on hrdr with hrdr

The session you are running in is built from this checkout. When a change you
landed affects the running harness — prompt templates, tool descriptions, the
TUI, messaging — the `update` tool moves the session onto that build without
losing it.

**How it works.** `update` takes no arguments and returns
`{"status":"deferred","operation_id":…}` immediately. The TUI holds the request
until the current turn ends, then `update_check::admit` validates the checkout:
the working tree must be clean (untracked files included), on `main`, matching
live `origin/main`, and the exact commit must have a successful CI run in the
origin repository (forks supported). A binary built before hrdr learned about
CI's `select jobs` / `CI result` jobs reports every later commit as ineligible;
update once by hand (`cargo install --path apps/hrdr`) to get past it.

**What happens next depends on the OS.** On Windows a coordinator outlives the
process as a staged copy of the current binary and runs
`cargo install --path apps/hrdr --locked --force` into the default Cargo bin, so
the installed image can be replaced while the coordinator runs from elsewhere; a
failed install recovers the committed session on the retained prior binary. The
`ReplaceFileW` / write-through `MoveFileExW` promotion helper in
`update_coordinator.rs` is `#[cfg(all(windows, test))]` only — the production
path is `cargo install --force`, not an atomic executable replacement. On Unix
the install happens while the session keeps running, then hrdr gives the
terminal back and `exec`s the installed binary, which claims the checkpoint as
its own successor and continues the interrupted turn.

**When to use it.** After committing a change to hrdr that the rest of this
session should run on — and before continuing work that depends on it. Check the
gate first with `hrdr update-check --json` (non-mutating) or `hrdr --build-info`
for what binary you are actually on. Do not reach for it after every commit, on
a dirty tree, or as a way to reload an experiment: it refuses a dirty checkout,
and there is no rollback beyond the retained previous binary.

**When it refuses.** The handoff runs only when the session is quiescent: no
active turn, no steering queue, no background tasks or watches, no user shell,
no browser login, no pending compaction or save, no peer messages waiting, and
an empty composer, stash and attachment tray. Finish or cancel that work first;
it is not carried across the restart.

**What it does not promise.** Handoff records are checksummed and flushed, and
recovery restores the newest validated checkpoint — best effort, not strict
crash durability: a sudden power loss may lose or ambiguously preserve the
newest handoff. Queues, child tasks and watches are not preserved; recovery
restores the saved conversation and continues the turn, nothing else.

**Status: partly done — check before relying on it (note dated 2026-12-02).**
The tool itself is shipped and works for a quiescent session on Windows and
Unix; this machine runs 0.19.0 at `8e66cb2b`, clean. What is **not** done is
carrying work across the restart: the handoff requires queues, child tasks,
watches and drafts to be empty first, and broadening it is an open owner
decision in `docs/backlog.md` (queue item 8). Until that lands, do not treat
`update` as a way to restart with work outstanding — finish or park the work,
then update.

**Update this note when the state changes.** Before using the tool, confirm
readiness with `hrdr update-check --json` and `hrdr --build-info`; before
trusting this paragraph, check whether the broadening item is still in the
backlog. When it ships, rewrite the status above and delete the backlog entry —
a stale "in progress" note is the same defect as a stale backlog.

## Project bookkeeping

- Unsolved work and decisions: `docs/backlog.md` (delete an entry when it
  ships).
- Intended work, in order: `docs/plan/00-index.md` and one file per phase.
