//! Native Anthropic Messages API backend (`POST /v1/messages`).
//!
//! hrdr's internal conversation is OpenAI-shaped (`role`/`content`/`tool_calls`/
//! `tool_call_id`). This module translates it to Anthropic's native wire format
//! — `system` hoisted to a top-level block array, `messages` carrying typed
//! content blocks (`text` / `tool_use` / `tool_result`), `tools` with
//! `input_schema`, and a required `max_tokens` — and normalizes the streaming
//! response back into the OpenAI-shaped [`ChatChunk`] the [`Accumulator`] already
//! understands, so the agent loop and frontends are unchanged.
//!
//! Why native (not Anthropic's OpenAI-compat endpoint): the compat endpoint
//! **silently drops** `cache_control` and doesn't expose thinking, so prompt
//! caching and extended thinking are only reachable here. Covers: system +
//! messages + tools + streaming, prompt caching (`cache_control` on system, the
//! last tool, and the last message), and **thinking** (a reasoning `effort`
//! level selects one of the two thinking dialects Anthropic speaks — see
//! [`thinking_config`] — and `thinking_delta`s stream to hrdr's reasoning
//! channel).
//!
//! [`Accumulator`]: crate::Accumulator

use anyhow::{
    Context,
    Result,
};
use serde_json::{
    Value,
    json,
};

use crate::sse::SseDecoder;

use crate::types::{
    CacheMode,
    ChatChunk,
    ChatMessage,
    ChunkChoice,
    Delta,
    Role,
    TokenDetails,
    ToolDef,
    Usage,
    reasoning_chunk,
    text_chunk,
    tool_call_chunk,
};

/// Anthropic API version pinned in the `anthropic-version` header.
pub(crate) const API_VERSION: &str = "2023-06-01";

/// Build the native `/v1/messages` request body from hrdr's OpenAI-shaped
/// history. When `cache == Ephemeral`, `cache_control` breakpoints are placed on
/// the last tool, the last system block, the last content block of the last
/// message, and — when `system_cache_split` gives a boundary — the end of the
/// system prompt's stable prefix (Anthropic allows ≤4; with a split we use all 4).
///
/// `top_p` and `stop` map the corresponding [`crate::RequestParams`] fields onto
/// the Messages API's `top_p` / `stop_sequences`. `seed` has no equivalent on
/// this endpoint (the Messages API doesn't support a determinism seed at all)
/// and is intentionally not threaded through here.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_body(
    model: &str,
    max_tokens: u32,
    effort: Option<&str>,
    temperature: Option<f32>,
    top_p: Option<f32>,
    stop: &[String],
    cache: CacheMode,
    ttl_1h: bool,
    system_cache_split: Option<usize>,
    messages: &[ChatMessage],
    tools: &[ToolDef],
) -> Value {
    let ephemeral = cache == CacheMode::Ephemeral;
    let (system, msgs) = split_system_and_messages(messages);

    let mut body = json!({
        "model": model,
        "max_tokens": max_tokens,
        "messages": msgs,
        "stream": true,
    });

    // Thinking. `display: "summarized"` is explicit on the *adaptive* dialect
    // only: there it defaults to `"omitted"`, so thinking blocks come back
    // signed but with an empty `thinking` field and hrdr's reasoning pane stays
    // blank for the whole turn. On the manual dialect — Opus/Sonnet 4.6 and
    // earlier — `"summarized"` is already the default, so sending it buys
    // nothing on models old enough that the field may predate them.
    //
    // Sampling params ride only on the no-thinking path, and only on models that
    // still accept them at all (see `sampling_locked`): Anthropic forbids
    // `temperature`/`top_k` alongside manual thinking, and the current
    // generation rejects them outright.
    match thinking_config(model, effort, max_tokens) {
        ThinkingShape::Adaptive { effort } => {
            body["thinking"] = json!({ "type": "adaptive", "display": "summarized" });
            if let Some(e) = effort {
                body["output_config"] = json!({ "effort": e.as_str() });
            }
        }
        ThinkingShape::Manual { budget, effort } => {
            body["thinking"] = json!({ "type": "enabled", "budget_tokens": budget });
            if let Some(e) = effort {
                body["output_config"] = json!({ "effort": e.as_str() });
            }
        }
        ThinkingShape::Off if !sampling_locked(model) => {
            if let Some(t) = temperature {
                body["temperature"] = json!(t);
            }
            if let Some(p) = top_p {
                body["top_p"] = json!(p);
            }
        }
        ThinkingShape::Off => {}
    }

    if !stop.is_empty() {
        body["stop_sequences"] = json!(stop);
    }

    if !system.is_empty() {
        let mut blocks = split_system_for_cache(system, system_cache_split);
        if ephemeral {
            // Two breakpoints when the caller gave a boundary: one closing the
            // stable prefix (everything up to the environment block) and the
            // rolling one at the end. Sibling write sub-agents share a persona
            // but a scoped sibling can have a narrower `cwd`, so the tail can differ while
            // everything above it does not — without the first breakpoint that
            // shared prefix is re-sent for every one of them.
            if blocks.len() > 1 {
                blocks[0]["cache_control"] = crate::types::cache_control(ttl_1h);
            }
            mark_last_block(&mut blocks, ttl_1h);
        }
        body["system"] = Value::Array(blocks);
    }

    if !tools.is_empty() {
        let mut defs: Vec<Value> = tools
            .iter()
            .map(|t| {
                json!({
                    "name": t.function.name,
                    "description": t.function.description,
                    "input_schema": t.function.parameters,
                })
            })
            .collect();
        if ephemeral && let Some(last) = defs.last_mut() {
            last["cache_control"] = crate::types::cache_control(ttl_1h);
        }
        body["tools"] = Value::Array(defs);
    }

    // Rolling cache breakpoint on the last content block of the last message.
    if ephemeral
        && let Some(last) = body["messages"].as_array_mut().and_then(|m| m.last_mut())
        && let Some(blocks) = last.get_mut("content").and_then(|c| c.as_array_mut())
    {
        mark_last_block(blocks, ttl_1h);
    }

    body
}

