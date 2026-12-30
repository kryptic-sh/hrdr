//! `hrdr acp`: ACP v1 agent server over stdio.
//!
//! Stdout carries newline-delimited JSON-RPC 2.0 only; all diagnostics stay on
//! stderr through the same stderr-sink logging setup as `hrdr mcp`.

use hrdr_agent::AgentConfig;

/// Run the ACP server with this process's resolved configuration.
pub(crate) async fn run(config: AgentConfig, explicit_jail: bool) -> anyhow::Result<()> {
    hrdr_agent::acp::server::run(hrdr_agent::acp::server::ServerOptions {
        config,
        explicit_jail,
    })
    .await
    .map_err(anyhow::Error::from)
}
