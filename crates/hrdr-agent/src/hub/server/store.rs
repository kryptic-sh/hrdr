use std::collections::{
    HashSet,
    VecDeque,
};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use tokio::sync::{
    broadcast,
    mpsc,
};

use super::state::{
    HubServerMetricCounters,
    HubSessionSummary,
};
use crate::hub::protocol::{
    HUB_EVENT_TEXT_MAX_BYTES,
    HubEvent,
    HubEventEnvelope,
    HubSessionRegistration,
    SignedHubCommand,
};

#[derive(Debug, Clone)]
pub(super) struct ProducerCursor {
    pub(super) epoch: String,
    pub(super) max_seq: u64,
}

/// One hub event serialized once and shared by replay and SSE subscribers.
///
/// A full replay ring folds a run of consecutive streaming deltas into one
/// entry ([`fold_delta_run`]): its envelope carries the run's last `seq` and
/// the run's text joined, and `delta_ends` records where each folded event's
/// text ended so a cursor inside the run resumes with only the unseen suffix.
pub(super) struct StoredHubEvent {
    pub(super) envelope: HubEventEnvelope,
    /// Cached JSON serialization of `envelope` (one copy for every subscriber).
    pub(super) json: String,
    pub(super) bytes: usize,
    /// For a folded run: the byte offset in the delta text at which each folded
    /// event ended, oldest first, so entry `i` ends seq `first_seq() + i`.
    /// Empty for an entry holding a single event.
    pub(super) delta_ends: Vec<usize>,
}

impl StoredHubEvent {
    pub(super) fn new(envelope: HubEventEnvelope, delta_ends: Vec<usize>) -> Option<Self> {
        let json = serde_json::to_string(&envelope).ok()?;
        Some(Self {
            bytes: json.len(),
            envelope,
            json,
            delta_ends,
        })
    }

    /// The `seq` of the oldest event this entry holds.
    pub(super) fn first_seq(&self) -> u64 {
        let folded = self.delta_ends.len().max(1) as u64;
        self.envelope.seq + 1 - folded
    }

    /// What a subscriber whose cursor is `seq` still has to receive from this
    /// entry: all of it when `seq` is before the entry, none of it when `seq`
    /// is at or past its end, and the unseen suffix of a folded run otherwise.
    pub(super) fn after(self: &Arc<Self>, seq: u64) -> Option<Arc<Self>> {
        if seq >= self.envelope.seq {
            return None;
        }
        let first = self.first_seq();
        if seq < first {
            return Some(Arc::clone(self));
        }
        let suffix = self.suffix_after(seq - first);
        debug_assert!(suffix.is_some(), "a folded entry resumes inside its run");
        // Should the fold's bookkeeping ever be wrong, resend the whole entry:
        // repeated text beats lost text.
        Some(suffix.unwrap_or_else(|| Arc::clone(self)))
    }

    /// This folded entry without the text of its first `seen + 1` events.
    fn suffix_after(&self, seen: u64) -> Option<Arc<Self>> {
        let seen = usize::try_from(seen).ok()?;
        let offset = *self.delta_ends.get(seen)?;
        let text = delta_text(&self.envelope.event)?;
        let event = with_delta_text(&self.envelope.event, text.get(offset..)?.to_string())?;
        let delta_ends = self.delta_ends[seen + 1..]
            .iter()
            .map(|end| end - offset)
            .collect();
        let envelope = HubEventEnvelope {
            event,
            ..self.envelope.clone()
        };
        Self::new(envelope, delta_ends).map(Arc::new)
    }
}

/// The streamed text of an event a replay ring may fold into its neighbour.
pub(super) fn delta_text(event: &HubEvent) -> Option<&str> {
    match event {
        HubEvent::TextDelta { text } | HubEvent::ReasoningDelta { text } => Some(text),
        HubEvent::ToolOutput { chunk, .. } => Some(chunk),
        _ => None,
    }
}

/// `event` with its streamed text replaced by `text`.
fn with_delta_text(event: &HubEvent, text: String) -> Option<HubEvent> {
    match event {
        HubEvent::TextDelta { .. } => Some(HubEvent::TextDelta { text }),
        HubEvent::ReasoningDelta { .. } => Some(HubEvent::ReasoningDelta { text }),
        HubEvent::ToolOutput { id, .. } => Some(HubEvent::ToolOutput {
            id: id.clone(),
            chunk: text,
        }),
        _ => None,
    }
}