/// Upper bound on a manual thinking budget. The docs warn that budgets above
/// 32k should move to batch processing because the request otherwise runs long
/// enough to hit timeouts — and with `max_tokens` now sized from the model's
/// real output cap (64k–128k), the old `0.75 × max_tokens` alone would ask for
/// a ~96k-token budget on a single streamed turn.
const MAX_THINKING_BUDGET: u32 = 32_768;

/// One of Anthropic's `output_config.effort` levels. Ordered so a model's
/// ceiling can be applied with a comparison; note `Xhigh` is *not* simply below
/// `Max` in support terms — Opus/Sonnet 4.6 took `max` a release before `xhigh`
/// existed, which is why [`EffortSupport`] is an enum rather than a bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Effort {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl Effort {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::Xhigh => "xhigh",
            Effort::Max => "max",
        }
    }
}

/// Which `output_config.effort` values a model accepts. Sending one it doesn't
/// know is a 400, so an unsupported level is clamped down rather than dropped —
/// the user asked for *more* thinking, and the nearest supported level honours
/// that better than silently reverting to the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EffortSupport {
    /// No `output_config.effort` at all (Sonnet/Haiku 4.5, Opus 4.1, Claude 3).
    None,
    /// `low`/`medium`/`high` only — Opus 4.5, which takes effort *and*
    /// `budget_tokens` but predates the two top levels.
    UpToHigh,
    /// Everything except `xhigh`, which arrived after these shipped
    /// (Opus 4.6, Sonnet 4.6).
    NoXhigh,
    /// The full ladder (Opus 4.7 and later, Sonnet 5, Fable 5, Mythos 5, …).
    All,
}

impl EffortSupport {
    /// `want` clamped to what this model accepts, or `None` when it has no
    /// effort knob at all.
    fn clamp(self, want: Effort) -> Option<Effort> {
        match self {
            EffortSupport::None => None,
            EffortSupport::UpToHigh => Some(want.min(Effort::High)),
            // `max` survives; only `xhigh` has no landing spot here.
            EffortSupport::NoXhigh if want == Effort::Xhigh => Some(Effort::High),
            EffortSupport::NoXhigh | EffortSupport::All => Some(want),
        }
    }
}

/// The thinking configuration a (model, effort, max_tokens) triple calls for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ThinkingShape {
    /// `thinking:{type:"adaptive",display:"summarized"}` plus a separate
    /// top-level `output_config:{effort}` when the level maps to something.
    Adaptive { effort: Option<Effort> },
    /// The pre-4.6 dialect: `thinking:{type:"enabled",budget_tokens}`.
    Manual { budget: u32, effort: Option<Effort> },
    /// No thinking config on the request at all.
    Off,
}

/// Decide how to ask `model` to think.
///
/// Anthropic has two mutually incompatible thinking dialects and the split is by
/// model generation, not by preference:
///
/// * **adaptive** — `thinking:{type:"adaptive"}` with depth steered by a
///   separate top-level `output_config:{effort}`. The only dialect Opus 4.7 and
///   later accept; `type:"enabled"` is a **400** there. On Opus 4.6/4.7/4.8 and
///   Sonnet 4.6 thinking is off until this is sent, so hrdr sends the adaptive
///   object even when no effort level is configured.
/// * **manual** — `thinking:{type:"enabled",budget_tokens}`, the only dialect
///   Sonnet/Opus/Haiku 4.5, Opus 4.1 and the Claude 3 family understand. Opus
///   4.5 alone takes an `output_config.effort` alongside the budget.
///
/// Unknown ids — including provider-prefixed (`anthropic/claude-opus-5`) and
/// not-yet-released ones — default to **adaptive**: the manual-only set is a
/// closed, shrinking list of shipped models, while every new model rejects
/// `enabled`, so guessing adaptive is the forward-compatible guess.
///
/// `effort` is hrdr's own ladder; `none`/an unrecognized label means "no
/// thinking" and yields [`ThinkingShape::Off`] on every model, which is also
/// what a manual-only model gets when no effort is configured (there is no
/// budget to compute).
pub(crate) fn thinking_config(model: &str, effort: Option<&str>, max_tokens: u32) -> ThinkingShape {
    let ModelCaps {
        adaptive, support, ..
    } = classify(model);
    // `None` = the caller configured no effort at all (adaptive stays on, at the
    // model's default depth); `Some(None)` = an explicit "none"/unknown label,
    // which turns thinking off entirely.
    let want: Option<Option<Effort>> = effort.map(map_effort);
    match (adaptive, want) {
        (_, Some(None)) => ThinkingShape::Off,
        (true, None) => ThinkingShape::Adaptive { effort: None },
        (true, Some(Some(want))) => ThinkingShape::Adaptive {
            effort: support.clamp(want),
        },
        (false, None) => ThinkingShape::Off,
        (false, Some(Some(want))) => match thinking_budget(want, max_tokens) {
            Some(budget) => ThinkingShape::Manual {
                budget,
                effort: support.clamp(want),
            },
            // A `max_tokens` window too small to fit a budget plus room for the
            // answer: thinking off rather than a rejected request.
            None => ThinkingShape::Off,
        },
    }
}

/// hrdr's effort ladder → Anthropic's. `minimal` has no Anthropic equivalent and
/// folds into `low`; `high` is Anthropic's own default. `none` (and any label
/// [`crate::normalize_effort`] doesn't know) means no thinking at all.
fn map_effort(label: &str) -> Option<Effort> {
    match crate::normalize_effort(label)?.as_str() {
        "minimal" | "low" => Some(Effort::Low),
        "medium" => Some(Effort::Medium),
        "high" => Some(Effort::High),
        "xhigh" => Some(Effort::Xhigh),
        "max" => Some(Effort::Max),
        // "none" — and nothing else reaches here.
        _ => None,
    }
}

/// What one model id supports, as far as this module cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ModelCaps {
    /// Speaks the adaptive thinking dialect rather than `budget_tokens`.
    adaptive: bool,
    /// Which `output_config.effort` levels it accepts.
    support: EffortSupport,
    /// Rejects any non-default `temperature`/`top_p`/`top_k` outright — see
    /// [`sampling_locked`].
    sampling_locked: bool,
}

