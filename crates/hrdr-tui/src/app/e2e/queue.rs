//! Messages sent while a turn runs: queueing, recall, interrupting and the
//! Ctrl+Enter flush.

use super::*;

/// Nothing in the scrollback paints outside a block: every non-empty row starts
/// with the block's one-column left padding. The only bare rows are the blank
/// separators between blocks.
///
/// A message submitted while a turn runs is never injected mid-stream. When the
/// model ends the turn by answering — no tool call to ride in on — the message
/// waits and is sent as a turn of its own.
///
/// Regression: the text was pushed straight into the transcript at submit time
/// and the agent continued the finished turn to deliver it.
#[tokio::test]
async fn a_mid_turn_submit_waits_when_the_model_just_answers() {
    let mut h = Harness::new(vec![MockReply::Text("first reply".into())]).await;

    // A turn is in flight.
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.type_str("second question");
    h.press(KeyCode::Enter);

    assert_eq!(
        h.app.pending(),
        ["second question"],
        "the message is queued"
    );
    assert!(
        !h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::User(t) if t == "second question")),
        "and not yet in the conversation"
    );
    assert!(h.app.running(), "the running turn was not disturbed");
    assert_eq!(h.app.editor.content(), "", "the draft was taken");

    // The turn ends: the queued message becomes a turn of its own.
    h.finish_turn();
    assert!(
        h.app.running(),
        "a fresh turn was spawned for the queued message"
    );
    // Its opener is drained and shown by `run` — via the folded `Steered` event,
    // not a push at submit time — so pump the relaunched turn to completion.
    h.pump().await;
    assert!(h.app.pending().is_empty(), "the queue drained");
    assert!(
        h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::User(t) if t == "second question")),
        "the queued message was sent after the turn"
    );
}

/// The steering path: a message queued while the model is working rides in with
/// the next round's tool results, so the model reads its tool output and the
/// correction together and can change course. It enters the transcript at
/// delivery — not at submit — so display order matches the model's view.
#[tokio::test]
async fn a_queued_message_rides_in_with_the_tool_results() {
    use hrdr_agent::AgentEvent;

    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);

    // Submitted while the model works.
    h.type_str("actually, use ripgrep");
    h.press(KeyCode::Enter);
    let user_entries = |h: &Harness| -> Vec<String> {
        h.app
            .transcript()
            .iter()
            .filter_map(|e| match &e.kind {
                EntryKind::User(t) => Some(t.clone()),
                _ => None,
            })
            .collect()
    };
    assert!(
        user_entries(&h).is_empty(),
        "not in the conversation until the model sees it"
    );
    // It is handed to the running turn, which drains it before its next request.
    assert_eq!(h.app.steering_len_for_test(), 1);
    assert_eq!(h.app.pending().len(), 1, "and shown as pending meanwhile");

    // `Agent::run` drains it after the round's tool results and says so — the queue
    // is the agent's, so taking it off is part of what the agent does, not something
    // the frontend does in parallel.
    let taken = h
        .app
        .registry
        .take_pending(hrdr_agent::MAIN_KEY)
        .expect("the agent takes it off its own queue");
    h.inject(AgentEvent::Steered(taken.body.display));
    assert_eq!(
        user_entries(&h),
        ["actually, use ripgrep"],
        "displayed at delivery"
    );
    assert!(h.app.pending().is_empty(), "no longer pending");

    // The turn continues; nothing is re-sent when it ends.
    h.finish_turn();
    assert_eq!(user_entries(&h), ["actually, use ripgrep"], "sent once");
    assert!(!h.app.running(), "no follow-up turn was spawned");
}

/// Esc cancels the turn in flight and hands anything queued behind it back to
/// the composer — neither sent nor lost.
#[tokio::test]
async fn cancelling_returns_pending_steering_to_the_composer() {
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.type_str("never mind");
    h.press(KeyCode::Enter);
    assert_eq!(h.app.steering_len_for_test(), 1);

    h.app.cancel_turn();
    // Off the queue...
    assert!(h.app.pending().is_empty(), "nothing is left queued to fire");
    assert_eq!(h.app.steering_len_for_test(), 0, "the agent's copy too");
    // ...and in front of the user, where they can edit, resend or clear it.
    assert_eq!(h.app.editor.content(), "never mind");
    // Cancel means stop: it must not have started anything.
    assert!(!h.app.running(), "cancel does not launch the next turn");
}

/// Esc interrupts only on a second *consecutive* press: the first arms, and any
/// other key in between disarms — a stray Esc must not kill a long turn.
#[tokio::test]
async fn esc_takes_two_presses_to_interrupt_a_turn() {
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);

    h.press(KeyCode::Esc);
    assert!(h.app.cancel_armed, "the first press only arms");
    assert!(h.app.running(), "the turn is untouched");

    h.type_str("x");
    assert!(!h.app.cancel_armed, "any other key disarms");
    h.press(KeyCode::Esc);
    assert!(
        h.app.running(),
        "so the next Esc arms again, it doesn't cancel"
    );
    h.press(KeyCode::Esc);
    assert!(!h.app.running(), "two consecutive presses interrupt");
}

/// Whatever the user is part-way through typing is newer than what was queued,
/// so it stays last — and the restore must not clobber it.
#[tokio::test]
async fn a_restored_steer_lands_above_what_is_being_typed() {
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.type_str("queued thought");
    h.press(KeyCode::Enter);
    h.type_str("half-typed");

    h.app.cancel_turn();
    assert_eq!(h.app.editor.content(), "queued thought\nhalf-typed");
}

#[tokio::test]
async fn provenance_queue_recall_skips_peers_and_preserves_their_order() {
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    let first = queued_peer("first peer");
    let second = queued_peer("second peer");
    h.app
        .mailbox
        .send(hrdr_agent::Envelope::user(hrdr_agent::Steer::plain(
            "older human",
        )));
    h.app.mailbox.send(first.clone());
    h.app
        .mailbox
        .send(hrdr_agent::Envelope::user(hrdr_agent::Steer::new(
            "expanded human",
            "newer human",
        )));
    h.app.mailbox.send(second.clone());
    h.press(KeyCode::Up);
    assert_eq!(h.app.editor.content(), "newer human");
    h.app.editor.set_content("");
    h.press(KeyCode::Up);
    assert_eq!(h.app.editor.content(), "older human");
    h.app.editor.set_content("");
    assert!(
        !h.app.take_queued_into_input(),
        "peer-only queues cannot be recalled"
    );
    assert_eq!(h.app.editor.content(), "");
    for expected in [first, second] {
        let actual = h.app.registry.take_pending(hrdr_agent::MAIN_KEY).unwrap();
        assert_eq!(actual, expected);
    }
    assert!(h.app.pending().is_empty());
}

