#![no_main]

use hrdr_agent::{
    Session,
    SessionState,
};
use libfuzzer_sys::fuzz_target;

/// Bound per-input zstd/jsonl decoding in the fuzzer so zip-bomb mutations stay
/// fast and OOM-safe while exercising the exact bounded-read path.
const MAX_FUZZ_DECODE_BYTES: u64 = 256 * 1024;

fuzz_target!(|data: &[u8]| {
    hrdr_agent::fuzz::fuzz_transcript_jsonl_bytes(data, MAX_FUZZ_DECODE_BYTES);
    hrdr_agent::fuzz::fuzz_transcript_zst_bytes(data, MAX_FUZZ_DECODE_BYTES);

    let Ok(s) = std::str::from_utf8(data) else {
        return;
    };

    for line in s.lines().take(64) {
        hrdr_agent::fuzz::fuzz_transcript_record_line(line);
    }

    if let Ok(session) = serde_json::from_str::<Session>(s) {
        let _ = session.state.restored();
    }
    if let Ok(state) = serde_json::from_str::<SessionState>(s) {
        let _ = state.restored();
    }
});
