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

use crate::TranscriptEvent;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};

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
    /// When this entry was added, stored as unix seconds.
    #[serde(with = "unix_time")]
    pub time: Timestamp,
    /// Precomputed hash of the content fields that affect rendering (excludes
    /// timestamps and `took_ms`).
    /// Computed on construction and refreshed on mutation. Never serialized.
    #[serde(skip, default)]
    pub content_hash: u64,
    /// Stable process-local identity, regenerated when a persisted entry is restored.
    #[serde(skip, default)]
    pub(crate) id: EntryId,
}

impl PartialEq for Entry {
    fn eq(&self, other: &Self) -> bool {
        self.kind == other.kind && self.time == other.time
    }
}

/// The prefix a system or notice entry carries to be drawn as an error — one
/// spelling, so the producers and the renderer cannot drift. Every producer
/// puts it on: the session's turn (`registry::turns`), a sub-agent's worker
/// (`delegation::worker`), a replayed error record (`transcript_log::error_notice`)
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
    /// Final per-turn stats line, appended below the last output.
    Stats(String),
    /// A unified diff (e.g. `/diff`), rendered with diff coloring.
    Diff(String),
}

impl Entry {
    /// An entry stamped with the current time.
    pub fn now(kind: EntryKind) -> Self {
        let content_hash = Self::kind_hash(&kind);
        Self {
            kind,
            time: Timestamp::now(),
            content_hash,
            id: EntryId::fresh(),
        }
    }

    /// An entry stamped with an explicit time (restoring, or in tests).
    pub fn at(kind: EntryKind, time: Timestamp) -> Self {
        let content_hash = Self::kind_hash(&kind);
        Self {
            kind,
            time,
            content_hash,
            id: EntryId::fresh(),
        }
    }

    /// This entry's stable process-local identity.
    pub fn id(&self) -> EntryId {
        self.id
    }

    /// The banner that opens a new session.
    pub fn header() -> Self {
        Self::now(EntryKind::Header)
    }

    /// Hash of the content fields that affect rendering. Excludes timestamps
    /// and `took_ms` — and a Tool call's own render no longer depends on any
    /// expand state (it is either hidden behind its group's summary or shown
    /// in full), so the plain content hash serves it unchanged.
    fn kind_hash(kind: &EntryKind) -> u64 {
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
        h.finish()
    }