/// Cancel returns only the user's queued messages to the composer: peer
/// messages and tool reports stay queued for the next turn instead of being
/// discarded or turned into a draft.
#[tokio::test]
async fn cancelling_restores_humans_and_keeps_peer_and_tool_messages_queued() {
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    {
        h.app.mailbox.send(queued_peer("peer\u{1b}[2J"));
        h.app
            .mailbox
            .send(hrdr_agent::Envelope::user(hrdr_agent::Steer::new(
                "expanded",
                "human draft",
            )));
        h.app.mailbox.send(queued_peer("another peer"));
        h.app.mailbox.send(hrdr_agent::Envelope {
            from: hrdr_agent::Origin::Tool(7),
            body: hrdr_agent::Steer::plain("tool report"),
            content_type: None,
            peer_attachments: Vec::new(),
        });
        h.app
            .mailbox
            .send(hrdr_agent::Envelope::system("harness note"));
    }
    h.app.editor.set_content("typing");
    h.app.cancel_turn();
    assert_eq!(
        h.app.editor.content(),
        "human draft\ntyping",
        "only the user's message returns to the composer"
    );

    let pending = h.app.registry.pending_messages(hrdr_agent::MAIN_KEY);
    assert_eq!(
        pending.len(),
        4,
        "two peers, the tool report and the harness note all stay queued"
    );
    assert!(pending[0].origin.is_peer());
    assert!(pending[0].is_special() && !pending[0].from_user());
    assert!(pending[0].text.contains("peer"));
    assert!(pending[1].origin.is_peer());
    assert_eq!(pending[2].origin, hrdr_agent::Origin::Tool(7));
    assert_eq!(pending[2].text, "tool report");
    assert_eq!(pending[3].origin, hrdr_agent::Origin::System);
    assert_eq!(pending[3].text, "harness note");
    assert!(pending[3].is_special());
    assert_eq!(
        h.app.pending(),
        pending
            .iter()
            .map(|message| message.text.clone())
            .collect::<Vec<_>>(),
        "the component's pending list shows the kept specials"
    );
    assert_eq!(h.app.registry.pending_peers(hrdr_agent::MAIN_KEY), 2);
    assert_eq!(h.app.registry.pending_humans(hrdr_agent::MAIN_KEY), 0);
    assert!(
        !h.app.transcript().iter().any(|entry| matches!(
            &entry.kind,
            EntryKind::System(text) if text.contains("Discarded")
        )),
        "no peer is reported discarded on cancellation"
    );
}

/// Specials kept through a cancel are what the next turn drains first: the
/// user's new message joins behind them and the model receives all of them.
#[tokio::test]
async fn kept_specials_are_delivered_when_the_next_turn_starts() {
    let mut h = Harness::new(vec![MockReply::Text("ok".into())]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.app.mailbox.send(queued_peer("kept peer"));
    h.app.mailbox.send(hrdr_agent::Envelope {
        from: hrdr_agent::Origin::Tool(7),
        body: hrdr_agent::Steer::plain("kept tool report"),
        content_type: None,
        peer_attachments: Vec::new(),
    });
    h.type_str("draft");
    h.press(KeyCode::Enter);
    h.app.cancel_turn();
    h.app.reap_cancelled_turn().await;
    assert_eq!(h.app.editor.content(), "draft");
    assert_eq!(h.app.registry.pending_peers(hrdr_agent::MAIN_KEY), 1);
    assert_eq!(h.app.pending().len(), 2);

    h.app.editor.set_content("");
    h.submit("next question").await;
    assert!(
        h.app.pending().is_empty(),
        "the kept specials and the new message were drained: {:?}",
        h.app.pending()
    );
    let bodies = h._mock.bodies();
    let body = bodies.last().expect("the model was called");
    let peer_at = body
        .find("kept peer")
        .expect("the kept peer reached the model");
    let tool_at = body
        .find("kept tool report")
        .expect("the kept tool report reached the model");
    let user_at = body
        .find("next question")
        .expect("the new message reached the model");
    assert!(
        peer_at < tool_at && tool_at < user_at,
        "the kept specials arrive ahead of the new message: {body}"
    );
    assert_eq!(user_entries(&h), ["next question"]);
}

/// `/clear` replaces the conversation and drains the mailbox with it, so an
/// accepted peer message is discarded — and said so. That holds on an idle
/// session and over a running turn, whose cancel path reports into a transcript
/// the reset wipes.
#[tokio::test]
async fn clear_reports_the_peer_messages_it_discards() {
    for running in [false, true] {
        let mut h = Harness::new(vec![]).await;
        if running {
            h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
        }
        {
            h.app.mailbox.send(queued_peer("first"));
            h.app.mailbox.send(queued_peer("second"));
        }
        h.app.clear_all();
        assert!(
            h.app.mailbox.is_empty(),
            "running={running}: the reset takes every queued message"
        );
        let reported = h
            .app
            .toasts
            .history()
            .any(|toast| toast.body.contains("Discarded 2 queued peer message"));
        assert!(
            reported,
            "running={running}: a peer discard must be visible after the reset"
        );
    }
}

/// Up on an empty box takes a queued message back for editing — and TAKES it,
/// rather than copying it.
#[tokio::test]
async fn up_on_an_empty_box_takes_back_the_queued_message() {
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.type_str("half a thought");
    h.press(KeyCode::Enter);
    assert_eq!(h.app.pending(), ["half a thought"], "queued while running");
    assert_eq!(h.app.editor.content(), "", "and the box was cleared");

    h.press(KeyCode::Up);
    assert_eq!(
        h.app.editor.content(),
        "half a thought",
        "Up brings the queued message back to be edited"
    );
    assert!(
        h.app.pending().is_empty(),
        "and takes it OFF the queue — a copy would be delivered as well as the edit"
    );
}

/// The whole point of taking it off the queue: the edited message is sent once.
///
/// If Up merely copied the text, the queue would still drain the original and the
/// user would see their message twice — once as they first wrote it, once as they
/// meant it.
#[tokio::test]
async fn an_edited_message_is_queued_once_not_twice() {
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.type_str("use the blue one");
    h.press(KeyCode::Enter);

    // Take it back, change it, send it again — still mid-turn, so it re-queues.
    h.press(KeyCode::Up);
    h.app.editor.set_content("use the red one");
    h.press(KeyCode::Enter);

    assert_eq!(
        h.app.pending(),
        ["use the red one"],
        "one message on the queue, and it is the edited one"
    );
}

/// The mailbox is bounded, so a burst past it is refused — visibly, and with no
/// session state left behind. The text goes back into the composer and the pane
/// says why; a message dropped in silence would read back as one that was sent.
///
/// The agent is idle, so this is `send_main`'s turn-opening path: the
/// reservation must come *after* the send, or a refusal would leave a minted id,
/// a turn marked in progress, and a saved mirror naming a message nobody got.
#[tokio::test]
async fn a_message_past_the_mailbox_bound_is_refused_visibly() {
    let mut h = Harness::new(vec![]).await;
    // Peers fill the queue without merging: a burst of human messages is one
    // queued turn, so it could never reach the bound.
    for i in 0..hrdr_agent::seam::MAX_INBOX_MESSAGES {
        assert_eq!(
            h.app.mailbox.send(queued_peer(&format!("peer {i}"))),
            hrdr_agent::messaging::SendStatus::Accepted
        );
    }
    assert!(
        !h.app.running(),
        "the agent is idle, so submitting opens a turn through `send_main`"
    );
    assert!(h.app.state().id.is_none(), "no session has been minted yet");

    h.type_str("one too many");
    h.press(KeyCode::Enter);

    assert_eq!(
        h.app.editor.content(),
        "one too many",
        "the refused message is back where it was typed"
    );
    assert_eq!(
        h.app.mailbox.len(),
        hrdr_agent::seam::MAX_INBOX_MESSAGES,
        "and nothing was queued past the bound"
    );
    assert!(
        h.app.state().id.is_none(),
        "a refused opener must not mint a session id"
    );
    assert!(
        !h.app.state().turn_in_progress,
        "nor leave a turn marked in progress"
    );
}

/// A refused message goes back **whole**: the image the composer held returns
/// with the text, and nothing is added to the transcript claiming the model was
/// shown bytes it never received.
#[tokio::test]
async fn a_refused_message_returns_its_attachment_and_is_not_announced() {
    let mut h = Harness::new(vec![]).await;
    let m = mock_clipboard(hjkl_clipboard::Capabilities::all());
    m.preset_available(
        hjkl_clipboard::Selection::Clipboard,
        Ok(vec![hjkl_clipboard::MimeType::Png]),
    );
    m.preset_get(
        hjkl_clipboard::Selection::Clipboard,
        hjkl_clipboard::MimeType::Png,
        Ok(png_bytes(64)),
    );
    h.app.clipboard = Some(hjkl_clipboard::Clipboard::with_backend(Box::new(m)));

    // A full mailbox: the idle submit's opener cannot be taken.
    for i in 0..hrdr_agent::seam::MAX_INBOX_MESSAGES {
        assert_eq!(
            h.app.mailbox.send(queued_peer(&format!("peer {i}"))),
            hrdr_agent::messaging::SendStatus::Accepted
        );
    }

    h.type_str("look at this");
    h.ctrl(']'); // paste an image onto the composer
    assert_eq!(h.app.pending_attachments.len(), 1, "the composer holds it");
    h.press(KeyCode::Enter);

    assert_eq!(h.app.editor.content(), "look at this", "the text came back");
    assert_eq!(
        h.app.pending_attachments.len(),
        1,
        "and the image came back with it"
    );
    assert_eq!(h.app.pending_attachments[0].filename(), "pasted-1.png");
    assert!(
        !h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::Notice(t) if t.starts_with("attached "))),
        "a refused message must not claim the model was shown it"
    );
}

