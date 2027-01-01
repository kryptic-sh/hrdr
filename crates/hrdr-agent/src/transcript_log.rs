//! An agent's durable transcript: an append-only JSONL log of one agent's run,
//! written as the run happens so an agent that dies mid-turn leaves all
//! completed work recoverable on disk.
//!
//! **One log per agent, one format for all of them.** The session's own agent
//! attaches to its `<session-id>.jsonl` ([`AgentRegistry::attach_transcript`]);
//! a delegated agent owns a `<NNN-label>.jsonl` of its own. Neither is a
//! different kind of artifact, and neither has a reader of its own: each line
//! is a [`Record`] plus an optional canonical stamp (`seq`, `at_ms`). Event
//! lines carry the stamp their agent gave the event (the first delta's when
//! coalesced); framing lines (`Start`/`Error`/`End`/`Cost`) carry neither, and a
//! `Retry` line takes no stamp either — the instant it happened rides in the
//! record's own `at_ms`. The record is a complete serializable projection of
//! that agent's `AgentEvent` stream — tool calls keep their full args and
//! results, so the record shows exactly which files and paths a tool touched —
//! and on read each `Record` maps back to an [`hrdr_transcript::EventBody`] and
//! folds through the SAME [`hrdr_transcript::apply_event`] reducer the live
//! panes use. So a durable transcript renders identically to the run it
//! recorded, whichever agent produced it.
//!
//! Persistence is best-effort: every write error is swallowed, because writing a
//! transcript must never break the run it is recording. A brand-new, never-saved
//! session has no id yet, so an agent spawned before the first autosave is not
//! persisted (the dir cell is still empty).
//!
//! [`AgentRegistry::attach_transcript`]: crate::AgentRegistry::attach_transcript
//!
//! Best-effort is *not* licence to leave a half-written line behind, though: a
//! torn line costs two records (the fragment, and whatever is appended onto it)
//! and breaks every line-by-line reader of the file. So the two sides hold a
//! line-atomicity contract — every write path lands a whole record through
//! [`TranscriptLog::append_line`] or rolls its bytes back, and the readers here
//! skip a damaged line instead of stopping at it (a torn file from an older
//! build must still resume).
//!
//! Streamed deltas are **coalesced** before they reach the disk: one `write(2)`
//! per token is pure waste — a few bytes of payload behind the JSON framing —
//! when consecutive deltas of one stream fold to exactly the same
//! transcript as a single record holding their concatenation. See
//! [`TranscriptLog::write_stamped`] for the buffer and the boundaries that end
//! it.

use std::fs::File;
use std::io::{
    BufRead,
    BufReader,
    Read,
    Seek,
    SeekFrom,
    Write,
};
use std::path::{
    Path,
    PathBuf,
};
use std::sync::atomic::{
    AtomicU64,
    Ordering,
};
use std::time::{
    Duration,
    Instant,
};

#[cfg(test)]
pub use hrdr_transcript::error_notice;
pub use hrdr_transcript::{
    EndStatus,
    Line,
    Record,
    TranscriptCost,
    delta_len,
    fold_lines,
    merge,
};

/// Bring a loaded session's counters up to `cost`'s figure. The transcript is
/// written at every call that moves the total while the snapshot is written
/// only at a save, so the transcript is normally ahead; but a torn final line
/// is skipped on read, leaving an earlier total that the snapshot may already
/// have passed. Within one file the total only grows (`/clear` starts a new
/// session), so the larger of the two is the true one, and the floor mark is
/// set if either says so.
pub fn apply_to(cost: TranscriptCost, usage: &mut crate::AgentUsage) {
    usage.cost_usd = usage.cost_usd.max(cost.cost_usd());
    usage.cost_partial |= cost.cost_partial;
}

/// Project a live agent event onto the transcript record to persist, if any.
/// The write side of the sub-agent transcript: keeps tool args and results
/// intact. Bulky bookkeeping (`Usage`, `History`) and non-transcript signals
/// (`TurnDone`, `TodoUpdated`) are dropped. A retry is kept as
/// [`Record::Retry`]: no entry of its own, but the boundary the blocks it broke
/// off ended at, stamped with the instant it was written — the time the live
/// fold settles the thought it interrupted at.
///
/// A free function rather than a `Record` method because it names
/// [`crate::AgentEvent`], which stays in `hrdr-agent`.
pub fn from_event(ev: &crate::AgentEvent) -> Option<Record> {
    use crate::AgentEvent;
    // A retry keeps a line of its own in the log — the marker the reply block
    // and the thought it broke off ended at — though it folds to no entry: a
    // transcript read back makes the same boundary the live one did. No
    // canonical stamp, so it takes no sequence number; its own `at_ms` carries
    // the instant it happened, which is what the fold settles against.
    if let AgentEvent::Retry(notice) = ev {
        return Some(Record::Retry {
            cause: notice.cause.clone(),
            delay_ms: u64::try_from(notice.delay.as_millis()).unwrap_or(u64::MAX),
            attempt: notice.attempt,
            max_attempts: notice.max_attempts,
            at_ms: crate::transcript::now_ms(),
        });
    }
    let body = match ev {
        AgentEvent::Reasoning(t) => hrdr_transcript::EventBody::Reasoning(t.clone()),
        AgentEvent::Text(t) => hrdr_transcript::EventBody::Text(t.clone()),
        AgentEvent::ToolStart { id, name, args } => hrdr_transcript::EventBody::ToolStart {
            id: id.clone(),
            name: name.clone(),
            args: args.clone(),
        },
        AgentEvent::ToolOutput { id, chunk } => hrdr_transcript::EventBody::ToolOutput {
            id: id.clone(),
            chunk: chunk.clone(),
        },
        AgentEvent::ToolEnd {
            id,
            name,
            result,
            ok,
        } => hrdr_transcript::EventBody::ToolEnd {
            id: id.clone(),
            name: name.clone(),
            result: result.clone(),
            ok: *ok,
        },
        AgentEvent::Notice(n) => hrdr_transcript::EventBody::Notice(n.clone()),
        AgentEvent::PeerDelivered { sender, text } => hrdr_transcript::EventBody::PeerDelivered {
            sender: sender.clone(),
            text: text.clone(),
        },
        AgentEvent::PeerRelayed { from, to, text } => hrdr_transcript::EventBody::PeerRelayed {
            from: from.clone(),
            to: to.clone(),
            text: text.clone(),
        },
        AgentEvent::Steered(s) => hrdr_transcript::EventBody::Steered(s.clone()),
        AgentEvent::Usage { .. }
        | AgentEvent::Quota(_)
        | AgentEvent::History(_)
        | AgentEvent::TodoUpdated(_)
        | AgentEvent::Retry(_)
        | AgentEvent::TurnDone => return None,
    };
    Some(record_from_body(&body))
}

/// Project a canonical transcript event body onto the [`Record`] a durable JSONL
/// log stores for it.
pub(crate) fn record_from_body(body: &hrdr_transcript::EventBody) -> Record {
    use hrdr_transcript::EventBody;
    match body {
        EventBody::Reasoning(text) => Record::Reasoning { text: text.clone() },
        EventBody::Text(text) => Record::Text {
            chunk: text.clone(),
        },
        EventBody::ToolStart { id, name, args } => Record::ToolStart {
            id: id.clone(),
            name: name.clone(),
            args: args.clone(),
        },
        EventBody::ToolOutput { id, chunk } => Record::ToolOutput {
            id: id.clone(),
            chunk: chunk.clone(),
        },
        EventBody::ToolEnd {
            id,
            name,
            result,
            ok,
        } => Record::ToolEnd {
            id: id.clone(),
            name: name.clone(),
            result: result.clone(),
            ok: *ok,
        },
        EventBody::Notice(msg) => Record::Notice { msg: msg.clone() },
        EventBody::PeerDelivered { sender, text } => Record::PeerDelivered {
            sender: sender.clone(),
            text: text.clone(),
        },
        EventBody::PeerRelayed { from, to, text } => Record::PeerRelayed {
            from: from.clone(),
            to: to.clone(),
            text: text.clone(),
        },
        EventBody::Steered(text) => Record::Steered {
            text: text.clone(),
            attachments: Vec::new(),
        },
    }
}

/// How much coalesced delta payload buys a line of its own. A streamed delta is
/// a few bytes behind the JSON framing plus a `write(2)`, so writing one
/// per token spends most of the file and nearly all of the syscalls on framing.
/// At this size the framing is noise, and a crash can lose at most this much
/// streamed prose.
const COALESCE_BYTES: usize = 512;

/// How long one line may go on taking deltas, counted from its first. The size
/// threshold alone is a *token* bound, and a slow model (or a long, quiet
/// reasoning burst) could keep one line open for minutes under it. With this cap
/// a line covers less than this much time, so its canonical `at_ms` is that
/// close to every delta in it, and a delta that follows a silence starts a new
/// line.
///
/// Not a timer: the age is checked when the next record arrives, so the last
/// deltas before a silence stay buffered until then, or until a
/// [`TranscriptLog::flush`].
const COALESCE_AGE: Duration = Duration::from_millis(500);

/// Most UTF-8 bytes of tool payload (`ToolStart.args`, `ToolEnd.result`) one
/// transcript line carries. A larger payload is written as its record plus the
/// continuation records that carry the rest
/// ([`hrdr_transcript::split_tool_payload`]), which the fold rejoins
/// ([`hrdr_transcript::fold_lines`]), so the whole payload still reads back:
/// no single line grows with a tool's output, and a reader that carries record
/// lines over a bounded frame can carry any one of them. A byte that needs
/// escaping in JSON takes at most six bytes there, so even a payload of control
/// characters keeps its line inside the hub wire's per-event budget.
const TOOL_PAYLOAD_LINE_MAX_BYTES: usize = 32 * 1024;

/// An open append-only transcript file for one sub-agent run.
pub struct TranscriptLog {
    file: File,
    path: std::path::PathBuf,
    /// The file's byte length as this handle has written it — the rollback
    /// point for a torn append. Tracked instead of `fstat`ed per record: only
    /// this handle appends, so the length is the open length plus every
    /// successful line, and a partial write rolls back to the last boundary.
    len: u64,
    /// The file ends **mid-record**: a previous append got a partial write that
    /// could not be rolled back, or the file we opened already ended without a
    /// newline (a torn tail left by an earlier process). The next record is
    /// prefixed with `\n` so the fragment stays one broken line instead of
    /// swallowing the next record too. See [`Self::write_stamped`].
    torn: bool,
    /// The streamed record still accumulating deltas, not yet on disk.
    pending: Option<Pending>,
    /// The highest canonical sequence persisted in the file, scanned when the
    /// log is opened for append and kept up to date as stamped lines land.
    highest_seq: Option<u64>,
}

/// A streamed record that is still accumulating deltas.
struct Pending {
    /// Held as a `Record` rather than a loose string so the flush cannot
    /// mislabel it.
    record: Record,
    /// The first delta's canonical stamp; coalesced deltas keep it.
    stamp: Option<crate::EventStamp>,
    /// When the first delta arrived, for the [`COALESCE_AGE`] cap: monotonic,
    /// which `stamp` is not.
    opened_at: Instant,
}

impl TranscriptLog {
    /// The transcript file's path, so a caller can point a reader at it later.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The highest canonical `seq` persisted in the log, scanned when the log
    /// was opened (and kept up to date as stamped lines land). `None` for a
    /// fresh or legacy-only file. A continuation seeds its agent's stamp source
    /// above this so new events never reuse a persisted sequence.
    pub fn highest_seq(&self) -> Option<u64> {
        self.highest_seq
    }
}

