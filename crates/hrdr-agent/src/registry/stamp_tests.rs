//! Stamp invariants: one monotonic sequence per agent, shared by every producer,
//! with held events keeping the stamp they were produced with.

use super::*;
use crate::messaging::{
    DEFAULT_CONTENT_TYPE,
    SendStatus,
};
use crate::mock_server::{
    MockResp,
    MockServer,
    stop_chunk,
    test_cfg,
    text_chunk,
};
use crate::registry::tests::entry;
use crate::{
    Agent,
    AgentEvent,
    AgentHandle,
    AgentId,
    AgentUsage,
    Envelope,
    Mailbox,
    PeerMessage,
    Steer,
};

type Log = Vec<(crate::StampedEvent, std::time::Instant)>;

fn log_of(live: &AgentRegistry, key: u64) -> Log {
    live.timed_events_since(key, 0)
        .expect("the agent is registered")
        .0
}

/// The sequence number of the one logged event matching `pred`.
fn seq_of(log: &Log, what: &str, pred: impl Fn(&AgentEvent) -> bool) -> u64 {
    let mut found = log.iter().filter(|(ev, _)| pred(ev.event()));
    let (ev, _) = found
        .next()
        .unwrap_or_else(|| panic!("{what} missing from the log"));
    assert!(
        found.next().is_none(),
        "{what} matched more than one logged event"
    );
    ev.stamp()
        .unwrap_or_else(|| panic!("{what} reached the log unstamped"))
        .seq
}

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