/// A message over the queue's whole budget is refused as too large, not as a
/// full queue: no drain can make room for it, so the pane says to shorten or
/// split it instead of promising a retry that cannot work.
#[tokio::test]
async fn an_oversize_main_message_is_too_large_not_a_full_queue() {
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    let huge = "x".repeat(hrdr_agent::seam::MAX_INBOX_BYTES);
    h.app.editor.set_content(&huge);
    h.press(KeyCode::Enter);

    assert_eq!(
        h.app.editor.content(),
        huge.as_str(),
        "the message is back where it was typed"
    );
    let toast = h.app.toasts.last_body().unwrap_or_default();
    assert!(
        toast.contains("against the agent's") && toast.contains("shorten it or split"),
        "the pane says what the message costs and what to do about it: {toast}"
    );
    assert!(
        !toast.contains("queue is full"),
        "an empty queue is not the reason: {toast}"
    );
    assert!(h.app.mailbox.is_empty(), "nothing was queued");
}

/// With nothing queued, Up on an empty box is history, exactly as before.
#[tokio::test]
async fn up_on_an_empty_box_with_nothing_queued_still_recalls_history() {
    let mut h = Harness::new(vec![MockReply::Text("answer".to_string())]).await;
    h.submit("an older message").await;
    assert!(h.app.pending().is_empty(), "nothing is queued");

    h.press(KeyCode::Up);
    assert_eq!(
        h.app.editor.content(),
        "an older message",
        "history still answers Up when the queue is empty"
    );
}

/// A half-typed draft in the box is not an invitation to raid the queue: Up with
/// text in it browses history, and what is queued stays queued.
#[tokio::test]
async fn up_with_a_draft_in_the_box_leaves_the_queue_alone() {
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.type_str("queued thought");
    h.press(KeyCode::Enter);
    h.type_str("half-typed");

    h.press(KeyCode::Up);
    assert_eq!(
        h.app.pending(),
        ["queued thought"],
        "the queue is untouched while the box holds a draft"
    );
}

/// Several mid-turn submits queue up and are merged into a single message —
/// each line the user types while waiting is one thought, not separate turns.
#[tokio::test]
async fn queued_messages_merge_and_come_back_together() {
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    for msg in ["one", "two"] {
        h.type_str(msg);
        h.press(KeyCode::Enter);
    }
    // Merged at enqueue time, so only one entry in the queue.
    assert_eq!(h.app.pending(), ["one\ntwo"]);

    // The turn ends: a fresh turn is spawned to drain the queue.
    h.finish_turn();
    assert!(
        h.app.running(),
        "a fresh turn was spawned to drain the queue"
    );

    // Cancelling hands the merged message back, both lines intact.
    h.app.cancel_turn();
    assert!(h.app.pending().is_empty(), "nothing left on the queue");
    assert_eq!(h.app.editor.content(), "one\ntwo");
}

