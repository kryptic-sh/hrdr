//! Per-agent stamping of canonical transcript events: the sequence number and
//! unix-millisecond time assigned where an event is produced.
//!
//! Every canonical event carries the stamp its agent's [`StampSource`] gave it
//! when produced, from the turn callback through out-of-band producers and record
//! writers. Bookkeeping events (usage, quota, history, TODO updates, retry
//! waits and turn done) carry no stamp and never advance the sequence.

use std::sync::atomic::{
    AtomicU64,
    Ordering,
};

use crate::AgentEvent;

/// The canonical stamp of one event: its per-agent sequence number and the
/// unix-millisecond time at which it was produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventStamp {
    pub seq: u64,
    pub at_ms: i64,
}

/// An [`AgentEvent`] with its optional [`EventStamp`]. The fields are private so
/// only a [`StampSource`] assigns stamps; an event constructed through `From`
/// starts unstamped and is stamped by the registry entry it is recorded on.
#[derive(Debug, Clone)]
pub struct StampedEvent {
    event: AgentEvent,
    stamp: Option<EventStamp>,
}

/// One agent's monotonic sequence counter for canonical transcript events.
#[derive(Debug, Default)]
pub struct StampSource {
    next_seq: AtomicU64,
}

impl StampSource {
    /// A fresh counter starting at zero; the first canonical event gets sequence
    /// `1`.
    pub fn new() -> Self {
        Self {
            next_seq: AtomicU64::new(0),
        }
    }

    /// Seed the counter from a persisted log's highest sequence, so a continued
    /// agent's next canonical event gets `highest + 1` or above and never reuses
    /// a sequence already on disk. A counter already ahead of `highest` is never
    /// lowered.
    pub fn seed_above(&self, highest: u64) {
        self.next_seq.fetch_max(highest, Ordering::Relaxed);
    }

    /// Stamp `event` when it is canonical (adds a transcript row), advancing the
    /// sequence by one. Bookkeeping events keep `None` and leave the counter
    /// untouched.
    pub fn stamp(&self, event: AgentEvent) -> StampedEvent {
        if event.as_transcript().is_some() {
            let seq = self.next_seq.fetch_add(1, Ordering::Relaxed) + 1;
            let at_ms = crate::transcript::now_ms();
            StampedEvent {
                event,
                stamp: Some(EventStamp { seq, at_ms }),
            }
        } else {
            StampedEvent { event, stamp: None }
        }
    }

    /// Stamp `ev` only when it is canonical and still unstamped, leaving an
    /// existing stamp (and any non-canonical event) as it is.
    pub fn ensure_stamped(&self, ev: StampedEvent) -> StampedEvent {
        if ev.stamp.is_some() || ev.event.as_transcript().is_none() {
            ev
        } else {
            self.stamp(ev.event)
        }
    }
}

impl StampedEvent {
    /// The wrapped event.
    pub fn event(&self) -> &AgentEvent {
        &self.event
    }

    /// The wrapped event, mutably — for coalescing streamed deltas onto the
    /// first event while keeping its stamp.
    pub fn event_mut(&mut self) -> &mut AgentEvent {
        &mut self.event
    }

    /// The event's stamp, when it is canonical and stamped.
    pub fn stamp(&self) -> Option<EventStamp> {
        self.stamp
    }

    /// Take the event, dropping the stamp.
    pub fn into_event(self) -> AgentEvent {
        self.event
    }

    /// Take the event and its stamp separately.
    pub fn into_parts(self) -> (AgentEvent, Option<EventStamp>) {
        (self.event, self.stamp)
    }

    /// Whether the event is canonical (it adds a transcript row).
    pub fn is_canonical(&self) -> bool {
        self.event.as_transcript().is_some()
    }

    /// Replace the event payload while keeping the stamp (for example rewriting
    /// a delegated tool result for display). A non-canonical replacement clears
    /// the stamp, so only canonical events ever carry one.
    pub fn with_event(self, event: AgentEvent) -> Self {
        let stamp = if event.as_transcript().is_some() {
            self.stamp
        } else {
            None
        };
        Self { event, stamp }
    }
}

impl From<AgentEvent> for StampedEvent {
    fn from(event: AgentEvent) -> Self {
        Self { event, stamp: None }
    }
}

impl From<&AgentEvent> for StampedEvent {
    fn from(event: &AgentEvent) -> Self {
        Self {
            event: event.clone(),
            stamp: None,
        }
    }
}

