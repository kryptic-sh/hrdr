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

use crate::AgentEvent;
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
/// durable `crate::transcript_log::Record` carries no timestamps — so its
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
/// turn wall-clock start ([`crate::TurnStats::started_at`]) and converts it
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

/// Extract the `command` field from a JSON tool-args string, if any.
/// Returns `None` for non-shell tools or malformed args.
pub fn extract_shell_command(name: &str, args: &str) -> Option<String> {
    if name != "shell" {
        return None;
    }
    serde_json::from_str::<serde_json::Value>(args)
        .ok()
        .and_then(|v| v.get("command")?.as_str().map(String::from))
}

/// How a tool call's detail area should be painted. Frontends map each variant
/// onto their own renderer; the classification (which tool shows what) lives
/// here so every frontend agrees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolBody {
    /// Shell call: the command, rendered as its own `$ …` line above the output.
    Shell {
        command: String,
    },
    /// `write`: the file contents from the args, syntax-highlighted as `lang`
    /// (the path's extension, which syntect resolves as a token).
    Code {
        lang: String,
        content: String,
    },
    /// `edit`: the result is a unified diff — color it as one.
    Diff,
    /// `read`: the result's *tail* is the interesting part (the file content,
    /// not the preamble).
    Read,
    /// Any other call (`task`, `todo_create`, an MCP tool): its arguments as
    /// `key: value` rows below the tool's name, rather than raw JSON beside it.
    /// Values are single-line; the caller decides how far to truncate them.
    Details(Vec<(String, String)>),
    Text,
}

/// The headline (shown after the tool name) plus the detail body for one tool
/// call, derived from its name and raw JSON args.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolDisplay {
    /// Short summary shown on the header line: a path, a pattern, or an args
    /// preview. Empty when the detail body already says it (shell).
    pub headline: String,
    pub body: ToolBody,
}

/// Pull a string field out of a JSON tool-args object.
fn arg_str(v: &serde_json::Value, key: &str) -> Option<String> {
    v.get(key)?.as_str().map(String::from)
}

/// Classify a tool call for display: what goes on the header line, and how the
/// detail area is rendered. Falls back to a truncated args preview + plain text
/// for tools with no special treatment (including MCP tools).
pub fn tool_display(name: &str, args: &str, unix_style_paths: bool) -> ToolDisplay {
    let v: serde_json::Value = serde_json::from_str(args).unwrap_or_default();
    let path = arg_str(&v, "path").or_else(|| {
        matches!(name, "read" | "write" | "edit")
            .then(|| {
                [
                    "file_path",
                    "filepath",
                    "file",
                    "filename",
                    "file_name",
                    "path_to_file",
                ]
                .iter()
                .find_map(|key| arg_str(&v, key))
            })
            .flatten()
    });
    let path_label = |fallback: &str| {
        hrdr_tools::display_path(
            std::path::Path::new(path.as_deref().unwrap_or(fallback)),
            unix_style_paths,
        )
    };
    let plain = |headline: String| ToolDisplay {
        headline,
        body: ToolBody::Text,
    };
    match name {
        "shell" => ToolDisplay {
            headline: String::new(),
            body: ToolBody::Shell {
                command: arg_str(&v, "command").unwrap_or_default(),
            },
        },
        "write" => {
            let lang = std::path::Path::new(path.as_deref().unwrap_or("?"))
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_string();
            ToolDisplay {
                headline: path_label("?"),
                body: ToolBody::Code {
                    lang,
                    content: arg_str(&v, "content").unwrap_or_default(),
                },
            }
        }
        // `edit` and `replace` return the patch they applied — the diff IS the
        // point of the call, so both render in full whether collapsed or not.
        "edit" | "replace" => ToolDisplay {
            headline: path_label("?"),
            body: ToolBody::Diff,
        },
        "read" => ToolDisplay {
            headline: read_args_summary(&v, path_label("?")),
            body: ToolBody::Read,
        },
        "grep" | "find" => {
            let mut s = arg_str(&v, "pattern").unwrap_or_default();
            if path.is_some() {
                s.push_str(&format!("  in {}", path_label(".")));
            }
            if let Some(g) = arg_str(&v, "glob") {
                s.push_str(&format!("  ({g})"));
            }
            plain(s)
        }
        "ls" | "tree" => plain(path_label(".")),
        // The tool result already contains the whole normalized list.
        // Rendering the input too duplicates every item and can disagree with
        // normalization performed by the tool.
        "todo_list" | "todo_create" | "todo_update" => plain(String::new()),
        // Git: show the subcommand and its args inline, like `git status --short`,
        // rather than rendering each field as a separate details row. The first
        // element of `args` is the subcommand; the rest are its flags.
        "git" => {
            let parts: Vec<&str> = v
                .get("args")
                .and_then(|a| a.as_array())
                .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
                .unwrap_or_default();
            let sub = parts.first().copied().unwrap_or_default();
            let args_str = if parts.len() > 1 {
                format!(" {}", parts[1..].join(" "))
            } else {
                String::new()
            };
            plain(format!("{sub}{args_str}"))
        }
        // `task` and every MCP tool: their arguments, one per row.
        _ => ToolDisplay {
            headline: String::new(),
            body: ToolBody::Details(arg_details(&v)),
        },
    }
}

