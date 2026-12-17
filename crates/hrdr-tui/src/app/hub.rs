//! Remote-control hub client lifecycle, `/remote-control` command, live event
//! forwarding, and verified `Origin::User` command execution for the TUI.

use hrdr_agent::AgentEvent;
use hrdr_agent::hub::{
    HubCapabilities, HubClient, HubClientConfig, HubCommand, HubEvent, HubRunState,
    HubSessionRegistration, VerifiedHubCommand,
};
use hrdr_agent::messaging::InstallKey;

use tokio::task::JoinHandle;

use super::{App, TurnMsg};

/// Abort-on-drop guard for the background task forwarding hub commands into `App::tx`.
pub(super) struct HubForwarderGuard(JoinHandle<()>);

impl Drop for HubForwarderGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn local_machine_name() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "localhost".to_string())
}

impl App {
    /// Current [`HubRunState`] derived from live TUI session state.
    pub(super) fn current_hub_run_state(&self) -> HubRunState {
        if self.ask_open() {
            HubRunState::WaitingAsk
        } else if self.running() || self.turn_handle.is_some() {
            HubRunState::Running
        } else {
            HubRunState::Idle
        }
    }

    /// Build a fresh [`HubSessionRegistration`] snapshot from the active session.
    pub(super) fn build_hub_registration(&self) -> HubSessionRegistration {
        let session_id = self
            .state()
            .id
            .clone()
            .unwrap_or_else(super::messaging::provisional_session_id);
        let session_name = if self.state().name.trim().is_empty() {
            self.dir_cwd
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_string)
                .unwrap_or_else(|| session_id.clone())
        } else {
            self.state().name.clone()
        };
        let main = self.panes.main();
        HubSessionRegistration {
            session_id,
            session_name,
            machine: local_machine_name(),
            cwd: self.dir_cwd.display().to_string(),
            provider: main.provider().to_string(),
            model: main.model().to_string(),
            run_state: self.current_hub_run_state(),
            capabilities: HubCapabilities {
                live_stream: true,
                interrupt: true,
                ask: true,
                approvals: false,
            },
        }
    }

    /// Publish an updated registration snapshot to the hub if connected.
    pub(super) fn sync_hub_registration(&self) {
        if let Some(hub) = &self.hub_client {
            hub.update_registration(self.build_hub_registration());
        }
    }

    /// Emit `TurnStart` and refresh `run_state` on the hub when a turn launches.
    pub(super) fn notify_hub_turn_start(&self) {
        if let Some(hub) = &self.hub_client {
            hub.update_registration(self.build_hub_registration());
            hub.send_event(HubEvent::TurnStart);
        }
    }

    /// Emit `TurnEnd` and refresh `run_state` on the hub when a turn settles.
    pub(super) fn notify_hub_turn_end(&self, error: Option<String>) {
        if let Some(hub) = &self.hub_client {
            hub.send_event(HubEvent::TurnEnd { error });
            hub.update_registration(self.build_hub_registration());
        }
    }

    /// Emit `AskPrompt` and refresh `run_state` when a new `ask` modal opens.
    pub(super) fn notify_hub_ask_prompt(&self) {
        if let Some(hub) = &self.hub_client {
            if let Some(ask) = &self.ask {
                hub.send_event(HubEvent::AskPrompt {
                    request_id: ask.request_id.clone(),
                    question: ask.question.clone(),
                    options: ask.options.clone(),
                });
            }
            hub.update_registration(self.build_hub_registration());
        }
    }

    /// Forward a live [`AgentEvent`] to the hub if remote control is active.
    pub(super) fn forward_agent_event_to_hub(&self, ev: &AgentEvent) {
        let Some(hub) = &self.hub_client else {
            return;
        };
        let hub_ev = match ev {
            AgentEvent::Text(text) => HubEvent::TextDelta { text: text.clone() },
            AgentEvent::Reasoning(text) => HubEvent::ReasoningDelta { text: text.clone() },
            AgentEvent::ToolStart { id, name, args } => HubEvent::ToolStart {
                id: id.clone(),
                name: name.clone(),
                args: args.clone(),
            },
            AgentEvent::ToolOutput { id, chunk } => HubEvent::ToolOutput {
                id: id.clone(),
                chunk: chunk.clone(),
            },
            AgentEvent::ToolEnd {
                id,
                name,
                result,
                ok,
            } => HubEvent::ToolEnd {
                id: id.clone(),
                name: name.clone(),
                result: result.clone(),
                ok: *ok,
            },
            AgentEvent::Notice(message) => HubEvent::Notice {
                message: message.clone(),
            },
            AgentEvent::Usage {
                prompt_tokens,
                completion_tokens,
                cost_usd,
                session_cost_usd,
                ..
            } => HubEvent::Usage {
                prompt_tokens: *prompt_tokens,
                completion_tokens: *completion_tokens,
                cost_usd: *cost_usd,
                session_cost_usd: *session_cost_usd,
            },
            AgentEvent::History(_)
            | AgentEvent::Steered(_)
            | AgentEvent::PeerDelivered { .. }
            | AgentEvent::PeerRelayed { .. }
            | AgentEvent::TodoUpdated(_)
            | AgentEvent::TurnDone => return,
        };
        hub.send_event(hub_ev);
    }

    /// Start the outbound hub client using `[hub]` config and the local [`InstallKey`].
    pub(super) fn connect_hub(&mut self) -> Result<String, String> {
        if let Some(hub) = &self.hub_client {
            return Ok(format!(
                "remote-control: {} ({}, {})",
                hub.status().summary(),
                hub.config().addr,
                hub.config().hub_fingerprint
            ));
        }
        let client_cfg = HubClientConfig::from_hub_config(&self.cfg.hub).map_err(|reason| {
            format!(
                "remote-control not configured ({reason}). Add [hub] to config.toml:\n  \
                 [hub]\n  addr = \"hub.example.ts.net:9877\"\n  \
                 public_key = \"<base64 Ed25519 key>\"\n  \
                 noise_public_key = \"<base64 X25519 key>\""
            )
        })?;
        let key_path = InstallKey::default_path()
            .map_err(|err| format!("failed to resolve install key path: {err}"))?;
        let install_key = InstallKey::load_or_create(&key_path)
            .map_err(|err| format!("failed to load install key: {err}"))?;

        let registration = self.build_hub_registration();
        let summary = format!(
            "remote-control: connecting to {} ({})",
            client_cfg.addr, client_cfg.hub_fingerprint
        );
        let mut handle = HubClient::start(install_key, client_cfg, registration);
        if let Some(mut cmd_rx) = handle.take_commands() {
            let tx = self.tx.clone();
            self.hub_forwarder = Some(HubForwarderGuard(tokio::spawn(async move {
                while let Some(cmd) = cmd_rx.recv().await {
                    if tx.send(TurnMsg::HubCommand(cmd)).await.is_err() {
                        break;
                    }
                }
            })));
        }
        self.hub_client = Some(handle);
        Ok(summary)
    }

    /// Auto-connect at startup when `--remote-control` / `hub.auto_connect = true` is set.
    pub(crate) fn spawn_auto_connect_hub(&mut self) {
        if self.cfg.hub.auto_connect {
            self.auto_connect_hub();
        }
    }

    pub(super) fn auto_connect_hub(&mut self) {
        if let Err(msg) = self.connect_hub() {
            self.toasts.warn(msg);
        }
    }

    /// Disconnect from the remote-control hub and stop the command forwarder.
    pub(super) fn disconnect_hub(&mut self) {
        self.hub_forwarder = None;
        self.hub_client = None;
    }

    /// `/remote-control [on|off|status]` slash command handler.
    pub(super) fn remote_control_cmd(&mut self, arg: &str) {
        let sub = arg.trim().to_ascii_lowercase();
        match sub.as_str() {
            "" | "status" => {
                let msg = if let Some(hub) = &self.hub_client {
                    format!(
                        "remote-control: {} · addr: {} · fingerprint: {}",
                        hub.status().summary(),
                        hub.config().addr,
                        hub.config().hub_fingerprint
                    )
                } else {
                    let addr = self.cfg.hub.addr.as_deref().unwrap_or("(not configured)");
                    let fp = self
                        .cfg
                        .hub
                        .effective_fingerprint()
                        .unwrap_or_else(|| "(not configured)".to_string());
                    if self.cfg.hub.addr.is_none() || self.cfg.hub.public_key.is_none() {
                        format!(
                            "remote-control: off · addr: {addr} · fingerprint: {fp}\n\
                             Configure [hub] (addr, public_key, noise_public_key) in config.toml \
                             and run `/remote-control on`."
                        )
                    } else {
                        format!(
                            "remote-control: off · addr: {addr} · fingerprint: {fp} \
                             (run `/remote-control on` to connect)"
                        )
                    }
                };
                self.toasts.info(msg);
            }
            "on" | "connect" => match self.connect_hub() {
                Ok(msg) => {
                    self.toasts.info(msg);
                }
                Err(msg) => {
                    self.toasts.warn(msg);
                }
            },
            "off" | "disconnect" => {
                if self.hub_client.is_some() {
                    self.disconnect_hub();
                    self.toasts.info("remote-control: disconnected");
                } else {
                    self.toasts.info("remote-control: already off");
                }
            }
            _ => {
                self.toasts.info("usage: /remote-control [on|off|status]");
            }
        }
    }

    /// Execute an authenticated `Origin::User` command received from the pinned hub.
    pub(super) fn handle_hub_command(&mut self, verified: VerifiedHubCommand) {
        match verified.command {
            HubCommand::Prompt { text } | HubCommand::Steer { text } => {
                let _ = self.submit_input_routed(text, false);
                self.sync_hub_registration();
            }
            HubCommand::Cancel => {
                if self.turn_handle.is_some() || self.running() {
                    self.cancel_turn();
                    self.sync_hub_registration();
                }
            }
            HubCommand::AskReply {
                request_id,
                option,
                chat_about_it,
            } => {
                if self.ask_open()
                    && self
                        .ask
                        .as_ref()
                        .is_some_and(|ask| ask.request_id == request_id)
                {
                    if chat_about_it {
                        self.answer_front_ask(hrdr_tools::AskReply::ChatAboutIt);
                    } else if let Some(idx) = option {
                        self.pick_ask_row(idx);
                    } else {
                        self.cancel_front_ask();
                    }
                }
            }
            HubCommand::ApprovalReply { .. } => {
                // Guardrail approval modal is not yet interactive in Slice 1.
            }
        }
    }
}