impl From<&StampedEvent> for StampedEvent {
    fn from(ev: &StampedEvent) -> Self {
        ev.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage_event() -> AgentEvent {
        AgentEvent::Usage {
            prompt_tokens: 0,
            completion_tokens: 0,
            decode_ms: 0,
            cached_prompt_tokens: None,
            cache_creation_tokens: None,
            reasoning_tokens: None,
            cost_usd: None,
            session_cost_usd: None,
            cost_partial: false,
            rate_limits: None,
            quota: None,
        }
    }

    #[test]
    fn canonical_events_take_sequences_from_one() {
        let source = StampSource::new();
        for (event, want) in [
            (AgentEvent::Reasoning("thought".into()), 1),
            (AgentEvent::Text("hello".into()), 2),
            (AgentEvent::Notice("notice".into()), 3),
        ] {
            let stamped = source.stamp(event);
            let stamp = stamped.stamp().expect("canonical event is stamped");
            assert_eq!(stamp.seq, want);
            assert!(stamp.at_ms > 0);
            assert!(stamped.is_canonical());
        }
    }

    #[test]
    fn bookkeeping_events_are_unstamped_and_leave_the_counter_alone() {
        let source = StampSource::new();
        let before = source.stamp(AgentEvent::Text("first".into()));
        assert_eq!(before.stamp().expect("stamped").seq, 1);
        for ev in [
            usage_event(),
            AgentEvent::Quota(None),
            AgentEvent::History(std::sync::Arc::new(Vec::new())),
            AgentEvent::TodoUpdated(Vec::new()),
            AgentEvent::TurnDone,
        ] {
            let stamped = source.stamp(ev);
            assert!(stamped.stamp().is_none());
            assert!(!stamped.is_canonical());
        }
        let after = source.stamp(AgentEvent::Text("second".into()));
        assert_eq!(after.stamp().expect("stamped").seq, 2);
    }

    #[test]
    fn seeding_fresh_source_above_the_persisted_sequence_yields_the_next_one() {
        let source = StampSource::new();
        source.seed_above(41);
        let stamped = source.stamp(AgentEvent::Text("continued".into()));
        assert_eq!(stamped.stamp().expect("stamped").seq, 42);
    }

    #[test]
    fn seeding_below_the_current_counter_does_not_lower_it() {
        let source = StampSource::new();
        for _ in 0..5 {
            source.stamp(AgentEvent::Text("existing".into()));
        }
        source.seed_above(2);
        let stamped = source.stamp(AgentEvent::Text("next".into()));
        assert_eq!(
            stamped.stamp().expect("stamped").seq,
            6,
            "an already-ahead counter is untouched"
        );
    }

    #[test]
    fn seeding_twice_takes_the_highest_sequence() {
        let source = StampSource::new();
        source.seed_above(4);
        source.seed_above(10);
        let after_higher = source.stamp(AgentEvent::Text("first".into()));
        assert_eq!(after_higher.stamp().expect("stamped").seq, 11);

        let second = StampSource::new();
        second.seed_above(10);
        second.seed_above(4);
        let after_lower = second.stamp(AgentEvent::Text("first".into()));
        assert_eq!(after_lower.stamp().expect("stamped").seq, 11);
    }

    #[test]
    fn concurrent_stamping_yields_every_sequence_once() {
        let source = std::sync::Arc::new(StampSource::new());
        const THREADS: usize = 8;
        const EACH: usize = 500;
        let handles: Vec<_> = (0..THREADS)
            .map(|_| {
                let source = std::sync::Arc::clone(&source);
                std::thread::spawn(move || {
                    (0..EACH)
                        .map(|i| {
                            source
                                .stamp(AgentEvent::Text(i.to_string()))
                                .stamp()
                                .expect("stamped")
                                .seq
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let mut seqs: Vec<u64> = handles
            .into_iter()
            .flat_map(|h| h.join().expect("thread finished"))
            .collect();
        seqs.sort_unstable();
        let expect: Vec<u64> = (1..=(THREADS * EACH) as u64).collect();
        assert_eq!(seqs, expect);
    }

    #[test]
    fn ensure_stamped_keeps_existing_stamps_and_stamps_unstamped_canonical() {
        let source = StampSource::new();
        let original = source.stamp(AgentEvent::Text("first".into()));
        let original_stamp = original.stamp().expect("stamped");
        let kept = source.ensure_stamped(original.clone());
        assert_eq!(kept.stamp(), Some(original_stamp));

        let unstamped = StampedEvent::from(AgentEvent::Text("second".into()));
        let stamped = source.ensure_stamped(unstamped);
        let stamp = stamped.stamp().expect("canonical event stamped");
        assert_eq!(stamp.seq, 2);

        let bookkeeping = StampedEvent::from(AgentEvent::TurnDone);
        assert!(source.ensure_stamped(bookkeeping).stamp().is_none());
    }

    #[test]
    fn with_event_keeps_the_stamp_only_for_a_canonical_replacement() {
        let source = StampSource::new();
        let original = source.stamp(AgentEvent::Text("original".into()));
        let stamp = original.stamp().expect("stamped");

        let canonical = original
            .clone()
            .with_event(AgentEvent::Notice("rewritten".into()));
        assert_eq!(
            canonical.stamp(),
            Some(stamp),
            "a canonical replacement keeps the stamp"
        );

        let cleared = original.with_event(AgentEvent::TurnDone);
        assert!(
            cleared.stamp().is_none(),
            "a non-canonical replacement clears the stamp"
        );
        assert!(!cleared.is_canonical());
    }
}
