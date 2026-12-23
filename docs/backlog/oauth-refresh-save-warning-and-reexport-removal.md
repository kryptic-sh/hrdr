# OAuth refresh-save failure is silent; drop unused re-exports

Raised 2026-10-16; decided 2026-12-23: warn on the status line and drop the
unused re-exports.

**Open:** `oauth::coordinated_oauth_access` drops the result of saving a rotated
token (`let _ = save_oauth_entry_at(...)`); a refresh whose rotated token could
not be saved goes unnoticed. Decided: surface it as a warning on the status
line. Also drop the unused `valid_access_token` and `apply_cache_breakpoints`
public re-exports (a `pub use` removal from published crates is a pre-1.0 minor
API break); no workspace crate imports the re-exports; the only caller is
`crates/hrdr-llm/src/client/request.rs`, using
`crate::types::apply_cache_breakpoints`. The test-only token-endpoint override
question is its own [owner item](oauth-token-endpoint-override.md).

**What it takes:** status-line warning plumbing and tests, remove the
re-exports; detail in `docs/security.md`.

**Evidence:** `crates/hrdr-agent/src/oauth.rs` (`coordinated_oauth_access`,
`valid_access_token`), `hrdr-llm/src/lib.rs`.
