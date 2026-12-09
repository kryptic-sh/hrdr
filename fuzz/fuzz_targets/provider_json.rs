#![no_main]

use libfuzzer_sys::fuzz_target;
use serde_json::Value;

const EFFORTS: &[Option<&str>] = &[
    None,
    Some(""),
    Some("none"),
    Some("minimal"),
    Some("low"),
    Some("medium"),
    Some("high"),
    Some("xhigh"),
    Some("max"),
    Some("bogus"),
];

fuzz_target!(|data: &[u8]| {
    let Ok(s) = std::str::from_utf8(data) else {
        return;
    };

    // OpenAI streaming chunks, error/usage text, model metadata, and Retry-After headers.
    let lines: Vec<&str> = s.lines().take(64).collect();
    if !lines.is_empty() {
        hrdr_llm::fuzz::fuzz_openai_chunks(&lines);
    }
    hrdr_llm::fuzz::fuzz_openai_chunks(&[s]);
    hrdr_llm::fuzz::fuzz_openai_meta_and_headers(s);

    // Collect JSON event sequences for Anthropic and Codex event mappers.
    let mut events: Vec<Value> = Vec::new();
    if let Ok(val) = serde_json::from_str::<Value>(s) {
        match val {
            Value::Array(arr) => events.extend(arr.into_iter().take(64)),
            other => events.push(other),
        }
    } else {
        for line in &lines {
            if let Ok(val) = serde_json::from_str::<Value>(line) {
                events.push(val);
            }
        }
    }

    if !events.is_empty() {
        hrdr_llm::fuzz::fuzz_anthropic_events(&events);
        hrdr_llm::fuzz::fuzz_codex_events(&events);
    }

    // Anthropic model classifier + thinking budget bounds.
    let selector = data.first().copied().unwrap_or(0) as usize;
    let effort = EFFORTS[selector % EFFORTS.len()];
    let max_tokens = if data.len() >= 4 {
        u32::from_le_bytes([data[0], data[1], data[2], data[3]])
    } else {
        8192
    };
    hrdr_llm::fuzz::fuzz_anthropic_thinking_config(s, effort, max_tokens);
});
