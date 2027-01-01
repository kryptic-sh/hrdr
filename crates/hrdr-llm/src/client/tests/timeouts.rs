//! TTFB and idle-stream timeouts across the three streaming backends.

use std::time::Duration;

use super::super::mock_server::{
    serve_hang,
    serve_sse_then_hang,
};
use super::*;
use crate::{
    StreamTimeouts,
    is_context_overflow,
    is_transient,
};

const BACKENDS: [Backend; 3] = [Backend::OpenAi, Backend::Anthropic, Backend::Responses];

/// One SSE event that yields a `"hi"` text chunk on `backend`.
fn first_event_sse(backend: Backend) -> &'static str {
    match backend {
        Backend::OpenAi => "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n",
        Backend::Anthropic => {
            "event: content_block_delta\n\
             data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n"
        }
        Backend::Responses => {
            "event: response.output_text.delta\n\
             data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n"
        }
    }
}

fn client_for(backend: Backend, base_url: String, timeouts: StreamTimeouts) -> Client {
    let mut client = Client::new(base_url, Some("test-key".to_string()), "test-model");
    client.set_backend_for_test(backend);
    client.set_stream_timeouts(timeouts);
    client
}

#[test]
fn format_timeout_writes_whole_seconds_and_exact_milliseconds() {
    assert_eq!(
        super::super::timeouts::format_timeout(Duration::from_secs(120)),
        "120s"
    );
    assert_eq!(
        super::super::timeouts::format_timeout(Duration::from_millis(80)),
        "80ms"
    );
    assert_eq!(
        super::super::timeouts::format_timeout(Duration::from_millis(1500)),
        "1500ms"
    );
}

#[tokio::test]
async fn ttfb_timeout_errors_before_headers_on_all_backends() {
    for backend in BACKENDS {
        let base_url = serve_hang().await;
        let client = client_for(
            backend,
            base_url,
            StreamTimeouts {
                ttfb: Some(Duration::from_millis(80)),
                idle: None,
            },
        );
        let err = tokio::time::timeout(
            Duration::from_secs(3),
            client.chat_stream(&[ChatMessage::user("hi")], &[]),
        )
        .await
        .unwrap_or_else(|_| panic!("{backend:?}: ttfb timeout must fire, not hang"))
        .err()
        .expect("a stalled pre-header server must fail the connect");

        let typed = err
            .downcast_ref::<ChatError>()
            .unwrap_or_else(|| panic!("{backend:?}: expected typed ChatError, got {err:#}"));
        assert_eq!(typed.kind, ChatErrorKind::Timeout, "{backend:?}");
        assert_eq!(typed.status, None, "{backend:?}");
        assert!(
            typed.message.contains("no response headers")
                && typed.message.contains("stream_ttfb_timeout_secs"),
            "{backend:?}: message must name the phase and knob: {}",
            typed.message
        );
        assert!(is_transient(&err), "{backend:?}: timeouts must be retried");
        assert!(!is_context_overflow(&err));
    }
}

#[tokio::test]
async fn idle_timeout_between_sse_chunks_on_all_backends() {
    for backend in BACKENDS {
        let base_url = serve_sse_then_hang(first_event_sse(backend)).await;
        let client = client_for(
            backend,
            base_url,
            StreamTimeouts {
                ttfb: Some(Duration::from_secs(5)),
                idle: Some(Duration::from_millis(80)),
            },
        );
        let mut stream = tokio::time::timeout(
            Duration::from_secs(3),
            client.chat_stream(&[ChatMessage::user("hi")], &[]),
        )
        .await
        .expect("headers arrive promptly")
        .expect("the mock answers 200");

        let first = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("first event arrives promptly")
            .expect("stream yields the first event")
            .expect("first event is a valid chunk");
        assert_eq!(
            first.choices[0].delta.content.as_deref(),
            Some("hi"),
            "{backend:?}"
        );

        let err = tokio::time::timeout(Duration::from_secs(3), stream.next())
            .await
            .unwrap_or_else(|_| panic!("{backend:?}: idle timeout must fire, not hang"))
            .expect("stream yields the timeout error")
            .expect_err("a stalled body after the first event must fail");
        let typed = err
            .downcast_ref::<ChatError>()
            .unwrap_or_else(|| panic!("{backend:?}: expected typed ChatError, got {err:#}"));
        assert_eq!(typed.kind, ChatErrorKind::Timeout, "{backend:?}");
        assert_eq!(typed.status, None);
        assert!(
            typed.message.contains("mid-response")
                && typed.message.contains("stream_idle_timeout_secs"),
            "{backend:?}: message must name the idle phase and knob: {}",
            typed.message
        );
        assert!(is_transient(&err), "{backend:?}: idle timeouts retry");
        assert!(!is_context_overflow(&err));
    }
}

