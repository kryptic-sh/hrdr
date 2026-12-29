//! Rough local token estimates for text, tools and messages.

use hrdr_llm::{
    TokenTarget,
    ToolDef,
};

use crate::{
    Agent,
    ChatMessage,
};

/// Very rough token estimate (~4 characters per token) for `text`. Used only as
/// a fallback when the server reports no usage — good enough for the context bar
/// + auto-compaction, not for billing.
pub(crate) fn estimate_tokens(text: &str) -> u32 {
    (text.len() / 4) as u32
}

/// Estimate the prompt tokens of the request's `tools[]` block, on the same
/// ~4-bytes-per-token basis as [`estimate_tokens`]: each tool's name,
/// description and JSON-serialized parameter schema, plus a small per-tool
/// structural overhead for the wrapper object's keys.
///
/// These are counted because they *ride on every request*. hrdr advertises a
/// large tool surface whose schemas run to several thousand tokens, and the
/// server charges for them on every single call — so leaving them out of the
/// no-usage fallback understated `last_prompt_tokens` by a constant multi-thousand
/// token offset, exactly on the endpoints that have no counter of their own. That
/// figure drives auto-compaction, pruning and the frontends' context gauge, so the
/// omission made compaction fire late (a hard context-overflow 400, recoverable
/// only by burning a request) while the gauge quietly lied.
///
/// Serializing the schemas is not free, so callers estimate once per turn from
/// the `defs` the turn already built rather than per round.
pub(crate) fn estimate_tokens_in_tools(tools: &[ToolDef]) -> u32 {
    tools
        .iter()
        .map(|t| {
            let schema = serde_json::to_string(&t.function.parameters)
                .map(|s| s.len())
                .unwrap_or(0);
            (t.function.name.len() + t.function.description.len() + schema) as u32 / 4 + 4
        })
        .sum()
}

/// Estimate the prompt tokens of a whole request: each message's content and any
/// tool-call names/arguments, plus a small per-message overhead for the role and
/// structural tokens the chat template adds, plus what any attachments cost.
///
/// The attachments are counted because they contribute no *text*: a screenshot
/// costs the request more than a page of prose and was landing in this sum as
/// zero, so an image-heavy session's gauge read near-empty and its compaction
/// trigger fired late or never.
///
/// `target` is what an image costs where this history is going — the endpoint's
/// dialect, from `Client::token_target` at every call site that has an agent to
/// ask. The two dialects charge an image differently enough to move the
/// compaction trigger (a 4K screenshot is ~3× dearer on Anthropic than on
/// OpenAI), so pricing every attachment at the dearer one made an
/// OpenAI-endpoint session compact early on nothing but its own arithmetic. It
/// is a parameter rather than a property of the attachment because the same
/// bytes outlive any one estimate: a `/model` switch to another provider
/// re-prices the whole history.
///
/// Messages only — the `tools[]` block is [`estimate_tokens_in_tools`]'s job,
/// because it is per-turn state rather than per-message and callers cache it.
pub(crate) fn estimate_tokens_in_messages(messages: &[ChatMessage], target: TokenTarget) -> u32 {
    messages
        .iter()
        .map(|m| {
            let content = m.content.as_deref().map(str::len).unwrap_or(0);
            let calls = m
                .tool_calls
                .as_ref()
                .map(|tcs| {
                    tcs.iter()
                        .map(|c| c.function.name.len() + c.function.arguments.len())
                        .sum::<usize>()
                })
                .unwrap_or(0);
            let attached: u32 = m
                .attachments
                .iter()
                .map(|a| a.estimated_tokens(target))
                .fold(0, u32::saturating_add);
            ((content + calls) as u32 / 4 + 4).saturating_add(attached)
        })
        .sum()
}

impl Agent {
    /// Estimate the next request's prompt against a specific provider token
    /// target, including the tool schemas and provider-priced attachments.
    pub(crate) fn estimated_context_for(&self, target: TokenTarget) -> u32 {
        estimate_tokens_in_messages(&self.messages, target)
            .saturating_add(estimate_tokens_in_tools(&self.tools.defs()))
    }
}
