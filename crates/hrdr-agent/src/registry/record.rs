//! Recording what an agent emits: each event into its log, its counters and its
//! durable transcript, and reading the log back.

use std::sync::{
    Arc,
    Mutex,
};

use super::tap::notify;
use super::{
    AgentEntry,
    AgentRegistry,
};
use crate::{
    AgentEvent,
    StampedEvent,
};

type TranscriptWriter = Arc<Mutex<crate::transcript_log::TranscriptLog>>;
type Flush = (TranscriptWriter, Vec<StampedEvent>);

/// What appending one event to an entry's log produced: held asides released
/// ahead of the event (which were never notified when first recorded), whether
/// the event itself reached the log now, the parked ends released after the
/// event by its own `ToolEnd`, and the transcript writer and lines the call
/// owes it.
pub(crate) struct EntryRecord {
    pub(crate) released: Vec<StampedEvent>,
    pub(crate) released_after: Vec<StampedEvent>,
    pub(crate) flush: Option<Flush>,
    /// Whether the event itself was appended, rather than held behind an open
    /// reasoning stream until its release.
    pub(crate) written: bool,
}

/// Record one event on an entry while the registry's entries lock is already
/// held, returning the event with its stamp and what the write released and
/// owes the transcript once the lock is released.
pub(crate) fn record_event_on_entry(
    e: &mut AgentEntry,
    ev: StampedEvent,
) -> (StampedEvent, EntryRecord) {
    let ev = e.stamp.ensure_stamped(ev);
    e.usage.record_event(ev.event());
    e.turn.record(ev.event());
    let aside = matches!(
        ev.event(),
        AgentEvent::Notice(_) | AgentEvent::PeerRelayed { .. }
    );
    let out = log_event_on_entry(e, &ev, aside);
    (ev, out)
}

/// Close the entry's thinking stream and release the asides held behind it,
/// returning them for the caller to write ahead of whatever closes it — `None`
/// when nothing was open or held.
fn take_held_asides(e: &mut AgentEntry) -> Option<Vec<StampedEvent>> {
    if !e.reasoning_open && e.pending_notices.is_empty() {
        return None;
    }
    e.reasoning_open = false;
    Some(std::mem::take(&mut e.pending_notices))
}

/// Append `ev` to the entry's event log (and hand back what the durable
/// transcript still has to write), without touching its usage or turn clock.
///
/// An `aside` is an event that does not belong to the model's stream — a
/// notice, or a tool call that finished after its turn was interrupted — so
/// landing mid-thought must not split the thinking block: it is held and
/// written when the stream ends, just before whatever closes it, so the record
/// reads `[reasoning][aside][closing]` and the fold shows one complete thought
/// with the aside below it. A held aside keeps the stamp it was produced with,
/// and is returned in [`EntryRecord::released`] so the caller can notify the
/// event tap it was never told about when the aside was first recorded.
///
/// A `ToolEnd` can additionally release parked ends held for its id
/// ([`Events::held_parked_ends`]): held asides released ahead of `ev` are
/// returned in [`EntryRecord::released`], and parked ends released after `ev`
/// in [`EntryRecord::released_after`], so the caller notifies in exact log
/// order.
fn log_event_on_entry(e: &mut AgentEntry, ev: &StampedEvent, aside: bool) -> EntryRecord {
    let mut to_write: Vec<StampedEvent> = Vec::new();
    let mut released: Vec<StampedEvent> = Vec::new();
    let mut released_after: Vec<StampedEvent> = Vec::new();
    let written;
    if !matches!(ev.event(), AgentEvent::Reasoning(_)) && aside && e.reasoning_open {
        e.pending_notices.push(ev.clone());
        written = false;
    } else {
        let held = if matches!(ev.event(), AgentEvent::Reasoning(_)) {
            // A reasoning delta opens — or continues — the model's thinking
            // stream.
            e.reasoning_open = true;
            Vec::new()
        } else {
            // The stream is over: flush any held notices ahead of the event that
            // closed it.
            take_held_asides(e).unwrap_or_default()
        };
        let mut log = e
            .events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for h in held {
            let out = log.push_releasing(vec![h.clone()]);
            to_write.extend(out.written);
            released.push(h);
            released.extend(out.released_after);
        }
        let out = log.push_releasing(vec![ev.clone()]);
        to_write.extend(out.written);
        released_after = out.released_after;
        written = true;
    }
    EntryRecord {
        released,
        released_after,
        flush: e.transcript.clone().map(|t| (t, to_write)),
        written,
    }
}

