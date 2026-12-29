//! The all-agent record tap: every stamped event, with its agent's key, called
//! outside the entries lock.

use std::sync::mpsc;
use std::sync::{
    Arc,
    Mutex,
};
use std::time::Duration;

use super::tests::entry;
use super::*;
use crate::{
    AgentEvent,
    StampedEvent,
};

type SeenLog = Arc<Mutex<Vec<(u64, StampedEvent)>>>;

fn tap_log() -> (EventTap, SeenLog) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    let tap: EventTap = Arc::new(move |key: u64, ev: &StampedEvent| {
        sink.lock().unwrap().push((key, ev.clone()));
    });
    (tap, seen)
}

fn take(seen: &SeenLog) -> Vec<(u64, StampedEvent)> {
    std::mem::take(&mut *seen.lock().unwrap())
}

fn tool_end(id: &str, result: &str) -> AgentEvent {
    AgentEvent::ToolEnd {
        id: id.to_string(),
        name: "shell".to_string(),
        result: result.to_string(),
        ok: true,
    }
}

#[test]
fn the_event_tap_observes_every_record_path_with_the_agents_key_and_stamp() {
    const KEY: u64 = 7;
    let live = AgentRegistry::new();
    let mut e = entry(KEY);
    e.running = false;
    live.register(e);
    let (tap, seen) = tap_log();
    live.set_event_tap(Some(tap));

    let recorded = live.record(KEY, AgentEvent::Text("recorded".into()));
    let observed = take(&seen);
    assert_eq!(observed.len(), 1);
    assert_eq!(observed[0].0, KEY);
    assert_eq!(observed[0].1.stamp(), recorded.stamp());
    assert!(
        observed[0].1.stamp().is_some(),
        "a canonical event reaches the tap stamped"
    );
    assert!(matches!(observed[0].1.event(), AgentEvent::Text(t) if t == "recorded"));

    live.record_outside_turn(KEY, &AgentEvent::Notice("outside".into()));
    let observed = take(&seen);
    assert_eq!(observed.len(), 1);
    assert_eq!(observed[0].0, KEY);
    assert!(matches!(observed[0].1.event(), AgentEvent::Notice(t) if t == "outside"));
    let outside_stamp = observed[0].1.stamp().expect("stamped");
    let logged = live.timed_events_since(KEY, 0).expect("registered").0;
    let logged_outside = logged
        .iter()
        .find(|(ev, _)| matches!(ev.event(), AgentEvent::Notice(t) if t == "outside"))
        .expect("the outside notice is logged");
    assert_eq!(
        logged_outside.0.stamp(),
        Some(outside_stamp),
        "the tap sees the same canonical stamp the log holds"
    );

    live.record_live_notice(KEY, "live notice");
    let observed = take(&seen);
    assert_eq!(observed.len(), 1);
    assert_eq!(observed[0].0, KEY);
    assert!(matches!(observed[0].1.event(), AgentEvent::Notice(t) if t == "live notice"));
    assert!(observed[0].1.stamp().is_some());

    live.record_parked_tool_end(KEY, &tool_end("parked_free", "free"));
    let observed = take(&seen);
    assert_eq!(observed.len(), 1);
    assert_eq!(observed[0].0, KEY);
    assert!(matches!(
        observed[0].1.event(),
        AgentEvent::ToolEnd { id, result, .. } if id == "parked_free" && result == "free"
    ));
    assert!(observed[0].1.stamp().is_some());

    live.record(
        KEY,
        AgentEvent::ToolStart {
            id: "call_0".into(),
            name: "shell".into(),
            args: "{}".into(),
        },
    );
    take(&seen);
    live.record_parked_tool_end(KEY, &tool_end("call_0", "parked-held"));
    assert!(
        take(&seen).is_empty(),
        "a parked end held for a running call is not observed until it is written"
    );
    live.record(KEY, tool_end("call_0", "live"));
    let observed = take(&seen);
    assert_eq!(
        observed.len(),
        2,
        "the live end and the parked end it releases are both observed"
    );
    assert_eq!(observed[0].0, KEY);
    assert_eq!(observed[1].0, KEY);
    assert!(
        matches!(
            observed[0].1.event(),
            AgentEvent::ToolEnd { id, result, .. } if id == "call_0" && result == "live"
        ),
        "the live end is observed first: {:?}",
        observed[0].1
    );
    assert!(
        matches!(
            observed[1].1.event(),
            AgentEvent::ToolEnd { id, result, .. } if id == "call_0" && result == "parked-held"
        ),
        "the parked end is observed after the live end that released it: {:?}",
        observed[1].1
    );
    assert!(observed.iter().all(|(_, ev)| ev.stamp().is_some()));

    live.record(
        KEY,
        AgentEvent::ToolStart {
            id: "call_interrupt".into(),
            name: "shell".into(),
            args: "{}".into(),
        },
    );
    take(&seen);
    let ends = live.end_open_tools(KEY, "interrupted");
    let observed = take(&seen);
    assert_eq!(observed.len(), ends.len());
    for ((key, seen), end) in observed.iter().zip(&ends) {
        assert_eq!(*key, KEY);
        assert_eq!(seen.stamp(), end.stamp());
        assert!(seen.stamp().is_some());
    }

    live.record(999, AgentEvent::Text("nobody".into()));
    live.record_outside_turn(999, &AgentEvent::Notice("nobody".into()));
    live.record_live_notice(999, "nobody");
    live.record_parked_tool_end(999, &tool_end("nobody", "nobody"));
    assert!(live.end_open_tools(999, "nobody").is_empty());
    assert!(take(&seen).is_empty(), "unknown keys observe nothing");

    live.set_event_tap(None);
    live.record(KEY, AgentEvent::Text("after clear".into()));
    assert!(take(&seen).is_empty(), "no tap receives events after clear");
}

