//! The durable transcript record: one line of an agent's transcript and the
//! fold back into transcript entries.

use std::borrow::Cow;

use crate::AttachmentRef;
use crate::EventBody;
use crate::event::StoredStamp;
use jiff::Timestamp;
use serde::{
    Deserialize,
    Serialize,
};

/// Terminal status of an agent's run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndStatus {
    Ok,
    Failed,
    Panicked,
    Cancelled,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// What one line of an agent's transcript records; the line adds the time
/// (`Line`). A complete, serializable projection of that agent's `AgentEvent`
/// stream — tool calls keep their full args and results — plus the
/// `Start`/`End`/`Error` framing needed for orphan detection, and the session's
/// running cost ([`Record::Cost`]). Serialized with a `t` discriminator so a
/// reader can dispatch on the record kind.
///
/// A tool payload larger than the writer carries on one line is split into a
/// head record and the continuation records that carry the rest
/// ([`split_tool_payload`]), which the fold rejoins onto the head
/// ([`rejoin_continuations`]) before applying it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Record {
    Start {
        model: String,
        label: String,
        prompt: String,
        /// Unix timestamp (seconds) of the last moment the agent itself did
        /// something (started, erred, ended) — never a filesystem event. `0`
        /// means absent (legacy files written before timestamps existed).
        #[serde(default, skip_serializing_if = "is_zero")]
        ts: u64,
        /// The attachments the prompt carried, as references — never bytes and
        /// never a path; the blobs live beside the session in `blobs/`. Absent
        /// in files written before the field, and read as none.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<AttachmentRef>,
    },
    Reasoning {
        text: String,
    },
    Text {
        chunk: String,
    },
    ToolStart {
        id: String,
        name: String,
        args: String,
    },
    /// The next piece of a large [`Record::ToolStart`] payload: a tool call's
    /// `args` split across lines so no single line carries a whole large
    /// payload. Carries no event of its own and no canonical stamp ([`Line`]
    /// leaves its head's stamp on the head line alone); the fold rejoins it
    /// onto the head's `args` before the call is applied.
    ///
    /// A reader that predates it counts the line as skipped (an unknown `t`),
    /// which loses only that piece of the payload.
    ToolStartContinuation {
        id: String,
        chunk: String,
    },
    ToolOutput {
        id: String,
        chunk: String,
    },
    ToolEnd {
        id: String,
        name: String,
        result: String,
        ok: bool,
    },
    /// The next piece of a large [`Record::ToolEnd`] result, split the way
    /// [`Record::ToolStartContinuation`] splits the call's args. The fold
    /// rejoins it onto the head's `result` before the call is closed.
    ToolEndContinuation {
        id: String,
        chunk: String,
    },
    Notice {
        msg: String,
    },
    /// A retry the agent waited out after the stream broke off, before
    /// re-streaming the reply it had already started. Folds to no entry of its
    /// own: it marks where the blocks the stream left open ended
    /// ([`crate::apply_retry_boundary`]), so a transcript read back keeps the
    /// partial reply and the restreamed one — and the two attempts' thinking —
    /// apart the way the live one did.
    ///
    /// A reader that predates it counts the line as skipped (an unknown `t`).
    Retry {
        /// What failed, as the live wait named it: `rate limited (HTTP 429)`.
        cause: String,
        /// The wait the agent announced, in milliseconds.
        delay_ms: u64,
        /// 1-based number of the attempt the retry was about to make.
        attempt: usize,
        /// The whole attempt budget.
        max_attempts: usize,
        /// Unix milliseconds at which the retry was announced: the instant the
        /// reply block and the thought before it ended, which the fold settles
        /// against. The record carries its own time, since a boundary takes no
        /// canonical line stamp.
        at_ms: i64,
    },
    PeerDelivered {
        sender: crate::PeerIdentity,
        text: String,
    },
    PeerRelayed {
        from: String,
        to: String,
        text: String,
    },
    Steered {
        text: String,
        /// The attachments the message carried, as references — never bytes
        /// and never a path; the blobs live beside the session in `blobs/`.
        /// Absent in files written before the field, and read as none.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<AttachmentRef>,
    },
    Error {
        msg: String,
        /// Unix timestamp (seconds) of the last moment the agent itself did
        /// something (started, erred, ended) — never a filesystem event. `0`
        /// means absent (legacy files written before timestamps existed).
        #[serde(default, skip_serializing_if = "is_zero")]
        ts: u64,
    },
    End {
        status: EndStatus,
        /// Byte length of the sub-agent's trimmed text output at the terminal
        /// point — the same measure on the blocking and background paths, so runs
        /// are comparable. `0` on `Panicked`/`Cancelled`, where the output was
        /// never collected. A size hint only; it gates nothing.
        bytes: usize,
        /// Unix timestamp (seconds) of the last moment the agent itself did
        /// something (started, erred, ended) — never a filesystem event. `0`
        /// means absent (legacy files written before timestamps existed).
        #[serde(default, skip_serializing_if = "is_zero")]
        ts: u64,
    },
    /// The session's estimated spend so far: the shared counter every model
    /// call by any agent in the session adds to. Only the session's own
    /// transcript carries it, one line each time a call changes the figure
    /// (`AgentRegistry::record`), so the file holds the total as of the last
    /// call that reached the disk — including calls made after the session
    /// `.json` was last saved. Folds to no transcript entry.
    ///
    /// The counter is read under the transcript writer's lock, so the lines
    /// land in counter order and the last one is the total; a reader takes the
    /// last.
    Cost(TranscriptCost),
}

/// One line as `TranscriptLog` writes it: a [`Record`]'s own fields, plus its
/// optional canonical stamp. An event line carries the `(seq, at_ms)` stamp its
/// agent gave the record (the first delta's stamp when coalesced), and a line
/// [`Record::is_framing`] names — a framing record (`Start`/`Error`/`End`/
/// `Cost`/`Retry`) or a tool-payload continuation — carries neither: a framing
/// record's own `ts` says when the agent acted, a `Retry` carries the instant
/// it happened in its own `at_ms`, and a continuation belongs to the head line
/// before it. A legacy line may carry `at_ms` alone; [`fold_lines`] treats that
/// as unstamped, applying a canonical stamp only when both `seq` and `at_ms`
/// are present.
#[derive(Serialize)]
pub struct Line<'a> {
    /// The record carried by the line.
    #[serde(flatten)]
    pub record: &'a Record,
    /// The canonical per-agent sequence number of the record's event, absent on
    /// framing, continuation and legacy lines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    /// Unix milliseconds at which the record's event was produced (the first
    /// delta's for a coalesced line), absent on framing, continuation and legacy
    /// lines. Wall-clock time, so it can step back when the clock is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_ms: Option<i64>,
}

impl<'a> Line<'a> {
    /// A line for a canonical event record carrying `stamp`'s sequence and time.
    pub fn stamped(record: &'a Record, seq: u64, at_ms: i64) -> Self {
        Self {
            record,
            seq: Some(seq),
            at_ms: Some(at_ms),
        }
    }

    /// A line for a framing record — or for a continuation record, which rides
    /// beside its head's line — carrying no canonical stamp.
    pub fn framing(record: &'a Record) -> Self {
        Self {
            record,
            seq: None,
            at_ms: None,
        }
    }
}

/// Micro-dollars in a dollar: [`TranscriptCost`]'s unit.
const MICRO_USD_PER_USD: f64 = 1_000_000.0;

/// The session's spend as a transcript records it (a `Record::Cost` line).
///
/// Whole micro-dollars rather than an `f64`: a decimal float does not always
/// survive a JSON round trip bit for bit, and an integer does. A micro-dollar
/// is far below what any cost display shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TranscriptCost {
    pub cost_micro_usd: u64,
    /// The total is only a floor: some call was unpriced and left out.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cost_partial: bool,
}

impl TranscriptCost {
    /// The record of a total in USD, rounded to the micro-dollar.
    pub fn from_usd(cost_usd: f64, cost_partial: bool) -> Self {
        Self {
            // `as` saturates: a negative or NaN total, which no counter holds,
            // records as zero.
            cost_micro_usd: (cost_usd * MICRO_USD_PER_USD).round() as u64,
            cost_partial,
        }
    }

