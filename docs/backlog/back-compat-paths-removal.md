# Delete the back-compat paths that break “no migration before 1.0”

Raised 2026-12-20.

**Open:** six legacy paths remain, each needing one deletion slice with its
migration tests:

- `SessionState`'s hand-written `Deserialize` folding v1 sessions plus
  `provider_unset` and its TUI handling (`adopt_state`);
- the embedded-transcript fallback in `SessionState.transcript` /
  `Session::load_path_tail_first`;
- the legacy flat layout scanned by retention and sub-agent sweeps
  (`sweep_sessions`, `session/retention.rs`);
- the bespoke "old split provider/model keys" error (`legacy_error`,
  `agents_dir.rs`);
- the `session_message` `agent` argument ("Legacy cross-session selector",
  `session_tools.rs`);
- the raw-name fallback in `auth_store`.

**What it takes:** one deletion slice per item with its migration tests
(`docs/architecture.md#no-migration-before-10`).

**Evidence:** all six symbols still present in the tree as listed; seam review
2026-12-20.