/// Whether `next` streams more of the same entry `prev` ends with: the same
/// delta kind (the same call, for tool output), the very next `seq` in the same
/// epoch, and neither cut short by truncation.
fn continues_delta(prev: &StoredHubEvent, next: &StoredHubEvent) -> bool {
    let (a, b) = (&prev.envelope, &next.envelope);
    if a.truncated || b.truncated || a.stream_epoch != b.stream_epoch {
        return false;
    }
    if next.first_seq() != a.seq + 1 {
        return false;
    }
    match (&a.event, &b.event) {
        (HubEvent::TextDelta { .. }, HubEvent::TextDelta { .. })
        | (HubEvent::ReasoningDelta { .. }, HubEvent::ReasoningDelta { .. }) => true,
        (HubEvent::ToolOutput { id: a, .. }, HubEvent::ToolOutput { id: b, .. }) => a == b,
        _ => false,
    }
}

/// Fold a run of entries that each continue the one before into one entry,
/// keeping where every folded event ended. A run of one, or a fold that fails
/// to serialize, comes back unchanged.
pub(super) fn fold_delta_run(run: Vec<Arc<StoredHubEvent>>) -> Vec<Arc<StoredHubEvent>> {
    if run.len() < 2 {
        return run;
    }
    let mut text = String::new();
    let mut delta_ends = Vec::new();
    for stored in &run {
        let Some(part) = delta_text(&stored.envelope.event) else {
            return run;
        };
        let base = text.len();
        if stored.delta_ends.is_empty() {
            delta_ends.push(base + part.len());
        } else {
            delta_ends.extend(stored.delta_ends.iter().map(|end| base + end));
        }
        text.push_str(part);
    }
    let last = &run[run.len() - 1].envelope;
    let Some(event) = with_delta_text(&run[0].envelope.event, text) else {
        return run;
    };
    let envelope = HubEventEnvelope {
        event,
        ..last.clone()
    };
    match StoredHubEvent::new(envelope, delta_ends) {
        Some(folded) => vec![Arc::new(folded)],
        None => run,
    }
}

/// Where the replay ring's delta runs stand, so folding them costs a bounded
/// amount of work per event rather than a sweep of the whole ring.
#[derive(Debug, Default)]
pub(super) struct DeltaRuns {
    /// Trailing replay entries forming the delta run still streaming. It holds
    /// one replay slot however many events it has, and is folded when it ends;
    /// under the byte cap what it has streamed so far is folded early
    /// ([`HubSessionRecord::fold_open_run`]).
    pub(super) open: usize,
    /// Delta text bytes in the open run.
    open_text_bytes: usize,
    /// Serialized bytes of the open run's entries after its first one.
    open_tail_bytes: usize,
    /// Replay slots that folding the runs which ended unfolded would free.
    foldable: usize,
    /// Serialized bytes passed through a fold, and serialized bytes pushed,
    /// so a test can bound the folding work against the input.
    #[cfg(test)]
    pub(super) work: usize,
    #[cfg(test)]
    pub(super) pushed_bytes: usize,
    /// Early folds of the open run, so a test can tell that path ran.
    #[cfg(test)]
    pub(super) open_folds: usize,
}

pub(super) struct HubSessionRecord {
    pub(super) hub_session_id: String,
    pub(super) node_fingerprint: String,
    pub(super) registration: HubSessionRegistration,
    pub(super) connected: bool,
    pub(super) last_seen_ts: u64,
    pub(super) connection_id: u64,
    pub(super) stream_epoch: String,
    pub(super) next_seq: u64,
    pub(super) producer_cursors: VecDeque<ProducerCursor>,
    pub(super) replay: VecDeque<Arc<StoredHubEvent>>,
    pub(super) replay_bytes: usize,
    pub(super) replay_capacity: usize,
    pub(super) replay_max_bytes: usize,
    pub(super) delta_runs: DeltaRuns,
    pub(super) events_tx: broadcast::Sender<Arc<StoredHubEvent>>,
    pub(super) command_tx: Option<mpsc::Sender<SignedHubCommand>>,
    pub(super) parent_hub_session_id: Option<String>,
    pub(super) child_label: Option<String>,
    pub(super) children: HashSet<String>,
    /// A parent takeover/reconnect detached prior children; protects them from
    /// reclaim until the client sends `ChildSyncComplete` for this connection.
    pub(super) children_sync_pending: bool,
}

