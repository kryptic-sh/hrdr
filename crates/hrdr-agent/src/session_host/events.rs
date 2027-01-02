//! The host's event log: monotonic cursors, bounded pages and a wait that
//! wakes when a new event lands.
//!
//! The log is bounded, so its oldest events are dropped. What it streams
//! ([`SessionEventBody::Record`] and [`SessionEventBody::Live`]) and what a
//! waiter must not miss (everything else) are bounded apart, so no amount of
//! output pushes a turn's end out. A reader sees what it missed as
//! `missed_events`: every cursor is one event, so a hole is countable. A host
//! whose log has one reader keeps what that reader has not read yet, whatever
//! the limits ([`HostEvents::keep_unread`]).

use std::collections::{
    HashMap,
    VecDeque,
};
use std::sync::{
    Mutex,
    PoisonError,
};
use std::time::Duration;

use super::AgentRef;
use super::types::{
    EventCursor,
    SessionEvent,
    SessionEventBody,
    TurnOutcome,
};

/// Most events one `HostEvents::wait` page returns.
pub(super) const EVENT_PAGE_SIZE: usize = 256;
/// Most streamed events one log keeps.
const STREAMED_EVENT_CAPACITY: usize = 32_768;
/// Most bytes of streamed events one log keeps. The newest event stays even
/// when it alone is larger.
const STREAMED_EVENT_MAX_BYTES: usize = 16 * 1024 * 1024;
/// Most turn, ask and close events one log keeps.
const CONTROL_EVENT_CAPACITY: usize = 1_024;

mod report;
use report::ReportState;
pub(super) use report::Summary;

/// What a reader is told in place of `missed` events it did not get.
pub fn missed_events_notice(missed: u64) -> String {
    format!("{missed} events were dropped before they could be read")
}

/// [`missed_events_notice`] as a transcript event, for a reader that renders
/// records.
pub fn missed_events_record(missed: u64) -> hrdr_transcript::Event {
    hrdr_transcript::Event {
        seq: 0,
        at_ms: 0,
        body: hrdr_transcript::EventBody::Notice(missed_events_notice(missed)),
    }
}

struct Streamed {
    event: SessionEvent,
    bytes: usize,
}

#[derive(Default)]
struct EventLogState {
    streamed: VecDeque<Streamed>,
    streamed_bytes: usize,
    control: VecDeque<SessionEvent>,
    head: u64,
    /// How many records of each agent were dropped, for [`HostEvents::recorded`].
    dropped_records: HashMap<AgentRef, usize>,
    report: ReportState,
    /// The newest cursor the only reader has read, when what it has not read is
    /// not to be dropped. `None` drops the oldest whether read or not.
    read_to: Option<EventCursor>,
}

impl EventLogState {
    /// Whether `event` may be dropped to keep within the limits.
    fn droppable(read_to: Option<EventCursor>, event: &SessionEvent) -> bool {
        read_to.is_none_or(|read_to| event.cursor <= read_to)
    }

    fn append(&mut self, event: SessionEvent) {
        match &event.body {
            SessionEventBody::Record {
                agent: AgentRef::Main,
                record,
            } => self.report.record(event.cursor, &record.body),
            SessionEventBody::TurnEnded {
                agent: AgentRef::Main,
                outcome,
                ..
            } => self.report.turn_ended(event.cursor, outcome),
            _ => {}
        }
        if !matches!(
            event.body,
            SessionEventBody::Record { .. } | SessionEventBody::Live { .. }
        ) {
            self.control.push_back(event);
            while self.control.len() > CONTROL_EVENT_CAPACITY
                && self
                    .control
                    .front()
                    .is_some_and(|oldest| Self::droppable(self.read_to, oldest))
            {
                self.control.pop_front();
            }
            return;
        }
        let bytes = event_bytes(&event);
        self.streamed_bytes += bytes;
        self.streamed.push_back(Streamed { event, bytes });
        while self.streamed.len() > 1
            && (self.streamed.len() > STREAMED_EVENT_CAPACITY
                || self.streamed_bytes > STREAMED_EVENT_MAX_BYTES)
            && self
                .streamed
                .front()
                .is_some_and(|oldest| Self::droppable(self.read_to, &oldest.event))
        {
            let Some(oldest) = self.streamed.pop_front() else {
                break;
            };
            self.streamed_bytes -= oldest.bytes;
            if let SessionEventBody::Record { agent, .. } = oldest.event.body {
                *self.dropped_records.entry(agent).or_default() += 1;
            }
        }
    }

