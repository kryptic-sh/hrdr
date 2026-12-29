//! Agent-level integration tests for TTFB and idle-stream timeouts on stalled
//! provider HTTP/SSE calls.

use super::*;
use std::time::Duration;

/// A turn wrapped in an outer 5-second guard so a regression hangs red fast
/// instead of sitting out a stall.
async fn run_with_guard<F>(agent: &mut Agent, input: &str, on_event: F) -> anyhow::Result<()>
where
    F: FnMut(crate::StampedEvent),
{
    tokio::time::timeout(Duration::from_secs(5), agent.run_input(input, on_event))
        .await
        .expect("turn must finish within 5s (timeout or retry failed to fire)")
}

fn text_events(events: &[AgentEvent]) -> String {
    events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_ttfb_timeout_is_retried_and_the_second_attempt_succeeds() {
    let server = MockServer::start(vec![
        // Attempt 1: accepts the connection, never writes headers.
        MockResp::Hang,
        // Attempt 2: normal stream.
        MockResp::Sse(vec![
            text_chunk("c2", "Answer after TTFB retry"),
            stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut cfg = test_cfg(server.base_url(), dir.path());
    cfg.stream_ttfb_timeout_secs = Some(1);
    let mut agent = Agent::new(cfg).unwrap();

    let mut events: Vec<AgentEvent> = Vec::new();
    run_with_guard(&mut agent, "hello", |ev| events.push(ev.into_event()))
        .await
        .unwrap();

    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEvent::Notice(n) if n.contains("stream timeout") && n.contains("retrying in")
        )),
        "TTFB retry notice names the stream timeout cause: {events:#?}"
    );
    assert!(
        text_events(&events).contains("Answer after TTFB retry"),
        "second attempt's reply arrives: {events:#?}"
    );
}

#[tokio::test]
async fn a_ttfb_timeout_exhausting_the_budget_surfaces_a_clear_error() {
    let server = MockServer::start(vec![MockResp::Hang]).await;

    let dir = tempfile::tempdir().unwrap();
    let mut cfg = test_cfg(server.base_url(), dir.path());
    cfg.stream_ttfb_timeout_secs = Some(1);
    cfg.retry.max_attempts = 1;
    let mut agent = Agent::new(cfg).unwrap();

    let mut events: Vec<AgentEvent> = Vec::new();
    let err = run_with_guard(&mut agent, "hello", |ev| events.push(ev.into_event()))
        .await
        .expect_err("one TTFB timeout with max_attempts=1 fails the turn");

    let msg = format!("{err:#}");
    assert!(
        msg.contains("no response headers") && msg.contains("stream_ttfb_timeout_secs"),
        "error names the TTFB timeout and its knob: {msg}"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::Notice(n) if n.contains("retrying"))),
        "max_attempts=1 means no retry notice: {events:#?}"
    );
}

#[tokio::test]
async fn a_mid_stream_idle_timeout_is_retried() {
    let server = MockServer::start(vec![
        // Attempt 1: sends headers and a first text chunk, then stalls.
        MockResp::SseThenHang(vec![text_chunk("c1", "Half an ans")]),
        // Attempt 2: full reply.
        MockResp::Sse(vec![
            text_chunk("c2", "The whole answer"),
            stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut cfg = test_cfg(server.base_url(), dir.path());
    cfg.stream_idle_timeout_secs = Some(1);
    let mut agent = Agent::new(cfg).unwrap();

    let mut entries: Vec<crate::Entry> = Vec::new();
    tokio::time::timeout(
        Duration::from_secs(5),
        agent.run_input("hello", |ev| {
            crate::transcript::apply_event(&mut entries, &ev);
        }),
    )
    .await
    .expect("idle timeout must fire within 5s")
    .unwrap();

    // Same separation as `a_mid_stream_retry_keeps_the_partial_and_the_reply_apart`:
    // the partial text is kept, the retry notice separates it from the reply.
    let shown: Vec<String> = entries
        .iter()
        .filter_map(|e| match &e.kind {
            crate::EntryKind::Assistant(s) => Some(format!("assistant: {s}")),
            crate::EntryKind::System(s) if s.starts_with("stream interrupted") => {
                Some("retry notice".to_string())
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        shown,
        [
            "assistant: Half an ans",
            "retry notice",
            "assistant: The whole answer"
        ],
        "{entries:#?}"
    );
}

#[tokio::test]
async fn zero_disables_stream_timeouts() {
    let server = MockServer::start(vec![MockResp::Hang]).await;

    let dir = tempfile::tempdir().unwrap();
    let mut cfg = test_cfg(server.base_url(), dir.path());
    cfg.stream_ttfb_timeout_secs = Some(0);
    cfg.stream_idle_timeout_secs = Some(0);
    cfg.request_timeout = Some(0);
    let mut agent = Agent::new(cfg).unwrap();

    // With all three disabled, a pre-header stall stays in flight past a short
    // window instead of timing out — and dropping the future cancels it cleanly.
    let still_pending = tokio::time::timeout(
        Duration::from_millis(1_500),
        agent.run_input("hello", |_| {}),
    )
    .await;
    assert!(
        still_pending.is_err(),
        "0 must disable the stream TTFB timeout: the request must still be pending"
    );
}

#[tokio::test]
async fn cancelling_a_stalled_turn_drops_it_promptly() {
    let server = MockServer::start(vec![MockResp::Hang]).await;

    let dir = tempfile::tempdir().unwrap();
    let mut cfg = test_cfg(server.base_url(), dir.path());
    // Long timers (60s): prompt cancellation here cannot be a timer firing.
    cfg.stream_ttfb_timeout_secs = Some(60);
    cfg.stream_idle_timeout_secs = Some(60);
    cfg.request_timeout = Some(60);
    let mut agent = Agent::new(cfg).unwrap();

    let mut handle = tokio::spawn(async move {
        agent.run_input("hello", |_| {}).await.ok();
    });
    // Give the spawned turn time to connect and start waiting for headers.
    tokio::time::sleep(Duration::from_millis(200)).await;
    handle.abort();

    let joined = tokio::time::timeout(Duration::from_secs(2), &mut handle).await;
    match joined {
        Ok(Err(e)) => assert!(e.is_cancelled(), "abort reports cancellation: {e}"),
        Ok(Ok(())) => panic!("a stalled turn must not have completed on its own within 200ms"),
        Err(_) => {
            // Drop the abort-in-flight handle's task before failing so it does
            // not linger, then fail.
            handle.abort();
            panic!("aborting a stalled turn must complete promptly");
        }
    }
}