/// Turn events and registry records share the agent's one counter, so a second
/// turn continues the sequence instead of restarting it, and an out-of-band
/// notice between turns takes the next number with no duplicate.
#[tokio::test]
async fn turn_and_out_of_band_stamps_share_one_counter_across_turns() {
    let server = MockServer::start_with_body_hook(
        vec![
            MockResp::Sse(vec![
                text_chunk("c1", "first reply"),
                stop_chunk("c1"),
                "[DONE]".to_string(),
            ]),
            MockResp::Sse(vec![
                text_chunk("c2", "second reply"),
                stop_chunk("c2"),
                "[DONE]".to_string(),
            ]),
        ],
        |_, _| {},
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    let live = AgentRegistry::new();
    let mailbox = Mailbox::new();
    live.register_session(
        AgentHandle::new(agent),
        Arc::clone(&mailbox),
        "m".to_string(),
        None,
        server.base_url(),
        AgentUsage::default(),
    );

    let mut per_turn: Vec<Vec<u64>> = Vec::new();
    for input in ["first", "second"] {
        mailbox.send(Envelope::user(Steer::plain(input)));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let outcome = Arc::new(Mutex::new(None));
        let handle = live
            .start_turn(
                MAIN_KEY,
                {
                    let seen = Arc::clone(&seen);
                    move |ev| seen.lock().unwrap().push(ev)
                },
                {
                    let outcome = Arc::clone(&outcome);
                    move |o| async move {
                        *outcome.lock().unwrap() = Some(o);
                    }
                },
            )
            .expect("the session agent can be driven");
        handle.await.expect("the turn task finishes");
        let outcome = outcome.lock().unwrap().take().expect("on_done ran");
        assert!(
            !outcome.panicked && outcome.error.is_none(),
            "turn failed: {outcome:?}"
        );
        let seen = seen.lock().unwrap();
        for ev in seen.iter() {
            assert_eq!(
                ev.is_canonical(),
                ev.stamp().is_some(),
                "callback event carries a stamp exactly when canonical: {ev:?}"
            );
        }
        assert!(
            seen.iter()
                .any(|ev| matches!(ev.event(), AgentEvent::TurnDone)),
            "the terminal bookkeeping event reached the callback: {seen:?}"
        );
        let seqs: Vec<u64> = seen
            .iter()
            .filter_map(|ev| ev.stamp().map(|s| s.seq))
            .collect();
        assert!(!seqs.is_empty(), "the turn emitted canonical events");
        assert!(
            seqs.windows(2).all(|w| w[0] < w[1]),
            "a turn's sequence strictly increases: {seqs:?}"
        );
        per_turn.push(seqs);
        drop(seen);
        if per_turn.len() == 1 {
            live.record_live_notice(MAIN_KEY, "between turns");
        }
    }

    let log = log_of(&live, MAIN_KEY);
    let notice_seq = seq_of(
        &log,
        "between-turns notice",
        |ev| matches!(ev, AgentEvent::Notice(n) if n == "between turns"),
    );
    assert!(
        notice_seq > *per_turn[0].last().expect("first turn had events"),
        "the notice takes the next sequence after turn one: {notice_seq} vs {:?}",
        per_turn[0]
    );
    assert!(
        per_turn[1][0] > notice_seq,
        "turn two continues after the notice: {notice_seq} vs {:?}",
        per_turn[1]
    );

    for (ev, _) in &log {
        assert_eq!(
            ev.is_canonical(),
            ev.stamp().is_some(),
            "logged event carries a stamp exactly when canonical: {ev:?}"
        );
    }
    let mut seqs: Vec<u64> = log
        .iter()
        .filter_map(|(ev, _)| ev.stamp().map(|s| s.seq))
        .collect();
    seqs.sort_unstable();
    assert_eq!(
        seqs,
        (1..=seqs.len() as u64).collect::<Vec<_>>(),
        "every canonical sequence appears once, in order"
    );
}

/// The main agent and a sub-agent each have their own counter, both starting at
/// one and unaffected by the other; a later turn on the same agent continues
/// where its earlier turn left off.
#[test]
fn each_agent_has_its_own_counter_that_survives_a_turn_boundary() {
    let live = AgentRegistry::new();
    live.register(entry(MAIN_KEY));
    live.register(entry(1));

    live.begin_turn(MAIN_KEY);
    let main_first = live.record(MAIN_KEY, AgentEvent::Text("main one".into()));
    live.end_turn(MAIN_KEY);

    let sub_first = live.record(1, AgentEvent::Text("sub one".into()));

    live.begin_turn(MAIN_KEY);
    let main_second = live.record(MAIN_KEY, AgentEvent::Text("main two".into()));
    let sub_second = live.record(1, AgentEvent::Text("sub two".into()));

    assert_eq!(main_first.stamp().expect("stamped").seq, 1);
    assert_eq!(sub_first.stamp().expect("stamped").seq, 1);
    assert_eq!(
        main_second.stamp().expect("stamped").seq,
        2,
        "a new turn on main continues main's sequence"
    );
    assert_eq!(
        sub_second.stamp().expect("stamped").seq,
        2,
        "main's records did not advance the sub-agent's counter"
    );
}

/// Every out-of-band producer draws from the same agent counter as `record`,
/// strictly increasing with no duplicates. A parked end held for a reused id
/// and a notice held behind an open thought keep the stamp they were produced
/// with, even though they reach the log later.
#[test]
fn all_producers_share_one_sequence_and_held_events_keep_their_stamps() {
    let live = AgentRegistry::new();
    live.register(entry(MAIN_KEY));
    live.register(entry(1));
    live.update(1, |e| e.bg_id = Some(10));

    let tool_end = |id: &str, result: &str| AgentEvent::ToolEnd {
        id: id.to_string(),
        name: "shell".to_string(),
        result: result.to_string(),
        ok: true,
    };

    // 1–3: a notice held behind an open thought, then released by the closing
    // event.
    live.record(MAIN_KEY, AgentEvent::Reasoning("start thought".into()));
    live.record(MAIN_KEY, AgentEvent::Notice("held aside notice".into()));
    live.record(MAIN_KEY, AgentEvent::Text("close thought".into()));

    // 4: a live-only notice.
    live.record_live_notice(MAIN_KEY, "live notice");

    // 5: open a call, then an immediate parked end (6) and a held parked end
    // (7) for the still-open id.
    live.record(
        MAIN_KEY,
        AgentEvent::ToolStart {
            id: "call_0".to_string(),
            name: "shell".to_string(),
            args: "{}".to_string(),
        },
    );
    live.record_parked_tool_end(MAIN_KEY, &tool_end("parked_free", "parked-free"));
    live.record_parked_tool_end(MAIN_KEY, &tool_end("call_0", "parked-held"));
    live.record(MAIN_KEY, AgentEvent::Text("during held".into())); // 8
    live.record(MAIN_KEY, tool_end("call_0", "later own end")); // 9

    // 10: an event recorded outside a turn.
    live.record_outside_turn(MAIN_KEY, &AgentEvent::Notice("outside notice".into()));

    // 11–12: open_tool_ends stamps the end, and recording it keeps that stamp.
    live.record(
        MAIN_KEY,
        AgentEvent::ToolStart {
            id: "call_crash".to_string(),
            name: "shell".to_string(),
            args: "{}".to_string(),
        },
    );
    let crash_ends = live.open_tool_ends(MAIN_KEY, "turn crashed");
    assert_eq!(crash_ends.len(), 1);
    assert_eq!(crash_ends[0].stamp().expect("stamped").seq, 12);
    for ev in crash_ends {
        live.record(MAIN_KEY, ev);
    }

    // 13–14: end_open_tools stamps and logs each killed call's end.
    live.record(
        MAIN_KEY,
        AgentEvent::ToolStart {
            id: "call_interrupt".to_string(),
            name: "shell".to_string(),
            args: "{}".to_string(),
        },
    );
    let interrupted = live.end_open_tools(MAIN_KEY, "interrupted");
    assert_eq!(interrupted.len(), 1);
    assert_eq!(interrupted[0].stamp().expect("stamped").seq, 14);

    // 15: the router's PeerRelayed entry on the main agent's transcript.
    let sender = live.router().sender(1).expect("sub-agent sender");
    let status = live
        .router()
        .deliver(
            AgentId::Main,
            Envelope::subagent_to_main(PeerMessage {
                sender,
                body: "peer hello".to_string(),
                content_type: DEFAULT_CONTENT_TYPE.into(),
                attachments: Vec::new(),
            }),
        )
        .expect("peer message delivered");
    assert_eq!(status, SendStatus::Accepted);

    // Bookkeeping events take no sequence and are logged unstamped.
    for ev in [
        usage_event(),
        AgentEvent::Quota(None),
        AgentEvent::History(Arc::new(Vec::new())),
        AgentEvent::TodoUpdated(Vec::new()),
        AgentEvent::TurnDone,
    ] {
        let stamped = live.record(MAIN_KEY, ev);
        assert!(!stamped.is_canonical());
        assert!(
            stamped.stamp().is_none(),
            "bookkeeping is unstamped: {stamped:?}"
        );
    }

    // 16: the next canonical event continues with no gap.
    live.record(MAIN_KEY, AgentEvent::Text("after bookkeeping".into()));

    let log = log_of(&live, MAIN_KEY);
    for (ev, _) in &log {
        assert_eq!(
            ev.is_canonical(),
            ev.stamp().is_some(),
            "canonicality and stamp agree: {ev:?}"
        );
        if let Some(stamp) = ev.stamp() {
            assert!(stamp.at_ms > 0, "stamp carries wall time: {ev:?}");
        }
    }

    // Every producer took the next number in production order.
    assert_eq!(
        seq_of(
            &log,
            "reasoning",
            |ev| matches!(ev, AgentEvent::Reasoning(t) if t == "start thought")
        ),
        1
    );
    assert_eq!(
        seq_of(
            &log,
            "held aside notice",
            |ev| matches!(ev, AgentEvent::Notice(n) if n == "held aside notice")
        ),
        2
    );
    assert_eq!(
        seq_of(
            &log,
            "closing text",
            |ev| matches!(ev, AgentEvent::Text(t) if t == "close thought")
        ),
        3
    );
    assert_eq!(
        seq_of(
            &log,
            "live notice",
            |ev| matches!(ev, AgentEvent::Notice(n) if n == "live notice")
        ),
        4
    );
    assert_eq!(
        seq_of(
            &log,
            "open call_0",
            |ev| matches!(ev, AgentEvent::ToolStart { id, .. } if id == "call_0")
        ),
        5
    );
    assert_eq!(
        seq_of(
            &log,
            "immediate parked end",
            |ev| matches!(ev, AgentEvent::ToolEnd { result, .. } if result == "parked-free")
        ),
        6
    );
    assert_eq!(
        seq_of(
            &log,
            "held parked end",
            |ev| matches!(ev, AgentEvent::ToolEnd { result, .. } if result == "parked-held")
        ),
        7,
        "the held parked end kept its production stamp, not a release-time one"
    );
    assert_eq!(
        seq_of(
            &log,
            "text during held",
            |ev| matches!(ev, AgentEvent::Text(t) if t == "during held")
        ),
        8
    );
    assert_eq!(
        seq_of(
            &log,
            "later own end",
            |ev| matches!(ev, AgentEvent::ToolEnd { result, .. } if result == "later own end")
        ),
        9
    );
    assert_eq!(
        seq_of(
            &log,
            "outside notice",
            |ev| matches!(ev, AgentEvent::Notice(n) if n == "outside notice")
        ),
        10
    );
    assert_eq!(
        seq_of(
            &log,
            "open call_crash",
            |ev| matches!(ev, AgentEvent::ToolStart { id, .. } if id == "call_crash")
        ),
        11
    );
    assert_eq!(
        seq_of(
            &log,
            "crash end",
            |ev| matches!(ev, AgentEvent::ToolEnd { id, .. } if id == "call_crash")
        ),
        12
    );
    assert_eq!(
        seq_of(
            &log,
            "open call_interrupt",
            |ev| matches!(ev, AgentEvent::ToolStart { id, .. } if id == "call_interrupt")
        ),
        13
    );
    assert_eq!(
        seq_of(
            &log,
            "interrupted end",
            |ev| matches!(ev, AgentEvent::ToolEnd { id, .. } if id == "call_interrupt")
        ),
        14
    );
    assert_eq!(
        seq_of(
            &log,
            "peer relayed",
            |ev| matches!(ev, AgentEvent::PeerRelayed { text, .. } if text == "peer hello")
        ),
        15
    );
    assert_eq!(
        seq_of(
            &log,
            "final text",
            |ev| matches!(ev, AgentEvent::Text(t) if t == "after bookkeeping")
        ),
        16
    );

    let mut seqs: Vec<u64> = log
        .iter()
        .filter_map(|(ev, _)| ev.stamp().map(|s| s.seq))
        .collect();
    seqs.sort_unstable();
    assert_eq!(
        seqs,
        (1..=16).collect::<Vec<_>>(),
        "all canonical events numbered once, no duplicates or gaps"
    );

    // The held events reached the log in settled order, stamped as produced.
    let position = |pred: &dyn Fn(&AgentEvent) -> bool| {
        log.iter()
            .position(|(ev, _)| pred(ev.event()))
            .expect("event is logged")
    };
    assert!(
        position(&|ev| matches!(ev, AgentEvent::Notice(n) if n == "held aside notice"))
            < position(&|ev| matches!(ev, AgentEvent::Text(t) if t == "close thought")),
        "the held notice lands ahead of the event that closed the thought"
    );
    let own_end = position(
        &|ev| matches!(ev, AgentEvent::ToolEnd { result, .. } if result == "later own end"),
    );
    let held_end =
        position(&|ev| matches!(ev, AgentEvent::ToolEnd { result, .. } if result == "parked-held"));
    assert!(
        own_end < held_end,
        "the held parked end is written after the reuse's own end"
    );

    live.with(|v| {
        let e = v.iter().find(|e| e.key == MAIN_KEY).expect("main entry");
        assert!(e.pending_notices.is_empty(), "no aside left held");
        let log = e
            .events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(log.held_parked_ends.is_empty(), "no parked end left held");
    });
}

/// Nothing unstamped reaches the log or a pane: a canonical event always has a
/// stamp, bookkeeping never does, and `timed_events_since` keeps each event's
/// own recording instant.
#[test]
fn the_log_and_pane_carry_a_stamp_exactly_for_canonical_events() {
    let live = AgentRegistry::new();
    live.register(entry(MAIN_KEY));
    let before = std::time::Instant::now();
    live.record(MAIN_KEY, AgentEvent::Steered("go".into()));
    std::thread::sleep(std::time::Duration::from_millis(5));
    live.record(MAIN_KEY, usage_event());
    live.record(MAIN_KEY, AgentEvent::Text("answer".into()));
    live.record_live_notice(MAIN_KEY, "live note");
    live.record_outside_turn(MAIN_KEY, &AgentEvent::Notice("outside note".into()));
    live.record(
        MAIN_KEY,
        AgentEvent::ToolStart {
            id: "call_1".to_string(),
            name: "shell".to_string(),
            args: "{}".to_string(),
        },
    );
    live.record(MAIN_KEY, AgentEvent::TurnDone);
    let after = std::time::Instant::now();

    let (timed, cursor) = live
        .timed_events_since(MAIN_KEY, 0)
        .expect("the agent is registered");
    assert_eq!(cursor, timed.len());
    let instants: Vec<std::time::Instant> = timed.iter().map(|(_, at)| *at).collect();
    assert!(
        instants.iter().all(|at| (before..=after).contains(at)),
        "recorded instants sit inside the test window: {instants:?}"
    );
    assert!(
        instants.windows(2).all(|w| w[0] <= w[1]),
        "recorded instants stay in recording order: {instants:?}"
    );
    assert!(
        instants.last() > instants.first(),
        "each event keeps its own instant: {instants:?}"
    );
    for (ev, _) in &timed {
        assert_eq!(
            ev.is_canonical(),
            ev.stamp().is_some(),
            "canonicality and stamp agree: {ev:?}"
        );
    }

    let mut panes = crate::PaneSet::new();
    panes.sync(&live);
    let seqs: Vec<Option<u64>> = panes.main().transcript().iter().map(|e| e.seq).collect();
    assert_eq!(
        seqs,
        [Some(1), Some(2), Some(3), Some(4), Some(5)],
        "the pane folds only stamped canonical events, numbered from their stamps: {:?}",
        panes.main().transcript()
    );
}

/// A headless run drives its own `Agent` through `Agent::run`, with its
/// `register_headless_main` entry sharing the agent's `stamp_source()`. Turn
/// events and an out-of-band `record` interleaved with them take one strictly
/// increasing sequence with no gaps or duplicates.
#[tokio::test]
async fn headless_run_and_out_of_band_record_share_one_sequence() {
    let server = MockServer::start_with_body_hook(
        vec![MockResp::Sse(vec![
            text_chunk("c1", "first "),
            text_chunk("c1", "reply"),
            stop_chunk("c1"),
            "[DONE]".to_string(),
        ])],
        |_, _| {},
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    let live = AgentRegistry::new();
    let mailbox = Mailbox::new();
    live.register_headless_main(
        Arc::clone(&mailbox),
        "m".to_string(),
        None,
        server.base_url(),
        hrdr_tools::SandboxMode::None,
        agent.stamp_source(),
    );
    assert_eq!(
        mailbox.send(Envelope::user(Steer::plain("hello"))),
        SendStatus::Accepted
    );

    let recorded_notice = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let live = live.clone();
        let recorded_notice = Arc::clone(&recorded_notice);
        agent
            .run(mailbox, move |ev: crate::StampedEvent| {
                live.record(MAIN_KEY, &ev);
                // An out-of-band record on the same key, between this turn
                // event and the next one.
                if !recorded_notice.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    live.record(MAIN_KEY, AgentEvent::Notice("out of band".into()));
                }
            })
            .await
            .unwrap();
    }
    assert!(
        recorded_notice.load(std::sync::atomic::Ordering::SeqCst),
        "the turn emitted at least one event"
    );

    let log = log_of(&live, MAIN_KEY);
    let mut notice_position = None;
    let mut seqs = Vec::new();
    for (index, (ev, _)) in log.iter().enumerate() {
        assert_eq!(
            ev.is_canonical(),
            ev.stamp().is_some(),
            "logged event carries a stamp exactly when canonical: {ev:?}"
        );
        if matches!(ev.event(), AgentEvent::Notice(n) if n == "out of band") {
            notice_position = Some(index);
        }
        if let Some(stamp) = ev.stamp() {
            seqs.push(stamp.seq);
        }
    }
    let notice_position = notice_position.expect("the out-of-band record is logged");
    assert!(
        notice_position > 0 && notice_position + 1 < log.len(),
        "the out-of-band record lands between turn events: {notice_position} of {}",
        log.len()
    );
    assert!(
        seqs.windows(2).all(|w| w[0] < w[1]),
        "sequence strictly increases in log order: {seqs:?}"
    );
    assert_eq!(
        seqs,
        (1..=seqs.len() as u64).collect::<Vec<_>>(),
        "every sequence appears once, with no gaps or duplicates"
    );
}
