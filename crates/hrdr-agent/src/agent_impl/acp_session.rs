//! The ACP side of an agent: its session binding, modes, quota and commands.

use super::*;

impl Agent {
    /// Inject a pre-connected [`acp::AcpClient`] (for example over an in-memory
    /// `tokio::io::duplex` transport) to be used when initializing the next ACP
    /// session instead of spawning an external binary.
    pub fn set_acp_client(&mut self, client: Arc<acp::AcpClient>) {
        self.set_acp_session(None);
        self.acp_client_override = Some(client);
    }

    /// Record a persisted remote ACP session binding (restored from a saved
    /// [`SessionState`]) to reattach on the next ACP turn. Clears any live ACP
    /// session so the next turn reconnects against the bound session.
    pub fn set_acp_session_binding(&mut self, binding: Option<PersistedAcpSession>) {
        self.set_acp_session(None);
        self.pending_acp_resume = binding;
    }

    /// Replace the live ACP session and publish its quota source into the slot
    /// shared with the agent's handle, or clear the slot when the session goes.
    pub(crate) fn set_acp_session(&mut self, session: Option<acp::session::AcpSession>) {
        self.acp_quota.set(session.as_ref().map(|s| {
            acp::AcpQuota::new(
                s.tier.clone(),
                Arc::clone(&s.client),
                s.spec.billing,
                s.spec.billing_configured,
                Arc::clone(&s.cost),
            )
        }));
        self.acp_session = session;
    }

    /// The slot holding the live ACP session's quota source, readable without
    /// this agent's lock.
    pub(crate) fn acp_quota_slot(&self) -> acp::quota::AcpQuotaSlot {
        self.acp_quota.clone()
    }

    /// Return the current remote ACP session binding for persistence: the live
    /// ACP session if one is open, otherwise any pending resumed binding that
    /// has not yet been reattached.
    pub fn acp_session_binding(&self) -> Option<PersistedAcpSession> {
        if let Some(session) = &self.acp_session {
            return Some(PersistedAcpSession {
                provider: session.spec.name.clone(),
                session_id: session.session_id.clone(),
                reported_cost: session.reported_cost(),
            });
        }
        self.pending_acp_resume.clone()
    }

    /// Whether this agent's active provider is an ACP server.
    pub fn is_acp(&self) -> bool {
        self.resolved.is_acp()
    }

    /// Return the active ACP session's advertised modes and current mode id, or
    /// `None` when no live ACP session is open or the server reported no modes.
    pub fn acp_modes(&self) -> Option<acp::SessionModeState> {
        self.acp_session.as_ref().and_then(|s| s.modes.clone())
    }

    /// The active ACP session's usage source — the plan/tier its `_meta`
    /// advertised (for example `_meta.antigravity.tier`) and its connection's
    /// quota snapshot — or `None` when no live ACP session is open. The returned
    /// handle reads and refreshes the quota without this agent's lock.
    pub fn acp_quota(&self) -> Option<acp::AcpQuota> {
        self.acp_quota.get()
    }

    /// Return the slash commands advertised by the active ACP session via
    /// `available_commands_update`.
    pub fn acp_available_commands(&self) -> Vec<acp::AcpCommandInfo> {
        self.acp_session
            .as_ref()
            .map(|s| s.available_commands.clone())
            .unwrap_or_default()
    }

    /// Switch the active ACP session's mode via `session/set_mode`, falling back
    /// to `session/set_config_option` on the session's `category: "mode"` config
    /// option when the agent answers `-32601` (Method Not Found). A `-32000`
    /// (`authRequired`) reply on either call becomes the typed
    /// [`acp::AcpError::AuthRequired`].
    ///
    /// Returns an error if the agent is not on an ACP provider, no live ACP
    /// session has been started yet, or the requested mode is not in the
    /// server's advertised `available_modes` (when advertised).
    pub async fn set_acp_mode(&mut self, mode_id: &str) -> Result<()> {
        let mode_id = mode_id.trim();
        if mode_id.is_empty() {
            bail!("ACP mode id cannot be empty");
        }
        if !self.resolved.is_acp() {
            bail!("current provider is not an ACP provider");
        }
        let Some(session) = self.acp_session.as_mut() else {
            bail!("no active ACP session yet (send a message first to start the session)");
        };
        if let Some(modes) = &session.modes
            && !modes.available_modes.is_empty()
            && !modes.available_modes.iter().any(|m| m.id == mode_id)
        {
            let available: Vec<&str> = modes
                .available_modes
                .iter()
                .map(|m| m.id.as_str())
                .collect();
            bail!(
                "unknown ACP mode `{mode_id}` (available: {})",
                available.join(", ")
            );
        }
        // A reply that carries a `category: "mode"` option already set the
        // session's mode state; `mode_id` is only written when no reply did.
        let mut mode_from_reply = false;
        match session
            .client
            .session_set_mode(&session.session_id, mode_id)
            .await
        {
            Ok(()) => {}
            Err(acp::AcpError::Rpc(rpc))
                if rpc.code == hrdr_tools::mcp::protocol::JSONRPC_METHOD_NOT_FOUND =>
            {
                let Some(config_id) =
                    acp::config_option_id_by_category(&session.config_options, "mode")
                        .map(str::to_string)
                else {
                    return Err(acp::AcpError::Rpc(rpc).into());
                };
                let updated = session
                    .client
                    .session_set_config_option(&session.session_id, &config_id, mode_id)
                    .await
                    .map_err(|err| {
                        acp::acp_auth_required_error(&session.spec, &session.auth_methods, err)
                    })?;
                if !updated.is_empty() {
                    mode_from_reply = acp::config_options_mode_state(&updated).is_some();
                    session.apply_config_options(updated);
                }
            }
            Err(err) => {
                return Err(acp::acp_auth_required_error(
                    &session.spec,
                    &session.auth_methods,
                    err,
                )
                .into());
            }
        }
        if !mode_from_reply {
            match &mut session.modes {
                Some(modes) => modes.current_mode_id = Some(mode_id.to_string()),
                None => {
                    session.modes = Some(acp::SessionModeState {
                        current_mode_id: Some(mode_id.to_string()),
                        available_modes: Vec::new(),
                    });
                }
            }
        }
        Ok(())
    }
}
