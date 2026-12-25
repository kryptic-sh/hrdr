//! Incremental SSE (Server-Sent Events) decoder.
//!
//! Feed raw byte chunks with [`SseDecoder::push`]; drain complete events with
//! [`SseDecoder::drain`].  The decoder is spec-correct (HTML Living Standard §9.2):
//!
//! - Events are terminated by a blank line (`\n\n` or `\r\n\r\n`).
//! - Multiple `data:` lines in one event are folded with `\n`.
//! - The `event:` field sets the event type.
//! - One leading ASCII space after the colon is stripped (per spec §9.2.6).
//! - `id:`, `retry:`, and comment lines (`:`) are silently ignored.
//!
//! **Chunk-split safety.** Because `0x0A` (LINE FEED) never appears inside a
//! multi-byte UTF-8 sequence, buffering raw bytes per-line is safe: a codepoint
//! split across two `push` calls is buffered whole inside `line_buf` and decoded
//! only when the terminating `\n` arrives.  No bytes are lost or corrupted.

/// Hard cap on how large `line_buf` (one partial line) or `cur_data` (one
/// event's folded `data:` value) may grow before the decoder stops
/// accumulating further bytes for the offending line/event. Bounds memory
/// against a broken or hostile server that never sends a terminating newline
/// (or blank line) — without this, [`SseDecoder::push`] would grow these
/// buffers without limit for as long as bytes keep arriving. Tens of MB is
/// far beyond any legitimate SSE line or event payload (chat deltas run
/// bytes to low KB).
const MAX_BUFFER_BYTES: usize = 32 * 1024 * 1024;

/// One complete SSE event, yielded by [`SseDecoder`] after its blank-line
/// terminator is received.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SseEvent {
    /// The `event:` field value, if present.
    pub event: Option<String>,
    /// The `data:` value — multiple `data:` lines are folded with `\n` per
    /// the SSE spec (§9.2.6: append field value then U+000A to the data buffer).
    pub data: String,
}

/// Error returned by [`SseDecoder::push`] and [`SseDecoder::finish`] when the
/// decoder has encountered data exceeding `MAX_BUFFER_BYTES` in a single line
/// or event payload — a broken or hostile server that never terminates a line
/// or event. The decoder continues to operate (excess bytes are discarded) and
/// its internal buffers stay bounded; this error signals the caller that the
/// stream is misbehaved and any events yielded by [`SseDecoder::drain`] since
/// the last successful call may be truncated and must not be processed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseOverflow;

impl std::fmt::Display for SseOverflow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "SSE stream overflow: received data exceeding 32 MiB limit; \
             broken or hostile server",
        )
    }
}

impl std::error::Error for SseOverflow {}

/// Incremental SSE decoder.
///
/// Feed raw byte chunks with [`Self::push`]; drain complete events with
/// [`Self::drain`].
///
/// # Example
///
/// ```
/// # use hrdr_llm::SseDecoder;
/// let mut dec = SseDecoder::new();
/// dec.push(b"data: hello\n\n").unwrap();
/// let events = dec.drain();
/// assert_eq!(events[0].data, "hello");
/// ```
pub struct SseDecoder {
    /// Raw bytes accumulated for the current partial line (not yet `\n`-terminated).
    line_buf: Vec<u8>,
    /// `event:` field for the current event block.
    cur_event: Option<String>,
    /// Accumulated `data:` value; multiple `data:` lines joined by `\n`.
    cur_data: String,
    /// Whether any `data:` line has been seen in the current event block.
    cur_data_started: bool,
    /// Complete events ready for the next [`Self::drain`] call.
    ready: Vec<SseEvent>,
    /// Set once [`MAX_BUFFER_BYTES`] has been hit and excess bytes were
    /// discarded rather than buffered.
    overflowed: bool,
}

impl SseDecoder {
    /// Create a new, empty decoder.
    pub fn new() -> Self {
        Self {
            line_buf: Vec::new(),
            cur_event: None,
            cur_data: String::new(),
            cur_data_started: false,
            ready: Vec::new(),
            overflowed: false,
        }
    }

