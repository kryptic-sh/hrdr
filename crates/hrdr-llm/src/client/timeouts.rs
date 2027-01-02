//! Time-to-first-byte and inter-chunk idle timeouts for streaming chat calls.

use std::time::Duration;

use anyhow::{
    Context,
    Result,
};

use crate::client::{
    ChatError,
    ChatErrorKind,
};

/// Per-phase deadlines for streaming chat requests. `None` disables that
/// phase's timer; the agent maps its config's `0` sentinel to `None`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StreamTimeouts {
    /// Max wait from sending the request to receiving response headers.
    pub ttfb: Option<Duration>,
    /// Max gap between body chunks once headers have arrived.
    pub idle: Option<Duration>,
}

/// Format a timeout for an error message: whole seconds as `120s`, anything
/// with a sub-second part in exact milliseconds (so test-scale timers never
/// round to `0s`).
pub(crate) fn format_timeout(d: Duration) -> String {
    if d.subsec_nanos() == 0 {
        format!("{}s", d.as_secs())
    } else {
        format!("{}ms", d.as_millis())
    }
}

/// Build the typed [`ChatErrorKind::Timeout`] error both stream timers return.
pub(crate) fn timeout_error(message: String, retry_after: Option<Duration>) -> ChatError {
    ChatError {
        status: None,
        retry_after,
        kind: ChatErrorKind::Timeout,
        message,
    }
}

/// Send a streaming chat request and wait up to `ttfb` for its response
/// headers. On expiry the error is a typed `ChatErrorKind::Timeout`; a real
/// transport failure keeps the `chat stream request failed` context.
pub(crate) async fn send_with_ttfb(
    req: reqwest::RequestBuilder,
    ttfb: Option<Duration>,
) -> Result<reqwest::Response> {
    match ttfb {
        Some(limit) => match tokio::time::timeout(limit, req.send()).await {
            Ok(result) => result
                .map_err(reqwest::Error::without_url)
                .context("chat stream request failed"),
            Err(_) => Err(anyhow::Error::new(timeout_error(
                format!(
                    "stream timed out: no response headers after {} \
                     (stream_ttfb_timeout_secs; 0 disables the timeout)",
                    format_timeout(limit)
                ),
                None,
            ))),
        },
        None => req
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context("chat stream request failed"),
    }
}