    /// Recompute `content_hash` after an in-place mutation (text push, tool
    /// result/ok/done change). Called by the event-applier in `pane.rs`.
    pub fn refresh_hash(&mut self) {
        self.content_hash = Self::kind_hash(&self.kind);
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
/// A thought's duration is *not* measured here, because this runs where the
/// entry's own timestamp does not mean what [`finish_open_reasoning`] needs it
/// to mean. On the jsonl fold the entry is rebuilt with [`Entry::now`] — the
/// durable line has a time (`at_ms`), but the fold reads only its
/// `hrdr_agent::transcript_log::Record`, which has none for a thought — so its
/// `time` is when it was folded, and `now - time` would be an elapsed measured
/// from the resume; on an older session file with an embedded transcript the
/// `time` is the original one, and the same subtraction yields days. So the
/// stamped `took_ms` is a placeholder zero rather than a measurement, chosen
/// the same way the tool arm picks `ok: false`: it puts the block in its
/// settled form (`✓ Thought for 0s`) instead of inventing a plausible number.
///
/// A caller that still has the live entries — where `time` is the real open
/// time — settles the thought with [`finish_open_reasoning`] *first*; the
/// `None` guard here then skips it, and this arm is left for the blocks whose
/// duration genuinely cannot be recovered.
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

/// A `SystemTime` as a [`Timestamp`]. The agent domain uses `SystemTime` for
/// turn wall-clock start (`hrdr_agent::TurnStats::started_at`) and converts it
/// here.
pub fn time_from_system(t: std::time::SystemTime) -> Timestamp {
    Timestamp::try_from(t).unwrap_or(Timestamp::UNIX_EPOCH)
}

/// [`Timestamp`] as unix seconds, for [`Entry`]'s `time` field.
mod unix_time {
    use jiff::Timestamp;
    use serde::{Deserialize, Deserializer, Serializer};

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
pub fn find_hits(entries: &[Entry], query: &str) -> Vec<usize> {
    let needle = query.to_ascii_lowercase();
    let mut num = 0;
    let mut hits = Vec::new();
    for e in entries {
        if let Some(s) = e.message_text() {
            num += 1;
            if s.to_ascii_lowercase().contains(&needle) {
                hits.push(num);
            }
        }
    }
    hits
}

/// The transcript as Markdown-ish text (user/assistant/system/diff/tool lines;
/// reasoning and stats are omitted). Used by `/export`.
pub fn transcript_to_text(entries: &[Entry]) -> String {
    let mut out = String::new();
    for e in entries {
        match &e.kind {
            EntryKind::User(s) => out.push_str(&format!("## User\n{s}\n\n")),
            EntryKind::Assistant(s) => out.push_str(&format!("## Assistant\n{s}\n\n")),
            EntryKind::System(s) => out.push_str(&format!("[{s}]\n\n")),
            EntryKind::Diff(s) => out.push_str(&format!("{s}\n\n")),
            EntryKind::Tool { name, .. } => out.push_str(&format!("[tool: {name}]\n\n")),
            EntryKind::Notice(s) => out.push_str(&format!("[{s}]\n\n")),
            EntryKind::Reasoning { .. } | EntryKind::Stats(_) | EntryKind::Header => {}
        }
    }
    out.trim_end().to_string()
}

/// What a reducer application changed. `earliest_dirty` is `None` when the event
/// caused no rendered transcript change.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TranscriptMutation {
    pub earliest_dirty: Option<usize>,
}

impl TranscriptMutation {
    pub fn changed(index: usize) -> Self {
        Self {
            earliest_dirty: Some(index),
        }
    }

    fn include(&mut self, index: Option<usize>) {
        if let Some(index) = index {
            self.earliest_dirty = Some(self.earliest_dirty.map_or(index, |old| old.min(index)));
        }
    }
}

/// Fold an agent event into a transcript. The shared reducer behind every pane —
/// the main agent's stream and a sub-agent's stream are assembled by the same
/// rules, so a sub-agent's view reads exactly like the main one.
///
/// Events without their own transcript row can still settle an open reasoning
/// block. The returned boundary is the earliest entry whose rendering may have
/// changed.
pub fn apply_event<S>(
    transcript: &mut Vec<Entry>,
    ev: &TranscriptEvent<'_, S>,
) -> TranscriptMutation {
    let mut mutation = TranscriptMutation::default();
    if !matches!(ev, TranscriptEvent::Reasoning(_)) {
        mutation.include(finish_open_reasoning_at(transcript));
    }
    match ev {
        TranscriptEvent::Text(t) => {
            if !t.is_empty()
                && let Some((index, last)) = transcript
                    .iter_mut()
                    .enumerate()
                    .last()
                    .filter(|(_, entry)| matches!(entry.kind, EntryKind::Assistant(_)))
            {
                if let EntryKind::Assistant(s) = &mut last.kind {
                    s.push_str(t);
                    last.fold_content_hash(t);
                    mutation.include(Some(index));
                }
            } else if !t.is_empty() {
                let index = transcript.len();
                transcript.push(Entry::assistant(*t));
                mutation.include(Some(index));
            }
        }
        TranscriptEvent::Reasoning(t) => {
            if !t.is_empty()
                && let Some((index, last)) = transcript.iter_mut().enumerate().last()
                && let EntryKind::Reasoning {
                    text,
                    took_ms: None,
                } = &mut last.kind
            {
                text.push_str(t);
                last.fold_content_hash(t);
                mutation.include(Some(index));
            } else if !t.is_empty() {
                let index = transcript.len();
                transcript.push(Entry::reasoning(*t));
                mutation.include(Some(index));
            }
        }
        TranscriptEvent::ToolStart { id, name, args } => {
            let index = transcript.len();
            transcript.push(Entry::at(
                EntryKind::Tool {
                    id: id.to_string(),
                    name: name.to_string(),
                    args: args.to_string(),
                    result: String::new(),
                    ok: true,
                    done: false,
                },
                Timestamp::now(),
            ));
            mutation.include(Some(index));
        }
        TranscriptEvent::ToolOutput { id, chunk } => {
            if !chunk.is_empty()
                && let Some((index, entry)) = open_tool(transcript, id)
                && let EntryKind::Tool { result, .. } = &mut entry.kind
            {
                result.push_str(chunk);
                entry.fold_content_hash(chunk);
                mutation.include(Some(index));
            }
        }
        TranscriptEvent::ToolEnd {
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
                *r = result.to_string();
                *o = *ok;
                *done = true;
                entry.refresh_hash();
                mutation.include(Some(index));
            }
        }
        TranscriptEvent::Notice(text) | TranscriptEvent::PeerDelivered { text, .. } => {
            let index = transcript.len();
            transcript.push(Entry::system(*text));
            mutation.include(Some(index));
        }
        TranscriptEvent::PeerRelayed { from, to, text } => {
            let index = transcript.len();
            transcript.push(Entry::notice(format!("[peer DM {from} → {to}] {text}")));
            mutation.include(Some(index));
        }
        TranscriptEvent::Steered(sent) => {
            let index = transcript.len();
            transcript.push(Entry::user(*sent));
            mutation.include(Some(index));
        }
    }
    mutation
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
/// stamping how long it was open. A no-op when the tail is anything else.
///
/// The tail is the whole search because only a reasoning block can be open, and
/// any event that is not `Reasoning` closes it on its way through
/// [`apply_event`] — so an open thought is either last, or already closed.
///
/// Normally the reducer calls this, which is why it is measured here at all:
/// every agent's thinking time is then computed the same way, wherever its
/// events were folded. It is public for the one caller that has to close a
/// block the reducer never will — a cancelled turn, where the next event that
/// would have closed it is never coming, but the entry is still the live one
/// the stream built, so its `time` is a genuine open time.
pub fn finish_open_reasoning(transcript: &mut [Entry]) {
    let _ = finish_open_reasoning_at(transcript);
}

/// [`finish_open_reasoning`], returning the index of the entry it settled, or
/// `None` when the tail was not an open thought.
pub fn finish_open_reasoning_at(transcript: &mut [Entry]) -> Option<usize> {
    let (index, entry) = transcript.iter_mut().enumerate().last()?;
    // How long the block was open, from its own timestamp. The reducer stamps this
    // because the reducer is what closes the block: every agent's thinking time is
    // then measured the same way, wherever its events were folded. It used to be a
    // `0` placeholder that the TUI overwrote afterwards with a real elapsed — which
    // only worked for the agent whose events that frontend happened to fold, so a
    // delegated agent's reasoning block always read as instant.
    let opened_at = entry.time;
    if let EntryKind::Reasoning {
        took_ms: took @ None,
        ..
    } = &mut entry.kind
    {
        let ms = Timestamp::now().duration_since(opened_at).as_millis();
        *took = Some(ms.max(0) as u64);
        return Some(index);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    type Event<'a> = TranscriptEvent<'a, ()>;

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
        apply_event(
            &mut transcript,
            &Event::ToolStart {
                id: "t1",
                name: "shell",
                args: r#"{"command":"ls"}"#,
            },
        );
        for chunk in ["line 1\n", "line 2\n", "line 3"] {
            apply_event(&mut transcript, &Event::ToolOutput { id: "t1", chunk });
        }
        apply_event(
            &mut transcript,
            &Event::ToolEnd {
                id: "t1",
                name: "shell",
                result: "line 1\nline 2\nline 3\n",
                ok: true,
            },
        );
        let e = transcript.last().unwrap();
        assert!(matches!(&e.kind, EntryKind::Tool { done: true, .. }));
        assert_eq!(e.content_hash, Entry::kind_hash(&e.kind));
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
                EntryKind::Diff("--- a\n+++ b".into()),
                time_from_unix(-1, Timestamp::UNIX_EPOCH),
            ),
        ];
        let lines: Vec<&str> = include_str!("golden_entries.jsonl").lines().collect();
        assert_eq!(lines.len(), built.len(), "one fixture line per built entry");
        for (line, entry) in lines.iter().zip(&built) {
            assert_eq!(&serde_json::to_string(entry).unwrap(), line);
            let parsed: Entry = serde_json::from_str(line).unwrap();
            assert_eq!(&parsed, entry);
            assert_eq!(&serde_json::to_string(&parsed).unwrap(), line);
        }
    }
}

