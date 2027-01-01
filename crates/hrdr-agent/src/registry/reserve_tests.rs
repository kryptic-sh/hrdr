//! Registry reservation: one entries lock enqueues the message and opens the
//! turn, so concurrent submits reserve exactly one turn.

use std::sync::{
    Arc,
    Barrier,
};

use super::*;
use crate::messaging::SendStatus;
use crate::registry::tests::entry;
use crate::seam::{
    MAX_INBOX_BYTES,
    MAX_INBOX_MESSAGES,
};
use crate::{
    Envelope,
    InputRefused,
    QueuedCommand,
    Steer,
};

fn idle_main() -> AgentRegistry {
    let live = AgentRegistry::new();
    let mut main = entry(MAIN_KEY);
    main.running = false;
    live.register(main);
    live
}

fn waiting(live: &AgentRegistry) -> Vec<String> {
    live.with(|v| {
        v[0].mailbox
            .waiting()
            .into_iter()
            .map(|e| e.body.sent)
            .collect()
    })
}

#[test]
fn a_submit_reserves_one_turn_then_queues_behind_it() {
    let live = idle_main();
    let first = live.submit_and_reserve(MAIN_KEY, Envelope::system("first"));
    let Ok(SubmitReservation::Reserved { generation }) = first else {
        panic!("first submit reserves the turn: {first:?}");
    };
    assert_eq!(
        live.turn_generation(MAIN_KEY),
        generation,
        "the reservation owns the agent's current generation"
    );
    assert!(live.is_running(MAIN_KEY));
    assert!(
        live.turn(MAIN_KEY).is_some_and(|t| t.started.is_some()),
        "the reserved turn starts the agent's clock"
    );
    assert_eq!(
        live.submit_and_reserve(MAIN_KEY, Envelope::system("second")),
        Ok(SubmitReservation::Queued),
    );
    assert_eq!(
        live.submit_and_reserve(MAIN_KEY, Envelope::system("third")),
        Ok(SubmitReservation::Queued),
    );
    assert_eq!(
        waiting(&live),
        vec!["first", "second", "third"],
        "queued in submission order"
    );
}

#[test]
fn a_submit_while_compacting_or_behind_a_command_queues_without_opening_a_turn() {
    let live = idle_main();
    live.update(MAIN_KEY, |e| e.compacting = true);
    assert_eq!(
        live.submit_and_reserve(MAIN_KEY, Envelope::system("during compaction")),
        Ok(SubmitReservation::Queued),
    );
    assert!(
        !live.is_running(MAIN_KEY),
        "compaction keeps the agent idle"
    );

    live.update(MAIN_KEY, |e| e.compacting = false);
    live.input_queue(MAIN_KEY)
        .queue_command(QueuedCommand::Compact {
            agent: crate::AgentRef::Main,
            instructions: None,
        })
        .unwrap();
    assert_eq!(
        live.submit_and_reserve(MAIN_KEY, Envelope::system("behind command")),
        Ok(SubmitReservation::Queued),
    );
    assert!(
        !live.is_running(MAIN_KEY),
        "a held command runs before the turn"
    );
    assert_eq!(live.turn_generation(MAIN_KEY), 0, "no turn opened");
    assert_eq!(waiting(&live), vec!["during compaction", "behind command"]);
}

#[test]
fn concurrent_submits_reserve_exactly_one_turn_and_keep_every_envelope() {
    const THREADS: usize = 8;
    let live = idle_main();
    let barrier = Arc::new(Barrier::new(THREADS));
    let workers: Vec<_> = (0..THREADS)
        .map(|i| {
            let live = live.clone();
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                live.submit_and_reserve(MAIN_KEY, Envelope::system(format!("message {i}")))
            })
        })
        .collect();
    let outcomes: Vec<_> = workers
        .into_iter()
        .map(|h| h.join().expect("thread finished"))
        .collect();

    let reserved: Vec<_> = outcomes
        .iter()
        .filter_map(|r| match r {
            Ok(SubmitReservation::Reserved { generation }) => Some(*generation),
            _ => None,
        })
        .collect();
    assert_eq!(
        reserved,
        vec![live.turn_generation(MAIN_KEY)],
        "exactly one caller reserves the turn: {outcomes:?}"
    );
    assert!(reserved[0] > 0, "the reserved generation is non-zero");
    assert_eq!(
        outcomes
            .iter()
            .filter(|r| matches!(r, Ok(SubmitReservation::Queued)))
            .count(),
        THREADS - 1,
    );

    let mut bodies = waiting(&live);
    assert_eq!(
        bodies.len(),
        THREADS,
        "every envelope is preserved: {bodies:?}"
    );
    bodies.sort();
    let mut expected: Vec<String> = (0..THREADS).map(|i| format!("message {i}")).collect();
    expected.sort();
    assert_eq!(bodies, expected);
}

#[test]
fn submit_refuses_oversize_unknown_and_full_without_mutating_state() {
    let live = idle_main();
    let oversize = Envelope::user(Steer::plain("x".repeat(MAX_INBOX_BYTES)));
    let bytes = oversize.len_bytes();
    assert_eq!(
        live.submit_and_reserve(MAIN_KEY, oversize),
        Err(InputRefused::TooLarge { bytes }),
    );
    assert!(waiting(&live).is_empty(), "nothing was queued");
    assert!(!live.is_running(MAIN_KEY));
    assert_eq!(live.turn_generation(MAIN_KEY), 0);

    assert_eq!(
        live.submit_and_reserve(99, Envelope::system("nobody home")),
        Err(InputRefused::Unavailable),
    );
    assert!(waiting(&live).is_empty());
    assert!(!live.is_running(MAIN_KEY));

    for i in 0..MAX_INBOX_MESSAGES {
        assert_eq!(
            live.enqueue(MAIN_KEY, Envelope::system(format!("fill {i}"))),
            SendStatus::Accepted
        );
    }
    assert_eq!(
        live.submit_and_reserve(MAIN_KEY, Envelope::system("one too many")),
        Err(InputRefused::QueueFull),
    );
    assert!(!live.is_running(MAIN_KEY), "a full mailbox opens no turn");
    assert_eq!(
        live.with(|v| v[0].mailbox.len()),
        MAX_INBOX_MESSAGES,
        "the refused envelope is not in the mailbox"
    );
}
