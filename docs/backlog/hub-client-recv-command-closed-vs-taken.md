# Hub client `recv_command` closed-vs-taken states

Raised 2026-12-25 (remaining minor note from the retired plan 20).

**Open:** `HubClientHandle::recv_command` returns `Option<VerifiedHubCommand>`
and returns `None` both when the command receiver has already been taken via
`take_commands` and when the command channel is closed. Callers cannot tell a
programming misuse from a disconnected link.

**What it takes:** return a typed result/enum (for example `Taken` versus
`Closed`) or document and test the chosen contract; update the few tests that
call `recv_command` directly.

**Evidence:** `crates/hrdr-agent/src/hub/client.rs`
(`HubClientHandle::take_commands`, `recv_command`); the TUI takes the receiver
once in `crates/hrdr-tui/src/app/hub.rs`.

**Options:** fail loudly on a second receive (panic/error only in tests), or add
a small state result while keeping the current `Some(command)` path unchanged.