#[cfg(test)]
mod apply_event_tests {
    use super::*;

    type Event<'a> = TranscriptEvent<'a, ()>;

    fn tool_start<'a>(id: &'a str, name: &'a str) -> Event<'a> {
        Event::ToolStart {
            id,
            name,
            args: "{}",
        }
    }

    #[test]
    fn empty_tool_output_does_not_dirty_an_open_tool() {
        let mut transcript = Vec::new();
        apply_event(&mut transcript, &tool_start("tool", "shell"));

        assert_eq!(
            apply_event(
                &mut transcript,
                &Event::ToolOutput {
                    id: "tool",
                    chunk: "",
                },
            )
            .earliest_dirty,
            None
        );
        assert_eq!(
            apply_event(
                &mut transcript,
                &Event::ToolOutput {
                    id: "missing",
                    chunk: "",
                },
            )
            .earliest_dirty,
            None
        );

        let mut reasoning = vec![Entry::reasoning("thought")];
        assert_eq!(
            apply_event(
                &mut reasoning,
                &Event::ToolOutput {
                    id: "missing",
                    chunk: "",
                },
            )
            .earliest_dirty,
            Some(0),
            "the empty chunk still settles open reasoning"
        );
    }

    #[test]
    fn reducer_reports_earliest_visible_change() {
        let mut transcript = vec![Entry::reasoning("thought")];
        assert_eq!(
            apply_event(&mut transcript, &Event::Text("answer")).earliest_dirty,
            Some(0),
            "settling the thought precedes the appended answer"
        );
        assert_eq!(
            apply_event(&mut transcript, &Event::Text(" more")).earliest_dirty,
            Some(1)
        );
        assert_eq!(
            apply_event(&mut transcript, &tool_start("tool", "shell")).earliest_dirty,
            Some(2)
        );
        assert_eq!(
            apply_event(
                &mut transcript,
                &Event::ToolOutput {
                    id: "tool",
                    chunk: "out"
                }
            )
            .earliest_dirty,
            Some(2)
        );
        assert_eq!(
            apply_event(
                &mut transcript,
                &Event::ToolEnd {
                    id: "tool",
                    name: "shell",
                    result: "done",
                    ok: true,
                }
            )
            .earliest_dirty,
            Some(2)
        );
        assert_eq!(
            apply_event(&mut transcript, &Event::Notice("notice")).earliest_dirty,
            Some(3)
        );
        assert_eq!(
            apply_event(&mut transcript, &Event::Steered("steer")).earliest_dirty,
            Some(4)
        );
    }

