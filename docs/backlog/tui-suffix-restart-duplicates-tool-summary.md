# Incremental assembly duplicates expanded tool-group summaries

Raised 2026-12-30.

**Open:** when a new entry or streamed delta arrives after an expanded tool
group, `suffix_restart` in `crates/hrdr-tui/src/ui/assembly.rs` restarts at the
child tool's `FinalizedBlock` for the group head while leaving the group's
`DynamicBody::ToolGroup` summary block in the preserved prefix, so
`assemble_transcript` emits a duplicate summary block on every subsequent delta
(N deltas → N+1 stacked `ran 1 command` summary lines). A multi-tool expanded
group with an absorbed empty entry before the last tool also emits a spurious
mid-group summary.

**What it takes:** restart incremental assembly from the group's summary block
(or before the full expanded group) and add regression tests for both 1-tool and
multi-tool expanded groups followed by streamed deltas.

**Evidence:** `suffix_restart` and `assemble_transcript` in
`crates/hrdr-tui/src/ui/assembly.rs`.