/// A JSON value as one display line: strings bare, everything else compact JSON.
/// Newlines and tabs collapse to spaces so a row stays a row.
fn detail_value(v: &serde_json::Value) -> String {
    let raw = match v {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let flat: String = raw
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .collect();
    flat.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A tool call's arguments as `(key, value)` rows, sorted by key — `serde_json`
/// deserializes an object into a `BTreeMap` unless `preserve_order` is on, so
/// the model's key order isn't available here. A non-object argument (rare, but
/// a tool may take a bare string or array) becomes a single unlabelled row.
fn arg_details(v: &serde_json::Value) -> Vec<(String, String)> {
    match v {
        serde_json::Value::Object(map) => map
            .iter()
            .map(|(k, val)| (k.clone(), detail_value(val)))
            .collect(),
        serde_json::Value::Null => Vec::new(),
        other => vec![(String::new(), detail_value(other))],
    }
}

/// Compact summary of `read` args: `path  (offset: N, limit: M)`.
fn read_args_summary(v: &serde_json::Value, mut s: String) -> String {
    let mut parts = Vec::new();
    if let Some(o) = v.get("offset").and_then(|o| o.as_u64()).filter(|&o| o > 1) {
        parts.push(format!("offset: {o}"));
    }
    if let Some(l) = v.get("limit").and_then(|l| l.as_u64()) {
        parts.push(format!("limit: {l}"));
    }
    if !parts.is_empty() {
        s.push_str(&format!("  ({})", parts.join(", ")));
    }
    s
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

/// How much of a tool call's argument and result text a rendered transcript keeps
/// per entry. Enough to see what a call did and what came back; not so much that
/// one `read` of a big file drowns the run around it.
pub const TRANSCRIPT_TOOL_BODY_MAX: usize = 600;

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
pub fn apply_event(transcript: &mut Vec<Entry>, ev: &AgentEvent) -> TranscriptMutation {
    let mut mutation = TranscriptMutation::default();
    if !matches!(ev, AgentEvent::Reasoning(_)) {
        mutation.include(finish_open_reasoning_at(transcript));
    }
    match ev {
        AgentEvent::Text(t) => {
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
                transcript.push(Entry::assistant(t.clone()));
                mutation.include(Some(index));
            }
        }
        AgentEvent::Reasoning(t) => {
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
                transcript.push(Entry::reasoning(t.clone()));
                mutation.include(Some(index));
            }
        }
        AgentEvent::ToolStart { id, name, args } => {
            let index = transcript.len();
            transcript.push(Entry::at(
                EntryKind::Tool {
                    id: id.clone(),
                    name: name.clone(),
                    args: args.clone(),
                    result: String::new(),
                    ok: true,
                    done: false,
                },
                Timestamp::now(),
            ));
            mutation.include(Some(index));
        }
        AgentEvent::ToolOutput { id, chunk } => {
            if !chunk.is_empty()
                && let Some((index, entry)) = open_tool(transcript, id)
                && let EntryKind::Tool { result, .. } = &mut entry.kind
            {
                result.push_str(chunk);
                entry.fold_content_hash(chunk);
                mutation.include(Some(index));
            }
        }
        AgentEvent::ToolEnd {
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
                mutation.include(Some(index));
            }
        }
        AgentEvent::Notice(text) | AgentEvent::PeerDelivered { text, .. } => {
            let index = transcript.len();
            transcript.push(Entry::system(text.clone()));
            mutation.include(Some(index));
        }
        AgentEvent::PeerRelayed { from, to, text } => {
            let index = transcript.len();
            transcript.push(Entry::notice(format!("[peer DM {from} → {to}] {text}")));
            mutation.include(Some(index));
        }
        AgentEvent::Steered(sent) => {
            let index = transcript.len();
            transcript.push(Entry::user(sent.clone()));
            mutation.include(Some(index));
        }
        AgentEvent::Usage { .. }
        | AgentEvent::Quota(_)
        | AgentEvent::History(_)
        | AgentEvent::TurnDone
        | AgentEvent::TodoUpdated(_) => {}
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

pub(crate) fn finish_open_reasoning_at(transcript: &mut [Entry]) -> Option<usize> {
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
            &AgentEvent::ToolStart {
                id: "t1".into(),
                name: "shell".into(),
                args: r#"{"command":"ls"}"#.into(),
            },
        );
        for chunk in ["line 1\n", "line 2\n", "line 3"] {
            apply_event(
                &mut transcript,
                &AgentEvent::ToolOutput {
                    id: "t1".into(),
                    chunk: chunk.into(),
                },
            );
        }
        apply_event(
            &mut transcript,
            &AgentEvent::ToolEnd {
                id: "t1".into(),
                name: "shell".into(),
                result: "line 1\nline 2\nline 3\n".into(),
                ok: true,
            },
        );
        let e = transcript.last().unwrap();
        assert!(matches!(&e.kind, EntryKind::Tool { done: true, .. }));
        assert_eq!(e.content_hash, Entry::kind_hash(&e.kind));
    }
}