/// Ctrl+Enter delivers the whole queue at once, in a turn that starts
/// immediately: the composer goes in as a steer, the turn in flight is
/// interrupted, and everything queued reaches the model in the next request —
/// none of it lost between the abort and the relaunch. The detachable `shell`
/// call is parked rather than waited for, so the flush is immediate.
#[tokio::test]
async fn ctrl_enter_flushes_every_queued_message_into_a_turn_started_at_once() {
    if no_user_shell() {
        return;
    }
    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "shell".to_string(),
            args: r#"{"command":"sleep 2; touch parked-marker; echo parked-output"}"#.to_string(),
        },
        MockReply::Text("after the flush".to_string()),
    ])
    .await;
    let marker = h._tmp.path().join("parked-marker");

    // Start the turn, but do NOT pump to idle — the tool runs for 1s.
    h.type_str("run the sleep");
    h.press(KeyCode::Enter);
    h.await_tool_start("shell").await;
    // Let the child actually spawn before interrupting.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    // Two messages typed while the model works: both queue (adjacent human
    // steers merge), and the flush sends them together.
    h.type_str("first queued");
    h.press(KeyCode::Enter);
    h.type_str("second queued");
    h.press(KeyCode::Enter);
    assert_eq!(
        h.app.steering_len_for_test(),
        1,
        "both lines are one queued message"
    );

    h.ctrl_enter().await;

    // The turn starts now: the detachable call is parked, not waited for.
    assert!(h.app.running(), "the flush launched its turn immediately");
    let parked = h
        .app
        .background_tasks
        .lock()
        .unwrap()
        .iter()
        .find(|t| t.kind == hrdr_tools::BackgroundKind::Tool)
        .cloned()
        .expect("the shell call was parked");
    assert!(
        !parked.done,
        "a detachable call is not waited for: {parked:?}"
    );
    assert!(
        !marker.exists(),
        "its command is still running, as a parked call should be"
    );

    // The relaunched turn answers and ends.
    h.pump().await;
    assert_eq!(
        h.app.steering_len_for_test(),
        0,
        "the queue was handed to the new turn"
    );

    // Both messages reached the model, in the request that started that turn.
    let bodies = h._mock.bodies();
    assert!(
        bodies.len() >= 2,
        "one request per turn: {} bodies",
        bodies.len()
    );
    assert!(
        bodies[1].contains("first queued") && bodies[1].contains("second queued"),
        "both queued messages were sent: {}",
        bodies[1]
    );
    assert!(
        h.app.transcript().iter().any(|e| matches!(
            &e.kind,
            EntryKind::User(t) if t.contains("first queued") && t.contains("second queued")
        )),
        "and both are shown as delivered"
    );
    assert!(
        h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::Assistant(t) if t.contains("after the flush"))),
        "the flushed turn ran to its reply"
    );

    // The parked call finishes on its own schedule: wait for its entry rather
    // than sleeping a fixed time.
    let entry = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            let settled = h
                .app
                .background_tasks
                .lock()
                .unwrap()
                .iter()
                .find(|t| t.kind == hrdr_tools::BackgroundKind::Tool && t.done)
                .cloned();
            if let Some(entry) = settled {
                break entry;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the parked call finished within 20s");

    assert!(
        marker.exists(),
        "the parked shell command ran to completion: {} is missing",
        marker.display()
    );
    assert!(
        !entry.cancelled,
        "nobody cancelled the parked call: {entry:?}"
    );
    assert_eq!(
        entry.tool_id.as_deref(),
        Some("call_0"),
        "the entry carries the call id the repair matches on"
    );
    assert!(
        entry.label.starts_with("shell: ") && entry.label.contains("sleep 2"),
        "labelled like the call it came from: {}",
        entry.label
    );
    let result = entry.result.as_deref().unwrap_or_default();
    assert!(
        result.contains("parked-output"),
        "the call's own output is the entry's result: {result}"
    );
}

/// The block of the call a flush's turn left running, read off the main
/// transcript: `(done, ok, result)`.
fn tool_block(h: &Harness, call_id: &str) -> (bool, bool, String) {
    h.app
        .transcript()
        .iter()
        .find_map(|e| match &e.kind {
            EntryKind::Tool {
                id,
                done,
                ok,
                result,
                ..
            } if id == call_id => Some((*done, *ok, result.clone())),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no tool block `{call_id}`"))
}

/// Bring the panes up to date — what every frame does — until the block of
/// `call_id` is settled, and return it as [`tool_block`] reads it.
async fn await_tool_block_settled(h: &mut Harness, call_id: &str) -> (bool, bool, String) {
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            h.app.sync_panes();
            let block = tool_block(h, call_id);
            if block.0 {
                break block;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the parked call's block settled within 20s")
}

/// A flush parks the running `shell` call rather than stopping it, and its
/// block says so: it stays running, not failed, while the call works in the
/// background, and it settles with what the call printed once it exits. That
/// result is in the session's jsonl, so a resume shows it too.
#[tokio::test]
async fn a_parked_call_keeps_its_block_running_and_settles_it_with_its_result() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "shell".to_string(),
            args: r#"{"command":"sleep 3; echo parked-output"}"#.to_string(),
        },
        MockReply::Text("after the flush".to_string()),
    ])
    .await;

    h.type_str("run the sleep");
    h.press(KeyCode::Enter);
    h.await_tool_start("shell").await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    h.type_str("queued");
    h.ctrl_enter().await;

    let (done, _, result) = tool_block(&h, "call_0");
    assert!(
        !done,
        "the parked call is still running, so its block is too: {result:?}"
    );

    h.pump().await;
    let (_, ok, result) = await_tool_block_settled(&mut h, "call_0").await;
    assert!(ok, "the command succeeded: {result}");
    assert!(
        result.contains("parked-output"),
        "the block carries what the call printed: {result}"
    );

    h.app.autosave();
    h.save_drain().await;
    let id = h.app.state().id.clone().expect("the session was saved");
    let loaded =
        hrdr_app::Session::load(&h.app.current_cwd(), &id, true).expect("session file written");
    assert!(
        loaded.state.transcript.iter().any(|e| matches!(
            &e.kind,
            EntryKind::Tool { id, done: true, ok: true, result, .. }
                if id == "call_0" && result.contains("parked-output")
        )),
        "the jsonl holds the parked call's end: {:?}",
        loaded.state.transcript
    );
}

/// A parked call cancelled while it runs (`task_cancel`, the background panel)
/// settles its block as failed, saying so, rather than leaving it running.
#[tokio::test]
async fn a_cancelled_parked_call_settles_its_block_as_cancelled() {
    if no_user_shell() {
        return;
    }
    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "shell".to_string(),
            args: r#"{"command":"sleep 30"}"#.to_string(),
        },
        MockReply::Text("after the flush".to_string()),
    ])
    .await;

    h.type_str("run the sleep");
    h.press(KeyCode::Enter);
    h.await_tool_start("shell").await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    h.type_str("queued");
    h.ctrl_enter().await;
    h.pump().await;

    let id = h
        .app
        .background_tasks
        .lock()
        .unwrap()
        .iter()
        .find(|t| t.kind == hrdr_tools::BackgroundKind::Tool)
        .map(|t| t.id)
        .expect("the shell call was parked");
    hrdr_tools::cancel_background_task(&h.app.background_tasks, id, std::time::SystemTime::now())
        .expect("the parked entry is there to cancel");

    let (_, ok, result) = await_tool_block_settled(&mut h, "call_0").await;
    assert!(!ok, "a cancelled call did not succeed: {result}");
    assert_eq!(result, format!("[background task #{id} cancelled]"));
}

