#![no_main]

use hrdr_llm::{
    SseDecoder,
    SseEvent,
    SseOverflow,
};
use libfuzzer_sys::fuzz_target;

fn decode_all(input: &[u8]) -> Result<Vec<SseEvent>, SseOverflow> {
    let mut dec = SseDecoder::new();
    dec.push(input)?;
    let mut events = dec.drain();
    events.extend(dec.finish()?);
    assert_eq!(dec.buffered_bytes(), 0);
    Ok(events)
}

fn decode_chunked(input: &[u8], pattern: u8) -> Result<Vec<SseEvent>, SseOverflow> {
    let mut dec = SseDecoder::new();
    let mut events = Vec::new();
    let mut pos = 0usize;
    let mut chunk_len = (pattern as usize & 0x0f) + 1;
    let step = ((pattern >> 4) as usize & 0x07) + 1;
    let inject_empty = pattern & 0x80 != 0;

    if inject_empty {
        dec.push(&[])?;
        events.extend(dec.drain());
    }
    while pos < input.len() {
        let end = (pos + chunk_len).min(input.len());
        dec.push(&input[pos..end])?;
        events.extend(dec.drain());
        if inject_empty {
            dec.push(&[])?;
            events.extend(dec.drain());
        }
        pos = end;
        chunk_len = ((chunk_len + step - 1) % 31) + 1;
    }
    events.extend(dec.finish()?);
    assert_eq!(dec.buffered_bytes(), 0);
    Ok(events)
}

fn decode_by_byte(input: &[u8]) -> Result<Vec<SseEvent>, SseOverflow> {
    let mut dec = SseDecoder::new();
    let mut events = Vec::new();
    for b in input {
        dec.push(std::slice::from_ref(b))?;
        events.extend(dec.drain());
    }
    events.extend(dec.finish()?);
    assert_eq!(dec.buffered_bytes(), 0);
    Ok(events)
}

fuzz_target!(|data: &[u8]| {
    let whole = decode_all(data);
    let pattern = data.first().copied().unwrap_or(0) ^ data.last().copied().unwrap_or(0);
    let chunked = decode_chunked(data, pattern);
    assert_eq!(whole, chunked);

    if data.len() <= 2048 {
        let by_byte = decode_by_byte(data);
        assert_eq!(whole, by_byte);
    }
});