#[cfg(test)]
mod tool_display_tests {
    use super::*;

    #[test]
    fn builtin_path_headlines_follow_style_without_rewriting_payloads() {
        let path = r"docs\nested/backlog.rs";
        let pattern = r"a\b/c";
        for style in [true, false] {
            let expected = if cfg!(windows) {
                if style {
                    "docs/nested/backlog.rs"
                } else {
                    r"docs\nested\backlog.rs"
                }
            } else {
                path
            };
            let args = serde_json::json!({"path": path, "pattern": pattern,
                "glob": pattern, "content": pattern, "offset": 10, "limit": 5})
            .to_string();
            for name in [
                "write", "edit", "replace", "read", "grep", "find", "ls", "tree",
            ] {
                let d = tool_display(name, &args, style);
                let headline = match name {
                    "read" => format!("{expected}  (offset: 10, limit: 5)"),
                    "grep" | "find" => format!("{pattern}  in {expected}  ({pattern})"),
                    _ => expected.to_string(),
                };
                assert_eq!(d.headline, headline, "{name}, style={style}");
                if name == "write" {
                    assert_eq!(
                        d.body,
                        ToolBody::Code {
                            lang: "rs".into(),
                            content: pattern.into()
                        }
                    );
                }
            }
            for name in ["read", "write", "edit"] {
                for key in [
                    "file_path",
                    "filepath",
                    "file",
                    "filename",
                    "file_name",
                    "path_to_file",
                ] {
                    let args = serde_json::json!({key: path}).to_string();
                    assert_eq!(
                        tool_display(name, &args, style).headline,
                        expected,
                        "{name} {key}"
                    );
                }
            }
            let args = serde_json::json!({"path": path, "pattern": pattern}).to_string();
            assert_eq!(
                tool_display("mcp__files__read", &args, style).body,
                ToolBody::Details(vec![
                    ("path".into(), path.into()),
                    ("pattern".into(), pattern.into())
                ])
            );
            let args = serde_json::json!({"command": pattern}).to_string();
            assert_eq!(
                tool_display("shell", &args, style).body,
                ToolBody::Shell {
                    command: pattern.into()
                }
            );
        }
    }