/// Close the entry's thinking stream where nothing else will — its turn
/// ended, or its log is being re-pointed — and write the asides held behind it
/// (a notice, a parked call's end) to the event log and the durable
/// transcript, so they are neither lost nor left to hold the next aside too.
/// Returns everything appended to the log (the held events and any parked ends
/// they released) so the caller can notify the event tap outside the entries
/// lock.
pub(super) fn close_reasoning_stream(e: &mut AgentEntry) -> Vec<StampedEvent> {
    let Some(held) = take_held_asides(e) else {
        return Vec::new();
    };
    let mut notified = Vec::new();
    let mut written = Vec::new();
    {
        let mut log = e
            .events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for h in held {
            let out = log.push_releasing(vec![h.clone()]);
            written.extend(out.written);
            notified.push(h);
            notified.extend(out.released_after);
        }
    }
    if let Some(ts) = &e.transcript {
        flush_transcript_events(ts, &written);
    }
    notified
}

pub(crate) fn flush_transcript_events(ts: &TranscriptWriter, to_write: &[StampedEvent]) {
    let mut w = ts.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    for ev in to_write {
        match crate::transcript_log::from_event(ev.event()) {
            Some(rec) => match ev.stamp() {
                Some(stamp) => w.write_stamped(&rec, stamp),
                // A boundary record takes no canonical stamp: a retry is
                // written like the framing lines, with neither `seq` nor a line
                // `at_ms` (its own `at_ms` rides in the record).
                None if rec.is_framing() => w.write_framing(&rec),
                None => {
                    debug_assert!(false, "canonical event reached the log unstamped");
                    w.write_unstamped_fallback(&rec);
                }
            },
            None => w.flush(),
        }
    }
}

impl AgentRegistry {
    /// Record one of sub-agent `key`'s events against it: append it to the agent's
    /// event log, and fold it into the agent's usage counters.
    ///
    /// Every path a sub-agent's events travel calls this — its delegated run
    /// (blocking or background) and any later turn the user drives on it — so what
    /// the agent did and what it spent are recorded in one place, by the agent,
    /// with nothing required to be watching.
    pub fn record(&self, key: u64, ev: impl Into<StampedEvent>) -> StampedEvent {
        let ev = ev.into();
        let is_usage = matches!(ev.event(), AgentEvent::Usage { .. });
        // The session's own `Steered` event marks a turn boundary in its jsonl:
        // a cost checkpoint written right after it lets a tail-first resume read
        // the session's spend from the folded tail instead of scanning the prefix.
        let is_steered = matches!(ev.event(), AgentEvent::Steered(_));
        // Record usage/turn/events under the registry lock; the transcript
        // writers are cloned out so the file I/O below runs outside it.
        let (recorded, out, cost, tap, existed) = self.with(|v| {
            let spend = |v: &[AgentEntry]| {
                v.iter()
                    .find(|e| e.owns_session())
                    .map(|e| (e.usage.cost_usd, e.usage.cost_partial))
            };
            // Read before the event lands: the session's own `Usage` event moves
            // the figure itself.
            let before = if is_usage { spend(v) } else { None };
            let mut cost = None;
            let mut existed = false;
            let (recorded, out) = match v.iter_mut().find(|e| e.key == key) {
                Some(e) => {
                    existed = true;
                    let session_steered = is_steered && e.owns_session();
                    let out = record_event_on_entry(e, ev);
                    if self
                        .event_logs_unread
                        .load(std::sync::atomic::Ordering::Relaxed)
                    {
                        let mut log = e
                            .events
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let end = log.len();
                        log.compact(end);
                    }
                    if session_steered {
                        cost = e.transcript.clone();
                    }
                    out
                }
                None => (
                    ev,
                    EntryRecord {
                        released: Vec::new(),
                        released_after: Vec::new(),
                        flush: None,
                        written: false,
                    },
                ),
            };
            if is_usage && let Some(main) = v.iter_mut().find(|e| e.owns_session()) {
                self.fold_session_spend(&mut main.usage);
                // A call by ANY agent moves the session's total, so it is written
                // to the session's own transcript here, whichever agent called.
                // Only a change is written: a run of unpriced calls on a local
                // model adds nothing worth a line.
                if before != Some((main.usage.cost_usd, main.usage.cost_partial)) {
                    cost = main.transcript.clone();
                }
            }
            (recorded, out, cost, self.event_tap(), existed)
        });
        let EntryRecord {
            released,
            released_after,
            flush,
            written,
        } = out;
        if existed {
            for ev in &released {
                notify(tap.as_ref(), key, ev);
            }
            if written {
                notify(tap.as_ref(), key, &recorded);
            }
            for ev in &released_after {
                notify(tap.as_ref(), key, ev);
            }
        }
        if let Some((ts, to_write)) = flush {
            flush_transcript_events(&ts, &to_write);
        }
        if let Some(ts) = cost {
            // The counter is read under the writer's lock, so two agents' calls
            // landing together write their lines in counter order and the last
            // line in the file is the total.
            let mut w = ts.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let (usd, partial) = self.session_spend_now();
            w.write_framing(&crate::transcript_log::Record::Cost(
                crate::transcript_log::TranscriptCost::from_usd(usd, partial),
            ));
        }
        recorded
    }

