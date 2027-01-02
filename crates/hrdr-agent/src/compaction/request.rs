//! The summary request: one silent, accounted model call.

use anyhow::{
    Result,
    bail,
};
use hrdr_llm::ToolDef;

use super::estimate::estimate_tokens_in_tools;
use crate::chatgpt_plan::open_stream;
use crate::chatgpt_sign_in::ChatGptSignIn;
use crate::{
    Agent,
    AgentEvent,
    ChatMessage,
    drain_stream,
};

impl Agent {
    /// Run one request to completion, returning the assistant message the model
    /// streamed back and what the call was billed. Silent: the shared
    /// [`drain_stream`] gets a no-op event sink.
    ///
    /// The whole message, not just its text, because the caller has to see
    /// whether the model called a tool — [`Agent::compact`] sends the session's
    /// `tools[]` for the prefix cache and must never execute what comes back.
    ///
    /// A parameter this endpoint rejects is dropped and the request retried,
    /// through the same [`Agent::drop_unsupported_param`] the turn path uses.
    /// The loop terminates because each rejection can be honoured once: a
    /// parameter already dropped makes the helper return `false` and the error
    /// propagate. No other 400 is retried here.
    pub(super) async fn plain_completion<F: FnMut(AgentEvent)>(
        &mut self,
        mut req: Vec<ChatMessage>,
        defs: &[ToolDef],
        on_event: &mut F,
    ) -> Result<(ChatMessage, crate::usage::CallSpend)> {
        // Compaction can run before any normal turn (notably `/compact` after
        // resuming a process), so it cannot rely on `connect_stream` having
        // refreshed and injected ChatGPT OAuth. Do it at the actual request
        // boundary, after every no-op compaction exit and before cloning the
        // client. The non-OAuth branch also retains the shared helper's stale
        // account-header cleanup semantics.
        self.refresh_oauth_if_needed().await;
        loop {
            // NOTHING about the request parameters is overridden, and that is
            // the point: the compaction call has to be byte-identical to an
            // ordinary turn or the prefix cache [`Agent::compact`] exists to hit
            // is gone. Anthropic's invalidation table puts `output_config.effort`
            // and the `thinking` config in the same class as `tool_choice` —
            // each "always invalidates message blocks", and on models that
            // render the config ahead of them, `tools` and `system` too.
            //
            // `max_tokens` is not on that table itself, and this call used to cap
            // it as a runaway-summarizer guard. That guard was removed because on
            // the MANUAL thinking dialect the cap was not neutral: `thinking_budget`
            // in `hrdr-llm`'s Anthropic backend derives `thinking.budget_tokens`
            // from `max_tokens`, so capping the output rewrote the thinking block
            // and cost the cache on every one of those models. The summarizer now
            // runs with the session's own allowance, which is what makes the
            // request identical; a summary that runs to that limit is still
            // refused rather than accepted truncated, below.
            let client = self.client.clone();
            let output_cap = client.params().max_tokens;
            let plan = self.plan_sign_in()?;
            match self
                .plain_completion_inner(&client, plan.as_ref(), &req, defs, output_cap, on_event)
                .await
            {
                Err(error) if self.drop_unsupported_param(&error) => continue,
                Err(error) if self.drop_unreadable_reasoning(&error, &mut req) => continue,
                result => return result,
            }
        }
    }

    async fn plain_completion_inner<F: FnMut(AgentEvent)>(
        &mut self,
        client: &hrdr_llm::Client,
        plan: Option<&ChatGptSignIn>,
        req: &[ChatMessage],
        defs: &[ToolDef],
        output_cap: Option<u32>,
        on_event: &mut F,
    ) -> Result<(ChatMessage, crate::usage::CallSpend)> {
        self.last_request_at = Some(std::time::Instant::now());
        let mut stream = open_stream(plan, &self.plan_account, client, req, defs).await?;
        // The stream's own sink is a no-op — the summary's text is not the
        // user's to read — but the round is TIMED like any other, because its
        // tokens are reported below and throughput measured over tokens with
        // no time against them is not throughput.
        let drained = drain_stream(&mut stream, &mut |_| {}).await?;
        let acc = drained.acc;
        // The compaction request carries the session's own `tools[]` — the same
        // surface a normal round pays for, and the same estimate when the server
        // reports no usage.
        let spend = self
            .account_usage(&acc, estimate_tokens_in_tools(defs))
            .await;
        // Emitted per ATTEMPT, not once per compaction. A retry after the model
        // answered with a tool call is a billed call like any other, and the
        // counters have to see it or they under-report exactly when compaction
        // cost most.
        let reasoning_tokens = acc.usage.as_ref().and_then(|u| u.reasoning_tokens());
        self.record_usage_ledger(
            spend.prompt_tokens,
            spend.completion_tokens,
            spend.cached_prompt_tokens,
            spend.cache_creation_tokens,
            reasoning_tokens,
            spend.cost_usd,
        );
        on_event(AgentEvent::Usage {
            prompt_tokens: spend.prompt_tokens,
            completion_tokens: spend.completion_tokens,
            decode_ms: drained.decode.as_millis().min(u32::MAX as u128) as u32,
            cached_prompt_tokens: spend.cached_prompt_tokens,
            cache_creation_tokens: spend.cache_creation_tokens,
            reasoning_tokens,
            cost_usd: spend.cost_usd,
            session_cost_usd: spend.session_cost_usd,
            cost_partial: self.session_cost_partial(),
            rate_limits: spend.rate_limits,
            quota: spend.quota.clone(),
        });
        // A summary cut off at the output cap is the one truncation that must
        // never be accepted quietly: this text REPLACES the conversation, so
        // half of it is not a degraded answer but a permanently missing half of
        // the session — and it would read as complete to every later turn.
        // Refusing leaves the real history in place, which is recoverable.
        if acc.truncated() {
            if let Some(output_cap) = output_cap {
                bail!(
                    "the summary was cut off at the output limit ({output_cap} tokens) — \
                     refusing to replace the conversation with a partial summary"
                );
            }
            bail!(
                "the uncapped summary ended at the model's output limit — refusing to replace \
                 the conversation with a partial summary"
            );
        }
        Ok((acc.into_message(), spend))
    }
}