    /// The events still held after `from`, in cursor order.
    fn after(&self, from: EventCursor) -> impl Iterator<Item = &SessionEvent> {
        let streamed = self
            .streamed
            .partition_point(|held| held.event.cursor <= from);
        let control = self.control.partition_point(|event| event.cursor <= from);
        let mut streamed = self
            .streamed
            .range(streamed..)
            .map(|held| &held.event)
            .peekable();
        let mut control = self.control.range(control..).peekable();
        std::iter::from_fn(move || {
            let streamed_is_next = match (streamed.peek(), control.peek()) {
                (Some(a), Some(b)) => a.cursor < b.cursor,
                (a, _) => a.is_some(),
            };
            if streamed_is_next {
                streamed.next()
            } else {
                control.next()
            }
        })
    }
}

/// How many of the events in `(from, next]` are not among the `held` ones.
fn missed(from: EventCursor, next: EventCursor, held: usize) -> u64 {
    next.get()
        .saturating_sub(from.get())
        .saturating_sub(held as u64)
}

/// About what `event` keeps in memory: itself and the text it owns.
fn event_bytes(event: &SessionEvent) -> usize {
    use hrdr_transcript::EventBody;
    let text = match &event.body {
        SessionEventBody::Record { record, .. } => match &record.body {
            EventBody::Reasoning(text)
            | EventBody::Text(text)
            | EventBody::Notice(text)
            | EventBody::Steered(text) => text.len(),
            EventBody::PeerDelivered { sender, text } => peer_bytes(sender) + text.len(),
            EventBody::ToolStart { id, name, args } => id.len() + name.len() + args.len(),
            EventBody::ToolOutput { id, chunk } => id.len() + chunk.len(),
            EventBody::ToolEnd {
                id, name, result, ..
            } => id.len() + name.len() + result.len(),
            EventBody::PeerRelayed { from, to, text } => from.len() + to.len() + text.len(),
        },
        SessionEventBody::Live {
            event: crate::AgentEvent::TodoUpdated(todos),
            ..
        } => todos
            .iter()
            .map(|todo| {
                size_of_val(todo)
                    + todo.content.len()
                    + todo.status.len()
                    + todo.evidence.as_ref().map_or(0, String::len)
            })
            .sum(),
        SessionEventBody::Live {
            event: crate::AgentEvent::Retry(notice),
            ..
        } => notice.cause.len(),
        _ => 0,
    };
    size_of::<SessionEvent>() + text
}

/// The text a peer's identity owns.
fn peer_bytes(peer: &hrdr_transcript::PeerIdentity) -> usize {
    peer.session_id.len()
        + peer.session_name.len()
        + peer.cwd.len()
        + peer.agent.len()
        + peer.machine.as_ref().map_or(0, String::len)
        + peer.fingerprint.as_ref().map_or(0, String::len)
}

/// One bounded page read out of the host event log.
pub(super) struct EventPage {
    pub(super) events: Vec<SessionEvent>,
    pub(super) next: EventCursor,
    pub(super) turn_ended: Option<TurnOutcome>,
    pub(super) timed_out: bool,
    pub(super) has_more: bool,
    pub(super) missed_events: u64,
}

/// The newest events a host's agents produced, in order.
pub(super) struct HostEvents {
    state: Mutex<EventLogState>,
    notify: tokio::sync::Notify,
    secrets: Vec<String>,
}

impl HostEvents {
    /// A fresh, empty log whose recorded records redact `secrets`.
    pub(super) fn new(secrets: Vec<String>) -> Self {
        Self {
            state: Mutex::new(EventLogState::default()),
            notify: tokio::sync::Notify::new(),
            secrets,
        }
    }

    /// Append one event, returning the cursor it was given.
    pub(super) fn push(&self, mut body: SessionEventBody) -> EventCursor {
        redact_record_body(&mut body, &self.secrets);
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.head = state.head.saturating_add(1);
        let cursor = EventCursor::new(state.head);
        state.append(SessionEvent { cursor, body });
        drop(state);
        self.notify.notify_waiters();
        cursor
    }

    /// Drop nothing its reader has not read, whatever the limits: for a host
    /// whose log has one reader, which then misses nothing. The reader says how
    /// far it got by the cursor it next waits from. Nothing blocks a producer,
    /// so while the reader stalls the log grows by what is still to be read.
    pub(super) fn keep_unread(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.read_to.get_or_insert(EventCursor::new(0));
    }

    /// What a report from `from` says, and how many events after it were
    /// dropped.
    pub(super) fn report(&self, from: EventCursor) -> (Summary, u64) {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let held = state.after(from).count();
        let missed = missed(from, EventCursor::new(state.head), held);
        (state.report.since(from), missed)
    }

    /// The cursor of the newest event, or zero when the log is empty.
    pub(super) fn head(&self) -> EventCursor {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        EventCursor::new(state.head)
    }

