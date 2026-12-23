# The usage ledger loses the next entry after a torn tail

Raised 2026-12-24.

**Open:** the usage ledger does not guard against a torn tail. A line cut off by
a crash or a full disk leaves the file without a trailing newline;
`record_usage_ledger_entry_at` in `crates/hrdr-agent/src/provider_usage.rs`
appends one whole line with `write_all` but never checks the tail, so the next
entry joins the fragment and `aggregate_usage_ledger_at` skips both as malformed
JSON.

**What it takes:** start the next entry on a fresh line when the ledger does not
end in one, reusing the shared `ends_mid_line` helper from
`crates/hrdr-agent/src/trust.rs` (same crate), with a test that a torn tail
keeps the earlier entries readable and the next entry lands whole.

**Evidence:** `crates/hrdr-agent/src/provider_usage.rs`
(`record_usage_ledger_entry_at`, `aggregate_usage_ledger_at`),
`crates/hrdr-agent/src/trust.rs` (`ends_mid_line`).
