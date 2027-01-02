//! One model request: connecting, draining the stream, and recovering from what fails.

use super::*;
use crate::chatgpt_plan::{
    TokenRefreshFailed,
    open_stream,
};

/// Drain a chat stream into an [`Accumulator`], emitting `Reasoning` and `Text`
/// deltas as they arrive. Shared by the turn loop, the budget-exhausted wrap-up
/// round, and (with a no-op sink) the one-off compaction call.
///
/// Also times the round's generation window — see [`Drained::decode`].
pub(crate) async fn drain_stream<F: FnMut(AgentEvent)>(
    stream: &mut ChatStream,
    on_event: &mut F,
) -> Result<Drained> {
    let mut acc = Accumulator::new();
    // First chunk that carried a payload of *any* kind. Not `first_token_at`
    // from the events: a round whose whole output is one tool call streams only
    // `input_json_delta`s, which are accumulated silently and would leave this
    // round timed at zero.
    let mut first_payload: Option<std::time::Instant> = None;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if first_payload.is_none() && chunk_has_payload(&chunk) {
            first_payload = Some(std::time::Instant::now());
        }
        // Empty deltas are dropped rather than forwarded, in BOTH directions.
        // Servers do send them: a Qwen3-style backend keeps emitting
        // `reasoning_content: ""` on every content chunk once it stops thinking
        // (and `content: ""` while it is still thinking), where other providers
        // omit the field entirely. Either one, forwarded, silently shreds the
        // transcript — the frontend only merges a delta into the previous entry
        // when that entry is the matching kind, so an empty event of the *other*
        // kind lands in between and forces a new block per chunk. An empty
        // `Text` also closes the open reasoning block, fragmenting reasoning the
        // same way. Both render as nothing, so the only visible symptom is one
        // `#N assistant` header per token group.
        //
        // `acc.push` is still called for every chunk — it accumulates content
        // and tool-call fragments; only the *event* is suppressed. Its error
        // (the accumulated reply past the byte budget) ends the stream exactly
        // like the SSE-overflow error would.
        acc.absorb(&chunk)?;
        // The chunk is ours: its deltas move into the events rather than being
        // copied once more per token. Reasoning first, as it streams first.
        if let Some(choice) = chunk.choices.into_iter().next() {
            if let Some(reasoning) = choice.delta.reasoning_content
                && !reasoning.is_empty()
            {
                on_event(AgentEvent::Reasoning(reasoning));
            }
            if let Some(text) = choice.delta.content
                && !text.is_empty()
            {
                on_event(AgentEvent::Text(text));
            }
        }
    }
    Ok(Drained {
        decode: first_payload
            .map(|t| t.elapsed())
            .unwrap_or(std::time::Duration::ZERO),
        acc,
    })
}

/// One drained round: what the model produced, and how long it took to produce
/// it.
pub(crate) struct Drained {
    pub acc: Accumulator,
    /// From the round's first streamed payload byte to the end of its stream —
    /// generation time, with the prefill wait ahead of it excluded. Zero for a
    /// round that streamed nothing at all.
    pub decode: std::time::Duration,
}

/// Which view of `self.messages` a round sends. It is a *view*, rebuilt per
/// connection attempt, rather than a swap of the field: overflow recovery
/// compacts `self.messages`, and it has to compact the canonical history — the
/// one with the tool protocol intact — or the retry would flatten a history
/// that had already lost its tool_use/tool_result pairing.
#[derive(Clone, Copy)]
pub(super) enum RequestHistory {
    /// Send `self.messages` as-is.
    Canonical,
    /// Send [`flatten_tool_protocol`]'s output: the forced wrap-up round carries
    /// no `tools` definition, and backends 400 on tool blocks without one.
    ProtocolFree,
}

/// Whether a chunk carried any of the model's output, as opposed to being the
/// trailing usage-only chunk (or a keep-alive, or one of the empty deltas a
/// Qwen3-style backend sprays). Tool-call fragments count: they are output the
/// model had to generate, and for many rounds they are all of it.
fn chunk_has_payload(chunk: &hrdr_llm::ChatChunk) -> bool {
    chunk.choices.first().is_some_and(|c| {
        c.delta
            .content
            .as_ref()
            .is_some_and(|text| !text.is_empty())
            || c.delta
                .reasoning_content
                .as_ref()
                .is_some_and(|r| !r.is_empty())
            || c.delta.tool_calls.as_ref().is_some_and(|c| !c.is_empty())
    })
}