/// Whether `model` refuses non-default sampling parameters **unconditionally**.
///
/// Two different rules are in play. On Fable 5, Mythos 5/Preview, Opus 5, Opus
/// 4.8, Opus 4.7 and Sonnet 5 a non-default `temperature`, `top_p` or `top_k` is
/// a **400 on every request**, thinking or not — so those parameters can never
/// go out, and hrdr drops them rather than failing the turn. On everything older
/// (Opus 4.6 and Sonnet 4.6 included) the restriction is only "while thinking is
/// on", which [`build_body`]'s existing rule — sampling params only when no
/// thinking config is sent — already covers.
///
/// Unknown and future ids count as **locked**, for the same reason unknown ids
/// default to adaptive: the locked set only grows, and a silently dropped
/// sampling parameter is a quality nudge while a 400 is a dead turn.
fn sampling_locked(model: &str) -> bool {
    classify(model).sampling_locked
}

/// Classify a model id.
///
/// Matching is on the id's own shape — `claude-<family>-<major>[-<minor>]` —
/// after stripping any `provider/` prefix and lowercasing, so both
/// `claude-opus-4-5` and `anthropic/claude-opus-4-5-20251101` land in the same
/// bucket. A trailing date (`claude-opus-4-20250514`) is not a minor version:
/// numeric segments of three digits or more are treated as snapshot dates, which
/// is what keeps Claude 4.0 out of the "4.6 or later" branch.
fn classify(model: &str) -> ModelCaps {
    let id = model
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .to_ascii_lowercase();

    // Claude 3 is versioned `claude-3[-<minor>]-<family>`, the other way round,
    // and is uniformly manual-only with no effort knob and no sampling lock.
    if id.starts_with("claude-3") {
        return ModelCaps {
            adaptive: false,
            support: EffortSupport::None,
            sampling_locked: false,
        };
    }

    let Some((major, minor)) = model_version(&id) else {
        // Not a shape we recognize (an alias, a gateway's renaming, a model that
        // does not exist yet — `claude-mythos-preview` lands here too): assume
        // the current generation's rules on both axes.
        return ModelCaps {
            adaptive: true,
            support: EffortSupport::All,
            sampling_locked: true,
        };
    };

    let (adaptive, support) = match (major, minor) {
        // Claude 4.6: adaptive, and the first with `output_config.effort` up to
        // `max` — but `xhigh` only landed with 4.7.
        (4, 6) => (true, EffortSupport::NoXhigh),
        // Opus 4.5 takes effort (low/medium/high) but only manual thinking.
        (4, 5) if id.contains("opus") => (false, EffortSupport::UpToHigh),
        // The rest of Claude 4 below 4.6 — Sonnet/Haiku 4.5, 4.1, 4.0, and any
        // other 4.x snapshot — is manual-only with no effort control.
        (4, m) if m < 6 => (false, EffortSupport::None),
        // 4.7+ and everything from Claude 5 on.
        _ => (true, EffortSupport::All),
    };
    ModelCaps {
        adaptive,
        support,
        // The sampling lock arrived one release *after* adaptive thinking did:
        // 4.6 still takes sampling params when thinking is off, 4.7 and later
        // never do.
        sampling_locked: major > 4 || (major == 4 && minor >= 7),
    }
}

/// `(major, minor)` from a `claude-<family>-<major>[-<minor>]` id, with an
/// absent minor reading as `0` (`claude-opus-5` is 5.0). `None` when the id
/// doesn't carry a recognizable family + version pair.
fn model_version(id: &str) -> Option<(u32, u32)> {
    let parts: Vec<&str> = id.split('-').collect();
    let family = parts
        .iter()
        .position(|p| matches!(*p, "opus" | "sonnet" | "haiku" | "fable" | "mythos"))?;
    // A version segment is one or two digits; three or more is a snapshot date
    // (`20250514`), which must not be mistaken for a minor version.
    let version = |i: usize| -> Option<u32> {
        let s = *parts.get(i)?;
        (s.len() <= 2).then(|| s.parse().ok()).flatten()
    };
    Some((version(family + 1)?, version(family + 2).unwrap_or(0)))
}

/// Manual-mode thinking budget (tokens) for an effort level, or `None` when the
/// `max_tokens` window is too small to fit a budget plus room for the answer.
/// The budget scales with `max_tokens` so raising the output cap gives Claude
/// more room to think, bounded by [`MAX_THINKING_BUDGET`]; Anthropic requires
/// `budget ≥ 1024` and `budget < max_tokens`.
fn thinking_budget(effort: Effort, max_tokens: u32) -> Option<u32> {
    let frac = match effort {
        Effort::Low => 0.40,
        Effort::Medium => 0.60,
        Effort::High => 0.75,
        Effort::Xhigh => 0.85,
        Effort::Max => 0.95,
    };
    // Reserve at least 1024 tokens below `max_tokens` for the actual answer.
    let ceiling = max_tokens
        .checked_sub(1024)
        .filter(|c| *c >= 1024)?
        .min(MAX_THINKING_BUDGET);
    Some(((max_tokens as f64 * frac) as u32).clamp(1024, ceiling))
}

/// Split hrdr history into Anthropic `system` blocks + `messages`. Consecutive
/// same-role messages (e.g. a run of tool results) are coalesced into one
/// message, since Anthropic requires alternating user/assistant turns and tool
/// results to ride in a `user` message.
/// Split the assembled system prompt into `[stable prefix, volatile tail]` at
/// `at` bytes, so a cache breakpoint can close the prefix.
///
/// A no-op — one block, as before — when there is no boundary, when it lands
/// outside the text, or when it is not a char boundary (it always is: it is a
/// sum of section lengths, but slicing on a bad index would panic and a
/// mis-cached prompt is not worth that).
fn split_system_for_cache(system: Vec<Value>, at: Option<usize>) -> Vec<Value> {
    let Some(at) = at else { return system };
    // Only meaningful for the single assembled system message; anything else is
    // left alone rather than guessed at.
    if system.len() != 1 {
        return system;
    }
    let Some(text) = system[0].get("text").and_then(|t| t.as_str()) else {
        return system;
    };
    if at == 0 || at >= text.len() || !text.is_char_boundary(at) {
        return system;
    }
    vec![
        json!({ "type": "text", "text": &text[..at] }),
        json!({ "type": "text", "text": &text[at..] }),
    ]
}

