//! Session cost tracking and budget enforcement — extracted from [`Agent`] into
//! its own module to keep `lib.rs` manageable.
//!
//! Every method here is `impl super::Agent` — they live on the agent directly
//! because they access agent-private state (the shared cost counter, the
//! price-card memo, the max-cost cap, and the message buffer).

use anyhow::Result;
use hrdr_llm::Accumulator;

use crate::model_ref::catalog_provider_key;
use crate::{
    Agent,
    estimate_tokens,
    estimate_tokens_in_messages,
};

/// The session's estimated spend has reached its `max_cost` cap.
///
/// Typed rather than a bare message so the frontend can classify the run's
/// failure without matching text. The message formats both amounts with the
/// status line's [`crate::fmt_cost`], so a sub-cent cap keeps its precision.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BudgetCapReached {
    /// Estimated USD spent so far (this session, including sub-agents).
    pub spent_usd: f64,
    /// The configured cap in USD.
    pub cap_usd: f64,
}

impl std::fmt::Display for BudgetCapReached {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "cost budget exhausted: est. {} ≥ cap {}",
            crate::fmt_cost(self.spent_usd),
            crate::fmt_cost(self.cap_usd)
        )
    }
}

impl std::error::Error for BudgetCapReached {}

/// A `max_cost` run on a model whose calls the catalog cannot price, so the
/// cap could not be enforced.
///
/// Typed so a caller can classify this as a configuration/usage error rather
/// than a provider failure, without matching the message text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnpricedBudgetRefusal {
    /// The unpriced model that was about to run.
    pub model: String,
}

impl std::fmt::Display for UnpricedBudgetRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "cost budget cannot be enforced for unpriced model {}; \
             remove max_cost, pass --allow-unpriced, or choose a priced model",
            self.model
        )
    }
}

impl std::error::Error for UnpricedBudgetRefusal {}

/// Whether a price card prices every call at zero. Zero is valid — free and
/// local models — so it is not treated as unpriced, but `max_cost` can never
/// trigger on it.
fn rates_are_zero(rates: &hrdr_llm::catalog::ModelCost) -> bool {
    rates.input == 0.0
        && rates.output == 0.0
        && rates.cache_read.unwrap_or(0.0) == 0.0
        && rates.cache_write.unwrap_or(0.0) == 0.0
}

/// The one-line notice a capped run owes when `max_cost` cannot bound the
/// model: it is unpriced and `allow_unpriced` lets its calls run uncounted, or
/// its catalog price is zero so the cap can never trigger.
pub(crate) fn budget_unenforceable_notice(model: &str) -> String {
    format!(
        "cost budget: max_cost cannot be applied to this model ({model}) — its catalog price is \
         $0 or unknown"
    )
}

/// The one-line notice a capped metered ACP run owes when `max_cost` cannot
/// bound it: the agent does not report USD cost, so the cap is unenforceable.
pub(crate) fn acp_budget_unenforceable_notice(model: &str) -> String {
    format!(
        "cost budget: max_cost cannot be applied to this ACP model ({model}) — the agent does \
         not report USD cost"
    )
}

/// Whether `cap` is a valid `max_cost`: finite and non-negative.
pub fn valid_max_cost(cap: f64) -> bool {
    cap.is_finite() && cap >= 0.0
}

/// A saved spend total is trusted only when it is finite and non-negative; a
/// corrupted figure starts at zero with the total marked partial.
pub fn trusted_spend(cost_usd: f64, cost_partial: bool) -> (f64, bool) {
    if cost_usd.is_finite() && cost_usd >= 0.0 {
        (cost_usd, cost_partial)
    } else {
        (0.0, true)
    }
}

impl Agent {
    /// The current `(provider, model)` price card from the models.dev
    /// catalog, memoized per pair — the inner `None` remembers an unpriced
    /// model (a local server) so the catalog isn't re-read every call. The
    /// catalog only returns a card whose rates are all usable, so the memo
    /// holds usable cards only.
    async fn current_cost_rates(&mut self) -> Option<hrdr_llm::catalog::ModelCost> {
        let key = self.resolved.reference().clone();
        if self.cost_rates.as_ref().map(|(k, _)| k) != Some(&key) {
            // The catalog's namespace, not the app's — see `catalog_provider_key`.
            let rates = hrdr_llm::catalog::model_cost(
                catalog_provider_key(Some(key.provider().as_str())).as_deref(),
                key.model(),
            )
            .await;
            self.cost_rates = Some((key, rates));
        }
        self.cost_rates.as_ref().and_then(|(_, r)| *r)
    }

