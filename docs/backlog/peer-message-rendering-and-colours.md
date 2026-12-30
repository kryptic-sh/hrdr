# Peer session messages need clearer rendering and sent/received colours

Raised 2026-12-31 (owner).

**Open:** messages sent to and received from other sessions render like plain
system/notice text and look ugly in the transcript. The owner wants a clearer
message presentation with distinct backgrounds and left side-bar colours for
messages sent to another session and messages received from one, so the seam
reads as a real message exchange rather than generic system output.

**What it takes:** give peer-sent and peer-received transcript entries their own
presentation in the TUI — distinct `BlockKind` backgrounds and left borders (or
equivalent theme slots) applied where `PeerDelivered` / `PeerRelayed` entries
are rendered (`crates/hrdr-transcript/src/transcript.rs`,
`crates/hrdr-tui/src/ui/mod.rs`, `crates/hrdr-tui/src/ui/assembly.rs`), plus
tests for both directions and theme/ASCII fallbacks. Review the current
`[peer DM …]` text framing and layout while there.