impl HubSessionRecord {
    pub(super) fn summary(&self) -> HubSessionSummary {
        HubSessionSummary {
            hub_session_id: self.hub_session_id.clone(),
            session_id: self.registration.session_id.clone(),
            node_fingerprint: self.node_fingerprint.clone(),
            session_name: self.registration.session_name.clone(),
            machine: self.registration.machine.clone(),
            cwd: self.registration.cwd.clone(),
            provider: self.registration.provider.clone(),
            model: self.registration.model.clone(),
            run_state: self.registration.run_state,
            connected: self.connected,
            last_seen_ts: self.last_seen_ts,
            capabilities: self.registration.capabilities,
            event_count: self.replay.len(),
            parent_hub_session_id: self.parent_hub_session_id.clone(),
            child_label: self.child_label.clone(),
        }
    }

    pub(super) fn push_event(
        &mut self,
        event: HubEvent,
        truncated: bool,
        ts: u64,
        metrics: &HubServerMetricCounters,
    ) -> bool {
        let seq = self.next_seq;
        let envelope = HubEventEnvelope {
            seq,
            stream_epoch: self.stream_epoch.clone(),
            ts,
            session_id: self.registration.session_id.clone(),
            event,
            truncated,
        };
        let Some(stored) = StoredHubEvent::new(envelope, Vec::new()) else {
            return false;
        };
        let bytes = stored.bytes;
        if self.replay_capacity == 0 || bytes > self.replay_max_bytes {
            return false;
        }
        // Streaming sends a delta per token, so a ring counted in events would
        // otherwise hold only the tail of the latest reply: a run of deltas
        // takes one slot while it streams and is folded into one entry when it
        // ends on a full ring, so a (re)connecting subscriber still replays the
        // tool calls between runs.
        let text_bytes = delta_text(&stored.envelope.event).map(str::len);
        let joins = self.delta_runs.open > 0
            && self
                .replay
                .back()
                .is_some_and(|prev| continues_delta(prev, &stored))
            && text_bytes.is_some_and(|text_bytes| {
                self.delta_runs.open_text_bytes + text_bytes <= HUB_EVENT_TEXT_MAX_BYTES
            });
        if !joins {
            self.end_open_run(bytes);
        }
        while self.over_capacity(joins, bytes) {
            if self.delta_runs.foldable > 0 {
                self.fold_ended_runs();
                continue;
            }
            if self.fold_open_run(bytes) {
                continue;
            }
            let Some(evicted) = self.replay.pop_front() else {
                break;
            };
            self.replay_bytes = self.replay_bytes.saturating_sub(evicted.bytes);
            metrics.replay_evicted.fetch_add(1, Ordering::Relaxed);
            if self.delta_runs.open > self.replay.len() {
                self.delta_runs.open = self.replay.len();
                self.delta_runs.open_text_bytes = self
                    .replay
                    .iter()
                    .filter_map(|stored| delta_text(&stored.envelope.event))
                    .map(str::len)
                    .sum();
                self.delta_runs.open_tail_bytes =
                    self.replay.iter().skip(1).map(|stored| stored.bytes).sum();
            }
        }
        match (joins, text_bytes) {
            (true, Some(text_bytes)) => {
                self.delta_runs.open += 1;
                self.delta_runs.open_text_bytes += text_bytes;
                self.delta_runs.open_tail_bytes += bytes;
            }
            (_, text_bytes) => {
                self.delta_runs.open = usize::from(text_bytes.is_some());
                self.delta_runs.open_text_bytes = text_bytes.unwrap_or(0);
                self.delta_runs.open_tail_bytes = 0;
            }
        }
        #[cfg(test)]
        {
            self.delta_runs.pushed_bytes += bytes;
        }
        let stored = Arc::new(stored);
        self.next_seq = self.next_seq.saturating_add(1);
        self.replay.push_back(Arc::clone(&stored));
        self.replay_bytes = self.replay_bytes.saturating_add(bytes);
        let _ = self.events_tx.send(stored);
        true
    }

    /// Whether adding an event of `bytes` overflows the ring, counting the open
    /// delta run as one slot and an event that `joins` it as no new one.
    fn over_capacity(&self, joins: bool, bytes: usize) -> bool {
        let slots = self.replay.len() - self.delta_runs.open.saturating_sub(1);
        slots + usize::from(!joins) > self.replay_capacity
            || self.replay_bytes.saturating_add(bytes) > self.replay_max_bytes
    }

