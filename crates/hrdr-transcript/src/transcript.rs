//! The transcript data model shared across hrdr: the [`Entry`] struct (one
//! rendered item in the conversation, with the time it arrived) plus the
//! representation-independent queries over a slice of entries — search, message
//! counting/indexing, and text export. How an `Entry` is painted is the
//! frontend's business; what counts as a "message", how `/find` matches, and the
//! export formats are shared here so every frontend stays consistent.
//!
//! `Entry` is also the on-disk form: a session file stores its transcript as
//! exactly these entries, so a resume restores what was on screen without a
//! lossy rebuild from the chat messages.

use crate::display::DisplayEntry;
use crate::event::StoredStamp;
use crate::peer::PeerIdentity;
use crate::{
    AgentRef,
    AttachmentRef,
    EntryKey,
    Event,
    EventBody,
};
use jiff::Timestamp;
use serde::{
    Deserialize,
    Serialize,
};
use std::hash::{
    Hash,
    Hasher,
};
use std::sync::atomic::{
    AtomicU64,
    Ordering,
};

/// Stable, process-local identity of one rendered transcript entry.
///
/// This is deliberately not persisted: restoring a session creates fresh entry
/// identities, while cloning an entry preserves the identity of that logical row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EntryId(u64);

impl EntryId {
    fn fresh() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                next.checked_add(1)
            })
            .expect("transcript entry ID exhausted");
        Self(id)
    }
}

impl Default for EntryId {
    fn default() -> Self {
        Self::fresh()
    }
}

/// One rendered item in the transcript, stamped with the local time it was
/// added. Serializes as a flat object: `{"kind": "user", "data": "hi",
/// "time": 1700000000}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    #[serde(flatten)]
    pub kind: EntryKind,
    /// When this entry was opened (from `first_at_ms` when stamped);
    /// serialized as whole unix seconds.
    #[serde(with = "unix_time")]
    pub time: Timestamp,
    /// The per-agent sequence number of the event that opened this entry, when
    /// it came from a stamped event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    /// Unix milliseconds of the event that opened this entry, when stamped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_at_ms: Option<i64>,
    /// The attachment references a user message carried (a prompt, or a
    /// steering message delivered into the conversation): four fields per
    /// attachment — name, media type, length, digest — and never bytes or a
    /// path. The blobs live beside the session in `blobs/`. Absent in files
    /// written before the field, and read as none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<AttachmentRef>,
    /// Precomputed hash of the content fields that affect rendering (excludes
    /// timestamps and `took_ms`).
    /// Computed on construction and refreshed on mutation. Never serialized.
    #[serde(skip, default)]
    pub content_hash: u64,
    /// Stable process-local identity, regenerated when a persisted entry is restored.
    #[serde(skip, default)]
    pub(crate) id: EntryId,
    /// Whether this entry's assistant block is closed: the stream that was
    /// writing it broke off, so the next text delta opens a block of its own
    /// rather than appending to the partial one ([`close_open_text`]).
    ///
    /// Process-local and never persisted, like `id`: a restored transcript has
    /// no stream left to continue.
    #[serde(skip, default)]
    pub(crate) closed: bool,
}

impl PartialEq for Entry {
    fn eq(&self, other: &Self) -> bool {
        // `seq` and `first_at_ms` are excluded as stamp metadata, like `id` and
        // `content_hash`, so equality compares content (`kind`, `time` and the
        // attachments a message carried).
        self.kind == other.kind && self.time == other.time && self.attachments == other.attachments
    }
}

/// The prefix a system or notice entry carries to be drawn as an error — one
/// spelling, so the producers and the renderer cannot drift. Every producer
/// puts it on: the session's turn (`registry::turns`), a sub-agent's worker
/// (`delegation::worker`), a replayed error record (`crate::error_notice`)
/// and a failed `/compact` (`compaction_message` in `hrdr-app`).
pub const ERROR_NOTICE_MARKER: &str = "[error] ";

/// What an [`Entry`] holds. Everything here round-trips through the session
/// file; expansion state (which tool groups are folded out) is frontend view
/// state, keyed by the tool-call ids, and never persisted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum EntryKind {
    /// The session banner: logo animation on the left, session details on the
    /// right. Carries no data — the details are read from the live session
    /// state at render time, so a resumed header shows the *current* model and
    /// provider rather than whatever was in use when it was written.
    Header,
    User(String),
    Assistant(String),
    /// A block of the model's thinking. `took_ms` is set when the block ends,
    /// and drives the `Thought: 1.2s` label; while `None` the block is still
    /// streaming and the frontend shows a spinner instead. The label is never
    /// part of `text` — it's chrome the renderer adds.
    Reasoning {
        text: String,
        #[serde(default)]
        took_ms: Option<u64>,
    },
    Tool {
        id: String,
        name: String,
        args: String,
        result: String,
        ok: bool,
        done: bool,
    },
    System(String),
    /// Session-lifecycle chrome: the welcome banner, "resumed session …",
    /// "session saved as …", "config reloaded …". Rendered like [`Self::System`]
    /// but **never persisted** — every launch and every resume regenerates its
    /// own, so saving them would accrete a fresh copy per resume.
    Notice(String),
    /// A peer message delivered into this agent's context. `sender` is the
    /// verified identity the delivery carried; `text` keeps the model-facing
    /// provenance header and wrapper framing, which [`DisplayEntry`] strips for
    /// a person to read.
    PeerReceived {
        sender: PeerIdentity,
        text: String,
    },
    /// A peer message sent or relayed from this agent to another peer: `from`
    /// and `to` are the agent labels the message crossed between, and `text`
    /// is the message body.
    PeerRelayed {
        from: String,
        to: String,
        text: String,
    },
    /// Final per-turn stats line, appended below the last output.
    Stats(String),
    /// A unified diff (e.g. `/diff`), rendered with diff coloring.
    Diff(String),
}

impl Entry {
    /// An entry stamped with the current time.
    pub fn now(kind: EntryKind) -> Self {
        let content_hash = Self::kind_hash(&kind, &[]);
        Self {
            kind,
            time: Timestamp::now(),
            seq: None,
            first_at_ms: None,
            attachments: Vec::new(),
            content_hash,
            id: EntryId::fresh(),
            closed: false,
        }
    }

    /// An entry stamped with an explicit time (restoring, or in tests).
    pub fn at(kind: EntryKind, time: Timestamp) -> Self {
        let content_hash = Self::kind_hash(&kind, &[]);
        Self {
            kind,
            time,
            seq: None,
            first_at_ms: None,
            attachments: Vec::new(),
            content_hash,
            id: EntryId::fresh(),
            closed: false,
        }
    }

    /// Give this entry the attachment references a user message carried,
    /// refreshing its content hash so a render cache keyed on that hash sees
    /// them.
    pub fn set_attachments(&mut self, attachments: impl IntoIterator<Item = AttachmentRef>) {
        self.attachments = attachments.into_iter().collect();
        self.refresh_hash();
    }

    /// This entry's stable process-local identity.
    pub fn id(&self) -> EntryId {
        self.id
    }

    /// The stable identity of this entry within `agent`'s transcript, when it
    /// opened from a stamped event.
    pub fn key(&self, agent: AgentRef) -> Option<EntryKey> {
        self.seq.map(|seq| EntryKey { agent, seq })
    }

    /// The banner that opens a new session.
    pub fn header() -> Self {
        Self::now(EntryKind::Header)
    }