fn split_system_and_messages(messages: &[ChatMessage]) -> (Vec<Value>, Vec<Value>) {
    let mut system: Vec<Value> = Vec::new();
    let mut out: Vec<Value> = Vec::new();

    for m in messages {
        match m.role {
            Role::System => {
                if let Some(text) = &m.content
                    && !text.is_empty()
                {
                    system.push(json!({ "type": "text", "text": text }));
                }
            }
            Role::User => append_blocks(&mut out, "user", user_blocks(m)),
            Role::Tool => append_blocks(&mut out, "user", vec![tool_result_block(m)]),
            Role::Assistant => append_blocks(&mut out, "assistant", assistant_blocks(m)),
        }
    }
    (system, out)
}

/// Append `blocks` to the last message if it shares `role`, else start a new one.
fn append_blocks(out: &mut Vec<Value>, role: &str, blocks: Vec<Value>) {
    if blocks.is_empty() {
        return;
    }
    if let Some(last) = out.last_mut()
        && last.get("role").and_then(Value::as_str) == Some(role)
        && let Some(arr) = last.get_mut("content").and_then(|c| c.as_array_mut())
    {
        arr.extend(blocks);
        return;
    }
    out.push(json!({ "role": role, "content": blocks }));
}

/// User turn → one `image`/`document` block per attachment, then the text.
///
/// The attachments come **first** deliberately: Anthropic's docs say images
/// placed before the text produce better results, and a message that is only
/// attachments (no text at all) is still a message worth sending, so the text
/// block is the optional part here rather than the anchor.
///
/// An attachment on any other role never reaches this function; it is refused
/// before the request is built ([`crate::media::check_attachments`]) rather than
/// dropped here, since Anthropic assistant content has no block that could
/// carry one.
fn user_blocks(m: &ChatMessage) -> Vec<Value> {
    let mut blocks: Vec<Value> = m
        .attachments
        .iter()
        .map(crate::media::Attachment::anthropic_block)
        .collect();
    if let Some(t) = &m.content
        && !t.is_empty()
    {
        blocks.push(json!({ "type": "text", "text": t }));
    }
    blocks
}

/// A `tool_result` block bound to its call id. Non-string tool output isn't a
/// concern here — hrdr tool results are always text.
fn tool_result_block(m: &ChatMessage) -> Value {
    json!({
        "type": "tool_result",
        "tool_use_id": m.tool_call_id.clone().unwrap_or_default(),
        "content": m.content.clone().unwrap_or_default(),
    })
}

/// Assistant turn → optional leading `thinking`/`redacted_thinking` blocks
/// (required when tool_use is also present so the API can verify the signature),
/// then an optional `text` block, then one `tool_use` block per call.
fn assistant_blocks(m: &ChatMessage) -> Vec<Value> {
    let mut blocks = Vec::new();
    // Thinking blocks MUST come first in the Anthropic assistant message when
    // the turn also contained tool_use — the API rejects the follow-up request
    // with a 400 if the signature is missing.
    for blk in &m.anthropic_thinking_blocks {
        blocks.push(blk.clone());
    }
    if let Some(t) = &m.content
        && !t.is_empty()
    {
        blocks.push(json!({ "type": "text", "text": t }));
    }
    for call in m.tool_calls.iter().flatten() {
        // A zero-argument tool call streams no `input_json_delta`, so `arguments`
        // is empty. Anthropic's schema needs `input` to be an object, and the
        // execution layer already treats empty args as `{}` — so an empty string
        // here is a no-arg call, not lost intent: send `{}`.
        //
        // A non-empty string that fails to parse is a genuinely malformed args
        // string. Preserve it as a JSON *string* value rather than silently
        // rewriting to `{}`: that erases the model's original intent from history
        // and hides the problem. It will likely still fail validation on resend,
        // but that failure is honest and visible.
        //
        // The parse is memoized on the call ([`FunctionCall::parsed_input`]) —
        // arguments are fixed once the call streams in, so re-parsing them on
        // every request would only repeat work across rounds.
        let input = call.function.parsed_input();
        blocks.push(json!({
            "type": "tool_use",
            "id": call.id,
            "name": call.function.name,
            "input": input,
        }));
    }
    blocks
}

/// Tag the last block in a block array with a cache breakpoint (`ttl_1h` selects
/// the 1-hour TTL).
fn mark_last_block(blocks: &mut [Value], ttl_1h: bool) {
    if let Some(last) = blocks.last_mut()
        && let Some(obj) = last.as_object_mut()
    {
        obj.insert("cache_control".into(), crate::types::cache_control(ttl_1h));
    }
}

/// Build the `POST {base_url}/messages` request: auth headers, operator extra
/// headers, Command Code's conversation-id header, and the Anthropic beta
/// headers the body needs. Split from [`chat_stream`] so tests can assert the
/// built request (headers + URL) without network I/O.
#[allow(clippy::too_many_arguments)]
fn build_request(
    http: &reqwest::Client,
    base_url: &str,
    api_key: Option<&str>,
    body: &Value,
    extra_headers: &[(String, String)],
    session_id: Option<&str>,
    has_tools: bool,
    cache: CacheMode,
    ttl_1h: bool,
) -> (String, reqwest::RequestBuilder) {
    let url = format!("{base_url}/messages");
    let mut req = http
        .post(&url)
        .header("anthropic-version", API_VERSION)
        .json(body);
    if let Some(key) = api_key {
        req = req.header("x-api-key", key);
    }
    // Auth-type names are filtered out here, so `x-api-key` above stays the only
    // credential on the request (see `crate::client::apply_extra_headers`).
    req = crate::client::apply_extra_headers(req, extra_headers);
    // Command Code requires its conversation-id header on `/messages` too.
    req =
        crate::client::apply_command_code_session_header(req, base_url, session_id, extra_headers);
    let betas = beta_headers(body, has_tools, cache, ttl_1h);
    if !betas.is_empty() {
        req = req.header("anthropic-beta", betas.join(","));
    }
    (url, req)
}

