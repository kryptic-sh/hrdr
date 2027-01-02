//! Remote-control hub client lifecycle, `/remote-control` command, live event
//! forwarding, and verified `Origin::User` command execution for the TUI.

use hrdr_agent::AgentEvent;
use hrdr_agent::hub::{
    HubCapabilities,
    HubClient,
    HubClientConfig,
    HubCommand,
    HubEvent,
    HubOpenAsk,
    HubQueuedPrompt,
    HubRunState,
    HubSessionRegistration,
    VerifiedHubCommand,
    validate_hub_registration,
};
use hrdr_agent::messaging::InstallKey;

use tokio::task::JoinHandle;

use super::{
    App,
    HubDisconnectState,
    TurnMsg,
    UserShellCancelOutcome,
};

/// Abort-on-drop guard for the background task forwarding hub commands into `App::tx`.
pub(super) struct HubForwarderGuard(JoinHandle<()>);

impl Drop for HubForwarderGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// What the hub knows about this session: its registration, the note about a
/// failed turn that waits, and the prompts queued behind the running turn.
#[derive(PartialEq)]
pub(super) struct HubSnapshot {
    registration: HubSessionRegistration,
    failed_turn_note: Option<String>,
    queued: Vec<HubQueuedPrompt>,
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
    ///
    /// Registers under the conversation's hub id for as long as it lives: the
    /// saved [`hrdr_agent::SessionState::hub_id`], else the session id, minting
    /// a fresh hub id when the conversation has neither, so the first prompt's
    /// session id never re-registers the conversation under a second record.
    pub(super) fn build_hub_registration(&mut self) -> HubSessionRegistration {
        let session_id = self.state_mut().hub_registration_id();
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
            },
        }
    }

    /// Publish an updated registration snapshot to the hub if connected.
    ///
    /// The client sends the updated `Register` frame before any event queued
    /// after this call, so a session-id change is announced before the
    /// `StatusUpdate` naming the new run_state; identical snapshots are skipped.
    /// The `StatusUpdate` also says when a failed turn waits and what is queued
    /// behind the running turn.
    pub(super) fn sync_hub_registration(&mut self) {
        if self.hub_client.is_none() {
            self.hub_synced = None;
            return;
        }
        let snapshot = HubSnapshot {
            registration: self.build_hub_registration(),
            failed_turn_note: self.failed_turn_note(),
            queued: self
                .panes
                .main()
                .pending
                .iter()
                .map(hrdr_agent::PendingMessage::hub_queued)
                .collect(),
        };
        if self.hub_synced.as_ref() == Some(&snapshot) {
            return;
        }
        let reg = &snapshot.registration;
        if validate_hub_registration(reg).is_err() {
            return;
        }
        let Some(hub) = &self.hub_client else {
            return;
        };
        hub.update_registration(reg.clone());
        hub.send_event(HubEvent::StatusUpdate {
            run_state: reg.run_state,
            detail: snapshot.failed_turn_note.clone(),
            queued: snapshot.queued.clone(),
        });
        self.hub_synced = Some(snapshot);
    }

    /// Publish the queued prompts to the hub when the queue changed, and state
    /// the whole status again when the link comes back.
    ///
    /// The main pane's pending list is the one queue — the same list the TUI
    /// draws its `Queued` blocks from — so a prompt sent mid-turn and the drain
    /// at the next round boundary reach the hub with no second copy of the queue
    /// here. Called for every pane sync, which is where that list is refreshed;
    /// a queue that did not move (the common case) sends nothing.
    ///
    /// A hub that restarted, or a link that dropped and returned, has a fresh
    /// record and an empty stream: what the node last said — its queue and its
    /// failed-turn note — would be missing from it until the next change, so a
    /// link that comes back clears the synced snapshot and states it again.
    ///
    /// This runs on a drawn frame, so the re-state reaches the hub only while
    /// the TUI keeps drawing frames: a queue behind a running turn, whose
    /// spinner keeps them coming, is stated again; a status that changed while
    /// an idle session drew no frame — a queued special delivery, the
    /// failed-turn note — waits for the next frame something else causes.
    pub(super) fn sync_hub_queued(&mut self) {
        let link_status = self
            .hub_client
            .as_ref()
            .map(hrdr_agent::hub::HubClientHandle::status);
        let link_back = matches!(
            (&self.hub_link_status, &link_status),
            (
                Some(
                    hrdr_agent::hub::HubConnectionStatus::Reconnecting { .. }
                        | hrdr_agent::hub::HubConnectionStatus::Disconnected
                ),
                Some(hrdr_agent::hub::HubConnectionStatus::Connected),
            )
        );
        self.hub_link_status = link_status;
        if self.hub_client.is_none() {
            return;
        }
        if link_back {
            self.hub_synced = None;
            self.hub_asks_synced = None;
        }
        let pending = &self.panes.main().pending;
        let synced = self.hub_synced.as_ref().is_some_and(|snapshot| {
            snapshot.queued.len() == pending.len()
                && snapshot.queued.iter().zip(pending).all(|(sent, message)| {
                    sent.text == message.text && sent.origin == message.hub_origin()
                })
        });
        if !synced {
            self.sync_hub_registration();
        }
        // The open ask queue rides the same frame, so a link that came back
        // re-states it and a queue that did not change sends nothing.
        self.sync_hub_asks();
    }

    /// Take the note about a failed turn back, if the hub has one.
    pub(super) fn withdraw_failed_turn_note(&mut self) {
        if self
            .hub_synced
            .as_ref()
            .is_some_and(|synced| synced.failed_turn_note.is_some())
        {
            self.sync_hub_registration();
        }
    }

    /// Emit `TurnStart` and refresh `run_state` on the hub when a turn launches.
    pub(super) fn notify_hub_turn_start(&mut self) {
        self.sync_hub_registration();
        if let Some(hub) = &self.hub_client {
            hub.send_event(HubEvent::TurnStart);
        }
    }

    /// Emit `TurnEnd` and refresh `run_state` on the hub when a turn settles.
    pub(super) fn notify_hub_turn_end(&mut self, error: Option<String>) {
        self.sync_hub_registration();
        if let Some(hub) = &self.hub_client {
            hub.send_event(HubEvent::TurnEnd { error });
        }
    }

    /// Emit `AskPrompt` and refresh `run_state` when a new `ask` modal opens.
    ///
    /// The open queue goes out first: the page keeps a card per prompt and
    /// settles it against the queue, so a prompt whose question is in the queue
    /// is still answerable.
    pub(super) fn notify_hub_ask_prompt(&mut self) {
        self.sync_hub_registration();
        self.sync_hub_asks();
        let Some(hub) = &self.hub_client else {
            return;
        };
        if let Some(ask) = &self.ask {
            hub.send_event(HubEvent::AskPrompt {
                request_id: ask.request_id.clone(),
                question: ask.question.clone(),
                options: ask.options.clone(),
            });
        }
    }

    /// The open ask queue as the hub draws it: every ask the queue holds, in
    /// arrival order — the page's front first — each named by the request id a
    /// `HubCommand::AskReply` may address.
    fn hub_open_asks(&self) -> Vec<HubOpenAsk> {
        self.pending_asks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|ask| HubOpenAsk {
                request_id: super::ask::hub_ask_request_id(ask.id),
                question: ask.question.clone(),
                options: ask.options.clone(),
            })
            .collect()
    }

    /// Publish the open ask queue to the hub when it changed, and state the
    /// whole queue again when the link comes back.
    ///
    /// The queue is a snapshot, not a delta (`HubEvent::AskQueue`): every
    /// message states what is open now, so a question that was answered, closed
    /// or dropped leaves the page's queue view without a second message saying
    /// which one. An empty queue is stated too — that is what closes the view —
    /// so a reconnected link re-states it rather than leaving a page that
    /// missed the drain believing a question is still open.
    pub(super) fn sync_hub_asks(&mut self) {
        if self.hub_client.is_none() {
            self.hub_asks_synced = None;
            return;
        }
        let asks = self.hub_open_asks();
        if self.hub_asks_synced.as_ref() == Some(&asks) {
            return;
        }
        if let Some(hub) = &self.hub_client {
            hub.send_event(HubEvent::AskQueue { asks: asks.clone() });
        }
        self.hub_asks_synced = Some(asks);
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
            // The hub page is a static feed of lines, so it keeps the whole
            // announced wait as one notice — the same text, and the same wire
            // event, a retry has always sent it.
            AgentEvent::Retry(notice) => HubEvent::Notice {
                message: notice.message(),
            },
            // Every user turn reaches history through `Steered` — typed here,
            // sent from the hub, or queued mid-turn — and peer, tool and harness
            // messages never emit it, so this is the user's own prompt alone.
            AgentEvent::Steered(text) => HubEvent::UserMessage { text: text.clone() },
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
            AgentEvent::History { .. }
            | AgentEvent::Quota(_)
            | AgentEvent::PeerDelivered { .. }
            | AgentEvent::PeerRelayed { .. }
            | AgentEvent::TodoUpdated(_)
            | AgentEvent::TurnDone => return,
        };
        hub.send_event(hub_ev);
    }

    /// True while startup `auto_resume` is pending or in flight.
    pub(super) fn auto_resume_pending(&self) -> bool {
        self.pending_auto_resume
            || self.auto_resume_in_flight
            || self.pending_jailed_resume.is_some()
    }

    /// Start the outbound hub client using `[hub]` config and the local [`InstallKey`].
    pub(super) fn connect_hub(&mut self) -> Result<String, String> {
        // A local connect attempt cancels any deferred hub-originated disconnect;
        // a stale `HubDisconnect` for the old connection must not touch the new one.
        self.pending_hub_disconnect = None;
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
        // Wait for startup auto-resume to settle before connecting: the initial
        // registration must carry the resumed session id, never a provisional
        // `new-<pid>` id that is replaced moments later. Validate the config and
        // load the key first so a broken `[hub]` still reports its real error.
        if self.auto_resume_pending() {
            self.deferred_hub_connect = true;
            return Ok(
                "remote-control: waiting for auto-resume to settle before connecting".to_string(),
            );
        }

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
        self.hub_generation = self.hub_generation.wrapping_add(1);
        self.hub_client = Some(handle);
        // The registration is known, but not a failed turn that waits. Said also
        // when none does: the hub may still have the note of a process that died.
        self.hub_synced = None;
        self.sync_hub_registration();
        // The open ask queue is stated too, empty or not: a hub that restarted
        // has no record of a question still open here.
        self.hub_asks_synced = None;
        self.sync_hub_asks();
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

    /// Run a deferred hub connection once startup auto-resume has settled.
    pub(super) fn maybe_connect_deferred_hub(&mut self) {
        if !self.deferred_hub_connect || self.auto_resume_pending() {
            return;
        }
        self.deferred_hub_connect = false;
        self.auto_connect_hub();
    }

    /// Disconnect from the remote-control hub and stop the command forwarder.
    pub(super) fn disconnect_hub(&mut self) {
        self.pending_hub_disconnect = None;
        self.deferred_hub_connect = false;
        self.hub_generation = self.hub_generation.wrapping_add(1);
        self.hub_forwarder = None;
        self.hub_client = None;
        self.hub_synced = None;
        self.hub_asks_synced = None;
    }

    /// `/remote-control [on|off|status]` slash command handler.
    pub(super) fn remote_control_cmd_origin(
        &mut self,
        arg: &str,
        from_hub: bool,
    ) -> Result<(), String> {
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
                    if self.deferred_hub_connect {
                        format!(
                            "remote-control: waiting for auto-resume to settle before connecting \
                             · addr: {addr} · fingerprint: {fp}"
                        )
                    } else if self.cfg.hub.addr.is_none() || self.cfg.hub.public_key.is_none() {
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
                Ok(())
            }
            "on" | "connect" => match self.connect_hub() {
                Ok(msg) => {
                    self.toasts.info(msg);
                    Ok(())
                }
                Err(msg) => {
                    if from_hub {
                        return Err(msg);
                    }
                    self.toasts.warn(msg);
                    Ok(())
                }
            },
            "off" | "disconnect" => {
                self.deferred_hub_connect = false;
                if self.hub_client.is_some() {
                    if from_hub {
                        // The ack must reach the hub before the link is torn
                        // down; `handle_hub_command` schedules the flush and
                        // disconnects once it completes.
                        if self.pending_hub_disconnect.is_none() {
                            self.pending_hub_disconnect =
                                Some(HubDisconnectState::Requested(self.hub_generation));
                        }
                    } else {
                        self.disconnect_hub();
                    }
                    self.toasts.info("remote-control: disconnected");
                } else {
                    self.toasts.info("remote-control: already off");
                }
                Ok(())
            }
            _ => {
                let message = "usage: /remote-control [on|off|status]".to_string();
                if from_hub {
                    return Err(message);
                }
                self.toasts.info(message);
                Ok(())
            }
        }
    }

    /// Execute an authenticated `Origin::User` command received from the pinned hub.
    ///
    /// Every command is acknowledged exactly once, after validation and
    /// execution: `ok: true` only when it was accepted and applied.
    pub(super) fn handle_hub_command(&mut self, verified: VerifiedHubCommand) {
        let result = match &verified.command {
            HubCommand::Prompt { text } => self.route_hub_prompt(text.clone()),
            HubCommand::Cancel => {
                self.cancel_from_hub();
                Ok(())
            }
            HubCommand::AskReply {
                request_id,
                option,
                chat_about_it,
            } => self.apply_hub_ask_reply(request_id, *option, *chat_about_it),
        };
        let pending_disconnect = self.pending_hub_disconnect;
        match result {
            Ok(()) => {
                match pending_disconnect {
                    Some(HubDisconnectState::Requested(generation))
                        if generation == self.hub_generation && self.hub_client.is_some() =>
                    {
                        self.pending_hub_disconnect =
                            Some(HubDisconnectState::Flushing(generation));
                        let flushed = verified.ack_flushed(true, None);
                        let tx = self.tx.clone();
                        tokio::spawn(async move {
                            flushed.await;
                            let _ = tx.send(TurnMsg::HubDisconnect(generation)).await;
                        });
                    }
                    Some(HubDisconnectState::Flushing(generation))
                        if generation == self.hub_generation && self.hub_client.is_some() =>
                    {
                        // A second off while the first flush is in flight: ack
                        // only, never schedule a duplicate disconnect.
                        verified.ack(true, None);
                    }
                    _ => {
                        if matches!(
                            self.pending_hub_disconnect,
                            Some(HubDisconnectState::Requested(generation))
                                if generation != self.hub_generation || self.hub_client.is_none()
                        ) {
                            self.pending_hub_disconnect = None;
                        }
                        self.sync_hub_registration();
                        verified.ack(true, None);
                    }
                }
            }
            Err(error) => {
                // An unrelated failing command must not cancel a queued
                // `/remote-control off` disconnect.
                verified.ack(false, Some(error));
            }
        }
    }

    /// Remote Cancel: stop an active model turn (discarding queued user prompts
    /// without restoring them into the composer). When no turn is active, discard
    /// queued user envelopes and drop queued commands; special deliveries
    /// (peers, tool reports, harness notes, orchestrator instructions) stay
    /// queued in both cases and are reported as kept. Let go of a failed turn
    /// that waits, cancel a running `!command`, and settle blocking pending
    /// asks, leaving a queued question open. Emits a
    /// transcript summary and a `Notice` when anything was stopped, discarded or
    /// kept; it is a no-op only when nothing is active, queued, or awaiting
    /// delivery and no failed turn waits (a finished `!command` output still owed
    /// to the model is discarded and reported).
    fn cancel_from_hub(&mut self) -> String {
        let mut parts: Vec<String> = Vec::new();
        let model_active = self.running() || self.turn_handle.is_some();
        let had_ask = self.ask_open() || self.ask.is_some();

        let settled_asks = if model_active {
            let outcome = self.cancel_model_turn(false);
            parts.push("cancelled active model turn".to_string());
            if outcome.discarded > 0 {
                parts.push(format!("discarded {} queued message(s)", outcome.discarded));
            }
            if outcome.kept_specials > 0 {
                parts.push(format!("kept {} queued message(s)", outcome.kept_specials));
            }
            if outcome.dropped_commands > 0 {
                parts.push(format!(
                    "dropped {} queued command(s)",
                    outcome.dropped_commands
                ));
            }
            outcome.settled_asks
        } else {
            let drain = self.registry.take_pending_for_cancel(hrdr_agent::MAIN_KEY);
            if drain.dropped_commands > 0 {
                self.push_entry(super::Entry::system(format!(
                    "Dropped {} queued command(s) on cancellation.",
                    drain.dropped_commands
                )));
                parts.push(format!(
                    "dropped {} queued command(s)",
                    drain.dropped_commands
                ));
            }
            let human_count = drain.user.len();
            if human_count > 0 || drain.kept_specials > 0 {
                self.push_entry(super::Entry::system(hrdr_app::cancel_message(human_count)));
            }
            if human_count > 0 {
                parts.push(format!("discarded {human_count} queued message(s)"));
            }
            if drain.kept_specials > 0 {
                parts.push(format!("kept {} queued message(s)", drain.kept_specials));
            }
            if had_ask {
                self.drain_asks_cancelled()
            } else {
                false
            }
        };
        // A blocking ask settles with the cancelled turn; a queued question
        // stays open, so the ack must not say it was discarded.
        if settled_asks {
            parts.push("discarded pending ask prompt".to_string());
        } else if had_ask && self.ask_open() {
            parts.push("kept the queued question open".to_string());
        }

        if self.stop_turn_retry() {
            parts.push("the failed turn is not tried again".to_string());
        }
        match self.cancel_user_shell() {
            UserShellCancelOutcome::Stopped => {
                parts.push("cancelled running !command".to_string());
            }
            UserShellCancelOutcome::FinishedDiscarded => {
                parts.push("discarded !command output from a finished command".to_string());
            }
            UserShellCancelOutcome::Noop => {}
        }

        self.sync_hub_registration();
        if parts.is_empty() {
            return "nothing to cancel".to_string();
        }
        let summary = parts.join("; ");
        if let Some(hub) = &self.hub_client {
            hub.send_event(HubEvent::Notice {
                message: summary.clone(),
            });
        }
        summary
    }
}