    /// The open delta run has ended. On a ring an event of `incoming_bytes`
    /// would overflow it is folded now, once; otherwise it is left as it
    /// streamed and counted for [`Self::fold_ended_runs`].
    fn end_open_run(&mut self, incoming_bytes: usize) {
        let open = std::mem::take(&mut self.delta_runs.open);
        self.delta_runs.open_text_bytes = 0;
        self.delta_runs.open_tail_bytes = 0;
        if open < 2 {
            return;
        }
        let full = self.replay.len() + 1 > self.replay_capacity
            || self.replay_bytes.saturating_add(incoming_bytes) > self.replay_max_bytes;
        if !full {
            self.delta_runs.foldable += open - 1;
            return;
        }
        let run: Vec<_> = self.replay.split_off(self.replay.len() - open).into();
        let run_bytes: usize = run.iter().map(|stored| stored.bytes).sum();
        #[cfg(test)]
        {
            self.delta_runs.work += run_bytes;
        }
        let folded = fold_delta_run(run);
        let folded_bytes: usize = folded.iter().map(|stored| stored.bytes).sum();
        self.replay_bytes = self.replay_bytes - run_bytes + folded_bytes;
        self.replay.extend(folded);
    }

    /// Under the byte cap, fold what the open delta run has streamed so far
    /// into one entry, which the run then goes on from, rather than evict
    /// older events for a run that is one slot. A run of small deltas holds
    /// far more envelope than text, enough to fill a sub-agent view's byte cap
    /// by itself. Folding only once the entries after the first outweigh it
    /// (the first being the earlier fold) keeps the work per event bounded.
    /// Reports whether it folded.
    fn fold_open_run(&mut self, incoming_bytes: usize) -> bool {
        let open = self.delta_runs.open;
        if open < 2 || self.replay_bytes.saturating_add(incoming_bytes) <= self.replay_max_bytes {
            return false;
        }
        let start = self.replay.len() - open;
        if self.delta_runs.open_tail_bytes < self.replay[start].bytes {
            return false;
        }
        let run: Vec<_> = self.replay.split_off(start).into();
        let run_bytes: usize = run.iter().map(|stored| stored.bytes).sum();
        #[cfg(test)]
        {
            self.delta_runs.work += run_bytes;
            self.delta_runs.open_folds += 1;
        }
        let folded = fold_delta_run(run);
        let folded_bytes: usize = folded.iter().map(|stored| stored.bytes).sum();
        self.replay_bytes = self.replay_bytes - run_bytes + folded_bytes;
        self.delta_runs.open = folded.len();
        self.delta_runs.open_tail_bytes = folded.iter().skip(1).map(|stored| stored.bytes).sum();
        let shrank = folded.len() < open;
        self.replay.extend(folded);
        shrank
    }

    /// Fold every run of consecutive streaming deltas that ended unfolded into
    /// one entry per run, each holding at most [`HUB_EVENT_TEXT_MAX_BYTES`] of
    /// text so a folded event stays within the protocol's field bound. The open
    /// run is left to stream on.
    fn fold_ended_runs(&mut self) {
        let open = self
            .replay
            .split_off(self.replay.len() - self.delta_runs.open);
        #[cfg(test)]
        {
            self.delta_runs.work += self.replay.iter().map(|stored| stored.bytes).sum::<usize>();
        }
        let mut folded = VecDeque::with_capacity(self.replay.len() + open.len());
        let mut run: Vec<Arc<StoredHubEvent>> = Vec::new();
        let mut run_text_bytes = 0;
        for stored in self.replay.drain(..) {
            let text_bytes = delta_text(&stored.envelope.event).map_or(0, str::len);
            let joins = run
                .last()
                .is_some_and(|prev| continues_delta(prev, &stored))
                && run_text_bytes + text_bytes <= HUB_EVENT_TEXT_MAX_BYTES;
            if !joins {
                folded.extend(fold_delta_run(std::mem::take(&mut run)));
                run_text_bytes = 0;
            }
            run_text_bytes += text_bytes;
            run.push(stored);
        }
        folded.extend(fold_delta_run(run));
        folded.extend(open);
        self.replay_bytes = folded.iter().map(|stored| stored.bytes).sum();
        self.replay = folded;
        self.delta_runs.foldable = 0;
    }
}