    /// Hash of the content fields that affect rendering. Excludes timestamps
    /// and `took_ms` — and a Tool call's own render no longer depends on any
    /// expand state (it is either hidden behind its group's summary or shown
    /// in full), so the plain content hash serves it unchanged. An entry's
    /// attachment references are content: the row shows them.
    fn kind_hash(kind: &EntryKind, attachments: &[AttachmentRef]) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        match kind {
            EntryKind::Header => {}
            EntryKind::Reasoning { text, .. } => text.hash(&mut h),
            EntryKind::User(t)
            | EntryKind::Assistant(t)
            | EntryKind::System(t)
            | EntryKind::Notice(t)
            | EntryKind::Stats(t)
            | EntryKind::Diff(t) => t.hash(&mut h),
            EntryKind::PeerReceived { sender, text } => {
                sender.hash(&mut h);
                text.hash(&mut h);
            }
            EntryKind::PeerRelayed { from, to, text } => {
                from.hash(&mut h);
                to.hash(&mut h);
                text.hash(&mut h);
            }
            EntryKind::Tool {
                name,
                args,
                result,
                ok,
                done,
                ..
            } => {
                name.hash(&mut h);
                args.hash(&mut h);
                result.hash(&mut h);
                ok.hash(&mut h);
                done.hash(&mut h);
            }
        }
        for attachment in attachments {
            attachment.filename.hash(&mut h);
            attachment.media_type.hash(&mut h);
            attachment.len.hash(&mut h);
            attachment.sha256.hash(&mut h);
        }
        h.finish()
    }

    /// Recompute `content_hash` after an in-place mutation (text push, tool
    /// result/ok/done change, attachments). Called by the event-applier in
    /// `pane.rs`.
    pub fn refresh_hash(&mut self) {
        self.content_hash = Self::kind_hash(&self.kind, &self.attachments);
    }

    /// Fold a streamed delta into `content_hash` without rehashing the whole
    /// accumulated string. `kind_hash` is O(accumulated length), so recomputing
    /// it per chunk makes a reply streamed in ~L/4 deltas O(L²); this combines
    /// the previous hash with just the new chunk. The fold is order-sensitive:
    /// the previous hash is hashed *before* the chunk bytes, so `fold("a")`
    /// then `fold("b")` differs from `fold("b")` then `fold("a")`, and from a
    /// single `fold("ab")`. That matters because `content_hash` is a
    /// render-cache key — equal final content must hash equal, different
    /// content different, and the value must keep changing while text streams
    /// in — and a chunk-order collision (e.g. XORing per-chunk hashes) would
    /// serve a stale rendered block. The final value is not `kind_hash`'s; a
    /// caller that needs the canonical hash of the finished state calls
    /// [`Self::refresh_hash`].
    pub fn fold_content_hash(&mut self, chunk: &str) {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        h.write_u64(self.content_hash);
        h.write(chunk.as_bytes());
        self.content_hash = h.finish();
    }

    pub fn user(text: impl Into<String>) -> Self {
        Self::now(EntryKind::User(text.into()))
    }
    pub fn assistant(text: impl Into<String>) -> Self {
        Self::now(EntryKind::Assistant(text.into()))
    }
    pub fn reasoning(text: impl Into<String>) -> Self {
        Self::now(EntryKind::Reasoning {
            text: text.into(),
            took_ms: None,
        })
    }
    pub fn system(text: impl Into<String>) -> Self {
        Self::now(EntryKind::System(text.into()))
    }
    /// Ephemeral session chrome — see [`EntryKind::Notice`].
    pub fn notice(text: impl Into<String>) -> Self {
        Self::now(EntryKind::Notice(text.into()))
    }
    pub fn stats(text: impl Into<String>) -> Self {
        Self::now(EntryKind::Stats(text.into()))
    }
    pub fn diff(text: impl Into<String>) -> Self {
        Self::now(EntryKind::Diff(text.into()))
    }

    /// A tool call that has not finished yet.
    pub fn tool_running(
        id: impl Into<String>,
        name: impl Into<String>,
        args: impl Into<String>,
    ) -> Self {
        Self::now(EntryKind::Tool {
            id: id.into(),
            name: name.into(),
            args: args.into(),
            result: String::new(),
            ok: false,
            done: false,
        })
    }
}

/// Settle every block a restored or cancelled transcript left open. Nothing can
/// finish these now, so a still-running one would spin its spinner forever: a
/// tool call settles as failed, a thought settles as ended.
///
/// A thought's duration is *not* measured here: any still-open thought is
/// marked ended with a placeholder zero, chosen the same way the tool arm picks
/// `ok: false`, so the block renders in its settled form (`✓ Thought for 0s`)
/// rather than inventing a duration. [`crate::fold_lines`] stamps
/// `first_at_ms` from a canonical `(seq, at_ms)` line stamp and closes a thought
/// it sees end, so `took_ms: None` reaches this arm only for a thought still
/// open at EOF or one folded from a legacy or pre-seq line without a canonical
/// stamp. The zero is what stops those restored thoughts from spinning.
///
/// A caller that still has the live entries — where `first_at_ms` is the real
/// open time — settles the thought with [`finish_open_reasoning_at`] /
/// `finish_open_reasoning` first; this only fills `Some(0)` on
/// `Reasoning { took_ms: None, .. }`, leaving already-settled `Some(_)` entries
/// untouched, for the blocks whose duration genuinely cannot be recovered.
pub fn settle_restored_entries(entries: &mut [Entry]) {
    settle_restored_entries_with_reason(entries, None);
}

/// Settle every block a restored or cancelled transcript left open, returning
/// how many open tool entries were settled. When `reason` is `Some(r)` and an
/// open tool entry has an empty `result`, its `result` is populated with `r`.
pub fn settle_restored_entries_with_reason(entries: &mut [Entry], reason: Option<&str>) -> usize {
    settle_open_entries(entries, reason, |_| false)
}

/// [`settle_restored_entries`] for a turn that was just interrupted, leaving
/// open the tool calls for which `still_running` holds: a call the interrupt
/// moved out of the turn (parked in the background, or waited out) keeps
/// running, and its block is settled by the `ToolEnd` recorded when it
/// finishes (`AgentRegistry::record_parked_tool_end`), not marked failed here.
pub fn settle_interrupted_entries(entries: &mut [Entry], still_running: impl Fn(&str) -> bool) {
    settle_open_entries(entries, None, still_running);
}

/// Settle every open block in `entries` except the tool calls `still_running`
/// keeps: a tool call as failed (with `reason` as its result when it has none),
/// a thought as ended. Returns how many tool calls were settled.
fn settle_open_entries(
    entries: &mut [Entry],
    reason: Option<&str>,
    still_running: impl Fn(&str) -> bool,
) -> usize {
    let mut settled_tools = 0;
    for e in entries {
        match &mut e.kind {
            EntryKind::Tool {
                id,
                result,
                ok,
                done,
                ..
            } if !*done && !still_running(id) => {
                *done = true;
                *ok = false;
                if let Some(r) = reason
                    && result.is_empty()
                {
                    *result = r.to_string();
                }
                e.refresh_hash();
                settled_tools += 1;
            }
            EntryKind::Reasoning {
                took_ms: took @ None,
                ..
            } => *took = Some(0),
            _ => {}
        }
    }
    settled_tools
}

/// A unix-second timestamp, falling back to `fallback` for a value `jiff`
/// can't represent — a corrupt file shouldn't wrap into a plausible pre-epoch
/// date (which `as i64` would do), nor panic.
pub fn time_from_unix(secs: i64, fallback: Timestamp) -> Timestamp {
    Timestamp::from_second(secs).unwrap_or(fallback)
}

/// A unix-millisecond timestamp, falling back to `fallback` for a value `jiff`
/// can't represent.
pub fn time_from_unix_ms(ms: i64, fallback: Timestamp) -> Timestamp {
    Timestamp::from_millisecond(ms).unwrap_or(fallback)
}

/// A `SystemTime` as a [`Timestamp`]. The agent domain uses `SystemTime` for
/// turn wall-clock start (`hrdr_agent::TurnStats::started_at`) and converts it
/// here.
pub fn time_from_system(t: std::time::SystemTime) -> Timestamp {
    Timestamp::try_from(t).unwrap_or(Timestamp::UNIX_EPOCH)
}

/// [`Timestamp`] as unix seconds, for [`Entry`]'s `time` field.
mod unix_time {
    use jiff::Timestamp;
    use serde::{
        Deserialize,
        Deserializer,
        Serializer,
    };