    /// The recorded total in USD.
    pub fn cost_usd(self) -> f64 {
        self.cost_micro_usd as f64 / MICRO_USD_PER_USD
    }
}

impl Record {
    /// This record as the canonical transcript event body the shared reducer
    /// expects, if it carries transcript content. The read side of the
    /// sub-agent transcript.
    ///
    /// `Start` opens the folded transcript with the task as a user turn
    /// (`Steered`), matching the live path (`delegation/worker.rs` records the prompt as
    /// a `Steered` event before the run). `End` is pure framing and folds to
    /// nothing. `Error` also folds to `None` here, because its notice carries
    /// the [`crate::ERROR_NOTICE_MARKER`] built onto the stored bare text — the
    /// caller builds that owned notice through `error_notice` (see `fold_lines`).
    pub fn as_transcript(&self) -> Option<EventBody> {
        match self {
            Record::Start { prompt, .. } => Some(EventBody::Steered(prompt.clone())),
            Record::Reasoning { text } => Some(EventBody::Reasoning(text.clone())),
            Record::Text { chunk } => Some(EventBody::Text(chunk.clone())),
            Record::ToolStart { id, name, args } => Some(EventBody::ToolStart {
                id: id.clone(),
                name: name.clone(),
                args: args.clone(),
            }),
            Record::ToolOutput { id, chunk } => Some(EventBody::ToolOutput {
                id: id.clone(),
                chunk: chunk.clone(),
            }),
            Record::ToolEnd {
                id,
                name,
                result,
                ok,
            } => Some(EventBody::ToolEnd {
                id: id.clone(),
                name: name.clone(),
                result: result.clone(),
                ok: *ok,
            }),
            Record::Notice { msg } => Some(EventBody::Notice(msg.clone())),
            Record::PeerDelivered { sender, text } => Some(EventBody::PeerDelivered {
                sender: sender.clone(),
                text: text.clone(),
            }),
            Record::PeerRelayed { from, to, text } => Some(EventBody::PeerRelayed {
                from: from.clone(),
                to: to.clone(),
                text: text.clone(),
            }),
            Record::Steered { text, .. } => Some(EventBody::Steered(text.clone())),
            // A continuation is a piece of the tool record before it, rejoined
            // by [`rejoin_continuations`] before that record is folded; on its
            // own it stands for no event.
            Record::ToolStartContinuation { .. } | Record::ToolEndContinuation { .. } => None,
            // The durable `Error` stores the bare failure text; the marker is
            // put on where the record folds into a notice, so replay draws it
            // as an error exactly like the live one. The caller (`fold_lines`)
            // folds this case through `error_notice`.
            // A `Retry` is a boundary rather than a row: `fold_lines` ends the
            // blocks open at it instead of pushing an entry.
            Record::Error { .. } | Record::End { .. } | Record::Cost(_) | Record::Retry { .. } => {
                None
            }
        }
    }

    /// The attachment references a user-message record carries — a prompt
    /// (`Start`) or a steering message (`Steered`) — and none for every other
    /// record kind. The bytes they name live in the session's `blobs/`
    /// directory, never in the record.
    pub fn attachments(&self) -> &[AttachmentRef] {
        match self {
            Record::Start { attachments, .. } | Record::Steered { attachments, .. } => attachments,
            _ => &[],
        }
    }

    /// Whether this line carries no canonical stamp of its own — the framing
    /// records and the boundary ones, which a reader folds without `seq` or a
    /// line `at_ms`, and a continuation, whose head line carries the stamp. A
    /// `Retry` still carries its own `at_ms` inside the record, which is what
    /// the fold settles the thought before it against.
    pub fn is_framing(&self) -> bool {
        matches!(
            self,
            Record::Start { .. }
                | Record::Error { .. }
                | Record::End { .. }
                | Record::Cost(_)
                | Record::Retry { .. }
                | Record::ToolStartContinuation { .. }
                | Record::ToolEndContinuation { .. }
        )
    }

    /// Append the payload piece `continuation` carries onto the tool record
    /// this one heads. `false` when `continuation` does not extend this record
    /// — a continuation of another call's id, or of the other payload — with
    /// this record left untouched.
    fn append_continuation(&mut self, continuation: &Record) -> bool {
        match (self, continuation) {
            (
                Record::ToolStart { id, args, .. },
                Record::ToolStartContinuation { id: next, chunk },
            ) if id == next => {
                args.push_str(chunk);
                true
            }
            (
                Record::ToolEnd { id, result, .. },
                Record::ToolEndContinuation { id: next, chunk },
            ) if id == next => {
                result.push_str(chunk);
                true
            }
            _ => false,
        }
    }

    /// Unix timestamp (seconds) of this interaction record, if recorded (`ts > 0`).
    pub fn timestamp(&self) -> Option<u64> {
        match *self {
            Record::Start { ts, .. } | Record::Error { ts, .. } | Record::End { ts, .. }
                if ts > 0 =>
            {
                Some(ts)
            }
            _ => None,
        }
    }
}

/// The notice text a [`Record::Error`] folds to: the stored text with the
/// error marker on it, so replay draws it as an error like the live notice —
/// unless the text already carries the marker, which then keeps just the one.
pub fn error_notice(msg: &str) -> String {
    if msg.starts_with(crate::ERROR_NOTICE_MARKER) {
        msg.to_string()
    } else {
        format!("{}{msg}", crate::ERROR_NOTICE_MARKER)
    }
}

/// Append `next` onto the open streamed record `open`, if they are the same
/// stream. Only the three delta kinds coalesce, and only onto their own kind —
/// [`crate::apply_event`] folds each by pushing onto the entry it already has
/// open, so N consecutive deltas and one record holding their concatenation
/// reconstruct the identical transcript. `ToolOutput` additionally has to match
/// on `id`: two tools' output interleaved into one record would fold onto the
/// wrong call.
///
/// Everything else returns `false` and is therefore a boundary — which covers
/// the ones that matter on their own: reasoning giving way to output (different
/// kinds), and a tool call opening or closing mid-stream.
pub fn merge(open: &mut Record, next: &Record) -> bool {
    match (open, next) {
        (Record::Reasoning { text }, Record::Reasoning { text: more }) => {
            text.push_str(more);
            true
        }
        (Record::Text { chunk }, Record::Text { chunk: more }) => {
            chunk.push_str(more);
            true
        }
        (
            Record::ToolOutput { id, chunk },
            Record::ToolOutput {
                id: next_id,
                chunk: more,
            },
        ) if id == next_id => {
            chunk.push_str(more);
            true
        }
        _ => false,
    }
}

/// The coalesced payload a streamed record carries, for the size threshold.
/// `None` for a record that is not a delta and so is never buffered.
pub fn delta_len(rec: &Record) -> Option<usize> {
    match rec {
        Record::Reasoning { text } => Some(text.len()),
        Record::Text { chunk } | Record::ToolOutput { chunk, .. } => Some(chunk.len()),
        _ => None,
    }
}

/// Whether `record` is a continuation piece of the tool record before it.
fn is_continuation(record: &Record) -> bool {
    matches!(
        record,
        Record::ToolStartContinuation { .. } | Record::ToolEndContinuation { .. }
    )
}

