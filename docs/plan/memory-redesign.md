# Memory redesign: plain files, native edits, harness-held metadata

Owner, 2027-01-02: redesign the memory tool so edits are native (like `read` and
`write`), and take the good ideas from Claude Code, Codex, agy (Gemini
antigravity) and opencode. Research notes on the four harnesses sit in
[memory.md](../memory.md#how-other-harnesses-do-it).

## What the research says

- **Claude Code** runs two tiers: human instructions (CLAUDE.md + path-scoped
  `.claude/rules/`) and agent-written memory (`memory/` per repo, `MEMORY.md`
  index of 200 lines / 25 KB injected, one file per memory read on demand). It
  keeps dedicated memory tools
  (`memory_read/list/write/append/str_replace/ delete`) **and** ordinary file
  tools on the folder, prefers targeted edits over whole-file rewrites, stamps
  `modified` itself, refuses secrets, warns the model to `memory_list` before
  creating, errors when the index is over its cap, and never carries memory text
  into a compaction summary.
- **opencode** has no agent memory at all — only instruction files, with
  on-demand nested loading and mid-session change deltas.
- **Codex** separates always-on `AGENTS.md` from a background-generated, mostly
  read-only `memories/` store (off by default, model cannot rewrite it,
  append-only `ad_hoc` notes, citations when used).
- **agy** has the richest static model: rule triggers (`always_on`,
  `model_decision` = inject path + description only, `glob`, `manual`), a 20k
  token budget that demotes large files to pointers, cumulative path-deduped
  scopes, and `/learn` (propose → human approves) — but silently discards a rule
  with a bad trigger.

## Design

**Files stay plain Markdown** — a store per scope (`global/`,
`projects/<slug>/`) with an index and one file per memory, git-diffable and
human-editable, as today.

1. **Native editing.** The memory roots are writable by the ordinary `edit` and
   `write` tools (and readable by `read`) wherever the agent's cwd is, and only
   inside those roots. Targeted `edit` diffs replace the whole-body
   `memory_edit` rewrite that churned 276 KB across one batch of sessions.
2. **A small tool surface for what file tools cannot do.** Keep `memory_search`
   (ranked, multi-term, across scopes) and `memory_write` for creating a new
   memory with its metadata; drop `memory_view` (the index is a file) and
   `memory_edit`/`memory_delete` as tool wrappers once `edit`/`remove` reach the
   store. A create goes through the tool so the harness can stamp it.
3. **Harness-held metadata.** Frontmatter `name`, `description`, `type`
   (`user|feedback|project|reference`), `paths:` (glob list, agy-style: a memory
   whose paths do not match is injected as a pointer, not a body), `modified`
   (stamped by the harness on every write, mtime as the read fallback) and
   `origin` (session id). Files without frontmatter still load (today's
   Claude-Code-copied stores load unchanged).
4. **A derived index.** `MEMORY.md` stays the human-facing list and the injected
   one, but the harness renders it from the topic files' frontmatter at load and
   after every write: a memory the index does not list gets its line and a
   pointer to a file that is gone is dropped. A line the index already holds for
   a memory that exists is kept verbatim, so a hand edit to the index is not
   lost — and, as a consequence, a hand edit to a memory file's own frontmatter
   shows in the index only once that memory is rewritten through the memory
   tools (Slice 2's native edit path makes that rewrite the thing the harness
   does after an edit).
5. **Write-time guards**, in the create tool and in a post-write check for the
   file tools on a memory root: keep the stored `type` when a rewrite omits it;
   warn when the new text scores high against an existing memory; error when the
   index is over its cap, naming the fix; point a scope miss at the scope that
   holds the slug; refuse secret-shaped content.
6. **Compaction and injection.** Injection stays index-only (bounded at the cap,
   degrading to pointers rather than truncating), re-injected after `/compact`
   and `/clear`; no memory text enters a compaction summary. The pre-compaction
   nudge waits for a save or a declared "nothing to save"
   ([pre-compaction-memory-nudge-missed.md](../backlog/pre-compaction-memory-nudge-missed.md))).
7. **Sub-agent scopes.** An optional per-agent memory root (Claude Code's
   `agent-memory/<agent>/`), off by default, for sub-agents that need their own
   notes without polluting the project store.
8. **Curation.** A suggest-only audit (a reviewer pass over a memory against the
   sessions that wrote it, proposing stale or duplicate entries for deletion),
   plus a `/memory` review path for the owner.

**Not copied:** opencode's no-memory stance (hrdr wants agent-written memory),
Codex's hidden background extraction and off-by-default store (opaque, model
cannot curate), agy's silent discard of a bad rule trigger (hrdr validates
loudly).

## Slices

- **Slice 1 — Format and derived index.** Frontmatter schema with read
  compatibility for today's files and Claude Code's; harness `modified` stamp;
  index regenerated from topic files at load; tests for a file without
  frontmatter, a drifted index and a hand edit. **Landed** (what is now true is
  in [memory.md](../memory.md)): `paths:`/`modified`/`origin` in frontmatter
  with the `metadata:` read fallback, the harness stamping `modified` and
  `origin` on write, and the index rendered from the files at load (rewritten
  when it drifted) and after every write, keeping a line the index already holds
  for a memory that exists. `paths:` has no reader yet — the scoped injection is
  Slice 4 — and a missing `modified` still falls back to nothing rather than the
  file's mtime.
- **Slice 2 — Native edit path.** Memory roots reachable by `read`/`write`/
  `edit` (and confined there) from any cwd; sandbox and jail rules for the
  roots; the create tool with metadata; retire `memory_view`/`memory_edit`/
  `memory_delete` wrappers and update the prompt and tool docs. **Must also:**
  with native `edit` the ordinary way a memory changes, a hand edit to a memory
  file's frontmatter no longer reaches the index (Slice 1 keeps the index line
  it already holds for a memory until that memory is rewritten through the
  tools), so the post-write check on a memory root has to re-derive that
  memory's pointer.
- **Slice 3 — Write-time guards.** Type preservation, duplicate warning (reusing
  search scoring), index-cap error, scope-miss hint, secret refusal, each with a
  test.
- **Slice 4 — Injection and compaction.** `paths:`-scoped pointer injection,
  budget demotion to pointers, re-inject after compaction, exclude memory text
  from summaries, gate the pre-compaction nudge.
- **Slice 5 — Sub-agent scopes and curation.** Per-agent memory root; the
  suggest-only audit and the `/memory` review path.

**Done when** a memory can be created, edited with a targeted diff and deleted
using the ordinary file tools, the index lists every memory file under the right
type and keeps a hand-edited line (re-derived for the memory a write touched, so
an edit's new description shows at once), an old store loads unchanged, and the
guards in Slice 3 reject the failure modes the 2027-01-02 session review found.
