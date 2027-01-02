//! The typed chat-endpoint error, its status classification and how a non-2xx
//! response becomes one.

#[cfg(doc)]
use super::Client;
use super::log_wire;
use super::retry_after::{
    retry_after_from_headers,
    retry_after_suffix_from,
};
use crate::capped_read::MAX_DIAGNOSTIC_BYTES;
use crate::endpoint::scrub_text;

/// The phrase every non-2xx diagnostic opens with — one spelling, shared with
/// the drawing that strips it back off (`error_display_text`), so a writer and
/// a reader of the text cannot drift apart.
pub const CHAT_ENDPOINT_PHRASE: &str = "chat endpoint returned ";

/// Bound an SSE payload for hrdr's error channel: a `data:` event embedded in
/// a decode error can be up to `MAX_BUFFER_BYTES` (32 MiB, `sse.rs`) of
/// provider-controlled text, and the whole thing must not ride the error text
/// (memory, logs, and retry's keyword scans over `message`). Char-boundary-safe
/// head truncation to the same 500-byte bound MCP's transport uses.
pub(crate) fn truncate_error_text(text: &str) -> String {
    const MAX_ERROR_TEXT_BYTES: usize = 500;
    if text.len() <= MAX_ERROR_TEXT_BYTES {
        return text.to_string();
    }
    let end = text.floor_char_boundary(MAX_ERROR_TEXT_BYTES);
    format!("{}… [{} bytes omitted]", &text[..end], text.len() - end)
}

/// Classification of a chat-endpoint error for the agent's retry and
/// compaction logic. Carried in the typed [`ChatError`] so hrdr-agent can
/// match on the kind directly rather than scanning Display strings.
///
/// Classes, mapping onto codex's `should_retry_with_current_model`
/// taxonomy:
/// [`Transient`](ChatErrorKind::Transient) ≈ `UnexpectedStatus` /
/// `ServerOverloaded` / `InternalServerError` / `RetryLimit`, retry the same
/// request; [`Timeout`](ChatErrorKind::Timeout) is a stalled upstream (headers
/// or body chunk overdue), also retryable with backoff;
/// [`Overflow`](ChatErrorKind::Overflow) ≈ `ContextWindowExceeded`,
/// compaction's job; [`Other`](ChatErrorKind::Other) ≈ `InvalidRequest`;
/// [`UsageLimit`](ChatErrorKind::UsageLimit) ≈ `UsageLimitReached`. The
/// model-specific half of codex's taxonomy (a different model might work) has
/// no counterpart here — hrdr has no model-switch machinery, so errors surface
/// rather than switch models.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatErrorKind {
    /// The request exceeded the model's context window; compaction may help.
    Overflow,
    /// A transient network or server error worth retrying with backoff.
    Transient,
    /// The upstream stalled — timed out waiting for response headers or for
    /// the next body chunk. Retryable with backoff.
    Timeout,
    /// Any other error (bad request, auth failure, unsupported parameter, …).
    Other,
    /// A usage/quota limit — billing exhausted, a spend cap, or insufficient
    /// quota. Retrying cannot help until the window resets (billing cycle,
    /// plan change), so it is terminal; codex's `UsageLimitReached`.
    UsageLimit,
}

/// A typed chat-endpoint error, emitted by [`Client::chat_stream`] for HTTP
/// non-2xx responses and truncated streams. Prefer matching on [`ChatErrorKind`]
/// for retry/compaction decisions; `message` preserves the full display string
/// for the fallback text-scanner in hrdr-agent (which handles errors that arrive
/// only as mid-stream bodies and never go through this path).
#[derive(Debug)]
pub struct ChatError {
    /// HTTP status code: the response's, or the one an error object inside a 200
    /// stream names.
    pub status: Option<u16>,
    /// Server-requested retry delay parsed from the `Retry-After` header, if
    /// present (only meaningful for 429 responses). Clamped to 60 s upstream.
    pub retry_after: Option<std::time::Duration>,
    /// Coarse classification for retry/compaction decisions.
    pub kind: ChatErrorKind,
    /// Full display string — preserved so hrdr-agent's text-fallback scanner
    /// sees the same content it used to (and can scan the body text for e.g.
    /// 400-overflow messages whose kind can't be determined from status alone).
    pub message: String,
}

impl std::fmt::Display for ChatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ChatError {}

/// Map an HTTP status code to a [`ChatErrorKind`]. 413 is always overflow;
/// 429/5xx are transient. Everything else needs body-text analysis (handled
/// by hrdr-agent's fallback scanner on the `Other` path).
pub(crate) fn classify_status(status: u16) -> ChatErrorKind {
    match status {
        413 => ChatErrorKind::Overflow,
        // 408 request timeout and Cloudflare's origin-timeout family (522/524)
        // are transient — gateways in front of OpenAI-compatible providers emit
        // these under load, and the request is safe to retry.
        408 | 429 | 500 | 502 | 503 | 504 | 522 | 524 | 529 => ChatErrorKind::Transient,
        _ => ChatErrorKind::Other,
    }
}

/// Turn a non-2xx HTTP response into the typed error every backend reports.
///
/// One definition, called from every backend (this one, `anthropic.rs`,
/// `codex.rs`), which each carried a byte-identical copy of it. They were
/// identical because they must be — the agent's retry and compaction decisions
/// read `kind`/`retry_after`, so a backend that classified differently would
/// silently retry differently — and a copy per backend is exactly the shape that
/// drifts. Consumes `resp`: the body is read (capped) for the diagnostic.
pub(crate) async fn error_from_response(resp: reqwest::Response, base_url: &str) -> anyhow::Error {
    anyhow::Error::new(error_and_body_from_response(resp, base_url).await.0)
}

/// [`error_from_response`]'s typed error, and the (capped) body it was read
/// from, for a caller that reads more off the refusal than its class.
pub(super) async fn error_and_body_from_response(
    resp: reqwest::Response,
    base_url: &str,
) -> (ChatError, String) {
    let status = resp.status();
    let retry_after = retry_after_from_headers(resp.headers());
    let text = crate::capped_read::read_capped_text(resp, MAX_DIAGNOSTIC_BYTES).await;
    let status_u16 = status.as_u16();
    log_wire(
        "error_response",
        || serde_json::json!({"status": status_u16, "body": scrub_text(base_url, text.clone())}),
    );
    let mut kind = classify_status(status_u16);
    // A 429 can be a rate limit (retryable) or a spent quota/billing cap
    // (permanent until the window resets); `classify_status` can only see the
    // status, so the body decides which. Of the rest only a 400 is eligible, and
    // by a narrower test: some providers send one for an empty balance.
    if (kind == ChatErrorKind::Transient && crate::retry::is_usage_limit_text(&text))
        || (status_u16 == 400 && crate::retry::is_spent_account_refusal(&text))
    {
        kind = ChatErrorKind::UsageLimit;
    }
    let error = ChatError {
        status: Some(status_u16),
        retry_after,
        kind,
        message: format!(
            "{CHAT_ENDPOINT_PHRASE}{status}: {text}{}",
            retry_after_suffix_from(retry_after)
        ),
    };
    (error, text)
}
