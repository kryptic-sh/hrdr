# Hub server CLI config-file loading

Raised 2026-12-25 (remaining note from the retired plan 20).

**Open:** `hrdr hub` takes its listen/token/auth/advertise options from flags
and environment variables only; paired peers come from the agent config
(`AgentConfig::load_diagnosed`), but the hub server's own options have no config
file table.

**What it takes:** decide whether a `[hub_server]`-style table (or reusing
`[hub]` for the serving side) should set `node_listen_addr`, `http_listen_addr`,
token handling and auth, then validate and document it. Keep secrets in
env/token-file, never a checked-in config.

**Evidence:** `apps/hrdr/src/hub_cli.rs` (`HubArgs`, `load_hub_paired_peers`,
`resolve_hub_options`); `crates/hrdr-agent/src/config/tables.rs` (`HubConfig` is
the client-side `[hub]` table).

**Options:** flags/env only (document as intentional), or add a validated config
table with `--config`/default discovery and preserve flag/env precedence.
