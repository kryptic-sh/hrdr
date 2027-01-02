//! `hrdr-llm` — a thin, provider-agnostic OpenAI chat-completions client.
//!
//! Points at any `/v1/chat/completions` endpoint via `base_url` (OpenAI,
//! `infr`, llama.cpp, OpenRouter, …). Supports native tool calls and SSE
//! streaming with tool-call reassembly via [`Accumulator`].

// Every test in this crate — including one written tomorrow by someone who read none
// of this — runs with `$HOME` and the XDG roots pointed at a throwaway directory. The
// `extern crate` is what links `hrdr-test-support`'s life-before-main ctor into this
// test binary; rustc drops a dependency nothing references, and a dropped ctor is a
// test writing the developer's real sessions. Do not remove it.
#[cfg(test)]
extern crate hrdr_test_support;

mod anthropic;
pub mod capped_read;
pub mod catalog;
mod chatgpt_plan;
mod client;
mod codex;
mod codex_quota;
mod endpoint;
pub mod fs;
mod go_quota;
pub mod media;
mod pacing;
mod pdf;
mod quota;
mod ratelimit;
mod retry;
pub mod secrets;
pub mod sse;
mod tls;
mod types;

pub use chatgpt_plan::{
    CHATGPT_USAGE_URL,
    is_unreadable_reasoning,
};
#[doc(hidden)]
pub use client::{
    Backend,
    CHAT_ENDPOINT_PHRASE,
    ChatError,
    ChatErrorKind,
    ChatStream,
    Client,
    ClientWarning,
    StreamTimeouts,
    UNNAMED_MODEL,
    is_anthropic_backend,
    is_local_host,
    serve_response,
    take_client_warning,
    url_host,
};
pub use endpoint::display_endpoint;
pub use fs::{
    is_hrdr_temp_name,
    owner_only_options,
    owner_only_options_no_follow,
    sibling_with_suffix,
    temp_target_name,
    unique_sibling_path,
    write_atomic,
};
pub use media::{
    Attachment,
    AttachmentError,
    MediaType,
    TokenTarget,
    sha256_hex,
};
pub use pacing::{
    AdmissionGuard,
    DEFAULT_MAX_CONCURRENT_REQUESTS,
    DEFAULT_RATE_LIMIT_COOLDOWN,
    GatePolicy,
    HEADER_MAX_WAIT,
    ProviderGate,
    ProviderKey,
    gate_for,
};
pub use quota::{
    QuotaMeter,
    QuotaMeterStatus,
    QuotaPool,
    QuotaPoolState,
    QuotaReport,
    UsageSource,
};
pub use ratelimit::{
    RateLimitBucket,
    RateLimits,
};
pub use retry::{
    MAX_BACKOFF,
    RetryAttempt,
    RetryBudget,
    RetryPolicy,
    UnsupportedParam,
    is_context_overflow,
    is_transient,
    retry_after_hint,
    unsupported_param,
};
pub use sse::{
    SseDecoder,
    SseEvent,
    SseOverflow,
};
pub use tls::{
    client_builder,
    crypto_provider,
    unsupported_cpu,
};
pub use types::{
    Accumulator,
    CacheMode,
    ChatChunk,
    ChatMessage,
    ChatRequest,
    ChunkChoice,
    CompactionReason,
    Delta,
    FunctionCall,
    FunctionDef,
    FunctionDelta,
    MessageOrigin,
    RequestParams,
    Role,
    ToolCall,
    ToolCallDelta,
    ToolDef,
    Usage,
    apply_cache_breakpoints,
    normalize_effort,
};

#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub mod fuzz {
    pub fn fuzz_openai_chunks(payloads: &[&str]) {
        crate::client::fuzz_openai_chunks(payloads);
    }

    pub fn fuzz_openai_meta_and_headers(raw: &str) {
        crate::client::fuzz_openai_meta_and_headers(raw);
    }

    pub fn fuzz_anthropic_events(events: &[serde_json::Value]) {
        crate::anthropic::fuzz_events(events);
    }

    pub fn fuzz_anthropic_thinking_config(model: &str, effort: Option<&str>, max_tokens: u32) {
        crate::anthropic::fuzz_thinking_config(model, effort, max_tokens);
    }

    pub fn fuzz_codex_events(events: &[serde_json::Value]) {
        crate::codex::fuzz_events(events);
    }
}
