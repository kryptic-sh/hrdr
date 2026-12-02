//! Internal checkpoint coordination for a quiescent saved TUI session.

use anyhow::Context as _;

use super::*;

const IDLE_HANDOFF_PAYLOAD: &[u8] = br#"{"version":1,"intent":"idle","operation_id":null,"runtime_queue":false,"runtime_tasks":false,"runtime_tools":false,"runtime_turn":false,"runtime_compaction":false,"runtime_watch":false}"#;

/// Prepared external work that can take ownership after a handoff commits.
///
/// Implementations are supplied by the frontend that prepared the update; the TUI
/// neither knows nor starts an apps coordinator itself.
pub trait PreparedUpdateCoordinator: Send {
    fn launch(self: Box<Self>) -> anyhow::Result<()>;
}

/// A one-shot update request held by the TUI until its current turn is over.
pub trait DeferredUpdate: Send {
    fn prepare(
        self: Box<Self>,
        session_id: &str,
        recovery_cwd: &std::path::Path,
    ) -> anyhow::Result<AdmittedUpdate>;
}

/// Sender exposed only to the frontend-owned update tool.
#[derive(Clone)]
pub struct UpdateRequestSender {
    tx: tokio::sync::mpsc::UnboundedSender<Box<dyn DeferredUpdate>>,
    sent: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl UpdateRequestSender {
    pub fn send(&self, request: Box<dyn DeferredUpdate>) -> anyhow::Result<()> {
        if self
            .sent
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .is_err()
        {
            anyhow::bail!("an update is already pending");
        }
        if self.tx.send(request).is_err() {
            self.sent.store(false, std::sync::atomic::Ordering::Release);
            anyhow::bail!("update request is unavailable");
        }
        Ok(())
    }
}

pub struct UpdateRequestReceiver {
    rx: tokio::sync::mpsc::UnboundedReceiver<Box<dyn DeferredUpdate>>,
    sent: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl UpdateRequestReceiver {
    pub(crate) fn try_recv(
        &mut self,
    ) -> Result<Box<dyn DeferredUpdate>, tokio::sync::mpsc::error::TryRecvError> {
        self.rx.try_recv()
    }

    /// Release the request slot after a terminal admission or preparation failure.
    pub(crate) fn release(&self) {
        self.sent.store(false, std::sync::atomic::Ordering::Release);
    }
}

pub fn update_request_bridge() -> (UpdateRequestSender, UpdateRequestReceiver) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let sent = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    (
        UpdateRequestSender {
            tx,
            sent: sent.clone(),
        },
        UpdateRequestReceiver { rx, sent },
    )
}

/// An update admitted by a frontend after it has prepared its coordinator.
pub struct AdmittedUpdate {
    operation_id: hrdr_agent::UpdateOperationId,
    coordinator: Box<dyn PreparedUpdateCoordinator>,
}

impl AdmittedUpdate {
    pub fn new(
        operation_id: hrdr_agent::UpdateOperationId,
        coordinator: impl PreparedUpdateCoordinator + 'static,
    ) -> Self {
        Self {
            operation_id,
            coordinator: Box::new(coordinator),
        }
    }
}

fn update_handoff_payload(operation_id: &hrdr_agent::UpdateOperationId) -> anyhow::Result<Vec<u8>> {
    Ok(serde_json::json!({
        "version": 1,
        "intent": "update_continuation",
        "operation_id": operation_id,
        "runtime_queue": false,
        "runtime_tasks": false,
        "runtime_tools": false,
        "runtime_turn": false,
        "runtime_compaction": false,
        "runtime_watch": false,
    })
    .to_string()
    .into_bytes())
}

pub(crate) fn validate_handoff_payload(
    payload: &[u8],
    session: &hrdr_agent::Session,
) -> anyhow::Result<hrdr_agent::HandoffIntent> {
    hrdr_agent::HandoffPayload::validate_snapshot(payload, &session.state.messages)
}

#[allow(dead_code)]
impl App {
    /// Persist and commit a handoff checkpoint only while no runtime work remains.
    ///
    /// This is deliberately internal: it only records a recoverable boundary and
    /// freezes input after commit. It does not install, restart, launch recovery,
    /// or expose a user command.
    pub(crate) async fn commit_handoff_checkpoint(&mut self) -> anyhow::Result<bool> {
        if !self.handoff_quiescent_without_steering() {
            return Ok(false);
        }

        self.autosave();
        self.await_saves().await;
        if !self.handoff_quiescent_without_steering() {
            return Ok(false);
        }

        let id = match self.state().id.clone() {
            Some(id) => id,
            None => return Ok(false),
        };
        let Some(lock) = self.active_lock.as_ref() else {
            return Ok(false);
        };
        if !lock.is_backed() {
            return Ok(false);
        }

        // Filed by `state.cwd`, the same directory `Session::save` writes the
        // snapshot to and recovery looks for it in — never the live agent cwd,
        // which may have moved since the snapshot was filed.
        let journal = hrdr_agent::HandoffJournal::open(&self.state().cwd, &id, lock)?;
        let epoch = hrdr_tools::unix_now();
        journal.append(
            epoch,
            hrdr_agent::HandoffState::Prepare,
            IDLE_HANDOFF_PAYLOAD,
        )?;
        journal.append(
            epoch,
            hrdr_agent::HandoffState::Commit,
            IDLE_HANDOFF_PAYLOAD,
        )?;
        self.handoff_gate = true;
        Ok(true)
    }