    /// Log an event no turn of agent `key` produced (a user's `!command` block):
    /// into the event log and the durable transcript, without the usage counters
    /// or the turn clock. Counted as a turn's, a `ToolEnd` would start the
    /// inference clock with no turn to stop it.
    pub fn record_outside_turn(&self, key: u64, ev: &AgentEvent) {
        let (recorded, out, tap) = self.with(|v| {
            let Some(e) = v.iter_mut().find(|e| e.key == key) else {
                return (None, None, None);
            };
            let ev = e.stamp.stamp(ev.clone());
            let out = log_event_on_entry(e, &ev, true);
            (Some(ev), Some(out), self.event_tap())
        });
        if let Some(out) = out {
            for released in &out.released {
                notify(tap.as_ref(), key, released);
            }
            if out.written
                && let Some(ev) = &recorded
            {
                notify(tap.as_ref(), key, ev);
            }
            for released in &out.released_after {
                notify(tap.as_ref(), key, released);
            }
            if let Some((ts, to_write)) = out.flush {
                flush_transcript_events(&ts, &to_write);
            }
        }
    }

    /// Record a notice on agent `key`'s live entry only, without writing it to
    /// its durable transcript. For a failure the transcript already carries as
    /// its own `Record::Error` (which replays as a notice), so writing this one
    /// too would show the error twice after a resume.
    pub(crate) fn record_live_notice(&self, key: u64, text: &str) {
        let (recorded, released, out, tap) = self.with(|v| {
            let Some(e) = v.iter_mut().find(|e| e.key == key) else {
                return (None, Vec::new(), None, None);
            };
            let ev = e.stamp.stamp(AgentEvent::Notice(text.to_string()));
            e.usage.record_event(ev.event());
            e.turn.record(ev.event());
            // Close any open reasoning stream first: asides held behind it go
            // to the event log and the transcript as usual, while the notice
            // itself lands only on the event log.
            let held = take_held_asides(e).unwrap_or_default();
            let (released, to_write) = {
                let mut log = e
                    .events
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let mut released = Vec::new();
                let mut written = Vec::new();
                for h in held {
                    let out = log.push_releasing(vec![h.clone()]);
                    written.extend(out.written);
                    released.push(h);
                    released.extend(out.released_after);
                }
                log.push(ev.clone());
                (released, written)
            };
            let out = e.transcript.clone().map(|t| (t, to_write));
            (Some(ev), released, out, self.event_tap())
        });
        for ev in &released {
            notify(tap.as_ref(), key, ev);
        }
        if let Some(ev) = &recorded {
            notify(tap.as_ref(), key, ev);
        }
        if let Some((ts, to_write)) = out {
            flush_transcript_events(&ts, &to_write);
        }
    }