/// Stream a completion from the native Messages API, yielding OpenAI-shaped
/// [`ChatChunk`]s.
///
/// Takes slices to avoid cloning the full history on every retry. The request
/// body is serialized before any network I/O, so the borrow does not extend
/// into the returned [`crate::ChatStream`] future. Writes its own `request` /
/// `error_response` / `sse` wire-log records (see [`crate::client::log_wire`]).
///
/// `rate_limits` is the client's shared slot for the provider's own quota
/// report: the response's `anthropic-ratelimit-*` headers are stored there
/// before the body is consumed, so the figure a frontend shows afterwards
/// describes the call that just answered. No other backend writes it.
///
/// `gate` is the client's admission gate for this provider: the response's
/// rate-limit headers are reported to it on arrival so it paces the requests
/// that follow.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn chat_stream(
    http: &reqwest::Client,
    rate_limits: &std::sync::Mutex<Option<crate::RateLimits>>,
    gate: &crate::ProviderGate,
    base_url: &str,
    api_key: Option<&str>,
    model: &str,
    max_tokens: u32,
    effort: Option<&str>,
    temperature: Option<f32>,
    top_p: Option<f32>,
    stop: &[String],
    cache: CacheMode,
    ttl_1h: bool,
    extra_headers: &[(String, String)],
    session_id: Option<&str>,
    system_cache_split: Option<usize>,
    messages: &[ChatMessage],
    tools: &[ToolDef],
    timeouts: crate::client::StreamTimeouts,
) -> Result<crate::ChatStream> {
    let body = build_body(
        model,
        max_tokens,
        effort,
        temperature,
        top_p,
        stop,
        cache,
        ttl_1h,
        system_cache_split,
        messages,
        tools,
    );
    let (url, req) = build_request(
        http,
        base_url,
        api_key,
        &body,
        extra_headers,
        session_id,
        !tools.is_empty(),
        cache,
        ttl_1h,
    );
    // Log before the send, not after: the round-trip and the status check below
    // both happen here, so logging afterwards would miss exactly the requests
    // the wire log exists to explain (a 401, a 400 on a malformed tool block).
    // Only the body goes in — the credential is a header (`x-api-key`), and
    // `build_body` never sees it.
    crate::client::log_wire(
        "request",
        || json!({"url": crate::display_endpoint(&url), "body": body}),
    );
    let resp = crate::client::timeouts::send_with_ttfb(req, timeouts.ttfb).await?;
    // The provider's own rate-limit headers pace this provider's gate before
    // the status is read: an exhausted window blocks on a 200 too.
    gate.record_response_headers(resp.headers());
    if !resp.status().is_success() {
        return Err(crate::client::error_from_response(resp, base_url).await);
    }

    // The response's own `Retry-After`, read before the body is consumed and
    // carried into every error the stream can end with, so a rate limit
    // delivered *mid-stream* still tells the retry loop how long to wait (see
    // `retry::retry_after_hint`). The header is uncommon on a 200 — which is
    // what a mid-stream error arrives inside — so this is right when it is there
    // rather than the usual rescue; the text scan in `retry_after_hint` is what
    // catches the common phrasing.
    let retry_after = crate::client::retry_after_from_headers(resp.headers());
    // The provider's own quota report for the account, read off the same
    // response and before the body is consumed. Stored unconditionally: a
    // response that carries no headers means the provider reported nothing, and
    // leaving an older report standing would describe usage that has moved on.
    *rate_limits.lock().unwrap_or_else(|p| p.into_inner()) =
        crate::RateLimits::from_headers(resp.headers());
    let idle = timeouts.idle;
    let base_url = base_url.to_string();
    let stream = async_stream::try_stream! {
        let mut bytes = resp.bytes_stream();
        // Anthropic content-block index → our flat tool-call index.
        let mut tool_slot: std::collections::HashMap<u64, usize> = std::collections::HashMap::new();
        let mut next_tool: usize = 0;
        // Accumulated Anthropic thinking blocks, keyed by content-block index
        // (thinking_text, signature). Emitted as one synthetic chunk after the
        // byte loop so the accumulator can store them for the next request.
        let mut thinking_slot: std::collections::HashMap<u64, (String, String)> =
            std::collections::HashMap::new();
        // Running byte total of capture-for-replay payload (redacted `data`,
        // thinking deltas, signatures) — bounded by MAX_ACCUMULATED_BYTES like
        // the Accumulator's own budget, because none of it flows through the
        // Accumulator's per-chunk counting (see the caps in `map_event`).
        let mut captured_bytes: usize = 0;
        // Redacted thinking blocks — full `data` arrives in content_block_start,
        // no deltas. Collected in stream order alongside their block index.
        let mut redacted_order: Vec<(u64, Value)> = Vec::new();
        // Whether message_stop was received (for truncation detection).
        let mut message_stop_seen = false;
        // Feed raw byte chunks into the SSE decoder. Anthropic SSE carries
        // `event:` and `data:` lines; every `data:` payload is a complete JSON
        // object with its own `type`, so the `event:` line is redundant and
        // ignored (ev.event is unused). Splitting on 0x0A is safe for UTF-8.
        let mut decoder = SseDecoder::new();
        loop {
            let (events, at_eof) = crate::sse::next_sse_events(
                &mut decoder,
                &mut bytes,
                retry_after,
                idle,
            )
            .await?;
            for sse_ev in events {
                let data = &sse_ev.data;
                if data.is_empty() { continue; }
                // Raw line, before parsing: a payload we fail to decode is the
                // one worth having in the log.
                crate::client::log_wire("sse", || {
                    json!({"data": crate::endpoint::scrub_text(&base_url, data.to_string())})
                });
                let ev: Value = serde_json::from_str(data)
                    .with_context(|| format!("decoding stream event: {}", crate::endpoint::quoted(&base_url, data)))?;
                if let Some(out) = map_event(
                    &ev,
                    &mut tool_slot,
                    &mut next_tool,
                    &mut thinking_slot,
                    &mut redacted_order,
                    &mut captured_bytes,
                    &mut message_stop_seen,
                    retry_after,
                )? {
                    yield out;
                }
            }
            if at_eof { break; }
        }
        // Emit all accumulated thinking blocks (thinking+signature pairs and
        // redacted blocks) as one synthetic chunk, ordered by their stream index,
        // so the Accumulator can store them for the next request.
        let mut all_thinking: Vec<(u64, Value)> = thinking_slot
            .into_iter()
            // Keep a block that carries either text or a signature. A signed
            // block with empty text still MUST be replayed on the follow-up
            // request — dropping it makes Anthropic 400 the tool_use turn.
            .filter(|(_, (text, sig))| !text.is_empty() || !sig.is_empty())
            .map(|(idx, (text, sig))| {
                (idx, json!({"type": "thinking", "thinking": text, "signature": sig}))
            })
            .collect();
        all_thinking.extend(redacted_order);
        all_thinking.sort_by_key(|(idx, _)| *idx);
        let thinking_blocks: Vec<Value> = all_thinking.into_iter().map(|(_, b)| b).collect();
        if !thinking_blocks.is_empty() {
            yield crate::types::ChatChunk {
                choices: vec![],
                usage: None,
                anthropic_thinking_blocks: thinking_blocks,
                responses_reasoning_items: vec![],
            };
        }
        // If message_stop never arrived, the stream was cut mid-response.
        // This classifies as transient so the retry loop can re-request.
        if !message_stop_seen {
            Err(crate::client::ChatError {
                status: None,
                retry_after,
                kind: crate::client::ChatErrorKind::Transient,
                message: "incomplete stream: Anthropic stream ended without message_stop \
                          (partial response, safe to retry)"
                    .to_string(),
            })?;
        }
    };
    Ok(Box::pin(stream))
}

