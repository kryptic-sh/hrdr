use std::time::Duration;

use hrdr_transcript::EventBody;

use super::*;
use crate::TurnEndReason;

fn record(text: String) -> SessionEventBody {
    SessionEventBody::Record {
        agent: AgentRef::Main,
        record: hrdr_transcript::Event {
            seq: 1,
            at_ms: 0,
            body: EventBody::Text(text),
        },
    }
}

fn turn_ended() -> SessionEventBody {
    SessionEventBody::TurnEnded {
        agent: AgentRef::Main,
        outcome: TurnOutcome::Ended(TurnEndReason::Completed),
        generation: 0,
    }
}

const MEBIBYTE: usize = 1024 * 1024;

#[test]
fn streamed_events_stay_within_the_byte_limit() {
    let log = HostEvents::new(Vec::new());
    for _ in 0..40 {
        log.push(record("x".repeat(MEBIBYTE)));
    }
    let (held, missed) = log.since(EventCursor::new(0));
    assert!(
        held.len() * MEBIBYTE <= STREAMED_EVENT_MAX_BYTES,
        "{}",
        held.len()
    );
    assert_eq!(held.len() as u64 + missed, 40);
    assert_eq!(held.last().map(|e| e.cursor), Some(EventCursor::new(40)));
}

#[test]
fn an_event_larger_than_the_byte_limit_is_still_readable() {
    let log = HostEvents::new(Vec::new());
    log.push(record("x".repeat(STREAMED_EVENT_MAX_BYTES + 1)));
    assert_eq!(log.since(EventCursor::new(0)).0.len(), 1);
}

#[test]
fn streamed_events_stay_within_the_count_limit() {
    let log = HostEvents::new(Vec::new());
    for _ in 0..STREAMED_EVENT_CAPACITY + 10 {
        log.push(record(String::new()));
    }
    let (held, missed) = log.since(EventCursor::new(0));
    assert_eq!(held.len(), STREAMED_EVENT_CAPACITY);
    assert_eq!(missed, 10);
}

#[tokio::test]
async fn an_old_cursor_sees_the_gap_and_then_goes_on() {
    let log = HostEvents::new(Vec::new());
    for _ in 0..40 {
        log.push(record("x".repeat(MEBIBYTE)));
    }
    let first = log.wait(EventCursor::new(2), Duration::ZERO).await;
    assert!(first.missed_events > 0);
    let oldest = first.events[0].cursor;
    assert_eq!(oldest.get(), 2 + first.missed_events + 1);
    assert_eq!(first.next, EventCursor::new(40));

    log.push(record("next".to_string()));
    let second = log.wait(first.next, Duration::ZERO).await;
    assert_eq!(second.missed_events, 0);
    assert_eq!(second.next, EventCursor::new(41));
    assert_eq!(second.events.len(), 1);
}

#[tokio::test]
async fn output_after_a_turn_end_does_not_push_it_out() {
    let log = HostEvents::new(Vec::new());
    log.push(record("before".to_string()));
    log.push(turn_ended());
    for _ in 0..40 {
        log.push(record("x".repeat(MEBIBYTE)));
    }
    let page = log.wait(EventCursor::new(0), Duration::ZERO).await;
    assert!(page.turn_ended.is_some());
    assert_eq!(page.next, EventCursor::new(2));
    assert_eq!(page.missed_events, 1);
    let rest = log.wait(page.next, Duration::ZERO).await;
    assert!(rest.missed_events > 0);
    assert_eq!(rest.next, EventCursor::new(42));
}

#[test]
fn a_history_that_lost_its_oldest_records_says_so_first() {
    let log = HostEvents::new(Vec::new());
    for _ in 0..40 {
        log.push(record("x".repeat(MEBIBYTE)));
    }
    let history = log.recorded(&AgentRef::Main);
    let Some(EventBody::Notice(notice)) = history[0].as_transcript() else {
        panic!("the history opens with {:?}", history[0]);
    };
    assert!(
        notice.contains("earlier transcript events were dropped"),
        "{notice}"
    );
    assert!(history.len() < 20);
}
