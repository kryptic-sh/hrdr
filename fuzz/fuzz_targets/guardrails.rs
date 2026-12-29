#![no_main]

use std::sync::OnceLock;

use hrdr_tools::{
    Guardrail,
    check_guardrails,
    default_guardrails,
};
use libfuzzer_sys::fuzz_target;

static RAILS: OnceLock<Vec<Guardrail>> = OnceLock::new();

fuzz_target!(|data: &[u8]| {
    let Ok(s) = std::str::from_utf8(data) else {
        return;
    };

    let rails = RAILS.get_or_init(default_guardrails);
    let _ = check_guardrails(s, rails);
});