/// A server that numbers its calls per response gives the flush turn's call
/// the parked call's id. Esc kills that later call: its block settles as
/// failed at once, and the parked call's block — same id — keeps running and
/// settles with its own result.
#[tokio::test]
async fn a_killed_call_reusing_a_parked_call_s_id_settles_only_its_own_block() {
    if no_user_shell() {
        return;
    }
    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "shell".to_string(),
            args: r#"{"command":"sleep 3; echo parked-output"}"#.to_string(),
        },
        MockReply::ToolCall {
            name: "shell".to_string(),
            args: r#"{"command":"sleep 30"}"#.to_string(),
        },
    ])
    .await;

    h.type_str("run the sleep");
    h.press(KeyCode::Enter);
    h.await_tool_start("shell").await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    h.type_str("queued");
    h.ctrl_enter().await;

    let blocks = |h: &Harness| -> Vec<(bool, bool, String)> {
        h.app
            .transcript()
            .iter()
            .filter_map(|e| match &e.kind {
                EntryKind::Tool {
                    id,
                    done,
                    ok,
                    result,
                    ..
                } if id == "call_0" => Some((*done, *ok, result.clone())),
                _ => None,
            })
            .collect()
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while blocks(&h).len() < 2 {
            let msg = h.rx.recv().await.expect("turn channel closed");
            h.app.on_turn_msg(msg);
        }
    })
    .await
    .expect("the flush turn's call started within 10s");

    h.app.cancel_turn();
    let now = blocks(&h);
    assert!(!now[0].0, "the parked call is still running: {now:?}");
    assert!(
        now[1].0 && !now[1].1,
        "the killed call settled as failed: {now:?}"
    );

    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            h.app.sync_panes();
            if blocks(&h)[0].0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the parked call's block settled within 20s");
    let settled = blocks(&h);
    assert!(
        settled[0].1 && settled[0].2.contains("parked-output"),
        "the parked block has its own result: {settled:?}"
    );
    assert!(
        !settled[1].1 && !settled[1].2.contains("parked-output"),
        "the killed block kept its own: {settled:?}"
    );
}

/// A detachable tool that takes its time and then fails — the shape of a web
/// fetch or an MCP call that errors after the flush has parked it.
struct SlowFailingTool;

#[async_trait::async_trait]
impl hrdr_tools::Tool for SlowFailingTool {
    fn name(&self) -> &'static str {
        "slow_failing"
    }
    fn description(&self) -> &'static str {
        "wait, then fail"
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {}})
    }
    fn detachable(&self) -> bool {
        true
    }
    async fn execute(
        &self,
        _args: serde_json::Value,
        _ctx: &hrdr_tools::ToolContext,
    ) -> anyhow::Result<String> {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        anyhow::bail!("the far end refused")
    }
}

/// A parked call that fails settles its block as failed, with its error — the
/// same `ok` the call would have had finishing inside its turn.
#[tokio::test]
async fn a_parked_call_that_fails_settles_its_block_as_failed() {
    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "slow_failing".to_string(),
            args: "{}".to_string(),
        },
        MockReply::Text("after the flush".to_string()),
    ])
    .await;
    assert!(
        h.app
            .agent
            .lock()
            .await
            .register_tool(Arc::new(SlowFailingTool)),
        "the test tool is registered on the main agent"
    );

    h.type_str("run the slow tool");
    h.press(KeyCode::Enter);
    h.await_tool_start("slow_failing").await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    h.type_str("queued");
    h.ctrl_enter().await;
    assert!(
        !tool_block(&h, "call_0").0,
        "the parked call is still running"
    );

    h.pump().await;
    let (_, ok, result) = await_tool_block_settled(&mut h, "call_0").await;
    assert!(!ok, "the call failed, so its block does: {result}");
    assert!(
        result.contains("the far end refused"),
        "the block carries the call's error: {result}"
    );
}

/// A call that cannot detach is **waited out**, not killed: the flush holds the
/// next turn until its tool finishes, so a `write` in flight never overlaps the
/// model's next request. Its entry settles with its result, which that turn is
/// then handed, and the composer text that triggered the flush rides with it.
#[tokio::test]
async fn a_non_detachable_call_is_waited_out_before_the_flush_turn_starts() {
    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "slow_marker".to_string(),
            args: "{}".to_string(),
        },
        MockReply::Text("after the wait".to_string()),
    ])
    .await;
    let marker = h._tmp.path().join("slow-marker");
    assert!(
        h.app
            .agent
            .lock()
            .await
            .register_tool(Arc::new(SlowMarkerTool {
                marker: marker.clone(),
                delay: std::time::Duration::from_secs(1),
            })),
        "the test tool is registered on the main agent"
    );

    h.type_str("run the slow tool");
    h.press(KeyCode::Enter);
    h.await_tool_start("slow_marker").await;
    // Let the tool body actually start before interrupting.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    // The chord submits this and then has to wait for the tool before it can
    // start the turn that carries it.
    h.type_str("flush me");
    h.ctrl_enter().await;

    assert!(
        marker.exists(),
        "the call was waited out, not killed: {} is missing",
        marker.display()
    );
    let waited = h
        .app
        .background_tasks
        .lock()
        .unwrap()
        .iter()
        .find(|t| t.kind == hrdr_tools::BackgroundKind::Tool)
        .cloned()
        .expect("the waited-out call is registered");
    assert_eq!(waited.label, "slow_marker", "a wait-out has a bare label");
    assert!(waited.done, "it finished before the flush launched");
    assert!(
        waited
            .result
            .as_deref()
            .is_some_and(|r| r.contains("wrote the marker")),
        "and its result is kept: {waited:?}"
    );
    let (done, ok, result) = tool_block(&h, "call_0");
    assert!(
        done && ok && result.contains("wrote the marker"),
        "its block settled with what it returned: {result:?}"
    );
    assert!(
        h.app.running(),
        "the flush's turn started once the call finished"
    );

    h.pump().await;

    // Both the queued message and the waited-out call's result reached the
    // model in that turn's request, so neither was lost to the interrupt.
    let bodies = h._mock.bodies();
    assert!(bodies.len() >= 2, "one request per turn: {}", bodies.len());
    assert!(
        bodies[1].contains("flush me"),
        "the composer text was delivered: {}",
        bodies[1]
    );
    assert!(
        bodies[1].contains("wrote the marker"),
        "the waited-out call's result was delivered: {}",
        bodies[1]
    );
}

/// An empty composer and an empty queue is a no-op: there is nothing to
/// deliver, so the running turn is left alone rather than restarted.
#[tokio::test]
async fn ctrl_enter_with_nothing_to_deliver_does_not_interrupt() {
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);

    h.ctrl_enter().await;

    assert!(
        h.app.running(),
        "an empty queue and composer must not interrupt the turn"
    );
    assert_eq!(h.app.steering_len_for_test(), 0);
}

