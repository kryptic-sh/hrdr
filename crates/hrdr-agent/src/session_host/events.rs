//! The host's append-only event log: monotonic cursors, bounded pages and a
//! wait that wakes when a new event lands.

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

#[derive(Default)]
struct EventLogState {
    events: Vec<SessionEvent>,
    head: u64,
}

/// One bounded page read out of the host event log.
pub(super) struct EventPage {
    pub(super) events: Vec<SessionEvent>,
    pub(super) next: EventCursor,
    pub(super) turn_ended: Option<TurnOutcome>,
    pub(super) timed_out: bool,
    pub(super) has_more: bool,
}

/// Every event a host's agents produced, in order.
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
        state.events.push(SessionEvent { cursor, body });
        drop(state);
        self.notify.notify_waiters();
        cursor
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
    /// streamed [`hrdr_transcript::Event`].
    pub(super) fn recorded(&self, agent: &super::AgentRef) -> Vec<hrdr_transcript::Record> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state
            .events
            .iter()
            .filter_map(|event| match &event.body {
                SessionEventBody::Record {
                    agent: recorded_agent,
                    record,
                } if recorded_agent == agent => Some(record_from_event(record)),
                _ => None,
            })
            .collect()
    }

    /// Every event after `from` in the log, in order.
    pub(super) fn since(&self, from: EventCursor) -> Vec<SessionEvent> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let start = usize::try_from(from.get()).unwrap_or(usize::MAX);
        state
            .events
            .get(start..)
            .map_or_else(Vec::new, |rest| rest.to_vec())
    }

    fn page(&self, from: EventCursor, timed_out: bool) -> EventPage {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let head = state.head;
        if head <= from.get() {
            return EventPage {
                events: Vec::new(),
                next: from,
                turn_ended: None,
                timed_out,
                has_more: false,
            };
        }
        let start = usize::try_from(from.get()).unwrap_or(usize::MAX);
        let mut events: Vec<SessionEvent> =
            state.events.get(start..).map_or_else(Vec::new, |rest| {
                rest.iter().take(EVENT_PAGE_SIZE).cloned().collect()
            });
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
        EventPage {
            events,
            next,
            turn_ended,
            timed_out: false,
            has_more,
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
