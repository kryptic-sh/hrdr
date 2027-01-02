//! The streaming chat call: backend dispatch and the OpenAI SSE stream.

use std::pin::Pin;

use anyhow::{
    Context,
    Result,
};
use futures_util::{
    Stream,
    StreamExt,
};

use super::errors::CHAT_ENDPOINT_PHRASE;
use super::retry_after::retry_after_unix;
use super::{
    Backend,
    ChatError,
    ChatErrorKind,
    Client,
    classify_status,
    error_and_body_from_response,
    error_from_response,
    log_wire,
    now_unix,
    retry_after_from_headers,
    truncate_error_text,
};
use crate::endpoint::{
    display_endpoint,
    quoted,
    scrub_error,
    scrub_text,
    scrub_then_cut,
};
use crate::sse::SseDecoder;
use crate::types::{
    ChatChunk,
    ChatMessage,
    ToolDef,
};

/// Boxed stream of decoded streaming chunks.
pub type ChatStream = Pin<Box<dyn Stream<Item = Result<ChatChunk>> + Send>>;

impl Client {
    /// Turn a refusal from an OpenCode Go endpoint into its typed error, and
    /// record the usage limit a 429 `GoUsageLimitError` names as exhausted
    /// until its `Retry-After`, folded into [`Self::quota`] beside any limit
    /// named before.
    ///
    /// A limit that resets within [`crate::MAX_BACKOFF`] (a rolling 5-hour
    /// window about to free up) stays a rate limit the retry loop waits out.
    /// One further off, or with no reset time, is
    /// [`ChatErrorKind::UsageLimit`]: the turn stops, with a message naming the
    /// limit and the real wait rather than the clamped retry delay. Any other
    /// refusal is [`error_from_response`]'s, and leaves the slot alone.
    async fn opencode_go_error_from_response(&self, resp: reqwest::Response) -> anyhow::Error {
        let now = now_unix();
        let resets_at = retry_after_unix(resp.headers(), now);
        let (mut error, body) = error_and_body_from_response(resp, &self.base_url).await;
        if error.status == Some(429)
            && let Some(report) = crate::go_quota::go_quota_from_refusal(&body, resets_at, now)
        {
            let soon = resets_at.is_some_and(|at| at - now <= crate::MAX_BACKOFF.as_secs());
            if !soon {
                error.kind = ChatErrorKind::UsageLimit;
                error.message = format!(
                    "{CHAT_ENDPOINT_PHRASE}{}: {}",
                    reqwest::StatusCode::TOO_MANY_REQUESTS,
                    crate::go_quota::go_limit_message(&report, &body, now)
                );
            }
            let mut slot = self.quota.lock().unwrap_or_else(|p| p.into_inner());
            match slot.as_mut() {
                Some(held) => held.merge(report),
                None => *slot = Some(report),
            }
        }
        anyhow::Error::new(error)
    }

