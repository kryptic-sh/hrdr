# Memory written before the SHA-256 slug re-key is silently invisible

_2027-01-02_, seen in the navio-core session's transcript: `memory_view` with no
name answered `(no project memory yet — save some with memory_write)` while the
same project's memory files sat in the previous slug folder.

**Open:** `2a302aa` (2026-12-21) re-keyed session and memory folders from
`DefaultHasher` to a SHA-256 suffix on the cwd slug (`cwd_slug`,
`crates/hrdr-agent/src/paths.rs`), and left the old folders on disk unread. For
sessions that is stated (`docs/sessions.md`), but for memory it is silent: a
project's `projects/<old-slug>/` memory is never read, and `memory_view` says
the scope is empty. The navio-core session spent much of its context
rediscovering them by hand — `~/.claude/projects/…/memory`,
`~/.gemini/antigravity-cli/brain`, hrdr's own source and history — and rewriting
18 memory files (`memory_view`/`memory_search`/`memory_write` ×18).

**What it would take:** pick one:

- migrate: on load (or first write) move/merge an old-slug project folder into
  the current slug when the flattened prefix matches and the folder is not
  already present; or
- tell: when the project scope is empty, look for sibling `<prefix>-*` folders
  and answer "memories from an earlier folder key are at …" (the session could
  then decide), and/or name the other scope (`scope: "global"`) in the empty
  message (`view_index` in `crates/hrdr-tools/src/memory.rs`).

The same question applies to sessions: an old-slug session folder is not listed
or resumed — say so in `/resume` (or migrate) rather than showing nothing.

**Evidence:**
`~/.local/share/hrdr/memory/projects/home-mxaddict-projects-mxaddict-navio-core-5382d581ab6a7e67/`
(Dec 12, 8 files) versus the current `…-2707f31dbcfe0f5e/`; transcript
`~/.local/share/hrdr/sessions/home-mxaddict-projects-mxaddict-navio-core-2707f31dbcfe0f5e/session.jsonl`
(`memory_view` at seq 70 returns the empty note; `memory_write` ×18 after).