#[tokio::test]
async fn none_disables_each_stream_timeout() {
    // TTFB disabled (`None`): a pre-header hang stays pending past the window.
    for backend in BACKENDS {
        let base_url = serve_hang().await;
        let client = client_for(
            backend,
            base_url,
            StreamTimeouts {
                ttfb: None,
                idle: Some(Duration::from_millis(50)),
            },
        );
        let pending = tokio::time::timeout(
            Duration::from_millis(250),
            client.chat_stream(&[ChatMessage::user("hi")], &[]),
        )
        .await;
        assert!(
            pending.is_err(),
            "{backend:?}: ttfb=None must leave a header hang pending"
        );
    }

    // Idle disabled (`None`): a mid-stream hang stays pending past the window.
    for backend in BACKENDS {
        let base_url = serve_sse_then_hang(first_event_sse(backend)).await;
        let client = client_for(
            backend,
            base_url,
            StreamTimeouts {
                ttfb: Some(Duration::from_secs(5)),
                idle: None,
            },
        );
        let mut stream = client
            .chat_stream(&[ChatMessage::user("hi")], &[])
            .await
            .expect("the mock answers 200");
        let first = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("first event arrives")
            .expect("first item")
            .expect("valid chunk");
        assert_eq!(first.choices[0].delta.content.as_deref(), Some("hi"));
        let next = tokio::time::timeout(Duration::from_millis(250), stream.next()).await;
        assert!(
            next.is_err(),
            "{backend:?}: idle=None must leave a body hang pending"
        );
    }
}

#[tokio::test]
async fn set_timeout_does_not_apply_a_read_timeout_to_streaming_responses() {
    let base_url = serve_sse_then_hang(first_event_sse(Backend::OpenAi)).await;
    let mut client = Client::new(base_url, Some("test-key".to_string()), "test-model");
    client.set_backend_for_test(Backend::OpenAi);
    client.set_timeout(Some(Duration::from_millis(250)));
    client.set_stream_timeouts(StreamTimeouts {
        ttfb: None,
        idle: None,
    });

    let mut stream = client
        .chat_stream(&[ChatMessage::user("hi")], &[])
        .await
        .expect("headers arrive promptly");
    let first = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .expect("first event arrives promptly")
        .expect("stream yields the first event")
        .expect("first event is a valid chunk");
    assert_eq!(first.choices[0].delta.content.as_deref(), Some("hi"));

    // The connect timeout is 250ms, so a reqwest read_timeout would fire well
    // before this 800ms window. Only `stream.next()` staying pending passes.
    let next = tokio::time::timeout(Duration::from_millis(800), stream.next()).await;
    assert!(
        next.is_err(),
        "set_timeout must not set a reqwest read_timeout on streams"
    );
}

#[tokio::test]
async fn aborting_a_stalled_stream_task_cancels_it_promptly() {
    // Pre-header stall with a generous 60s timer: abort must drop it at once.
    let base_url = serve_hang().await;
    let client = client_for(
        Backend::OpenAi,
        base_url,
        StreamTimeouts {
            ttfb: Some(Duration::from_secs(60)),
            idle: Some(Duration::from_secs(60)),
        },
    );
    let handle = tokio::spawn(async move {
        let _ = client.chat_stream(&[ChatMessage::user("hi")], &[]).await;
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    handle.abort();
    let joined = tokio::time::timeout(Duration::from_secs(1), handle)
        .await
        .expect("abort must join promptly")
        .expect_err("an aborted task reports cancelled");
    assert!(joined.is_cancelled());

    // Mid-stream stall with a generous 60s idle timer: same prompt drop.
    let base_url = serve_sse_then_hang(first_event_sse(Backend::OpenAi)).await;
    let client = client_for(
        Backend::OpenAi,
        base_url,
        StreamTimeouts {
            ttfb: Some(Duration::from_secs(60)),
            idle: Some(Duration::from_secs(60)),
        },
    );
    let mut stream = client
        .chat_stream(&[ChatMessage::user("hi")], &[])
        .await
        .expect("headers arrive");
    assert!(stream.next().await.is_some());
    let handle = tokio::spawn(async move {
        while let Some(item) = stream.next().await {
            if item.is_err() {
                return false;
            }
        }
        false
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    handle.abort();
    let joined = tokio::time::timeout(Duration::from_secs(1), handle)
        .await
        .expect("abort during idle wait must join promptly")
        .expect_err("an aborted drain task reports cancelled");
    assert!(joined.is_cancelled());
}