    #[test]
    fn shell_puts_the_command_in_the_body_not_the_headline() {
        let d = tool_display("shell", r#"{"command":"ls -la"}"#, true);
        assert!(d.headline.is_empty());
        assert_eq!(
            d.body,
            ToolBody::Shell {
                command: "ls -la".into()
            }
        );
    }

    #[test]
    fn write_shows_path_and_contents_with_the_extension_as_lang() {
        let d = tool_display(
            "write",
            r#"{"path":"src/a.rs","content":"fn main() {}"}"#,
            true,
        );
        assert_eq!(d.headline, "src/a.rs");
        assert_eq!(
            d.body,
            ToolBody::Code {
                lang: "rs".into(),
                content: "fn main() {}".into()
            }
        );
    }

    #[test]
    fn edit_shows_the_path_and_renders_a_diff() {
        let d = tool_display(
            "edit",
            r#"{"path":"x.rs","old_string":"a","new_string":"b"}"#,
            true,
        );
        assert_eq!(d.headline, "x.rs");
        assert_eq!(d.body, ToolBody::Diff);
    }

    #[test]
    fn read_summarizes_offset_and_limit() {
        let d = tool_display("read", r#"{"path":"x.rs","offset":10,"limit":5}"#, true);
        assert_eq!(d.headline, "x.rs  (offset: 10, limit: 5)");
        assert_eq!(d.body, ToolBody::Read);
        // offset 1 is the default — not worth the noise.
        let d = tool_display("read", r#"{"path":"x.rs","offset":1}"#, true);
        assert_eq!(d.headline, "x.rs");
    }

    #[test]
    fn grep_shows_pattern_scope_and_glob() {
        let d = tool_display(
            "grep",
            r#"{"pattern":"fn ","path":"src","glob":"*.rs"}"#,
            true,
        );
        assert_eq!(d.headline, "fn   in src  (*.rs)");
        assert_eq!(d.body, ToolBody::Text);
    }

    /// Every other tool — `agent`, MCP calls — shows its arguments as `key: value`
    /// rows below the name, never raw JSON beside it.
    #[test]
    fn other_tools_show_their_args_as_detail_rows() {
        let d = tool_display(
            "agent",
            r#"{"agent":"explore","description":"Explore the crate","prompt":"You are\n  an agent"}"#,
            true,
        );
        assert_eq!(d.headline, "", "nothing beside the tool name");
        assert_eq!(
            d.body,
            // Sorted by key: serde_json's Map is a BTreeMap here.
            ToolBody::Details(vec![
                ("agent".into(), "explore".into()),
                ("description".into(), "Explore the crate".into()),
                // Newlines and runs of spaces collapse: a row stays one row.
                ("prompt".into(), "You are an agent".into()),
            ])
        );

        // Non-string values render as compact JSON, not as Rust debug output.
        let d = tool_display("mcp__x__y", r#"{"a":1,"b":true,"c":[1,2],"d":null}"#, true);
        assert_eq!(
            d.body,
            ToolBody::Details(vec![
                ("a".into(), "1".into()),
                ("b".into(), "true".into()),
                ("c".into(), "[1,2]".into()),
                ("d".into(), "null".into()),
            ])
        );

        // No args at all: no rows, and nothing beside the name.
        let d = tool_display("mcp__x__y", "{}", true);
        assert_eq!(d.body, ToolBody::Details(vec![]));

        // A bare (non-object) argument becomes one unlabelled row.
        let d = tool_display("mcp__x__y", r#""just a string""#, true);
        assert_eq!(
            d.body,
            ToolBody::Details(vec![(String::new(), "just a string".into())])
        );

        // Malformed args must not panic: they parse as null, so no rows.
        assert_eq!(
            tool_display("mcp__x__y", "not json", true).body,
            ToolBody::Details(vec![])
        );
        assert_eq!(tool_display("write", "not json", true).headline, "?");
    }

    /// The todo tools render only the whole list from the result.
    #[test]
    fn todo_tools_do_not_duplicate_their_input_items() {
        for (name, args) in [
            ("todo_create", r#"{"items":[{"content":"first"}]}"#),
            (
                "todo_update",
                r#"{"updates":[{"id":1,"status":"in_progress"}]}"#,
            ),
            ("todo_list", "{}"),
        ] {
            let d = tool_display(name, args, true);
            assert_eq!(d.headline, "", "{name}");
            assert_eq!(d.body, ToolBody::Text, "{name}");
        }
    }

    #[test]
    fn git_shows_subcommand_and_args_inline() {
        let d = tool_display("git", r#"{"args":["status","--short","--branch"]}"#, true);
        assert_eq!(d.headline, "status --short --branch");
        assert_eq!(d.body, ToolBody::Text);
    }

    #[test]
    fn git_without_args_shows_only_subcommand() {
        let d = tool_display("git", r#"{"args":["log"]}"#, true);
        assert_eq!(d.headline, "log");
        assert_eq!(d.body, ToolBody::Text);
    }

    #[test]
    fn git_with_empty_args_array_shows_only_subcommand() {
        let d = tool_display("git", r#"{"args":["status"]}"#, true);
        assert_eq!(d.headline, "status");
        assert_eq!(d.body, ToolBody::Text);
    }

    #[test]
    fn git_malformed_args_falls_back_to_empty_headline() {
        let d = tool_display("git", "not json", true);
        assert_eq!(d.headline, "");
        assert_eq!(d.body, ToolBody::Text);
    }

    #[test]
    fn git_no_args_falls_back_to_empty_headline() {
        let d = tool_display("git", "{}", true);
        assert_eq!(d.headline, "");
        assert_eq!(d.body, ToolBody::Text);
    }
}

#[cfg(test)]
mod apply_event_tests {
    use super::*;

    fn tool_start(id: &str, name: &str) -> AgentEvent {
        AgentEvent::ToolStart {
            id: id.to_string(),
            name: name.to_string(),
            args: "{}".to_string(),
        }
    }

    #[test]
    fn invisible_events_settle_open_reasoning() {
        let events = [
            AgentEvent::Usage {
                prompt_tokens: 0,
                completion_tokens: 0,
                decode_ms: 0,
                cached_prompt_tokens: None,
                cache_creation_tokens: None,
                reasoning_tokens: None,
                cost_usd: None,
                session_cost_usd: None,
                cost_partial: false,
                rate_limits: None,
                quota: None,
            },
            AgentEvent::History(std::sync::Arc::new(Vec::new())),
            AgentEvent::TurnDone,
            AgentEvent::TodoUpdated(Vec::new()),
        ];

        for event in events {
            let mut transcript = vec![Entry::reasoning("thought")];
            assert_eq!(
                apply_event(&mut transcript, &event).earliest_dirty,
                Some(0),
                "{event:?} must invalidate the reasoning row it settles"
            );
            assert!(
                matches!(
                    transcript[0].kind,
                    EntryKind::Reasoning {
                        took_ms: Some(_),
                        ..
                    }
                ),
                "{event:?} must settle open reasoning"
            );
        }
    }

    #[test]
    fn empty_tool_output_does_not_dirty_an_open_tool() {
        let mut transcript = Vec::new();
        apply_event(&mut transcript, &tool_start("tool", "shell"));

        assert_eq!(
            apply_event(
                &mut transcript,
                &AgentEvent::ToolOutput {
                    id: "tool".into(),
                    chunk: String::new(),
                },
            )
            .earliest_dirty,
            None
        );
        assert_eq!(
            apply_event(
                &mut transcript,
                &AgentEvent::ToolOutput {
                    id: "missing".into(),
                    chunk: String::new(),
                },
            )
            .earliest_dirty,
            None
        );

        let mut reasoning = vec![Entry::reasoning("thought")];
        assert_eq!(
            apply_event(
                &mut reasoning,
                &AgentEvent::ToolOutput {
                    id: "missing".into(),
                    chunk: String::new(),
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
            apply_event(&mut transcript, &AgentEvent::Text("answer".into())).earliest_dirty,
            Some(0),
            "settling the thought precedes the appended answer"
        );
        assert_eq!(
            apply_event(&mut transcript, &AgentEvent::Text(" more".into())).earliest_dirty,
            Some(1)
        );
        assert_eq!(
            apply_event(&mut transcript, &tool_start("tool", "shell")).earliest_dirty,
            Some(2)
        );
        assert_eq!(
            apply_event(
                &mut transcript,
                &AgentEvent::ToolOutput {
                    id: "tool".into(),
                    chunk: "out".into()
                }
            )
            .earliest_dirty,
            Some(2)
        );
        assert_eq!(
            apply_event(
                &mut transcript,
                &AgentEvent::ToolEnd {
                    id: "tool".into(),
                    name: "shell".into(),
                    result: "done".into(),
                    ok: true,
                }
            )
            .earliest_dirty,
            Some(2)
        );
        assert_eq!(
            apply_event(&mut transcript, &AgentEvent::Notice("notice".into())).earliest_dirty,
            Some(3)
        );
        assert_eq!(
            apply_event(&mut transcript, &AgentEvent::Steered("steer".into())).earliest_dirty,
            Some(4)
        );
        assert_eq!(
            apply_event(&mut transcript, &AgentEvent::TurnDone).earliest_dirty,
            None
        );
    }

    #[test]
    fn text_coalesces_and_an_empty_delta_opens_nothing() {
        let mut t = Vec::new();
        apply_event(&mut t, &AgentEvent::Text(String::new()));
        assert!(t.is_empty(), "an empty delta must not open an entry");
        apply_event(&mut t, &AgentEvent::Text("he".into()));
        apply_event(&mut t, &AgentEvent::Text("llo".into()));
        assert_eq!(t.len(), 1);
        assert!(matches!(&t[0].kind, EntryKind::Assistant(s) if s == "hello"));
    }

    #[test]
    fn a_tool_call_opens_streams_and_closes() {
        let mut t = Vec::new();
        apply_event(&mut t, &tool_start("c1", "bash"));
        apply_event(
            &mut t,
            &AgentEvent::ToolOutput {
                id: "c1".into(),
                chunk: "partial".into(),
            },
        );
        assert!(
            matches!(&t[0].kind, EntryKind::Tool { result, done: false, .. } if result == "partial")
        );
        apply_event(
            &mut t,
            &AgentEvent::ToolEnd {
                id: "c1".into(),
                name: "bash".into(),
                result: "final".into(),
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
        apply_event(&mut t, &AgentEvent::Text("working".into()));
        apply_event(&mut t, &AgentEvent::Steered("actually, stop".into()));
        apply_event(&mut t, &AgentEvent::Text("ok".into()));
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
        apply_event(&mut t, &AgentEvent::Reasoning("hmm".into()));
        assert!(matches!(
            &t[0].kind,
            EntryKind::Reasoning { took_ms: None, .. }
        ));
        apply_event(&mut t, &AgentEvent::Text("answer".into()));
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
            apply_event(&mut t, &AgentEvent::Reasoning(String::new()));
            apply_event(&mut t, &AgentEvent::Text(fragment.into()));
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
        apply_event(&mut t, &AgentEvent::Text("before".into()));
        apply_event(&mut t, &AgentEvent::Reasoning("thinking".into()));
        apply_event(&mut t, &AgentEvent::Text("after".into()));
        let kinds: Vec<&EntryKind> = t.iter().map(|e| &e.kind).collect();
        assert_eq!(kinds.len(), 3);
        assert!(matches!(kinds[0], EntryKind::Assistant(s) if s == "before"));
        assert!(matches!(kinds[1], EntryKind::Reasoning { text, .. } if text == "thinking"));
        assert!(matches!(kinds[2], EntryKind::Assistant(s) if s == "after"));
    }
}