    /// Record the `ToolEnd` of a call an interrupted turn moved out of itself
    /// (parked in the background, or waited out) against agent `key`, once the
    /// call finishes.
    ///
    /// The turn that started the call is gone, so this is not one of a turn's
    /// events: it skips the usage counters and the turn clock — a turn running
    /// now would otherwise count a tool it never started as returned and
    /// restart its clock while its own tool is still running — and it is held
    /// like a notice while the model is mid-thought, so it never splits the
    /// thinking block. It still reaches the event log every frontend replays and
    /// the durable transcript, so the call's block shows what it returned, live
    /// and after a resume.
    ///
    /// When a later call with the same id is in flight, the end is held until
    /// that call's own `ToolEnd` is written (see `Events::held_parked_ends`), so
    /// it cannot settle the wrong block. Every call gets one: a call killed by
    /// an interrupt is ended by [`Self::end_open_tools`]. Held ends live only in
    /// memory — `docs/sessions.md` says what a resume shows for them.
    pub(crate) fn record_parked_tool_end(&self, key: u64, ev: &AgentEvent) {
        let (recorded, out, tap) = self.with(|v| {
            let Some(e) = v.iter_mut().find(|e| e.key == key) else {
                return (None, None, None);
            };
            let tap = self.event_tap();
            let ev = e.stamp.stamp(ev.clone());
            if let AgentEvent::ToolEnd { id, .. } = ev.event() {
                let mut log = e
                    .events
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if log.open_tools().iter().any(|t| &t.id == id) {
                    log.held_parked_ends.push(ev.clone());
                    return (Some(ev), None, tap);
                }
            }
            let out = log_event_on_entry(e, &ev, true);
            (Some(ev), Some(out), tap)
        });
        let Some(out) = out else {
            // Parked into `held_parked_ends`, not yet in the event log: the tap
            // sees it when the live call's own `ToolEnd` releases it.
            return;
        };
        for released in &out.released {
            notify(tap.as_ref(), key, released);
        }
        if out.written
            && let Some(ev) = &recorded
        {
            notify(tap.as_ref(), key, ev);
        }
        for released in &out.released_after {
            notify(tap.as_ref(), key, released);
        }
        if let Some((ts, to_write)) = out.flush {
            flush_transcript_events(&ts, &to_write);
        }
    }

    /// End every call agent `key`'s interrupted turn left in flight, with a
    /// failed `ToolEnd` saying it never returned (`reason`), and return those
    /// events so a frontend can pass them on.
    ///
    /// A call the interrupt moved out of the turn is not among them: it left
    /// the open-tools index when it was parked or waited out
    /// (`AgentRegistry::detach_open_tool`) and is ended by its own result. What
    /// is left was killed, and recording its end is what settles its block
    /// durably in the jsonl and releases a parked end held behind its id.
    ///
    /// Logged without touching the turn clock, like a parked end: the turn is
    /// over, and a `ToolEnd` counted against it would start its clock again.
    pub fn end_open_tools(&self, key: u64, reason: &str) -> Vec<StampedEvent> {
        let ends = self.open_tool_ends(key, reason);
        for ev in &ends {
            let (out, tap) = self.with(|v| {
                let Some(e) = v.iter_mut().find(|e| e.key == key) else {
                    return (None, None);
                };
                let tap = self.event_tap();
                (Some(log_event_on_entry(e, ev, false)), tap)
            });
            let Some(out) = out else {
                continue;
            };
            for released in &out.released {
                notify(tap.as_ref(), key, released);
            }
            if out.written {
                notify(tap.as_ref(), key, ev);
            }
            for released in &out.released_after {
                notify(tap.as_ref(), key, released);
            }
            if let Some((ts, to_write)) = out.flush {
                flush_transcript_events(&ts, &to_write);
            }
        }
        ends
    }

    /// Mark call `id` of agent `key` as moved out of its turn (parked or waited
    /// out): it is no longer in flight there, so a later call reusing the id is
    /// told apart from it when its end is recorded
    /// ([`Self::record_parked_tool_end`]).
    pub(crate) fn detach_open_tool(&self, key: u64, id: &str) {
        self.update(key, |e| {
            e.events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .detach_open_tool(id);
        });
    }

    /// The failed `ToolEnd` every tool call still open on agent `key` never got,
    /// explained by `reason` — empty when the agent has nothing in flight.
    ///
    /// A turn that crashes unwinds between a call's `ToolStart` and the
    /// `ToolEnd` its completion would have emitted, so every view of that agent
    /// is left painting the call as still running: a spinner that never stops.
    /// That is the same shape [`crate::transcript::settle_restored_entries`]
    /// repairs for a session read back from disk, but it cannot be the same
    /// repair: that one edits already-folded [`crate::Entry`]s, and a *live*
    /// crash has to settle the thing the entries are folded FROM. So this hands
    /// back events. Emitted the way the turn's own events are emitted, they
    /// reach the TUI and the durable jsonl through the one
    /// fold ([`crate::transcript::apply_event`]) they already share, rather
    /// than being patched into one renderer and missing in the others.
    ///
    /// The caller emits them rather than this recording them itself, because the
    /// two crash paths hand their events on differently — a driven turn wraps
    /// [`Self::record`] in the watcher's callback, a delegated run calls it
    /// directly — and only the caller knows which.
    pub fn open_tool_ends(&self, key: u64, reason: &str) -> Vec<StampedEvent> {
        self.with(|v| {
            let Some(e) = v.iter().find(|e| e.key == key) else {
                return Vec::new();
            };
            let log = e
                .events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            log.open_tools()
                .iter()
                .map(|t| {
                    e.stamp.stamp(AgentEvent::ToolEnd {
                        id: t.id.clone(),
                        name: t.name.clone(),
                        result: format!("(this call never returned — {reason})"),
                        ok: false,
                    })
                })
                .collect()
        })
    }