impl TranscriptLog {
    /// Create `dir/<id>.jsonl` for one run, creating `dir` if needed.
    ///
    /// **Exclusive.** A run owns its file outright: if `id` is already taken this
    /// returns [`std::io::ErrorKind::AlreadyExists`] so the caller can pick the
    /// next id (see `mint_subagent_run` in `delegation/child_transcript.rs`). Opening in plain
    /// append mode would be wrong — the transcript dir is keyed by *session id*
    /// and so survives a resume, and it can hold a run the session file never
    /// recorded (a crash before the save), whose number the resumed counter may
    /// hand out again; appending would put a fresh run onto that run's file.
    /// That yields a file with two `Start`s and two `End`s, and makes an orphan
    /// check report a genuinely orphaned run as complete — defeating the whole
    /// point of the log.
    pub fn create(dir: &Path, id: &str) -> std::io::Result<Self> {
        // The transcript holds the sub-agent's full prompt and output. Keep the
        // directory owner-only; the file inherits protection from it.
        crate::auth::create_dir_owner_only(dir)?;
        // Owner-only too, not just the directory: a transcript is a verbatim
        // prompt/output log ([`hrdr_llm::owner_only_options`] documents what that
        // buys on each platform).
        let mut opts = hrdr_llm::owner_only_options();
        opts.create_new(true).append(true);
        let path = dir.join(format!("{id}.jsonl"));
        if compressed_transcript_path(&path).exists() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("compressed transcript already exists for {id}"),
            ));
        }
        let file = opts.open(&path)?;
        Ok(Self {
            file,
            path,
            // Exclusively created: the file is empty, so it starts on a boundary.
            len: 0,
            torn: false,
            pending: None,
            highest_seq: None,
        })
    }

    /// Open `path` for appending, creating it (and its parent dirs) if absent.
    ///
    /// **Non-exclusive**, unlike [`create`](Self::create): the main agent's
    /// transcript has a *stable* id across resumes — the file survives with the
    /// session and the process reattaches to it — so a resumed session must
    /// continue appending to its existing jsonl, not refuse it. (A sub-agent's
    /// run gets a new id per spawn, and owns its file outright.) The existing
    /// records stay put; new events land after them, and a later
    /// [`read_transcript`] folds old and new together in order.
    pub fn append(path: &Path) -> std::io::Result<Self> {
        if let Some(parent) = path.parent() {
            // The transcript holds the agent's full prompt and output; keep its
            // directory owner-only (the file inherits from the mode below).
            crate::auth::create_dir_owner_only(parent)?;
        }
        // If retention compressed this transcript to `<path>.zst` and the
        // plaintext copy is gone, atomically decompress it back into place
        // before opening for append. On any decode/IO failure the `.zst` stays
        // intact and we return `Err` rather than silently starting an empty
        // transcript.
        if !path.exists() {
            let zst = compressed_transcript_path(path);
            if zst.exists() {
                decompress_zst_to_path(&zst, path)?;
            }
        }
        // Same owner-only policy as [`create`](Self::create) — see
        // [`hrdr_llm::owner_only_options`].
        let mut opts = hrdr_llm::owner_only_options();
        opts.create(true).append(true);
        let file = opts.open(path)?;
        let len = file.metadata().map(|m| m.len()).unwrap_or(0);
        // A file that does not end in a newline was cut mid-record (a crash
        // or a full disk during an earlier append). Resuming onto it must not
        // glue this session's first record onto that fragment. Read through a
        // separate handle (`file` is append/write-only); an unreadable or
        // absent file counts as not torn — a fresh file starts on a boundary.
        let torn = File::open(path)
            .and_then(|mut f| crate::trust::ends_mid_line(&mut f))
            .unwrap_or(false);
        // Scan the persisted lines for the highest canonical sequence, so a
        // resumed or continued agent can seed its stamp source above it. A
        // torn line is skipped by `max_line_seq`; a legacy file yields `None`.
        let highest_seq = text_lines(path).and_then(hrdr_transcript::max_line_seq);
        Ok(Self {
            file,
            path: path.to_path_buf(),
            len,
            torn,
            pending: None,
            highest_seq,
        })
    }

    /// Record a canonical event with its stamp. The line keeps the first
    /// delta's stamp when deltas coalesce. A streamed delta joins the open line
    /// instead of costing a `write(2)` of its own; everything else lands
    /// immediately, after whatever was buffered, so the file order is always
    /// the call order.
    ///
    /// The buffer ends — and the line lands — at whichever comes first:
    ///
    /// * **A boundary.** Any record [`merge`] rejects: a different delta kind
    ///   (reasoning giving way to output), another tool's output, or a
    ///   non-streaming record at all (`ToolStart`/`ToolEnd`/`Notice`/`End`, …).
    ///   These are exactly the points a reader distinguishes, so no coalescing
    ///   can ever blur one.
    /// * **[`COALESCE_BYTES`] of payload**, so a long stream still lands in
    ///   pieces rather than as one enormous line at the end.
    /// * **[`COALESCE_AGE`]**, checked when the next record arrives: an open line
    ///   that old lands without it, and a delta opens a line of its own.
    /// * **[`Self::flush`]**, which the owner calls at a turn boundary, and
    ///   `Drop` calls for a writer that is abandoned mid-stream.
    ///
    /// A crash inside the window loses the buffered deltas — less than
    /// [`COALESCE_BYTES`] of payload, and only ever streamed prose: a tool's
    /// `args` and its `result` ride on non-streaming records, and `ToolEnd`
    /// restates the whole result that the `ToolOutput` deltas were
    /// progressively building.
    pub fn write_stamped(&mut self, rec: &Record, stamp: crate::EventStamp) {
        // A retry folds to no row and carries its own `at_ms` inside the
        // record, so a line stamp beside it would put a second `at_ms` key on
        // one line.
        #[cfg(any(debug_assertions, test))]
        debug_assert!(
            !matches!(rec, Record::Retry { .. }),
            "a retry is a framing record and takes no canonical stamp"
        );
        self.write_timed(rec, Some(stamp), Instant::now());
    }

    /// Record a framing record (`Start`, `Error`, `End`, `Cost`, `Retry`) with
    /// no canonical stamp: the line carries neither `seq` nor `at_ms`, and the
    /// record's own `ts` says when the agent acted — or, for a `Retry`, its own
    /// `at_ms`.
    pub fn write_framing(&mut self, rec: &Record) {
        #[cfg(any(debug_assertions, test))]
        debug_assert!(
            is_framing_record(rec),
            "framing writer received a canonical transcript record"
        );
        self.write_timed(rec, None, Instant::now());
    }

    /// Defensive fallback for a canonical event that reached the log without a
    /// stamp: write the record with no stamp rather than inventing one.
    pub(crate) fn write_unstamped_fallback(&mut self, rec: &Record) {
        self.write_timed(rec, None, Instant::now());
    }

    /// Land a record with its canonical stamp at `now` on the monotonic clock.
    fn write_timed(&mut self, rec: &Record, stamp: Option<crate::EventStamp>, now: Instant) {
        // Too old to take more: checked before the merge, so that a delta after
        // a silence gets a line, and a stamp, of its own.
        if self
            .pending
            .as_ref()
            .is_some_and(|open| now.duration_since(open.opened_at) >= COALESCE_AGE)
        {
            self.flush();
        }
        // Same stream as the open line: append and stay buffered, unless this
        // delta fills it. The line keeps its first delta's stamp.
        if let Some(open) = self.pending.as_mut()
            && merge(&mut open.record, rec)
        {
            if delta_len(&open.record).is_some_and(|n| n >= COALESCE_BYTES) {
                self.flush();
            }
            return;
        }
        // A boundary: the buffered line goes out first, so `rec` cannot overtake
        // the deltas that preceded it.
        self.flush();
        // A delta that is already worth a line of its own opens no buffer: it
        // amortizes its own framing, and buffering it would only delay it (and
        // copy it) waiting for a partner it does not need.
        if delta_len(rec).is_some_and(|n| n < COALESCE_BYTES) {
            self.pending = Some(Pending {
                record: rec.clone(),
                stamp,
                opened_at: now,
            });
            return;
        }
        self.append_line(rec, stamp);
    }

    /// Land the buffered deltas, if any. Idempotent, and the boundary an owner
    /// asserts by hand: the end of a turn, where the next event may be minutes
    /// away and the on-disk transcript is what a resume folds back.
    pub fn flush(&mut self) {
        if let Some(open) = self.pending.take() {
            self.append_line(&open.record, open.stamp);
        }
    }

    /// Append one record as **one whole line** and flush. All errors are
    /// swallowed: a failed transcript write must never break the agent's run.
    ///
    /// A torn line loses two records, not one — the fragment and whatever gets
    /// appended after it — and makes the whole line unparsable, so the guarantee
    /// here is that a record either lands in full or leaves no trace:
    ///
    /// * The record is serialized into a single buffer *including* its trailing
    ///   newline and written with one [`append_all`] loop — never a `write!` per
    ///   field, never a flush that could split it.
    /// * A partial write (the real case seen in the wild: `ENOSPC` with 21 bytes
    ///   of a `Reasoning` record on disk, the next record appended straight onto
    ///   the fragment) is **rolled back** to the pre-write length, so the file
    ///   still ends on a record boundary. Only this handle appends to the file,
    ///   under the `Mutex` its owner holds, so the truncated tail can only ever
    ///   be our own partial bytes.
    /// * If even the rollback fails, [`Self::torn`] is set and the next record
    ///   opens with a newline — the damage stays confined to one line, which
    ///   [`read_transcript`] skips.
    ///
    /// A tool payload larger than [`TOOL_PAYLOAD_LINE_MAX_BYTES`] is written as
    /// its record plus the continuation records holding the rest, in the same
    /// one write: the head line carries the record's canonical stamp and a
    /// continuation line carries none, and a partial write rolls the whole
    /// group back together.
    fn append_line(&mut self, record: &Record, stamp: Option<crate::EventStamp>) {
        let mut buf = String::new();
        if self.torn {
            buf.push('\n');
        }
        for (index, part) in
            hrdr_transcript::split_tool_payload(record, TOOL_PAYLOAD_LINE_MAX_BYTES)
                .iter()
                .enumerate()
        {
            let line = match stamp {
                Some(stamp) if index == 0 => Line::stamped(part.as_ref(), stamp.seq, stamp.at_ms),
                _ => Line::framing(part.as_ref()),
            };
            let Ok(json) = serde_json::to_string(&line) else {
                return;
            };
            buf.push_str(&json);
            buf.push('\n');
        }
        // The record boundary to roll back to if this append tears.
        let before = self.len;
        match append_all(&mut self.file, buf.as_bytes()) {
            Ok(()) => {
                self.torn = false;
                self.len += buf.len() as u64;
                if let Some(stamp) = stamp {
                    self.highest_seq =
                        Some(self.highest_seq.map_or(stamp.seq, |h| h.max(stamp.seq)));
                }
            }
            // Nothing reached the disk: the file is untouched, so it is exactly as
            // torn (or not) as it was before.
            Err(0) => {}
            Err(_partial) => {
                let rolled = self.file.set_len(before).is_ok();
                if !rolled {
                    self.torn = true;
                }
            }
        }
        let _ = self.file.flush();
    }
}

/// Whether `rec` is a framing or boundary record (`Start`, `Error`, `End`,
/// `Cost`, `Retry`) rather than a canonical transcript event. `Start` folds to
/// the opening prompt on read, but it is written by the framing path beside
/// `End`; a `Retry` folds to the boundary the stream broke off at
/// ([`hrdr_transcript::apply_retry_boundary`]).
#[cfg(any(debug_assertions, test))]
fn is_framing_record(rec: &Record) -> bool {
    rec.is_framing()
}

/// A writer that goes away mid-stream still owes its buffered deltas to the
/// file: a sub-agent whose run ends, a session switch that detaches the main
/// agent's writer, a cancelled task whose registry entry is pruned. Without this
/// the last partial line of every run would be dropped on the floor.
impl Drop for TranscriptLog {
    fn drop(&mut self) {
        self.flush();
    }
}

/// [`Write::write_all`], but reporting how many bytes made it out when it fails.
/// `write_all` collapses that to a bare error, and rolling a partial record back
/// needs to know whether anything landed at all.
fn append_all(w: &mut impl Write, buf: &[u8]) -> Result<(), usize> {
    let mut done = 0;
    while done < buf.len() {
        match w.write(&buf[done..]) {
            // A zero-length write makes no progress; treat it as a stalled write
            // rather than spinning forever.
            Ok(0) => return Err(done),
            Ok(n) => done += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(done),
        }
    }
    Ok(())
}

/// Return `<path>.zst` (appending `.zst` to the filename, e.g. `foo.jsonl` -> `foo.jsonl.zst`).
pub(crate) fn compressed_transcript_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".zst");
    PathBuf::from(os)
}

fn is_zst_path(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()) == Some("zst")
}

/// Resolve a transcript path, preferring the plaintext `path` if it exists and
/// falling back to `<path>.zst` if retention compressed it.
pub fn resolve_transcript_path(path: &Path) -> Option<PathBuf> {
    if path.exists() {
        return Some(path.to_path_buf());
    }
    let zst = compressed_transcript_path(path);
    if zst.exists() {
        return Some(zst);
    }
    None
}

static DECOMPRESS_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Atomically decompress `zst_path` into `target_path` (capped at
/// [`crate::session::MAX_SESSION_FILE_BYTES`]), then remove `zst_path`.
///
/// Writes to a sibling owner-only temp file first, flushes/syncs, renames into
/// place, and only then removes `zst_path`. Any decode or I/O failure cleans up
/// the temp file and leaves `zst_path` untouched.
fn decompress_zst_to_path(zst_path: &Path, target_path: &Path) -> std::io::Result<()> {
    let src = File::open(zst_path)?;
    let dec = zstd::stream::read::Decoder::new(src)?;
    let parent = target_path.parent().unwrap_or_else(|| Path::new("."));
    let stem = target_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("transcript");
    let seq = DECOMPRESS_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{stem}.{}.{seq}.tmp", std::process::id()));

    let mut tmp_opts = hrdr_llm::owner_only_options();
    tmp_opts.create_new(true).write(true);
    let mut tmp = tmp_opts.open(&tmp_path)?;

    let copy_res = (|| -> std::io::Result<()> {
        let mut limited = dec.take(crate::session::MAX_SESSION_FILE_BYTES + 1);
        let written = std::io::copy(&mut limited, &mut tmp)?;
        if written > crate::session::MAX_SESSION_FILE_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "decompressed transcript exceeds size limit",
            ));
        }
        tmp.flush()?;
        tmp.sync_all()?;
        Ok(())
    })();
    drop(tmp);
    if let Err(e) = copy_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp_path, target_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    // Best-effort cleanup: `target_path` is durably in place and
    // `resolve_transcript_path` prefers plaintext, so a transient Windows
    // sharing violation or `NotFound` must not fail the append after
    // decompression already succeeded.
    let _ = std::fs::remove_file(zst_path);
    Ok(())
}

/// Retention metadata scanned from a transcript file (`.jsonl` or `.jsonl.zst`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TranscriptRetentionInfo {
    /// Latest non-zero interaction timestamp recorded in the file, if any.
    pub last_ts: Option<u64>,
    /// Whether a terminal [`Record::End`] was seen in the file.
    pub has_end: bool,
}

/// Scan a transcript file (`.jsonl` or `.jsonl.zst`) for retention decisions.
///
/// Parses records best-effort, tracking the latest non-zero interaction
/// timestamp (`last_ts`) and whether any [`Record::End`] was seen (`has_end`).
/// Returns `None` if the file cannot be opened.
pub(crate) fn inspect_transcript_retention(path: &Path) -> Option<TranscriptRetentionInfo> {
    let lines = text_lines(path)?;
    let mut last_ts: Option<u64> = None;
    let mut has_end = false;
    for line in lines {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(rec) = serde_json::from_str::<Record>(&line) else {
            continue;
        };
        if let Some(ts) = rec.timestamp() {
            last_ts = Some(last_ts.map_or(ts, |prev| prev.max(ts)));
        }
        if matches!(rec, Record::End { .. }) {
            has_end = true;
        }
    }
    Some(TranscriptRetentionInfo { last_ts, has_end })
}

/// Every parsable [`Record`] in a transcript (`.jsonl` or `.jsonl.zst`), in
/// order. A torn or malformed line is skipped rather than truncating the rest,
/// matching [`fold_lines`]'s tolerance. The continuation records a large tool
/// payload was split into are rejoined onto the record they continue, so a
/// caller holding the records gets one per event whatever the file holds.
pub(crate) fn read_records(path: &Path) -> std::io::Result<Vec<Record>> {
    let lines = text_lines_result(path)?;
    let records = lines
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str::<Record>(&line).ok())
        .map(|record| (record, ()));
    Ok(hrdr_transcript::rejoin_continuations(records)
        .filter_map(Result::ok)
        .map(|(record, ())| record)
        .collect())
}

/// A transcript's lines, as decoded text, in order.
///
/// Splits on `\n` over **bytes** rather than using [`BufRead::lines`]: `lines()`
/// yields `Err` for a line that is not valid UTF-8, and the `map_while(ok)` every
/// reader here uses would then silently drop the ENTIRE rest of the file. A torn
/// write can cut a multi-byte character in half (an interrupted append is not
/// character-aligned), so one damaged line must not be able to truncate a resumed
/// transcript. Decoded lossily and left for the caller to parse-or-skip.
///
/// Transparently decodes `.zst` transcripts; the
/// [`crate::session::MAX_SESSION_FILE_BYTES`] cap applies to the **decompressed**
/// bytes — the same cap the session `.json` load applies — so a transcript past
/// the cap folds only its first 100 MiB. A file that large is pathological, and
/// a partial resume beats unbounded memory.
fn text_lines_from_reader<R: Read>(reader: R, max_bytes: u64) -> impl Iterator<Item = String> {
    BufReader::new(reader)
        .take(max_bytes.saturating_add(1))
        .split(b'\n')
        .map_while(Result::ok)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
}

fn text_lines(path: &Path) -> Option<impl Iterator<Item = String>> {
    text_lines_result(path).ok()
}

fn text_lines_result(path: &Path) -> std::io::Result<impl Iterator<Item = String>> {
    let file = File::open(path)?;
    let reader: Box<dyn Read> = if is_zst_path(path) {
        Box::new(zstd::stream::read::Decoder::new(file)?)
    } else {
        Box::new(file)
    };
    Ok(text_lines_from_reader(
        reader,
        crate::session::MAX_SESSION_FILE_BYTES,
    ))
}

/// Default number of newest turns decoded synchronously on a tail-first
/// session resume before older history is backfilled in the background.
pub const DEFAULT_TAIL_RESUME_TURNS: usize = 8;

/// Chunk size used when scanning a JSONL transcript backward from EOF for
/// `Record::Steered` user-turn boundaries (and `Record::Cost` lines).
const REVERSE_READ_CHUNK_BYTES: usize = 64 * 1024;

/// Result of a tail-first transcript read: the folded entries for the newest
/// turns plus the exact byte offset where the skipped older prefix ends (`0`
/// when the entire file was already folded).
#[derive(Debug, Clone)]
pub struct TailTranscriptLoad {
    pub entries: Vec<crate::Entry>,
    pub prefix_end_offset: u64,
    /// The session's spend as the read found it: the last `Record::Cost` in the
    /// folded tail, or, when the tail holds none, the last one within
    /// `LAST_COST_SCAN_BYTES` before `prefix_end_offset`.
    pub cost: Option<TranscriptCost>,
}