    fn append_handoff_record(
        &self,
        id: &str,
        epoch: u64,
        state: hrdr_agent::HandoffState,
        payload: &[u8],
    ) -> anyhow::Result<()> {
        let lock = self
            .active_lock
            .as_ref()
            .expect("quiescent handoff retains a backed session lock");
        hrdr_agent::HandoffJournal::open(&self.state().cwd, id, lock)?.append(epoch, state, payload)
    }

    /// Commit a prepared update handoff, then let its prepared owner take over.
    ///
    /// The coordinator is prepared before this method mutates the app, and is
    /// consumed exactly once only after the durable commit and input gate.
    /// Commit a prepared update supplied by an internal caller.
    ///
    /// Kept for existing handoff callers; the deferred path retains its update in
    /// `admitted_update` and uses `commit_stored_admitted_update` so an `Ok(false)`
    /// cannot consume the one-shot coordinator.
    pub(crate) async fn commit_admitted_update(
        &mut self,
        admitted: AdmittedUpdate,
    ) -> anyhow::Result<bool> {
        if self.admitted_update.is_some() {
            return Ok(false);
        }
        self.admitted_update = Some(admitted);
        self.commit_stored_admitted_update()
    }

    pub(crate) fn commit_stored_admitted_update(&mut self) -> anyhow::Result<bool> {
        if !self.handoff_quiescent() {
            return Ok(false);
        }
        let Some(admitted) = self.admitted_update.as_ref() else {
            return Ok(false);
        };
        if !self
            .active_lock
            .as_ref()
            .is_some_and(hrdr_app::SessionLock::is_backed)
        {
            return Ok(false);
        }
        let Some(id) = self.state().id.clone() else {
            return Ok(false);
        };

        let operation_id = admitted.operation_id.clone();
        let payload = update_handoff_payload(&operation_id)?;
        let queued = self.carried_steering();
        let queue_bytes = if queued.is_empty() {
            None
        } else {
            Some(hrdr_agent::encode_handoff_queue(
                &id,
                operation_id.as_str(),
                &queued,
            )?)
        };
        let watches = self.running_handoff_watches();
        let watches_bytes = if watches.is_empty() {
            None
        } else {
            Some(hrdr_agent::encode_handoff_watches(
                &id,
                operation_id.as_str(),
                &watches,
            )?)
        };
        let drafts = self.current_drafts();
        let drafts_bytes = if drafts.is_empty() {
            None
        } else {
            Some(hrdr_agent::encode_handoff_drafts(
                &id,
                operation_id.as_str(),
                &drafts,
            )?)
        };
        let subagents = self.running_handoff_subagents();
        let subagents_bytes = if subagents.is_empty() {
            None
        } else {
            Some(hrdr_agent::encode_handoff_subagents(
                &id,
                operation_id.as_str(),
                &subagents,
            )?)
        };
        // The sidecars live beside the session file, which `Session::save` and
        // recovery locate by `state.cwd` — not the live agent cwd, which may
        // have moved since the snapshot was filed.
        let queue_path = hrdr_agent::handoff_queue_path(&self.state().cwd, &id);
        let watches_path = hrdr_agent::handoff_watches_path(&self.state().cwd, &id);
        let drafts_path = hrdr_agent::handoff_drafts_path(&self.state().cwd, &id);
        let subagents_path = hrdr_agent::handoff_subagents_path(&self.state().cwd, &id);
        let epoch = hrdr_tools::unix_now();

        // A sidecar left by an earlier, failed handoff cannot belong to this one.
        // Clear it before writing the new queue (or before committing without
        // one) so a later recovery never adopts an orphan. A failure here is a
        // notice, not a commit abort: `write_atomic` overwrites a non-empty
        // queue, and a stale file is caught as a session/operation mismatch at
        // adoption.
        //
        // Not when it is the very file a recovered continuation still claims:
        // that copy is the only durable record of an opener no save has
        // persisted yet, and removing it here would drop it before this commit
        // can fail.
        if self.handoff_queue_to_clear.as_deref() != Some(queue_path.as_path()) {
            self.discard_handoff_queue(&queue_path);
        }
        self.discard_handoff_watches(&watches_path);
        self.discard_handoff_drafts(&drafts_path);
        self.discard_handoff_subagents(&subagents_path);

        // The tool execution has already appended the assistant call and deferred
        // result. Persist that exact exchange before binding it to the handoff.
        hrdr_app::Session::new(self.state().clone().persisted())
            .save(&id, self.unix_style_paths())?;
        if let Some(bytes) = &queue_bytes
            && let Err(error) = hrdr_agent::write_atomic(&queue_path, bytes)
        {
            self.discard_handoff_queue(&queue_path);
            return Err(error).with_context(|| format!("writing {}", queue_path.display()));
        }
        if let Some(bytes) = &watches_bytes
            && let Err(error) = hrdr_agent::write_atomic(&watches_path, bytes)
        {
            self.discard_handoff_watches(&watches_path);
            self.discard_handoff_queue(&queue_path);
            return Err(error).with_context(|| format!("writing {}", watches_path.display()));
        }
        if let Some(bytes) = &drafts_bytes
            && let Err(error) = hrdr_agent::write_atomic(&drafts_path, bytes)
        {
            self.discard_handoff_drafts(&drafts_path);
            self.discard_handoff_watches(&watches_path);
            self.discard_handoff_queue(&queue_path);
            return Err(error).with_context(|| format!("writing {}", drafts_path.display()));
        }
        if let Some(bytes) = &subagents_bytes
            && let Err(error) = hrdr_agent::write_atomic(&subagents_path, bytes)
        {
            self.discard_handoff_subagents(&subagents_path);
            self.discard_handoff_drafts(&drafts_path);
            self.discard_handoff_watches(&watches_path);
            self.discard_handoff_queue(&queue_path);
            return Err(error).with_context(|| format!("writing {}", subagents_path.display()));
        }
        if let Err(error) =
            self.append_handoff_record(&id, epoch, hrdr_agent::HandoffState::Prepare, &payload)
        {
            self.discard_handoff_subagents(&subagents_path);
            self.discard_handoff_drafts(&drafts_path);
            self.discard_handoff_watches(&watches_path);
            self.discard_handoff_queue(&queue_path);
            return Err(error);
        }
        if let Err(error) =
            self.append_handoff_record(&id, epoch, hrdr_agent::HandoffState::Commit, &payload)
        {
            let _ =
                self.append_handoff_record(&id, epoch, hrdr_agent::HandoffState::Abort, &payload);
            self.discard_handoff_subagents(&subagents_path);
            self.discard_handoff_drafts(&drafts_path);
            self.discard_handoff_watches(&watches_path);
            self.discard_handoff_queue(&queue_path);
            return Err(error);
        }
        self.handoff_gate = true;

        let AdmittedUpdate { coordinator, .. } =
            self.admitted_update.take().expect("checked above");
        if let Err(launch_error) = coordinator.launch() {
            let handoff = hrdr_agent::session_file_path(&self.current_cwd(), &id)
                .with_file_name(format!("{id}.handoff"));
            let clear = match std::fs::remove_file(&handoff) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error),
            };
            let clear_queue = hrdr_agent::remove_handoff_queue(&queue_path);
            let clear_watches = hrdr_agent::remove_handoff_watches(&watches_path);
            let clear_drafts = hrdr_agent::remove_handoff_drafts(&drafts_path);
            let clear_subagents = hrdr_agent::remove_handoff_subagents(&subagents_path);
            self.handoff_gate = false;
            let mut context = "prepared update launch failed; handoff aborted".to_string();
            if let Err(error) = &clear {
                context.push_str(&format!("; clearing the handoff journal: {error:?}"));
            }
            if let Err(error) = &clear_queue {
                context.push_str(&format!("; clearing the handoff steering queue: {error:?}"));
            }
            if let Err(error) = &clear_watches {
                context.push_str(&format!("; clearing the handoff watch sidecar: {error:?}"));
            }
            if let Err(error) = &clear_drafts {
                context.push_str(&format!("; clearing the handoff draft sidecar: {error:?}"));
            }
            if let Err(error) = &clear_subagents {
                context.push_str(&format!(
                    "; clearing the handoff sub-agent sidecar: {error:?}"
                ));
            }
            return Err(launch_error.context(context));
        }