    /// The canonical-event counter of agent `key`, when it is registered.
    pub fn stamp_source(&self, key: u64) -> Option<Arc<crate::StampSource>> {
        self.with(|v| {
            v.iter()
                .find(|e| e.key == key)
                .map(|e| Arc::clone(&e.stamp))
        })
    }

    /// Attach a durable transcript writer to agent `key` at `path`, if it does not
    /// already have one. Opens the file in **append** mode
    /// (`crate::transcript_log::TranscriptLog::append`): the main
    /// agent's id is stable across resumes, so a resumed session continues its
    /// existing jsonl rather than starting a second one.
    ///
    /// This is how the main agent joins the sub-agents' durable-transcript path:
    /// once attached, every event `record`ed against it appends to the jsonl, so
    /// its on-disk transcript is written incrementally instead of the whole
    /// `Vec<Entry>` being re-serialized into the session `.json` on every round.
    ///
    /// Best-effort and idempotent: a failed open leaves the agent without a writer
    /// (recording still works, just not to disk) rather than breaking the turn, and
    /// a second call while one is attached is a no-op — [`Self::detach_transcript`]
    /// is what a session switch uses to point it at the next file.
    pub fn attach_transcript(&self, key: u64, path: &std::path::Path) {
        // Opening the file is done outside the registry lock; the has/​set checks
        // are only ever driven from the single UI thread, so the window between
        // them cannot race a second attach.
        if self.with(|v| v.iter().any(|e| e.key == key && e.transcript.is_some())) {
            return;
        }
        let Ok(writer) = crate::transcript_log::TranscriptLog::append(path) else {
            return;
        };
        let highest = writer.highest_seq();
        let writer = Arc::new(Mutex::new(writer));
        self.update(key, |e| {
            if e.transcript.is_none() {
                e.transcript = Some(writer);
                // A continued agent's fresh events must not reuse a sequence
                // already persisted in the log it just attached to.
                if let Some(h) = highest {
                    e.stamp.seed_above(h);
                }
            }
        });
    }

    /// Drop agent `key`'s transcript writer, so the next
    /// [`Self::attach_transcript`] opens a different session's file. A session
    /// switch (`/new`, `/resume`) uses this: without it, the new session's events
    /// would append onto the one we just left.
    ///
    /// The log is being re-pointed at another conversation, so nothing held
    /// for the old one may be released into the next: asides waiting on an
    /// open thought are written to the old one now, as the end of that thought,
    /// and parked ends waiting on a reused id are dropped.
    pub fn detach_transcript(&self, key: u64) {
        let (released, tap) = self.with(|v| {
            let Some(e) = v.iter_mut().find(|e| e.key == key) else {
                return (Vec::new(), None);
            };
            let released = close_reasoning_stream(e);
            e.transcript = None;
            e.events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .held_parked_ends
                .clear();
            (released, self.event_tap())
        });
        for ev in &released {
            notify(tap.as_ref(), key, ev);
        }
    }

    /// Agent `key`'s events from `from` onwards, and the new cursor.
    ///
    /// A frontend keeps a cursor per pane and folds what it hasn't seen yet, so a
    /// pane opened long after the agent started still shows the whole run — and one
    /// that was never opened costs nothing to keep up to date.
    pub fn events_since(&self, key: u64, from: usize) -> Option<(Vec<AgentEvent>, usize)> {
        let (timed, next) = self.timed_events_since(key, from)?;
        Some((
            timed.into_iter().map(|(ev, _)| ev.into_event()).collect(),
            next,
        ))
    }

    /// [`Self::events_since`], each event with when the agent recorded it.
    pub fn timed_events_since(
        &self,
        key: u64,
        from: usize,
    ) -> Option<(Vec<(StampedEvent, std::time::Instant)>, usize)> {
        self.with(|v| {
            let e = v.iter().find(|e| e.key == key)?;
            let log = e
                .events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Some(log.since_timed(from))
        })
    }

    /// Release agent `key`'s events before `upto` — its reader has folded them
    /// into its view and will never ask for them again.
    ///
    /// Without this the record is an ever-growing second copy of the transcript:
    /// one entry per streamed token delta, for the life of the session.
    pub fn compact(&self, key: u64, upto: usize) {
        self.update(key, |e| {
            e.events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .compact(upto);
        });
    }
}