/// While the agent is compacting there is no turn to interrupt and the
/// conversation it is rewriting is not something to launch a turn on top of:
/// the chord is a no-op, and the queue is left exactly as it was.
#[tokio::test]
async fn ctrl_enter_is_a_no_op_while_compacting() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .registry
        .update(hrdr_agent::MAIN_KEY, |e| e.compacting = true);

    h.type_str("still queued");
    h.press(KeyCode::Enter);
    assert_eq!(h.app.steering_len_for_test(), 1, "the message is queued");

    h.ctrl_enter().await;

    assert!(h.app.compacting(), "nothing stopped the compaction");
    assert!(!h.app.running(), "and nothing launched a turn");
    assert_eq!(h.app.steering_len_for_test(), 1, "the queue is untouched");
}

/// The chord is taken before the editor, so vim Insert gets it too — where
/// Enter is a newline and the engine would insert one. With nothing running the
/// chord simply sends, exactly as Enter would.
#[tokio::test]
async fn ctrl_enter_works_from_vim_insert() {
    let mut h = Harness::new(vec![MockReply::Text("got it".to_string())]).await;
    h.app.editor = Box::new(hrdr_editor::VimEngine::with_clipboard(test_clipboard()));
    let key = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
    h.app.on_key(key('i'));
    assert!(h.app.editor.is_insert(), "i entered Insert");
    for c in "vim queued".chars() {
        h.app.on_key(key(c));
    }
    assert_eq!(h.app.editor.content().trim_end(), "vim queued");

    h.ctrl_enter().await;

    assert_eq!(
        h.app.editor.content().trim_end(),
        "",
        "the chord sent the draft; it did not edit it into a newline"
    );
    h.pump().await;
    assert!(
        h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::User(t) if t.trim_end() == "vim queued")),
        "and the message ran as a turn"
    );
}

/// A flush between its abort and its relaunch owns the queue. The idle
/// background-delivery wake must not act on a call that finishes inside that
/// window — a waited-out call lands exactly there — or it would launch a turn of
/// its own and take the messages the flush is holding.
#[tokio::test]
async fn a_background_completion_cannot_steal_the_flush_queue() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .background_tasks
        .lock()
        .unwrap()
        .push(hrdr_tools::BackgroundTask {
            id: 1,
            kind: hrdr_tools::BackgroundKind::Tool,
            label: "slow_marker".to_string(),
            done: true,
            result: Some("wrote it".to_string()),
            ..Default::default()
        });

    h.app.set_flush_in_flight_for_test(true);
    h.app.maybe_deliver_background();
    assert!(
        !h.app.running(),
        "the wake left the queue for the flush's own turn"
    );

    // Once the flush is over the wake does what it always did.
    h.app.set_flush_in_flight_for_test(false);
    h.app.maybe_deliver_background();
    assert!(
        h.app.running(),
        "with nothing holding it back it wakes the model"
    );
}

/// The chord acts on the focused pane: on a live sub-agent's pane the composer
/// goes to *that* agent, and main's turn and queue are untouched. A sub-agent's
/// turn is its delegated run, so it is not interrupted — its own loop drains the
/// queue at its next round.
#[tokio::test]
async fn ctrl_enter_sends_to_the_focused_subagent_and_leaves_main_alone() {
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.type_str("for main");
    h.press(KeyCode::Enter);
    assert_eq!(h.app.pending().len(), 1, "main has a queued message");

    let sub_key = h.app.registry.next_id();
    register_subagent_with_tool(&mut h.app, sub_key, "sub-call", "ok");
    h.app.registry.update(sub_key, |e| {
        e.running = true;
        e.done = false;
    });
    h.app.sync_panes();
    h.app.focus_pane(hrdr_app::PaneId(sub_key));

    h.type_str("for the sub");
    h.ctrl_enter().await;

    assert!(
        h.app
            .registry
            .pending(sub_key)
            .iter()
            .any(|m| m.contains("for the sub")),
        "the focused sub-agent's queue got it"
    );
    assert_eq!(
        h.app.pending().len(),
        1,
        "main's queue is untouched: {:?}",
        h.app.pending()
    );
    assert!(h.app.running(), "and main's turn was not interrupted");
}

#[tokio::test]
async fn request_quit_without_restore_drains_idle_queue_and_preserves_composer() {
    let mut h = Harness::new(vec![]).await;
    install_png_clipboard(&mut h);
    h.app.editor.set_content("keep draft");
    h.ctrl(']');
    assert_eq!(h.app.pending_attachments.len(), 1);

    let status = h.app.registry.enqueue(
        hrdr_agent::MAIN_KEY,
        hrdr_agent::Envelope::user(hrdr_agent::Steer::plain("queued while idle")),
    );
    assert_eq!(status, hrdr_agent::messaging::SendStatus::Accepted);
    assert_eq!(h.app.pending().len(), 1);

    h.app.request_quit_with(false);
    assert!(h.app.should_quit);
    assert!(h.app.pending().is_empty(), "idle queue drained");
    assert_eq!(h.app.editor.content().trim(), "keep draft");
    assert_eq!(h.app.pending_attachments.len(), 1);
}

/// Run a turn on `message` up to the moment where the agent is idle and the TUI has
/// not handled the end of its turn yet. Returns that end.
async fn turn_with_its_end_unhandled(h: &mut Harness, message: &str) -> hrdr_agent::TurnOutcome {
    h.render();
    h.type_str(message);
    h.press(KeyCode::Enter);
    let done = loop {
        match h.rx.recv().await.expect("turn channel closed") {
            TurnMsg::Done(outcome) => break outcome,
            msg => h.app.on_turn_msg(msg),
        }
    };
    // `RunGuard` clears the flag right after the message is sent.
    while h.app.running() {
        tokio::task::yield_now().await;
    }
    done
}

/// The agent is idle a moment before the TUI hears that its turn is over. A
/// message submitted in that moment starts the next turn, which the first turn's
/// late `Done` must not end.
#[tokio::test]
async fn a_late_done_does_not_end_the_turn_that_followed() {
    let mut h = Harness::new(vec![
        MockReply::Text("first answer".to_string()),
        MockReply::Text("second answer".to_string()),
    ])
    .await;
    let done = turn_with_its_end_unhandled(&mut h, "first question").await;
    // A report that lands now waits for `Done` instead of starting a turn.
    push_background_command(&mut h, 7, "shell: make", "built");
    h.app.background_tasks.lock().unwrap()[0].done = true;
    h.app.background_tasks.lock().unwrap()[0].result = Some("built".to_string());
    h.app.maybe_deliver_background();
    assert!(!h.app.running(), "no turn under the old handle");

    h.type_str("second question");
    h.press(KeyCode::Enter);
    // Once it has taken its message, nothing is queued that could start another.
    while !h.app.pending().is_empty() {
        tokio::task::yield_now().await;
    }
    let second = h.app.registry.turn_generation(hrdr_agent::MAIN_KEY);
    h.app.on_turn_msg(TurnMsg::Done(done));
    assert!(h.app.running(), "the second turn still runs");
    assert_eq!(
        h.app.registry.turn_generation(hrdr_agent::MAIN_KEY),
        second,
        "and no third one replaced it"
    );
    assert!(h.app.turn_handle.is_some(), "and can still be cancelled");
    h.pump().await;
    assert_eq!(user_entries(&h), ["first question", "second question"]);
    assert!(h.app.turn_handle.is_none());
}

