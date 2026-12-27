//! Connecting the configured `[[mcp]]` servers and registering their tools.

use super::*;

impl Agent {
    /// Connect to the configured `[[mcp]]` servers, registering each server's
    /// tools (namespaced `<name>_<tool>`) into the tool set and re-rendering the
    /// system prompt so they're listed. Resilient: a server that fails to start
    /// or handshake is skipped. Returns one human-readable status line per
    /// server (for the frontend to surface). In `jail` nothing is started or
    /// connected; it returns the jail notices — one when an enabled server is
    /// configured, and for the session's agent one when hooks are configured
    /// and turned off (a delegated agent queues that notice in its own
    /// `pending_notices`) — and nothing when neither applies. Call once, after
    /// [`Self::new`], before the first turn; a second call is a no-op (guarded
    /// by `mcp_connected`, while `mcp_configs` stays intact for ACP forwarding).
    /// An agent retired ([`AgentHandle::retire`]) before or during the call
    /// starts no further server; outside `jail` it then returns nothing.
    pub async fn connect_mcp(&mut self) -> Vec<String> {
        if self.mcp_connected {
            return Vec::new();
        }
        self.mcp_connected = true;
        // A jailed agent runs no MCP server: stdio servers are child processes
        // outside the sandbox and `url` servers are remote, and their tools would
        // sit outside the jail set. Language servers run with the checkout as
        // their working directory; a stdio MCP server inherits hrdr's process
        // working directory and a `url` server has none. One notice says so when
        // an enabled server was configured; nothing at all when none was. The
        // hooks notice rides back with it (same jail startup channel) and is
        // produced from the same condition `Agent::new` used to decide hooks.
        if self.sandbox_mode == hrdr_tools::SandboxMode::Jail {
            let mut notices = Vec::new();
            if self.mcp_configs.iter().any(|c| !c.disabled) {
                notices.push(MCP_OFF_IN_JAIL_NOTICE.to_string());
            }
            if self.hooks_disabled_in_jail && !self.delegated {
                notices.push(HOOKS_OFF_IN_JAIL_NOTICE.to_string());
            }
            return notices;
        }
        let configs = self.mcp_configs.clone();
        let mut notices = Vec::new();
        let servers = self.servers.clone();
        for cfg in &configs {
            if cfg.disabled {
                continue;
            }
            let pairs = |m: &HashMap<String, String>| -> Vec<(String, String)> {
                m.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
            };
            // Transport: `url` → HTTP (Streamable, or legacy SSE when
            // `transport = "sse"`), else `command` → stdio.
            let connect = async {
                Some(match (&cfg.url, &cfg.command) {
                    (Some(url), _) if cfg.transport.as_deref() == Some("sse") => {
                        hrdr_tools::McpClient::connect_sse(&cfg.name, url, &pairs(&cfg.headers))
                            .await
                    }
                    (Some(url), _) => {
                        hrdr_tools::McpClient::connect_http(&cfg.name, url, &pairs(&cfg.headers))
                            .await
                    }
                    (None, Some(cmd)) => {
                        hrdr_tools::McpClient::connect_stdio(
                            &cfg.name,
                            cmd,
                            &cfg.args,
                            &pairs(&cfg.env),
                        )
                        .await
                    }
                    (None, None) => return None,
                })
            };
            // Dropping the connect kills what it started.
            let connected = tokio::select! {
                biased;
                () = servers.retired() => break,
                connected = connect => connected,
            };
            let Some(connected) = connected else {
                notices.push(format!("MCP '{}' skipped: no `command` or `url`", cfg.name));
                continue;
            };
            match connected {
                Ok((client, tools)) => {
                    if !servers.hold_mcp(client) {
                        break;
                    }
                    // Exposed names are sanitized and namespaced, so two
                    // different tools can land on one (`fs/read` and `fs_read`,
                    // or server `a_b`'s `c` and server `a`'s `b_c`), or on a
                    // built-in. The first keeps the name; the rest are refused
                    // aloud rather than replacing it.
                    let mut n = 0;
                    let mut refused = Vec::new();
                    for t in tools {
                        let name = t.name();
                        if self.tools.register_new(t) {
                            n += 1;
                        } else {
                            refused.push(format!("`{name}`"));
                        }
                    }
                    notices.push(format!(
                        "MCP '{}': connected ({n} tool{})",
                        cfg.name,
                        if n == 1 { "" } else { "s" }
                    ));
                    if !refused.is_empty() {
                        notices.push(format!(
                            "MCP '{}': skipped {} — the name is already taken by another tool",
                            cfg.name,
                            refused.join(", ")
                        ));
                    }
                }
                Err(e) => notices.push(format!("MCP '{}' failed: {e}", cfg.name)),
            }
        }
        // Nothing is reported for a replaced agent.
        if servers.is_retired() {
            return Vec::new();
        }
        // New tools changed the set the model is told about — rebuild the prompt.
        if servers.has_mcp() {
            self.refresh_system();
        }
        notices
    }
}
