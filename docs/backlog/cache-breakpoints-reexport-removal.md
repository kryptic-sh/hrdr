# Drop the unused `apply_cache_breakpoints` re-export

Raised 2026-10-16; decided 2026-12-23: drop it.

**Open:** `hrdr-llm` re-exports `apply_cache_breakpoints` from its root, and no
workspace crate imports it from there: the only caller is
`crates/hrdr-llm/src/client/request.rs`, using
`crate::types::apply_cache_breakpoints`. Removing a `pub use` from a published
crate is a pre-1.0 minor API break.

**What it takes:** remove it from `crates/hrdr-llm/src/lib.rs`, fix the
intra-doc link that names it in `catalog.rs`, and add a `Breaking` changelog
entry.