        // The coordinator now owns a committed checkpoint and will not launch
        // recovery until this source process exits. Release our session lock before
        // that exit so recovery does not have to reclaim a fresh lock from us.
        self.active_lock = None;
        self.handoff_exit = true;
        self.should_quit = true;
        Ok(true)
    }

    /// The TUI half of the handoff gate. This runs entirely on the UI task; the
    /// registry supplies its own locked snapshot for agent-owned runtime state.
    pub(crate) fn handoff_quiescent(&self) -> bool {
        self.handoff_quiescent_inner(true, true)
    }

    /// Whether an update request is in play and will commit a handoff once the
    /// gate opens.
    ///
    /// The turn-end save decision depends on this alone. Quiescence can be
    /// blocked by things that hold the handoff commit (a draft, a background
    /// task, pending peer messages), but those must not make the save
    /// skippable: [`Self::autosave`] returns without enqueuing while the agent
    /// lock is held, and the handoff gate cannot tell that skip from "saved".
    pub(crate) fn update_in_play(&self) -> bool {
        self.update_preparing || self.pending_update.is_some() || self.admitted_update.is_some()
    }

    /// Whether an update is in play and the handoff can commit now that any
    /// save in flight has settled.
    ///
    /// `Done` reads this before the turn-end save: a queued message must stay
    /// queued for the sidecar rather than be relaunched as an ordinary next
    /// turn.
    pub(crate) fn update_handoff_pending(&self) -> bool {
        self.update_in_play() && self.handoff_quiescent_inner(false, true)
    }

    /// [`Self::handoff_quiescent`] with an empty main steering queue too.
    ///
    /// Only the update handoff carries a queue in its sidecar
    /// ([`Self::handoff_steering_carriable`]); the idle checkpoint below does
    /// not, so a queued message would be dropped by it. The same holds for the
    /// drafts: the idle checkpoint carries nothing.
    fn handoff_quiescent_without_steering(&self) -> bool {
        self.handoff_quiescent_inner(true, false) && self.registry.is_handoff_quiescent()
    }

    fn handoff_quiescent_inner(&self, require_saves_settled: bool, carry_drafts: bool) -> bool {
        self.registry
            .is_handoff_quiescent_tolerating_steering(Some(hrdr_agent::MAIN_KEY))
            && self.background_is_handoff_carriable()
            && self.turn_handle.is_none()
            && self.quit_reap.is_none()
            && self.user_shell.is_none()
            && self.browser_login_task.is_none()
            && self.pending_compaction.is_none()
            && self.handoff_steering_carriable()
            && (!require_saves_settled
                || (self.handoff_turn_save != HandoffTurnSave::WaitingForLock
                    && self.pending_save.is_none()
                    && !self.save_in_flight))
            && self.pending_reservation.is_none()
            && self
                .active_lock
                .as_ref()
                .is_some_and(|lock| lock.is_backed())
            && self.state().id.is_some()
            && self.drafts_carriable(carry_drafts)
    }

    /// The unsent draft and stash, as the sidecar would carry them.
    fn current_drafts(&self) -> hrdr_agent::HandoffDrafts {
        let composer = self.editor.content().to_string();
        hrdr_agent::HandoffDrafts {
            composer: (!composer.trim().is_empty()).then_some(composer),
            stash: self
                .stash
                .iter()
                .map(|draft| hrdr_agent::HandoffStashDraft {
                    text: draft.text.clone(),
                })
                .collect(),
        }
    }

    /// Whether the draft and stash can ride a handoff: text only, within the
    /// sidecar's bounds. `carry` is false for the idle checkpoint, which carries
    /// nothing and so needs both empty.
    fn drafts_carriable(&self, carry: bool) -> bool {
        if !self.pending_attachments.is_empty() {
            return false;
        }
        if !carry {
            return self.composer_is_empty() && self.stash.is_empty();
        }
        if self.stash.iter().any(|draft| !draft.attachments.is_empty()) {
            return false;
        }
        let drafts = self.current_drafts();
        if drafts.is_empty() {
            return true;
        }
        let Some(id) = self.state().id.clone() else {
            return false;
        };
        let operation_id = self
            .admitted_update
            .as_ref()
            .map(|update| update.operation_id.as_str())
            .unwrap_or("");
        hrdr_agent::encode_handoff_drafts(&id, operation_id, &drafts).is_ok()
    }

    /// The main steering queue, as a snapshot.
    fn main_steering_messages(&self) -> Vec<hrdr_agent::Steer> {
        self.steering
            .lock()
            .map(|queue| queue.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Everything a handoff carries for the continuation turn: the queued
    /// steering messages, then the accepted-but-undelivered peer messages.
    ///
    /// The peer half is at-least-once: a sender was already told the message was
    /// accepted, so losing it would break that promise; carrying it can duplicate
    /// a message the sender also retried, which is the lesser failure.
    fn carried_steering(&self) -> Vec<hrdr_agent::Steer> {
        let mut carried = self.main_steering_messages();
        carried.extend(self.messaging.pending_steers());
        carried
    }

    /// Whether a non-empty main steering queue can ride the handoff sidecar.
    ///
    /// The registry half of the gate already tolerates this queue; this is the
    /// TUI half: text-only messages that fit the sidecar's bounds. The
    /// operation id is not known yet on the prepare path, so the bound is
    /// re-checked at commit with the real one.
    fn handoff_steering_carriable(&self) -> bool {
        self.steering_carriable(&self.carried_steering())
    }

    /// Whether `messages` can ride the steering sidecar: text only, within its
    /// count and byte bounds. The operation id is not known yet on the prepare
    /// path, so the byte bound is re-checked at commit with the real one.
    fn steering_carriable(&self, messages: &[hrdr_agent::Steer]) -> bool {
        if messages.is_empty() {
            return true;
        }
        let Some(id) = self.state().id.clone() else {
            return false;
        };
        // The sidecar's shape rules are cheap and must not be skipped by the
        // byte bounds below: an attachment has no durable representation here,
        // and the count is its own limit.
        if messages.len() > hrdr_agent::MAX_HANDOFF_QUEUE_MESSAGES
            || messages
                .iter()
                .any(|message| !message.attachments.is_empty())
        {
            return false;
        }
        // This runs on every turn message while an update is in play, so the
        // full encoding is kept for the one band where it decides. Every byte
        // the sidecar encodes comes from these strings, and JSON escaping can
        // inflate a byte to `\u00XX`; the fixed envelope covers the field names
        // and separators. Below the lower bound it always fits, above the upper
        // bound it never does.
        const ENVELOPE: usize = 512;
        const MESSAGE_OVERHEAD: usize = 64;
        let plain: usize = messages
            .iter()
            .map(|message| {
                let peer = message.peer.as_ref().map_or(0, |peer| {
                    peer.session_id.len()
                        + peer.session_name.len()
                        + peer.cwd.len()
                        + peer.agent.len()
                });
                message.sent.len() + message.display.len() + peer
            })
            .sum();
        let lower = plain.saturating_add(ENVELOPE);
        if lower > hrdr_agent::MAX_HANDOFF_QUEUE_BYTES {
            return false;
        }
        let upper = plain
            .saturating_mul(6)
            .saturating_add(MESSAGE_OVERHEAD.saturating_mul(messages.len()))
            .saturating_add(ENVELOPE);
        if upper <= hrdr_agent::MAX_HANDOFF_QUEUE_BYTES {
            return true;
        }
        let operation_id = self
            .admitted_update
            .as_ref()
            .map(|update| update.operation_id.as_str())
            .unwrap_or("");
        hrdr_agent::encode_handoff_queue(&id, operation_id, messages).is_ok()
    }

    fn discard_handoff_queue(&mut self, path: &std::path::Path) {
        if let Err(error) = hrdr_agent::remove_handoff_queue(path) {
            self.toasts
                .info(format!("clearing {}: {error}", path.display()));
        }
    }

    /// Whether the background registry holds nothing a handoff would lose.
    ///
    /// A running `watch` is carriable: it rides `<id>.handoff-watches` and is
    /// re-armed under its id. Everything else blocks — a sub-agent, a cron, or a
    /// finished-but-undelivered result, which the next process could not deliver.
    fn background_is_handoff_carriable(&self) -> bool {
        self.background_tasks
            .lock()
            .map(|tasks| {
                tasks.iter().all(|task| {
                    if task.done || task.cancelled {
                        // A finished, undelivered result cannot survive: the next
                        // process has nowhere to deliver it.
                        return false;
                    }
                    match task.kind {
                        hrdr_tools::BackgroundKind::Watch => task.watch.is_some(),
                        // A sub-agent cannot resume, but its brief can be
                        // re-issued; one spawned without a brief is not carriable.
                        hrdr_tools::BackgroundKind::Task => task.brief.is_some(),
                        hrdr_tools::BackgroundKind::Cron => false,
                    }
                })
            })
            .unwrap_or(false)
    }

    /// The running sub-agents a handoff must record as interrupted.
    fn running_handoff_subagents(&self) -> Vec<hrdr_agent::HandoffSubagent> {
        let Ok(tasks) = self.background_tasks.lock() else {
            return Vec::new();
        };
        tasks
            .iter()
            .filter(|task| {
                task.kind == hrdr_tools::BackgroundKind::Task && !task.done && !task.cancelled
            })
            .filter_map(|task| {
                let brief = task.brief.as_ref()?;
                Some(hrdr_agent::HandoffSubagent {
                    id: task.id,
                    label: task.label.clone(),
                    prompt: brief.prompt.clone(),
                    model: brief.model.clone(),
                    cwd: brief.cwd.clone(),
                })
            })
            .collect()
    }

    /// The running watches a handoff must carry, each with what is left of its
    /// ceiling (never the original one: a long install must not extend a watch).
    fn running_handoff_watches(&self) -> Vec<hrdr_agent::HandoffWatch> {
        let Ok(tasks) = self.background_tasks.lock() else {
            return Vec::new();
        };
        let now = std::time::Instant::now();
        tasks
            .iter()
            .filter(|task| {
                task.kind == hrdr_tools::BackgroundKind::Watch && !task.done && !task.cancelled
            })
            .filter_map(|task| {
                let spec = task.watch.as_ref()?;
                let elapsed = task
                    .started
                    .map(|started| now.saturating_duration_since(started).as_secs())
                    .unwrap_or(0);
                let remaining = spec.timeout_secs.saturating_sub(elapsed);
                (remaining > 0).then(|| hrdr_agent::HandoffWatch {
                    id: task.id,
                    check: spec.check.clone(),
                    interval_secs: spec.interval_secs,
                    remaining_secs: remaining,
                    label: task.label.clone(),
                })
            })
            .collect()
    }

    pub(crate) fn discard_handoff_watches(&mut self, path: &std::path::Path) {
        if let Err(error) = hrdr_agent::remove_handoff_watches(path) {
            self.toasts
                .info(format!("clearing {}: {error}", path.display()));
        }
    }

    pub(crate) fn discard_handoff_drafts(&mut self, path: &std::path::Path) {
        if let Err(error) = hrdr_agent::remove_handoff_drafts(path) {
            self.toasts
                .info(format!("clearing {}: {error}", path.display()));
        }
    }

    pub(crate) fn discard_handoff_subagents(&mut self, path: &std::path::Path) {
        if let Err(error) = hrdr_agent::remove_handoff_subagents(path) {
            self.toasts
                .info(format!("clearing {}: {error}", path.display()));
        }
    }

    /// Read the unsent draft and stash a recovered continuation carries, to be
    /// restored into the composer once activation adopts the session.
    pub(crate) fn adopt_handoff_drafts(
        &mut self,
        operation_id: Option<&hrdr_agent::UpdateOperationId>,
    ) {
        if self.passive_recovery != Some(hrdr_agent::HandoffIntent::UpdateContinuation) {
            return;
        }
        let Some(operation_id) = operation_id else {
            return;
        };
        let Some(state) = self.recovery_state.as_ref() else {
            return;
        };
        let Some(id) = state.id.clone() else {
            return;
        };
        let path = hrdr_agent::handoff_drafts_path(&state.cwd, &id);
        match hrdr_agent::read_handoff_drafts(&path, &id, operation_id.as_str()) {
            Ok(Some(drafts)) => {
                self.recovery_drafts = Some(drafts);
                self.recovery_drafts_claim = Some(path);
            }
            Ok(None) => {}
            Err(error @ hrdr_agent::HandoffQueueReadError::Invalid(_)) => {
                let display = hrdr_tools::display_path(&path, self.unix_style_paths());
                self.system(format!(
                    "ignoring handoff draft sidecar {display}: {error:#}"
                ));
                self.discard_handoff_drafts(&path);
            }
            Err(error @ hrdr_agent::HandoffQueueReadError::Io(_)) => {
                let display = hrdr_tools::display_path(&path, self.unix_style_paths());
                self.system(format!(
                    "could not read handoff draft sidecar {display}: {error:#}"
                ));
            }
        }
    }

    /// Read the sub-agents a recovered continuation's handoff interrupted. They
    /// cannot resume; activation reports each one with the material needed to
    /// re-brief it.
    pub(crate) fn adopt_handoff_subagents(
        &mut self,
        operation_id: Option<&hrdr_agent::UpdateOperationId>,
    ) {
        if self.passive_recovery != Some(hrdr_agent::HandoffIntent::UpdateContinuation) {
            return;
        }
        let Some(operation_id) = operation_id else {
            return;
        };
        let Some(state) = self.recovery_state.as_ref() else {
            return;
        };
        let Some(id) = state.id.clone() else {
            return;
        };
        let path = hrdr_agent::handoff_subagents_path(&state.cwd, &id);
        match hrdr_agent::read_handoff_subagents(&path, &id, operation_id.as_str()) {
            Ok(Some(subagents)) => {
                self.recovery_subagents = subagents;
                self.recovery_subagents_claim = Some(path);
            }
            Ok(None) => {}
            Err(error @ hrdr_agent::HandoffQueueReadError::Invalid(_)) => {
                let display = hrdr_tools::display_path(&path, self.unix_style_paths());
                self.system(format!(
                    "ignoring handoff sub-agent sidecar {display}: {error:#}"
                ));
                self.discard_handoff_subagents(&path);
            }
            Err(error @ hrdr_agent::HandoffQueueReadError::Io(_)) => {
                let display = hrdr_tools::display_path(&path, self.unix_style_paths());
                self.system(format!(
                    "could not read handoff sub-agent sidecar {display}: {error:#}"
                ));
            }
        }
    }

    /// Read the watches a recovered continuation carries and hold them until
    /// activation can re-arm them, exactly as [`Self::adopt_handoff_queue`] does
    /// for the queued steering messages.
    pub(crate) fn adopt_handoff_watches(
        &mut self,
        operation_id: Option<&hrdr_agent::UpdateOperationId>,
    ) {
        if self.passive_recovery != Some(hrdr_agent::HandoffIntent::UpdateContinuation) {
            return;
        }
        let Some(operation_id) = operation_id else {
            return;
        };
        let Some(state) = self.recovery_state.as_ref() else {
            return;
        };
        let Some(id) = state.id.clone() else {
            return;
        };
        let path = hrdr_agent::handoff_watches_path(&state.cwd, &id);
        match hrdr_agent::read_handoff_watches(&path, &id, operation_id.as_str()) {
            Ok(Some(watches)) => {
                self.recovery_watches = watches;
                self.recovery_watches_claim = Some(path);
            }
            Ok(None) => {}
            Err(error @ hrdr_agent::HandoffQueueReadError::Invalid(_)) => {
                let display = hrdr_tools::display_path(&path, self.unix_style_paths());
                self.system(format!(
                    "ignoring handoff watch sidecar {display}: {error:#}"
                ));
                self.discard_handoff_watches(&path);
            }
            Err(error @ hrdr_agent::HandoffQueueReadError::Io(_)) => {
                let display = hrdr_tools::display_path(&path, self.unix_style_paths());
                self.system(format!(
                    "could not read handoff watch sidecar {display}: {error:#}"
                ));
            }
        }
    }

    /// Read the sidecar carried by a recovered update continuation and hold its
    /// messages until activation makes them the continuation turn's opener.
    ///
    /// A missing sidecar is the ordinary case; an invalid or mismatched one is
    /// reported and removed, because it cannot belong to the in-flight claim.
    /// A valid one stays on disk until a successful save persists the replayed
    /// opener ([`Self::clear_adopted_handoff_queue`]).
    pub(crate) fn adopt_handoff_queue(
        &mut self,
        operation_id: Option<&hrdr_agent::UpdateOperationId>,
    ) {
        if self.passive_recovery != Some(hrdr_agent::HandoffIntent::UpdateContinuation) {
            return;
        }
        let Some(operation_id) = operation_id else {
            return;
        };
        let Some(state) = self.recovery_state.as_ref() else {
            return;
        };
        let Some(id) = state.id.clone() else {
            return;
        };
        let path = hrdr_agent::handoff_queue_path(&state.cwd, &id);
        match hrdr_agent::read_handoff_queue(&path, &id, operation_id.as_str()) {
            Ok(Some(messages)) => {
                self.recovery_steering = messages
                    .into_iter()
                    .map(hrdr_agent::HandoffQueueMessage::into_steer)
                    .collect();
                self.recovery_queue_claim = Some(path);
            }
            Ok(None) => {}
            // The bytes were read and are not this claim's: the file is an
            // orphan no later recovery would use.
            Err(error @ hrdr_agent::HandoffQueueReadError::Invalid(_)) => {
                let display = hrdr_tools::display_path(&path, self.unix_style_paths());
                self.system(format!(
                    "ignoring handoff steering queue {display}: {error:#}"
                ));
                self.discard_handoff_queue(&path);
            }
            // The path could not be read at all, which says nothing about whose
            // sidecar it is — and this file may be the only durable copy of an
            // opener the crashed session never saved. Report it and keep it.
            Err(error @ hrdr_agent::HandoffQueueReadError::Io(_)) => {
                let display = hrdr_tools::display_path(&path, self.unix_style_paths());
                self.system(format!(
                    "could not read handoff steering queue {display}: {error:#}"
                ));
            }
        }
    }

    /// Remove the claimed sidecar once a successful save whose snapshot
    /// contains the replayed opener has persisted it.
    ///
    /// The completed save's snapshot must hold more messages than the session
    /// had when the opener was claimed (`handoff_queue_opener_base`): a save
    /// that completed before the opener landed wrote a snapshot without it, and
    /// the sidecar is the only copy — a crash then must still replay it. The
    /// count comes from the completed save itself, never the live mirror: the
    /// mirror can already hold the opener while the file on disk does not, and
    /// a later `/clear` or compaction can shrink it below the base even though
    /// an earlier save did persist the opener. The claim deliberately leaves
    /// the file in place: the messages live only in memory until that save, and
    /// the journal's `Claim` frame already stops a second claim. A removal
    /// failure is a notice, not an error — the file is now an orphan, not a
    /// second copy of anything in flight.
    pub(crate) fn clear_adopted_handoff_queue(&mut self, saved_messages: usize) {
        let Some(base) = self.handoff_queue_opener_base else {
            return;
        };
        if saved_messages <= base {
            return;
        }
        // Only the session the sidecar was claimed for may clear it. After a
        // `/clear` or `/resume` the live session is a different one (or none),
        // and its saves say nothing about whether this opener reached disk.
        if self
            .handoff_queue_session
            .as_deref()
            .filter(|claimed| Some(*claimed) == self.state().id.as_deref())
            .is_none()
        {
            return;
        }
        let Some(path) = self.handoff_queue_to_clear.take() else {
            return;
        };
        self.handoff_queue_session = None;
        self.handoff_queue_opener_base = None;
        self.discard_handoff_queue(&path);
    }
}

#[cfg(test)]
mod tests {
    use hrdr_agent::{HandoffIntent, HandoffPayload};

    #[test]
    fn recovery_payload_parses_only_known_idle_and_update_intents() {
        assert_eq!(
            HandoffPayload::parse(
                br#"{"version":1,"intent":"idle","operation_id":null,"runtime_queue":false,"runtime_tasks":false,"runtime_tools":false,"runtime_turn":false,"runtime_compaction":false,"runtime_watch":false}"#
            )
            .unwrap(),
            HandoffIntent::Idle
        );
        assert_eq!(
            HandoffPayload::parse(
                br#"{"version":1,"intent":"update_continuation","operation_id":"op-1","runtime_queue":false,"runtime_tasks":false,"runtime_tools":false,"runtime_turn":false,"runtime_compaction":false,"runtime_watch":false}"#
            )
            .unwrap(),
            HandoffIntent::UpdateContinuation
        );
    }

    #[test]
    fn v1_handoff_payload_still_parses_with_the_queue_out_of_band() {
        let payload = br#"{"version":1,"intent":"update_continuation","operation_id":"op-1","runtime_queue":false,"runtime_tasks":false,"runtime_tools":false,"runtime_turn":false,"runtime_compaction":false,"runtime_watch":false}"#;
        let (intent, operation_id) = HandoffPayload::parse_typed(payload).unwrap();
        assert_eq!(intent, HandoffIntent::UpdateContinuation);
        assert_eq!(operation_id.unwrap().as_str(), "op-1");
        assert!(
            HandoffPayload::parse(
                br#"{"version":1,"intent":"update_continuation","operation_id":"op-1","runtime_queue":false,"runtime_tasks":false,"runtime_tools":false,"runtime_turn":false,"runtime_compaction":false,"runtime_watch":false,"handoff_queue":[]}"#
            )
            .is_err(),
            "the carried queue must stay outside the frozen v1 payload"
        );
    }

    #[test]
    fn recovery_payload_rejects_missing_unknown_and_active_fields() {
        for payload in [
            br#"{"version":1,"intent":"idle","runtime_queue":false,"runtime_tasks":false,"runtime_tools":false,"runtime_turn":false,"runtime_compaction":false}"# as &[u8],
            br#"{"version":1,"intent":"idle","runtime_queue":false,"runtime_tasks":false,"runtime_tools":false,"runtime_turn":false,"runtime_compaction":false,"runtime_watch":false,"extra":false}"#,
            br#"{"version":1,"intent":"idle","runtime_queue":true,"runtime_tasks":false,"runtime_tools":false,"runtime_turn":false,"runtime_compaction":false,"runtime_watch":false}"#,
            br#"{"version":1,"intent":"unknown","runtime_queue":false,"runtime_tasks":false,"runtime_tools":false,"runtime_turn":false,"runtime_compaction":false,"runtime_watch":false}"#,
        ] {
            assert!(HandoffPayload::parse(payload).is_err(), "{payload:?}");
        }
    }
}
