use std::collections::{
    HashMap,
    HashSet,
    VecDeque,
};
use std::sync::atomic::{
    AtomicU64,
    AtomicUsize,
    Ordering,
};
use std::sync::{
    Arc,
    Mutex,
};
use std::time::Duration;

use serde::{
    Deserialize,
    Serialize,
};
use tokio::sync::{
    Notify,
    broadcast,
    mpsc,
    oneshot,
};

use super::config::{
    HUB_BROADCAST_CAPACITY,
    HUB_CHILD_REPLAY_CAPACITY,
    HUB_CHILD_REPLAY_MAX_BYTES,
    HUB_MAX_OFFLINE_SESSIONS,
    HUB_PRODUCER_EPOCH_MAX,
    HubBuildVersion,
    HubHttpAuth,
    derive_child_hub_session_id,
    derive_hub_session_id,
};
use super::durable::{
    HubDurableStore,
    hub_event_record,
};
use super::node::NodeWriterControl;
use super::store::{
    DeltaRuns,
    HubSessionRecord,
    ProducerCursor,
};
use crate::hub::protocol::{
    HUB_MAX_CHILDREN_PER_SESSION,
    HubCapabilities,
    HubChildRegistration,
    HubEvent,
    HubEventUpload,
    HubFrame,
    HubRunState,
    HubSessionRegistration,
    SignedHubCommand,
    bound_hub_event,
    generate_hub_epoch,
    is_valid_child_id,
    validate_hub_child_registration,
    validate_hub_event_upload,
    validate_hub_registration,
};
use crate::messaging::identity::{
    InstallKey,
    NoiseKeypair,
    unix_now_secs,
};

/// Public session snapshot returned by `GET /api/sessions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubSessionSummary {
    /// Collision-free hub identifier (`hs_<64 hex>`) used by every
    /// `/api/sessions/:hub_session_id/...` route.
    pub hub_session_id: String,
    /// Node-local session slug (not a routing identifier).
    pub session_id: String,
    /// Authenticated Noise static-key fingerprint (`sha256:<hex>`) of the node.
    pub node_fingerprint: String,
    pub session_name: String,
    pub machine: String,
    pub cwd: String,
    pub provider: String,
    pub model: String,
    pub run_state: HubRunState,
    pub connected: bool,
    pub last_seen_ts: u64,
    pub capabilities: HubCapabilities,
    /// Entries in the session's replay ring, where a fold of streaming deltas
    /// counts as one entry.
    pub event_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_hub_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_label: Option<String>,
}

/// Response returned by command dispatch endpoints (`POST /api/sessions/:hub_session_id/...`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubCommandAckResponse {
    pub request_id: String,
    pub ok: bool,
    pub error: Option<String>,
}

/// Snapshot of hub server counters exposed by [`HubServerHandle::metrics`].
///
/// [`HubServerHandle::metrics`]: super::HubServerHandle::metrics
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HubServerMetrics {
    pub events_accepted: u64,
    pub events_duplicate: u64,
    pub events_truncated: u64,
    pub events_missing_from_producer: u64,
    pub replay_evicted: u64,
    pub sse_gap_notices: u64,
    pub sse_reset_notices: u64,
    pub node_idle_timeouts: u64,
    pub registrations_rejected: u64,
    pub command_queue_rejections: u64,
    pub pending_ack_rejections: u64,
    /// Durable-store writes dropped: a queue at its cap, or a writer that is
    /// gone.
    pub durable_writes_dropped: u64,
}

#[derive(Debug, Default)]
pub(super) struct HubServerMetricCounters {
    pub(super) events_accepted: AtomicU64,
    pub(super) events_duplicate: AtomicU64,
    pub(super) events_truncated: AtomicU64,
    pub(super) events_missing_from_producer: AtomicU64,
    pub(super) replay_evicted: AtomicU64,
    pub(super) sse_gap_notices: AtomicU64,
    pub(super) sse_reset_notices: AtomicU64,
    pub(super) node_idle_timeouts: AtomicU64,
    pub(super) registrations_rejected: AtomicU64,
    pub(super) command_queue_rejections: AtomicU64,
    pub(super) pending_ack_rejections: AtomicU64,
    pub(super) durable_writes_dropped: AtomicU64,
}