/// Whether `line` is a main-session user-turn boundary: a `Record::Steered`
/// record. `Record::Start` remains sub-agent run framing, not a main turn.
fn is_turn_boundary_line(line: &[u8]) -> bool {
    if line.is_empty() {
        return false;
    }
    let Ok(s) = std::str::from_utf8(line) else {
        return false;
    };
    // Fast pre-filter before full JSON deserialization: every `Record::Steered`
    // carries `"t":"steered"` (or `"t": "steered"`).
    if !s.contains("\"steered\"") {
        return false;
    }
    matches!(
        serde_json::from_str::<Record>(s),
        Ok(Record::Steered { .. })
    )
}

/// Read the newest `target_turns` turns from an uncompressed `.jsonl`
/// transcript by scanning backward in `REVERSE_READ_CHUNK_BYTES` chunks for
/// `Record::Steered` user-turn boundaries, then folding
/// `prefix_end_offset..file_len` through the same
/// [`hrdr_transcript::apply_event`] reducer as `read_transcript` (while
/// `Record::Start` remains sub-agent run framing).
///
/// When fewer than `target_turns` `Steered` records exist (or none are found),
/// `prefix_end_offset` is `0` and the entire file is folded.
pub fn read_transcript_tail(
    path: &Path,
    target_turns: usize,
) -> std::io::Result<TailTranscriptLoad> {
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    let (entries, prefix_end_offset, cost) = if target_turns == 0 {
        (Vec::new(), file_len, None)
    } else {
        let mut found_boundaries = 0usize;
        let mut tail_start_offset: Option<u64> = None;
        visit_lines_rev(&mut file, 0, file_len, |line_start, line| {
            if is_turn_boundary_line(line) {
                found_boundaries += 1;
                if found_boundaries >= target_turns {
                    tail_start_offset = Some(line_start);
                    return true;
                }
            }
            false
        })?;
        let prefix_end_offset = tail_start_offset.unwrap_or(0);
        file.seek(SeekFrom::Start(prefix_end_offset))?;
        let lines = text_lines_from_reader(&mut file, crate::session::MAX_SESSION_FILE_BYTES);
        let (entries, _, cost) = fold_lines(lines, jiff::Timestamp::now());
        (entries, prefix_end_offset, cost)
    };
    // The total is the last `cost` line in the folded tail; when the folded
    // tail has none, `last_cost_before` scans within `LAST_COST_SCAN_BYTES`
    // before `prefix_end_offset` instead of folding the skipped prefix.
    let cost = match cost {
        Some(cost) => Some(cost),
        None => last_cost_before(&mut file, prefix_end_offset)?,
    };
    Ok(TailTranscriptLoad {
        entries,
        prefix_end_offset,
        cost,
    })
}

/// Visit the lines of `file[start..end]` from the last to the first, each with
/// the byte offset it starts at, until `f` returns `true`. Reads backward in
/// [`REVERSE_READ_CHUNK_BYTES`] chunks, so a visit that stops near the end
/// never reads the rest, and never reads below `start`.
///
/// When `start > 0` the bytes at `start` may be the middle of a line cut by
/// the lower bound, so that first partial line is not passed to `f` (only
/// `start == 0`, the file's real beginning, passes its first line). A single
/// line longer than [`crate::session::MAX_SESSION_FILE_BYTES`] ends the visit
/// there.
fn visit_lines_rev(
    file: &mut File,
    start: u64,
    end: u64,
    mut f: impl FnMut(u64, &[u8]) -> bool,
) -> std::io::Result<()> {
    let mut pos = end;
    let mut carry: Vec<u8> = Vec::new();
    while pos > start {
        let chunk_start = pos
            .saturating_sub(REVERSE_READ_CHUNK_BYTES as u64)
            .max(start);
        let chunk_len = (pos - chunk_start) as usize;
        let mut buf = vec![0u8; chunk_len];
        file.seek(SeekFrom::Start(chunk_start))?;
        file.read_exact(&mut buf)?;
        buf.append(&mut carry);

        let mut line_end = buf.len();
        for i in (0..buf.len()).rev() {
            if buf[i] == b'\n' {
                let line_start = i + 1;
                if f(chunk_start + line_start as u64, &buf[line_start..line_end]) {
                    return Ok(());
                }
                line_end = i;
            }
        }

        if chunk_start == start {
            if start == 0 {
                f(0, &buf[..line_end]);
            }
            return Ok(());
        }
        if line_end as u64 > crate::session::MAX_SESSION_FILE_BYTES {
            return Ok(());
        }
        carry.extend_from_slice(&buf[..line_end]);
        pos = chunk_start;
    }
    Ok(())
}

/// How far back [`last_cost_before`] looks for a `cost` line. A tail-first
/// resume reads the newest turns from the end; walking the whole skipped prefix
/// backward on every resume whose tail has no `cost` line would cost linear in
/// the transcript's length. Per-turn checkpoints (a `Record::Cost` after each
/// `Record::Steered` on the session's own agent) keep the needed line recent,
/// and this bounds the fallback for older logs that hold no checkpoint.
const LAST_COST_SCAN_BYTES: u64 = 1024 * 1024;

/// The last [`Record::Cost`] in `file[..end]`, reading backward at most
/// [`LAST_COST_SCAN_BYTES`] (see [`last_cost_before_within`]).
fn last_cost_before(file: &mut File, end: u64) -> std::io::Result<Option<TranscriptCost>> {
    last_cost_before_within(file, end, LAST_COST_SCAN_BYTES)
}

/// The last [`Record::Cost`] in `file[start..end]`, reading backward from `end`
/// at most `max_bytes` (never below byte 0). A line cut by that lower bound is
/// ignored, since its fragment is not a whole record.
fn last_cost_before_within(
    file: &mut File,
    end: u64,
    max_bytes: u64,
) -> std::io::Result<Option<TranscriptCost>> {
    let start = end.saturating_sub(max_bytes);
    let mut cost = None;
    visit_lines_rev(file, start, end, |_, line| {
        // Cheap pre-filter before the parse: a cost line's tag is `"cost"`,
        // which a JSON string holding that word would have escaped.
        if !line.windows(6).any(|w| w == b"\"cost\"") {
            return false;
        }
        if let Ok(Record::Cost(c)) = serde_json::from_slice::<Record>(line) {
            cost = Some(c);
            return true;
        }
        false
    })?;
    Ok(cost)
}

/// Read and fold only the byte prefix `0..end_offset` of an uncompressed
/// `.jsonl` transcript through the same reducer as `read_transcript`.
pub fn read_transcript_prefix(path: &Path, end_offset: u64) -> std::io::Result<Vec<crate::Entry>> {
    if end_offset == 0 {
        return Ok(Vec::new());
    }
    let file = File::open(path)?;
    let bounded = file.take(end_offset);
    let lines = text_lines_from_reader(bounded, crate::session::MAX_SESSION_FILE_BYTES);
    Ok(fold_lines(lines, jiff::Timestamp::now()).0)
}

/// Read a sub-agent transcript file and fold it into a Vec<Entry> using the
/// SAME reducer as the main transcript, so the on-disk sub-agent record renders
/// identically (tool args + results intact). Best-effort: unparsable lines are skipped.
///
/// The MAIN agent's resume path ([`crate::Session::load_path`]) folds its session
/// jsonl through here too — the transcript is no longer embedded in the `.json`.
pub fn read_transcript(path: &Path) -> Vec<crate::Entry> {
    fold_transcript(path).0
}

/// [`read_transcript`] plus the session's spend as the file recorded it
/// ([`TranscriptCost`]) — what a session resume reads, so a total the snapshot
/// missed comes back with the history.
pub(crate) fn read_transcript_with_cost(
    path: &Path,
) -> (Vec<crate::Entry>, Option<TranscriptCost>) {
    let Some(lines) = text_lines(path) else {
        return (Vec::new(), None);
    };
    let (entries, _, cost) = fold_lines(lines, jiff::Timestamp::now());
    (entries, cost)
}

/// [`read_transcript`] plus how many non-empty lines had to be skipped because
/// they did not parse (a line torn by a full disk or a crash mid-append). Every
/// intact record before AND after the damage still folds: a resumed transcript is
/// never truncated by one bad line. The count is not logged — it exists so a
/// caller (and the tests) can see salvage happened.
fn fold_transcript(path: &Path) -> (Vec<crate::Entry>, usize) {
    let Some(lines) = text_lines(path) else {
        return (Vec::new(), 0);
    };
    let (entries, skipped, _) = fold_lines(lines, jiff::Timestamp::now());
    (entries, skipped)
}

#[cfg(feature = "fuzzing")]
pub(crate) fn fuzz_record_line(line: &str) {
    if let Ok(rec) = serde_json::from_str::<Record>(line) {
        let reencoded = serde_json::to_string(&rec).expect("Record must serialize back to JSON");
        assert_eq!(
            serde_json::from_str::<Record>(&reencoded).expect("re-encoded Record must deserialize"),
            rec
        );
        let _ = rec.as_transcript();
        let _ = rec.timestamp();
    }
}

#[cfg(feature = "fuzzing")]
pub(crate) fn fuzz_jsonl_bytes(bytes: &[u8], max_bytes: u64) {
    let _ = fold_lines(
        text_lines_from_reader(std::io::Cursor::new(bytes), max_bytes),
        jiff::Timestamp::UNIX_EPOCH,
    );
}