impl Agent {
    /// Recover one context overflow per turn, regardless of whether the provider
    /// rejected the request while connecting or reported failure in the stream.
    /// Returns `true` only when compaction shrank history and the caller should
    /// retry without spending its transient [`RetryBudget`].
    async fn recover_context_overflow<F: FnMut(AgentEvent)>(
        &mut self,
        error: &anyhow::Error,
        overflow_compacted: &mut bool,
        on_event: &mut F,
    ) -> Result<bool> {
        if !is_context_overflow(error) || *overflow_compacted || self.messages.len() <= 2 {
            return Ok(false);
        }
        on_event(AgentEvent::Notice(
            "context window exceeded — compacting and retrying".to_string(),
        ));
        let report = self
            .compact(hrdr_llm::CompactionReason::ContextOverflow, None, on_event)
            .await?;
        *overflow_compacted = true;
        if !report.shrank() {
            bail!(
                "context window exceeded and the current turn is too large to compact \
                 ({} messages, nothing left to shrink) — {error}",
                report.after
            );
        }
        // What the rescue itself cost, and how much of it the prefix cache
        // absorbed — the notice above fired before the call and could not know.
        on_event(AgentEvent::Notice(report.notice()));
        Ok(true)
    }

    /// Recover from this endpoint rejecting an optional request parameter, by
    /// dropping it and reporting `true` so the caller retries the same request
    /// without it. `false` for every other error — including a second rejection
    /// of a parameter already dropped, which is what bounds the caller's loop.
    ///
    /// **Session-wide and one-way.** Re-probing a parameter the server has
    /// already refused cannot discover anything new and buys another guaranteed
    /// 400, so the drop outlives the request that provoked it — and outlives the
    /// *compaction* that provoked it, which is why this lives on the agent
    /// rather than in a `&mut bool` threaded through one summarization.
    ///
    /// The user is told, because the parameter may be one they configured and
    /// this silently changes what their setting does. The notice goes on
    /// `pending_notices` rather than to a sink parameter: `compact` is
    /// deliberately silent and has none to offer, and queueing means the one
    /// caller that *does* have a sink still delivers it immediately — the drain
    /// at the top of [`Self::connect_stream`] runs on the retry this returns
    /// `true` for.
    pub(crate) fn drop_unsupported_param(&mut self, error: &anyhow::Error) -> bool {
        let Some(param) = hrdr_llm::unsupported_param(error) else {
            return false;
        };
        if self.unsupported_params.contains(&param) {
            return false;
        }
        self.unsupported_params.push(param);
        self.client.clear_unsupported_param(param);
        self.pending_notices.push(format!(
            "this endpoint rejected `{}` — dropping it for the rest of the session",
            param.as_str()
        ));
        true
    }

    /// Stream one assistant turn, retrying both the connect and any transient
    /// mid-stream failure with the same backoff the connect path uses. A failed
    /// `drain_stream` appends nothing to history, so a clean re-request is safe
    /// — the one exception is [`Self::recover_context_overflow`], which shrinks
    /// history on purpose and is why the retry re-reads `self.messages` rather
    /// than resending a request view captured before the failure.
    ///
    /// **The round is the unit the retry budget is measured in.** Connecting and
    /// draining are two ways for one request to fail, so they share the single
    /// [`RetryBudget`] created here, threaded into [`Self::connect_stream`].
    /// They used to hold a budget each — 3 drain retries wrapped around 4
    /// connect retries — and because the connect loop restarted on every pass of
    /// the drain loop, its allowance was handed back out four times: one round
    /// could issue 20 requests, a number neither constant named. Anything added
    /// to this loop later must take `budget` too, not open its own.
    pub(super) async fn connect_and_drain<F: FnMut(AgentEvent)>(
        &mut self,
        defs: &[ToolDef],
        history: RequestHistory,
        overflow_compacted: &mut bool,
        on_event: &mut F,
    ) -> Result<Drained> {
        let mut budget = RetryBudget::new(self.retry_policy);
        loop {
            let mut stream = self
                .connect_stream(defs, history, overflow_compacted, &mut budget, on_event)
                .await?;
            // The model has the notes from here on, however the reply ends.
            self.mark_notes_carried();
            match drain_stream(&mut stream, on_event).await {
                // Only the round that actually streamed is timed: the retried
                // attempts and the backoff between them are not generation.
                Ok(drained) => return Ok(drained),
                Err(e) => {
                    if self
                        .recover_context_overflow(&e, overflow_compacted, on_event)
                        .await?
                    {
                        continue;
                    }
                    if self.drop_unsupported_param(&e)
                        || self.drop_unreadable_reasoning(&e, &mut [])
                    {
                        continue;
                    }
                    let retried = budget
                        .retry(&e, &mut |a: RetryAttempt| {
                            on_event(AgentEvent::Retry(RetryNotice::new("stream interrupted", a)));
                        })
                        .await;
                    if !retried {
                        return Err(e);
                    }
                }
            }
        }
    }