impl HubServerMetricCounters {
    pub(super) fn snapshot(&self) -> HubServerMetrics {
        HubServerMetrics {
            events_accepted: self.events_accepted.load(Ordering::Relaxed),
            events_duplicate: self.events_duplicate.load(Ordering::Relaxed),
            events_truncated: self.events_truncated.load(Ordering::Relaxed),
            events_missing_from_producer: self.events_missing_from_producer.load(Ordering::Relaxed),
            replay_evicted: self.replay_evicted.load(Ordering::Relaxed),
            sse_gap_notices: self.sse_gap_notices.load(Ordering::Relaxed),
            sse_reset_notices: self.sse_reset_notices.load(Ordering::Relaxed),
            node_idle_timeouts: self.node_idle_timeouts.load(Ordering::Relaxed),
            registrations_rejected: self.registrations_rejected.load(Ordering::Relaxed),
            command_queue_rejections: self.command_queue_rejections.load(Ordering::Relaxed),
            pending_ack_rejections: self.pending_ack_rejections.load(Ordering::Relaxed),
            durable_writes_dropped: self.durable_writes_dropped.load(Ordering::Relaxed),
        }
    }
}

#[derive(Debug)]
pub(super) enum RegisterSessionError {
    /// An older connection tried to reclaim a record it no longer owns.
    Superseded,
    /// Invalid metadata or the connected-session cap was reached.
    Rejected(String),
    /// The connection writer is gone, so acceptance could not be enqueued.
    WriterClosed,
}

pub(super) struct PendingAck {
    pub(super) connection_id: u64,
    pub(super) tx: oneshot::Sender<HubCommandAckResponse>,
}

pub(super) struct HubServerState {
    pub(super) install_key: InstallKey,
    pub(super) hub_noise_keypair: NoiseKeypair,
    pub(super) http_auth: HubHttpAuth,
    pub(super) allowed_node_fingerprints: HashSet<String>,
    pub(super) node_idle_timeout: Duration,
    pub(super) max_connected_sessions: usize,
    pub(super) replay_capacity: usize,
    pub(super) replay_max_bytes: usize,
    /// The durable per-node session store, when the hub runs with a state
    /// directory (`--state-dir`); `None` keeps the hub memory-only.
    pub(super) durable: Option<Arc<HubDurableStore>>,
    pub(super) build_version: HubBuildVersion,
    pub(super) metrics: HubServerMetricCounters,
    pub(super) active_connections: AtomicUsize,
    pub(super) connections_drained: Notify,
    pub(super) sessions: Mutex<HashMap<String, HubSessionRecord>>,
    pub(super) pending_acks: Mutex<HashMap<String, PendingAck>>,
    pub(super) next_connection_id: AtomicU64,
}

pub(super) struct ConnectionGuard {
    state: Arc<HubServerState>,
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        if self.state.active_connections.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.state.connections_drained.notify_waiters();
        }
    }
}

impl HubServerState {
    pub(super) fn begin_connection(self: &Arc<Self>) -> ConnectionGuard {
        self.active_connections.fetch_add(1, Ordering::AcqRel);
        ConnectionGuard {
            state: Arc::clone(self),
        }
    }

    pub(super) async fn wait_for_connections(&self) {
        loop {
            if self.active_connections.load(Ordering::Acquire) == 0 {
                return;
            }
            let notified = self.connections_drained.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.active_connections.load(Ordering::Acquire) == 0 {
                return;
            }
            notified.await;
        }
    }

    pub(super) fn snapshot_metrics(&self) -> HubServerMetrics {
        self.metrics.snapshot()
    }

    #[cfg(test)]
    pub(super) fn register_session(
        &self,
        reg: HubSessionRegistration,
        node_fingerprint: &str,
        connection_id: u64,
        command_tx: mpsc::Sender<SignedHubCommand>,
    ) -> Result<String, RegisterSessionError> {
        self.register_session_with_acceptance(
            reg,
            node_fingerprint,
            connection_id,
            command_tx,
            None,
        )
    }