    /// Estimated USD spent this session: every model call, including delegated
    /// sub-agents'. Estimates come from the models.dev catalog; unpriced
    /// models (local servers) count as $0.
    pub fn session_cost(&self) -> f64 {
        *self.cost_total.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Whether [`session_cost`](Self::session_cost) is only a floor: some call
    /// this session (this agent's or a sub-agent's) ran on an unpriced model
    /// and was excluded from the total — under
    /// [`AgentConfig::allow_unpriced`](crate::AgentConfig::allow_unpriced), or
    /// a turn of a metered ACP agent that reported no USD cost. A frontend
    /// that shows the total must flag it (`≥ $X`) when this is set.
    pub fn session_cost_partial(&self) -> bool {
        self.cost_partial.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Zero the session cost counter (session reset — the counter tracks the
    /// *session*, not the process).
    ///
    /// Clears the partial flag with it: the unpriced call that set it belonged
    /// to the conversation being thrown away, and a latch that outlives its
    /// total renders a brand-new fully-priced conversation as `≥ $X` forever
    /// (the frontend tally latches on the flag the agent reports). Only the
    /// *reset* clears it — [`set_session_cost`](Self::set_session_cost) seeds a
    /// resumed conversation, whose restored total is still as partial as it was
    /// when it was saved. Clearing the shared `Arc` here is safe because the one
    /// caller, [`Agent::clear`](crate::Agent::clear), aborts background
    /// sub-agents before it.
    pub fn reset_session_cost(&self) {
        self.set_session_cost(0.0);
        self.cost_partial
            .store(false, std::sync::atomic::Ordering::Relaxed);
    }

    /// Seed the cost counter — a resumed conversation has already spent something,
    /// so the agent counts on from there.
    ///
    /// A negative or non-finite figure (a corrupted session file) starts the
    /// session at 0 and marks the total partial instead of poisoning the
    /// counter and the cap.
    ///
    /// The agent reports this total with every `Usage` event, and that is what the
    /// counters show. A frontend adding a saved base on top of the agent's figure
    /// would be keeping a second, divergent tally of the same number.
    pub fn set_session_cost(&self, usd: f64) {
        let (usd, partial) = trusted_spend(usd, self.session_cost_partial());
        self.cost_partial
            .store(partial, std::sync::atomic::Ordering::Relaxed);
        *self.cost_total.lock().unwrap_or_else(|p| p.into_inner()) = usd;
    }

    /// Check the per-session cost budget before issuing a model call.
    ///
    /// Returns an error when:
    /// - The cap has been reached (`cost_total ≥ max_cost`).
    /// - The cap is set but the current model has no price in the catalog — or
    ///   its catalog price carries an unusable rate, which counts as unpriced —
    ///   and
    ///   [`AgentConfig::allow_unpriced`](crate::AgentConfig::allow_unpriced) is
    ///   not set.
    ///
    /// Under `allow_unpriced` an unpriced call proceeds uncounted, and a
    /// zero-priced model is always valid (free or local), but either way a
    /// capped run says once that the cap cannot be applied to the model.
    ///
    /// The cap-exhausted check runs first and is model-agnostic: once priced
    /// usage reaches the cap, the run stops whatever model is next in force.
    pub(crate) async fn budget_preflight(&mut self) -> Result<()> {
        self.budget_cap_check()?;
        if self.max_cost.is_none() {
            return Ok(());
        }
        let model = self.resolved.reference().to_string();
        match self.current_cost_rates().await {
            None if !self.allow_unpriced => Err(UnpricedBudgetRefusal { model }.into()),
            None => {
                self.announce(budget_unenforceable_notice(&model));
                Ok(())
            }
            Some(rates) if rates_are_zero(&rates) => {
                self.announce(budget_unenforceable_notice(&model));
                Ok(())
            }
            Some(_) => Ok(()),
        }
    }

    /// The model-agnostic half of [`budget_preflight`](Self::budget_preflight):
    /// an error once the session's spend has reached `max_cost`.
    pub(crate) fn budget_cap_check(&self) -> Result<()> {
        let Some(cap) = self.max_cost else {
            return Ok(());
        };
        let spent = *self.cost_total.lock().unwrap_or_else(|p| p.into_inner());
        if spent >= cap {
            return Err(BudgetCapReached {
                spent_usd: spent,
                cap_usd: cap,
            }
            .into());
        }
        Ok(())
    }

    /// Account for one model call: extract token counts from the stream
    /// accumulator, price the call via the catalog, and accumulate into the
    /// session total.
    ///
    ///
    /// `tool_tokens` is the caller's estimate of the `tools[]` block it sent with
    /// this request (see [`crate::estimate_tokens_in_tools`]) — the tool surface
    /// is part of the prompt on every call, so the no-usage fallback below is
    /// short by thousands of tokens without it. Callers compute it once per turn
    /// from the defs they already hold, and pass `0` for a round that sends no
    /// tools at all (the wrap-up round). It is ignored entirely when the server
    /// reports usage: that number already counts the tools.
    pub(crate) async fn account_usage(
        &mut self,
        acc: &Accumulator,
        tool_tokens: u32,
    ) -> crate::usage::CallSpend {
        let (prompt_tokens, completion_tokens) = match &acc.usage {
            Some(usage) => (usage.prompt_tokens, usage.completion_tokens),
            // A server that reports nothing: estimate every channel the model
            // was billed for, not just the visible text. Reasoning and tool-call
            // arguments are completion tokens too, and a round that writes a
            // file is almost entirely the latter — counting content alone put
            // this figure near zero for exactly the busiest rounds, which then
            // understated throughput and the compaction trigger alike. The
            // prompt side adds the tool schemas for the same reason: they are
            // sent with every request and are the single largest fixed block in
            // it, so omitting them made the gauge and the compaction trigger
            // read low by a constant several thousand tokens.
            None => (
                estimate_tokens_in_messages(&self.messages, self.client.token_target())
                    .saturating_add(tool_tokens),
                estimate_tokens(&acc.content)
                    .saturating_add(estimate_tokens(&acc.reasoning))
                    .saturating_add(acc.tool_call_tokens()),
            ),
        };
        let cached_prompt_tokens = acc.usage.as_ref().and_then(|usage| usage.cached_tokens());
        // Prompt tokens *written* into the cache on this call. Priced at a
        // premium over plain input (1.25x / 2x by TTL), and hrdr's rolling
        // breakpoint writes the cache on nearly every turn, so leaving these in
        // the plain-input bucket under-billed the session — and with it the
        // `max_cost` cap that `budget_preflight` enforces.
        let cache_creation_tokens = acc
            .usage
            .as_ref()
            .and_then(|usage| usage.cache_creation_tokens());
        let cost_usd = self.current_cost_rates().await.map(|rates| {
            rates.call_cost(
                prompt_tokens,
                completion_tokens,
                cached_prompt_tokens,
                cache_creation_tokens,
                // Which write multiplier the fallback uses — 1.25x on the
                // 5-minute TTL, 2x on the 1-hour one. Read off the client that
                // is about to make (or just made) the call rather than off the
                // config, because the TTL travels with the identity and a
                // `/model` switch can change it mid-session; asking the client
                // is what keeps the estimate describing the same call the
                // request did. Unused entirely for a model whose catalog entry
                // publishes a real `cache_write` rate.
                self.client.cache_ttl_1h(),
            )
        });
        // An unpriced call just happened and its cost is unknown, so it is not in
        // the running total: mark the total a floor. `session_cost_usd` stays
        // `None` until a priced call gives a figure to floor, so a purely local
        // session shows no cost at all (unchanged) rather than "≥ $0.00".
        if cost_usd.is_none() {
            self.cost_partial
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        let session_cost_usd = {
            let mut total = self.cost_total.lock().unwrap_or_else(|p| p.into_inner());
            *total += cost_usd.unwrap_or(0.0);
            (*total > 0.0).then_some(*total)
        };
        crate::usage::CallSpend {
            prompt_tokens,
            completion_tokens,
            cached_prompt_tokens,
            cache_creation_tokens,
            cost_usd,
            session_cost_usd,
            // Read off the client, which stored the response's own headers when
            // it answered — the one place a provider reports quota at all.
            rate_limits: self.client.rate_limits(),
            quota: self.client.quota_report().map(std::sync::Arc::new),
        }
    }
}

#[cfg(test)]
mod tests {
    use hrdr_llm::{
        Accumulator,
        ToolDef,
        Usage,
    };

    use std::sync::Arc;

    use crate::{
        Agent,
        AgentConfig,
        ChatMessage,
    };

    /// One tool with a schema roughly the size of a real hrdr tool's.
    fn fat_tool() -> ToolDef {
        let mut props = serde_json::Map::new();
        for i in 0..30 {
            props.insert(
                format!("field_{i}"),
                serde_json::json!({"type": "string", "description": "d".repeat(300)}),
            );
        }
        ToolDef::function(
            "write",
            "writes a file",
            serde_json::json!({"type": "object", "properties": props}),
        )
    }

    fn agent_with_history() -> Agent {
        let mut agent = Agent::new(AgentConfig::default()).unwrap();
        Arc::make_mut(&mut agent.messages).push(ChatMessage::user("hello"));
        agent
    }

    /// The bug this guards: a server that reports no usage left the tool surface
    /// out of the prompt estimate, so `last_prompt_tokens` — and with it the
    /// compaction trigger and the context gauge — read low by however many
    /// thousand tokens the schemas take.
    #[tokio::test]
    async fn no_usage_fallback_counts_the_tool_surface() {
        let tools = [fat_tool()];
        let expected = crate::estimate_tokens_in_tools(&tools);
        assert!(
            expected > 500,
            "the fixture is a big schema, not a rounding error"
        );

        let acc = Accumulator::new();
        let without = agent_with_history()
            .account_usage(&acc, 0)
            .await
            .prompt_tokens;
        let with = agent_with_history()
            .account_usage(&acc, expected)
            .await
            .prompt_tokens;
        assert_eq!(
            with,
            without + expected,
            "the tools sent with the request must land in the prompt estimate"
        );
    }

    /// The wiring, end to end: a history whose **text** sits comfortably under
    /// the compaction trigger, but which carries images, is over it once the
    /// images are counted — so the agent compacts instead of walking into a
    /// context-overflow 400.
    ///
    /// This is the path a real turn takes on an endpoint that reports no usage:
    /// `account_usage` estimates the prompt, the turn loop stores it as
    /// `last_prompt_tokens`, and `should_auto_compact` — the one predicate the
    /// agent and every frontend gauge share — reads it. An attachment used to
    /// contribute nothing to that number at all.
    #[tokio::test]
    async fn attachments_push_a_history_over_the_compaction_trigger() {
        use crate::{
            CompactionPolicy,
            auto_compact_floor,
        };
        const WINDOW: u32 = 131_072;
        const RESERVED: u32 = 8_192;
        let policy = CompactionPolicy {
            enabled: true,
            size: None,
            window: Some(WINDOW),
            reserved: RESERVED,
            floor: auto_compact_floor(0),
        };
        let trigger = crate::compaction::compaction_trigger(WINDOW, RESERVED);
        let acc = Accumulator::new();

        // What the agent's own system prompt already costs, so the turn below
        // can be sized to land just under the trigger rather than against a
        // number this test would have to guess.
        let baseline = Agent::new(AgentConfig::default())
            .unwrap()
            .account_usage(&acc, 0)
            .await
            .prompt_tokens;

        // Text alone: 1,000 tokens clear of the trigger.
        let text_tokens = trigger - baseline - 1_000;
        let mut msg = ChatMessage::user("x".repeat(text_tokens as usize * 4));
        let mut agent = Agent::new(AgentConfig::default()).unwrap();
        Arc::make_mut(&mut agent.messages).push(msg.clone());
        let text_only = agent.account_usage(&acc, 0).await.prompt_tokens;
        assert!(
            !crate::compaction::should_auto_compact(Some(text_only), &policy),
            "the text alone must be under the trigger, or this test proves nothing \
             ({text_only} vs {trigger})"
        );

        // The same turn with a screenshot on it, and no text changed. The
        // default endpoint is a local OpenAI-compatible server, so the image is
        // priced at OpenAI's 32×32 patches: ⌈1000/32⌉² = 1,024. The same bytes
        // bound for Anthropic cost 1,296 (⌈1000/28⌉²) — asserted below, because
        // the endpoint reaching the estimator is the whole point of it being a
        // parameter.
        msg.attachments = vec![
            hrdr_llm::media::Attachment::new(
                crate::compaction::tests::png_sized(1_000, 1_000),
                hrdr_llm::media::MediaType::Png,
                "shot.png",
            )
            .expect("a valid png"),
        ];
        let mut agent = Agent::new(AgentConfig::default()).unwrap();
        Arc::make_mut(&mut agent.messages).push(msg);
        let with_image = agent.account_usage(&acc, 0).await.prompt_tokens;

        assert!(
            crate::compaction::should_auto_compact(Some(with_image), &policy),
            "the image is what takes this history over the trigger \
             ({with_image} vs {trigger})"
        );
        assert_eq!(
            with_image,
            text_only + 1_024,
            "and it is charged its visual tokens, nothing else having changed"
        );

        // Repointed at Anthropic, the identical history estimates higher — the
        // agent's own client is what decides, not a constant compiled in here.
        agent.client.set_base_url("https://api.anthropic.com/v1");
        assert_eq!(
            agent.account_usage(&acc, 0).await.prompt_tokens,
            text_only + 1_296,
            "the same screenshot costs Anthropic's 28px patches there"
        );
    }

    /// The server-reported path is untouched: its number already counts the
    /// tools, so adding an estimate on top would double-count them.
    #[tokio::test]
    async fn server_reported_usage_ignores_the_tool_estimate() {
        let mut acc = Accumulator::new();
        acc.usage = Some(Usage {
            prompt_tokens: 4321,
            completion_tokens: 77,
            ..Default::default()
        });

        let spend = agent_with_history()
            .account_usage(&acc, crate::estimate_tokens_in_tools(&[fat_tool()]))
            .await;
        assert_eq!(
            spend.prompt_tokens, 4321,
            "the server's prompt count is used verbatim"
        );
        assert_eq!(spend.completion_tokens, 77);
    }

    /// A session reset takes the partial latch with the total it qualifies.
    ///
    /// The bug: `/clear` (`Agent::clear`) zeroed `cost_total` and left the flag
    /// set, so the next `Usage` event still shipped `cost_partial: true` and the
    /// frontend tally re-latched on it — a brand-new, fully-priced conversation
    /// rendering as `≥ $X` for the rest of the process. Seeding a *resumed*
    /// total is the other case and must keep the flag: that total really is
    /// partial.
    #[test]
    fn resetting_the_session_cost_clears_the_partial_latch() {
        use std::sync::atomic::Ordering::Relaxed;

        let agent = Agent::new(AgentConfig::default()).unwrap();
        agent.cost_partial.store(true, Relaxed);
        agent.set_session_cost(0.42);

        agent.reset_session_cost();
        assert_eq!(agent.session_cost(), 0.0);
        assert!(
            !agent.session_cost_partial(),
            "the unpriced call that set this belonged to the cleared conversation"
        );

        // Resume seeding is not a reset: a restored partial total stays partial.
        agent.cost_partial.store(true, Relaxed);
        agent.set_session_cost(0.42);
        assert!(
            agent.session_cost_partial(),
            "seeding a resumed total must not clear the latch"
        );
    }

    /// The cache-write premium is priced, not swallowed. `account_usage` has no
    /// price card in a test (no catalog), so this checks the arithmetic on the
    /// card directly — the seam `account_usage` feeds — with the numbers a
    /// real turn produces: hrdr's rolling breakpoint writes the cache on nearly
    /// every turn, and pricing those tokens as plain input under-reports the
    /// session and loosens the `max_cost` cap that `budget_preflight` enforces.
    #[test]
    fn cache_writes_cost_more_than_plain_input() {
        // Claude Opus 5's published card: $5/MTok in, $25 out, $0.50 read.
        let card = hrdr_llm::catalog::ModelCost {
            input: 5.0,
            output: 25.0,
            cache_read: Some(0.5),
            cache_write: None,
        };
        // 100k prompt: 60k read, 30k written, 10k plain.
        let with_write = card.call_cost(100_000, 0, Some(60_000), Some(30_000), false);
        // What the old code charged, folding the 30k write into plain input.
        let as_plain = card.call_cost(100_000, 0, Some(60_000), None, false);
        assert!(
            with_write > as_plain,
            "a cache write must cost more than plain input: {with_write} vs {as_plain}"
        );
        // Exactly the 1.25x premium on the written tokens.
        let premium = 30_000.0 / 1e6 * 5.0 * 0.25;
        assert!((with_write - as_plain - premium).abs() < 1e-9);
    }

    /// The cap message formats both amounts with the status line's formatter,
    /// not a hardcoded two-decimal format that would hide a sub-cent cap.
    #[test]
    fn cap_message_uses_the_status_line_cost_formatter() {
        let spent = 0.0042;
        let cap = 0.0045;
        let message = crate::BudgetCapReached {
            spent_usd: spent,
            cap_usd: cap,
        }
        .to_string();
        assert_eq!(
            message,
            format!(
                "cost budget exhausted: est. {} ≥ cap {}",
                crate::fmt_cost(spent),
                crate::fmt_cost(cap)
            )
        );
        assert!(message.contains("$0.0042") && message.contains("$0.0045"));
    }

    fn capped_config(max_cost: f64, allow_unpriced: bool) -> AgentConfig {
        AgentConfig {
            max_cost: Some(max_cost),
            allow_unpriced,
            ..Default::default()
        }
    }

    fn pin_rates(agent: &mut Agent, rates: Option<hrdr_llm::catalog::ModelCost>) {
        let key = agent.resolved.reference().clone();
        agent.cost_rates = Some((key, rates));
    }

    /// A saved session total that is negative or not finite is not trusted:
    /// the session starts at 0 with the total marked partial.
    #[test]
    fn a_negative_or_non_finite_seed_starts_at_zero_and_is_partial() {
        for bad in [-1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let agent = Agent::new(AgentConfig::default()).unwrap();
            agent.set_session_cost(bad);
            assert_eq!(agent.session_cost(), 0.0, "{bad}");
            assert!(agent.session_cost_partial(), "{bad}");
        }
        let agent = Agent::new(AgentConfig::default()).unwrap();
        agent.set_session_cost(0.42);
        assert_eq!(agent.session_cost(), 0.42);
        assert!(!agent.session_cost_partial());
    }

    /// Zero stays valid (free and local models), and a capped run says once
    /// that the cap cannot be applied to it.
    #[tokio::test]
    async fn a_zero_price_stays_valid_but_a_capped_run_says_so_once() {
        let mut agent = Agent::new(capped_config(5.0, false)).unwrap();
        agent.take_pending_notices();
        pin_rates(
            &mut agent,
            Some(hrdr_llm::catalog::ModelCost {
                input: 0.0,
                output: 0.0,
                cache_read: None,
                cache_write: None,
            }),
        );
        agent
            .budget_preflight()
            .await
            .expect("zero is a valid price");
        let notices = agent.take_pending_notices();
        let model = agent.resolved.reference().to_string();
        assert_eq!(notices.len(), 1, "one one-line notice: {notices:?}");
        assert!(
            notices[0].contains("max_cost cannot be applied") && notices[0].contains(&model),
            "{notices:?}"
        );
        assert!(!notices[0].contains('\n'), "one line: {notices:?}");

        agent.budget_preflight().await.expect("still a valid price");
        assert!(
            agent.take_pending_notices().is_empty(),
            "the notice must not repeat"
        );

        let mut acc = Accumulator::new();
        acc.usage = Some(Usage {
            prompt_tokens: 1_000_000,
            completion_tokens: 1_000_000,
            ..Default::default()
        });
        let spend = agent.account_usage(&acc, 0).await;
        assert_eq!(
            spend.cost_usd,
            Some(0.0),
            "a zero price stays priced, at zero"
        );
    }

    /// An unpriced model that `allow_unpriced` lets through without a limit is
    /// told so once, rather than running silently under a cap.
    #[tokio::test]
    async fn an_unpriced_model_allowed_through_the_cap_is_noticed_once() {
        let mut agent = Agent::new(capped_config(5.0, true)).unwrap();
        agent.take_pending_notices();
        pin_rates(&mut agent, None);
        agent
            .budget_preflight()
            .await
            .expect("allow_unpriced lets it run");
        let notices = agent.take_pending_notices();
        assert_eq!(notices.len(), 1, "one notice: {notices:?}");
        assert!(
            notices[0].contains("max_cost cannot be applied"),
            "{notices:?}"
        );

        agent.budget_preflight().await.expect("still allowed");
        assert!(
            agent.take_pending_notices().is_empty(),
            "the notice must not repeat"
        );
    }
}