    /// Before a request, inject fresh OAuth credentials for trusted ChatGPT, or
    /// strip any stale OAuth state when this is not ChatGPT.
    ///
    /// The gate is [`ResolvedModel::is_codex_oauth`] — the trusted kind AND the
    /// canonical endpoint, one definition — so a custom shadow, or a ChatGPT
    /// identity anywhere else, never receives the bearer/account header. On the
    /// non-ChatGPT path
    /// the resolved provider's own headers are restored (dropping any
    /// `ChatGPT-Account-Id` left over from a prior ChatGPT turn); the API key is
    /// left untouched (it is the key provider's real credential).
    pub(crate) async fn refresh_oauth_if_needed(&mut self) {
        if !self.resolved.is_codex_oauth() {
            // Defensive: ensure no stale bearer/account header survives a switch
            // away from ChatGPT. Idempotent for a steady-state key provider.
            if self.client.extra_headers_contains("ChatGPT-Account-Id") {
                self.client.set_headers(self.resolved.headers().to_vec());
            }
            return;
        }
        // A failed refresh leaves the previous state untouched; the authenticated
        // catalog/health path surfaces a genuine auth warning.
        if let Ok(access) =
            oauth::coordinated_oauth_access(self.resolved.kind(), self.resolved.base_url()).await
        {
            self.client.set_api_key(Some(access.access));
            let mut headers = self.resolved.headers().to_vec();
            if let Some(id) = access.account_id {
                headers.push(("ChatGPT-Account-Id".to_string(), id));
            }
            self.client.set_headers(headers);
        }
    }

    /// Open a chat stream, retrying transient network/server errors with
    /// exponential backoff and auto-compacting once on a context-length
    /// overflow. Emits an `AgentEvent::Retry` for each retried attempt.
    ///
    /// `budget` belongs to the caller's round, not to this function — see
    /// [`Self::connect_and_drain`] for why it must not create its own.
    async fn connect_stream<F: FnMut(AgentEvent)>(
        &mut self,
        defs: &[ToolDef],
        history: RequestHistory,
        overflow_compacted: &mut bool,
        budget: &mut RetryBudget,
        on_event: &mut F,
    ) -> Result<ChatStream> {
        self.refresh_oauth_if_needed().await;
        let plan = self.plan_sign_in()?;
        loop {
            // Deliver anything queued since the last turn started — in practice
            // a parameter this endpoint refused, dropped either by the retry
            // that lands here or by a summarizer call, which has no sink of its
            // own (see `drop_unsupported_param`).
            for notice in self.take_pending_notices() {
                on_event(AgentEvent::Notice(notice));
            }
            let flattened = match history {
                RequestHistory::Canonical => None,
                RequestHistory::ProtocolFree => Some(flatten_tool_protocol(&self.messages)),
            };
            let messages = flattened.as_deref().unwrap_or(&self.messages);
            self.last_request_at = Some(std::time::Instant::now());
            let sent = open_stream(
                plan.as_ref(),
                &self.plan_account,
                &self.client,
                messages,
                defs,
            )
            .await;
            match sent {
                Ok(stream) => return Ok(stream),
                Err(e) => {
                    if self
                        .recover_context_overflow(&e, overflow_compacted, on_event)
                        .await?
                    {
                        continue;
                    }
                    if self.drop_unsupported_param(&e)
                        || self.drop_unreadable_reasoning(&e, &mut [])
                    {
                        continue;
                    }
                    // Transient network/server error → backoff and retry (the
                    // driver honours a server `Retry-After` over its own
                    // schedule). The overflow recovery above `continue`s
                    // *without* touching `budget`: a compaction is not a retry
                    // of the same request, it is a different, smaller one, and
                    // charging it here would cost the round a network retry it
                    // may still need.
                    if budget
                        .retry(&e, &mut |a: RetryAttempt| {
                            on_event(AgentEvent::Retry(RetryNotice::new(
                                retry_cause_label(&e, self.client.base_url()),
                                a,
                            )));
                        })
                        .await
                    {
                        continue;
                    }
                    // No `Usage` follows a call that failed, so the quota the
                    // refusal itself reported (an OpenCode Go 429 naming the
                    // limit it spent) travels on its own event.
                    on_event(AgentEvent::Quota(
                        self.client.quota_report().map(std::sync::Arc::new),
                    ));
                    return Err(e);
                }
            }
        }
    }
}