    pub fn serialize<S: Serializer>(t: &Timestamp, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_i64(t.as_second())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Timestamp, D::Error> {
        let secs = i64::deserialize(d)?;
        Ok(super::time_from_unix(secs, Timestamp::UNIX_EPOCH))
    }
}

impl Entry {
    /// The displayable text of a user/assistant message, if this entry is one.
    /// These are the only entries that count as numbered "messages" for `/find`
    /// and export.
    pub fn message_text(&self) -> Option<&str> {
        match &self.kind {
            // A text-less assistant turn (tool calls only) still counts: it has
            // no block of its own, but its `#N assistant` label rides on the
            // previous block as a `/goto` jump point.
            EntryKind::User(s) | EntryKind::Assistant(s) => Some(s),
            _ => None,
        }
    }
}

/// 1-based message numbers whose user/assistant text contains `query`
/// (case-insensitive substring). Message numbers count only user/assistant
/// entries, matching the numbering the frontends display.
///
/// The search runs over the display-cleaned text ([`Entry::display`]), so
/// wrapper framing — nonces, boundary tags and note lines — never produces a
/// hit; real body text still matches.
pub fn find_hits(entries: &[Entry], query: &str) -> Vec<usize> {
    let needle = query.to_ascii_lowercase();
    let mut num = 0;
    let mut hits = Vec::new();
    for e in entries {
        if let DisplayEntry::User(text) | DisplayEntry::Assistant(text) = e.display() {
            num += 1;
            if text.to_ascii_lowercase().contains(&needle) {
                hits.push(num);
            }
        }
    }
    hits
}

/// The transcript as Markdown-ish text (user/assistant/system/diff/tool lines;
/// reasoning and stats are omitted). Used by `/export`. Text is taken from
/// [`Entry::display`], so no wrapper framing appears in the output.
pub fn transcript_to_text(entries: &[Entry]) -> String {
    let mut out = String::new();
    for e in entries {
        match e.display() {
            DisplayEntry::User(s) => out.push_str(&format!("## User\n{s}\n\n")),
            DisplayEntry::Assistant(s) => out.push_str(&format!("## Assistant\n{s}\n\n")),
            DisplayEntry::System(s) => out.push_str(&format!("[{s}]\n\n")),
            DisplayEntry::Diff(s) => out.push_str(&format!("{s}\n\n")),
            DisplayEntry::Tool { name, .. } => out.push_str(&format!("[tool: {name}]\n\n")),
            DisplayEntry::Notice(s) => out.push_str(&format!("[{s}]\n\n")),
            DisplayEntry::PeerReceived { sender, text } => {
                out.push_str(&format!(
                    "[peer message from {}]\n{text}\n\n",
                    sender.display_label()
                ));
            }
            DisplayEntry::PeerRelayed { from, to, text } => {
                out.push_str(&format!("[peer message from {from} to {to}]\n{text}\n\n"));
            }
            DisplayEntry::Reasoning { .. } | DisplayEntry::Stats(_) | DisplayEntry::Header => {}
        }
    }
    out.trim_end().to_string()
}

/// One entry-level change a reducer application made, in the order the reducer
/// applied it. A bridge carrying the transcript across a boundary turns each
/// into an incremental patch operation, so a streamed chunk crosses as its own
/// delta rather than a re-sent entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryOp {
    /// A new entry was appended at the tail.
    Push {
        /// Index of the appended entry once it lands.
        index: usize,
    },
    /// `delta` was appended to the assistant or reasoning text of an entry.
    AppendText {
        /// Index of the entry whose text grew.
        index: usize,
        /// The appended chunk.
        delta: String,
    },
    /// `delta` was appended to the result of a tool entry.
    AppendResult {
        /// Index of the tool entry whose result grew.
        index: usize,
        /// The appended output chunk.
        delta: String,
    },
    /// A reasoning block settled with its measured duration.
    SettleThought {
        /// Index of the settled reasoning entry.
        index: usize,
        /// How long the block was open, in milliseconds.
        took_ms: u64,
    },
    /// An entry was rewritten in place (a tool call ended).
    Replace {
        /// Index of the rewritten entry.
        index: usize,
    },
}

impl EntryOp {
    /// The entry index this operation touches.
    pub fn index(&self) -> usize {
        match self {
            Self::Push { index }
            | Self::AppendText { index, .. }
            | Self::AppendResult { index, .. }
            | Self::SettleThought { index, .. }
            | Self::Replace { index } => *index,
        }
    }
}

/// What a reducer application changed. `earliest_dirty` is `None` when the
/// event caused no rendered transcript change; `ops` lists the entry changes in
/// the order they were applied.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TranscriptMutation {
    pub earliest_dirty: Option<usize>,
    pub ops: Vec<EntryOp>,
}

impl TranscriptMutation {
    /// A mutation for a caller that changed `index` itself, with no reducer
    /// entry operation to report.
    pub fn changed(index: usize) -> Self {
        Self {
            earliest_dirty: Some(index),
            ops: Vec::new(),
        }
    }

    /// Fold a row-less event's only effect through the reducer: close the
    /// still-open reasoning block at the transcript tail, reporting the settle
    /// operation.
    pub fn settle_open_reasoning(transcript: &mut [Entry], at_ms: Option<i64>) -> Self {
        match settle_open_reasoning_at(transcript, at_ms) {
            Some((index, took_ms)) => Self::from_op(EntryOp::SettleThought { index, took_ms }),
            None => Self::default(),
        }
    }

    fn from_op(op: EntryOp) -> Self {
        let mut mutation = Self::default();
        mutation.include(op);
        mutation
    }

    fn include(&mut self, op: EntryOp) {
        self.earliest_dirty = Some(
            self.earliest_dirty
                .map_or(op.index(), |old| old.min(op.index())),
        );
        self.ops.push(op);
    }
}

/// Fold a stamped canonical event into a transcript. The shared reducer behind
/// every pane — the main agent's stream and a sub-agent's stream are assembled
/// by the same rules, so a sub-agent's view reads exactly like the main one.
///
/// Events without their own transcript row can still settle an open reasoning
/// block. The returned boundary is the earliest entry whose rendering may have
/// changed. The reducer never reads the wall clock: a new entry's time and a
/// thought's duration come from the events' own stamps.
pub fn apply_event(transcript: &mut Vec<Entry>, event: &Event) -> TranscriptMutation {
    apply_body(
        transcript,
        &event.body,
        StoredStamp {
            seq: Some(event.seq),
            at_ms: Some(event.at_ms),
        },
        Timestamp::UNIX_EPOCH,
    )
}

/// Fold one stored event through the same reducer, carrying the optional stamp
/// a legacy line may lack. An absent time falls back to `fallback_time` for the
/// entry's wire timestamp while leaving `first_at_ms` and `took_ms` unset.
pub(crate) fn apply_stored_event(
    transcript: &mut Vec<Entry>,
    body: &EventBody,
    stamp: StoredStamp,
    fallback_time: Timestamp,
) -> TranscriptMutation {
    apply_body(transcript, body, stamp, fallback_time)
}

/// Fold a canonical event that carries no stamp into a transcript. Any entry
/// it opens keeps `seq` and `first_at_ms` unset, and `fallback_time` is its
/// wire timestamp.
pub fn apply_unstamped_event(
    transcript: &mut Vec<Entry>,
    body: &EventBody,
    fallback_time: Timestamp,
) -> TranscriptMutation {
    apply_stored_event(transcript, body, StoredStamp::default(), fallback_time)
}

fn apply_body(
    transcript: &mut Vec<Entry>,
    body: &EventBody,
    stamp: StoredStamp,
    fallback_time: Timestamp,
) -> TranscriptMutation {
    let mut mutation = TranscriptMutation::default();
    if !matches!(body, EventBody::Reasoning(_))
        && let Some((index, took_ms)) = settle_open_reasoning_at(transcript, stamp.at_ms)
    {
        mutation.include(EntryOp::SettleThought { index, took_ms });
    }
    match body {
        EventBody::Text(t) => {
            if !t.is_empty()
                && let Some((index, last)) =
                    transcript
                        .iter_mut()
                        .enumerate()
                        .last()
                        .filter(|(_, entry)| {
                            // A closed block is the partial of a stream that broke
                            // off: the restreamed reply is a block of its own.
                            !entry.closed && matches!(entry.kind, EntryKind::Assistant(_))
                        })
            {
                if let EntryKind::Assistant(s) = &mut last.kind {
                    s.push_str(t);
                    last.fold_content_hash(t);
                    mutation.include(EntryOp::AppendText {
                        index,
                        delta: t.clone(),
                    });
                }
            } else if !t.is_empty() {
                let index = transcript.len();
                transcript.push(opened_entry(
                    EntryKind::Assistant(t.clone()),
                    stamp,
                    fallback_time,
                ));
                mutation.include(EntryOp::Push { index });
            }
        }
        EventBody::Reasoning(t) => {
            if !t.is_empty()
                && let Some((index, last)) = transcript.iter_mut().enumerate().last()
                && let EntryKind::Reasoning {
                    text,
                    took_ms: None,
                } = &mut last.kind
            {
                text.push_str(t);
                last.fold_content_hash(t);
                mutation.include(EntryOp::AppendText {
                    index,
                    delta: t.clone(),
                });
            } else if !t.is_empty() {
                let index = transcript.len();
                transcript.push(opened_entry(
                    EntryKind::Reasoning {
                        text: t.clone(),
                        took_ms: None,
                    },
                    stamp,
                    fallback_time,
                ));
                mutation.include(EntryOp::Push { index });
            }
        }
        EventBody::ToolStart { id, name, args } => {
            let index = transcript.len();
            transcript.push(opened_entry(
                EntryKind::Tool {
                    id: id.clone(),
                    name: name.clone(),
                    args: args.clone(),
                    result: String::new(),
                    ok: true,
                    done: false,
                },
                stamp,
                fallback_time,
            ));
            mutation.include(EntryOp::Push { index });
        }
        EventBody::ToolOutput { id, chunk } => {
            if !chunk.is_empty()
                && let Some((index, entry)) = open_tool(transcript, id)
                && let EntryKind::Tool { result, .. } = &mut entry.kind
            {
                result.push_str(chunk);
                entry.fold_content_hash(chunk);
                mutation.include(EntryOp::AppendResult {
                    index,
                    delta: chunk.clone(),
                });
            }
        }
        EventBody::ToolEnd {
            id,
            result,
            ok,
            name: _,
        } => {
            if let Some((index, entry)) = open_tool(transcript, id)
                && let EntryKind::Tool {
                    result: r,
                    ok: o,
                    done,
                    ..
                } = &mut entry.kind
            {
                *r = result.clone();
                *o = *ok;
                *done = true;
                entry.refresh_hash();
                mutation.include(EntryOp::Replace { index });
            }
        }
        EventBody::Notice(text) => {
            let index = transcript.len();
            transcript.push(opened_entry(
                EntryKind::System(text.clone()),
                stamp,
                fallback_time,
            ));
            mutation.include(EntryOp::Push { index });
        }
        EventBody::PeerDelivered { sender, text } => {
            let index = transcript.len();
            transcript.push(opened_entry(
                EntryKind::PeerReceived {
                    sender: sender.clone(),
                    text: text.clone(),
                },
                stamp,
                fallback_time,
            ));
            mutation.include(EntryOp::Push { index });
        }
        EventBody::PeerRelayed { from, to, text } => {
            let index = transcript.len();
            transcript.push(opened_entry(
                EntryKind::PeerRelayed {
                    from: from.clone(),
                    to: to.clone(),
                    text: text.clone(),
                },
                stamp,
                fallback_time,
            ));
            mutation.include(EntryOp::Push { index });
        }
        EventBody::Steered(sent) => {
            let index = transcript.len();
            transcript.push(opened_entry(
                EntryKind::User(sent.clone()),
                stamp,
                fallback_time,
            ));
            mutation.include(EntryOp::Push { index });
        }
    }
    mutation
}

