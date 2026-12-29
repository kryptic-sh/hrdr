//! Fuzzing entry points for the OpenAI-shaped parsers.

use super::models::{
    MAX_ADVERTISED_CONTEXT,
    ModelsResponse,
    context_field,
};
use super::retry_after::parse_imf_fixdate;
use super::truncate_error_text;
use crate::types::ChatChunk;

pub(crate) fn fuzz_openai_chunks(payloads: &[&str]) {
    let mut acc = crate::types::Accumulator::new();
    for payload in payloads {
        if let Ok(chunk) = serde_json::from_str::<ChatChunk>(payload) {
            let _ = acc.absorb(&chunk);
        }
        let _ = truncate_error_text(payload);
        let _ = crate::retry::is_usage_limit_text(payload);
    }
    let msg = acc.into_message();
    if let Some(calls) = &msg.tool_calls {
        assert!(calls.len() <= 1024);
        for call in calls {
            let _ = call.function.parsed_input();
        }
    }
}

pub(crate) fn fuzz_openai_meta_and_headers(raw: &str) {
    let _ = serde_json::from_str::<ModelsResponse>(raw);
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(raw)
        && let Some(ctx) = context_field(&val)
    {
        assert!((1..=MAX_ADVERTISED_CONTEXT).contains(&ctx));
    }
    if let Some(d) = parse_imf_fixdate(raw) {
        assert!(d <= crate::MAX_BACKOFF);
    }
    // The same header bytes can be a rate-limit reset instead: a bare delta or
    // an RFC 3339 timestamp, and neither may panic on a hostile offset.
    let _ = crate::ratelimit::reset_in_seconds(raw, 0);
    let _ = crate::ratelimit::rfc3339_unix(raw);
}