#[test]
fn end_open_tools_mid_thought_observes_held_asides_then_the_end() {
    const KEY: u64 = 8;
    let live = AgentRegistry::new();
    let mut e = entry(KEY);
    e.running = false;
    live.register(e);
    let (tap, seen) = tap_log();
    live.set_event_tap(Some(tap));

    live.record(
        KEY,
        AgentEvent::ToolStart {
            id: "call_open".into(),
            name: "shell".into(),
            args: "{}".into(),
        },
    );
    live.record(KEY, AgentEvent::Reasoning("thinking".into()));
    live.record(KEY, AgentEvent::Notice("held".into()));
    take(&seen);

    let ends = live.end_open_tools(KEY, "interrupted");
    assert_eq!(ends.len(), 1);
    let observed = take(&seen);
    assert_eq!(
        observed.len(),
        2,
        "the released aside and the tool end are both observed: {observed:?}"
    );
    assert_eq!(observed[0].0, KEY);
    assert_eq!(observed[1].0, KEY);
    assert!(
        matches!(observed[0].1.event(), AgentEvent::Notice(t) if t == "held"),
        "the held aside is observed first: {:?}",
        observed[0].1
    );
    assert!(
        matches!(
            observed[1].1.event(),
            AgentEvent::ToolEnd { id, ok: false, .. } if id == "call_open"
        ),
        "the end is observed after the aside it released: {:?}",
        observed[1].1
    );
    assert_eq!(observed[1].1.stamp(), ends[0].stamp());

    let (logged, _) = live.events_since(KEY, 0).expect("registered");
    let notice_at = logged
        .iter()
        .position(|ev| matches!(ev, AgentEvent::Notice(t) if t == "held"))
        .expect("the held aside is logged");
    let end_at = logged
        .iter()
        .position(|ev| matches!(ev, AgentEvent::ToolEnd { id, .. } if id == "call_open"))
        .expect("the interrupted tool's end is logged");
    assert!(
        notice_at < end_at,
        "the held aside lands ahead of the tool end: {logged:?}"
    );
    live.set_event_tap(None);
}

#[test]
fn a_tap_may_read_the_registry_without_deadlocking() {
    let live = AgentRegistry::new();
    let mut e = entry(1);
    e.running = false;
    live.register(e);
    let inner = live.clone();
    let (tx, rx) = mpsc::channel();
    let tx = Arc::new(Mutex::new(Some(tx)));
    let tap: EventTap = Arc::new(move |key: u64, ev: &StampedEvent| {
        // Reads the registry while it is recording; deadlocks if the tap is
        // called under the entries lock.
        let read = inner.stamp_source(key).is_some() && inner.turn(key).is_some();
        let signal = tx.lock().unwrap().take();
        if let Some(tx) = signal {
            let _ = tx.send((key, ev.stamp(), read));
        }
    });
    live.set_event_tap(Some(tap));
    let worker = live.clone();
    let handle = std::thread::spawn(move || worker.record(1, AgentEvent::Text("reentrant".into())));

    let (key, stamp, read) = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the tap ran outside the entries lock");
    handle.join().expect("the recording thread finished");
    live.set_event_tap(None);
    assert_eq!(key, 1);
    assert!(
        stamp.is_some(),
        "the recorded event reached the tap stamped"
    );
    assert!(read, "the tap read the registry while observing");
}