/// Short human label for a retry cause, used as the cause `AgentEvent::Retry`
/// carries.
///
/// A failure with no HTTP status is one the client never got an answer to, so
/// the label names the endpoint it could not reach: a first message against a
/// server that is not listening retries for minutes, and the address is what
/// says which server that is.
fn retry_cause_label(err: &anyhow::Error, endpoint: &str) -> std::borrow::Cow<'static, str> {
    if let Some(ce) = err.downcast_ref::<hrdr_llm::ChatError>()
        && ce.kind == hrdr_llm::ChatErrorKind::Timeout
    {
        return std::borrow::Cow::Borrowed("stream timeout");
    }
    let status = err
        .downcast_ref::<hrdr_llm::ChatError>()
        .and_then(|ce| ce.status);
    if err.downcast_ref::<TokenRefreshFailed>().is_some() {
        return match status {
            Some(code) => format!("ChatGPT token refresh failed (HTTP {code})").into(),
            None => "ChatGPT token refresh failed".into(),
        };
    }
    match status {
        Some(429) => std::borrow::Cow::Borrowed("rate limited (HTTP 429)"),
        Some(408) => std::borrow::Cow::Borrowed("request timeout (HTTP 408)"),
        Some(code @ 500..=599) => std::borrow::Cow::Owned(format!("server error (HTTP {code})")),
        Some(code) => std::borrow::Cow::Owned(format!("HTTP {code}")),
        None => std::borrow::Cow::Owned(format!(
            "network error at {}",
            hrdr_llm::display_endpoint(endpoint)
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hrdr_llm::{
        ChatChunk,
        ChatError,
        ChatErrorKind,
        ChunkChoice,
        Delta,
    };

    fn chat_error(status: Option<u16>) -> anyhow::Error {
        anyhow::Error::new(ChatError {
            status,
            retry_after: None,
            kind: ChatErrorKind::Transient,
            message: "boom".to_string(),
        })
    }

    #[test]
    fn retry_cause_label_describes_http_and_transport_errors() {
        assert_eq!(
            retry_cause_label(&chat_error(Some(429)), "http://127.0.0.1:8080/v1"),
            "rate limited (HTTP 429)"
        );
        assert_eq!(
            retry_cause_label(&chat_error(Some(408)), "http://127.0.0.1:8080/v1"),
            "request timeout (HTTP 408)"
        );
        assert_eq!(
            retry_cause_label(&chat_error(Some(503)), "http://127.0.0.1:8080/v1"),
            "server error (HTTP 503)"
        );
        assert_eq!(
            retry_cause_label(&chat_error(Some(418)), "http://127.0.0.1:8080/v1"),
            "HTTP 418"
        );
        assert_eq!(
            retry_cause_label(&chat_error(None), "http://127.0.0.1:8080/v1"),
            "network error at http://127.0.0.1:8080/v1"
        );
        assert_eq!(
            retry_cause_label(
                &anyhow::anyhow!("connection reset by peer"),
                "http://127.0.0.1:8080/v1"
            ),
            "network error at http://127.0.0.1:8080/v1"
        );
    }

    #[test]
    fn retry_cause_label_leaves_the_endpoints_credentials_out() {
        let url = "http://fake-user:fake-pass@127.0.0.1:8080/v1?key=fake-query-key";
        assert_eq!(
            retry_cause_label(&chat_error(None), url),
            "network error at http://127.0.0.1:8080/v1"
        );
    }

    #[test]
    fn retry_cause_label_names_stream_timeouts() {
        let timeout = anyhow::Error::new(ChatError {
            status: None,
            retry_after: None,
            kind: ChatErrorKind::Timeout,
            message: "stream timed out: no data for 60s mid-response".to_string(),
        });
        assert_eq!(
            retry_cause_label(&timeout, "http://127.0.0.1:8080/v1"),
            "stream timeout"
        );
    }

    fn chunk(content: Option<&str>, reasoning: Option<&str>) -> ChatChunk {
        ChatChunk {
            choices: vec![ChunkChoice {
                delta: Delta {
                    content: content.map(str::to_string),
                    reasoning_content: reasoning.map(str::to_string),
                    tool_calls: None,
                },
                finish_reason: None,
            }],
            usage: None,
            anthropic_thinking_blocks: vec![],
            responses_reasoning_items: vec![],
        }
    }

    async fn events_for(chunks: Vec<ChatChunk>) -> (Vec<AgentEvent>, Accumulator) {
        let (events, drained) = drain(chunks).await;
        (events, drained.acc)
    }

    async fn drain(chunks: Vec<ChatChunk>) -> (Vec<AgentEvent>, Drained) {
        let mut stream: ChatStream =
            Box::pin(futures_util::stream::iter(chunks.into_iter().map(Ok)));
        let mut seen = Vec::new();
        let drained = drain_stream(&mut stream, &mut |ev| seen.push(ev))
            .await
            .unwrap();
        (seen, drained)
    }

    fn tool_chunk(args: &str) -> ChatChunk {
        ChatChunk {
            choices: vec![ChunkChoice {
                delta: Delta {
                    content: None,
                    reasoning_content: None,
                    tool_calls: Some(vec![hrdr_llm::ToolCallDelta {
                        index: 0,
                        id: Some("c1".into()),
                        function: Some(hrdr_llm::FunctionDelta {
                            name: Some("write".into()),
                            arguments: Some(args.to_string()),
                        }),
                    }]),
                },
                finish_reason: None,
            }],
            usage: None,
            anthropic_thinking_blocks: vec![],
            responses_reasoning_items: vec![],
        }
    }

    /// A round that streams only tool-call arguments emits no `Text` and no
    /// `Reasoning` — the events a clock could hang off — yet the model spent
    /// that whole round generating. The stream is where those fragments are
    /// visible, so the stream is where the round gets timed.
    #[tokio::test]
    async fn a_tool_call_only_round_is_still_timed() {
        let (events, drained) = drain(vec![tool_chunk("{\"path\":"), tool_chunk("\"x\"}")]).await;
        assert!(
            events.is_empty(),
            "nothing to render, which is exactly the trap: {events:?}"
        );
        assert!(
            drained.decode > std::time::Duration::ZERO,
            "but the round is timed all the same"
        );
    }

    /// The usage-only trailing chunk is not output, so it must not open the
    /// generation window — a round that streamed nothing has no window at all.
    #[tokio::test]
    async fn a_round_that_streams_nothing_is_timed_at_zero() {
        let (_, drained) = drain(vec![chunk(Some(""), Some(""))]).await;
        assert_eq!(drained.decode, std::time::Duration::ZERO);
    }

    #[tokio::test]
    async fn alternate_reasoning_spelling_reaches_reasoning_events() {
        let chunk: ChatChunk = serde_json::from_str(
            r#"{"choices":[{"delta":{"reasoning":"thought","content":"answer"}}]}"#,
        )
        .unwrap();

        let (events, acc) = events_for(vec![chunk]).await;
        let reasoning: Vec<&str> = events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::Reasoning(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        let text: Vec<&str> = events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(reasoning, ["thought"]);
        assert_eq!(text, ["answer"]);
        assert_eq!(
            acc.into_message().reasoning_content.as_deref(),
            Some("thought")
        );
    }

    /// An empty delta is dropped rather than forwarded — in both directions.
    ///
    /// Regression: a Qwen3-style backend keeps emitting `reasoning_content: ""`
    /// on every content chunk once it stops thinking, and `content: ""` while it
    /// is still thinking. Providers that omit the field deserialize to `None` and
    /// never reach here. Forwarded, each empty event lands between two deltas of
    /// the *other* kind, and the frontend only merges into the previous entry
    /// when it is the matching kind — so the reply came out as one
    /// `#N assistant` header per token group, with reasoning shredded the same
    /// way. Both empties render as nothing, so the split was the only symptom.
    #[tokio::test]
    async fn empty_deltas_are_not_forwarded_as_events() {
        let (events, _) = events_for(vec![
            chunk(None, Some("thinking")),
            chunk(Some(""), None), // must not close the reasoning block
            chunk(None, Some(" harder")),
            chunk(Some("answer"), Some("")), // empty reasoning must not split text
            chunk(Some(" more"), Some("")),
        ])
        .await;

        let reasoning: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::Reasoning(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        let text: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();

        assert_eq!(
            reasoning,
            vec!["thinking", " harder"],
            "no empty reasoning event may be forwarded"
        );
        assert_eq!(
            text,
            vec!["answer", " more"],
            "no empty text event may be forwarded"
        );
    }

    /// Suppressing the *event* must not suppress accumulation: `acc.push` still
    /// runs for every chunk, so the assembled reply is unaffected.
    #[tokio::test]
    async fn empty_deltas_still_accumulate_into_the_final_message() {
        let (_, acc) = events_for(vec![
            chunk(Some("hello"), Some("")),
            chunk(Some(""), None),
            chunk(Some(" world"), Some("")),
        ])
        .await;
        assert_eq!(acc.into_message().content.as_deref(), Some("hello world"));
    }
}