    pub(super) fn register_session_with_acceptance(
        &self,
        reg: HubSessionRegistration,
        node_fingerprint: &str,
        connection_id: u64,
        command_tx: mpsc::Sender<SignedHubCommand>,
        accept_tx: Option<&mpsc::Sender<NodeWriterControl>>,
    ) -> Result<String, RegisterSessionError> {
        if let Err(err) = validate_hub_registration(&reg) {
            self.metrics
                .registrations_rejected
                .fetch_add(1, Ordering::Relaxed);
            return Err(RegisterSessionError::Rejected(format!(
                "invalid registration: {err}"
            )));
        }
        let now = unix_now_secs();
        let hub_session_id = derive_hub_session_id(node_fingerprint, &reg.session_id);
        let mut sessions = self.sessions.lock().unwrap();
        evict_excess_offline_sessions(&mut sessions);
        match sessions.get(&hub_session_id) {
            Some(existing) => {
                if connection_id < existing.connection_id {
                    return Err(RegisterSessionError::Superseded);
                }
                if !existing.connected {
                    let other_connected = sessions
                        .values()
                        .filter(|record| {
                            record.connected
                                && record.parent_hub_session_id.is_none()
                                && record.hub_session_id != hub_session_id
                        })
                        .count();
                    if other_connected >= self.max_connected_sessions {
                        self.metrics
                            .registrations_rejected
                            .fetch_add(1, Ordering::Relaxed);
                        return Err(RegisterSessionError::Rejected(session_cap_reason(
                            self.max_connected_sessions,
                        )));
                    }
                }
                let previous_connection_id = existing.connection_id;
                let previous_connected = existing.connected;
                let connection_changed = connection_id != previous_connection_id;
                let child_ids: Vec<String> = existing.children.iter().cloned().collect();
                let (kept_children, dropped_children): (Vec<String>, Vec<String>) =
                    if connection_changed {
                        // A new connection takes over/reconnects the parent.
                        // Keep children attached to the previous connection and
                        // detach them (offline) until `register_child` reattaches
                        // them, preserving their epoch/replay. Children already
                        // detached from an even older connection are unclaimed
                        // and dropped.
                        child_ids.into_iter().partition(|child_id| {
                            sessions.get(child_id).is_some_and(|child| {
                                child.parent_hub_session_id.as_deref()
                                    == Some(hub_session_id.as_str())
                                    && child.connection_id == previous_connection_id
                            })
                        })
                    } else if !previous_connected {
                        // Same-connection reactivation after switching away:
                        // the client clears children on session switch.
                        (Vec::new(), child_ids)
                    } else {
                        child_ids
                            .into_iter()
                            .partition(|id| sessions.contains_key(id))
                    };
                let kept_child_set: HashSet<String> = kept_children.iter().cloned().collect();
                {
                    let existing = sessions
                        .get_mut(&hub_session_id)
                        .expect("record checked above");
                    if let Some(control_tx) = accept_tx
                        && control_tx
                            .try_send(NodeWriterControl::Send(HubFrame::RegisterAccepted))
                            .is_err()
                    {
                        return Err(RegisterSessionError::WriterClosed);
                    }
                    if connection_changed {
                        existing.children_sync_pending = true;
                    } else if !previous_connected {
                        existing.children_sync_pending = false;
                    }
                    existing.registration = reg;
                    existing.node_fingerprint = node_fingerprint.to_string();
                    existing.connected = true;
                    existing.last_seen_ts = now;
                    existing.connection_id = connection_id;
                    existing.command_tx = Some(command_tx);
                    existing.children = kept_child_set;
                }
                for child_hub_id in dropped_children {
                    sessions.remove(&child_hub_id);
                }
                let inherited = sessions.get(&hub_session_id).map(|parent| {
                    (
                        parent.registration.session_name.clone(),
                        parent.registration.machine.clone(),
                        parent.registration.cwd.clone(),
                    )
                });
                if let Some((session_name, machine, cwd)) = inherited {
                    for child_hub_id in kept_children {
                        if let Some(child) = sessions.get_mut(&child_hub_id) {
                            child.registration.session_name = session_name.clone();
                            child.registration.machine = machine.clone();
                            child.registration.cwd = cwd.clone();
                            if connection_changed {
                                mark_record_offline(child, now);
                            }
                        }
                    }
                }
            }
            None => {
                let connected = sessions
                    .values()
                    .filter(|record| record.connected && record.parent_hub_session_id.is_none())
                    .count();
                if connected >= self.max_connected_sessions {
                    self.metrics
                        .registrations_rejected
                        .fetch_add(1, Ordering::Relaxed);
                    return Err(RegisterSessionError::Rejected(session_cap_reason(
                        self.max_connected_sessions,
                    )));
                }
                if let Some(control_tx) = accept_tx
                    && control_tx
                        .try_send(NodeWriterControl::Send(HubFrame::RegisterAccepted))
                        .is_err()
                {
                    return Err(RegisterSessionError::WriterClosed);
                }
                let (events_tx, _) = broadcast::channel(HUB_BROADCAST_CAPACITY);
                sessions.insert(
                    hub_session_id.clone(),
                    HubSessionRecord {
                        hub_session_id: hub_session_id.clone(),
                        node_fingerprint: node_fingerprint.to_string(),
                        registration: reg,
                        connected: true,
                        last_seen_ts: now,
                        connection_id,
                        stream_epoch: generate_hub_epoch(),
                        next_seq: 1,
                        producer_cursors: VecDeque::with_capacity(HUB_PRODUCER_EPOCH_MAX),
                        replay: VecDeque::new(),
                        replay_bytes: 0,
                        replay_capacity: self.replay_capacity,
                        replay_max_bytes: self.replay_max_bytes,
                        delta_runs: DeltaRuns::default(),
                        events_tx,
                        command_tx: Some(command_tx),
                        parent_hub_session_id: None,
                        child_label: None,
                        children: HashSet::new(),
                        children_sync_pending: false,
                    },
                );
            }
        }
        // The session's durable record follows the hub's: the snapshot is
        // rewritten on every accepted registration, so a name or model change
        // reaches the store with the registration that brought it.
        if let Some(durable) = self.durable.as_ref()
            && let Some(record) = sessions.get(&hub_session_id)
            && !durable.record_session(node_fingerprint, &hub_session_id, &record.registration)
        {
            self.metrics
                .durable_writes_dropped
                .fetch_add(1, Ordering::Relaxed);
        }
        Ok(hub_session_id)
    }

