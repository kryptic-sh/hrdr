# Expanded activity summaries have no background of their own

2027-01-01

A collapsed activity summary (thinking + grouped tool calls,
`assemble_transcript` in `crates/hrdr-tui/src/ui/assembly.rs`) expands into its
members: each thought and tool call renders as its own block with its usual
block background (`BlockKind::Reasoning`, `BlockKind::Tool`), which reads like
the surrounding transcript. There is no visual boundary telling the user where
the expanded section starts and stops.

The owner wants the expanded area to carry its own background colour, so the
member rows read as one clearly delimited region.

## What it would take

- A theme surface for an expanded section's body, distinct from the transcript
  page and from the members' own block backgrounds
  (`crates/hrdr-tui/src/theme.rs`).
- Apply it across the section's members (thoughts, grouped calls, and their
  separators) so the colour is continuous from the first member to the last,
  without recolouring the summary line itself or the blocks outside the section.
- Readable contrast in the light and dark themes and at the 16-colour depth.
- Tests in `crates/hrdr-tui/src/ui/assembly/tests.rs` that the expanded members
  carry the section background and the neighbouring blocks do not.