#[cfg(feature = "fuzzing")]
pub(crate) fn fuzz_zst_bytes(bytes: &[u8], max_bytes: u64) {
    if let Ok(dec) = zstd::stream::read::Decoder::new(std::io::Cursor::new(bytes)) {
        let _ = fold_lines(
            text_lines_from_reader(dec, max_bytes),
            jiff::Timestamp::UNIX_EPOCH,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AgentEvent;
    use std::sync::Arc;

    /// Folded kinds with `Reasoning::took_ms` normalised: a closed reasoning
    /// block derives its duration from the event stamps, so two folds of one
    /// stream can differ there. Compare that a duration was recorded, not the
    /// milliseconds.
    fn normalised_kinds<'a>(
        entries: impl IntoIterator<Item = &'a crate::Entry>,
    ) -> Vec<crate::EntryKind> {
        entries
            .into_iter()
            .map(|e| match &e.kind {
                crate::EntryKind::Reasoning { text, took_ms } => crate::EntryKind::Reasoning {
                    text: text.clone(),
                    took_ms: took_ms.map(|_| 0),
                },
                kind => kind.clone(),
            })
            .collect()
    }

    /// Folded kinds with a reasoning block's `took_ms` dropped entirely: an
    /// unstamped legacy line carries no canonical stamp and folds `took_ms`
    /// `None`, while the live reducer stamps its events and measures the
    /// duration, so a fold of the log is compared with the event stream on
    /// content alone.
    fn kinds_ignoring_took_ms<'a>(
        entries: impl IntoIterator<Item = &'a crate::Entry>,
    ) -> Vec<crate::EntryKind> {
        entries
            .into_iter()
            .map(|e| match &e.kind {
                crate::EntryKind::Reasoning { text, .. } => crate::EntryKind::Reasoning {
                    text: text.clone(),
                    took_ms: None,
                },
                kind => kind.clone(),
            })
            .collect()
    }

    fn stamp(seq: u64, at_ms: i64) -> crate::EventStamp {
        crate::EventStamp { seq, at_ms }
    }

    #[test]
    fn write_appends_one_line_per_record() {
        let dir = tempfile::tempdir().unwrap();
        let mut t = TranscriptLog::create(dir.path(), "001-x").unwrap();
        t.write_framing(&Record::Start {
            model: "m".into(),
            label: "l".into(),
            prompt: "p".into(),
            ts: 0,
            attachments: Vec::new(),
        });
        t.write_stamped(
            &Record::Text {
                chunk: "hello".into(),
            },
            stamp(1, 1_700_000_000_000),
        );
        t.write_framing(&Record::End {
            status: EndStatus::Ok,
            bytes: 5,
            ts: 0,
        });
        let body = std::fs::read_to_string(dir.path().join("001-x.jsonl")).unwrap();
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(lines.len(), 3, "one line per record: {body:?}");
        for l in &lines {
            serde_json::from_str::<Record>(l).expect("each line is a standalone Record");
        }
        assert!(
            !lines[0].contains(r#""seq""#) && !lines[0].contains(r#""at_ms""#),
            "framing lines carry no canonical stamp: {}",
            lines[0]
        );
        assert!(
            lines[1].contains(r#""seq":1"#) && lines[1].contains(r#""at_ms":1700000000000"#),
            "event line carries its stamp: {}",
            lines[1]
        );
        assert!(
            !lines[2].contains(r#""seq""#) && !lines[2].contains(r#""at_ms""#),
            "framing lines carry no canonical stamp: {}",
            lines[2]
        );
    }

    /// The whole point of the complete projection: a tool call's args (the path
    /// it touched) and its result (the diff it produced) survive to disk and
    /// back, folded into an `EntryKind::Tool` by the SAME reducer as the main
    /// transcript.
    #[test]
    fn read_transcript_preserves_tool_args_and_result() {
        use crate::EntryKind;
        let dir = tempfile::tempdir().unwrap();
        let mut t = TranscriptLog::create(dir.path(), "003-edit").unwrap();
        let args = r#"{"path":"src/lib.rs"}"#;
        let result = "@@ -1 +1 @@\n-old line\n+new line";
        t.write_framing(&Record::Start {
            model: "m".into(),
            label: "edit-task".into(),
            prompt: "edit the file".into(),
            ts: 0,
            attachments: Vec::new(),
        });
        t.write_stamped(
            &Record::ToolStart {
                id: "call-1".into(),
                name: "edit".into(),
                args: args.into(),
            },
            stamp(1, 1_000),
        );
        t.write_stamped(
            &Record::ToolEnd {
                id: "call-1".into(),
                name: "edit".into(),
                result: result.into(),
                ok: true,
            },
            stamp(2, 1_100),
        );
        t.write_framing(&Record::End {
            status: EndStatus::Ok,
            bytes: 0,
            ts: 0,
        });

        let entries = read_transcript(&dir.path().join("003-edit.jsonl"));
        let tool = entries
            .iter()
            .find_map(|e| match &e.kind {
                EntryKind::Tool {
                    name,
                    args,
                    result,
                    ok,
                    ..
                } => Some((name.clone(), args.clone(), result.clone(), *ok)),
                _ => None,
            })
            .expect("a folded Tool entry");
        assert_eq!(tool.0, "edit");
        assert!(
            tool.1.contains("src/lib.rs"),
            "args (path) survive: {}",
            tool.1
        );
        assert!(
            tool.2.contains("new line"),
            "result (diff) survives: {}",
            tool.2
        );
        assert!(tool.3, "ok flag survives");
    }

    #[cfg(unix)]
    #[test]
    fn transcript_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("subagents");
        let _t = TranscriptLog::create(&root, "000-x").unwrap();
        let file_mode = std::fs::metadata(root.join("000-x.jsonl"))
            .unwrap()
            .permissions()
            .mode();
        let dir_mode = std::fs::metadata(&root).unwrap().permissions().mode();
        // The transcript carries the sub-agent's full prompt and output.
        assert_eq!(file_mode & 0o777, 0o600, "transcript must be 0600");
        assert_eq!(dir_mode & 0o777, 0o700, "transcript dir must be 0700");
    }

    /// A sub-agent transcript is a pure fold of the `AgentEvent` stream. This
    /// round-trips an event sequence (Steered + Text + ToolStart/ToolEnd) through
    /// disk and back, asserting the folded transcript reconstructs in log order
    /// with tool args and results intact.
    #[test]
    fn read_transcript_folds_an_event_stream_in_order() {
        use crate::{
            AgentEvent,
            EntryKind,
        };
        let dir = tempfile::tempdir().unwrap();
        let mut t = TranscriptLog::create(dir.path(), "004-main").unwrap();

        // Written order: user turn, assistant reply, a tool call (args + result).
        t.write_stamped(
            &from_event(&AgentEvent::Steered("audit the config".into())).unwrap(),
            stamp(1, 1_000),
        );
        t.write_stamped(
            &from_event(&AgentEvent::Text("looking now".into())).unwrap(),
            stamp(2, 1_100),
        );
        t.write_stamped(
            &from_event(&AgentEvent::ToolStart {
                id: "call-1".into(),
                name: "read".into(),
                args: r#"{"path":"config.toml"}"#.into(),
            })
            .unwrap(),
            stamp(3, 1_200),
        );
        t.write_stamped(
            &from_event(&AgentEvent::ToolEnd {
                id: "call-1".into(),
                name: "read".into(),
                result: "port = 8080".into(),
                ok: true,
            })
            .unwrap(),
            stamp(4, 1_300),
        );

        let entries = read_transcript(&dir.path().join("004-main.jsonl"));

        // The event-derived tool entry carries its args AND result.
        let tool = entries
            .iter()
            .find_map(|e| match &e.kind {
                EntryKind::Tool { args, result, .. } => Some((args.clone(), result.clone())),
                _ => None,
            })
            .expect("folded Tool entry present");
        assert!(
            tool.0.contains("config.toml"),
            "tool args survive: {}",
            tool.0
        );
        assert!(tool.1.contains("8080"), "tool result survives: {}", tool.1);

        // The assistant text folded from the event stream is present.
        assert!(
            entries
                .iter()
                .any(|e| matches!(&e.kind, EntryKind::Assistant(s) if s == "looking now")),
            "assistant text present"
        );

        // Overall ordering matches the written sequence.
        let kinds: Vec<&EntryKind> = entries.iter().map(|e| &e.kind).collect();
        assert!(
            matches!(kinds.as_slice(),
                [
                    EntryKind::User(u),
                    EntryKind::Assistant(_),
                    EntryKind::Tool { .. },
                ] if u == "audit the config"
            ),
            "reconstructed in log order: {kinds:?}"
        );
    }

    /// A retry keeps the reply it broke off apart from the reply the next
    /// attempt streams, across the disk: the log holds the partial, the retry
    /// and the restreamed reply, and reading it back folds two reply blocks —
    /// not the one glued block a missing boundary leaves, with the `closed`
    /// flag being process-local.
    #[test]
    fn a_retry_in_the_log_keeps_the_partial_and_the_restreamed_reply_apart() {
        use crate::{
            AgentEvent,
            EntryKind,
        };
        let dir = tempfile::tempdir().unwrap();
        let writer = std::sync::Arc::new(std::sync::Mutex::new(
            TranscriptLog::create(dir.path(), "004-retry").unwrap(),
        ));
        let source = crate::StampSource::new();
        let events = [
            source.stamp(AgentEvent::Steered("hello".into())),
            source.stamp(AgentEvent::Text("Half an ans".into())),
            source.stamp(AgentEvent::Retry(crate::RetryNotice {
                cause: "stream interrupted".to_string(),
                delay: std::time::Duration::from_secs(10),
                attempt: 2,
                max_attempts: 10,
            })),
            source.stamp(AgentEvent::Text("The whole answer".into())),
        ];
        // The route the registry writes a turn's events through.
        crate::registry::flush_transcript_events(&writer, &events);
        writer.lock().unwrap().flush();
        drop(writer);

        let entries = read_transcript(&dir.path().join("004-retry.jsonl"));
        let replies: Vec<String> = entries
            .iter()
            .filter_map(|e| match &e.kind {
                EntryKind::Assistant(s) => Some(s.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            replies,
            ["Half an ans", "The whole answer"],
            "read back as two blocks: {entries:#?}"
        );
        assert!(
            !entries
                .iter()
                .any(|e| matches!(&e.kind, EntryKind::System(_))),
            "the retry left no row of its own: {entries:#?}"
        );
    }

    /// A stream that broke off mid-thought ends that thought where the retry was
    /// announced: read back, the two attempts' thinking is two blocks, and the
    /// first one's `took_ms` stops at the retry instead of running through the
    /// 10s wait to the next attempt.
    #[test]
    fn a_retry_in_the_log_settles_the_thought_it_interrupted() {
        use crate::EntryKind;
        let dir = tempfile::tempdir().unwrap();
        let mut t = TranscriptLog::create(dir.path(), "005-retry-thought").unwrap();
        t.write_stamped(
            &Record::Reasoning {
                text: "weighing the options".into(),
            },
            stamp(1, 1_000),
        );
        // The stream broke off 500ms into the thought and waited 10s to retry.
        t.write_framing(&Record::Retry {
            cause: "stream interrupted".into(),
            delay_ms: 10_000,
            attempt: 2,
            max_attempts: 10,
            at_ms: 1_500,
        });
        t.write_stamped(
            &Record::Reasoning {
                text: "weighing them again".into(),
            },
            stamp(2, 11_500),
        );
        t.flush();
        drop(t);

        let entries = read_transcript(&dir.path().join("005-retry-thought.jsonl"));
        let thoughts: Vec<(&str, Option<u64>)> = entries
            .iter()
            .filter_map(|e| match &e.kind {
                EntryKind::Reasoning { text, took_ms } => Some((text.as_str(), *took_ms)),
                _ => None,
            })
            .collect();
        assert_eq!(
            thoughts,
            [
                ("weighing the options", Some(500)),
                ("weighing them again", None),
            ],
            "two thoughts, the first settled at the retry: {entries:#?}"
        );
    }

    /// The same boundary over the events the registry writes: the retry line
    /// carries the instant the agent announced it, so a reasoning/retry/reasoning
    /// run through `flush_transcript_events` reads back as two thoughts — the
    /// same two the live fold makes of those events, with the first one's
    /// thinking time ending at the retry and the second still open.
    #[test]
    fn a_streamed_retry_between_two_thoughts_keeps_them_apart_live_and_on_read() {
        use crate::{
            AgentEvent,
            EntryKind,
        };
        let dir = tempfile::tempdir().unwrap();
        let writer = std::sync::Arc::new(std::sync::Mutex::new(
            TranscriptLog::create(dir.path(), "006-retry-thought").unwrap(),
        ));
        let source = crate::StampSource::new();
        let events = [
            source.stamp(AgentEvent::Reasoning("weighing the options".into())),
            source.stamp(AgentEvent::Retry(crate::RetryNotice {
                cause: "stream interrupted".to_string(),
                delay: std::time::Duration::from_secs(600),
                attempt: 2,
                max_attempts: 10,
            })),
            source.stamp(AgentEvent::Reasoning("weighing them again".into())),
        ];
        crate::registry::flush_transcript_events(&writer, &events);
        writer.lock().unwrap().flush();
        drop(writer);

        let thoughts = |entries: &[crate::Entry]| -> Vec<(String, Option<u64>)> {
            entries
                .iter()
                .filter_map(|e| match &e.kind {
                    EntryKind::Reasoning { text, took_ms } => Some((text.clone(), *took_ms)),
                    _ => None,
                })
                .collect()
        };

        let on_disk = thoughts(&read_transcript(
            &dir.path().join("006-retry-thought.jsonl"),
        ));
        let mut live_entries = Vec::new();
        for ev in &events {
            crate::apply_event(&mut live_entries, ev);
        }
        let live = thoughts(&live_entries);

        for (fold, read) in [("on disk", &on_disk), ("live", &live)] {
            assert_eq!(
                read.iter()
                    .map(|(text, _)| text.as_str())
                    .collect::<Vec<_>>(),
                ["weighing the options", "weighing them again"],
                "{fold}: two thoughts, not one glued block"
            );
            let took = read[0]
                .1
                .unwrap_or_else(|| panic!("{fold}: the first thought settled at the retry"));
            assert!(
                took < 200_000,
                "{fold}: the first thought ends at the retry, not through its 600s wait: {took}ms"
            );
            assert_eq!(
                read[1].1, None,
                "{fold}: the second attempt's thought is still open"
            );
        }
    }

    /// A partial write must be *reported* as partial: `write_all` collapses "21
    /// bytes landed, then ENOSPC" into a bare error, and that is exactly the
    /// information the rollback needs.
    #[test]
    fn append_all_reports_how_many_bytes_landed_before_the_error() {
        /// Accepts `cap` bytes in total, then fails the way a full disk does.
        struct FullDisk {
            cap: usize,
            written: usize,
        }
        impl Write for FullDisk {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                let room = self.cap.saturating_sub(self.written);
                if room == 0 {
                    return Err(std::io::Error::other("No space left on device"));
                }
                let n = room.min(buf.len());
                self.written += n;
                Ok(n)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let mut disk = FullDisk {
            cap: 21,
            written: 0,
        };
        // The real shape of the corruption: 21 bytes of the record on disk.
        assert_eq!(
            append_all(&mut disk, b"{\"t\":\"reasoning\",\"text\":\"x\"}\n"),
            Err(21)
        );

        // Nothing accepted at all is `Err(0)` — the file is still on a boundary.
        let mut none = FullDisk { cap: 0, written: 0 };
        assert_eq!(append_all(&mut none, b"abc"), Err(0));

        // A writer with room takes the whole buffer.
        let mut ok = Vec::new();
        assert_eq!(append_all(&mut ok, b"abc\n"), Ok(()));
        assert_eq!(ok, b"abc\n");
    }

    /// A cost line is metadata, not transcript: it folds to no entry and does
    /// not split the text around it. The reader takes the last line, floor
    /// mark and all: the lines land in counter order, so the last is the total.
    #[test]
    fn a_transcript_cost_is_the_last_cost_line_and_folds_to_no_entry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let mut t = TranscriptLog::append(&path).unwrap();
        t.write_stamped(
            &Record::Text {
                chunk: "one ".into(),
            },
            stamp(1, 1_000),
        );
        t.write_framing(&Record::Cost(TranscriptCost::from_usd(0.5, false)));
        t.write_stamped(
            &Record::Text {
                chunk: "reply".into(),
            },
            stamp(2, 1_100),
        );
        t.write_framing(&Record::Cost(TranscriptCost::from_usd(0.75, true)));
        drop(t);

        let (entries, cost) = read_transcript_with_cost(&path);
        assert!(
            matches!(&entries[..], [e] if matches!(&e.kind, crate::EntryKind::Assistant(s) if s == "one reply")),
            "{entries:?}"
        );
        assert_eq!(cost, Some(TranscriptCost::from_usd(0.75, true)));
        assert_eq!(cost.unwrap().cost_usd(), 0.75);
        assert_eq!(read_transcript_tail(&path, 8).unwrap().cost, cost);
    }

    /// A torn final line is skipped on read, so the last intact cost line can
    /// be behind a snapshot saved after it: the loaded total is the larger of
    /// the two, and the floor mark is set if either says so.
    #[test]
    fn a_torn_last_cost_line_never_lowers_the_snapshots_total() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("torn.json");
        crate::Session::new(crate::SessionState {
            usage: crate::AgentUsage {
                cost_usd: 1.0,
                ..Default::default()
            },
            ..Default::default()
        })
        .save_to_path(&path, true)
        .unwrap();
        let jsonl = dir.path().join("torn.jsonl");
        let mut t = TranscriptLog::append(&jsonl).unwrap();
        t.write_framing(&Record::Cost(TranscriptCost::from_usd(0.5, true)));
        drop(t);
        // The line that would have said 1.25: cut off mid-write.
        {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&jsonl)
                .unwrap();
            f.write_all(b"{\"t\":\"cost\",\"cost_micro_us").unwrap();
        }

        let usage = crate::Session::load_path(&path, true).unwrap().state.usage;
        assert_eq!(usage.cost_usd, 1.0, "the snapshot's total stands");
        assert!(usage.cost_partial, "the line's floor mark still counts");
    }

    /// A tail-first read folds only the newest turns, but the session's total
    /// is the last `cost` line within `LAST_COST_SCAN_BYTES` before
    /// `prefix_end_offset` — here only in the skipped prefix, behind a tail
    /// that holds none.
    #[test]
    fn a_tail_read_finds_the_last_cost_line_in_the_skipped_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("000-x.jsonl");
        let mut t = TranscriptLog::append(&path).unwrap();
        t.write_stamped(
            &Record::Steered {
                text: "first".into(),
                attachments: Vec::new(),
            },
            stamp(1, 1_000),
        );
        t.write_framing(&Record::Cost(TranscriptCost::from_usd(0.25, false)));
        t.write_framing(&Record::Cost(TranscriptCost::from_usd(1.5, true)));
        t.write_stamped(
            &Record::Steered {
                text: "second".into(),
                attachments: Vec::new(),
            },
            stamp(2, 2_000),
        );
        t.write_stamped(
            &Record::Text {
                chunk: "tail".into(),
            },
            stamp(3, 2_100),
        );
        drop(t);

        let tail = read_transcript_tail(&path, 1).unwrap();
        assert!(tail.prefix_end_offset > 0, "the first turn was skipped");
        assert_eq!(tail.cost, Some(TranscriptCost::from_usd(1.5, true)));
        assert_eq!(
            read_transcript_tail(&path, 0).unwrap().cost,
            tail.cost,
            "a read that folds nothing still finds it"
        );
    }

    /// The fallback cost scan is bounded: a `cost` line beyond the window is
    /// not found, one inside it is, and a line the lower bound cuts is ignored
    /// even when its suffix would parse as a `Record::Cost`.
    #[test]
    fn last_cost_before_within_stays_inside_its_window_and_ignores_a_cut_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("window.jsonl");
        let window = 512u64;
        let mut t = TranscriptLog::append(&path).unwrap();
        t.write_framing(&Record::Cost(TranscriptCost::from_usd(0.25, false)));
        t.write_stamped(
            &Record::Text {
                chunk: "x".repeat((window * 2) as usize),
            },
            stamp(1, 1_000),
        );
        drop(t);

        let mut file = File::open(&path).unwrap();
        let end = file.metadata().unwrap().len();
        assert_eq!(
            last_cost_before_within(&mut file, end, window).unwrap(),
            None,
            "the only cost line is beyond the window"
        );

        let mut t = TranscriptLog::append(&path).unwrap();
        let near = TranscriptCost::from_usd(1.5, true);
        t.write_framing(&Record::Cost(near));
        drop(t);
        let end = file.metadata().unwrap().len();
        assert_eq!(
            last_cost_before_within(&mut file, end, window).unwrap(),
            Some(near),
            "a cost line inside the window is found"
        );

        // A record line with junk before the window start: the suffix from the
        // window start is valid `Record::Cost` JSON, so handing the cut
        // fragment to the parser would falsely report it.
        let cut_path = dir.path().join("cut.jsonl");
        let valid =
            serde_json::to_string(&Record::Cost(TranscriptCost::from_usd(2.5, false))).unwrap();
        let prefix = "not-a-record:";
        let body = format!("{prefix}{valid}\n");
        std::fs::write(&cut_path, &body).unwrap();
        let mut cut = File::open(&cut_path).unwrap();
        let cut_end = body.len() as u64;
        assert_eq!(
            last_cost_before_within(&mut cut, cut_end, cut_end - prefix.len() as u64).unwrap(),
            None,
            "a line cut by the window's lower bound is ignored"
        );
    }

    /// A main-shaped log — a `Steered` boundary, the per-turn `Cost`
    /// checkpoint written right after it, then the turn's records — carries the
    /// session's spend inside the tail, so the tail-first read needs no
    /// backward prefix scan for it.
    #[test]
    fn a_tail_read_of_main_shaped_turns_takes_the_cost_checkpoint_in_the_tail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("main.jsonl");
        let mut t = TranscriptLog::append(&path).unwrap();
        let mut seq = 0u64;
        for (prompt, cost) in [("first", 0.25), ("second", 1.5)] {
            seq += 1;
            t.write_stamped(
                &Record::Steered {
                    text: prompt.into(),
                    attachments: Vec::new(),
                },
                stamp(seq, 1_000 + seq as i64),
            );
            t.write_framing(&Record::Cost(TranscriptCost::from_usd(cost, false)));
            seq += 1;
            t.write_stamped(
                &Record::Text {
                    chunk: format!("reply to {prompt}"),
                },
                stamp(seq, 1_000 + seq as i64),
            );
        }
        t.flush();
        drop(t);

        let tail = read_transcript_tail(&path, 1).unwrap();
        assert!(tail.prefix_end_offset > 0, "the first turn was skipped");
        assert_eq!(
            tail.cost,
            Some(TranscriptCost::from_usd(1.5, false)),
            "the checkpoint in the folded tail is the session's spend"
        );
        assert_eq!(
            normalised_kinds(&tail.entries),
            vec![
                crate::EntryKind::User("second".into()),
                crate::EntryKind::Assistant("reply to second".into()),
            ]
        );
    }

    /// **The bug.** A full disk left 21 bytes of a `Reasoning` record on disk with
    /// no newline (`{"t":"reasoning","tex`), and the next record was appended
    /// straight onto that fragment — one unparsable line, two records lost, and a
    /// line-by-line JSON reader dying on it.
    ///
    /// Reopening a transcript that ends mid-record must start the next record on
    /// its own line, so the damage stays confined to the fragment.
    #[test]
    fn a_torn_tail_does_not_swallow_the_next_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("005-torn.jsonl");
        let mut t = TranscriptLog::append(&path).unwrap();
        t.write_stamped(
            &Record::Text {
                chunk: "before".into(),
            },
            stamp(1, 1_000),
        );
        drop(t);
        // Exactly what the ENOSPC append left behind: a record cut mid-key, no
        // trailing newline.
        {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            f.write_all(b"{\"t\":\"reasoning\",\"tex").unwrap();
        }

        let mut t = TranscriptLog::append(&path).unwrap();
        t.write_stamped(
            &Record::ToolStart {
                id: "call-1".into(),
                name: "shell".into(),
                args: "{}".into(),
            },
            stamp(2, 1_100),
        );
        t.write_stamped(
            &Record::Text {
                chunk: "after".into(),
            },
            stamp(3, 1_200),
        );
        t.flush();

        let body = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = body.lines().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(lines.len(), 4, "the fragment is its own line: {body:?}");
        assert_eq!(
            lines[1], "{\"t\":\"reasoning\",\"tex",
            "the fragment stayed a lone broken line"
        );
        for good in [lines[0], lines[2], lines[3]] {
            serde_json::from_str::<Record>(good).expect("every other line is a standalone Record");
        }

        // Read-back salvage: exactly one line skipped, and BOTH the records before
        // and after the damage fold.
        let (entries, skipped) = fold_transcript(&path);
        assert_eq!(skipped, 1, "only the fragment is lost");
        let text: String = entries
            .iter()
            .filter_map(|e| match &e.kind {
                crate::EntryKind::Assistant(s) => Some(s.clone()),
                _ => None,
            })
            .collect();
        assert!(
            text.contains("before") && text.contains("after"),
            "records on both sides of the tear survive: {entries:?}"
        );
        assert!(
            entries
                .iter()
                .any(|e| matches!(&e.kind, crate::EntryKind::Tool { name, .. } if name == "shell")),
            "the record that followed the fragment is no longer swallowed: {entries:?}"
        );
    }

    /// One serialized writer per file: every append goes through the one
    /// `Mutex`-held handle, so two tasks hammering the same transcript can never
    /// split each other's lines. Each event is a single buffered write including
    /// its newline — the invariant a torn line would break.
    #[test]
    fn concurrent_writers_on_one_handle_never_tear_a_line() {
        use std::sync::Arc;
        const PER_THREAD: usize = 200;
        let dir = tempfile::tempdir().unwrap();
        let writer = Arc::new(std::sync::Mutex::new(
            TranscriptLog::create(dir.path(), "008-race").unwrap(),
        ));
        let path = dir.path().join("008-race.jsonl");

        let handles: Vec<_> = ["a", "b"]
            .into_iter()
            .map(|tag| {
                let writer = Arc::clone(&writer);
                std::thread::spawn(move || {
                    for i in 0..PER_THREAD {
                        // Long payloads: a big line is what needs more than one
                        // write syscall, and so what tears.
                        let chunk = format!("{tag}-{i}-{}", "x".repeat(4096));
                        let mut w = writer.lock().unwrap_or_else(|p| p.into_inner());
                        let seq = if tag == "a" { 1 } else { 10_000 } + i as u64;
                        w.write_stamped(&Record::Text { chunk }, stamp(seq, seq as i64));
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }

        let body = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = body.lines().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(
            lines.len(),
            PER_THREAD * 2,
            "one line per record, no splits"
        );
        let mut seen = std::collections::HashSet::new();
        for l in &lines {
            match serde_json::from_str::<Record>(l).expect("every line parses standalone") {
                Record::Text { chunk } => {
                    seen.insert(chunk);
                }
                other => panic!("unexpected record {other:?}"),
            }
        }
        for tag in ["a", "b"] {
            for i in 0..PER_THREAD {
                let want = format!("{tag}-{i}-{}", "x".repeat(4096));
                assert!(seen.contains(&want), "missing {tag}-{i}");
            }
        }
    }

    /// Read a transcript's records back as written, skipping blank lines.
    fn records(path: &Path) -> Vec<Record> {
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str::<Record>(l).expect("standalone Record"))
            .collect()
    }

    /// Writes records as if they arrived together, so that a stalled machine
    /// cannot age an open line between two of them. Framing records carry no
    /// stamp; canonical records get increasing `(seq, at_ms)` stamps.
    fn write_together(t: &mut TranscriptLog, records: impl IntoIterator<Item = Record>) {
        let now = Instant::now();
        for (i, rec) in records.into_iter().enumerate() {
            let stamp = (!is_framing_record(&rec)).then(|| stamp(i as u64 + 1, 1_000 + i as i64));
            t.write_timed(&rec, stamp, now);
        }
    }

    /// The IO the coalescing exists to remove: a token-sized delta must not cost
    /// a line (and a `write(2)`) of its own.
    #[test]
    fn streaming_deltas_coalesce_into_one_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("009-coalesce.jsonl");
        let mut t = TranscriptLog::append(&path).unwrap();
        write_together(
            &mut t,
            ["The ", "quick ", "brown ", "fox"].map(|word| Record::Text { chunk: word.into() }),
        );
        t.flush();
        assert_eq!(
            records(&path),
            vec![Record::Text {
                chunk: "The quick brown fox".into()
            }],
            "four deltas, one line"
        );
    }

    /// The `(seq, at_ms)` stamp of each line of a transcript, both `None` for a
    /// line that carries neither.
    fn line_stamps(path: &Path) -> Vec<(Option<u64>, Option<i64>)> {
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|l| {
                let value: serde_json::Value = serde_json::from_str(l).unwrap();
                (value["seq"].as_u64(), value["at_ms"].as_i64())
            })
            .collect()
    }

    /// One of every record kind, with a coalescing run of each delta kind.
    fn one_of_each_record() -> Vec<Record> {
        let sender = crate::PeerIdentity {
            session_id: "s1".into(),
            session_name: "worker".into(),
            cwd: "/repo".into(),
            agent: "main".into(),
            machine: None,
            fingerprint: None,
            harness: None,
        };
        vec![
            Record::Start {
                model: "m".into(),
                label: "l".into(),
                prompt: "p".into(),
                ts: 1_700_000_001,
                attachments: Vec::new(),
            },
            Record::Reasoning {
                text: "think".into(),
            },
            Record::Reasoning { text: "ing".into() },
            Record::Text {
                chunk: "say".into(),
            },
            Record::Text {
                chunk: "ing".into(),
            },
            Record::ToolStart {
                id: "c1".into(),
                name: "read".into(),
                args: "{}".into(),
            },
            Record::ToolOutput {
                id: "c1".into(),
                chunk: "o".into(),
            },
            Record::ToolOutput {
                id: "c1".into(),
                chunk: "k".into(),
            },
            Record::ToolEnd {
                id: "c1".into(),
                name: "read".into(),
                result: "ok".into(),
                ok: true,
            },
            Record::Notice { msg: "n".into() },
            Record::PeerDelivered {
                sender,
                text: "in".into(),
            },
            Record::PeerRelayed {
                from: "a".into(),
                to: "b".into(),
                text: "out".into(),
            },
            Record::Steered {
                text: "next".into(),
                attachments: Vec::new(),
            },
            Record::Cost(TranscriptCost::from_usd(0.5, true)),
            Record::Error {
                msg: "boom".into(),
                ts: 1_700_000_002,
            },
            Record::End {
                status: EndStatus::Failed,
                bytes: 6,
                ts: 1_700_000_003,
            },
        ]
    }

    /// Event lines carry the canonical stamp their agent gave the record; the
    /// framing records (`Start`/`Error`/`End`/`Cost`) carry neither, and their
    /// own `ts` says when the agent acted.
    #[test]
    fn event_lines_carry_their_canonical_stamps_and_framing_lines_carry_neither() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("014-stamps.jsonl");
        let mut t = TranscriptLog::append(&path).unwrap();
        let records = one_of_each_record();
        let mut expected = Vec::new();
        let mut seq = 0u64;
        for rec in &records {
            if is_framing_record(rec) {
                t.write_framing(rec);
                expected.push((None, None));
            } else {
                seq += 1;
                let s = stamp(seq, 1_700_000_000_000 + seq as i64);
                t.write_stamped(rec, s);
                expected.push((Some(s.seq), Some(s.at_ms)));
            }
            t.flush();
        }
        drop(t);
        assert_eq!(line_stamps(&path), expected);

        let raw = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<serde_json::Value> = raw
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), records.len());
        for (line, rec) in lines.iter().zip(&records) {
            if is_framing_record(rec) {
                assert!(
                    line.get("seq").is_none() && line.get("at_ms").is_none(),
                    "framing line carries no stamp: {line}"
                );
            } else {
                assert!(
                    line.get("seq").is_some() && line.get("at_ms").is_some(),
                    "event line carries its stamp: {line}"
                );
            }
        }
    }

    /// `write_stamped` serializes `seq` and `at_ms`, and a read folds them into
    /// the entry's `seq`, `first_at_ms` and thinking duration.
    #[test]
    fn write_stamped_serializes_the_stamp_and_read_transcript_folds_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stamped-fold.jsonl");
        let mut t = TranscriptLog::append(&path).unwrap();
        t.write_stamped(
            &Record::Reasoning {
                text: "think".into(),
            },
            stamp(7, 1_000),
        );
        t.write_stamped(
            &Record::Text {
                chunk: "answer".into(),
            },
            stamp(8, 1_250),
        );
        drop(t);
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(
            raw.contains(r#""seq":7"#) && raw.contains(r#""at_ms":1000"#),
            "{raw}"
        );
        assert!(
            raw.contains(r#""seq":8"#) && raw.contains(r#""at_ms":1250"#),
            "{raw}"
        );
        let entries = read_transcript(&path);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].seq, Some(7));
        assert_eq!(entries[0].first_at_ms, Some(1_000));
        assert!(matches!(
            &entries[0].kind,
            crate::EntryKind::Reasoning { text, took_ms: Some(250) } if text == "think"
        ));
        assert_eq!(entries[1].seq, Some(8));
        assert_eq!(entries[1].first_at_ms, Some(1_250));
    }

    /// `write_framing` writes framing records with neither `seq` nor `at_ms`.
    #[test]
    fn write_framing_serializes_without_seq_or_at_ms() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("framing.jsonl");
        let mut t = TranscriptLog::append(&path).unwrap();
        t.write_framing(&Record::Start {
            model: "m".into(),
            label: "l".into(),
            prompt: "p".into(),
            ts: 1_700_000_001,
            attachments: Vec::new(),
        });
        t.write_framing(&Record::Error {
            msg: "boom".into(),
            ts: 1_700_000_002,
        });
        t.write_framing(&Record::End {
            status: EndStatus::Failed,
            bytes: 6,
            ts: 1_700_000_003,
        });
        t.write_framing(&Record::Cost(TranscriptCost::from_usd(0.5, true)));
        drop(t);
        let raw = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = raw.lines().collect();
        assert_eq!(lines.len(), 4);
        for line in &lines {
            assert!(!line.contains(r#""seq""#), "framing line has seq: {line}");
            assert!(
                !line.contains(r#""at_ms""#),
                "framing line has at_ms: {line}"
            );
            let value: serde_json::Value = serde_json::from_str(line).unwrap();
            assert!(value.get("seq").is_none() && value.get("at_ms").is_none());
            serde_json::from_str::<Record>(line).expect("standalone Record");
        }
        assert!(line_stamps(&path).iter().all(|s| *s == (None, None)));
    }

    /// `write_unstamped_fallback` writes the canonical record with neither
    /// `seq` nor `at_ms` rather than inventing a wall-clock timestamp.
    #[test]
    fn write_unstamped_fallback_serializes_without_seq_or_at_ms() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fallback.jsonl");
        let mut t = TranscriptLog::append(&path).unwrap();
        t.write_unstamped_fallback(&Record::Text {
            chunk: "unstamped".into(),
        });
        t.flush();
        let raw = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = raw.lines().collect();
        assert_eq!(lines.len(), 1);
        assert!(
            !lines[0].contains(r#""seq""#) && !lines[0].contains(r#""at_ms""#),
            "fallback line carries no stamp: {}",
            lines[0]
        );
        assert_eq!(
            serde_json::from_str::<Record>(lines[0]).unwrap(),
            Record::Text {
                chunk: "unstamped".into()
            }
        );
    }

    /// `highest_seq` reports the highest persisted sequence across the shapes a
    /// log can be opened in: fresh, plaintext, compressed, legacy, torn and
    /// non-monotonic.
    #[test]
    fn highest_seq_covers_fresh_reopened_compressed_legacy_torn_and_unordered_logs() {
        let dir = tempfile::tempdir().unwrap();

        // Fresh create: nothing persisted yet.
        let fresh = TranscriptLog::create(dir.path(), "fresh").unwrap();
        assert_eq!(fresh.highest_seq(), None);
        drop(fresh);

        // Reopened .jsonl with stamped lines: the maximum wins, not the last.
        let jsonl = dir.path().join("plain.jsonl");
        let mut t = TranscriptLog::append(&jsonl).unwrap();
        t.write_stamped(&Record::Text { chunk: "a".into() }, stamp(9, 10));
        t.flush();
        t.write_stamped(&Record::Text { chunk: "b".into() }, stamp(2, 20));
        t.flush();
        t.write_stamped(&Record::Text { chunk: "c".into() }, stamp(5, 30));
        t.flush();
        t.write_framing(&Record::End {
            status: EndStatus::Ok,
            bytes: 3,
            ts: 1,
        });
        drop(t);
        let reopened = TranscriptLog::append(&jsonl).unwrap();
        assert_eq!(reopened.highest_seq(), Some(9), "non-monotonic max wins");
        drop(reopened);

        // Reopened .jsonl.zst: decompressed on append, then scanned.
        let plain = dir.path().join("packed.jsonl");
        let zst = compressed_transcript_path(&plain);
        {
            let mut t = TranscriptLog::append(&plain).unwrap();
            t.write_stamped(&Record::Text { chunk: "x".into() }, stamp(12, 100));
            t.flush();
            t.write_stamped(&Record::Text { chunk: "y".into() }, stamp(4, 200));
            t.flush();
            drop(t);
        }
        std::fs::write(
            &zst,
            zstd::encode_all(&std::fs::read(&plain).unwrap()[..], 3).unwrap(),
        )
        .unwrap();
        std::fs::remove_file(&plain).unwrap();
        let reopened_zst = TranscriptLog::append(&plain).unwrap();
        assert_eq!(reopened_zst.highest_seq(), Some(12));
        drop(reopened_zst);

        // Legacy-only log: no seq anywhere.
        let legacy = dir.path().join("legacy.jsonl");
        std::fs::write(
            &legacy,
            "{\"t\":\"text\",\"chunk\":\"old\"}\n{\"t\":\"text\",\"chunk\":\"arrival\",\"at_ms\":1700}\n",
        )
        .unwrap();
        let legacy_log = TranscriptLog::append(&legacy).unwrap();
        assert_eq!(legacy_log.highest_seq(), None);
        drop(legacy_log);

        // Torn tail: the fragment is skipped, intact lines before it count.
        let torn = dir.path().join("torn.jsonl");
        std::fs::write(
            &torn,
            "{\"t\":\"text\",\"chunk\":\"first\",\"seq\":5,\"at_ms\":10}\n{\"t\":\"text\",\"chunk\":\"second\",\"seq\":8,\"at_ms\":20}\n{\"t\":\"text\",\"chunk\":\"torn\",\"seq\":99",
        )
        .unwrap();
        let torn_log = TranscriptLog::append(&torn).unwrap();
        assert_eq!(torn_log.highest_seq(), Some(8));
        drop(torn_log);
    }

    /// Writes text deltas at chosen times, in milliseconds after a common start
    /// on both clocks, stamping each with `seq = at_ms` so a test can follow the
    /// stamps through coalescing.
    fn write_text_at(t: &mut TranscriptLog, start: Instant, deltas: &[(&str, u64)]) {
        for (chunk, ms) in deltas {
            let at_ms = 1_000 + *ms as i64;
            t.write_timed(
                &Record::Text {
                    chunk: (*chunk).into(),
                },
                Some(stamp(at_ms as u64, at_ms)),
                start + Duration::from_millis(*ms),
            );
        }
    }

    /// A coalesced line covers a short span, and its stamp is the first delta's,
    /// whichever rule ends the line.
    #[test]
    fn a_coalesced_line_carries_the_stamp_of_its_first_delta() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("015-first-delta.jsonl");
        let mut t = TranscriptLog::append(&path).unwrap();
        let start = Instant::now();
        write_text_at(&mut t, start, &[("a", 0), ("b", 100), ("c", 200)]);
        // A boundary flushes the open line, which keeps its own stamp.
        t.write_timed(
            &Record::Notice { msg: "n".into() },
            Some(stamp(1_300, 1_300)),
            start + Duration::from_millis(300),
        );
        // A new stream has a new stamp, also when it lands by size.
        let filling = "x".repeat(COALESCE_BYTES);
        let filling = filling.as_str();
        write_text_at(&mut t, start, &[("d", 400), (filling, 500)]);
        // Too big to buffer: written straight through with its own stamp.
        write_text_at(&mut t, start, &[(filling, 600)]);
        assert_eq!(
            line_stamps(&path),
            [
                (Some(1_000), Some(1_000)),
                (Some(1_300), Some(1_300)),
                (Some(1_400), Some(1_400)),
                (Some(1_600), Some(1_600)),
            ]
        );
    }

    /// Output after a silence starts a line, and so a stamp, of its own. Joined
    /// to the line before the silence it would hide the wait: a tool that
    /// prints, works for ten minutes and prints again would show one stamp, the
    /// first.
    #[test]
    fn a_delta_after_a_silence_opens_a_line_with_its_own_stamp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("016-silence.jsonl");
        let mut t = TranscriptLog::append(&path).unwrap();
        let age = COALESCE_AGE.as_millis() as u64;
        let later = 600_000;
        write_text_at(
            &mut t,
            Instant::now(),
            &[
                ("a", 0),
                ("b", age - 1),
                ("c", age),
                ("done", later),
                ("!", later + 1),
            ],
        );
        t.flush();
        let text = |chunk: &str| Record::Text {
            chunk: chunk.into(),
        };
        assert_eq!(records(&path), [text("ab"), text("c"), text("done!")]);
        assert_eq!(
            line_stamps(&path),
            [
                (Some(1_000), Some(1_000)),
                (Some(1_000 + age), Some(1_000 + age as i64)),
                (Some(1_000 + later), Some(1_000 + later as i64)),
            ]
        );
        // The split is invisible to a reader: still one reply.
        assert_eq!(
            normalised_kinds(&read_transcript(&path)),
            [crate::EntryKind::Assistant("abcdone!".into())]
        );
    }

    /// A coalesced line keeps its first delta's canonical stamp: the open
    /// buffer's stamp is the first one, and the `(seq, at_ms)` written to disk
    /// is the stamp's own rather than the wall clock at flush. A delta after
    /// `COALESCE_AGE` opens a line with its own stamp instead.
    #[test]
    fn a_coalesced_line_keeps_the_first_stamp_and_its_time() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("017-stamps.jsonl");
        let mut t = TranscriptLog::append(&path).unwrap();
        let start = Instant::now();
        let first = crate::EventStamp {
            seq: 7,
            at_ms: 1_000,
        };
        let second = crate::EventStamp {
            seq: 8,
            at_ms: 1_200,
        };
        let text = |chunk: &str| Record::Text {
            chunk: chunk.into(),
        };
        t.write_timed(&text("Hello"), Some(first), start);
        t.write_timed(
            &text(" world"),
            Some(second),
            start + Duration::from_millis(100),
        );
        {
            let pending = t.pending.as_ref().expect("two small deltas stay buffered");
            assert_eq!(
                pending.stamp,
                Some(first),
                "the open line keeps the first delta's stamp"
            );
            assert_eq!(pending.record, text("Hello world"));
        }

        // Advance the monotonic clock past the cap: the buffered line lands
        // with its first stamp, and this delta opens a new line with its own.
        let aged = start + COALESCE_AGE;
        let third = crate::EventStamp {
            seq: 9,
            at_ms: 2_300,
        };
        t.write_timed(&text("Again"), Some(third), aged);
        assert_eq!(records(&path), [text("Hello world")]);
        assert_eq!(
            line_stamps(&path),
            [(Some(7), Some(1_000))],
            "seq and at_ms come from the stamp, not the wall clock"
        );
        let pending = t.pending.as_ref().expect("the aged delta buffered anew");
        assert_eq!(
            pending.stamp,
            Some(third),
            "a delta after COALESCE_AGE opens a line with the new stamp"
        );

        let fourth = crate::EventStamp {
            seq: 10,
            at_ms: 2_400,
        };
        t.write_timed(&text("!"), Some(fourth), aged + Duration::from_millis(100));
        assert_eq!(
            t.pending.as_ref().expect("still buffered").stamp,
            Some(third),
            "coalescing keeps the new line's first stamp too"
        );
        t.flush();
        assert_eq!(records(&path), [text("Hello world"), text("Again!")]);
        assert_eq!(
            line_stamps(&path),
            [(Some(7), Some(1_000)), (Some(9), Some(2_300))]
        );
    }

    /// A legacy log with no stamps reads the same content everywhere: stripping
    /// every canonical stamp, which is what an older build wrote, folds the same
    /// entries, cost and retention, with no timing.
    #[test]
    fn a_legacy_log_without_stamps_reads_the_same_content() {
        let dir = tempfile::tempdir().unwrap();
        let stamped_path = dir.path().join("stamped.jsonl");
        let mut t = TranscriptLog::append(&stamped_path).unwrap();
        for rec in one_of_each_record().iter().chain(&one_of_each_record()) {
            if is_framing_record(rec) {
                t.write_framing(rec);
            } else {
                t.write_stamped(rec, stamp(1, 1_700_000_000_000));
            }
            t.flush();
        }
        drop(t);
        let legacy_path = dir.path().join("legacy.jsonl");
        let stripped: String = std::fs::read_to_string(&stamped_path)
            .unwrap()
            .lines()
            .map(|line| {
                let mut value: serde_json::Value = serde_json::from_str(line).unwrap();
                let obj = value.as_object_mut().expect("line is a JSON object");
                obj.remove("seq");
                obj.remove("at_ms");
                format!("{value}\n")
            })
            .collect();
        std::fs::write(&legacy_path, stripped).unwrap();

        assert_eq!(records(&stamped_path), records(&legacy_path));
        let (stamped_entries, stamped_cost) = read_transcript_with_cost(&stamped_path);
        let (legacy_entries, legacy_cost) = read_transcript_with_cost(&legacy_path);
        assert_eq!(
            kinds_ignoring_took_ms(&stamped_entries),
            kinds_ignoring_took_ms(&legacy_entries)
        );
        let took_ms = |entries: &[crate::Entry]| -> Vec<Option<u64>> {
            entries
                .iter()
                .filter_map(|e| match &e.kind {
                    crate::EntryKind::Reasoning { took_ms, .. } => Some(*took_ms),
                    _ => None,
                })
                .collect()
        };
        let stamped_took = took_ms(&stamped_entries);
        let legacy_took = took_ms(&legacy_entries);
        assert!(!stamped_took.is_empty(), "the fixture has a thinking block");
        assert_eq!(stamped_took.len(), legacy_took.len());
        assert!(
            stamped_took.iter().all(Option::is_some),
            "stamped lines give a thinking duration: {stamped_took:?}"
        );
        assert!(
            legacy_took.iter().all(Option::is_none),
            "a legacy log without stamps leaves took_ms unset: {legacy_took:?}"
        );
        assert!(
            legacy_entries
                .iter()
                .all(|e| e.seq.is_none() && e.first_at_ms.is_none()),
            "legacy entries carry no stamp"
        );
        assert!(
            stamped_entries
                .iter()
                .any(|e| e.seq.is_some() && e.first_at_ms.is_some()),
            "stamped log entries carry their stamps"
        );
        assert_eq!(stamped_cost, Some(TranscriptCost::from_usd(0.5, true)));
        assert_eq!(stamped_cost, legacy_cost);
        assert_eq!(
            inspect_transcript_retention(&stamped_path),
            inspect_transcript_retention(&legacy_path)
        );
        let stamps = |entries: &[crate::Entry]| -> Vec<(Option<u64>, Option<i64>)> {
            entries.iter().map(|e| (e.seq, e.first_at_ms)).collect()
        };
        for (path, entries) in [
            (&stamped_path, &stamped_entries),
            (&legacy_path, &legacy_entries),
        ] {
            // The newest turn starts at the second `Steered` line.
            let tail = read_transcript_tail(path, 1).unwrap();
            assert!(tail.prefix_end_offset > 0, "{}", path.display());
            assert_eq!(tail.cost, stamped_cost);
            let mut file = File::open(path).unwrap();
            assert_eq!(
                last_cost_before(&mut file, tail.prefix_end_offset).unwrap(),
                stamped_cost
            );
            let mut whole = read_transcript_prefix(path, tail.prefix_end_offset).unwrap();
            whole.extend(tail.entries);
            assert_eq!(
                kinds_ignoring_took_ms(&whole),
                kinds_ignoring_took_ms(entries)
            );
            assert_eq!(
                stamps(&whole),
                stamps(entries),
                "tail + prefix preserve seq and first_at_ms like the full fold"
            );
        }
    }

    /// The boundaries the coalescing must not blur: reasoning giving way to
    /// output, and a tool call opening and closing mid-stream. Each is a distinct
    /// record on disk, in call order.
    #[test]
    fn a_kind_change_or_a_tool_call_breaks_the_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("010-boundary.jsonl");
        let mut t = TranscriptLog::append(&path).unwrap();
        write_together(
            &mut t,
            [
                Record::Reasoning {
                    text: "think".into(),
                },
                Record::Reasoning { text: "ing".into() },
                Record::Text {
                    chunk: "say".into(),
                },
                Record::Text {
                    chunk: "ing".into(),
                },
                Record::ToolStart {
                    id: "c1".into(),
                    name: "read".into(),
                    args: "{}".into(),
                },
                Record::ToolEnd {
                    id: "c1".into(),
                    name: "read".into(),
                    result: "ok".into(),
                    ok: true,
                },
                Record::Text {
                    chunk: "after".into(),
                },
            ],
        );
        t.flush();

        assert_eq!(
            records(&path),
            vec![
                Record::Reasoning {
                    text: "thinking".into()
                },
                Record::Text {
                    chunk: "saying".into()
                },
                Record::ToolStart {
                    id: "c1".into(),
                    name: "read".into(),
                    args: "{}".into(),
                },
                Record::ToolEnd {
                    id: "c1".into(),
                    name: "read".into(),
                    result: "ok".into(),
                    ok: true,
                },
                Record::Text {
                    chunk: "after".into()
                },
            ],
        );
    }

    /// Two tools streaming at once must not have their output merged: the fold
    /// pushes a `ToolOutput` onto the call named by its `id`, so one merged record
    /// would append both tools' output to whichever id won.
    #[test]
    fn output_from_two_tools_never_merges() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("011-two-tools.jsonl");
        let mut t = TranscriptLog::append(&path).unwrap();
        write_together(
            &mut t,
            [("a", "a1"), ("a", "a2"), ("b", "b1"), ("a", "a3")].map(|(id, chunk)| {
                Record::ToolOutput {
                    id: id.into(),
                    chunk: chunk.into(),
                }
            }),
        );
        t.flush();
        assert_eq!(
            records(&path),
            vec![
                Record::ToolOutput {
                    id: "a".into(),
                    chunk: "a1a2".into()
                },
                Record::ToolOutput {
                    id: "b".into(),
                    chunk: "b1".into()
                },
                Record::ToolOutput {
                    id: "a".into(),
                    chunk: "a3".into()
                },
            ],
        );
    }

    /// Coalescing is only sound because it is invisible to the reader: the same
    /// event stream must fold to the same transcript whether it reached disk as
    /// one record per delta or as one record per run of deltas. Compares the
    /// folded file against `apply_event` over the raw events.
    #[test]
    fn a_coalesced_transcript_folds_exactly_like_the_event_stream() {
        use crate::AgentEvent;
        let events = vec![
            AgentEvent::Steered("do the thing".into()),
            AgentEvent::Reasoning("first ".into()),
            AgentEvent::Reasoning("I plan".into()),
            AgentEvent::Text("Now ".into()),
            AgentEvent::Text("editing".into()),
            AgentEvent::ToolStart {
                id: "c1".into(),
                name: "shell".into(),
                args: r#"{"cmd":"ls"}"#.into(),
            },
            AgentEvent::ToolOutput {
                id: "c1".into(),
                chunk: "src\n".into(),
            },
            AgentEvent::ToolOutput {
                id: "c1".into(),
                chunk: "Cargo.toml\n".into(),
            },
            AgentEvent::ToolEnd {
                id: "c1".into(),
                name: "shell".into(),
                result: "src\nCargo.toml\n".into(),
                ok: true,
            },
            AgentEvent::Text("Done".into()),
        ];

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("012-fold.jsonl");
        {
            let mut t = TranscriptLog::append(&path).unwrap();
            write_together(&mut t, events.iter().map(|ev| from_event(ev).unwrap()));
            // No explicit flush: the writer going out of scope owes the file its
            // last buffered deltas, and that is exactly a run ending mid-stream.
        }
        // Coalescing happened at all — otherwise this asserts nothing.
        assert!(
            records(&path).len() < events.len(),
            "deltas were merged: {:?}",
            records(&path)
        );

        let mut want = Vec::new();
        for ev in &events {
            crate::apply_event(&mut want, &crate::StampedEvent::from(ev));
        }
        let got = read_transcript(&path);
        assert_eq!(
            kinds_ignoring_took_ms(&got),
            kinds_ignoring_took_ms(&want),
            "same fold, fewer lines"
        );
    }

    /// A stream long enough to matter still lands in pieces: the size threshold
    /// bounds how much streamed text a crash can take with it, and a delta that
    /// is already big enough to amortize its own framing is never held back.
    #[test]
    fn a_long_stream_lands_in_pieces() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("013-long.jsonl");
        let mut t = TranscriptLog::append(&path).unwrap();
        for i in 0..500u64 {
            t.write_stamped(
                &Record::Text {
                    chunk: "tok ".into(),
                },
                stamp(i + 1, 1_000 + i as i64),
            );
        }
        let lines = records(&path);
        assert!(lines.len() > 1, "not one giant line at the end");
        for rec in &lines {
            let len = delta_len(rec).unwrap();
            assert!(
                len < COALESCE_BYTES + 4,
                "a line holds about one threshold of payload, got {len}"
            );
        }

        // One oversized delta needs no partner: on an empty buffer it lands on
        // its own, at once. (Onto an OPEN buffer it still merges first — same
        // stream, one line, one syscall.)
        t.flush();
        let big = "x".repeat(COALESCE_BYTES * 2);
        t.write_stamped(&Record::Text { chunk: big.clone() }, stamp(501, 2_000));
        assert_eq!(
            records(&path).last().unwrap(),
            &Record::Text { chunk: big },
            "an oversized delta is written straight through"
        );
    }

    #[test]
    fn open_error_is_returned_not_panicked() {
        // A path whose parent cannot be created (a file where a dir is needed).
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, b"x").unwrap();
        let bad_dir = blocker.join("subdir"); // parent is a file
        assert!(TranscriptLog::create(&bad_dir, "id").is_err());
    }

    /// A run owns its file. The dir is keyed by session id and survives a resume,
    /// and can hold a run the session file never recorded — so without exclusive
    /// creation a new run handed that number would append onto the earlier
    /// run's log, producing a file with two `Start`s and making an orphaned run
    /// look complete.
    #[test]
    fn create_refuses_to_reuse_an_existing_run_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut first = TranscriptLog::create(dir.path(), "000-sub-task").unwrap();
        first.write_framing(&Record::Start {
            model: "m".into(),
            label: "sub-task".into(),
            prompt: "first run".into(),
            ts: 0,
            attachments: Vec::new(),
        });
        // No End: the first run crashed. It must stay an identifiable orphan.
        drop(first);

        let err = match TranscriptLog::create(dir.path(), "000-sub-task") {
            Ok(_) => panic!("an id already on disk must not be reopened"),
            Err(e) => e,
        };
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);

        let path = dir.path().join("000-sub-task.jsonl");
        let body = std::fs::read_to_string(&path).unwrap();
        assert_eq!(body.lines().count(), 1, "untouched by the second attempt");
    }

    /// A tear is not character-aligned, so a torn line can hold half a multi-byte
    /// character. `BufRead::lines()` yields `Err` for that, and the readers'
    /// `map_while(ok)` dropped the ENTIRE rest of the file — a resumed session
    /// silently lost every record after the damage.
    #[test]
    fn read_survives_a_line_that_is_not_valid_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("006-mojibake.jsonl");
        let mut raw = Vec::new();
        raw.extend_from_slice(br#"{"t":"text","chunk":"first"}"#);
        raw.push(b'\n');
        // A record cut in the middle of a 3-byte character.
        raw.extend_from_slice(b"{\"t\":\"text\",\"chunk\":\"\xe2\x82\n");
        raw.extend_from_slice(br#"{"t":"text","chunk":"second"}"#);
        raw.push(b'\n');
        raw.extend_from_slice(br#"{"t":"end","status":"ok","bytes":0}"#);
        raw.push(b'\n');
        std::fs::write(&path, &raw).unwrap();

        let (entries, skipped) = fold_transcript(&path);
        assert_eq!(skipped, 1);
        let text: String = entries
            .iter()
            .filter_map(|e| match &e.kind {
                crate::EntryKind::Assistant(s) => Some(s.clone()),
                _ => None,
            })
            .collect();
        assert!(
            text.contains("first") && text.contains("second"),
            "the read did not stop at the bad line: {entries:?}"
        );
    }

    #[test]
    fn read_transcript_transparently_reads_zst_with_torn_line_salvage() {
        let dir = tempfile::tempdir().unwrap();
        let zst_path = dir.path().join("007-zst.jsonl.zst");
        let mut raw = Vec::new();
        raw.extend_from_slice(br#"{"t":"text","chunk":"alpha"}"#);
        raw.push(b'\n');
        // Torn line with invalid UTF-8 in the middle of the compressed stream.
        raw.extend_from_slice(b"{\"t\":\"text\",\"chunk\":\"\xe2\x82\n");
        raw.extend_from_slice(br#"{"t":"text","chunk":"beta"}"#);
        raw.push(b'\n');
        let compressed = zstd::encode_all(&raw[..], 3).unwrap();
        std::fs::write(&zst_path, compressed).unwrap();

        let (entries, skipped) = fold_transcript(&zst_path);
        assert_eq!(skipped, 1);
        let text: String = entries
            .iter()
            .filter_map(|e| match &e.kind {
                crate::EntryKind::Assistant(s) => Some(s.clone()),
                _ => None,
            })
            .collect();
        assert!(
            text.contains("alpha") && text.contains("beta"),
            "folded both intact lines from .jsonl.zst: {entries:?}"
        );

        let plain_path = dir.path().join("007-zst.jsonl");
        assert_eq!(resolve_transcript_path(&plain_path), Some(zst_path));
    }

    #[test]
    fn append_atomically_decompresses_zst_and_appends_new_records() {
        let dir = tempfile::tempdir().unwrap();
        let plain_path = dir.path().join("main.jsonl");
        let zst_path = compressed_transcript_path(&plain_path);
        let initial = "{\"t\":\"steered\",\"text\":\"first turn\"}\n{\"t\":\"text\",\"chunk\":\"first reply\"}\n";
        let compressed = zstd::encode_all(initial.as_bytes(), 3).unwrap();
        std::fs::write(&zst_path, compressed).unwrap();

        let mut log = TranscriptLog::append(&plain_path).unwrap();
        assert!(plain_path.exists(), "plaintext materialized on append");
        assert!(!zst_path.exists(), "stale .zst removed after decompress");
        log.write_stamped(
            &Record::Steered {
                text: "second turn".into(),
                attachments: Vec::new(),
            },
            stamp(1, 1_000),
        );
        log.write_stamped(
            &Record::Text {
                chunk: "second reply".into(),
            },
            stamp(2, 1_100),
        );
        log.flush();
        drop(log);

        let entries = read_transcript(&plain_path);
        let summary: Vec<String> = entries
            .iter()
            .filter_map(|e| match &e.kind {
                crate::EntryKind::User(s) => Some(format!("U:{s}")),
                crate::EntryKind::Assistant(s) => Some(format!("A:{s}")),
                _ => None,
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                "U:first turn",
                "A:first reply",
                "U:second turn",
                "A:second reply",
            ]
        );
    }

    #[test]
    fn append_on_corrupt_zst_errors_and_preserves_zst() {
        let dir = tempfile::tempdir().unwrap();
        let plain_path = dir.path().join("corrupt.jsonl");
        let zst_path = compressed_transcript_path(&plain_path);
        let corrupt = b"not valid zstd data at all";
        std::fs::write(&zst_path, corrupt).unwrap();

        let err = match TranscriptLog::append(&plain_path) {
            Ok(_) => panic!("corrupt .zst must fail append"),
            Err(e) => e,
        };
        assert!(!err.to_string().is_empty());
        assert!(
            !plain_path.exists(),
            "must not create an empty plaintext file"
        );
        assert_eq!(
            std::fs::read(&zst_path).unwrap(),
            corrupt,
            "corrupt .zst must remain intact"
        );
    }

    #[test]
    fn create_refuses_when_compressed_transcript_exists() {
        let dir = tempfile::tempdir().unwrap();
        let zst_path = dir.path().join("000-sub.jsonl.zst");
        std::fs::write(&zst_path, zstd::encode_all(&b"{}\n"[..], 3).unwrap()).unwrap();

        let err = match TranscriptLog::create(dir.path(), "000-sub") {
            Ok(_) => panic!("create must refuse when .jsonl.zst exists"),
            Err(e) => e,
        };
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert!(!dir.path().join("000-sub.jsonl").exists());
    }

    #[test]
    fn inspect_transcript_retention_tracks_timestamps_and_end() {
        let dir = tempfile::tempdir().unwrap();

        // Start + End: last_ts comes from End, has_end is true.
        let complete = dir.path().join("complete.jsonl");
        {
            let mut t = TranscriptLog::create(dir.path(), "complete").unwrap();
            t.write_framing(&Record::Start {
                model: "m".into(),
                label: "l".into(),
                prompt: "p".into(),
                ts: 1000,
                attachments: Vec::new(),
            });
            t.write_framing(&Record::End {
                status: EndStatus::Ok,
                bytes: 0,
                ts: 2000,
            });
        }
        assert_eq!(
            inspect_transcript_retention(&complete),
            Some(TranscriptRetentionInfo {
                last_ts: Some(2000),
                has_end: true,
            })
        );

        // Compressed copy reports the exact same retention info.
        let complete_zst = compressed_transcript_path(&complete);
        std::fs::write(
            &complete_zst,
            zstd::encode_all(&std::fs::read(&complete).unwrap()[..], 3).unwrap(),
        )
        .unwrap();
        assert_eq!(
            inspect_transcript_retention(&complete_zst),
            Some(TranscriptRetentionInfo {
                last_ts: Some(2000),
                has_end: true,
            })
        );

        // Interrupted (Start only): last_ts from Start, has_end is false.
        let interrupted = dir.path().join("interrupted.jsonl");
        {
            let mut t = TranscriptLog::create(dir.path(), "interrupted").unwrap();
            t.write_framing(&Record::Start {
                model: "m".into(),
                label: "l".into(),
                prompt: "p".into(),
                ts: 1500,
                attachments: Vec::new(),
            });
        }
        assert_eq!(
            inspect_transcript_retention(&interrupted),
            Some(TranscriptRetentionInfo {
                last_ts: Some(1500),
                has_end: false,
            })
        );

        // Legacy file with no stored timestamps: last_ts is None.
        let legacy = dir.path().join("legacy.jsonl");
        std::fs::write(
            &legacy,
            "{\"t\":\"start\",\"model\":\"m\",\"label\":\"l\",\"prompt\":\"p\"}\n\
             {\"t\":\"end\",\"status\":\"ok\",\"bytes\":0}\n",
        )
        .unwrap();
        assert_eq!(
            inspect_transcript_retention(&legacy),
            Some(TranscriptRetentionInfo {
                last_ts: None,
                has_end: true,
            })
        );

        // Missing file returns None.
        assert_eq!(
            inspect_transcript_retention(&dir.path().join("missing.jsonl")),
            None
        );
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

    #[test]
    fn prop_transcript_jsonl_and_zst_replay_fuzz() {
        let dir = tempfile::tempdir().unwrap();
        let mut rng = Rng(0x79A4_5C91_0000_000C);

        let valid_records: Vec<Record> = vec![
            Record::Start {
                model: "zen://kimi-k2".into(),
                label: "worker".into(),
                prompt: "do task".into(),
                ts: 1_700_000_000,
                attachments: Vec::new(),
            },
            Record::Reasoning {
                text: "step 1\nstep 2".into(),
            },
            Record::Text {
                chunk: "hello 🦀 €".into(),
            },
            Record::ToolStart {
                id: "call_1".into(),
                name: "read".into(),
                args: r#"{"path":"src/lib.rs"}"#.into(),
            },
            Record::ToolOutput {
                id: "call_1".into(),
                chunk: "line 1\n".into(),
            },
            Record::ToolEnd {
                id: "call_1".into(),
                name: "read".into(),
                result: "ok".into(),
                ok: true,
            },
            Record::Notice { msg: "note".into() },
            Record::Steered {
                text: "follow up".into(),
                attachments: Vec::new(),
            },
            Record::Error {
                msg: "failed".into(),
                ts: 1_700_000_005,
            },
            Record::End {
                status: EndStatus::Ok,
                bytes: 42,
                ts: 1_700_000_010,
            },
        ];
        let valid_lines: Vec<String> = valid_records
            .iter()
            .enumerate()
            .map(|(i, r)| {
                let line = if is_framing_record(r) {
                    Line::framing(r)
                } else {
                    Line::stamped(r, i as u64 + 1, 1_700_000_000_000 + i as i64)
                };
                serde_json::to_string(&line).unwrap()
            })
            .collect();

        // 1) Mutated single-line Record JSON fuzzing + round-trip check.
        const GARBAGE: &[&str] = &[
            "{",
            "{}",
            "[]",
            "null",
            "{\"t\":\"unknown\"}",
            "{\"t\":\"start\"}",
            "{\"t\":\"end\",\"status\":\"bogus\",\"bytes\":-1}",
            "{\"t\":\"end\",\"status\":\"ok\",\"bytes\":18446744073709551615,\"ts\":18446744073709551615}",
            "{\"t\":\"text\",\"chunk\":123}",
            "{\"t\":\"tool_end\",\"id\":\"1\",\"name\":\"x\",\"result\":\"y\",\"ok\":\"yes\"}",
            "not json at all",
            "\0\0\0",
        ];

        for _ in 0..300 {
            let mut line = if rng.gen_range(2) == 0 {
                valid_lines[rng.gen_range(valid_lines.len())].clone()
            } else {
                GARBAGE[rng.gen_range(GARBAGE.len())].to_string()
            };
            if rng.gen_range(3) != 0 && !line.is_empty() {
                let mut cut = rng.gen_range(line.len() + 1);
                while cut > 0 && !line.is_char_boundary(cut) {
                    cut -= 1;
                }
                match rng.gen_range(3) {
                    0 => line.truncate(cut),
                    1 => line.insert_str(cut, "\"bad\":null,"),
                    _ => line.push_str("trailing"),
                }
            }
            if let Ok(rec) = serde_json::from_str::<Record>(&line) {
                let reencoded = serde_json::to_string(&rec).unwrap();
                assert_eq!(serde_json::from_str::<Record>(&reencoded).unwrap(), rec);
                let _ = rec.as_transcript();
                let _ = rec.timestamp();
            }
        }

        // 2) Mixed valid + damaged + invalid-UTF-8 `.jsonl` replay contract:
        //    damaged lines are skipped without panicking or truncating intact
        //    records before or after them.
        const DAMAGED_RAW: &[&[u8]] = &[
            b"{\"t\":\"text\",\"chunk\":\"torn",
            b"\xFF\xFE\x80not-utf8",
            b"{\"t\":\"text\",\"chunk\":\"torn-mid-utf8-\xE2\x82",
            b"{\"t\":\"unknown_kind\",\"x\":1}",
            b"not json",
            b"\x00\x01\x02",
        ];

        // Intact JSON carrying raw invalid UTF-8 bytes inside a string is decoded
        // lossily by `text_lines` without panicking or dropping the record.
        let lossy_path = dir.path().join("lossy.jsonl");
        std::fs::write(&lossy_path, b"{\"t\":\"text\",\"chunk\":\"hi-\xE2\x82\"}\n").unwrap();
        let (lossy_entries, lossy_skipped) = fold_transcript(&lossy_path);
        assert_eq!(lossy_skipped, 0);
        assert_eq!(lossy_entries.len(), 1);

        let jsonl_path = dir.path().join("fuzz.jsonl");
        for case in 0..60 {
            let mut raw = Vec::new();
            let mut expected_skipped = 0usize;
            // Always place an intact record before and after the damaged middle.
            raw.extend_from_slice(
                serde_json::to_string(&Record::Text {
                    chunk: format!("before-{case}"),
                })
                .unwrap()
                .as_bytes(),
            );
            raw.push(b'\n');

            let middle = 1 + rng.gen_range(12);
            for _ in 0..middle {
                match rng.gen_range(4) {
                    0 => {
                        let line = &valid_lines[rng.gen_range(valid_lines.len())];
                        raw.extend_from_slice(line.as_bytes());
                        raw.push(b'\n');
                    }
                    1 => {
                        let bad = DAMAGED_RAW[rng.gen_range(DAMAGED_RAW.len())];
                        raw.extend_from_slice(bad);
                        raw.push(b'\n');
                        expected_skipped += 1;
                    }
                    2 => {
                        raw.extend_from_slice(b"   \n");
                    }
                    _ => {
                        let line = &valid_lines[rng.gen_range(valid_lines.len())];
                        let cut = 1 + rng.gen_range(line.len().saturating_sub(1).max(1));
                        raw.extend_from_slice(&line.as_bytes()[..cut]);
                        raw.push(b'\n');
                        expected_skipped += 1;
                    }
                }
            }

            raw.extend_from_slice(
                serde_json::to_string(&Record::Notice {
                    msg: format!("after-{case}"),
                })
                .unwrap()
                .as_bytes(),
            );
            raw.push(b'\n');

            std::fs::write(&jsonl_path, &raw).unwrap();
            let (entries, skipped) = fold_transcript(&jsonl_path);
            assert_eq!(
                skipped, expected_skipped,
                "case {case}: skipped count mismatch"
            );
            assert!(
                entries.iter().any(|e| matches!(
                    &e.kind,
                    crate::EntryKind::Assistant(t) if t.contains(&format!("before-{case}"))
                )),
                "case {case}: leading valid record lost"
            );
            assert!(
                entries.iter().any(|e| matches!(
                    &e.kind,
                    crate::EntryKind::System(m) if m == &format!("after-{case}")
                )),
                "case {case}: trailing valid record lost after damaged lines"
            );
            assert!(inspect_transcript_retention(&jsonl_path).is_some());
        }

        // 3) Corrupted / truncated / random `.jsonl.zst` files never panic.
        let zst_path = dir.path().join("corrupt.jsonl.zst");
        let valid_zst = zstd::encode_all(
            format!("{}\n{}\n", valid_lines[0], valid_lines[2]).as_bytes(),
            3,
        )
        .unwrap();
        for case in 0..40 {
            let bytes: Vec<u8> = match case % 3 {
                0 => {
                    let cut = rng.gen_range(valid_zst.len() + 1);
                    valid_zst[..cut].to_vec()
                }
                1 => {
                    let len = rng.gen_range(256);
                    (0..len).map(|_| rng.next_byte()).collect()
                }
                _ => {
                    let mut mutated = valid_zst.clone();
                    if !mutated.is_empty() {
                        let idx = rng.gen_range(mutated.len());
                        mutated[idx] ^= 0xFF;
                    }
                    mutated
                }
            };
            std::fs::write(&zst_path, &bytes).unwrap();
            let _ = read_transcript(&zst_path);
            let _ = inspect_transcript_retention(&zst_path);
        }
    }

    #[test]
    fn peer_relayed_round_trips_through_record_and_folds_to_peer_entry() {
        let ev = crate::AgentEvent::PeerRelayed {
            from: "task#1".into(),
            to: "task#2".into(),
            text: "check line 42".into(),
        };
        let rec = from_event(&ev).expect("PeerRelayed projects to a Record");
        let json = serde_json::to_string(&rec).unwrap();
        assert!(json.contains(r#""t":"peer_relayed""#), "got {json}");
        let back: Record = serde_json::from_str(&json).unwrap();
        assert_eq!(back, rec);

        let replayed = back
            .as_transcript()
            .expect("Record maps back to an EventBody");
        assert!(matches!(
            &replayed,
            hrdr_transcript::EventBody::PeerRelayed { from, to, text }
                if from == "task#1" && to == "task#2" && text == "check line 42"
        ));

        let mut transcript = Vec::new();
        hrdr_transcript::apply_event(
            &mut transcript,
            &hrdr_transcript::Event {
                seq: 1,
                at_ms: 1_000,
                body: replayed,
            },
        );
        assert_eq!(transcript.len(), 1);
        assert!(matches!(
            &transcript[0].kind,
            crate::EntryKind::PeerRelayed { from, to, text }
                if from == "task#1" && to == "task#2" && text == "check line 42"
        ));
    }

    #[test]
    fn tail_first_read_plus_prefix_matches_full_transcript_across_chunk_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("long-session.jsonl");
        let mut log = TranscriptLog::append(&path).unwrap();

        // Write 14 multi-event turns with large payloads so the JSONL spans
        // multiple 64 KiB reverse-read chunks.
        let payload = "x".repeat(6_000);
        for turn in 0..14u64 {
            let event_stamp = |offset: u64| {
                let seq = turn * 5 + offset;
                stamp(seq, 1_700_000_000_000 + seq as i64)
            };
            log.write_stamped(
                &Record::Steered {
                    text: format!("user prompt turn {turn}"),
                    attachments: Vec::new(),
                },
                event_stamp(1),
            );
            log.write_stamped(
                &Record::Reasoning {
                    text: format!("thinking for turn {turn}: {payload}"),
                },
                event_stamp(2),
            );
            log.write_stamped(
                &Record::ToolStart {
                    id: format!("call-{turn}"),
                    name: "read_file".into(),
                    args: format!("{{\"path\":\"file_{turn}.rs\"}}"),
                },
                event_stamp(3),
            );
            log.write_stamped(
                &Record::ToolEnd {
                    id: format!("call-{turn}"),
                    name: "read_file".into(),
                    result: format!("file content {turn}: {payload}"),
                    ok: true,
                },
                event_stamp(4),
            );
            log.write_stamped(
                &Record::Text {
                    chunk: format!("assistant reply turn {turn}: {payload}"),
                },
                event_stamp(5),
            );
            log.write_framing(&Record::End {
                status: EndStatus::Ok,
                bytes: payload.len(),
                ts: 1_700_000_100 + turn,
            });
        }
        log.flush();
        drop(log);

        let file_len = std::fs::metadata(&path).unwrap().len();
        assert!(
            file_len > (REVERSE_READ_CHUNK_BYTES as u64) * 2,
            "fixture must span multiple 64 KiB reverse-read chunks, got {file_len} bytes"
        );

        let full = read_transcript(&path);
        let tail = read_transcript_tail(&path, DEFAULT_TAIL_RESUME_TURNS).unwrap();
        assert!(
            tail.prefix_end_offset > 0,
            "expected non-zero prefix offset for 14-turn transcript"
        );
        assert!(tail.prefix_end_offset < file_len);

        let prefix = read_transcript_prefix(&path, tail.prefix_end_offset).unwrap();
        assert!(!prefix.is_empty());
        assert!(!tail.entries.is_empty());

        assert_eq!(
            normalised_kinds(prefix.iter().chain(tail.entries.iter())),
            normalised_kinds(&full)
        );
        let stamps = |entries: &[crate::Entry]| -> Vec<(Option<u64>, Option<i64>)> {
            entries.iter().map(|e| (e.seq, e.first_at_ms)).collect()
        };
        let combined: Vec<crate::Entry> =
            prefix.iter().chain(tail.entries.iter()).cloned().collect();
        assert_eq!(
            stamps(&combined),
            stamps(&full),
            "tail + prefix fold preserves seq and first_at_ms like the full read"
        );

        // Verify the tail starts with the 6th turn (turns 6..14 = 8 turns).
        assert!(matches!(
            &tail.entries[0].kind,
            crate::EntryKind::User(s) if s == "user prompt turn 6"
        ));
    }

    #[test]
    fn tail_first_read_on_small_transcript_returns_zero_prefix_offset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("small-session.jsonl");
        let mut log = TranscriptLog::append(&path).unwrap();

        for turn in 0..3u64 {
            log.write_stamped(
                &Record::Steered {
                    text: format!("short prompt {turn}"),
                    attachments: Vec::new(),
                },
                stamp(turn * 2 + 1, 1_700_000_000_000 + turn as i64),
            );
            log.write_stamped(
                &Record::Text {
                    chunk: format!("short reply {turn}"),
                },
                stamp(turn * 2 + 2, 1_700_000_000_500 + turn as i64),
            );
            log.write_framing(&Record::End {
                status: EndStatus::Ok,
                bytes: 16,
                ts: 1_700_000_010 + turn,
            });
        }
        log.flush();
        drop(log);

        let full = read_transcript(&path);
        let tail = read_transcript_tail(&path, DEFAULT_TAIL_RESUME_TURNS).unwrap();
        assert_eq!(tail.prefix_end_offset, 0);
        assert_eq!(normalised_kinds(&tail.entries), normalised_kinds(&full));
    }

    #[test]
    fn record_from_event_keeps_tool_args_and_drops_bookkeeping() {
        use super::Record;
        assert_eq!(
            from_event(&AgentEvent::Text("hi".into())),
            Some(Record::Text { chunk: "hi".into() })
        );
        // The complete projection keeps the tool call's id AND args, so the
        // on-disk record shows which paths the tool touched.
        assert_eq!(
            from_event(&AgentEvent::ToolStart {
                id: "x".into(),
                name: "bash".into(),
                args: r#"{"command":"ls /tmp"}"#.into(),
            }),
            Some(Record::ToolStart {
                id: "x".into(),
                name: "bash".into(),
                args: r#"{"command":"ls /tmp"}"#.into(),
            })
        );
        // Reasoning is now recorded too (it's transcript content).
        assert_eq!(
            from_event(&AgentEvent::Reasoning("hmm".into())),
            Some(Record::Reasoning { text: "hmm".into() })
        );
        // Bulky bookkeeping is dropped.
        assert_eq!(from_event(&AgentEvent::TurnDone), None);
        assert_eq!(from_event(&AgentEvent::History(Arc::new(Vec::new()))), None);
    }

    /// A tool payload past [`TOOL_PAYLOAD_LINE_MAX_BYTES`] lands as its record
    /// plus continuation lines, each within the bound, and both readers rejoin
    /// it: `read_transcript` folds the exact payload back and `read_records`
    /// hands out one logical record per event.
    #[test]
    fn a_large_tool_result_is_written_as_continuation_lines_and_folds_back_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("010.jsonl");
        let result = format!(
            "{}{} tail",
            "x".repeat(TOOL_PAYLOAD_LINE_MAX_BYTES * 2 + 100),
            "ü".repeat(64)
        );
        let start = Record::ToolStart {
            id: "t1".into(),
            name: "shell".into(),
            args: r#"{"command":"seq 1 200000"}"#.into(),
        };
        let end = Record::ToolEnd {
            id: "t1".into(),
            name: "shell".into(),
            result: result.clone(),
            ok: true,
        };
        let mut t = TranscriptLog::create(dir.path(), "010").unwrap();
        t.write_stamped(&start, stamp(1, 1_000));
        t.write_stamped(&end, stamp(2, 2_000));
        drop(t);

        let lines: Vec<String> = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(str::to_string)
            .collect();
        assert!(lines.len() > 3, "the result spilled onto continuations");
        let raw: Vec<Record> = lines
            .iter()
            .map(|line| serde_json::from_str::<Record>(line).unwrap())
            .collect();
        assert_eq!(raw[0], start);
        assert!(matches!(
            &raw[1],
            Record::ToolEnd { result, ok: true, .. }
                if result.len() <= TOOL_PAYLOAD_LINE_MAX_BYTES
        ));
        assert!(
            raw[2..].iter().all(|record| matches!(
                record,
                Record::ToolEndContinuation { chunk, .. }
                    if chunk.len() <= TOOL_PAYLOAD_LINE_MAX_BYTES
            )),
            "every continuation is a bounded piece of the result: {raw:?}"
        );
        assert_eq!(
            line_stamps(&path)[2..],
            vec![(None, None); lines.len() - 2],
            "only the head line carries the record's canonical stamp"
        );

        let entries = read_transcript(&path);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].seq, Some(1));
        assert!(matches!(
            &entries[0].kind,
            crate::EntryKind::Tool { id, result: folded, ok: true, done: true, .. }
                if id == "t1" && folded == &result
        ));

        assert_eq!(
            read_records(&path).unwrap(),
            vec![start, end],
            "one logical record per event, the payload rejoined whole"
        );
    }

    /// A file written before continuations — one line holding a very large
    /// `ToolEnd.result` — keeps folding to the whole payload: splitting is the
    /// writer's choice, never a shape the fold requires.
    #[test]
    fn a_legacy_unsplit_large_tool_result_still_folds_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("011-legacy-large.jsonl");
        let result = "z".repeat(TOOL_PAYLOAD_LINE_MAX_BYTES * 2);
        let start = Record::ToolStart {
            id: "t1".into(),
            name: "shell".into(),
            args: "{}".into(),
        };
        let end = Record::ToolEnd {
            id: "t1".into(),
            name: "shell".into(),
            result: result.clone(),
            ok: true,
        };
        let body = [
            serde_json::to_string(&Line::stamped(&start, 1, 1_000)).unwrap(),
            serde_json::to_string(&Line::stamped(&end, 2, 2_000)).unwrap(),
        ]
        .join("\n");
        std::fs::write(&path, format!("{body}\n")).unwrap();

        let entries = read_transcript(&path);
        assert_eq!(entries.len(), 1);
        assert!(matches!(
            &entries[0].kind,
            crate::EntryKind::Tool { result: folded, ok: true, done: true, .. }
                if folded == &result
        ));
        assert_eq!(read_records(&path).unwrap(), vec![start, end]);
    }

    /// A continuation line torn away mid-payload leaves the result with the
    /// pieces that did land, counted as one skipped line, and the records after
    /// it still fold.
    #[test]
    fn a_torn_continuation_leaves_the_payload_it_has_and_the_rest_folds() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("012-torn-continuation.jsonl");
        let chunk = "y".repeat(TOOL_PAYLOAD_LINE_MAX_BYTES);
        let head = Record::ToolEnd {
            id: "t1".into(),
            name: "shell".into(),
            result: "head ".into(),
            ok: true,
        };
        let lines = [
            serde_json::to_string(&Line::stamped(
                &Record::ToolStart {
                    id: "t1".into(),
                    name: "shell".into(),
                    args: "{}".into(),
                },
                1,
                1_000,
            ))
            .unwrap(),
            serde_json::to_string(&Line::stamped(&head, 2, 2_000)).unwrap(),
            format!(r#"{{"t":"tool_end_continuation","id":"t1","chunk":"{chunk}"}}"#),
            r#"{"t":"tool_end_continuation","id":"t1","chunk":"torn"#.to_string(),
            r#"{"t":"text","chunk":"after","seq":3,"at_ms":3000}"#.to_string(),
        ];
        std::fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();

        let (entries, skipped) = fold_transcript(&path);
        assert_eq!(skipped, 1, "the torn line alone is skipped");
        assert_eq!(entries.len(), 2);
        let want = format!("head {chunk}");
        assert!(matches!(
            &entries[0].kind,
            crate::EntryKind::Tool { result, ok: true, done: true, .. } if result == &want
        ));
        assert!(matches!(&entries[1].kind, crate::EntryKind::Assistant(text) if text == "after"));
    }
}