    /// Streaming completion. Yields decoded chunks as they arrive. Dispatches to
    /// the native Anthropic Messages API or the OpenAI chat-completions shape
    /// based on the detected [`Backend`].
    ///
    /// Every request passes the provider's shared admission gate first (see
    /// [`crate::pacing`]): it waits out a cool-down another request's 429
    /// recorded, any spacing a previous admission reserved, and the provider's
    /// concurrency cap — then holds its slot until the response headers arrive
    /// (or the call fails), and does not consume a retry attempt while waiting.
    /// Whichever provider this client targets has its own gate; a local one is
    /// never throttled. A 429 the stream delivers mid-body records the same
    /// shared cool-down as one returned over HTTP.
    ///
    /// Takes slices to avoid cloning the full history on every retry. The
    /// request body is serialized before any network I/O, so the borrow does
    /// not extend into the returned [`ChatStream`] future.
    pub async fn chat_stream(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolDef],
    ) -> Result<ChatStream> {
        let gate = self.provider_gate();
        // Held only for the request/response-headers phase: the gate caps and
        // paces requests, and a long stream must not sit on a slot that a
        // later request could use. Dropping the future (a cancelled turn)
        // drops the guard with it.
        let _admission = gate.acquire().await;
        match self.chat_stream_raw(messages, tools, &gate).await {
            Ok(stream) => {
                // A rate limit delivered inside a 200 is only visible as a
                // stream error, so the cool-down is recorded here, at the one
                // seam every backend's stream leaves through.
                let gate = std::sync::Arc::clone(&gate);
                let base_url = self.base_url.clone();
                Ok(Box::pin(stream.map(move |item| {
                    item.map_err(|error| {
                        gate.record_error(&error);
                        scrub_error(&base_url, error)
                    })
                })))
            }
            Err(error) => {
                gate.record_error(&error);
                Err(scrub_error(&self.base_url, error))
            }
        }
    }

    /// [`Self::chat_stream`] without the admission gate: the backend dispatch
    /// and response streaming for one request. `gate` is passed down so each
    /// backend reports the response's own rate-limit headers on arrival.
    async fn chat_stream_raw(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolDef],
        gate: &crate::ProviderGate,
    ) -> Result<ChatStream> {
        // Before anything is built or sent, and ahead of the backend split so
        // all three dialects answer identically.
        self.check_attachments(messages)?;
        // The native backends build, log, and send their own requests — see the
        // `log_wire` calls in `crate::anthropic` / `crate::codex`. Logging here
        // instead would only ever record a request that already succeeded.
        if self.backend == Backend::Anthropic {
            return crate::anthropic::chat_stream(
                &self.http,
                &self.rate_limits,
                gate,
                &self.base_url,
                self.api_key.as_deref(),
                &self.model,
                self.params
                    .max_tokens
                    .unwrap_or_else(|| self.anthropic_max_tokens()),
                self.effort.as_deref(),
                self.temperature,
                self.params.top_p,
                &self.params.stop,
                // `self.params.seed` is intentionally not passed: the native
                // Messages API has no determinism-seed equivalent.
                self.cache,
                self.cache_1h,
                &self.extra_headers,
                self.session_id.as_deref(),
                // `self.prompt_cache_key` is intentionally not passed: it is an
                // OpenAI parameter. The Messages API has no equivalent (its
                // caching is explicit, via the `cache_control` breakpoints the
                // `cache` argument above drives) and rejects unknown top-level
                // fields, so sending it here would be a 400.
                self.system_cache_split,
                messages,
                tools,
                self.timeouts,
            )
            .await;
        }
        if self.backend == Backend::Responses {
            return crate::codex::chat_stream(
                &self.http,
                &self.quota,
                gate,
                &self.base_url,
                self.api_key.as_deref(),
                &self.model,
                self.wire_effort(),
                self.temperature,
                self.params.top_p,
                self.params.max_tokens,
                // The Responses API takes the same `prompt_cache_key` as
                // chat-completions, at the top level — see
                // `Client::set_prompt_cache_key`.
                self.prompt_cache_key.as_deref(),
                self.responses_lite,
                self.chatgpt_plan,
                // `ChatGPT-Account-Id` rides here (set via `set_headers`);
                // `originator: hrdr` + `Authorization: Bearer` are added inside.
                &self.extra_headers,
                messages,
                tools,
                self.timeouts,
            )
            .await;
        }
        // Resolve the model before serializing: on the "whatever you serve"
        // sentinel this asks the endpoint once, so vLLM gets the name it
        // validates against instead of a placeholder it 404s.
        let model = self.wire_model().await;
        let request = self.request(model, messages, tools, true);
        // Fast path: `body_json` builds a `serde_json::Value` tree that reqwest
        // would serialize again. With no graft to apply (default cache mode, no
        // prompt-cache key, not DeepSeek) the tree is pure intermediate — the
        // request serializes straight to bytes, byte-identical to the Value
        // path's output (both are the same Serialize impl, compact).
        let body = if self.grafts_needed(&request.messages) {
            let json = self.body_json(&request);
            log_wire("request", || {
                serde_json::json!({
                    "url": display_endpoint(&self.url("chat/completions")),
                    "body": json,
                })
            });
            serde_json::to_vec(&json).context("serializing request")?
        } else {
            let bytes = serde_json::to_vec(&request).context("serializing request")?;
            log_wire("request", || {
                // The wire log wants a Value; re-parse the bytes only when the
                // log is actually live (it is off by default).
                serde_json::json!({
                    "url": display_endpoint(&self.url("chat/completions")),
                    "body": serde_json::from_slice::<serde_json::Value>(&bytes)
                        .unwrap_or_default(),
                })
            });
            bytes
        };
        let resp =
            super::timeouts::send_with_ttfb(self.post_bytes(body), self.timeouts.ttfb).await?;
        // The provider's own rate-limit headers pace this provider's gate
        // before the status is read: an exhausted window blocks on a 200 too.
        gate.record_response_headers(resp.headers());
        if !resp.status().is_success() {
            return Err(if self.opencode_go {
                self.opencode_go_error_from_response(resp).await
            } else {
                error_from_response(resp, &self.base_url).await
            });
        }

        // The response's own `Retry-After`, read before the body is consumed and
        // carried into every error the stream can end with, so a rate limit
        // delivered *mid-stream* still tells the retry loop how long to wait
        // (see `retry::retry_after_hint`). The header is uncommon on a 200 —
        // which is what a mid-stream error arrives inside — so this is right
        // when it is there rather than the usual rescue; the text scan in
        // `retry_after_hint` is what catches the common phrasing.
        let retry_after = retry_after_from_headers(resp.headers());
        let idle = self.timeouts.idle;
        let base_url = self.base_url.clone();
        let mut bytes = resp.bytes_stream();
        let stream = async_stream::try_stream! {
            // Feed raw byte chunks into the SSE decoder, which buffers per-line
            // and yields complete events on blank-line terminators.  Splitting
            // on 0x0A is safe for UTF-8: the byte never appears inside a
            // multi-byte sequence, so a codepoint split across chunks is
            // buffered whole and decoded only when its line is complete.
            let mut decoder = SseDecoder::new();
            loop {
                let (events, at_eof) = crate::sse::next_sse_events(
                    &mut decoder,
                    &mut bytes,
                    retry_after,
                    idle,
                )
                .await?;
                for ev in events {
                    let data = ev.data.trim();
                    if data.is_empty() {
                        continue;
                    }
                    log_wire("sse", || {
                        serde_json::json!({"data": scrub_text(&base_url, data.to_string())})
                    });
                    if data == "[DONE]" {
                        return;
                    }
                    // A mid-stream error object (`{"error":{"message":"..."}}`) would
                    // otherwise deserialize as an empty `ChatChunk` (every field is
                    // `#[serde(default)]`), silently swallowing the server's real
                    // error and letting the stream fall through to the generic
                    // "incomplete stream" retryable classification below. Surface it
                    // here instead, as a terminal (non-retryable) error carrying the
                    // server's message — mirrors the native Anthropic `"error"` event
                    // handling in `anthropic::map_event`. The `contains("\"error\"")`
                    // pre-check cannot miss a real error object (any `{"error": …}`
                    // payload contains that literal); a false positive in a content
                    // delta just takes this slower path with identical results, so
                    // the common case parses `data` straight into `ChatChunk`.
                    if data.contains("\"error\"") {
                        let value: serde_json::Value = serde_json::from_str(data)
                            .with_context(|| format!("decoding stream event: {}", quoted(&base_url, data)))?;
                        if let Some(err_obj) = value.get("error").filter(|e| !e.is_null()) {
                            let msg = err_obj
                                .get("message")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("unknown error");
                            // Gateways (OpenRouter, LiteLLM, …) deliver rate-limit and
                            // overload conditions as mid-stream error objects. Classify
                            // them Transient by code/type so the retry loop catches
                            // them, matching the native Anthropic path.
                            // Each field by itself: a vendor's own number in one
                            // says nothing about HTTP and must not hide the other.
                            let http = |key: &str| {
                                err_obj
                                    .get(key)
                                    .and_then(|n| n.as_u64().or_else(|| n.as_str()?.parse().ok()))
                                    .and_then(|n| u16::try_from(n).ok())
                                    .filter(|n| (400..=599).contains(n))
                            };
                            let code = http("code").or_else(|| http("status"));
                            let type_str = err_obj
                                .get("type")
                                .or_else(|| err_obj.get("code"))
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("");
                            let transient = code.map(classify_status)
                                == Some(ChatErrorKind::Transient)
                                || type_str.contains("rate_limit")
                                || type_str.contains("overloaded")
                                || type_str.contains("server_error");
                            // A spent quota/billing cap is terminal, whatever the
                            // embedded code says — `insufficient_quota` or a quota
                            // message must not ride the `code == 429` transient path.
                            // Any other refusal can quote the request, a tool named
                            // `billing` for one, so there the error itself has to say so.
                            let search_text = code.map_or_else(
                                || !type_str.contains("invalid_request"),
                                |code| classify_status(code) == ChatErrorKind::Transient,
                            );
                            let spent = if search_text {
                                crate::retry::is_usage_limit_text(&format!("{type_str} {msg}"))
                            } else {
                                crate::retry::is_spent_account_error(err_obj)
                            };
                            let kind = if spent {
                                ChatErrorKind::UsageLimit
                            } else if transient {
                                ChatErrorKind::Transient
                            } else {
                                ChatErrorKind::Other
                            };
                            // The type/code is part of the message so a caller —
                            // and the shared cool-down the stream wrapper
                            // records — can tell a rate limit from another
                            // transient error with the same bare wording.
                            let message = if type_str.is_empty() {
                                format!("mid-stream error: {msg}")
                            } else {
                                format!("mid-stream error ({type_str}): {msg}")
                            };
                            let error = ChatError {
                                status: code,
                                retry_after,
                                kind,
                                message,
                            };
                            Err(scrub_then_cut(&base_url, error, truncate_error_text))?;
                        }
                        let parsed: ChatChunk = serde_json::from_value(value)
                            .with_context(|| format!("decoding stream event: {}", quoted(&base_url, data)))?;
                        yield parsed;
                    } else {
                        let parsed: ChatChunk = serde_json::from_str(data)
                            .with_context(|| format!("decoding stream event: {}", quoted(&base_url, data)))?;
                        yield parsed;
                    }
                }
                if at_eof {
                    break;
                }
            }
            // Reaching here means the byte stream closed without the [DONE]
            // sentinel — truncated response or network drop. Classify as
            // transient so the agent retry loop can re-request.
            Err(ChatError {
                status: None,
                retry_after,
                kind: ChatErrorKind::Transient,
                message: "incomplete stream: OpenAI stream ended without [DONE] \
                          (partial response, safe to retry)"
                    .to_string(),
            })?;
        };
        Ok(Box::pin(stream))
    }
}
