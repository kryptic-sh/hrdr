//! Connecting the configured `[[mcp]]` servers and registering their tools.

use super::*;
use crate::redact::push_secret;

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
                        let mut env = pairs(&cfg.env);
                        if mcp_session_active() {
                            env.retain(|(key, _)| key != crate::MCP_SESSION_ENV);
                            env.push((crate::MCP_SESSION_ENV.to_string(), "1".to_string()));
                        }
                        hrdr_tools::McpClient::connect_stdio(&cfg.name, cmd, &cfg.args, &env).await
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
                Err(e) => notices.push(format!(
                    "MCP '{}' failed: {}",
                    cfg.name,
                    connect_failure(&e, cfg)
                )),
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

/// Why a server did not connect: the whole chain of causes, without the URLs
/// and credentials it can quote. The notice reaches the transcript.
fn connect_failure(error: &anyhow::Error, cfg: &McpServerConfig) -> String {
    let mut text = format!("{error:#}");
    // The URL as a request used it, and as it was configured.
    let requested = error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<reqwest::Error>()?.url())
        .map(reqwest::Url::as_str);
    for url in requested.chain(cfg.url.as_deref().filter(|url| !url.is_empty())) {
        text = text.replace(url, "<url>");
    }
    // A server can echo what it was sent.
    let mut secrets = Vec::new();
    for value in cfg.headers.values() {
        push_secret(&mut secrets, value);
        // The token alone, without its scheme.
        if let Some(token) = value.split_whitespace().last() {
            push_secret(&mut secrets, token);
        }
    }
    if let Some(url) = cfg
        .url
        .as_deref()
        .and_then(|url| reqwest::Url::parse(url).ok())
    {
        push_secret(&mut secrets, url.username());
        push_secret(&mut secrets, url.password().unwrap_or_default());
        // As written in the URL, and decoded.
        for pair in url.query().unwrap_or_default().split('&') {
            push_secret(&mut secrets, pair.split_once('=').map_or(pair, |(_, v)| v));
        }
        for (_, value) in url.query_pairs() {
            push_secret(&mut secrets, &value);
        }
    }
    redact_secrets(&text, &secrets)
}

/// Whether this process belongs to an MCP-started session and must pass the
/// recursion marker on to every child server.
fn mcp_session_active() -> bool {
    std::env::var_os(crate::MCP_SESSION_ENV).is_some_and(|value| {
        let value = value.to_string_lossy();
        let value = value.trim();
        !value.is_empty() && value != "0"
    })
}