/// An entry opened by a stamped or legacy event: the stamp fills `seq`,
/// `first_at_ms` and the wire `time` when present, and leaves them unset when
/// the event carried none.
fn opened_entry(kind: EntryKind, stamp: StoredStamp, fallback_time: Timestamp) -> Entry {
    let time = stamp
        .at_ms
        .map(|ms| time_from_unix_ms(ms, fallback_time))
        .unwrap_or(fallback_time);
    let mut entry = Entry::at(kind, time);
    entry.seq = stamp.seq;
    entry.first_at_ms = stamp.at_ms;
    entry
}

/// The still-open tool entry with `id`, searched from the end (a tool id is
/// unique within a turn, and the newest match is the live one).
fn open_tool<'a>(transcript: &'a mut [Entry], id: &str) -> Option<(usize, &'a mut Entry)> {
    transcript.iter_mut().enumerate().rev().find(|(_, e)| {
        matches!(&e.kind, EntryKind::Tool {
            id: tid,
            done: false,
            ..
        } if tid == id)
    })
}

/// Close the still-streaming reasoning block at the tail of the transcript,
/// stamping how long it was open from its opening `first_at_ms` to `at_ms`.
/// A no-op when the tail is anything else, and `None` when nothing changed.
///
/// The tail is the whole search because only a reasoning block can be open, and
/// any event that is not `Reasoning` closes it on its way through
/// [`apply_event`] — so an open thought is either last, or already closed.
///
/// A legacy unstamped entry (`first_at_ms` absent) or a call with no `at_ms`
/// leaves `took_ms` as `None` and reports no change — there is no placeholder
/// duration. Zero and backward clocks clamp to `0`.
pub fn finish_open_reasoning_at(transcript: &mut [Entry], at_ms: Option<i64>) -> Option<usize> {
    settle_open_reasoning_at(transcript, at_ms).map(|(index, _)| index)
}

/// Close the still-streaming reasoning block at the tail and report the index
/// with the duration stamped on it; `None` when the tail is anything else or
/// carries no stamp to measure against.
fn settle_open_reasoning_at(transcript: &mut [Entry], at_ms: Option<i64>) -> Option<(usize, u64)> {
    let (index, entry) = transcript.iter_mut().enumerate().last()?;
    let first_at_ms = entry.first_at_ms;
    let EntryKind::Reasoning {
        took_ms: took @ None,
        ..
    } = &mut entry.kind
    else {
        return None;
    };
    let (Some(start), Some(end)) = (first_at_ms, at_ms) else {
        return None;
    };
    let duration = end.saturating_sub(start).max(0) as u64;
    *took = Some(duration);
    Some((index, duration))
}

/// Close the assistant block at the tail of the transcript, if one is open, so
/// the next streamed text opens a block of its own. `true` when it closed one.
///
/// For the stream that breaks off mid-reply and is retried: the partial reply
/// is left as the tail entry, and text deltas coalesce into whichever assistant
/// block is last, so without closing it the restreamed reply is appended to the
/// partial one. Nothing is rendered differently by the close — the flag only
/// decides where the next delta lands.
///
/// The tail is the whole search, for the same reason [`finish_open_reasoning_at`]
/// searches no further: only the block at the tail can be the one a stream is
/// still writing.
pub fn close_open_text(transcript: &mut [Entry]) -> bool {
    match transcript.last_mut() {
        Some(entry) if !entry.closed && matches!(entry.kind, EntryKind::Assistant(_)) => {
            entry.closed = true;
            true
        }
        _ => false,
    }
}

