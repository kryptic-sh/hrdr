//! Deterministic fuzz-style stress of the OpenAI-shaped parsers.

use super::*;

// ── deterministic property / fuzz-style stress tests ──────────────────────

struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn gen_range(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }
}

fn mutate_text(seed: &str, rng: &mut Rng) -> String {
    const INSERTS: &[&str] = &[
        "null",
        "true",
        "false",
        "0",
        "-1",
        "18446744073709551615",
        "99999999999999999999999999",
        "\"\"",
        "{}",
        "[]",
        "{\"error\":{\"code\":429,\"message\":\"rate_limit\"}}",
        "\"🦀\\u0000€\"",
        ":",
        ",",
        "\"",
        "\\",
        "\n",
        "\r",
        "\0",
    ];
    let mut chars: Vec<char> = seed.chars().collect();
    let ops = 1 + rng.gen_range(5);
    for _ in 0..ops {
        match rng.gen_range(4) {
            0 if !chars.is_empty() => {
                let idx = rng.gen_range(chars.len());
                chars.remove(idx);
            }
            1 => {
                let pos = rng.gen_range(chars.len() + 1);
                let piece = INSERTS[rng.gen_range(INSERTS.len())];
                chars.splice(pos..pos, piece.chars());
            }
            2 if !chars.is_empty() => {
                let new_len = rng.gen_range(chars.len() + 1);
                chars.truncate(new_len);
            }
            _ if !chars.is_empty() => {
                let idx = rng.gen_range(chars.len());
                let replacement =
                    ['{', '}', '[', ']', '"', ':', ',', '0', '9', '-', ' ', '€'][rng.gen_range(12)];
                chars[idx] = replacement;
            }
            _ => {}
        }
    }
    chars.into_iter().collect()
}

#[test]
fn prop_openai_provider_json_usage_tool_calls_and_headers_fuzz() {
    use crate::types::Accumulator;

    const CHUNK_SEEDS: &[&str] = &[
        r#"{"choices":[{"delta":{"content":"hello world"},"finish_reason":null}]}"#,
        r#"{"choices":[{"delta":{"reasoning_content":"step 1","reasoning":"dup"}}]}"#,
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"read","arguments":"{\"path\":\"a.rs\"}"}}]}}]}"#,
        r#"{"choices":[{"delta":{"tool_calls":[{"index":18446744073709551615,"id":"","function":{"name":"x","arguments":"{bad"}}]}}]}"#,
        r#"{"choices":[],"usage":{"prompt_tokens":1200,"completion_tokens":400,"prompt_tokens_details":{"cached_tokens":900},"completion_tokens_details":{"reasoning_tokens":120},"cache_creation_input_tokens":50}}"#,
        r#"{"choices":null,"usage":{"prompt_tokens":4294967295,"completion_tokens":0,"prompt_tokens_details":null,"completion_tokens_details":null}}"#,
        r#"{"choices":[{"delta":null,"finish_reason":"tool_calls"}]}"#,
        r#"{"error":{"message":"rate limit exceeded","code":429,"type":"rate_limit_error"}}"#,
        r#"{"error":{"message":"insufficient_quota","code":"insufficient_quota"}}"#,
        r#"{"error":null,"choices":[]}"#,
    ];

    const META_SEEDS: &[&str] = &[
        r#"{"data":[{"id":"gpt-5","max_model_len":128000}]}"#,
        r#"{"data":[{"id":"local","top_provider":{"context_length":"262144"}}]}"#,
        r#"{"n_ctx":9999999999,"default_generation_settings":{"n_ctx":32768}}"#,
        r#"{"max_context_length":0,"context_window":-5,"context_size":"not-a-number"}"#,
        r#"{"max_input_tokens":18446744073709551615}"#,
    ];

    const RETRY_AFTER_SEEDS: &[&str] = &[
        "0",
        "1",
        "60",
        "99999999999999999999",
        "-5",
        "Sun, 06 Nov 1994 08:49:37 GMT",
        "Thu, 01 Jan 1970 00:00:00 GMT",
        "Wed, 31 Dec 1969 23:59:59 GMT",
        "Fri, 31 Dec 9999 23:59:59 GMT",
        "Mon, 00 Jan 0000 00:00:00 GMT",
        "Mon, 32 Dec -2147483648 99:99:99 GMT",
        "garbage GMT",
        "",
    ];

    // Valid seeds still parse as expected.
    let text_chunk: ChatChunk = serde_json::from_str(CHUNK_SEEDS[0]).unwrap();
    assert_eq!(
        text_chunk.choices[0].delta.content.as_deref(),
        Some("hello world")
    );
    let usage_chunk: ChatChunk = serde_json::from_str(CHUNK_SEEDS[4]).unwrap();
    let usage = usage_chunk.usage.unwrap();
    assert_eq!((usage.prompt_tokens, usage.completion_tokens), (1200, 400));
    assert_eq!(usage.cached_tokens(), Some(900));
    assert_eq!(usage.reasoning_tokens(), Some(120));
    assert_eq!(usage.cache_creation_tokens(), Some(50));

    let mut rng = Rng(0x09E4_A100_0000_0002);

    // Mutated OpenAI streaming chunks fed through deserialization + Accumulator.
    for _ in 0..350 {
        let mut acc = Accumulator::with_budget(64 * 1024);
        let n_events = 1 + rng.gen_range(6);
        for _ in 0..n_events {
            let base = CHUNK_SEEDS[rng.gen_range(CHUNK_SEEDS.len())];
            let payload = if rng.gen_range(4) == 0 {
                base.to_string()
            } else {
                mutate_text(base, &mut rng)
            };
            if let Ok(chunk) = serde_json::from_str::<ChatChunk>(&payload) {
                let _ = acc.absorb(&chunk);
            }
            let _ = truncate_error_text(&payload);
            let _ = crate::retry::is_usage_limit_text(&payload);
        }
        let msg = acc.into_message();
        if let Some(calls) = &msg.tool_calls {
            assert!(calls.len() <= 1024);
            for call in calls {
                let _ = call.function.parsed_input();
            }
        }
    }

    // Mutated /v1/models and /props metadata payloads.
    for _ in 0..200 {
        let base = META_SEEDS[rng.gen_range(META_SEEDS.len())];
        let payload = mutate_text(base, &mut rng);
        let _ = serde_json::from_str::<ModelsResponse>(&payload);
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&payload)
            && let Some(ctx) = context_field(&val)
        {
            assert!((1..=MAX_ADVERTISED_CONTEXT).contains(&ctx));
        }
    }

    // Retry-After date/delta parser under mutated/hostile header strings.
    for seed in RETRY_AFTER_SEEDS {
        if let Some(d) = parse_imf_fixdate(seed) {
            assert!(d <= crate::MAX_BACKOFF);
        }
    }
    for _ in 0..200 {
        let base = RETRY_AFTER_SEEDS[rng.gen_range(RETRY_AFTER_SEEDS.len())];
        let raw = mutate_text(base, &mut rng);
        if let Some(d) = parse_imf_fixdate(&raw) {
            assert!(d <= crate::MAX_BACKOFF);
        }
        let mut headers = reqwest::header::HeaderMap::new();
        if let Ok(hv) = reqwest::header::HeaderValue::from_str(&raw) {
            headers.insert(reqwest::header::RETRY_AFTER, hv);
            if let Some(d) = retry_after_from_headers(&headers) {
                assert!(d <= crate::MAX_BACKOFF);
            }
        }
    }
}