/// A resume into jail replaces the agent and its registry. The first turn there is
/// not the one whose end comes late, though it is the first of its agent too.
#[tokio::test]
async fn a_late_done_of_a_replaced_agent_does_not_end_the_new_ones_turn() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![MockReply::Text("first answer".to_string())]).await;
    let done = turn_with_its_end_unhandled(&mut h, "first question").await;
    // A stop lets go of the handle.
    h.app.turn_handle = None;
    h.app.force_jail_agent().expect("jailed");

    h.app.launch_turn();
    h.app.on_turn_msg(TurnMsg::Done(done));
    assert!(h.app.running(), "the new agent's turn still runs");
    assert!(h.app.turn_handle.is_some(), "and can still be cancelled");
}

/// The failure belongs to the session it happened in, which is still open.
#[tokio::test]
async fn a_resume_waits_until_the_end_of_the_turn_is_handled() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![MockReply::Text("hi".to_string())]).await;
    let done = turn_with_its_end_unhandled(&mut h, "first question").await;
    let id = h.app.state().id.clone();
    assert!(id.is_some());
    let other = hrdr_app::SessionState {
        messages: vec![hrdr_agent::Message::user("another question")],
        ..Default::default()
    };
    h.app
        .apply_session("other".to_string(), hrdr_app::Session::new(other.clone()));
    assert_eq!(h.app.state().id, id, "refused by the picker's path");
    h.type_str("/resume other");
    h.press(KeyCode::Enter);
    assert_eq!(h.app.state().id, id, "and by the command");
    assert!(
        h.app
            .toasts
            .history()
            .any(|toast| toast.body.contains("before /resume")),
        "which says why"
    );

    h.app.on_turn_msg(TurnMsg::Done(done));
    h.app
        .apply_session("other".to_string(), hrdr_app::Session::new(other));
    assert_eq!(h.app.state().id.as_deref(), Some("other"));
}

/// Started at once, it would take the agent over, and the end of the turn would be
/// taken for that of an earlier one.
#[tokio::test]
async fn a_compact_waits_until_the_end_of_the_turn_is_handled() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![
        MockReply::Text("hi".to_string()),
        MockReply::Text("a summary".to_string()),
    ])
    .await;
    let done = turn_with_its_end_unhandled(&mut h, "first question").await;
    h.type_str("/compact");
    h.press(KeyCode::Enter);
    assert_eq!(h.app.queued_commands(), 1);
    assert_eq!(
        done.generation,
        h.app.registry.turn_generation(hrdr_agent::MAIN_KEY)
    );
    h.app.on_turn_msg(TurnMsg::Done(done));
    assert!(h.app.turn_handle_is_compaction(), "it runs then");
    h.wait_for("the compaction", |msg| {
        matches!(msg, TurnMsg::Compacted { .. })
    })
    .await;
}

/// The background commands the session has registered, oldest first.
fn background_commands(h: &Harness) -> Vec<String> {
    h.app
        .background_tasks
        .lock()
        .unwrap()
        .iter()
        .filter(|t| t.kind == hrdr_tools::BackgroundKind::Command)
        .map(|t| t.label.clone())
        .collect()
}

/// A `!command` typed while a turn runs is not run detached at once: it takes
/// its place on the input queue behind the turn, and runs when the queue
/// reaches it as the turn ends.
#[tokio::test]
async fn a_bang_command_typed_during_a_turn_waits_on_the_input_queue() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.type_str("!echo queued-escape");
    h.press(KeyCode::Enter);

    assert_eq!(h.app.queued_commands(), 1, "the escape waits on the queue");
    assert!(
        background_commands(&h).is_empty(),
        "it did not run detached while the turn was in flight"
    );

    h.finish_turn();
    assert_eq!(
        background_commands(&h),
        ["shell: echo queued-escape"],
        "the queue reached the escape and started it"
    );
    assert_eq!(h.app.queued_commands(), 0, "it left the queue");
    assert!(!h.app.running(), "starting it spawns no model turn");
}

/// A draft submits as the items it is written from, in order: the message
/// lines are one item and each `!` line its own, so an escape written before a
/// message takes its own turn in the queue rather than waiting inside the
/// message.
#[tokio::test]
async fn a_draft_splits_into_its_items_and_submits_them_in_order() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![MockReply::Text("reply".to_string())]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.app
        .editor
        .set_content("!echo split-draft\nhello\nand more");
    h.press(KeyCode::Enter);

    assert_eq!(
        h.app.pending(),
        ["hello\nand more"],
        "the message lines are one item, without the escape in it"
    );
    assert_eq!(
        h.app.queued_commands(),
        1,
        "the escape is its own item on the queue"
    );
    assert!(
        background_commands(&h).is_empty(),
        "and waits behind the running turn instead of running at once"
    );

    // The turn ends: the escape runs alone first, and the message behind it
    // gets its own turn.
    h.app.registry.end_turn(hrdr_agent::MAIN_KEY);
    h.app.run_due_input();
    assert_eq!(
        background_commands(&h),
        ["shell: echo split-draft"],
        "the escape came due before the message"
    );
    assert!(h.app.running(), "the message after it opened its turn");
}

/// A bad item in the middle of a draft keeps what was written after it: the
/// items before it were submitted, the failing item's error is shown, and the
/// rest goes back into the composer to edit and send again.
#[tokio::test]
async fn a_mid_draft_command_error_returns_the_lines_after_it_to_the_composer() {
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.app.editor.set_content("look at this\n/exprot\nand this");
    h.press(KeyCode::Enter);

    assert_eq!(
        h.app.pending(),
        ["look at this"],
        "the message written before the bad command was submitted"
    );
    assert!(
        h.app
            .toasts
            .last_body()
            .is_some_and(|t| t.contains("unknown command: /exprot")),
        "the bad command's error is shown: {:?}",
        h.app.toasts.last_body()
    );
    assert_eq!(
        h.app.editor.content(),
        "and this",
        "the line after it is back in the composer, not dropped"
    );
}