    #[test]
    fn text_coalesces_and_an_empty_delta_opens_nothing() {
        let mut t = Vec::new();
        apply_event(&mut t, &Event::Text(""));
        assert!(t.is_empty(), "an empty delta must not open an entry");
        apply_event(&mut t, &Event::Text("he"));
        apply_event(&mut t, &Event::Text("llo"));
        assert_eq!(t.len(), 1);
        assert!(matches!(&t[0].kind, EntryKind::Assistant(s) if s == "hello"));
    }

    #[test]
    fn a_tool_call_opens_streams_and_closes() {
        let mut t = Vec::new();
        apply_event(&mut t, &tool_start("c1", "bash"));
        apply_event(
            &mut t,
            &Event::ToolOutput {
                id: "c1",
                chunk: "partial",
            },
        );
        assert!(
            matches!(&t[0].kind, EntryKind::Tool { result, done: false, .. } if result == "partial")
        );
        apply_event(
            &mut t,
            &Event::ToolEnd {
                id: "c1",
                name: "bash",
                result: "final",
                ok: false,
            },
        );
        assert!(
            matches!(&t[0].kind, EntryKind::Tool { result, done: true, ok: false, .. } if result == "final")
        );
    }

    #[test]
    fn a_steered_message_becomes_a_user_turn_in_the_pane() {
        // This is what makes a sub-agent view a conversation rather than a log:
        // what you send it shows up in its transcript, where you said it.
        let mut t = Vec::new();
        apply_event(&mut t, &Event::Text("working"));
        apply_event(&mut t, &Event::Steered("actually, stop"));
        apply_event(&mut t, &Event::Text("ok"));
        let kinds: Vec<&EntryKind> = t.iter().map(|e| &e.kind).collect();
        assert!(matches!(kinds[0], EntryKind::Assistant(s) if s == "working"));
        assert!(matches!(kinds[1], EntryKind::User(s) if s == "actually, stop"));
        assert!(
            matches!(kinds[2], EntryKind::Assistant(s) if s == "ok"),
            "the reply after steering is a new block, not appended to the old one"
        );
    }