/// `anthropic-beta` values for a request, given the body [`build_body`] produced.
///
/// * interleaved thinking — reasoning *between* tool calls — is a beta only on
///   the **manual** dialect. Adaptive thinking interleaves on its own and the
///   header is unneeded (and ignored) there, so it rides only on `enabled`.
/// * the 1-hour cache TTL no longer requires its beta, but the header remains
///   harmless; it is kept so this fix doesn't quietly change caching too.
fn beta_headers(
    body: &Value,
    has_tools: bool,
    cache: CacheMode,
    ttl_1h: bool,
) -> Vec<&'static str> {
    let mut betas = Vec::new();
    let manual = body
        .get("thinking")
        .and_then(|t| t.get("type"))
        .and_then(Value::as_str)
        == Some("enabled");
    if manual && has_tools {
        betas.push("interleaved-thinking-2025-05-14");
    }
    if ttl_1h && cache == CacheMode::Ephemeral {
        betas.push("extended-cache-ttl-2025-04-11");
    }
    betas
}

/// Translate one Anthropic stream event into a [`ChatChunk`] (or `None` for
/// events with nothing for the accumulator: `ping`, `content_block_stop`, …).
///
/// `captured_bytes` is the running serialized-byte total of capture-for-replay
/// payload (redacted `data`, thinking deltas, signatures); the growth sites
/// below enforce [`crate::types::MAX_ACCUMULATED_BYTES`] and
/// [`crate::types::MAX_CAPTURED_ENTRIES`] on it before accumulating, because
/// none of that data flows through the [`Accumulator`]'s own byte budget.
///
/// `retry_after` is the streaming response's own `Retry-After`, which the
/// `"error"` arm hands to the retry loop; see [`chat_stream`].
#[allow(clippy::too_many_arguments)] // mirrors `build_body`'s signature
fn map_event(
    ev: &Value,
    tool_slot: &mut std::collections::HashMap<u64, usize>,
    next_tool: &mut usize,
    thinking_slot: &mut std::collections::HashMap<u64, (String, String)>,
    redacted_order: &mut Vec<(u64, Value)>,
    captured_bytes: &mut usize,
    message_stop_seen: &mut bool,
    retry_after: Option<std::time::Duration>,
) -> Result<Option<ChatChunk>> {
    map_event_with_warning(
        ev,
        tool_slot,
        next_tool,
        thinking_slot,
        redacted_order,
        captured_bytes,
        message_stop_seen,
        retry_after,
        crate::client::set_client_warning,
    )
}