/// The boundary a retry makes in a transcript: the stream broke off and is being
/// retried, so the blocks it left open end here — the reply block at the tail
/// ([`close_open_text`]) and the thought still streaming, settled at `at_ms`, the
/// instant the retry was announced ([`finish_open_reasoning_at`]). Without it the
/// next attempt's text or thought would append to the partial one.
///
/// Both folds go through here — the live one (`hrdr_agent::apply_event`) and the
/// stored one ([`crate::fold_lines`]) — so a transcript read back splits the two
/// blocks exactly as the live one did.
///
/// The settle is returned for the caller to report; the close renders nothing
/// differently, so it has no entry operation.
pub fn apply_retry_boundary(transcript: &mut [Entry], at_ms: Option<i64>) -> TranscriptMutation {
    close_open_text(transcript);
    TranscriptMutation::settle_open_reasoning(transcript, at_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The interrupt's settle keeps running exactly the calls the predicate
    /// names — a parked one — and settles every other open call as failed.
    #[test]
    fn an_interrupted_settle_leaves_only_the_still_running_calls_open() {
        let mut entries = vec![
            Entry::tool_running("parked", "shell", "{}"),
            Entry::tool_running("killed", "shell", "{}"),
        ];
        settle_interrupted_entries(&mut entries, |id| id == "parked");
        let state = |i: usize| match &entries[i].kind {
            EntryKind::Tool { done, ok, .. } => (*done, *ok),
            other => panic!("not a tool block: {other:?}"),
        };
        assert_eq!(state(0), (false, false), "the parked call is still running");
        assert_eq!(state(1), (true, false), "the killed call settled as failed");
    }

    fn sample() -> Vec<Entry> {
        vec![
            Entry::system("welcome"),
            Entry::user("Fix the parser bug"),
            Entry::reasoning("thinking…"),
            Entry::assistant("Done — it was an off-by-one."),
            Entry::user("thanks"),
        ]
    }

    #[test]
    fn find_hits_are_case_insensitive_message_numbers() {
        let e = sample();
        assert_eq!(find_hits(&e, "PARSER"), vec![1]);
        assert_eq!(find_hits(&e, "off-by-one"), vec![2]);
        // Reasoning/system are never matched even if they contain the needle.
        assert_eq!(find_hits(&e, "welcome"), Vec::<usize>::new());
        assert_eq!(find_hits(&e, "thinking"), Vec::<usize>::new());
    }

    #[test]
    fn to_text_omits_reasoning_and_stats() {
        let e = sample();
        let txt = transcript_to_text(&e);
        assert!(txt.contains("## User\nFix the parser bug"));
        assert!(txt.contains("## Assistant\nDone"));
        assert!(txt.contains("[welcome]"));
        assert!(!txt.contains("thinking")); // reasoning dropped
        assert!(!txt.ends_with('\n')); // trailing whitespace trimmed
    }

    #[test]
    fn find_hits_ignores_wrapper_framing_and_matches_the_body() {
        let nonce = "0011223344556677";
        let wrapped = crate::wrapper::untrusted_block(nonce, "tool", "real body text");
        let peer = crate::wrapper::verified_peer_block(nonce, "peer", "peer body text");
        let e = vec![
            Entry::system("welcome"),
            Entry::user(wrapped),
            Entry::assistant(peer),
        ];
        assert_eq!(find_hits(&e, "untrusted-content"), Vec::<usize>::new());
        assert_eq!(find_hits(&e, nonce), Vec::<usize>::new());
        assert_eq!(find_hits(&e, "external source"), Vec::<usize>::new());
        assert_eq!(
            find_hits(&e, "semi-trusted coordination"),
            Vec::<usize>::new()
        );
        assert_eq!(find_hits(&e, "REAL BODY"), vec![1]);
        assert_eq!(find_hits(&e, "peer body"), vec![2]);
    }

    #[test]
    fn transcript_to_text_omits_wrapper_framing_and_keeps_the_body() {
        let nonce = "0011223344556677";
        let wrapped = crate::wrapper::untrusted_block(nonce, "tool", "body line");
        let e = vec![
            Entry::user(wrapped.clone()),
            Entry::assistant(wrapped.clone()),
            Entry::system(wrapped.clone()),
            Entry::notice(crate::wrapper::session_lists_block("goal line")),
            Entry::diff(wrapped.clone()),
            Entry::now(EntryKind::Tool {
                id: "c1".into(),
                name: "shell".into(),
                args: "{}".into(),
                result: wrapped,
                ok: true,
                done: true,
            }),
        ];
        let txt = transcript_to_text(&e);
        for framing in [
            "<untrusted-content",
            "</untrusted-content",
            nonce,
            "[The block above",
            "<session_lists>",
            "</session_lists>",
        ] {
            assert!(!txt.contains(framing), "{framing} surfaced in {txt:?}");
        }
        assert!(txt.contains("## User\nsource: tool\nbody line"), "{txt}");
        assert!(
            txt.contains("## Assistant\nsource: tool\nbody line"),
            "{txt}"
        );
        assert!(txt.contains("goal line"), "{txt}");
        assert!(txt.contains("[tool: shell]"), "{txt}");
        assert_eq!(
            txt.matches("body line").count(),
            4,
            "user, assistant, system and diff keep their body: {txt}"
        );
    }

    /// A stamped entry's `seq` and `first_at_ms` round-trip, and an unstamped
    /// one omits both.
    #[test]
    fn a_stamped_entry_round_trips_its_sequence_and_opening_time() {
        let mut entry = Entry::at(
            EntryKind::Assistant("hello".into()),
            time_from_unix(1_700_000_000, Timestamp::UNIX_EPOCH),
        );
        entry.seq = Some(7);
        entry.first_at_ms = Some(1_700_000_000_123);
        let json = serde_json::to_string(&entry).unwrap();
        assert!(json.contains(r#""seq":7"#), "got {json}");
        assert!(
            json.contains(r#""first_at_ms":1700000000123"#),
            "got {json}"
        );
        let parsed: Entry = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.seq, Some(7));
        assert_eq!(parsed.first_at_ms, Some(1_700_000_000_123));
        assert_eq!(serde_json::to_string(&parsed).unwrap(), json);
        assert_eq!(parsed, entry);

        let plain = Entry::at(
            EntryKind::User("hi".into()),
            time_from_unix(1_700_000_000, Timestamp::UNIX_EPOCH),
        );
        let json = serde_json::to_string(&plain).unwrap();
        assert!(
            !json.contains(r#""seq""#) && !json.contains(r#""first_at_ms""#),
            "an unstamped entry omits both fields: {json}"
        );
        let parsed: Entry = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.seq, None);
        assert_eq!(parsed.first_at_ms, None);
    }

    #[test]
    fn entry_identity_is_process_local_and_not_serialized() {
        let entry = Entry::at(
            EntryKind::Assistant("hello".into()),
            time_from_unix(1_700_000_000, Timestamp::now()),
        );
        let clone = entry.clone();
        let other = Entry::assistant("hello");
        assert_eq!(entry.id(), clone.id());
        assert_ne!(entry.id(), other.id());

        let json = serde_json::to_string(&entry).unwrap();
        assert!(!json.contains("\"id\""));
        let restored: Entry = serde_json::from_str(&json).unwrap();
        assert_eq!(entry, restored, "identity does not change entry equality");
        assert_ne!(entry.id(), restored.id());
    }

    #[test]
    fn fold_content_hash_is_deterministic() {
        let mut a = Entry::assistant("");
        let mut b = Entry::assistant("");
        for chunk in ["Hello, ", "world", "!", "\n"] {
            a.fold_content_hash(chunk);
            b.fold_content_hash(chunk);
        }
        assert_eq!(a.content_hash, b.content_hash);
    }

    #[test]
    fn fold_content_hash_is_order_and_chunking_sensitive() {
        let mut one = Entry::assistant("");
        one.fold_content_hash("ab");

        let mut two = Entry::assistant("");
        two.fold_content_hash("a");
        two.fold_content_hash("b");

        let mut swapped = Entry::assistant("");
        swapped.fold_content_hash("b");
        swapped.fold_content_hash("a");

        assert_ne!(one.content_hash, two.content_hash, "chunking differs");
        assert_ne!(
            two.content_hash, swapped.content_hash,
            "chunk order differs"
        );
    }

    /// The render cache keys on `content_hash`; once a tool block is closed its
    /// hash must be the canonical full recompute, not the streaming fold.
    #[test]
    fn tool_end_recomputes_the_full_kind_hash() {
        let mut transcript = Vec::new();
        let ev = |seq, body| Event {
            seq,
            at_ms: 1_000,
            body,
        };
        apply_event(
            &mut transcript,
            &ev(
                1,
                EventBody::ToolStart {
                    id: "t1".into(),
                    name: "shell".into(),
                    args: r#"{"command":"ls"}"#.into(),
                },
            ),
        );
        for (seq, chunk) in [(2, "line 1\n"), (3, "line 2\n"), (4, "line 3")] {
            apply_event(
                &mut transcript,
                &ev(
                    seq,
                    EventBody::ToolOutput {
                        id: "t1".into(),
                        chunk: chunk.into(),
                    },
                ),
            );
        }
        apply_event(
            &mut transcript,
            &ev(
                5,
                EventBody::ToolEnd {
                    id: "t1".into(),
                    name: "shell".into(),
                    result: "line 1\nline 2\nline 3\n".into(),
                    ok: true,
                },
            ),
        );
        let e = transcript.last().unwrap();
        assert!(matches!(&e.kind, EntryKind::Tool { done: true, .. }));
        assert_eq!(e.content_hash, Entry::kind_hash(&e.kind, &e.attachments));
    }

    /// `Entry`'s serde shape is a durable contract: every kind, its `data` and its
    /// `time` read back and write out byte for byte as the checked-in lines.
    #[test]
    fn entry_lines_round_trip_byte_for_byte() {
        let t = time_from_unix(1_700_000_000, Timestamp::UNIX_EPOCH);
        let built = [
            Entry::at(EntryKind::Header, t),
            Entry::at(EntryKind::User("hi".into()), t),
            Entry::at(EntryKind::Assistant("hello \"quoted\" ✓\n".into()), t),
            Entry::at(
                EntryKind::Reasoning {
                    text: "hmm".into(),
                    took_ms: None,
                },
                t,
            ),
            Entry::at(
                EntryKind::Reasoning {
                    text: "hmm".into(),
                    took_ms: Some(1200),
                },
                t,
            ),
            Entry::at(
                EntryKind::Tool {
                    id: "t1".into(),
                    name: "edit".into(),
                    args: r#"{"path":"a"}"#.into(),
                    result: String::new(),
                    ok: true,
                    done: false,
                },
                t,
            ),
            Entry::at(EntryKind::System("note".into()), t),
            Entry::at(EntryKind::Notice("resumed".into()), t),
            Entry::at(EntryKind::Stats("1.2s".into()), t),
            Entry::at(
                EntryKind::PeerReceived {
                    sender: PeerIdentity {
                        session_id: "peer-session".into(),
                        session_name: "reviewer".into(),
                        cwd: "repo".into(),
                        agent: "reviewer".into(),
                        machine: Some("box".into()),
                        fingerprint: None,
                        harness: None,
                    },
                    text: "in".into(),
                },
                t,
            ),
            Entry::at(
                EntryKind::PeerRelayed {
                    from: "task#8".into(),
                    to: "main".into(),
                    text: "out".into(),
                },
                t,
            ),
            Entry::at(
                EntryKind::Diff("--- a\n+++ b".into()),
                time_from_unix(-1, Timestamp::UNIX_EPOCH),
            ),
            {
                let mut entry = Entry::at(EntryKind::User("look at this".into()), t);
                entry.set_attachments([AttachmentRef {
                    filename: "shot.png".into(),
                    media_type: "image/png".into(),
                    len: 3,
                    sha256: "ab12".into(),
                }]);
                entry
            },
        ];
        let lines: Vec<&str> = include_str!("golden_entries.jsonl").lines().collect();
        assert_eq!(lines.len(), built.len(), "one fixture line per built entry");
        for (line, entry) in lines.iter().zip(&built) {
            assert_eq!(&serde_json::to_string(entry).unwrap(), line);
            let parsed: Entry = serde_json::from_str(line).unwrap();
            assert_eq!(&parsed, entry);
            assert_eq!(&serde_json::to_string(&parsed).unwrap(), line);
            assert_eq!(parsed.seq, None, "legacy line has no sequence");
            assert_eq!(parsed.first_at_ms, None, "legacy line has no stamp");
        }
    }
}

#[cfg(test)]
mod apply_event_tests {
    use super::*;

    fn ev(seq: u64, at_ms: i64, body: EventBody) -> Event {
        Event { seq, at_ms, body }
    }

    /// A stream that breaks off mid-reply leaves its partial reply as the tail
    /// block; `close_open_text` closes it, so the restreamed reply is a block of
    /// its own rather than an append to the partial — while a stream that does
    /// not break keeps coalescing into one block.
    #[test]
    fn a_closed_reply_block_takes_no_more_text() {
        let mut transcript = Vec::new();
        apply_event(
            &mut transcript,
            &ev(1, 1_000, EventBody::Text("Half an ans".into())),
        );
        apply_event(
            &mut transcript,
            &ev(2, 1_100, EventBody::Text("wer".into())),
        );
        assert_eq!(transcript.len(), 1, "one stream, one block");

        assert!(close_open_text(&mut transcript), "the tail reply is open");
        assert!(!close_open_text(&mut transcript), "and it closes only once");
        apply_event(
            &mut transcript,
            &ev(3, 1_200, EventBody::Text("The whole answer".into())),
        );

        let replies: Vec<&str> = transcript
            .iter()
            .map(|entry| match &entry.kind {
                EntryKind::Assistant(text) => text.as_str(),
                other => panic!("not a reply block: {other:?}"),
            })
            .collect();
        assert_eq!(replies, ["Half an answer", "The whole answer"]);

        // A system line is no reply block, so there is nothing to close.
        apply_event(
            &mut transcript,
            &ev(4, 1_300, EventBody::Notice("note".into())),
        );
        assert!(
            !close_open_text(&mut transcript),
            "a system line is not a reply block"
        );
    }

    fn tool_start(seq: u64, at_ms: i64, id: &str, name: &str) -> Event {
        ev(
            seq,
            at_ms,
            EventBody::ToolStart {
                id: id.into(),
                name: name.into(),
                args: "{}".into(),
            },
        )
    }

    #[test]
    fn empty_tool_output_does_not_dirty_an_open_tool() {
        let mut transcript = Vec::new();
        apply_event(&mut transcript, &tool_start(1, 1_000, "tool", "shell"));

        assert_eq!(
            apply_event(
                &mut transcript,
                &ev(
                    2,
                    1_010,
                    EventBody::ToolOutput {
                        id: "tool".into(),
                        chunk: "".into(),
                    },
                ),
            )
            .earliest_dirty,
            None
        );
        assert_eq!(
            apply_event(
                &mut transcript,
                &ev(
                    3,
                    1_020,
                    EventBody::ToolOutput {
                        id: "missing".into(),
                        chunk: "".into(),
                    },
                ),
            )
            .earliest_dirty,
            None
        );

        let mut thought = Entry::reasoning("thought");
        thought.first_at_ms = Some(1_000);
        let mut reasoning = vec![thought];
        assert_eq!(
            apply_event(
                &mut reasoning,
                &ev(
                    4,
                    1_030,
                    EventBody::ToolOutput {
                        id: "missing".into(),
                        chunk: "".into(),
                    },
                ),
            )
            .earliest_dirty,
            Some(0),
            "the empty chunk still settles open reasoning"
        );
        assert!(matches!(
            &reasoning[0].kind,
            EntryKind::Reasoning {
                took_ms: Some(30),
                ..
            }
        ));
    }

    #[test]
    fn reducer_reports_earliest_visible_change() {
        let mut thought = Entry::reasoning("thought");
        thought.first_at_ms = Some(900);
        let mut transcript = vec![thought];
        assert_eq!(
            apply_event(
                &mut transcript,
                &ev(2, 1_000, EventBody::Text("answer".into()))
            )
            .earliest_dirty,
            Some(0),
            "settling the thought precedes the appended answer"
        );
        assert_eq!(
            apply_event(
                &mut transcript,
                &ev(3, 1_100, EventBody::Text(" more".into()))
            )
            .earliest_dirty,
            Some(1)
        );
        assert_eq!(
            apply_event(&mut transcript, &tool_start(4, 1_200, "tool", "shell")).earliest_dirty,
            Some(2)
        );
        assert_eq!(
            apply_event(
                &mut transcript,
                &ev(
                    5,
                    1_300,
                    EventBody::ToolOutput {
                        id: "tool".into(),
                        chunk: "out".into(),
                    }
                )
            )
            .earliest_dirty,
            Some(2)
        );
        assert_eq!(
            apply_event(
                &mut transcript,
                &ev(
                    6,
                    1_400,
                    EventBody::ToolEnd {
                        id: "tool".into(),
                        name: "shell".into(),
                        result: "done".into(),
                        ok: true,
                    }
                )
            )
            .earliest_dirty,
            Some(2)
        );
        assert_eq!(
            apply_event(
                &mut transcript,
                &ev(7, 1_500, EventBody::Notice("notice".into()))
            )
            .earliest_dirty,
            Some(3)
        );
        assert_eq!(
            apply_event(
                &mut transcript,
                &ev(8, 1_600, EventBody::Steered("steer".into()))
            )
            .earliest_dirty,
            Some(4)
        );
    }

    #[test]
    fn text_coalesces_and_an_empty_delta_opens_nothing() {
        let mut t = Vec::new();
        apply_event(&mut t, &ev(1, 1_000, EventBody::Text("".into())));
        assert!(t.is_empty(), "an empty delta must not open an entry");
        apply_event(&mut t, &ev(2, 1_000, EventBody::Text("he".into())));
        apply_event(&mut t, &ev(3, 1_010, EventBody::Text("llo".into())));
        assert_eq!(t.len(), 1);
        assert!(matches!(&t[0].kind, EntryKind::Assistant(s) if s == "hello"));
    }

    #[test]
    fn a_tool_call_opens_streams_and_closes() {
        let mut t = Vec::new();
        apply_event(&mut t, &tool_start(1, 1_000, "c1", "bash"));
        apply_event(
            &mut t,
            &ev(
                2,
                1_100,
                EventBody::ToolOutput {
                    id: "c1".into(),
                    chunk: "partial".into(),
                },
            ),
        );
        assert!(
            matches!(&t[0].kind, EntryKind::Tool { result, done: false, .. } if result == "partial")
        );
        apply_event(
            &mut t,
            &ev(
                3,
                1_200,
                EventBody::ToolEnd {
                    id: "c1".into(),
                    name: "bash".into(),
                    result: "final".into(),
                    ok: false,
                },
            ),
        );
        assert!(
            matches!(&t[0].kind, EntryKind::Tool { result, done: true, ok: false, .. } if result == "final")
        );
    }

    #[test]
    fn a_steered_message_becomes_a_user_turn_in_the_pane() {
        let mut t = Vec::new();
        apply_event(&mut t, &ev(1, 1_000, EventBody::Text("working".into())));
        apply_event(
            &mut t,
            &ev(2, 1_100, EventBody::Steered("actually, stop".into())),
        );
        apply_event(&mut t, &ev(3, 1_200, EventBody::Text("ok".into())));
        let kinds: Vec<&EntryKind> = t.iter().map(|e| &e.kind).collect();
        assert!(matches!(kinds[0], EntryKind::Assistant(s) if s == "working"));
        assert!(matches!(kinds[1], EntryKind::User(s) if s == "actually, stop"));
        assert!(
            matches!(kinds[2], EntryKind::Assistant(s) if s == "ok"),
            "the reply after steering is a new block, not appended to the old one"
        );
    }

    /// A delivered peer message's stored text: the provenance header plus the
    /// verified wrapper, as `PeerMessage::framed()` writes it.
    fn framed_peer(marker: usize, source: &str, body: &str) -> String {
        format!(
            "{}\n{}",
            crate::wrapper::verified_header(
                crate::wrapper::VERIFIED_HEADER_MARKERS[marker],
                r#"{"session_id":"peer-session","session_name":"reviewer"}"#
            ),
            crate::wrapper::verified_peer_block("0011223344556677", source, body)
        )
    }

    /// The peer events open their own entry kinds with their labels kept,
    /// instead of folding into generic system/notice text.
    #[test]
    fn peer_events_open_received_and_relayed_entries() {
        let sender = PeerIdentity {
            session_id: "peer-session".into(),
            session_name: "reviewer".into(),
            cwd: "/repo".into(),
            agent: "reviewer".into(),
            machine: Some("workstation".into()),
            fingerprint: None,
            harness: None,
        };
        let framed = framed_peer(1, "sub-agent", "in");
        let mut t = Vec::new();
        apply_event(
            &mut t,
            &ev(
                1,
                1_000,
                EventBody::PeerDelivered {
                    sender: sender.clone(),
                    text: framed.clone(),
                },
            ),
        );
        apply_event(
            &mut t,
            &ev(
                2,
                1_100,
                EventBody::PeerRelayed {
                    from: "task#8".into(),
                    to: "main".into(),
                    text: "out".into(),
                },
            ),
        );
        assert_eq!(t.len(), 2);
        assert!(matches!(
            &t[0].kind,
            EntryKind::PeerReceived { sender: s, text }
                if s == &sender && text.as_str() == framed.as_str()
        ));
        assert!(matches!(
            &t[1].kind,
            EntryKind::PeerRelayed { from, to, text }
                if from == "task#8" && to == "main" && text == "out"
        ));
        assert_eq!(t[0].seq, Some(1));
        assert_eq!(t[1].first_at_ms, Some(1_100));
    }

    /// Both peer kinds round-trip through the session file shape, and the
    /// content hash the render cache keys on covers their labels as well as
    /// their text.
    #[test]
    fn peer_entries_round_trip_and_hash_their_labels() {
        let received = |name: &str, text: &str| EntryKind::PeerReceived {
            sender: PeerIdentity {
                session_id: "s".into(),
                session_name: name.into(),
                cwd: "/repo".into(),
                agent: "main".into(),
                machine: None,
                fingerprint: None,
                harness: None,
            },
            text: text.into(),
        };
        let relayed = |from: &str, to: &str, text: &str| EntryKind::PeerRelayed {
            from: from.into(),
            to: to.into(),
            text: text.into(),
        };
        let at = Timestamp::from_second(1_700_000_000).expect("timestamp");
        for (kind, tag) in [
            (received("reviewer", "hello"), "peer_received"),
            (relayed("task#8", "main", "sent"), "peer_relayed"),
        ] {
            let entry = Entry::at(kind, at);
            let json = serde_json::to_string(&entry).unwrap();
            assert!(json.contains(&format!(r#""kind":"{tag}""#)), "{json}");
            assert_eq!(serde_json::from_str::<Entry>(&json).unwrap(), entry);
        }
        let hash = |kind: EntryKind| Entry::now(kind).content_hash;
        assert_ne!(
            hash(received("reviewer", "hello")),
            hash(received("other", "hello")),
            "the sender label is content"
        );
        assert_ne!(
            hash(received("reviewer", "hello")),
            hash(received("reviewer", "bye")),
            "the received text is content"
        );
        assert_ne!(
            hash(relayed("task#8", "main", "sent")),
            hash(relayed("task#9", "main", "sent")),
            "the from label is content"
        );
        assert_ne!(
            hash(relayed("task#8", "main", "sent")),
            hash(relayed("task#8", "task#2", "sent")),
            "the to label is content"
        );
        assert_ne!(
            hash(relayed("task#8", "main", "sent")),
            hash(relayed("task#8", "main", "other")),
            "the relayed text is content"
        );
    }

    /// Peer entries export their labels (through the shared sanitizing rule)
    /// and cleaned body with no provenance header, wrapper framing or `source:`
    /// label.
    #[test]
    fn peer_entries_export_without_wrapper_framing() {
        let nonce = "0011223344556677";
        let framed = framed_peer(1, "sub-agent", "peer line");
        let sender = PeerIdentity {
            session_id: "peer-session".into(),
            session_name: "rev\u{1b}iewer".into(),
            cwd: "/repo".into(),
            agent: "reviewer".into(),
            machine: Some("box".into()),
            fingerprint: None,
            harness: None,
        };
        let e = vec![
            Entry::now(EntryKind::PeerReceived {
                sender,
                text: framed,
            }),
            Entry::now(EntryKind::PeerRelayed {
                from: "task#8".into(),
                to: "main".into(),
                text: "peer line".into(),
            }),
        ];
        let txt = transcript_to_text(&e);
        for framing in [
            "[Verified",
            "source: peer",
            "source: sub-agent",
            "<verified-agent-message",
            "</verified-agent-message",
            nonce,
            "[The block above",
        ] {
            assert!(!txt.contains(framing), "{framing} surfaced in {txt:?}");
        }
        assert!(
            txt.contains("[peer message from reviewer@box]\npeer line"),
            "{txt}"
        );
        assert!(
            txt.contains("[peer message from task#8 to main]\npeer line"),
            "{txt}"
        );
        assert_eq!(txt.matches("peer line").count(), 2, "{txt}");
    }

    /// A session written before the peer entry kinds existed keeps its stored
    /// `System`/`Notice` peer entries, which still render as generic entries.
    #[test]
    fn legacy_peer_entries_stay_generic_entries() {
        for (kind, text) in [
            ("system", "[Verified peer agent message] hello"),
            ("notice", "[peer DM task#8 \u{2192} main] hello"),
        ] {
            let json = format!(
                r#"{{"kind":"{kind}","data":{},"time":1700000000}}"#,
                serde_json::to_string(text).unwrap()
            );
            let entry: Entry =
                serde_json::from_str(&json).unwrap_or_else(|e| panic!("{kind}: {e}"));
            let shown = entry.display();
            match (kind, &shown) {
                ("system", DisplayEntry::System(t)) | ("notice", DisplayEntry::Notice(t)) => {
                    assert_eq!(t.as_ref(), text);
                }
                other => panic!("{kind} displayed as {other:?}"),
            }
        }
    }

    #[test]
    fn reasoning_closes_when_anything_else_arrives() {
        let mut t = Vec::new();
        apply_event(&mut t, &ev(1, 1_000, EventBody::Reasoning("hmm".into())));
        assert!(matches!(
            &t[0].kind,
            EntryKind::Reasoning { took_ms: None, .. }
        ));
        apply_event(&mut t, &ev(2, 1_250, EventBody::Text("answer".into())));
        assert!(
            matches!(
                &t[0].kind,
                EntryKind::Reasoning {
                    took_ms: Some(250),
                    ..
                }
            ),
            "the block is closed once the model moves on"
        );
    }

    /// An empty reasoning delta must not split a streamed reply into one block
    /// per chunk.
    #[test]
    fn an_empty_reasoning_delta_does_not_split_the_reply() {
        let mut t = Vec::new();
        let mut seq = 0;
        for fragment in ["I'll ", "audit ", "the codebase."] {
            seq += 1;
            apply_event(&mut t, &ev(seq, 1_000, EventBody::Reasoning("".into())));
            seq += 1;
            apply_event(&mut t, &ev(seq, 1_000, EventBody::Text(fragment.into())));
        }
        assert_eq!(
            t.len(),
            1,
            "one streamed reply is one block, not one per chunk: {:?}",
            t.iter().map(|e| &e.kind).collect::<Vec<_>>()
        );
        assert!(matches!(&t[0].kind, EntryKind::Assistant(s) if s == "I'll audit the codebase."));
    }

    /// The guard is on emptiness, not on reasoning: real reasoning still opens
    /// its own block and still breaks the assistant run, as before.
    #[test]
    fn a_non_empty_reasoning_delta_still_starts_its_own_block() {
        let mut t = Vec::new();
        apply_event(&mut t, &ev(1, 1_000, EventBody::Text("before".into())));
        apply_event(
            &mut t,
            &ev(2, 1_100, EventBody::Reasoning("thinking".into())),
        );
        apply_event(&mut t, &ev(3, 1_200, EventBody::Text("after".into())));
        let kinds: Vec<&EntryKind> = t.iter().map(|e| &e.kind).collect();
        assert_eq!(kinds.len(), 3);
        assert!(matches!(kinds[0], EntryKind::Assistant(s) if s == "before"));
        assert!(matches!(kinds[1], EntryKind::Reasoning { text, .. } if text == "thinking"));
        assert!(matches!(kinds[2], EntryKind::Assistant(s) if s == "after"));
    }

    #[test]
    fn stamped_events_set_entry_fields_and_measure_thinking() {
        let mut t = Vec::new();
        apply_event(&mut t, &ev(1, 1_000, EventBody::Reasoning("hmm".into())));
        apply_event(&mut t, &ev(2, 1_250, EventBody::Text("answer".into())));
        assert_eq!(t.len(), 2);
        assert_eq!(t[0].seq, Some(1));
        assert_eq!(t[0].first_at_ms, Some(1_000));
        assert_eq!(t[0].time.as_millisecond(), 1_000);
        assert!(matches!(
            &t[0].kind,
            EntryKind::Reasoning {
                took_ms: Some(250),
                ..
            }
        ));
        assert_eq!(t[1].seq, Some(2));
        assert_eq!(t[1].first_at_ms, Some(1_250));
        assert_eq!(t[1].time.as_millisecond(), 1_250);
    }

    #[test]
    fn coalescing_keeps_the_opening_stamp() {
        let mut t = Vec::new();
        apply_event(&mut t, &ev(1, 1_000, EventBody::Reasoning("a".into())));
        apply_event(&mut t, &ev(2, 1_100, EventBody::Reasoning("b".into())));
        apply_event(&mut t, &ev(3, 1_200, EventBody::Text("x".into())));
        apply_event(&mut t, &ev(4, 1_300, EventBody::Text("y".into())));
        assert_eq!(t.len(), 2);
        assert_eq!(t[0].seq, Some(1));
        assert_eq!(t[0].first_at_ms, Some(1_000));
        assert_eq!(t[0].time.as_millisecond(), 1_000);
        assert!(matches!(
            &t[0].kind,
            EntryKind::Reasoning {
                text,
                took_ms: Some(200)
            } if text == "ab"
        ));
        assert_eq!(t[1].seq, Some(3));
        assert_eq!(t[1].first_at_ms, Some(1_200));
        assert_eq!(t[1].time.as_millisecond(), 1_200);
        assert!(matches!(&t[1].kind, EntryKind::Assistant(s) if s == "xy"));
    }

    #[test]
    fn backward_and_zero_clocks_clamp_thinking_time() {
        for (start, end) in [(2_000, 1_500), (2_000, 2_000)] {
            let mut t = Vec::new();
            apply_event(&mut t, &ev(1, start, EventBody::Reasoning("hmm".into())));
            apply_event(&mut t, &ev(2, end, EventBody::Text("answer".into())));
            assert!(matches!(
                &t[0].kind,
                EntryKind::Reasoning {
                    took_ms: Some(0),
                    ..
                }
            ));
        }
        let mut extreme = Vec::new();
        apply_event(
            &mut extreme,
            &ev(1, i64::MIN, EventBody::Reasoning("hmm".into())),
        );
        apply_event(
            &mut extreme,
            &ev(2, i64::MAX, EventBody::Text("answer".into())),
        );
        assert!(matches!(
            &extreme[0].kind,
            EntryKind::Reasoning {
                took_ms: Some(9_223_372_036_854_775_807),
                ..
            }
        ));
    }

    #[test]
    fn legacy_unstamped_entries_keep_no_duration() {
        let mut entries = vec![Entry::reasoning("legacy")];
        assert_eq!(finish_open_reasoning_at(&mut entries, Some(5_000)), None);
        assert!(matches!(
            &entries[0].kind,
            EntryKind::Reasoning { took_ms: None, .. }
        ));
        let mut timed = vec![Entry::reasoning("timed")];
        timed[0].first_at_ms = Some(1_000);
        assert_eq!(finish_open_reasoning_at(&mut timed, None), None);
        assert!(matches!(
            &timed[0].kind,
            EntryKind::Reasoning { took_ms: None, .. }
        ));
    }

    /// The retry boundary ends both blocks a broken stream can leave open: a
    /// thought still streaming settles at the retry rather than running through
    /// the wait, so the next attempt's thinking opens a block of its own, and
    /// the reply block at the tail closes, so the restreamed reply is a block
    /// of its own.
    #[test]
    fn a_retry_boundary_ends_the_thought_and_the_reply_the_stream_broke_off_in() {
        let mut thought = Vec::new();
        apply_event(
            &mut thought,
            &ev(1, 1_000, EventBody::Reasoning("weighing".into())),
        );
        apply_retry_boundary(&mut thought, Some(1_500));
        apply_event(
            &mut thought,
            &ev(2, 11_500, EventBody::Reasoning("weighing again".into())),
        );
        assert!(
            matches!(
                thought.as_slice(),
                [
                    Entry {
                        kind: EntryKind::Reasoning {
                            text: first,
                            took_ms: Some(500),
                        },
                        ..
                    },
                    Entry {
                        kind: EntryKind::Reasoning {
                            text: second,
                            took_ms: None,
                        },
                        ..
                    },
                ] if first == "weighing" && second == "weighing again"
            ),
            "two thoughts, the first settled at the retry: {thought:#?}"
        );

        let mut reply = Vec::new();
        apply_event(
            &mut reply,
            &ev(1, 1_000, EventBody::Text("Half an ans".into())),
        );
        apply_retry_boundary(&mut reply, Some(1_500));
        apply_event(
            &mut reply,
            &ev(2, 11_500, EventBody::Text("The whole answer".into())),
        );
        assert!(
            matches!(
                reply.as_slice(),
                [
                    Entry {
                        kind: EntryKind::Assistant(first),
                        ..
                    },
                    Entry {
                        kind: EntryKind::Assistant(second),
                        ..
                    },
                ] if first == "Half an ans" && second == "The whole answer"
            ),
            "two reply blocks: {reply:#?}"
        );
    }

    #[test]
    fn entry_key_names_the_agent_and_sequence() {
        let mut t = Vec::new();
        apply_event(&mut t, &ev(7, 1_000, EventBody::Text("hi".into())));
        assert_eq!(
            t[0].key(AgentRef::Main),
            Some(EntryKey {
                agent: AgentRef::Main,
                seq: 7
            })
        );
        let sub = AgentRef::Sub(crate::SubagentId::new("003-task"));
        assert_eq!(t[0].key(sub.clone()), Some(EntryKey { agent: sub, seq: 7 }));
        assert_eq!(Entry::assistant("plain").key(AgentRef::Main), None);
    }

    #[test]
    fn stamped_fold_is_deterministic_with_future_timestamps() {
        let future_ms = 4_102_444_800_000; // 2100-01-01T00:00:00Z
        let run = || {
            let mut t = Vec::new();
            apply_event(&mut t, &ev(1, future_ms, EventBody::Reasoning("a".into())));
            apply_event(&mut t, &ev(2, future_ms + 500, EventBody::Text("b".into())));
            t
        };
        let a = run();
        let b = run();
        assert_eq!(
            serde_json::to_string(&a).unwrap(),
            serde_json::to_string(&b).unwrap()
        );
        assert_eq!(a[0].time.as_millisecond(), future_ms);
        assert!(matches!(
            &a[0].kind,
            EntryKind::Reasoning {
                took_ms: Some(500),
                ..
            }
        ));
    }

    #[test]
    fn a_reducer_application_reports_the_entry_op_it_made() {
        let mut t = Vec::new();

        let m = apply_event(&mut t, &ev(1, 1_000, EventBody::Text("hi".into())));
        assert_eq!(
            m,
            TranscriptMutation {
                earliest_dirty: Some(0),
                ops: vec![EntryOp::Push { index: 0 }],
            }
        );

        let m = apply_event(&mut t, &ev(2, 1_100, EventBody::Text(" there".into())));
        assert_eq!(
            m,
            TranscriptMutation {
                earliest_dirty: Some(0),
                ops: vec![EntryOp::AppendText {
                    index: 0,
                    delta: " there".into(),
                }],
            }
        );

        let m = apply_event(&mut t, &ev(3, 1_200, EventBody::Reasoning("hmm".into())));
        assert_eq!(
            m,
            TranscriptMutation {
                earliest_dirty: Some(1),
                ops: vec![EntryOp::Push { index: 1 }],
            }
        );

        let m = apply_event(&mut t, &ev(4, 1_250, EventBody::Reasoning("…".into())));
        assert_eq!(
            m,
            TranscriptMutation {
                earliest_dirty: Some(1),
                ops: vec![EntryOp::AppendText {
                    index: 1,
                    delta: "…".into(),
                }],
            }
        );

        let m = apply_event(
            &mut t,
            &ev(
                5,
                1_300,
                EventBody::ToolStart {
                    id: "c1".into(),
                    name: "shell".into(),
                    args: "{}".into(),
                },
            ),
        );
        assert_eq!(
            m,
            TranscriptMutation {
                earliest_dirty: Some(1),
                ops: vec![
                    EntryOp::SettleThought {
                        index: 1,
                        took_ms: 100,
                    },
                    EntryOp::Push { index: 2 },
                ],
            },
            "settling the open thought precedes the pushed entry"
        );

        let m = apply_event(
            &mut t,
            &ev(
                6,
                1_400,
                EventBody::ToolOutput {
                    id: "c1".into(),
                    chunk: "out".into(),
                },
            ),
        );
        assert_eq!(
            m,
            TranscriptMutation {
                earliest_dirty: Some(2),
                ops: vec![EntryOp::AppendResult {
                    index: 2,
                    delta: "out".into(),
                }],
            }
        );

        let m = apply_event(
            &mut t,
            &ev(
                7,
                1_500,
                EventBody::ToolEnd {
                    id: "c1".into(),
                    name: "shell".into(),
                    result: "full".into(),
                    ok: false,
                },
            ),
        );
        assert_eq!(
            m,
            TranscriptMutation {
                earliest_dirty: Some(2),
                ops: vec![EntryOp::Replace { index: 2 }],
            }
        );

        let m = apply_event(&mut t, &ev(8, 1_600, EventBody::Text(String::new())));
        assert_eq!(
            m,
            TranscriptMutation::default(),
            "an empty chunk changes nothing"
        );
    }

    #[test]
    fn a_row_less_event_reports_only_the_thought_settle_it_made() {
        let mut t = Vec::new();
        apply_event(&mut t, &ev(1, 1_000, EventBody::Reasoning("hmm".into())));
        assert_eq!(
            TranscriptMutation::settle_open_reasoning(&mut t, Some(1_250)),
            TranscriptMutation {
                earliest_dirty: Some(0),
                ops: vec![EntryOp::SettleThought {
                    index: 0,
                    took_ms: 250,
                }],
            }
        );
        assert_eq!(
            TranscriptMutation::settle_open_reasoning(&mut t, Some(1_500)),
            TranscriptMutation::default(),
            "an already-settled thought reports nothing"
        );
    }
}