    /// Wait for events after `from`, returning at most [`EVENT_PAGE_SIZE`] of
    /// them. Times out with the requested cursor unchanged when nothing lands;
    /// returns an empty page early when [`HostEvents::wake`] fires.
    pub(super) async fn wait(&self, from: EventCursor, timeout: Duration) -> EventPage {
        let deadline = tokio::time::Instant::now() + timeout;
        let notified = self.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let page = self.page(from, false);
        if !page.events.is_empty() {
            return page;
        }
        if tokio::time::Instant::now() >= deadline {
            return self.page(from, true);
        }
        tokio::select! {
            _ = &mut notified => self.page(from, false),
            () = tokio::time::sleep_until(deadline) => self.page(from, true),
        }
    }

    /// Wake a waiter parked in [`HostEvents::wait`] even when no event landed,
    /// so a snapshot change reaches the client without a new log entry.
    pub(super) fn wake(&self) {
        self.notify.notify_waiters();
    }

    /// The canonical events the host streamed for `agent`, projected to
    /// [`Record`]s in occurrence order. Used by an ephemeral session's history,
    /// which has no transcript file. Unlike a durable JSONL log it carries no
    /// framing records and no coalesced lines; the canonical stamps stay on the
    /// streamed [`hrdr_transcript::Event`]. When the log has dropped the oldest
    /// of them, the history opens with a notice saying how many.
    pub(super) fn recorded(&self, agent: &super::AgentRef) -> Vec<hrdr_transcript::Record> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let dropped = state.dropped_records.get(agent).map(|count| {
            crate::transcript_log::record_from_body(&hrdr_transcript::EventBody::Notice(format!(
                "{count} earlier transcript events were dropped: an ephemeral session keeps \
                 only the newest in memory"
            )))
        });
        let held = state
            .after(EventCursor::new(0))
            .filter_map(|event| match &event.body {
                SessionEventBody::Record {
                    agent: recorded_agent,
                    record,
                } if recorded_agent == agent => Some(record_from_event(record)),
                _ => None,
            });
        dropped.into_iter().chain(held).collect()
    }

    /// Every event still held after `from`, in order, and how many after it
    /// were dropped.
    #[cfg(test)]
    pub(super) fn since(&self, from: EventCursor) -> (Vec<SessionEvent>, u64) {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let events: Vec<SessionEvent> = state.after(from).cloned().collect();
        let missed = missed(from, EventCursor::new(state.head), events.len());
        (events, missed)
    }

    fn page(&self, from: EventCursor, timed_out: bool) -> EventPage {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(read_to) = &mut state.read_to {
            *read_to = (*read_to).max(from);
        }
        let head = state.head;
        if head <= from.get() {
            return EventPage {
                events: Vec::new(),
                next: from,
                turn_ended: None,
                timed_out,
                has_more: false,
                missed_events: 0,
            };
        }
        let mut events: Vec<SessionEvent> =
            state.after(from).take(EVENT_PAGE_SIZE).cloned().collect();
        let mut turn_ended = None;
        if let Some(index) = events.iter().position(|event| {
            matches!(
                event.body,
                SessionEventBody::TurnEnded {
                    agent: AgentRef::Main,
                    ..
                }
            )
        }) {
            if let SessionEventBody::TurnEnded {
                agent: AgentRef::Main,
                outcome,
                ..
            } = &events[index].body
            {
                turn_ended = Some(outcome.clone());
            }
            events.truncate(index + 1);
        }
        let next = events.last().map_or(from, |event| event.cursor);
        let has_more = head > next.get();
        let events_len = events.len();
        EventPage {
            events,
            next,
            turn_ended,
            timed_out: false,
            has_more,
            missed_events: missed(from, next, events_len),
        }
    }
}

/// Redact credentials out of the recorded transcript bodies that can carry
/// provider or tool error text: notices (which include error notices from
/// failed turns, compaction failures and sub-agent errors) and failed tool
/// results.
fn redact_record_body(body: &mut SessionEventBody, secrets: &[String]) {
    let SessionEventBody::Record { record, .. } = body else {
        return;
    };
    match &mut record.body {
        hrdr_transcript::EventBody::Notice(text) => {
            *text = crate::redact_secrets(text, secrets);
        }
        hrdr_transcript::EventBody::ToolEnd {
            ok: false, result, ..
        } => {
            *result = crate::redact_secrets(result, secrets);
        }
        _ => {}
    }
}

/// One stamped canonical event as the durable record its transcript line
/// stores, so an ephemeral session's in-memory history matches a saved
/// session's on-disk history.
fn record_from_event(event: &hrdr_transcript::Event) -> hrdr_transcript::Record {
    crate::transcript_log::record_from_body(&event.body)
}

#[cfg(test)]
mod tests;