#[allow(clippy::too_many_arguments)]
fn map_event_with_warning(
    ev: &Value,
    tool_slot: &mut std::collections::HashMap<u64, usize>,
    next_tool: &mut usize,
    thinking_slot: &mut std::collections::HashMap<u64, (String, String)>,
    redacted_order: &mut Vec<(u64, Value)>,
    captured_bytes: &mut usize,
    message_stop_seen: &mut bool,
    retry_after: Option<std::time::Duration>,
    on_warning: impl FnOnce(String),
) -> Result<Option<ChatChunk>> {
    let kind = ev.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "message_start" => {
            let u = ev.get("message").and_then(|m| m.get("usage"));
            Ok(Some(message_start_usage(u)))
        }
        "content_block_start" => {
            let idx = ev.get("index").and_then(Value::as_u64).unwrap_or(0);
            let block = ev.get("content_block");
            let block_type = block.and_then(|b| b.get("type")).and_then(Value::as_str);
            if block_type == Some("tool_use") {
                if tool_slot.len() >= crate::types::MAX_CAPTURED_ENTRIES {
                    return Err(anyhow::Error::new(crate::types::capture_overflow_error()));
                }
                let slot = *next_tool;
                tool_slot.insert(idx, slot);
                *next_tool += 1;
                let id = block
                    .and_then(|b| b.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let name = block
                    .and_then(|b| b.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                Ok(Some(tool_call_chunk(slot, Some(id), Some(name), None)))
            } else if block_type == Some("thinking") {
                if thinking_slot.len() >= crate::types::MAX_CAPTURED_ENTRIES {
                    return Err(anyhow::Error::new(crate::types::capture_overflow_error()));
                }
                thinking_slot.insert(idx, (String::new(), String::new()));
                Ok(None)
            } else if block_type == Some("redacted_thinking") {
                let data = block
                    .and_then(|b| b.get("data"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                *captured_bytes = captured_bytes.saturating_add(data.len());
                if *captured_bytes > crate::types::MAX_ACCUMULATED_BYTES
                    || redacted_order.len() >= crate::types::MAX_CAPTURED_ENTRIES
                {
                    return Err(anyhow::Error::new(crate::types::capture_overflow_error()));
                }
                redacted_order.push((idx, json!({"type": "redacted_thinking", "data": data})));
                Ok(None)
            } else {
                Ok(None)
            }
        }
        "content_block_delta" => {
            let idx = ev.get("index").and_then(Value::as_u64).unwrap_or(0);
            let delta = ev.get("delta");
            match delta.and_then(|d| d.get("type")).and_then(Value::as_str) {
                Some("text_delta") => {
                    let t = delta.and_then(|d| d.get("text")).and_then(Value::as_str);
                    Ok(t.map(|t| text_chunk(t.to_string())))
                }
                Some("thinking_delta") => {
                    let t = delta
                        .and_then(|d| d.get("thinking"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    *captured_bytes = captured_bytes.saturating_add(t.len());
                    if *captured_bytes > crate::types::MAX_ACCUMULATED_BYTES {
                        return Err(anyhow::Error::new(crate::types::capture_overflow_error()));
                    }
                    // An unknown block index (no matching `content_block_start`
                    // recorded it) must not silently default to thinking slot 0 —
                    // a stray delta belonging to a different block would corrupt
                    // slot 0's text. Ignore the delta, like `input_json_delta`
                    // does for tool slots below.
                    if let Some(entry) = thinking_slot.get_mut(&idx) {
                        entry.0.push_str(t);
                    }
                    Ok((!t.is_empty()).then(|| reasoning_chunk(t.to_string())))
                }
                Some("signature_delta") => {
                    let sig = delta
                        .and_then(|d| d.get("signature"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    *captured_bytes = captured_bytes.saturating_add(sig.len());
                    if *captured_bytes > crate::types::MAX_ACCUMULATED_BYTES {
                        return Err(anyhow::Error::new(crate::types::capture_overflow_error()));
                    }
                    if let Some(entry) = thinking_slot.get_mut(&idx) {
                        entry.1.push_str(sig);
                    }
                    Ok(None)
                }
                Some("input_json_delta") => {
                    let frag = delta
                        .and_then(|d| d.get("partial_json"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    // An unknown block index (no matching `content_block_start`
                    // recorded it) must not silently default to tool slot 0 —
                    // that would corrupt tool 0's arguments with a stray
                    // fragment belonging to a different block. Ignore the delta.
                    match tool_slot.get(&idx).copied() {
                        Some(slot) => Ok(Some(tool_call_chunk(
                            slot,
                            None,
                            None,
                            Some(frag.to_string()),
                        ))),
                        None => Ok(None),
                    }
                }
                _ => Ok(None),
            }
        }
        "message_stop" => {
            *message_stop_seen = true;
            Ok(None)
        }
        "message_delta" => {
            let usage = ev.get("usage");
            let out = usage
                .and_then(|u| u.get("output_tokens"))
                .and_then(Value::as_u64)
                .map(|n| u32::try_from(n).unwrap_or(u32::MAX))
                .unwrap_or(0);
            // Anthropic reports thinking spend only here, on the final
            // `message_delta`, nested a level deeper than the totals. It is part
            // of `output_tokens`, so it maps onto the OpenAI-shaped
            // `completion_tokens_details.reasoning_tokens` the UI already reads
            // for the OpenAI and Responses backends.
            let reasoning = usage
                .and_then(|u| u.get("output_tokens_details"))
                .and_then(|d| d.get("thinking_tokens"))
                .and_then(Value::as_u64)
                .map(|n| u32::try_from(n).unwrap_or(u32::MAX));
            let finish = ev
                .get("delta")
                .and_then(|d| d.get("stop_reason"))
                .and_then(Value::as_str)
                .map(|stop| match map_stop_reason(stop) {
                    Some(mapped) => mapped.to_string(),
                    None => {
                        // hrdr cannot know what a reason it has never seen means,
                        // and must not pretend it did: the value rides through
                        // verbatim (it carries the most information and invents
                        // no semantics), and the user is told by name that the
                        // reply may be incomplete. One-shot, through the same
                        // slot the turn loop already drains into a Notice.
                        on_warning(format!(
                            "hrdr does not recognize Anthropic stop_reason \
                             `{stop}`, and the reply may be incomplete"
                        ));
                        stop.to_string()
                    }
                });
            // One chunk carrying end-of-turn usage + the mapped finish_reason
            // (so truncation — Anthropic's `max_tokens` → `length` — is detected).
            let chunk = ChatChunk {
                choices: finish
                    .map(|fr| {
                        vec![ChunkChoice {
                            delta: Delta::default(),
                            finish_reason: Some(fr),
                        }]
                    })
                    .unwrap_or_default(),
                usage: (out > 0 || reasoning.is_some()).then(|| Usage {
                    completion_tokens: out,
                    completion_tokens_details: TokenDetails {
                        reasoning_tokens: reasoning,
                        ..Default::default()
                    },
                    ..Default::default()
                }),
                anthropic_thinking_blocks: vec![],
                responses_reasoning_items: vec![],
            };
            Ok((chunk.usage.is_some() || !chunk.choices.is_empty()).then_some(chunk))
        }
        "error" => {
            let err_obj = ev.get("error");
            let err_type = err_obj
                .and_then(|e| e.get("type"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let msg = err_obj
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            let kind = match err_type {
                // Anthropic's retryable server-side error types (`api_error` is
                // their 500-equivalent; `rate_limit_error` is 429). A
                // rate_limit_error carrying a credit/quota message is a spent
                // billing cap, not a rate limit — permanent until the user tops
                // up, so it must not be retried for six minutes.
                "rate_limit_error" | "overloaded_error" | "api_error"
                    if crate::retry::is_usage_limit_text(msg) =>
                {
                    crate::client::ChatErrorKind::UsageLimit
                }
                "rate_limit_error" | "overloaded_error" | "api_error" => {
                    crate::client::ChatErrorKind::Transient
                }
                _ => crate::client::ChatErrorKind::Other,
            };
            let err_msg = if err_type.is_empty() {
                format!("anthropic stream error: {msg}")
            } else {
                format!("anthropic stream error ({err_type}): {msg}")
            };
            Err(anyhow::Error::new(crate::client::ChatError {
                status: None,
                retry_after,
                kind,
                message: err_msg,
            }))
        }
        _ => Ok(None), // ping, content_block_stop, content_block_start(text), …
    }
}

/// Map an Anthropic `stop_reason` to the OpenAI `finish_reason` vocabulary —
/// `None` when hrdr does not recognize the reason.
///
/// The `None` is the point. An unrecognized reason could mean anything,
/// including "the output was cut short", and [`crate::Accumulator::truncated`]
/// matches only `"length" | "max_tokens"` — so folding an unknown into `stop`
/// reports half an answer as a whole one, and folding it into `length` reports
/// a *finished* reply (a refusal, say) as truncated. Both are silent and wrong,
/// so the choice is handed back to the caller, which passes the value through
/// verbatim and warns the user by name (see [`map_event`]). Keeping the mapping
/// itself total and side-effect-free is what lets the table test cover it.
fn map_stop_reason(stop: &str) -> Option<&'static str> {
    match stop {
        // Both of these are the reply ending early — one at the requested
        // output cap, one at the model's context window — so both have to reach
        // `truncated()`, which is what makes the turn loop say so.
        "max_tokens" | "model_context_window_exceeded" => Some("length"),
        "tool_use" => Some("tool_calls"),
        "end_turn" | "stop_sequence" => Some("stop"),
        // A refusal is a *finished* response the safety classifiers declined,
        // not a cut-off one, so mapping it to `length` would be its own silent
        // lie. `content_filter` is the OpenAI-shaped word, and the Responses backend
        // already maps its own filter stop onto that same string — see
        // [`crate::codex`]'s `map_finish_reason`.
        "refusal" => Some("content_filter"),
        // Deliberately not an arm: `pause_turn`, which Anthropic emits when its
        // *server-side* tool loop pauses a turn a follow-up request resumes.
        // Every tool hrdr sends is a plain `{name, description, input_schema}`
        // definition it executes itself, so no server-side loop exists to pause,
        // and there is no OpenAI-shaped word for "resume me" to map it onto. If
        // one ever does arrive, the warning below is the honest answer.
        _ => None,
    }
}

/// Read a `u64` counter from an Anthropic usage object.
fn usage_field(usage: Option<&Value>, key: &str) -> u64 {
    usage
        .and_then(|u| u.get(key))
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

/// A prompt-usage chunk from Anthropic's `message_start`: total prompt tokens
/// (`input` + both cache counters), with **both** cache portions surfaced —
/// reads as `cached_tokens`, writes as `cache_creation_input_tokens`.
///
/// `prompt_tokens` stays the inclusive total it has always been; the two cache
/// counters are a breakdown of it, not an addition to it. Both are needed
/// because the three parts are priced differently: a read is ~0.1x the input
/// rate, a write is a *premium* over it (1.25x at the 5-minute TTL, 2x at the
/// 1-hour one). Dropping the write counter — as this did before — priced every
/// cache write as plain input, and hrdr writes the cache on nearly every turn.
/// See [`crate::catalog::ModelCost::call_cost`].
fn message_start_usage(usage: Option<&Value>) -> ChatChunk {
    let cache_read = usage_field(usage, "cache_read_input_tokens");
    let cache_write = usage_field(usage, "cache_creation_input_tokens");
    let prompt = usage_field(usage, "input_tokens")
        .saturating_add(cache_read)
        .saturating_add(cache_write);
    let mut u = Usage {
        prompt_tokens: u32::try_from(prompt).unwrap_or(u32::MAX),
        ..Default::default()
    };
    if cache_read > 0 {
        u.prompt_tokens_details.cached_tokens = Some(u32::try_from(cache_read).unwrap_or(u32::MAX));
    }
    // Left `None` at zero, matching `cached_tokens` above: "the provider said
    // nothing" and "the provider said zero" must stay distinguishable, and a
    // request that wrote nothing has nothing to price.
    if cache_write > 0 {
        u.cache_creation_input_tokens = Some(u32::try_from(cache_write).unwrap_or(u32::MAX));
    }
    ChatChunk {
        choices: vec![],
        usage: Some(u),
        anthropic_thinking_blocks: vec![],
        responses_reasoning_items: vec![],
    }
}

#[cfg(feature = "fuzzing")]
pub(crate) fn fuzz_events(events: &[Value]) {
    let mut tool_slot = std::collections::HashMap::new();
    let mut next_tool = 0;
    let mut thinking_slot = std::collections::HashMap::new();
    let mut redacted_order = Vec::new();
    let mut captured_bytes = 0;
    let mut message_stop_seen = false;
    let mut acc = crate::types::Accumulator::new();

    for ev in events {
        if let Ok(Some(chunk)) = map_event_with_warning(
            ev,
            &mut tool_slot,
            &mut next_tool,
            &mut thinking_slot,
            &mut redacted_order,
            &mut captured_bytes,
            &mut message_stop_seen,
            None,
            |_| {},
        ) {
            let _ = acc.absorb(&chunk);
        }
    }
    assert!(tool_slot.len() <= crate::types::MAX_CAPTURED_ENTRIES);
    assert!(thinking_slot.len() <= crate::types::MAX_CAPTURED_ENTRIES);
    assert!(redacted_order.len() <= crate::types::MAX_CAPTURED_ENTRIES);
    let _ = acc.into_message();
}

#[cfg(feature = "fuzzing")]
pub(crate) fn fuzz_thinking_config(model: &str, effort: Option<&str>, max_tokens: u32) {
    let shape = thinking_config(model, effort, max_tokens);
    if let ThinkingShape::Manual { budget, .. } = shape {
        assert!(budget >= 1024);
        assert!(budget < max_tokens);
        assert!(budget <= MAX_THINKING_BUDGET);
    }
}

#[cfg(test)]
mod tests;
