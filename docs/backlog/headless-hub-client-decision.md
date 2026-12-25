# Headless `hrdr run` hub client decision

Raised 2026-12-20 (former plan 20 open item, carried by plan 21 Slice 16).

**Open:** whether headless `hrdr run` sessions should register and connect to
`hrdr hub`. Only interactive TUI sessions do today; `--remote-control` sets
`config.hub.auto_connect`, and `connect_hub`/`HubClient` is reached only from
the TUI (`crates/hrdr-tui/src/app/hub.rs`).

**What it takes:** a decision, then either headless registration/forwarding
wiring or recording TUI-only as final.

**Evidence:** `apps/hrdr/src/headless.rs`, `apps/hrdr/src/main.rs`
(`--remote-control`), `crates/hrdr-agent/src/hub/client.rs`, plan 21 Slice 16.

**Options:** connect headless runs (needs transcript forwarding and history
semantics), or keep the hub TUI-only.

**Recommendation (not an answer):** keep the hub TUI-only — `connect_hub` and
`HubClient` are reached only from the TUI, and headless has no forwarding or
history path.