    pub(super) fn record_heartbeat(
        &self,
        hub_session_id: &str,
        run_state: HubRunState,
        connection_id: u64,
    ) {
        let mut sessions = self.sessions.lock().unwrap();
        let now = unix_now_secs();
        let children = match sessions.get_mut(hub_session_id) {
            Some(record) if record.connection_id == connection_id => {
                record.registration.run_state = run_state;
                record.last_seen_ts = now;
                record.children.iter().cloned().collect::<Vec<_>>()
            }
            _ => return,
        };
        for child_hub_id in children {
            if let Some(child) = sessions.get_mut(&child_hub_id) {
                child.last_seen_ts = now;
            }
        }
    }

    pub(super) fn record_event(
        &self,
        upload: HubEventUpload,
        hub_session_id: &str,
        connection_id: u64,
    ) {
        if validate_hub_event_upload(&upload).is_err() {
            return;
        }
        let mut sessions = self.sessions.lock().unwrap();
        let now = unix_now_secs();
        let target_hub_session_id = {
            let Some(parent) = sessions.get(hub_session_id) else {
                return;
            };
            if parent.connection_id != connection_id
                || parent.parent_hub_session_id.is_some()
                || parent.registration.session_id != upload.session_id
            {
                return;
            }
            match upload.child_id.as_deref() {
                None => Some(hub_session_id.to_string()),
                Some(child_id) => {
                    let child_hub_id = derive_child_hub_session_id(
                        &parent.node_fingerprint,
                        &parent.registration.session_id,
                        child_id,
                    );
                    sessions.get(&child_hub_id).and_then(|child| {
                        (child.parent_hub_session_id.as_deref() == Some(hub_session_id)
                            && child.connection_id == parent.connection_id)
                            .then_some(child_hub_id)
                    })
                }
            }
        };

        let HubEventUpload {
            seq,
            ts,
            session_id: _,
            producer_epoch,
            event,
            child_id: _,
            truncated,
        } = upload;

        {
            let parent = sessions
                .get_mut(hub_session_id)
                .expect("parent checked above");
            parent.last_seen_ts = now;
        }
        if let Some(target_hub_session_id) = target_hub_session_id.as_deref()
            && target_hub_session_id != hub_session_id
            && let Some(target) = sessions.get_mut(target_hub_session_id)
        {
            target.last_seen_ts = now;
        }

        let missing = {
            let parent = sessions
                .get_mut(hub_session_id)
                .expect("parent checked above");
            match parent
                .producer_cursors
                .iter_mut()
                .find(|cursor| cursor.epoch == producer_epoch)
            {
                Some(cursor) => {
                    if seq <= cursor.max_seq {
                        // Replayed upload from a reconnected node (or duplicate
                        // child upload sharing the parent stream) already recorded.
                        self.metrics
                            .events_duplicate
                            .fetch_add(1, Ordering::Relaxed);
                        return;
                    }
                    let missing = seq - cursor.max_seq - 1;
                    cursor.max_seq = seq;
                    missing
                }
                None => {
                    let missing = seq.saturating_sub(1);
                    if parent.producer_cursors.len() >= HUB_PRODUCER_EPOCH_MAX {
                        parent.producer_cursors.pop_front();
                    }
                    parent.producer_cursors.push_back(ProducerCursor {
                        epoch: producer_epoch,
                        max_seq: seq,
                    });
                    missing
                }
            }
        };

        // A validated upload for an absent, retired or stale-connection child
        // still consumes its parent producer sequence, but stores no event.
        let Some(target_hub_session_id) = target_hub_session_id else {
            if missing > 0 {
                self.metrics
                    .events_missing_from_producer
                    .fetch_add(missing, Ordering::Relaxed);
                let notice = format!("{missing} event(s) did not reach the hub");
                let _ = sessions
                    .get_mut(hub_session_id)
                    .expect("parent checked above")
                    .push_event(
                        HubEvent::Notice { message: notice },
                        false,
                        unix_now_secs(),
                        &self.metrics,
                    );
            }
            return;
        };

        if missing > 0 {
            self.metrics
                .events_missing_from_producer
                .fetch_add(missing, Ordering::Relaxed);
            let notice = format!("{missing} event(s) did not reach the hub");
            let target = sessions
                .get_mut(&target_hub_session_id)
                .expect("target checked above");
            let _ = target.push_event(
                HubEvent::Notice { message: notice },
                false,
                unix_now_secs(),
                &self.metrics,
            );
        }

        let (event, event_truncated) = bound_hub_event(event);
        let truncated = truncated || event_truncated;
        let updated_run_state = match &event {
            HubEvent::StatusUpdate { run_state, .. } => Some(*run_state),
            _ => None,
        };
        // The event's durable copy: the record it stands for, stamped with the
        // stream sequence this push assigns it. A turn's end writes no record of
        // its own and is the boundary a buffered delta line lands at. A child
        // session's durable history is open work (hub-tui-parity Slice 6).
        let durable_record = hub_event_record(&event);
        let turn_ended = matches!(event, HubEvent::TurnEnd { .. });
        let durable = if target_hub_session_id == hub_session_id {
            self.durable.as_ref()
        } else {
            None
        };
        let target = sessions
            .get_mut(&target_hub_session_id)
            .expect("target checked above");
        let seq = target.next_seq;
        if target.push_event(event, truncated, ts, &self.metrics) {
            if let Some(run_state) = updated_run_state {
                target.registration.run_state = run_state;
            }
            if truncated {
                self.metrics
                    .events_truncated
                    .fetch_add(1, Ordering::Relaxed);
            }
            self.metrics.events_accepted.fetch_add(1, Ordering::Relaxed);
            if let Some(durable) = durable {
                let queued = match durable_record {
                    Some(record) => {
                        durable.record_transcript(&target_hub_session_id, seq, ts, record)
                    }
                    None if turn_ended => durable.flush_session(&target_hub_session_id),
                    None => true,
                };
                if !queued {
                    self.metrics
                        .durable_writes_dropped
                        .fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }

    pub(super) fn register_child(
        &self,
        hub_session_id: &str,
        connection_id: u64,
        reg: HubChildRegistration,
    ) {
        if let Err(err) = validate_hub_child_registration(&reg) {
            tracing::warn!(
                hub_session_id = %hub_session_id,
                error = %err,
                "hub child registration rejected"
            );
            return;
        }
        let now = unix_now_secs();
        let mut sessions = self.sessions.lock().unwrap();
        let (
            child_hub_id,
            parent_connected,
            parent_node_fingerprint,
            child_registration,
            reclaim_ids,
        ) = {
            let Some(parent) = sessions.get(hub_session_id) else {
                return;
            };
            if parent.connection_id != connection_id || parent.parent_hub_session_id.is_some() {
                return;
            }
            let child_hub_id = derive_child_hub_session_id(
                &parent.node_fingerprint,
                &parent.registration.session_id,
                &reg.child_id,
            );
            let child_exists = match sessions.get(&child_hub_id) {
                Some(existing) => {
                    if existing.parent_hub_session_id.as_deref() != Some(hub_session_id) {
                        return;
                    }
                    true
                }
                None => false,
            };
            if parent.children_sync_pending {
                let attached_count = parent
                    .children
                    .iter()
                    .filter(|child_id| {
                        sessions.get(*child_id).is_some_and(|child| {
                            child.parent_hub_session_id.as_deref() == Some(hub_session_id)
                                && child.connection_id == parent.connection_id
                                && child.connected
                        })
                    })
                    .count();
                let existing_attached = child_exists
                    && sessions.get(&child_hub_id).is_some_and(|child| {
                        child.connection_id == parent.connection_id && child.connected
                    });
                if !existing_attached && attached_count >= HUB_MAX_CHILDREN_PER_SESSION {
                    tracing::warn!(
                        hub_session_id = %hub_session_id,
                        child_id = %reg.child_id,
                        "hub child registration rejected: child session cap reached"
                    );
                    return;
                }
            }
            let reclaim_ids = if child_exists
                || parent.children_sync_pending
                || parent.children.len() < HUB_MAX_CHILDREN_PER_SESSION
            {
                Vec::new()
            } else {
                // Reclaim unclaimed detached children (offline or from an older
                // parent connection) before rejecting a new child over the cap.
                let mut detached: Vec<(u64, String)> = parent
                    .children
                    .iter()
                    .filter_map(|child_id| {
                        sessions.get(child_id).and_then(|child| {
                            (child.parent_hub_session_id.as_deref() == Some(hub_session_id)
                                && (child.connection_id != parent.connection_id
                                    || !child.connected))
                                .then(|| (child.last_seen_ts, child_id.clone()))
                        })
                    })
                    .collect();
                detached.sort_by(|(ts_a, id_a), (ts_b, id_b)| {
                    ts_a.cmp(ts_b).then_with(|| id_a.cmp(id_b))
                });
                let excess = parent
                    .children
                    .len()
                    .saturating_add(1)
                    .saturating_sub(HUB_MAX_CHILDREN_PER_SESSION);
                let candidates: Vec<String> = detached
                    .into_iter()
                    .take(excess)
                    .map(|(_, child_id)| child_id)
                    .collect();
                if candidates.len() < excess {
                    tracing::warn!(
                        hub_session_id = %hub_session_id,
                        child_id = %reg.child_id,
                        "hub child registration rejected: child session cap reached"
                    );
                    return;
                }
                candidates
            };
            let mut child_registration = parent.registration.clone();
            child_registration.session_id = reg.child_id.clone();
            child_registration.provider = reg.provider.clone();
            child_registration.model = reg.model.clone();
            child_registration.run_state = reg.run_state;
            child_registration.capabilities = HubCapabilities {
                live_stream: true,
                interrupt: false,
                ask: false,
            };
            (
                child_hub_id,
                parent.connected,
                parent.node_fingerprint.clone(),
                child_registration,
                reclaim_ids,
            )
        };
        for reclaim_id in reclaim_ids {
            sessions.remove(&reclaim_id);
            if let Some(parent) = sessions.get_mut(hub_session_id) {
                parent.children.remove(&reclaim_id);
            }
        }

        if let Some(existing) = sessions.get_mut(&child_hub_id) {
            existing.registration = child_registration;
            existing.child_label = Some(reg.label);
            existing.connected = parent_connected;
            existing.connection_id = connection_id;
            existing.last_seen_ts = now;
        } else {
            let (events_tx, _) = broadcast::channel(HUB_BROADCAST_CAPACITY);
            sessions.insert(
                child_hub_id.clone(),
                HubSessionRecord {
                    hub_session_id: child_hub_id.clone(),
                    node_fingerprint: parent_node_fingerprint,
                    registration: child_registration,
                    connected: parent_connected,
                    last_seen_ts: now,
                    connection_id,
                    stream_epoch: generate_hub_epoch(),
                    next_seq: 1,
                    producer_cursors: VecDeque::with_capacity(HUB_PRODUCER_EPOCH_MAX),
                    replay: VecDeque::new(),
                    replay_bytes: 0,
                    replay_capacity: self.replay_capacity.min(HUB_CHILD_REPLAY_CAPACITY),
                    replay_max_bytes: self.replay_max_bytes.min(HUB_CHILD_REPLAY_MAX_BYTES),
                    delta_runs: DeltaRuns::default(),
                    events_tx,
                    command_tx: None,
                    parent_hub_session_id: Some(hub_session_id.to_string()),
                    child_label: Some(reg.label),
                    children: HashSet::new(),
                    children_sync_pending: false,
                },
            );
        }
        if let Some(parent) = sessions.get_mut(hub_session_id) {
            parent.children.insert(child_hub_id);
        }
    }

    pub(super) fn retire_child(&self, hub_session_id: &str, connection_id: u64, child_id: &str) {
        if !is_valid_child_id(child_id) {
            tracing::warn!(
                hub_session_id = %hub_session_id,
                "hub child retire rejected: invalid child_id"
            );
            return;
        }
        let mut sessions = self.sessions.lock().unwrap();
        let Some(parent) = sessions.get(hub_session_id) else {
            return;
        };
        if parent.connection_id != connection_id || parent.parent_hub_session_id.is_some() {
            return;
        }
        let child_hub_id = derive_child_hub_session_id(
            &parent.node_fingerprint,
            &parent.registration.session_id,
            child_id,
        );
        let linked = sessions
            .get(&child_hub_id)
            .is_some_and(|child| child.parent_hub_session_id.as_deref() == Some(hub_session_id));
        if !linked {
            return;
        }
        sessions.remove(&child_hub_id);
        if let Some(parent) = sessions.get_mut(hub_session_id) {
            parent.children.remove(&child_hub_id);
        }
    }

    pub(super) fn complete_child_sync(&self, hub_session_id: &str, connection_id: u64) {
        let mut sessions = self.sessions.lock().unwrap();
        let Some(parent) = sessions.get_mut(hub_session_id) else {
            return;
        };
        if parent.connection_id != connection_id
            || parent.parent_hub_session_id.is_some()
            || !parent.children_sync_pending
        {
            return;
        }
        parent.children_sync_pending = false;
        let parent_connection_id = parent.connection_id;
        let child_ids: Vec<String> = parent.children.iter().cloned().collect();
        let mut detached = Vec::new();
        for child_hub_id in child_ids {
            let Some(child) = sessions.get(&child_hub_id) else {
                continue;
            };
            if child.parent_hub_session_id.as_deref() == Some(hub_session_id)
                && (child.connection_id != parent_connection_id || !child.connected)
            {
                detached.push(child_hub_id);
            }
        }
        for child_hub_id in detached {
            sessions.remove(&child_hub_id);
            if let Some(parent) = sessions.get_mut(hub_session_id) {
                parent.children.remove(&child_hub_id);
            }
        }
    }

    pub(super) fn resolve_ack(
        &self,
        request_id: String,
        ok: bool,
        error: Option<String>,
        connection_id: u64,
    ) {
        let pending = {
            let mut map = self.pending_acks.lock().unwrap();
            if map
                .get(&request_id)
                .is_some_and(|entry| entry.connection_id == connection_id)
            {
                map.remove(&request_id)
            } else {
                None
            }
        };
        if let Some(entry) = pending {
            let _ = entry.tx.send(HubCommandAckResponse {
                request_id,
                ok,
                error,
            });
        }
    }

    pub(super) fn mark_connection_offline(&self, hub_session_id: &str, connection_id: u64) {
        let mut transitioned = false;
        {
            let mut sessions = self.sessions.lock().unwrap();
            let now = unix_now_secs();
            let (children, parent_connection_id): (Vec<String>, u64) =
                match sessions.get_mut(hub_session_id) {
                    Some(record) if record.connection_id == connection_id => {
                        transitioned = record.connected;
                        mark_record_offline(record, now);
                        (
                            record.children.iter().cloned().collect(),
                            record.connection_id,
                        )
                    }
                    _ => (Vec::new(), 0),
                };
            for child_hub_id in children {
                let Some(child) = sessions.get(&child_hub_id) else {
                    continue;
                };
                if child.parent_hub_session_id.as_deref() != Some(hub_session_id) {
                    continue;
                }
                if child.connection_id != parent_connection_id {
                    // Unclaimed detached child from an older connection: do not
                    // keep it around after the parent goes offline.
                    sessions.remove(&child_hub_id);
                    if let Some(parent) = sessions.get_mut(hub_session_id) {
                        parent.children.remove(&child_hub_id);
                    }
                } else if let Some(child) = sessions.get_mut(&child_hub_id) {
                    mark_record_offline(child, now);
                }
            }
            evict_excess_offline_sessions(&mut sessions);
        }
        if transitioned {
            tracing::info!(
                hub_session_id = %hub_session_id,
                connection_id,
                "hub session transitioned offline"
            );
        }

        // Fail any in-flight command acks awaiting this disconnected link immediately.
        let mut pending = self.pending_acks.lock().unwrap();
        pending.retain(|_, entry| entry.connection_id != connection_id);
    }

    pub(super) fn list_sessions(&self) -> Vec<HubSessionSummary> {
        let sessions = self.sessions.lock().unwrap();
        let mut summaries: Vec<HubSessionSummary> =
            sessions.values().map(HubSessionRecord::summary).collect();
        summaries.sort_by(|a, b| {
            b.connected
                .cmp(&a.connected)
                .then_with(|| b.last_seen_ts.cmp(&a.last_seen_ts))
                .then_with(|| a.hub_session_id.cmp(&b.hub_session_id))
        });
        summaries
    }
}

fn mark_record_offline(record: &mut HubSessionRecord, now: u64) {
    record.connected = false;
    record.registration.run_state = HubRunState::Offline;
    record.command_tx = None;
    record.last_seen_ts = now;
    record.children_sync_pending = false;
}

fn session_cap_reason(max_connected_sessions: usize) -> String {
    format!("hub connected session cap reached (max {max_connected_sessions})")
}

fn evict_excess_offline_sessions(sessions: &mut HashMap<String, HubSessionRecord>) {
    loop {
        let offline_count = sessions
            .values()
            .filter(|r| !r.connected && r.parent_hub_session_id.is_none())
            .count();
        if offline_count <= HUB_MAX_OFFLINE_SESSIONS {
            break;
        }
        let oldest_key = sessions
            .iter()
            .filter(|(_, r)| !r.connected && r.parent_hub_session_id.is_none())
            .min_by(|(id_a, a), (id_b, b)| {
                a.last_seen_ts
                    .cmp(&b.last_seen_ts)
                    .then_with(|| id_a.cmp(id_b))
            })
            .map(|(id, _)| id.clone());
        match oldest_key {
            Some(key) => remove_session_with_children(sessions, &key),
            None => break,
        }
    }
    remove_orphan_children(sessions);
}

fn remove_session_with_children(sessions: &mut HashMap<String, HubSessionRecord>, key: &str) {
    let mut children: Vec<String> = sessions
        .remove(key)
        .map(|record| record.children.into_iter().collect())
        .unwrap_or_default();
    children.extend(
        sessions
            .iter()
            .filter(|(_, record)| record.parent_hub_session_id.as_deref() == Some(key))
            .map(|(child_id, _)| child_id.clone()),
    );
    for child_id in children {
        sessions.remove(&child_id);
    }
}

fn remove_orphan_children(sessions: &mut HashMap<String, HubSessionRecord>) {
    let orphans: Vec<String> = sessions
        .iter()
        .filter_map(|(id, record)| {
            record
                .parent_hub_session_id
                .as_ref()
                .filter(|parent_id| !sessions.contains_key(*parent_id))
                .map(|_| id.clone())
        })
        .collect();
    for orphan_id in orphans {
        sessions.remove(&orphan_id);
    }
}