/// The same for a bare `!`: its usage error stops the draft, and the message
/// written after it goes back into the composer.
#[tokio::test]
async fn a_bare_bang_error_returns_the_lines_after_it_to_the_composer() {
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.app.editor.set_content("hello\n!\nand this");
    h.press(KeyCode::Enter);

    assert_eq!(
        h.app.pending(),
        ["hello"],
        "the message written before it was submitted"
    );
    assert!(
        h.app
            .toasts
            .last_body()
            .is_some_and(|t| t.contains("usage: !<shell command>")),
        "the bare ! says how to use it: {:?}",
        h.app.toasts.last_body()
    );
    assert_eq!(
        h.app.editor.content(),
        "and this",
        "the line after it is back in the composer, not dropped"
    );
}

/// A refused message leaves its own text in the composer, so the draft lines
/// written after it go below that text rather than replacing it.
#[tokio::test]
async fn a_refused_message_item_keeps_the_draft_lines_after_it_below_it() {
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    // Peers fill the mailbox without merging, so the user's item is refused.
    for i in 0..hrdr_agent::seam::MAX_INBOX_MESSAGES {
        assert_eq!(
            h.app.mailbox.send(queued_peer(&format!("peer {i}"))),
            hrdr_agent::messaging::SendStatus::Accepted
        );
    }
    h.app.editor.set_content("refused line\n/help\nunsent line");
    h.press(KeyCode::Enter);

    assert_eq!(
        h.app.editor.content(),
        "refused line\n/help\nunsent line",
        "the refused message sits above the lines the draft never ran"
    );
    assert!(
        h.app
            .toasts
            .last_body()
            .is_some_and(|t| t.contains("queue is full")),
        "the refusal says why: {:?}",
        h.app.toasts.last_body()
    );
    assert!(
        h.app.popup.is_none(),
        "the command written after the refused item did not run"
    );
    assert_eq!(
        h.app.mailbox.len(),
        hrdr_agent::seam::MAX_INBOX_MESSAGES,
        "nothing was queued past the bound"
    );
}

/// The working status row is the status of the turn in flight, so it heads the
/// queued prompts: a queued message always sits below what the turn is doing.
/// The todo, sub-agent and background panels stay below the queued prompts, so
/// the frame reads transcript, working row, queued prompt, panels — in both
/// layout styles.
#[tokio::test]
async fn the_working_row_sits_above_the_queued_prompt_in_both_layouts() {
    for (style, layout) in [("comfy", None), ("compact", Some("compact"))] {
        let mut h = Harness::build_with_ui(
            vec![],
            50,
            hrdr_tools::SandboxMode::None,
            false,
            |_| {},
            |ui| ui.layout = layout.map(str::to_string),
        )
        .await;
        h.app.push_entry(Entry::assistant("first reply"));
        *h.app.todos.lock().unwrap() = vec![hrdr_agent::Todo {
            content: "ship it".to_string(),
            id: 0,
            status: "in_progress".to_string(),
            evidence: None,
            waits_on: None,
        }];
        // A turn in flight, with a message queued behind it.
        h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
        h.type_str("queued next");
        h.press(KeyCode::Enter);
        assert_eq!(
            h.app.pending(),
            ["queued next"],
            "{style}: the message is queued"
        );

        let screen = h.render();
        let row_of = |needle: &str| -> u16 {
            line_index_of(&screen, needle)
                .unwrap_or_else(|| panic!("{style}: {needle:?} is not on screen:\n{screen}"))
        };
        let transcript_y = row_of("first reply");
        let working_y = row_of("waiting for test-model");
        let queued_y = row_of("queued next");
        let todo_y = row_of("ship it");
        assert!(
            transcript_y < working_y,
            "{style}: the working row follows the transcript:\n{screen}"
        );
        assert!(
            working_y < queued_y,
            "{style}: the working row sits above the queued prompt:\n{screen}"
        );
        assert!(
            queued_y < todo_y,
            "{style}: the panels stay below the queued prompt:\n{screen}"
        );

        // The working row has no bottom pad of its own, and the queued block
        // wears its own: the comfy style puts one untinted separator row
        // between the two (never two, never none), the compact style keeps
        // them flush.
        let rows: Vec<&str> = screen.lines().collect();
        // Every transcript row carries the scrollbar's strip in its last
        // column, which is not part of any block: drop it before asking what
        // the rest of the row holds.
        let band = |y: u16| -> String {
            let row = rows[y as usize];
            row.chars()
                .take(row.chars().count().saturating_sub(1))
                .collect()
        };
        if style == "comfy" {
            assert_eq!(
                band(working_y + 1).trim(),
                "",
                "{style}: the separator row below the working row:\n{screen}"
            );
            assert!(
                band(working_y + 2).starts_with(crate::ui::BORDER_BAR),
                "{style}: the queued block's own top pad follows the separator:\n{screen}"
            );
            assert_eq!(
                queued_y,
                working_y + 3,
                "{style}: exactly one separator row, then the block's pad:\n{screen}"
            );
        } else {
            assert_eq!(
                queued_y,
                working_y + 1,
                "{style}: the compact style leaves the two flush:\n{screen}"
            );
        }
    }
}

/// The other side of the same seam: with nothing queued the working row still
/// heads the live panels and follows the transcript, one blank row off it —
/// the frame that was drawn before the queued prompts moved below it.
#[tokio::test]
async fn with_nothing_queued_the_working_row_heads_the_panels() {
    for (style, layout) in [("comfy", None), ("compact", Some("compact"))] {
        let mut h = Harness::build_with_ui(
            vec![],
            50,
            hrdr_tools::SandboxMode::None,
            false,
            |_| {},
            |ui| ui.layout = layout.map(str::to_string),
        )
        .await;
        h.app.push_entry(Entry::assistant("first reply"));
        *h.app.todos.lock().unwrap() = vec![hrdr_agent::Todo {
            content: "ship it".to_string(),
            id: 0,
            status: "in_progress".to_string(),
            evidence: None,
            waits_on: None,
        }];
        h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);

        let screen = h.render();
        assert!(
            h.app.pending().is_empty(),
            "{style}: nothing is queued in this frame"
        );
        let row_of = |needle: &str| -> u16 {
            line_index_of(&screen, needle)
                .unwrap_or_else(|| panic!("{style}: {needle:?} is not on screen:\n{screen}"))
        };
        let transcript_y = row_of("first reply");
        let working_y = row_of("waiting for test-model");
        let todo_y = row_of("ship it");
        assert!(
            transcript_y < working_y && working_y < todo_y,
            "{style}: the working row heads the panels below the transcript:\n{screen}"
        );
        // The loader's top is exactly one blank row off the untinted block
        // above it in the comfy style — no separator stacks on the pad — and
        // flush against it in the compact one.
        let expected = if style == "comfy" {
            transcript_y + 2
        } else {
            transcript_y + 1
        };
        assert_eq!(
            working_y, expected,
            "{style}: one blank row off the transcript, no more:\n{screen}"
        );
    }
}
