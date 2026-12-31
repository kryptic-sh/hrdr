# Agent messages render as expandable summary lines

Raised 2027-01-01 by the owner.

**Open:** agent-to-agent messages (peer/sub-agent messages and relayed peer
messages) currently render as full peer blocks (`received_lines` /
`relayed_lines` in `crates/hrdr-tui/src/ui/peer.rs`) with a direction header and
the whole Markdown body. They should render as a single summary line by default
and expand to the full message details when clicked.

Summary shapes (owner):

- received: `received message from {agent}: {first line of message}`
- sent: `sent message to {agent}: {first line of message}`

Rules:

- `{first line of message}` is the first non-empty/content line of the message
  (sanitized display label, width-aware/truncated with ellipsis as needed).
- Keep the existing direction colors (`BlockKind::PeerReceived` vs `PeerSent`;
  `theme.peer_received_border`/`peer_received_bg` vs
  `theme.peer_sent_border`/`peer_sent_bg`) so received vs sent stays visually
  distinct in the collapsed row and expanded block.
- Click (and keyboard activation where the TUI supports it) toggles the full
  message body/details in place; expansion state stays stable across redraws and
  new events; collapsed by default.
- For relayed peer messages, name the target agent in `sent message to {agent}`
  (include the sender where it matters, but keep the requested summary shape);
  check whether the hub PWA needs the same rendering when it forwards peer
  events later.
- Tests: exact collapsed text for received/sent (first-line extraction, empty or
  multiline bodies), expand/collapse click toggle and body rendering, direction
  colors/block kinds preserved, width truncation, stability on redraw/new
  events.

**Evidence:** `crates/hrdr-tui/src/ui/peer.rs`,
`crates/hrdr-tui/src/ui/block.rs` (`BlockKind::PeerSent`/`PeerReceived`),
`crates/hrdr-tui/src/ui/assembly.rs`, `crates/hrdr-transcript` (`PeerIdentity`),
`crates/hrdr-tui/src/ui/mod.rs`.
