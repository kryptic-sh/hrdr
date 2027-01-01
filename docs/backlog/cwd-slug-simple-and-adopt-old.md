# Per-project folders: simpler slug, hash only when long or colliding

_2027-01-02_, owner decision: "use the simpler slug logic and use only hash
suffix when the slug is too long or collides".

**Open:** `cwd_slug` (`crates/hrdr-agent/src/paths.rs`) flattens a cwd by
replacing every non-alphanumeric with `-`, lowercasing, and always appending 16
hex of SHA-256 — so `foo-bar` and `foo_bar` collide in the readable prefix (kept
apart only by the hash), every folder carries the opaque suffix, and the
2026-12-21 re-key from `DefaultHasher` to SHA-256 silently orphaned every older
project-memory and session folder (`memory_view` answers "no project memory yet"
for navio-core although its files sit under an earlier key).

**The shape agreed:**

- **Slug** = the cwd with its path separators (`/`, and `\` on Windows) and the
  characters Windows rejects replaced by `-`, `_`, `.` and case kept (case
  folded on Windows only, as `normalize_cwd` does now); no hash suffix.
- **Hash suffix only when needed**: `<slug>-<16 hex of SHA-256>` when the slug
  exceeds `CWD_SLUG_MAX_BYTES` (truncate the prefix to fit), or when the plain
  slug already belongs to a different cwd. Detecting the second needs a marker
  in the folder — a small `cwd` file written beside the session/memory data and
  compared on open; a hash-suffixed folder from a collision is checked the same
  way.
- **Adopt old folders**: on lookup, if the plain folder does not exist but a
  sibling carrying the flattened (old) prefix of the same cwd does, move/merge
  it to the new name (memory files merged without losing the newer; session
  files moved). When several candidate siblings match, do not guess:
  `memory_view` names them ("memories under an earlier folder key: …") instead
  of saying the scope is empty, and the sessions list may say the same.
- **One-time sweep on the first start** (owner, 2027-01-02): the first hrdr
  instance launched after the upgrade migrates _all_ legacy folders, not only
  the cwd in use — the cwd of a legacy `sessions/<old-slug>/` comes from its
  session files' `cwd`, and a memory folder of the same old slug migrates with
  it; a memory folder with no recoverable cwd is left for the on-demand lookup.
  Moves/merges as above, idempotent (new folders carry the marker), and the
  sweep reports what it moved or skipped. It takes a disk lock under the data
  root so two instances started together cannot race: the holder sweeps, any
  other instance skips.
- **Empty-scope reply** names the other scope too (`scope: "global"`).

**Touches:** `crates/hrdr-agent/src/paths.rs` and its callers (`session/mod.rs`,
`session/store.rs`, `session_host/*`, `system_prompt.rs`,
`hrdr-app/src/sessions.rs`, `hrdr-app/src/commands/helpers.rs`), the memory
scope dir resolution and `view_index` in `crates/hrdr-tools/src/memory.rs`,
`docs/sessions.md`, `docs/memory.md`, tests with pinned slugs. Migration/
adoption must have a test with a folder named in the old scheme.
