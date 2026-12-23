# Truncation caps: one experiment

Raised 2026-07-27.

**Open:** `DEFAULT_MAX_OUTPUT` and `DEFAULT_MAX_OUTPUT_LINES` are much tighter
than opencode's (50 KB / 2000 lines). Measure in hrdr's traces whether the tight
line cap costs a second round trip (a `cargo test` failure, a 60-line diff)
before changing anything.

**What it takes:** one measurement experiment in hrdr traces; only change
defaults if the trace shows the extra round trip.

**Evidence:** `DEFAULT_MAX_OUTPUT` / `DEFAULT_MAX_OUTPUT_LINES`
(`crates/hrdr-tools/src/lib.rs`),
`docs/peer-comparison.md#ideas-gated-on-a-trigger`.