    /// Feed a raw byte chunk.  Call [`Self::drain`] after each push to retrieve
    /// any complete events that these bytes completed.
    ///
    /// Bytes belonging to a single unterminated line beyond `MAX_BUFFER_BYTES`
    /// are discarded rather than buffered — a broken or hostile server that
    /// never sends a newline must not grow memory without bound.
    ///
    /// # Errors
    ///
    /// Returns [`SseOverflow`] when this push caused the decoder to exceed
    /// `MAX_BUFFER_BYTES` in a single line or event payload (or when overflow
    /// was already flagged by an earlier call). The excess bytes are discarded
    /// and internal buffers stay bounded, but any [`SseEvent`]s from
    /// [`Self::drain`] since the last successful push may be truncated and must
    /// not be processed.
    pub fn push(&mut self, bytes: &[u8]) -> Result<(), SseOverflow> {
        // A line at a time: copy each newline-free segment in one go, keeping
        // only what fits under the cap, then flush at its newline.
        let mut rest = bytes;
        loop {
            let newline = rest.iter().position(|&b| b == b'\n');
            let segment = &rest[..newline.unwrap_or(rest.len())];
            let room = MAX_BUFFER_BYTES.saturating_sub(self.line_buf.len());
            if segment.len() > room {
                self.overflowed = true;
            }
            self.line_buf
                .extend_from_slice(&segment[..segment.len().min(room)]);
            let Some(at) = newline else {
                break;
            };
            self.flush_line();
            rest = &rest[at + 1..];
        }
        if self.overflowed {
            Err(SseOverflow)
        } else {
            Ok(())
        }
    }

    /// Flush the current line buffer: decode, classify the field, and on a
    /// blank line emit any complete pending event to the ready queue.
    fn flush_line(&mut self) {
        // 0x0A (LF) never appears inside a multi-byte UTF-8 sequence, so every
        // `line_buf` produced by splitting on `\n` is a complete sequence of
        // UTF-8 codepoints — UTF-8 decoding is safe even if the *original*
        // chunk boundary split a codepoint mid-byte.
        let mut raw = std::mem::take(&mut self.line_buf);
        let decoded = String::from_utf8_lossy(&raw);
        // Strip a trailing CR so CRLF (\r\n) line endings work transparently.
        self.take_line(decoded.strip_suffix('\r').unwrap_or(&decoded));
        drop(decoded);
        // Hand the buffer back with its capacity, so the next line does not
        // regrow it from nothing — a line arrives per streamed token. The
        // decoder lives for one stream, and `push` caps what it can hold.
        raw.clear();
        self.line_buf = raw;
    }

    /// Classify one decoded line: on a blank line emit any complete pending
    /// event to the ready queue, otherwise fold in its `data:` or `event:`.
    fn take_line(&mut self, line: &str) {
        if line.is_empty() {
            // Blank line = event terminator.  Emit only when at least one
            // `data:` line was seen (suppress comment-only or `event:`-only
            // blocks, and the initial blank line some transports send).
            if self.cur_data_started {
                self.ready.push(SseEvent {
                    event: self.cur_event.take(),
                    data: std::mem::take(&mut self.cur_data),
                });
                self.cur_data_started = false;
            } else {
                self.cur_event = None;
            }
            return;
        }

        if let Some(rest) = line.strip_prefix("data:") {
            // Strip exactly one leading space per spec §9.2.6.
            let value = rest.strip_prefix(' ').unwrap_or(rest);
            // Cap the folded `data:` value at MAX_BUFFER_BYTES: an event whose
            // blank-line terminator never arrives could otherwise accumulate
            // `data:` lines forever. Account for the folding '\n' up front so
            // the total never exceeds the cap even after appending it.
            let sep_len = if self.cur_data_started { 1 } else { 0 };
            let remaining = MAX_BUFFER_BYTES.saturating_sub(self.cur_data.len() + sep_len);
            if remaining == 0 {
                self.overflowed = true;
            } else {
                if self.cur_data_started {
                    self.cur_data.push('\n');
                }
                if value.len() <= remaining {
                    self.cur_data.push_str(value);
                } else {
                    // Truncate at a char boundary so we never split a UTF-8
                    // sequence and produce an invalid `String`.
                    let mut cut = remaining;
                    while cut > 0 && !value.is_char_boundary(cut) {
                        cut -= 1;
                    }
                    self.cur_data.push_str(&value[..cut]);
                    self.overflowed = true;
                }
                self.cur_data_started = true;
            }
        } else if let Some(rest) = line.strip_prefix("event:") {
            let value = rest.strip_prefix(' ').unwrap_or(rest);
            self.cur_event = Some(value.to_string());
        }
        // `id:`, `retry:`, and `:` (comment) lines are intentionally ignored.
    }