    #[test]
    fn reasoning_closes_when_anything_else_arrives() {
        let mut t = Vec::new();
        apply_event(&mut t, &Event::Reasoning("hmm"));
        assert!(matches!(
            &t[0].kind,
            EntryKind::Reasoning { took_ms: None, .. }
        ));
        apply_event(&mut t, &Event::Text("answer"));
        assert!(
            matches!(
                &t[0].kind,
                EntryKind::Reasoning {
                    took_ms: Some(_),
                    ..
                }
            ),
            "the block is closed once the model moves on"
        );
    }

    /// An empty reasoning delta must not split a streamed reply into one block
    /// per chunk.
    ///
    /// Regression: a Qwen3-style backend keeps emitting `reasoning_content: ""`
    /// on every content chunk once it has stopped thinking (providers that omit
    /// the field deserialize to `None` and never reach here). Each empty delta
    /// used to push a `Reasoning` entry that rendered as nothing but sat at the
    /// tail of the transcript, so the next `Text` could not coalesce — the reply
    /// came out as `#8 assistant`, `#9 assistant`, … one header per token group,
    /// with the prose sliced across them.
    #[test]
    fn an_empty_reasoning_delta_does_not_split_the_reply() {
        let mut t = Vec::new();
        for fragment in ["I'll ", "audit ", "the codebase."] {
            apply_event(&mut t, &Event::Reasoning(""));
            apply_event(&mut t, &Event::Text(fragment));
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
        apply_event(&mut t, &Event::Text("before"));
        apply_event(&mut t, &Event::Reasoning("thinking"));
        apply_event(&mut t, &Event::Text("after"));
        let kinds: Vec<&EntryKind> = t.iter().map(|e| &e.kind).collect();
        assert_eq!(kinds.len(), 3);
        assert!(matches!(kinds[0], EntryKind::Assistant(s) if s == "before"));
        assert!(matches!(kinds[1], EntryKind::Reasoning { text, .. } if text == "thinking"));
        assert!(matches!(kinds[2], EntryKind::Assistant(s) if s == "after"));
    }
}