/// The lines `record` is written as, in order: `record` itself when its tool
/// payload (`ToolStart.args` or `ToolEnd.result`) fits within
/// `max_payload_bytes` bytes, otherwise a head record carrying the first piece
/// and [`Record::ToolStartContinuation`] / [`Record::ToolEndContinuation`]
/// records carrying the rest. Every piece is at most `max_payload_bytes`,
/// except that a single character longer than the bound rides whole, and cuts
/// land on UTF-8 character boundaries.
///
/// Nothing is lost: [`rejoin_continuations`] (and so [`fold_lines`]) puts the
/// pieces back onto the head before the record is applied. `record` is borrowed
/// when it is not split, so a record that fits is not copied.
pub fn split_tool_payload(record: &Record, max_payload_bytes: usize) -> Vec<Cow<'_, Record>> {
    let max_bytes = max_payload_bytes.max(1);
    match record {
        Record::ToolStart { id, name, args } if args.len() > max_bytes => {
            let mut chunks = utf8_chunks(args, max_bytes).into_iter();
            let head = Record::ToolStart {
                id: id.clone(),
                name: name.clone(),
                args: chunks
                    .next()
                    .expect("a payload longer than the bound has a first piece")
                    .to_string(),
            };
            std::iter::once(Cow::Owned(head))
                .chain(chunks.map(|chunk| {
                    Cow::Owned(Record::ToolStartContinuation {
                        id: id.clone(),
                        chunk: chunk.to_string(),
                    })
                }))
                .collect()
        }
        Record::ToolEnd {
            id,
            name,
            result,
            ok,
        } if result.len() > max_bytes => {
            let mut chunks = utf8_chunks(result, max_bytes).into_iter();
            let head = Record::ToolEnd {
                id: id.clone(),
                name: name.clone(),
                result: chunks
                    .next()
                    .expect("a payload longer than the bound has a first piece")
                    .to_string(),
                ok: *ok,
            };
            std::iter::once(Cow::Owned(head))
                .chain(chunks.map(|chunk| {
                    Cow::Owned(Record::ToolEndContinuation {
                        id: id.clone(),
                        chunk: chunk.to_string(),
                    })
                }))
                .collect()
        }
        other => vec![Cow::Borrowed(other)],
    }
}

/// `text` cut into consecutive pieces of at most `max_bytes` UTF-8 bytes each,
/// cutting only on character boundaries. A single character longer than
/// `max_bytes` stays whole in a piece of its own, so the cut always advances.
fn utf8_chunks(text: &str, max_bytes: usize) -> Vec<&str> {
    let mut pieces = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let mut end = rest.len().min(max_bytes.max(1));
        while !rest.is_char_boundary(end) {
            end -= 1;
        }
        if end == 0 {
            end = rest.chars().next().map_or(rest.len(), char::len_utf8);
        }
        let (piece, tail) = rest.split_at(end);
        pieces.push(piece);
        rest = tail;
    }
    pieces
}

/// The records of a stream with every continuation record folded back onto the
/// tool record it continues — [`split_tool_payload`]'s inverse. Yields one
/// logical record per event, in order, carrying the value that came beside its
/// head record.
///
/// A continuation that does not extend the record before it — its head line
/// was torn or lost, or its `id` names another call — comes out as `Err`, which
/// the caller counts as a line it could not apply, so the rest of the stream
/// still loads.
pub fn rejoin_continuations<I, T>(records: I) -> RejoinContinuations<I, T>
where
    I: Iterator<Item = (Record, T)>,
{
    RejoinContinuations {
        records,
        head: None,
    }
}

/// The iterator [`rejoin_continuations`] returns.
pub struct RejoinContinuations<I, T> {
    records: I,
    head: Option<(Record, T)>,
}

impl<I, T> Iterator for RejoinContinuations<I, T>
where
    I: Iterator<Item = (Record, T)>,
{
    type Item = Result<(Record, T), Record>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let (record, value) = match self.records.next() {
                Some(item) => item,
                None => return self.head.take().map(Ok),
            };
            if is_continuation(&record) {
                if let Some((open, _)) = self.head.as_mut()
                    && open.append_continuation(&record)
                {
                    continue;
                }
                return Some(Err(record));
            }
            if let Some(finished) = self.head.replace((record, value)) {
                return Some(Ok(finished));
            }
        }
    }
}

/// The optional line-level stamp beside a [`Record`] in a JSONL log: a line is
/// canonically stamped only when it carries both a `seq` and an `at_ms`. The
/// `at_ms` is any unix millisecond time — epoch `0` and negative pre-epoch
/// values are real stamps, so presence decides, not magnitude. Legacy lines
/// carry neither and a legacy `at_ms` alone carries no `seq`; the fold never
/// synthesizes a placeholder stamp.
#[derive(Debug, Default, Deserialize)]
struct StoredLineStamp {
    #[serde(default)]
    seq: Option<u64>,
    #[serde(default)]
    at_ms: Option<i64>,
}

/// Parse each non-blank line for its optional `seq`, returning the highest
/// sequence seen, or `None` when no line carries one. Parsing goes through a
/// tiny `{ seq }` struct rather than [`Record`] so a future or unknown record
/// kind still contributes its sequence; torn, unparseable and legacy lines are
/// skipped. Unknown fields are ignored.
pub fn max_line_seq(lines: impl Iterator<Item = String>) -> Option<u64> {
    #[derive(Deserialize)]
    struct SeqOnly {
        #[serde(default)]
        seq: Option<u64>,
    }
    let mut highest: Option<u64> = None;
    for line in lines {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(parsed) = serde_json::from_str::<SeqOnly>(&line) else {
            continue;
        };
        if let Some(seq) = parsed.seq {
            highest = Some(highest.map_or(seq, |h| h.max(seq)));
        }
    }
    highest
}

/// Fold non-empty JSONL lines into transcript entries: each line is parsed as a
/// [`Record`] (unparseable lines are counted as skipped), and records fold
/// through [`crate::apply_event`]'s stored-event path, with [`Record::Error`]'s
/// marker applied here. Canonical stamping is all-or-nothing: a line is stamped
/// only when it carries both a `seq` and an `at_ms` (any value, epoch `0` and
/// negative times included). Anything else — a legacy line, a `seq` without an
/// `at_ms`, or a legacy `at_ms` without a `seq` — folds unstamped (`seq`,
/// `first_at_ms` and thought `took_ms` stay `None`) and falls back to
/// `fallback_time` for the wire time. Returns the folded entries, the skipped
/// count, and the last [`TranscriptCost`] seen.
///
/// A [`Record::Retry`] makes the boundary the live fold makes: the reply block
/// and the thought the stream broke off in end at the retry's own `at_ms`
/// ([`crate::apply_retry_boundary`]), so the next attempt's text and thinking
/// open blocks of their own.
///
/// Continuation records ([`Record::ToolStartContinuation`],
/// [`Record::ToolEndContinuation`]) rejoin the tool record before them before
/// it is folded, so a payload the writer split over several lines folds to the
/// transcript one unsplit record folds to; a continuation with no head to
/// extend is counted in the skipped total, like a line that would not parse.
pub fn fold_lines(
    lines: impl Iterator<Item = String>,
    fallback_time: Timestamp,
) -> (Vec<crate::Entry>, usize, Option<TranscriptCost>) {
    let mut entries = Vec::new();
    let mut unparsable = 0usize;
    let parsed = lines.filter_map(|line| {
        if line.trim().is_empty() {
            return None;
        }
        let Ok(rec) = serde_json::from_str::<Record>(&line) else {
            unparsable += 1;
            return None;
        };
        let line_stamp: StoredLineStamp = serde_json::from_str(&line).unwrap_or_default();
        // All-or-nothing: a `seq` without an `at_ms`, or an `at_ms` without a
        // `seq` (a legacy log-arrival time), is not a canonical stamp.
        let stamp = match (line_stamp.seq, line_stamp.at_ms) {
            (Some(seq), Some(at_ms)) => StoredStamp {
                seq: Some(seq),
                at_ms: Some(at_ms),
            },
            _ => StoredStamp::default(),
        };
        Some((rec, stamp))
    });
    let mut cost = None;
    let mut orphaned = 0usize;
    for joined in rejoin_continuations(parsed) {
        let (rec, stamp) = match joined {
            Ok(folded) => folded,
            Err(_) => {
                orphaned += 1;
                continue;
            }
        };
        if let Record::Cost(c) = rec {
            cost = Some(c);
            continue;
        }
        // A retry is a boundary, not a row: the reply block and the thought
        // before it end there, so the restreamed reply and the thinking after it
        // are blocks of their own — the boundary the live fold makes, kept so a
        // transcript read back from disk looks like the one the user watched.
        if let Record::Retry { at_ms, .. } = &rec {
            crate::apply_retry_boundary(&mut entries, Some(*at_ms));
            continue;
        }
        fold_record(&mut entries, &rec, stamp, fallback_time);
    }
    (entries, unparsable + orphaned, cost)
}