    /// Drain and return all complete events accumulated since the last call.
    /// Returns an empty `Vec` when no events are ready.
    pub fn drain(&mut self) -> Vec<SseEvent> {
        std::mem::take(&mut self.ready)
    }

    /// Number of raw bytes currently held in internal buffers (partial line +
    /// partial event data) that have not yet been emitted as a complete event.
    pub fn buffered_bytes(&self) -> usize {
        self.line_buf.len() + self.cur_data.len()
    }

    /// Flush at end-of-stream: emit any event whose `data:` was received but
    /// whose blank-line terminator never arrived (the byte stream closed right
    /// after the last line). This restores the leniency of a line-based parser
    /// — many OpenAI-compatible servers end with `data: [DONE]\n` (or even no
    /// trailing newline) rather than a spec `\n\n`, and the final event must not
    /// be silently dropped (which would look like a truncated stream). Returns
    /// the trailing events plus anything still queued.
    ///
    /// # Errors
    ///
    /// Returns [`SseOverflow`] when overflow was flagged by an earlier
    /// [`Self::push`] call **or** when flushing the trailing line here trips the
    /// cap for the first time — an unterminated final `data:` line is only
    /// parsed at EOF, so `push` had no way to see it coming. Either way the
    /// buffered data may be truncated and must not be treated as a complete
    /// event stream, so every pending event is discarded rather than returned.
    pub fn finish(&mut self) -> Result<Vec<SseEvent>, SseOverflow> {
        // A trailing line with no terminating `\n` is still a complete line at EOF.
        if !self.overflowed && !self.line_buf.is_empty() {
            self.flush_line();
        }
        // Recheck: the flush above parses a `data:` line that `push` never saw,
        // and that parse can hit the cap itself and truncate the value. Checking
        // only on entry would hand the caller a silently truncated event under
        // an `Ok`, which every backend reads as "these events are intact" and
        // feeds straight into JSON parsing — turning a clean overflow into a
        // misleading parse error.
        if self.overflowed {
            // Drop everything buffered so a later `finish`/`drain` cannot leak
            // the truncated event either.
            self.ready.clear();
            self.line_buf.clear();
            self.cur_data.clear();
            self.cur_data_started = false;
            self.cur_event = None;
            return Err(SseOverflow);
        }
        // A `data:` block with no blank-line terminator is still a complete event
        // once the stream ends.
        if self.cur_data_started {
            self.ready.push(SseEvent {
                event: self.cur_event.take(),
                data: std::mem::take(&mut self.cur_data),
            });
            self.cur_data_started = false;
        }
        Ok(std::mem::take(&mut self.ready))
    }
}

impl Default for SseDecoder {
    fn default() -> Self {
        Self::new()
    }
}

