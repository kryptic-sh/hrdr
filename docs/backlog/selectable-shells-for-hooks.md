# Selectable shells for hooks

Raised 2026-10-14.

**Open:** both hook paths (file hooks and lifecycle hooks in `hooks.rs`) still
call `Shell::detect()` unconditionally with no recorded decision: decide whether
hooks get shell selection or close as default-only.

**What it takes:** an owner choice: (a) give hooks the same shell selection the
`shell` tool offers (per-hook shell config; more config surface and tests), or
(b) close as default-only. `docs/tools.md#shell-selection` records the `shell`
tool and `!command` choices.

**Options:** (a) per-hook shell selection, or (b) close as default-only.

**Recommendation (not an answer):** (b) close as default-only — `hooks.rs` calls
`Shell::detect()` unconditionally and `!command` is also default-only, so hook
config stays simple.

**Evidence:** `crates/hrdr-tools/src/hooks.rs`.
