use super::*;

// ── (c) 429 then 200 retry ────────────────────────────────────────────

/// Agent::run: first request returns 429 (transient), agent retries
/// with backoff (≈0.5s), second request succeeds.  Asserts a Retry
/// event for the wait and a final Text event for the answer.
#[tokio::test]
async fn agent_run_429_then_200_retry() {
    let server = MockServer::start(vec![
        // Request 1: 429 → transient → retry.
        MockResp::HttpError(429),
        // Request 2: success.
        MockResp::Sse(vec![
            text_chunk("c1", "Retry succeeded"),
            stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run_input("hello", |ev| events.push(ev.into_event()))
        .await
        .unwrap();

    // A Retry event for the wait must have fired.
    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEvent::Retry(n) if n.message().contains("retrying in")
        )),
        "a Retry event must fire"
    );
    let text: String = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    assert!(text.contains("Retry succeeded"));
}

/// A stream that dies after some text is retried from the start, and the
/// retry re-streams the whole reply. The frontend has no event to take
/// back what it showed, so what keeps the two apart is the retry: it is a
/// live wait rather than a row, and it closes the cut-off block, so the
/// reducer starts the restreamed reply as an entry of its own instead of
/// appending it to the partial one.
#[tokio::test]
async fn a_mid_stream_retry_keeps_the_partial_and_the_reply_apart() {
    let server = MockServer::start(vec![
        // Ends without `[DONE]`: the drain fails after some text.
        MockResp::Sse(vec![text_chunk("c1", "Half an ans")]),
        MockResp::Sse(vec![
            text_chunk("c2", "The whole answer"),
            stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    let mut entries: Vec<crate::Entry> = Vec::new();
    let mut retried = 0usize;
    agent
        .run_input("hello", |ev| {
            if matches!(ev.event(), AgentEvent::Retry(_)) {
                retried += 1;
            }
            crate::transcript::apply_event(&mut entries, &ev);
        })
        .await
        .unwrap();

    assert_eq!(retried, 1, "one retry was announced as a wait");
    let shown: Vec<String> = entries
        .iter()
        .filter_map(|e| match &e.kind {
            crate::EntryKind::Assistant(s) => Some(format!("assistant: {s}")),
            _ => None,
        })
        .collect();
    assert_eq!(
        shown,
        ["assistant: Half an ans", "assistant: The whole answer"],
        "the retry left no row of its own: {entries:#?}"
    );
    // The cut-off text never reaches the conversation the model sees.
    assert!(
        !agent.messages().iter().any(|m| m
            .content
            .as_deref()
            .is_some_and(|c| c.contains("Half an ans"))),
        "{:#?}",
        agent.messages()
    );
}

/// The same separation when the stream dies of a context overflow after some
/// text: the compaction notice lands between the cut-off text and the reply
/// the compacted retry streams, so neither is appended to the other.
#[tokio::test]
async fn a_mid_stream_overflow_keeps_the_partial_and_the_reply_apart() {
    let server = MockServer::start(vec![
        MockResp::Sse(vec![
            text_chunk("c1", "Half an ans"),
            json!({
                "error": {
                    "code": "context_length_exceeded",
                    "message": "context_length_exceeded"
                }
            })
            .to_string(),
        ]),
        MockResp::Sse(vec![
            text_chunk("s1", "Summary of the conversation so far."),
            stop_chunk("s1"),
            "[DONE]".to_string(),
        ]),
        MockResp::Sse(vec![
            text_chunk("c2", "The whole answer"),
            stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    for i in 0..8 {
        Arc::make_mut(&mut agent.messages).push(ChatMessage::user(format!("turn {i}")));
        Arc::make_mut(&mut agent.messages).push(ChatMessage::assistant(format!("reply {i}")));
    }
    let mut entries: Vec<crate::Entry> = Vec::new();
    agent
        .run_input("hello", |ev| {
            crate::transcript::apply_event(&mut entries, &ev);
        })
        .await
        .unwrap();

    let shown: Vec<String> = entries
        .iter()
        .filter_map(|e| match &e.kind {
            crate::EntryKind::Assistant(s) => Some(format!("assistant: {s}")),
            crate::EntryKind::System(s) if s.ends_with("compacting and retrying") => {
                Some("compaction notice".to_string())
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        shown,
        [
            "assistant: Half an ans",
            "compaction notice",
            "assistant: The whole answer"
        ],
        "{entries:#?}"
    );
    assert!(
        !agent.messages().iter().any(|m| m
            .content
            .as_deref()
            .is_some_and(|c| c.contains("Half an ans"))),
        "{:#?}",
        agent.messages()
    );
}

// ── the retry budget is shared, not multiplied ────────────────────────

/// THE headline guarantee: connecting and draining share ONE budget, so
/// an assistant round makes at most ten requests — full stop.
///
/// The response pattern is the one that used to be worst: four 503s
/// (spending the connect loop's whole allowance) followed by a stream
/// that dies mid-flight (spending one drain retry). The drain retry then
/// re-entered `connect_stream`, which minted a **fresh** `attempt = 0`
/// every time — so the 4-retry connect budget was handed out four times
/// over, and this exact pattern produced 20 requests against a provider
/// that was already failing, with no constant in the code saying 20.
/// Thirty responses are queued; exactly ten may be consumed.
#[tokio::test]
async fn connect_and_drain_share_one_retry_budget() {
    use std::sync::atomic::{
        AtomicUsize,
        Ordering,
    };
    let mut responses = Vec::new();
    for _ in 0..6 {
        for _ in 0..4 {
            responses.push(MockResp::HttpError(503));
        }
        // A stream that ends without `[DONE]`: the connect succeeded,
        // the drain fails — the other half of the budget.
        responses.push(MockResp::Sse(vec![text_chunk("c1", "half an ans")]));
    }
    let requests = Arc::new(AtomicUsize::new(0));
    let counter = requests.clone();
    let server = MockServer::start_with_hook(responses, move |_| {
        counter.fetch_add(1, Ordering::SeqCst);
    })
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    let mut retries: Vec<crate::RetryNotice> = Vec::new();
    let err = agent
        .run_input("hello", |ev| {
            if let AgentEvent::Retry(n) = ev.into_event() {
                retries.push(n);
            }
        })
        .await
        .expect_err("ten failed attempts must fail the turn");

    assert_eq!(
        requests.load(Ordering::SeqCst),
        10,
        "one round = ten requests; got these retries: {retries:#?} (error: {err})"
    );
    // Both loops drew on the same budget — and said so with the same
    // numbers, counting up through a single sequence rather than each
    // restarting at 1.
    assert_eq!(retries.len(), 9, "ten attempts means nine retries");
    assert!(
        retries.iter().any(|n| n.cause == "server error (HTTP 503)"),
        "the connect failures are reported: {retries:#?}"
    );
    assert!(
        retries.iter().any(|n| n.cause == "stream interrupted"),
        "the drain failures are reported too: {retries:#?}"
    );
    for (i, n) in retries.iter().enumerate() {
        assert_eq!(n.attempt, i + 2, "attempt numbers run up one sequence");
        assert_eq!(n.max_attempts, 10, "of the whole round's budget");
        assert!(
            n.message().contains(&format!("(attempt {}/10)", i + 2)),
            "the line says which attempt: {}",
            n.message()
        );
    }
}

/// A server-sent `Retry-After` outranks the policy's own schedule — the
/// client parses it off the response headers, and `retry` sleeps the
/// server's delay over `jittered_backoff`. The mock's backoff is zeroed
/// (`test_cfg` → `instant_retries`), so the retry wait reporting the
/// server's 1s proves the header won, not the policy.
#[tokio::test]
async fn the_retry_loop_honours_a_server_retry_after() {
    let server = MockServer::start(vec![
        MockResp::HttpErrorWithHeaders(429, vec![("Retry-After".to_string(), "1".to_string())]),
        MockResp::Sse(vec![
            text_chunk("c1", "Hello from mock"),
            stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    let mut retries: Vec<crate::RetryNotice> = Vec::new();
    agent
        .run_input("hi", |ev| {
            if let AgentEvent::Retry(n) = ev.into_event() {
                retries.push(n);
            }
        })
        .await
        .expect("the retry lands and the turn completes");

    assert_eq!(retries.len(), 1, "one failure, one retry: {retries:#?}");
    let retry = &retries[0];
    assert_eq!(
        retry.cause, "rate limited (HTTP 429)",
        "429 should be labelled as rate limited"
    );
    assert_eq!(
        retry.delay,
        std::time::Duration::from_secs(1),
        "the server's Retry-After is honoured, not the zeroed policy backoff"
    );
    assert!(
        retry.message().contains("retrying in 1s"),
        "and the line says so: {}",
        retry.message()
    );
}

/// A context overflow is not a transient failure and must not be
/// charged to the transient budget: compaction is a *different*,
/// smaller request, not a retry of the one that failed.
///
/// 413 → compact once (one summarizer call) → retry. The retried
/// request then fails transiently forever, and must still get all ten
/// attempts: 1 + 1 + 10 = 12 requests. If the overflow round-trip were
/// counted, this would stop at 11.
#[tokio::test]
async fn a_context_overflow_compacts_once_without_spending_the_retry_budget() {
    use std::sync::atomic::{
        AtomicUsize,
        Ordering,
    };
    let mut responses = vec![
        // The request that overflows.
        MockResp::HttpError(413),
        // The summarizer call compaction makes in response.
        MockResp::Sse(vec![
            text_chunk("s1", "Summary of the conversation so far."),
            stop_chunk("s1"),
            "[DONE]".to_string(),
        ]),
    ];
    // Far more transient failures than the budget allows, so the count
    // is decided by the budget and nothing else.
    responses.extend((0..20).map(|_| MockResp::HttpError(503)));
    let requests = Arc::new(AtomicUsize::new(0));
    let counter = requests.clone();
    let server = MockServer::start_with_hook(responses, move |_| {
        counter.fetch_add(1, Ordering::SeqCst);
    })
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    // Enough history that compaction actually shrinks something —
    // otherwise `compact` no-ops and the overflow path bails early.
    for i in 0..8 {
        Arc::make_mut(&mut agent.messages).push(ChatMessage::user(format!("turn {i}")));
        Arc::make_mut(&mut agent.messages).push(ChatMessage::assistant(format!("reply {i}")));
    }
    let mut notices: Vec<String> = Vec::new();
    agent
        .run(Mailbox::new(), |ev| {
            if let AgentEvent::Notice(n) = ev.into_event() {
                notices.push(n);
            }
        })
        .await
        .expect_err("the transient failures after compaction fail the turn");

    assert_eq!(
        requests.load(Ordering::SeqCst),
        12,
        "1 overflow + 1 summarizer + a full 10-attempt budget: {notices:#?}"
    );
    assert_eq!(
        notices
            .iter()
            .filter(|n| n.contains("compacting and retrying"))
            .count(),
        1,
        "at most one automatic compaction per turn: {notices:#?}"
    );
}

// ── incomplete stream (truncated without [DONE]) ──────────────────────

/// A stream that closes without the `[DONE]` sentinel emits a transient
/// ChatError, which the agent retries.  This test checks that the retry
/// loop fires (`AgentEvent::Retry`) and ultimately succeeds.
#[tokio::test]
async fn agent_run_incomplete_stream_then_retry() {
    // First response: SSE stream closes mid-flight (no [DONE]).
    let server = MockServer::start(vec![
        MockResp::Sse(vec![
            text_chunk("c1", "partial..."),
            // Intentionally omit the [DONE] sentinel — the SSE
            // decoder detects the missing sentinel and yields a
            // transient ChatError, triggering a retry.
        ]),
        // Second response: complete stream.
        MockResp::Sse(vec![
            text_chunk("c2", "Complete answer"),
            stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run_input("hello", |ev| events.push(ev.into_event()))
        .await
        .unwrap();

    // The agent retried after the incomplete stream.
    let has_retry = events.iter().any(|e| match e {
        AgentEvent::Retry(n) => n.cause == "stream interrupted",
        _ => false,
    });
    assert!(has_retry, "a Retry event must fire after truncated stream");

    let text: String = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    assert!(text.contains("Complete answer"));
}
