# hrdr docs

The index of everything under `docs/`. Install steps, configuration and usage
are in the root [`README.md`](../README.md); these pages are the deeper
reference and the project's own bookkeeping.

## How these docs are organized

- **A topic has one owner.** Facts, measurements, decisions already made and
  declined ideas live in the doc that owns the topic; other docs link to it.
  They do not live in the backlog or in a plan.
- **`backlog.md` holds only open work:** what was raised and not done, and the
  decisions waiting on the owner. A shipped or closed item is deleted, not
  annotated; `git log` is the history.
- **A plan is deleted when it ships.** What it left undone goes to the backlog,
  what it established goes to the owning doc, and its line in `plan/00-index.md`
  is marked done without a link. A topic doc never cites a plan's slice ids
  ("plan 21 Slice 6a"): the plan file is deleted when it ships, and the citation
  dies with it.
- **Moves are kept apart from content edits.** A move-only commit changes no
  wording; links and indexes are updated in the same commit.

Where things live: a topic doc is a top-level `docs/<kebab-topic>.md`, listed
below when it is added; `plan/` holds one file per phase, listed in
`plan/00-index.md`; a shipped phase's file is deleted when it is closed out.

## Reference

- [messaging.md](messaging.md): session messaging, covering discovery, local and
  cross-machine delivery, signing and trust tiers, and the harnesses it bridges.

## Plans and backlog

- [plan/00-index.md](plan/00-index.md): the phase plans, one file per phase, in
  build order, with each one's status.
- [backlog.md](backlog.md): open work only: what was raised and not done, with
  the reason, plus decisions waiting on the owner.