/// One step of the per-chunk SSE drain shared by every backend's `chat_stream`
/// loop: pull the next byte chunk (or EOF) off `bytes`, feed it to `decoder`,
/// and return the complete events plus whether the stream ended. Errors are
/// typed the same way in all three backends — a mid-body transport error is
/// `Transient` (the reply was partial, safe to retry; an untyped error would
/// slip past the agent's retry classifier), a gap past `idle` is `Timeout`,
/// and overflow is `Other` — so the retry loop classifies them identically no
/// matter which backend produced them. `idle` is per byte chunk, so any body
/// bytes (including SSE comment keepalives) reset it; `None` disables it.
///
/// On EOF, `finish()` flushes a final `data:` line that had no blank-line
/// terminator (lenient servers end with `data: [DONE]\n` rather than a spec
/// `\n\n`), so a trailing event isn't lost — and if overflow was flagged
/// during the stream, the final events may be truncated, so they're never
/// parsed.
pub(crate) async fn next_sse_events<B, E>(
    decoder: &mut SseDecoder,
    bytes: &mut (impl futures_util::Stream<Item = Result<B, E>> + Unpin),
    retry_after: Option<std::time::Duration>,
    idle: Option<std::time::Duration>,
) -> Result<(Vec<SseEvent>, bool), crate::client::ChatError>
where
    B: AsRef<[u8]>,
    E: std::fmt::Display,
{
    use futures_util::StreamExt;
    let next = bytes.next();
    let chunk = match idle {
        Some(limit) => match tokio::time::timeout(limit, next).await {
            Ok(chunk) => chunk,
            Err(_) => {
                return Err(crate::client::timeouts::timeout_error(
                    format!(
                        "stream timed out: no data for {} mid-response \
                         (stream_idle_timeout_secs; 0 disables the timeout)",
                        crate::client::timeouts::format_timeout(limit)
                    ),
                    retry_after,
                ));
            }
        },
        None => next.await,
    };
    match chunk {
        Some(chunk) => {
            let chunk = chunk.map_err(|e| crate::client::ChatError {
                status: None,
                retry_after,
                kind: crate::client::ChatErrorKind::Transient,
                message: format!(
                    "incomplete stream: transport error mid-response ({e}) \
                     (partial response, safe to retry)"
                ),
            })?;
            if decoder.push(chunk.as_ref()).is_err() {
                let _ = decoder.drain(); // discard truncated events
                return Err(crate::client::ChatError {
                    status: None,
                    retry_after,
                    kind: crate::client::ChatErrorKind::Other,
                    message: SseOverflow.to_string(),
                });
            }
            Ok((decoder.drain(), false))
        }
        None => {
            let events = match decoder.finish() {
                Ok(events) => events,
                Err(_) => {
                    return Err(crate::client::ChatError {
                        status: None,
                        retry_after,
                        kind: crate::client::ChatErrorKind::Other,
                        message: SseOverflow.to_string(),
                    });
                }
            };
            Ok((events, true))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Push all `chunks` through a fresh decoder and drain the results.
    fn feed(chunks: &[&[u8]]) -> Vec<SseEvent> {
        let mut dec = SseDecoder::new();
        for chunk in chunks {
            // Ignore unwrap in tests — feed is only used for valid input.
            dec.push(chunk).unwrap();
        }
        dec.drain()
    }

    // ── blank-line event termination ──────────────────────────────────────────

    #[test]
    fn simple_event_blank_line_terminated() {
        let events = feed(&[b"data: hello\n\n"]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "hello");
        assert!(events[0].event.is_none());
    }

    // ── event: field ──────────────────────────────────────────────────────────

    #[test]
    fn event_field_is_parsed() {
        let events = feed(&[b"event: ping\ndata: world\n\n"]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event.as_deref(), Some("ping"));
        assert_eq!(events[0].data, "world");
    }

    // ── leading-space trimming ────────────────────────────────────────────────

    #[test]
    fn leading_space_after_colon_stripped_spec_correct() {
        // One leading space is stripped (spec §9.2.6).
        let events = feed(&[b"data: hello\n\n"]);
        assert_eq!(events[0].data, "hello");
    }

    #[test]
    fn no_space_after_colon_value_used_verbatim() {
        let events = feed(&[b"data:hello\n\n"]);
        assert_eq!(events[0].data, "hello");
    }

    // ── multi-line data folding ───────────────────────────────────────────────

    #[test]
    fn multi_line_data_folded_with_newline() {
        let events = feed(&[b"data: line1\ndata: line2\n\n"]);
        assert_eq!(events[0].data, "line1\nline2");
    }

    #[test]
    fn multi_line_data_forms_valid_json_when_split_across_lines() {
        // Mirrors the MCP multi-line data payload test: split a JSON object
        // across two `data:` lines and verify it folds into parseable JSON.
        let input = b"data: {\"a\":1,\ndata: \"b\":2}\n\n";
        let events = feed(&[input]);
        assert_eq!(events[0].data, "{\"a\":1,\n\"b\":2}");
        // serde_json accepts leading/internal whitespace.
        let v: serde_json::Value = serde_json::from_str(&events[0].data).unwrap();
        assert_eq!(v["a"], 1);
        assert_eq!(v["b"], 2);
    }

    // ── CRLF ─────────────────────────────────────────────────────────────────

    #[test]
    fn crlf_line_endings_accepted() {
        let events = feed(&[b"data: hi\r\n\r\n"]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "hi");
    }

    #[test]
    fn mixed_crlf_and_lf_accepted() {
        let events = feed(&[b"event: e\r\ndata: d\r\n\r\n"]);
        assert_eq!(events[0].event.as_deref(), Some("e"));
        assert_eq!(events[0].data, "d");
    }

    // ── chunk-boundary splits ─────────────────────────────────────────────────

    #[test]
    fn chunk_split_mid_line() {
        // "data: hello\n\n" split after "data:"
        let events = feed(&[b"data:", b" hello\n\n"]);
        assert_eq!(events[0].data, "hello");
    }

    #[test]
    fn chunk_split_mid_data_prefix() {
        // Split inside the "data" keyword itself.
        let events = feed(&[b"dat", b"a: world\n\n"]);
        assert_eq!(events[0].data, "world");
    }

    #[test]
    fn chunk_split_across_event_separator() {
        // The \n\n terminator split across two pushes.
        let events_a = {
            let mut dec = SseDecoder::new();
            dec.push(b"data: x\n").unwrap();
            dec.push(b"\n").unwrap();
            dec.drain()
        };
        assert_eq!(events_a.len(), 1);
        assert_eq!(events_a[0].data, "x");
    }

    #[test]
    fn chunk_split_mid_utf8_codepoint() {
        // The Euro sign €  is 3 bytes: 0xE2 0x82 0xAC.
        // Split after the first byte — the decoder must not lose or corrupt it.
        let eur = "€";
        let bytes = eur.as_bytes(); // [0xE2, 0x82, 0xAC]
        assert_eq!(bytes.len(), 3);

        let part1: Vec<u8> = [b"data: ".as_ref(), &bytes[..1]].concat();
        let part2: Vec<u8> = [&bytes[1..], b"\n\n"].concat();
        let events = feed(&[&part1, &part2]);
        assert_eq!(
            events[0].data, "€",
            "mid-codepoint split must not corrupt the character"
        );
    }

    // ── [DONE] passthrough ────────────────────────────────────────────────────

    #[test]
    fn done_sentinel_is_plain_data_payload() {
        // [DONE] is just a normal `data:` value from the decoder's perspective;
        // the caller (OpenAI client) is responsible for treating it as a
        // stream-end sentinel.
        let events = feed(&[b"data: [DONE]\n\n"]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "[DONE]");
    }

    // ── multiple events ───────────────────────────────────────────────────────

    #[test]
    fn multiple_events_in_one_push() {
        let input = b"data: first\n\ndata: second\n\n";
        let events = feed(&[input]);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].data, "first");
        assert_eq!(events[1].data, "second");
    }

    // ── drain behaviour ───────────────────────────────────────────────────────

    #[test]
    fn drain_clears_ready_queue() {
        let mut dec = SseDecoder::new();
        dec.push(b"data: x\n\n").unwrap();
        assert_eq!(dec.drain().len(), 1);
        assert_eq!(dec.drain().len(), 0, "second drain must be empty");
    }

    // ── empty / degenerate input ──────────────────────────────────────────────

    #[test]
    fn blank_line_without_data_does_not_emit_event() {
        // A blank line with no preceding data must not yield an event.
        let events = feed(&[b"\n\n"]);
        assert!(events.is_empty());
    }

    #[test]
    fn event_only_without_data_does_not_emit_event() {
        // A block with only `event:` and no `data:` must be silently dropped.
        let events = feed(&[b"event: ping\n\n"]);
        assert!(events.is_empty());
    }

    #[test]
    fn empty_push_does_nothing() {
        let events = feed(&[b""]);
        assert!(events.is_empty());
    }

    // ── finish() flushes an unterminated trailing event ───────────────────────

    #[test]
    fn finish_flushes_data_without_blank_line_terminator() {
        // A stream that ends `data: [DONE]\n` (single newline, no blank line) —
        // common with llama.cpp/vLLM/infr — must still yield the final event.
        let mut dec = SseDecoder::new();
        dec.push(b"data: [DONE]\n").unwrap();
        assert!(dec.drain().is_empty(), "no blank line yet, nothing ready");
        let ev = dec.finish().unwrap();
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].data, "[DONE]");
    }

    #[test]
    fn finish_flushes_line_without_any_newline() {
        // Stream closes with no trailing newline at all.
        let mut dec = SseDecoder::new();
        dec.push(b"data: {\"x\":1}").unwrap();
        let ev = dec.finish().unwrap();
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].data, "{\"x\":1}");
    }

    #[test]
    fn finish_after_clean_terminator_yields_nothing() {
        // A properly `\n\n`-terminated stream leaves nothing for finish().
        let mut dec = SseDecoder::new();
        dec.push(b"data: x\n\n").unwrap();
        assert_eq!(dec.drain().len(), 1);
        assert!(dec.finish().unwrap().is_empty());
    }

    /// A flushed line hands its buffer back with the capacity it grew, so the
    /// next line of a stream reuses it rather than regrowing from empty.
    #[test]
    fn line_buffer_keeps_its_capacity_across_lines() {
        let mut dec = SseDecoder::new();
        let line = format!("data: {}\n", "x".repeat(200));
        dec.push(line.as_bytes()).unwrap();
        assert!(dec.line_buf.is_empty());
        assert!(
            dec.line_buf.capacity() >= 200,
            "{}",
            dec.line_buf.capacity()
        );
        dec.push(b"\ndata: next\n\n").unwrap();
        let events = dec.drain();
        assert_eq!(events.len(), 2);
        assert_eq!(events[1].data, "next");
    }

    // ── unbounded-buffer DoS guard ────────────────────────────────────────────

    #[test]
    fn line_buffer_is_capped_and_flagged_overflowed() {
        // A hostile/broken server that never sends a newline at all: line_buf
        // must not grow past MAX_BUFFER_BYTES no matter how many bytes arrive.
        let mut dec = SseDecoder::new();
        let chunk = vec![b'x'; MAX_BUFFER_BYTES + 1024];
        assert!(dec.push(&chunk).is_err(), "cap should have been hit");
        assert_eq!(
            dec.line_buf.len(),
            MAX_BUFFER_BYTES,
            "buffer stays capped, not grown further"
        );

        // Feeding still more bytes (still no newline) must not grow it either.
        assert!(dec.push(&[b'y'; 1024]).is_err());
        assert_eq!(dec.line_buf.len(), MAX_BUFFER_BYTES);
    }

    // ── overflow rejection pattern (consumer-side) ─────────────────────────

    #[test]
    fn overflowed_after_push_must_not_yield_events() {
        // The pattern production consumers use: push returns Err on overflow,
        // consumer discards drain() results and errors out — never process
        // truncated events.
        let mut dec = SseDecoder::new();
        let big = vec![b'x'; MAX_BUFFER_BYTES + 1];
        assert!(dec.push(&big).is_err(), "overflow must be signalled");
        // Consumer discards the potentially-truncated events by calling
        // drain() and throwing away the result.
        let _ = dec.drain();
        // Re-pushing more data must keep returning Err (overflow flag persists).
        assert!(dec.push(b"\n").is_err());
    }

    #[test]
    fn overflowed_at_finish_must_not_yield_events() {
        // EOF path: finish() returns Err when overflow was flagged, so events
        // are never retrieved.
        let mut dec = SseDecoder::new();
        let big = vec![b'x'; MAX_BUFFER_BYTES + 1];
        assert!(dec.push(&big).is_err(), "overflow must be signalled");
        // finish() must also return Err since the stream is corrupted.
        assert!(dec.finish().is_err(), "finish must propagate overflow");
        // A second finish call must also return Err (flag persists).
        assert!(
            dec.finish().is_err(),
            "overflow flag persists across finish"
        );
    }

    #[test]
    fn overflow_first_tripped_by_the_finish_flush_is_reported() {
        // The trailing line is unterminated, so it is only parsed inside
        // finish() — after the point where overflow used to be checked. The
        // truncated event it produces must not come back as Ok.
        let mut dec = SseDecoder::new();
        let big = "a".repeat(MAX_BUFFER_BYTES - 10);
        assert!(dec.push(format!("data: {big}\n").as_bytes()).is_ok());
        assert!(
            dec.push(b"data: this-tail-does-not-fit-in-the-remaining-room")
                .is_ok(),
            "an unterminated line is not parsed yet, so push cannot know"
        );

        assert!(
            dec.finish().is_err(),
            "the flush at EOF trips the cap and must be reported"
        );
        // The truncated event must not leak out of a later call either.
        assert!(dec.drain().is_empty());
        assert!(dec.finish().is_err(), "overflow flag persists");
    }

    #[test]
    fn overflowed_does_not_interfere_with_normal_decoding() {
        // A decoder that never hit the cap must report Ok from push and
        // decode normally.
        let mut dec = SseDecoder::new();
        assert!(dec.push(b"data: hello\n\n").is_ok());
        let ev = dec.drain();
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].data, "hello");

        // finish() on a clean decoder also must return Ok.
        assert!(dec.finish().unwrap().is_empty());
    }

    #[test]
    fn cur_data_is_capped_without_corrupting_utf8() {
        // An event whose blank-line terminator never arrives, fed `data:`
        // lines that together would otherwise grow cur_data without bound.
        let mut dec = SseDecoder::new();
        let big = "a".repeat(MAX_BUFFER_BYTES - 10);
        // First push fits within the cap.
        assert!(dec.push(format!("data: {big}\n").as_bytes()).is_ok());

        // Push another data line that would push cur_data past the cap.
        assert!(
            dec.push(b"data: this-line-does-not-fit-in-the-remaining-room\n")
                .is_err(),
            "cap should now be exceeded"
        );
        assert!(dec.cur_data.len() <= MAX_BUFFER_BYTES);

        // Terminate the event and confirm the folded value is valid UTF-8 and
        // bounded — no panic, no corrupted string.
        assert!(dec.push(b"\n").is_err(), "overflow flag persists");
        let events = dec.drain();
        assert_eq!(events.len(), 1);
        assert!(events[0].data.len() <= MAX_BUFFER_BYTES);
    }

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

        fn next_byte(&mut self) -> u8 {
            (self.next_u64() >> 56) as u8
        }
    }

    fn decode_all_at_once(input: &[u8]) -> Vec<SseEvent> {
        let mut dec = SseDecoder::new();
        dec.push(input).unwrap();
        let mut out = dec.drain();
        out.extend(dec.finish().unwrap());
        assert_eq!(dec.buffered_bytes(), 0);
        out
    }

    fn decode_one_byte_at_a_time(input: &[u8]) -> Vec<SseEvent> {
        let mut dec = SseDecoder::new();
        let mut out = Vec::new();
        for b in input {
            dec.push(std::slice::from_ref(b)).unwrap();
            assert!(dec.buffered_bytes() <= input.len());
            out.extend(dec.drain());
        }
        out.extend(dec.finish().unwrap());
        assert_eq!(dec.buffered_bytes(), 0);
        out
    }

    fn decode_random_chunks(input: &[u8], rng: &mut Rng) -> Vec<SseEvent> {
        let mut dec = SseDecoder::new();
        let mut out = Vec::new();
        let mut pos = 0;
        while pos < input.len() {
            // Occasionally push an empty slice to ensure zero-length chunks are no-ops.
            if rng.gen_range(8) == 0 {
                dec.push(&[]).unwrap();
            }
            let step = 1 + rng.gen_range(17);
            let end = (pos + step).min(input.len());
            dec.push(&input[pos..end]).unwrap();
            assert!(dec.buffered_bytes() <= input.len());
            out.extend(dec.drain());
            pos = end;
        }
        out.extend(dec.finish().unwrap());
        assert_eq!(dec.buffered_bytes(), 0);
        out
    }

    fn build_adversarial_sse_stream(rng: &mut Rng) -> Vec<u8> {
        const FRAGMENTS: &[&[u8]] = &[
            b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n",
            b"data: {\"choices\":[{\"delta\":{\"content\":\"\xE2\x82\xAC\"}}]}\r\n",
            b"data: \xF0\x9F\xA6\x80\n",
            b"data:no-space\n",
            b"data:  two-spaces\n",
            b"data:\n",
            b"data: [DONE]\n",
            b"event: content_block_delta\n",
            b"event: message_stop\r\n",
            b"event:\r\n",
            b": keep-alive comment\n",
            b"id: 42\n",
            b"retry: 5000\n",
            b"unknown: field\n",
            b"\n",
            b"\r\n",
            b"\r",
            b"data: has\x00nul\n",
            b"data: bad-utf8-\xFF\xFE\x80\xC0\n",
            b"data: partial-utf8-\xE2\x82\n",
            b"data: trailing-no-newline",
        ];

        let mut buf = Vec::new();
        let count = 1 + rng.gen_range(18);
        for _ in 0..count {
            buf.extend_from_slice(FRAGMENTS[rng.gen_range(FRAGMENTS.len())]);
        }
        // Apply random byte mutations (flips, insertions, truncations).
        let mutations = rng.gen_range(6);
        for _ in 0..mutations {
            if buf.is_empty() {
                break;
            }
            match rng.gen_range(4) {
                0 => {
                    let idx = rng.gen_range(buf.len());
                    buf[idx] = rng.next_byte();
                }
                1 => {
                    let idx = rng.gen_range(buf.len());
                    let b = match rng.gen_range(5) {
                        0 => b'\n',
                        1 => b'\r',
                        2 => 0,
                        3 => 0xFF,
                        _ => rng.next_byte(),
                    };
                    buf.insert(idx, b);
                }
                2 => {
                    let idx = rng.gen_range(buf.len());
                    buf.remove(idx);
                }
                _ => {
                    let new_len = rng.gen_range(buf.len() + 1);
                    buf.truncate(new_len);
                }
            }
        }
        buf
    }

    #[test]
    fn prop_sse_chunk_split_invariance_and_malformed_bytes() {
        let mut rng = Rng(0x55E0_DEC0_DE00_0001);

        // Structured + mutated SSE streams: 1-byte, random-chunk, and all-at-once
        // must always produce the exact same decoded event sequence.
        for case in 0..300 {
            let input = build_adversarial_sse_stream(&mut rng);
            let whole = decode_all_at_once(&input);
            let by_byte = decode_one_byte_at_a_time(&input);
            let by_rand = decode_random_chunks(&input, &mut rng);
            assert_eq!(whole, by_byte, "case {case}: 1-byte split diverged");
            assert_eq!(whole, by_rand, "case {case}: random split diverged");
        }

        // Pure random binary buffers (including NULs, invalid UTF-8, bare CRs).
        for case in 0..200 {
            let len = rng.gen_range(512);
            let input: Vec<u8> = (0..len).map(|_| rng.next_byte()).collect();
            let whole = decode_all_at_once(&input);
            let by_byte = decode_one_byte_at_a_time(&input);
            let by_rand = decode_random_chunks(&input, &mut rng);
            assert_eq!(whole, by_byte, "random case {case}: 1-byte split diverged");
            assert_eq!(whole, by_rand, "random case {case}: random split diverged");
        }
    }
}
