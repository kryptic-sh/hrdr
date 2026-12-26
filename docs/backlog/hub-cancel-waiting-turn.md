# The hub page cannot stop a failed turn that waits

Raised 2026-12-26. Found by reading, not tried in a browser.

**Open:** after a provider failure the TUI starts the turn again later
(`docs/providers.md`, "Starting a failed turn again"). The hub's cancel request
stops that, but the page shows its Cancel button only while `run_state` is
`running` (`cancelVisible` in `App.svelte`), and a session whose failed turn
waits reports `idle`. Somebody at the page sees the error, but neither that a
try is due nor a way to stop it.

**What it takes:** the hub has to know about the waiting turn and when the next
try is, as a run state or as a field beside `run_state`. The protocol refuses
unknown fields and states alike, so either is a protocol change for hub and node
together. The page then says when the next try is and shows Cancel.

**Evidence:** `cancelVisible` in `crates/hrdr-agent/web/hub/src/App.svelte`;
`cancel_from_hub` in `crates/hrdr-tui/src/app/hub.rs`.