/// Fold one logical record — its continuations already rejoined — through the
/// shared event reducer. `Record::Error` stores bare text that the marker is
/// added to here; a record carrying no transcript row folds to nothing.
fn fold_record(
    entries: &mut Vec<crate::Entry>,
    rec: &Record,
    stamp: StoredStamp,
    fallback_time: Timestamp,
) {
    let body = match rec {
        Record::Error { msg, .. } => EventBody::Notice(error_notice(msg)),
        _ => match rec.as_transcript() {
            Some(body) => body,
            None => return,
        },
    };
    let opened_at = entries.len();
    crate::transcript::apply_stored_event(entries, &body, stamp, fallback_time);
    // A message record's attachment references ride on the entry the record
    // opened, so a folded transcript says which attachments a message had.
    let attachments = rec.attachments();
    if !attachments.is_empty()
        && let Some(entry) = entries.get_mut(opened_at)
    {
        entry.set_attachments(attachments.iter().cloned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_serializes_with_t_tag_and_snake_case() {
        let start = Record::Start {
            model: "m".into(),
            label: "l".into(),
            prompt: "p".into(),
            ts: 0,
            attachments: Vec::new(),
        };
        let s = serde_json::to_string(&start).unwrap();
        assert!(s.contains(r#""t":"start""#), "got {s}");
        assert!(!s.contains(r#""ts""#), "zero ts is omitted: {s}");
        // Round-trips.
        assert_eq!(serde_json::from_str::<Record>(&s).unwrap(), start);
        // A log written by an older build carried a `kind` here and no `ts`.
        // Unknown fields are ignored and missing `ts` defaults to 0, so those
        // runs still read back rather than being skipped as unparsable lines.
        let legacy = r#"{"t":"start","model":"m","label":"l","kind":"background","prompt":"p"}"#;
        assert_eq!(serde_json::from_str::<Record>(legacy).unwrap(), start);

        // A tool call keeps its full args on the wire (the whole point of the
        // complete projection).
        let tool = Record::ToolStart {
            id: "t1".into(),
            name: "edit".into(),
            args: r#"{"path":"src/main.rs"}"#.into(),
        };
        let s = serde_json::to_string(&tool).unwrap();
        assert!(s.contains(r#""t":"tool_start""#), "got {s}");
        assert!(s.contains("src/main.rs"), "args survive serialization: {s}");
        assert_eq!(serde_json::from_str::<Record>(&s).unwrap(), tool);

        let end = Record::End {
            status: EndStatus::Panicked,
            bytes: 3,
            ts: 0,
        };
        let s = serde_json::to_string(&end).unwrap();
        assert!(
            s.contains(r#""t":"end""#) && s.contains(r#""status":"panicked""#),
            "got {s}"
        );
        assert!(!s.contains(r#""ts""#), "zero ts is omitted: {s}");

        // A retry line is a boundary record: no stamp of its own, and an older
        // reader counts it as a skipped line rather than failing the file. It
        // carries the instant it happened in its own `at_ms`, which is what the
        // fold settles the thought it interrupted against.
        let retry = Record::Retry {
            cause: "rate limited (HTTP 429)".into(),
            delay_ms: 10_000,
            attempt: 2,
            max_attempts: 10,
            at_ms: 1_700_000_005_000,
        };
        let s = serde_json::to_string(&retry).unwrap();
        assert!(s.contains(r#""t":"retry""#), "got {s}");
        assert!(
            s.contains(r#""at_ms":1700000005000"#),
            "the retry's own time is on the line: {s}"
        );
        assert_eq!(serde_json::from_str::<Record>(&s).unwrap(), retry);
        assert!(retry.is_framing(), "it takes no canonical stamp");
        assert!(retry.as_transcript().is_none(), "and adds no row");
    }

    #[test]
    fn record_timestamps_serialize_nonzero_omit_zero_and_parse_legacy() {
        let start = Record::Start {
            model: "m".into(),
            label: "l".into(),
            prompt: "p".into(),
            ts: 1_700_000_001,
            attachments: Vec::new(),
        };
        let s = serde_json::to_string(&start).unwrap();
        assert!(s.contains(r#""ts":1700000001"#), "got {s}");
        assert_eq!(serde_json::from_str::<Record>(&s).unwrap(), start);
        assert_eq!(start.timestamp(), Some(1_700_000_001));

        let err = Record::Error {
            msg: "boom".into(),
            ts: 1_700_000_002,
        };
        let s = serde_json::to_string(&err).unwrap();
        assert!(s.contains(r#""ts":1700000002"#), "got {s}");
        assert_eq!(serde_json::from_str::<Record>(&s).unwrap(), err);
        assert_eq!(err.timestamp(), Some(1_700_000_002));

        let end = Record::End {
            status: EndStatus::Ok,
            bytes: 42,
            ts: 1_700_000_003,
        };
        let s = serde_json::to_string(&end).unwrap();
        assert!(s.contains(r#""ts":1700000003"#), "got {s}");
        assert_eq!(serde_json::from_str::<Record>(&s).unwrap(), end);
        assert_eq!(end.timestamp(), Some(1_700_000_003));

        // Zero timestamps are omitted and report None.
        let err_zero = Record::Error {
            msg: "old".into(),
            ts: 0,
        };
        let s_zero = serde_json::to_string(&err_zero).unwrap();
        assert!(!s_zero.contains(r#""ts""#), "got {s_zero}");
        assert_eq!(err_zero.timestamp(), None);
        let legacy_err = r#"{"t":"error","msg":"old"}"#;
        assert_eq!(
            serde_json::from_str::<Record>(legacy_err).unwrap(),
            err_zero
        );
        let legacy_end = r#"{"t":"end","status":"ok","bytes":0}"#;
        assert_eq!(
            serde_json::from_str::<Record>(legacy_end).unwrap(),
            Record::End {
                status: EndStatus::Ok,
                bytes: 0,
                ts: 0,
            }
        );
        assert_eq!(Record::Text { chunk: "hi".into() }.timestamp(), None);
    }

    /// A `Record` line is a durable contract: every variant, with and without its
    /// optional fields, reads back and writes out byte for byte as the checked-in
    /// lines, so a transcript written by any build stays readable by every other.
    #[test]
    fn record_lines_round_trip_byte_for_byte() {
        let sender = crate::PeerIdentity {
            session_id: "s1".into(),
            session_name: "worker".into(),
            cwd: "/repo".into(),
            agent: "main".into(),
            machine: None,
            fingerprint: None,
            harness: None,
        };
        let full_sender = crate::PeerIdentity {
            machine: Some("box".into()),
            fingerprint: Some("ab12".into()),
            harness: Some(crate::Harness::Claude),
            ..sender.clone()
        };
        let built = [
            Record::Start {
                model: "m".into(),
                label: "l".into(),
                prompt: "p".into(),
                ts: 0,
                attachments: Vec::new(),
            },
            Record::Start {
                model: "m".into(),
                label: "l".into(),
                prompt: "p".into(),
                ts: 1_700_000_001,
                attachments: Vec::new(),
            },
            Record::Reasoning { text: "hmm".into() },
            Record::Text {
                chunk: "hello \"quoted\" ✓\n".into(),
            },
            Record::ToolStart {
                id: "t1".into(),
                name: "edit".into(),
                args: r#"{"path":"src/main.rs"}"#.into(),
            },
            Record::ToolStartContinuation {
                id: "t1".into(),
                chunk: " tail".into(),
            },
            Record::ToolOutput {
                id: "t1".into(),
                chunk: "out".into(),
            },
            Record::ToolEnd {
                id: "t1".into(),
                name: "edit".into(),
                result: "ok".into(),
                ok: true,
            },
            Record::ToolEndContinuation {
                id: "t1".into(),
                chunk: "more".into(),
            },
            Record::ToolEnd {
                id: "t2".into(),
                name: "shell".into(),
                result: "boom".into(),
                ok: false,
            },
            Record::Notice {
                msg: "retrying".into(),
            },
            Record::PeerDelivered {
                sender,
                text: "hi".into(),
            },
            Record::PeerDelivered {
                sender: full_sender,
                text: "hi".into(),
            },
            Record::PeerRelayed {
                from: "task#1".into(),
                to: "task#2".into(),
                text: "check line 42".into(),
            },
            Record::Steered {
                text: "stop".into(),
                attachments: Vec::new(),
            },
            Record::Error {
                msg: "old".into(),
                ts: 0,
            },
            Record::Error {
                msg: "boom".into(),
                ts: 1_700_000_002,
            },
            Record::End {
                status: EndStatus::Ok,
                bytes: 0,
                ts: 0,
            },
            Record::End {
                status: EndStatus::Failed,
                bytes: 3,
                ts: 1_700_000_003,
            },
            Record::End {
                status: EndStatus::Panicked,
                bytes: 0,
                ts: 0,
            },
            Record::End {
                status: EndStatus::Cancelled,
                bytes: 0,
                ts: 0,
            },
            Record::Cost(TranscriptCost::default()),
            Record::Cost(TranscriptCost::from_usd(0.75, true)),
            Record::Steered {
                text: "look at this".into(),
                attachments: vec![AttachmentRef {
                    filename: "shot.png".into(),
                    media_type: "image/png".into(),
                    len: 3,
                    sha256: "ab12".into(),
                }],
            },
            Record::Start {
                model: "m".into(),
                label: "l".into(),
                prompt: "sort it".into(),
                ts: 1_700_000_004,
                attachments: vec![AttachmentRef {
                    filename: "notes.pdf".into(),
                    media_type: "application/pdf".into(),
                    len: 2_048,
                    sha256: "cd34".into(),
                }],
            },
        ];
        let lines: Vec<&str> = include_str!("golden_records.jsonl").lines().collect();
        assert_eq!(
            lines.len(),
            built.len(),
            "one fixture line per built record"
        );
        for (line, record) in lines.iter().zip(&built) {
            assert_eq!(&serde_json::to_string(record).unwrap(), line);
            let parsed: Record = serde_json::from_str(line).unwrap();
            assert_eq!(&parsed, record);
            assert_eq!(&serde_json::to_string(&parsed).unwrap(), line);
        }
    }

    /// Legacy unstamped record lines fold with no sequence, no opening time,
    /// no thought duration and the caller's fallback time. `Record::Error`
    /// still folds through `error_notice`.
    #[test]
    fn legacy_unstamped_lines_fold_with_no_stamps_or_duration() {
        let fallback = Timestamp::from_millisecond(1_500_000_000_000).unwrap();
        let lines = include_str!("golden_records.jsonl")
            .lines()
            .map(str::to_string);
        let (entries, skipped, cost) = fold_lines(lines, fallback);
        assert_eq!(skipped, 0);
        assert_eq!(cost, Some(TranscriptCost::from_usd(0.75, true)));
        assert!(!entries.is_empty());
        for entry in &entries {
            assert_eq!(entry.seq, None);
            assert_eq!(entry.first_at_ms, None);
            assert_eq!(entry.time, fallback);
        }
        assert!(
            entries.iter().any(
                |e| matches!(&e.kind, crate::EntryKind::Reasoning { text, took_ms: None } if text == "hmm")
            ),
            "the legacy thought keeps took_ms None: {entries:?}"
        );
        for msg in ["[error] old", "[error] boom"] {
            assert!(
                entries
                    .iter()
                    .any(|e| matches!(&e.kind, crate::EntryKind::System(s) if s == msg)),
                "error record folds to its marked notice: {msg}"
            );
        }
    }

    /// A retry line folds to no entry of its own, and ends the blocks the stream
    /// broke off in: the reply block closes, so the reply the next attempt
    /// streamed is a block of its own rather than an append to the partial one,
    /// and the thought still streaming settles at the retry, so the next
    /// attempt's thinking opens a second block instead of running into the
    /// first through the wait.
    #[test]
    fn a_retry_line_ends_the_blocks_the_stream_broke_off_in() {
        let lines = [
            r#"{"t":"text","chunk":"Half an ans","seq":1,"at_ms":1000}"#,
            r#"{"t":"retry","cause":"stream interrupted","delay_ms":10000,"attempt":2,"max_attempts":10,"at_ms":1500}"#,
            r#"{"t":"text","chunk":"The whole answer","seq":2,"at_ms":12000}"#,
        ];
        let (entries, skipped, _) =
            fold_lines(lines.into_iter().map(str::to_string), Timestamp::UNIX_EPOCH);
        assert_eq!(skipped, 0, "the retry line is a record, not a skipped line");
        let replies: Vec<&str> = entries
            .iter()
            .map(|e| match &e.kind {
                crate::EntryKind::Assistant(text) => text.as_str(),
                other => panic!("not a reply block: {other:?}"),
            })
            .collect();
        assert_eq!(replies, ["Half an ans", "The whole answer"]);

        let lines = [
            r#"{"t":"reasoning","text":"weighing","seq":1,"at_ms":1000}"#,
            r#"{"t":"retry","cause":"stream interrupted","delay_ms":10000,"attempt":2,"max_attempts":10,"at_ms":1500}"#,
            r#"{"t":"reasoning","text":"weighing again","seq":2,"at_ms":12000}"#,
        ];
        let (entries, skipped, _) =
            fold_lines(lines.into_iter().map(str::to_string), Timestamp::UNIX_EPOCH);
        assert_eq!(skipped, 0, "the retry line is a record, not a skipped line");
        let thoughts: Vec<(&str, Option<u64>)> = entries
            .iter()
            .map(|e| match &e.kind {
                crate::EntryKind::Reasoning { text, took_ms } => (text.as_str(), *took_ms),
                other => panic!("not a thought block: {other:?}"),
            })
            .collect();
        assert_eq!(
            thoughts,
            [("weighing", Some(500)), ("weighing again", None)],
            "the first thought ends at the retry, not through its 10s wait"
        );
    }

    /// The attachment-reference list on a user-message record is a durable
    /// contract: it round-trips through JSON as its four fields per attachment,
    /// and rides the fold onto the user entry the record opened — for a
    /// steering message and for a prompt alike.
    #[test]
    fn attachment_references_round_trip_and_fold_onto_the_message_entry() {
        let shot = AttachmentRef {
            filename: "shot.png".into(),
            media_type: "image/png".into(),
            len: 3,
            sha256: "ab12".into(),
        };
        let records = [
            Record::Steered {
                text: "look at this".into(),
                attachments: vec![shot.clone()],
            },
            Record::Start {
                model: "m".into(),
                label: "l".into(),
                prompt: "sort it".into(),
                ts: 1_700_000_004,
                attachments: vec![shot.clone()],
            },
        ];
        let lines: Vec<String> = records
            .iter()
            .map(|record| serde_json::to_string(record).unwrap())
            .collect();
        for (line, record) in lines.iter().zip(&records) {
            assert!(
                line.contains(
                    r#""attachments":[{"filename":"shot.png","media_type":"image/png","len":3,"sha256":"ab12"}]"#
                ),
                "the reference is on the line as its four fields: {line}"
            );
            assert_eq!(&serde_json::from_str::<Record>(line).unwrap(), record);
        }
        let (entries, skipped, _) = fold_lines(lines.into_iter(), Timestamp::UNIX_EPOCH);
        assert_eq!(skipped, 0);
        let messages: Vec<&str> = entries
            .iter()
            .map(|entry| match &entry.kind {
                crate::EntryKind::User(text) => text.as_str(),
                other => panic!("not a user turn: {other:?}"),
            })
            .collect();
        assert_eq!(messages, ["look at this", "sort it"]);
        for entry in &entries {
            assert_eq!(entry.attachments, vec![shot.clone()], "{entry:?}");
        }
        // The references are content, not decoration: an entry carrying them
        // differs from the same entry without them in equality and in its
        // content hash — the render-cache key — and the entry the fold opened
        // is hashed with them, the way a caller attaching them refreshes it.
        let bare = crate::Entry::at(
            crate::EntryKind::User("look at this".into()),
            Timestamp::UNIX_EPOCH,
        );
        let mut attached = crate::Entry::at(
            crate::EntryKind::User("look at this".into()),
            Timestamp::UNIX_EPOCH,
        );
        attached.set_attachments([shot.clone()]);
        assert_ne!(
            bare, attached,
            "an entry with attachments is not the bare entry"
        );
        assert_ne!(
            bare.content_hash, attached.content_hash,
            "and hashes differently: the row shows them"
        );
        let mut hashed = crate::Entry::at(
            crate::EntryKind::User("look at this".into()),
            Timestamp::UNIX_EPOCH,
        );
        hashed.attachments = vec![shot.clone()];
        hashed.refresh_hash();
        assert_eq!(
            attached.content_hash, hashed.content_hash,
            "set_attachments refreshes the hash it changes"
        );
        assert_eq!(
            entries[0].content_hash, attached.content_hash,
            "the folded turn is hashed with its references"
        );
        // Only the message records carry references; the rest of the records
        // a transcript holds carry none.
        for record in [
            Record::Text { chunk: "hi".into() },
            Record::Reasoning { text: "hm".into() },
            Record::End {
                status: EndStatus::Ok,
                bytes: 2,
                ts: 1,
            },
        ] {
            assert!(record.attachments().is_empty(), "{record:?}");
        }
    }

    /// A message record written before the attachment field existed carries no
    /// `attachments` key and folds exactly as it did before: the same entries,
    /// with no references. A record with an empty list writes no key either, so
    /// a new build's plain message is the byte-for-byte line an old build wrote.
    #[test]
    fn a_message_record_without_attachments_folds_unchanged() {
        let old = [
            r#"{"t":"steered","text":"hello"}"#,
            r#"{"t":"start","model":"m","label":"l","prompt":"task","ts":1700000001}"#,
        ];
        let current = [
            Record::Steered {
                text: "hello".into(),
                attachments: Vec::new(),
            },
            Record::Start {
                model: "m".into(),
                label: "l".into(),
                prompt: "task".into(),
                ts: 1_700_000_001,
                attachments: Vec::new(),
            },
        ];
        for (now, then) in current.iter().zip(&old) {
            assert_eq!(&serde_json::to_string(now).unwrap(), then);
        }
        let fold = |lines: &[String]| {
            let (entries, skipped, cost) = fold_lines(lines.iter().cloned(), Timestamp::UNIX_EPOCH);
            assert_eq!(skipped, 0);
            assert_eq!(cost, None);
            serde_json::to_string(&entries).unwrap()
        };
        let from_old = fold(&old.map(str::to_string));
        assert_eq!(
            from_old,
            fold(&current.map(|r| serde_json::to_string(&r).unwrap()))
        );
        let entries: Vec<crate::Entry> = serde_json::from_str(&from_old).unwrap();
        assert_eq!(entries.len(), 2);
        for entry in &entries {
            assert!(entry.attachments.is_empty(), "{entry:?}");
        }
        // A session file's entry list written before the field carries no key
        // and still reads back.
        let legacy_entry = r#"{"kind":"user","data":"hello","time":1700000000}"#;
        let parsed: crate::Entry = serde_json::from_str(legacy_entry).unwrap();
        assert!(parsed.attachments.is_empty());
        assert_eq!(serde_json::to_string(&parsed).unwrap(), legacy_entry);
    }

    /// Stamped lines fill `seq`, `first_at_ms` and the wire time; coalescing
    /// keeps the opening line's stamp and the next event's time measures the
    /// thought's duration.
    #[test]
    fn stamped_lines_fold_with_sequence_time_and_thinking_duration() {
        let lines = [
            r#"{"t":"reasoning","text":"think","seq":1,"at_ms":1000}"#,
            r#"{"t":"reasoning","text":"ing","seq":2,"at_ms":1100}"#,
            r#"{"t":"text","chunk":"answer","seq":3,"at_ms":1250}"#,
            r#"{"t":"text","chunk":" more","seq":4,"at_ms":1300}"#,
        ];
        let (entries, skipped, cost) =
            fold_lines(lines.into_iter().map(str::to_string), Timestamp::UNIX_EPOCH);
        assert_eq!(skipped, 0);
        assert_eq!(cost, None);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].seq, Some(1));
        assert_eq!(entries[0].first_at_ms, Some(1000));
        assert_eq!(entries[0].time.as_millisecond(), 1000);
        assert!(matches!(
            &entries[0].kind,
            crate::EntryKind::Reasoning { text, took_ms: Some(250) } if text == "thinking"
        ));
        assert_eq!(entries[1].seq, Some(3));
        assert_eq!(entries[1].first_at_ms, Some(1250));
        assert_eq!(entries[1].time.as_millisecond(), 1250);
        assert!(matches!(&entries[1].kind, crate::EntryKind::Assistant(s) if s == "answer more"));
    }

    #[test]
    fn a_zero_or_negative_at_ms_with_a_seq_is_a_real_stamp_but_a_missing_one_is_not() {
        let fallback = Timestamp::from_millisecond(1_600_000_000_000).unwrap();
        let lines = [
            r#"{"t":"reasoning","text":"zero","seq":4,"at_ms":0}"#,
            r#"{"t":"text","chunk":"pre-epoch","seq":5,"at_ms":-500}"#,
            r#"{"t":"notice","msg":"missing","seq":6}"#,
        ];
        let (entries, skipped, _) = fold_lines(lines.into_iter().map(str::to_string), fallback);
        assert_eq!(skipped, 0);
        assert_eq!(entries.len(), 3);

        assert_eq!(entries[0].seq, Some(4));
        assert_eq!(entries[0].first_at_ms, Some(0));
        assert_eq!(entries[0].time.as_millisecond(), 0);

        assert_eq!(entries[1].seq, Some(5));
        assert_eq!(entries[1].first_at_ms, Some(-500));
        assert_eq!(entries[1].time.as_millisecond(), -500);

        assert_eq!(entries[2].seq, None);
        assert_eq!(entries[2].first_at_ms, None);
        assert_eq!(entries[2].time, fallback);
    }

    /// A legacy `Line` carries `at_ms` and no `seq`. That time is not a
    /// canonical stamp: folding it must leave the entries unstamped and invent
    /// no thinking duration.
    #[test]
    fn a_line_with_at_ms_but_no_seq_folds_unstamped() {
        let fallback = Timestamp::from_millisecond(1_600_000_000_000).unwrap();
        let reasoning = Record::Reasoning { text: "hmm".into() };
        let text = Record::Text {
            chunk: "answer".into(),
        };
        let lines = [
            Line {
                record: &reasoning,
                seq: None,
                at_ms: Some(1_700_000_000_000),
            },
            Line {
                record: &text,
                seq: None,
                at_ms: Some(1_700_000_000_500),
            },
        ]
        .map(|line| serde_json::to_string(&line).unwrap());
        assert!(
            lines
                .iter()
                .all(|line| line.contains(r#""at_ms":"#) && !line.contains(r#""seq""#)),
            "the fixture lines carry at_ms and no seq: {lines:?}"
        );
        let (entries, skipped, _) = fold_lines(lines.into_iter(), fallback);
        assert_eq!(skipped, 0);
        assert_eq!(entries.len(), 2);
        for entry in &entries {
            assert_eq!(entry.seq, None);
            assert_eq!(entry.first_at_ms, None);
            assert_eq!(entry.time, fallback);
        }
        assert!(matches!(
            &entries[0].kind,
            crate::EntryKind::Reasoning { took_ms: None, .. }
        ));
    }

    /// A log mixing legacy unstamped lines with canonical stamped lines folds
    /// each line on its own terms: the legacy entries keep `seq`, `first_at_ms`
    /// and `took_ms` unset and the fallback wire time, while the stamped entries
    /// carry their sequence, canonical time and measured thinking duration.
    #[test]
    fn a_mixed_legacy_and_stamped_log_folds_each_line_on_its_own_terms() {
        let fallback = Timestamp::from_millisecond(1_600_000_000_000).unwrap();
        let lines = [
            r#"{"t":"reasoning","text":"legacy thought"}"#,
            r#"{"t":"text","chunk":"legacy reply","at_ms":1700000000000}"#,
            r#"{"t":"reasoning","text":"stamped thought","seq":10,"at_ms":2000}"#,
            r#"{"t":"text","chunk":"stamped reply","seq":11,"at_ms":2250}"#,
        ];
        let (entries, skipped, _) = fold_lines(lines.into_iter().map(str::to_string), fallback);
        assert_eq!(skipped, 0);
        assert_eq!(entries.len(), 4);

        assert_eq!(entries[0].seq, None);
        assert_eq!(entries[0].first_at_ms, None);
        assert_eq!(entries[0].time, fallback);

        assert_eq!(entries[1].seq, None);
        assert_eq!(entries[1].first_at_ms, None);
        assert_eq!(entries[1].time, fallback, "legacy at_ms alone is ignored");

        assert_eq!(entries[2].seq, Some(10));
        assert_eq!(entries[2].first_at_ms, Some(2000));
        assert_eq!(entries[2].time.as_millisecond(), 2000);
        assert!(matches!(
            &entries[2].kind,
            crate::EntryKind::Reasoning { text, took_ms: Some(250) } if text == "stamped thought"
        ));

        assert_eq!(entries[3].seq, Some(11));
        assert_eq!(entries[3].first_at_ms, Some(2250));
        assert_eq!(entries[3].time.as_millisecond(), 2250);
    }

    #[test]
    fn max_line_seq_finds_the_highest_sequence_across_line_shapes() {
        let empty: [&str; 0] = [];
        assert_eq!(max_line_seq(empty.into_iter().map(str::to_string)), None);

        let legacy = [
            r#"{"t":"text","chunk":"old"}"#,
            r#"{"t":"text","chunk":"old arrival","at_ms":1700000000000}"#,
        ];
        assert_eq!(
            max_line_seq(legacy.into_iter().map(str::to_string)),
            None,
            "legacy lines without seq yield None"
        );

        let with_torn = [
            r#"{"t":"text","chunk":"first","seq":3,"at_ms":10}"#,
            r#"{"t":"reasoning","tex"#,
            r#"{"t":"text","chunk":"torn""#,
            r#"{"t":"text","chunk":"second","seq":7,"at_ms":20}"#,
        ];
        assert_eq!(
            max_line_seq(with_torn.into_iter().map(str::to_string)),
            Some(7),
            "torn and unparseable lines are skipped"
        );

        let non_monotonic = [
            r#"{"t":"text","chunk":"a","seq":9,"at_ms":10}"#,
            r#"{"t":"text","chunk":"b","seq":2,"at_ms":20}"#,
            r#"{"t":"text","chunk":"c","seq":5,"at_ms":30}"#,
        ];
        assert_eq!(
            max_line_seq(non_monotonic.into_iter().map(str::to_string)),
            Some(9),
            "the maximum wins regardless of line order"
        );

        let unknown_kind = [
            r#"{"t":"future_record","payload":{"nested":true},"seq":12}"#,
            r#"{"t":"text","chunk":"known","seq":4,"at_ms":10}"#,
            r#"{"seq":15,"t":"another_future"}"#,
        ];
        assert_eq!(
            max_line_seq(unknown_kind.into_iter().map(str::to_string)),
            Some(15),
            "unknown record kinds still contribute their seq"
        );
    }

    #[test]
    fn backward_clock_on_stored_lines_clamps_to_zero() {
        let lines = [
            r#"{"t":"reasoning","text":"hmm","seq":1,"at_ms":2000}"#,
            r#"{"t":"text","chunk":"answer","seq":2,"at_ms":1000}"#,
        ];
        let (entries, _, _) =
            fold_lines(lines.into_iter().map(str::to_string), Timestamp::UNIX_EPOCH);
        assert!(matches!(
            &entries[0].kind,
            crate::EntryKind::Reasoning {
                took_ms: Some(0),
                ..
            }
        ));
    }

    #[test]
    fn stored_fold_is_deterministic_with_a_future_timestamp() {
        let future_ms = 4_102_444_800_000_i64; // 2100-01-01T00:00:00Z
        let lines = [
            format!(r#"{{"t":"reasoning","text":"hmm","seq":1,"at_ms":{future_ms}}}"#),
            format!(
                r#"{{"t":"text","chunk":"answer","seq":2,"at_ms":{}}}"#,
                future_ms + 500
            ),
        ];
        let fold = |fallback: Timestamp| fold_lines(lines.iter().cloned(), fallback).0;
        let a = fold(Timestamp::UNIX_EPOCH);
        let b = fold(Timestamp::from_millisecond(1_700_000_000_000).unwrap());
        assert_eq!(
            serde_json::to_string(&a).unwrap(),
            serde_json::to_string(&b).unwrap()
        );
        assert_eq!(a[0].time.as_millisecond(), future_ms);
        assert_eq!(a[1].time.as_millisecond(), future_ms + 500);
        assert!(matches!(
            &a[0].kind,
            crate::EntryKind::Reasoning {
                took_ms: Some(500),
                ..
            }
        ));
    }

    /// A large tool payload split into continuation records folds to exactly the
    /// transcript one unsplit record folds to: the pieces rejoin onto the head
    /// before it is applied, so the whole payload survives the split.
    #[test]
    fn a_split_tool_result_folds_the_same_as_one_record() {
        let head =
            r#"{"t":"tool_start","id":"t1","name":"shell","args":"{}","seq":1,"at_ms":1000}"#;
        let split = [
            r#"{"t":"tool_end","id":"t1","name":"shell","result":"first ","ok":true,"seq":2,"at_ms":1200}"#,
            r#"{"t":"tool_end_continuation","id":"t1","chunk":"second "}"#,
            r#"{"t":"tool_end_continuation","id":"t1","chunk":"third"}"#,
        ];
        let whole = [
            r#"{"t":"tool_end","id":"t1","name":"shell","result":"first second third","ok":true,"seq":2,"at_ms":1200}"#,
        ];
        let fold = |lines: &[&str]| -> (Vec<crate::Entry>, usize) {
            let lines = std::iter::once(head)
                .chain(lines.iter().copied())
                .map(str::to_string);
            let (entries, skipped, _) = fold_lines(lines, Timestamp::UNIX_EPOCH);
            (entries, skipped)
        };
        let (expected, expected_skipped) = fold(&whole);
        assert_eq!(expected_skipped, 0);
        let (entries, skipped) = fold(&split);
        assert_eq!(skipped, 0, "a continuation is a record the fold applies");
        assert_eq!(
            serde_json::to_string(&entries).unwrap(),
            serde_json::to_string(&expected).unwrap(),
            "the split payload folds to the one unsplit record's transcript"
        );
        assert!(matches!(
            &entries[0].kind,
            crate::EntryKind::Tool { result, ok: true, done: true, .. }
                if result == "first second third"
        ));
    }

    /// Splitting a large tool payload into continuation lines and folding them
    /// back gives the transcript one unsplit record gives — args and result
    /// alike, with the canonical stamp kept on the head's event alone. A record
    /// that fits the bound comes back borrowed, alone.
    #[test]
    fn split_tool_payload_round_trips_through_the_fold() {
        fn lines_for(record: &Record, seq: u64, at_ms: i64, max_bytes: usize) -> Vec<String> {
            split_tool_payload(record, max_bytes)
                .iter()
                .enumerate()
                .map(|(index, part)| {
                    // The head line keeps the event's canonical stamp; a
                    // continuation is part of it and carries none of its own.
                    let line = if index == 0 {
                        Line::stamped(part.as_ref(), seq, at_ms)
                    } else {
                        Line::framing(part.as_ref())
                    };
                    serde_json::to_string(&line).unwrap()
                })
                .collect()
        }

        let args = format!(r#"{{"path":"src/gödel.rs","body":"{}"}}"#, "λ".repeat(40));
        let result = format!("{}{}", "line of shell output\n".repeat(20), "and the tail");
        let start = Record::ToolStart {
            id: "t1".into(),
            name: "edit".into(),
            args: args.clone(),
        };
        let end = Record::ToolEnd {
            id: "t1".into(),
            name: "edit".into(),
            result: result.clone(),
            ok: true,
        };

        let whole = [
            lines_for(&start, 1, 1000, usize::MAX),
            lines_for(&end, 2, 1200, usize::MAX),
        ]
        .concat();
        assert_eq!(whole.len(), 2, "a record that fits its bound is one line");
        assert!(matches!(
            split_tool_payload(&start, usize::MAX).as_slice(),
            [Cow::Borrowed(_)]
        ));

        let split = [lines_for(&start, 1, 1000, 16), lines_for(&end, 2, 1200, 16)].concat();
        assert!(
            split.len() > 4,
            "both payloads split across lines: {split:?}"
        );
        for line in &split {
            let record: Record = serde_json::from_str(line).unwrap();
            match record {
                Record::ToolStart { args, .. } => assert!(args.len() <= 16, "{line}"),
                Record::ToolStartContinuation { chunk, .. } => {
                    assert!(chunk.len() <= 16, "{line}");
                }
                Record::ToolEnd { result, .. } => assert!(result.len() <= 16, "{line}"),
                Record::ToolEndContinuation { chunk, .. } => {
                    assert!(chunk.len() <= 16, "{line}");
                }
                other => panic!("a split record is a tool head or continuation: {other:?}"),
            }
        }

        let fold = |lines: Vec<String>| -> (Vec<crate::Entry>, usize) {
            let (entries, skipped, _) = fold_lines(lines.into_iter(), Timestamp::UNIX_EPOCH);
            (entries, skipped)
        };
        let (expected, expected_skipped) = fold(whole);
        assert_eq!(expected_skipped, 0);
        let (entries, skipped) = fold(split);
        assert_eq!(skipped, 0, "every continuation rejoins its head");
        assert_eq!(
            serde_json::to_string(&entries).unwrap(),
            serde_json::to_string(&expected).unwrap(),
            "the split payload folds to the one unsplit record's transcript"
        );
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].seq, Some(1), "the head line's stamp alone");
        assert_eq!(entries[0].first_at_ms, Some(1000));
        assert!(matches!(
            &entries[0].kind,
            crate::EntryKind::Tool { id, args: folded_args, result: folded_result, ok: true, done: true, .. }
                if id == "t1" && folded_args == &args && folded_result == &result
        ));
    }

    /// A continuation continues the call its `id` names: one carrying another
    /// call's `id` is refused and counted skipped, its chunk never reaching the
    /// head's payload, while the pieces that do name it still rejoin.
    #[test]
    fn a_continuation_of_another_call_is_skipped_and_leaves_the_head_alone() {
        let lines = [
            r#"{"t":"tool_start","id":"t1","name":"shell","args":"{}","seq":1,"at_ms":1000}"#,
            r#"{"t":"tool_start_continuation","id":"t2","chunk":"not t1's"}"#,
            r#"{"t":"tool_start_continuation","id":"t1","chunk":" own"}"#,
            r#"{"t":"tool_end","id":"t1","name":"shell","result":"done","ok":true,"seq":2,"at_ms":1100}"#,
        ];
        let (entries, skipped, _) =
            fold_lines(lines.into_iter().map(str::to_string), Timestamp::UNIX_EPOCH);
        assert_eq!(
            skipped, 1,
            "the other call's piece is the one skipped record"
        );
        assert_eq!(entries.len(), 1);
        assert!(matches!(
            &entries[0].kind,
            crate::EntryKind::Tool { args, result, ok: true, done: true, .. }
                if args == "{} own" && result == "done"
        ));
    }

    /// The same for the result payload: a `tool_end_continuation` carrying
    /// another call's `id` is refused and counted skipped, its chunk never
    /// reaching the head's `result`, while the piece that does name it rejoins.
    #[test]
    fn a_result_continuation_of_another_call_is_skipped_and_leaves_the_head_alone() {
        let lines = [
            r#"{"t":"tool_start","id":"t1","name":"shell","args":"{}","seq":1,"at_ms":1000}"#,
            r#"{"t":"tool_end","id":"t1","name":"shell","result":"head","ok":true,"seq":2,"at_ms":1100}"#,
            r#"{"t":"tool_end_continuation","id":"t2","chunk":"not t1's"}"#,
            r#"{"t":"tool_end_continuation","id":"t1","chunk":" tail"}"#,
        ];
        let (entries, skipped, _) =
            fold_lines(lines.into_iter().map(str::to_string), Timestamp::UNIX_EPOCH);
        assert_eq!(
            skipped, 1,
            "the other call's piece is the one skipped record"
        );
        assert_eq!(entries.len(), 1);
        assert!(matches!(
            &entries[0].kind,
            crate::EntryKind::Tool { result, ok: true, done: true, .. }
                if result == "head tail"
        ));
    }

    /// A continuation with no head to extend — its head line was torn away — is
    /// one skipped record, and neither it nor the records around it cost the
    /// payload that does rejoin.
    #[test]
    fn a_continuation_without_its_head_is_skipped_and_the_rest_folds() {
        let lines = [
            r#"{"t":"tool_end_continuation","id":"t1","chunk":"orphan"}"#,
            r#"{"t":"tool_start","id":"t1","name":"shell","args":"{}","seq":1,"at_ms":1000}"#,
            r#"{"t":"tool_end","id":"t1","name":"shell","result":"head","ok":true,"seq":2,"at_ms":1100}"#,
            r#"{"t":"tool_end_continuation","id":"t1","chunk":" tail"}"#,
        ];
        let (entries, skipped, _) =
            fold_lines(lines.into_iter().map(str::to_string), Timestamp::UNIX_EPOCH);
        assert_eq!(skipped, 1, "the headless piece alone is skipped");
        assert_eq!(entries.len(), 1);
        assert!(matches!(
            &entries[0].kind,
            crate::EntryKind::Tool { result, ok: true, done: true, .. }
                if result == "head tail"
        ));
    }

    /// The documented bounds hold at their edges: a character longer than the
    /// bound rides whole in a piece of its own, and a bound of 0 or 1 byte
    /// terminates the split with every piece rejoining the original payload.
    #[test]
    fn split_tool_payload_keeps_a_wide_character_whole_and_terminates_at_tiny_bounds() {
        fn piece(record: &Record) -> &str {
            match record {
                Record::ToolStart { args, .. } => args,
                Record::ToolStartContinuation { chunk, .. } => chunk,
                Record::ToolEnd { result, .. } => result,
                Record::ToolEndContinuation { chunk, .. } => chunk,
                other => panic!("not a tool payload record: {other:?}"),
            }
        }

        // 1, 2 and 4 UTF-8 bytes wide.
        let payload = "aλ🦀b";
        let start = Record::ToolStart {
            id: "t1".into(),
            name: "shell".into(),
            args: payload.into(),
        };
        let end = Record::ToolEnd {
            id: "t1".into(),
            name: "shell".into(),
            result: payload.into(),
            ok: true,
        };
        for bound in [0usize, 1, 2, 3] {
            for record in [&start, &end] {
                let parts = split_tool_payload(record, bound);
                let chunks: Vec<&str> = parts.iter().map(|part| piece(part)).collect();
                assert_eq!(
                    chunks.concat(),
                    payload,
                    "bound {bound}: the pieces rejoin the payload whole"
                );
                for chunk in &chunks {
                    assert!(
                        chunk.len() <= bound.max(1) || chunk.chars().count() == 1,
                        "bound {bound}: {chunk:?} fits the bound or is one whole character"
                    );
                }
            }
        }
    }
}
