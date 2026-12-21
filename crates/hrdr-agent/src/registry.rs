//! The agent registry: every agent in the session — the one the user talks to
//! and every agent it delegated to — as entries of one kind, in one list.
//!
//! A frontend *addresses* an agent through here: steer it mid-turn, watch its
//! output, drive another turn on it. Which agent it is changes nothing about how
//! that works, which is the point of the registry existing. The session's own
//! agent is the entry at [`MAIN_KEY`]; a delegated one takes the next key. The
//! only asymmetries are its retention (below) and what a delegated agent's
//! *configuration* gives it — never a second code path.
//!
//! A delegated agent used to be unreachable: `SubagentTool` built it inside its
//! spawned task, handed `run` a throwaway steering queue, and dropped the whole
//! `Agent` when the task ended. Its output survived only as a flat log string.
//! The registry retains the `Agent` itself, along with the very steering queue
//! its `run` is draining, so every agent is as addressable as the first one.
//!
//! **Retention.** A delegated agent is kept while it is running, while its
//! result is still owed to its caller, or while a frontend has [`pinned`] it
//! (because the user is looking at it). Once it is finished, delivered, and
//! unpinned, it is pruned — see [`AgentRegistry::prune`]. The prune runs inside
//! the agent, so a frontend that never pins (the headless CLI, a test) cannot
//! leak agents by simply not participating. Two entries are never pruned: the
//! session's own agent ([`AgentEntry::owns_session`]) and a run restored from a
//! saved session ([`AgentEntry::restored`]), which is history rather than work
//! and would not be re-registered by anything until the next adopt.
//!
//! [`pinned`]: AgentEntry::pinned

use std::sync::{Arc, Mutex};

use futures_util::FutureExt;
use tokio::task::JoinHandle;

use crate::messaging::SendStatus;
use crate::router::{EMPTY_MESSAGE, Refused, over_limit_message};
use crate::{Agent, Envelope, Mailbox, Origin};

/// The session's own agent, in the same registry as every delegated one.
///
/// It is not a different *kind* of thing — it is the agent that happens to have
/// been there first. Registering it here is what lets a frontend build its view
/// the same way for all of them: replay the agent's record. Keys from
/// [`AgentRegistry::next_id`] start at 1, so this never collides.
pub const MAIN_KEY: u64 = 0;

/// What a same-session relay answers when the sending key names no entry.
const SENDER_UNREGISTERED: &str = "calling sub-agent is no longer registered";

/// Queue presentation preserves peer provenance without exposing terminal
/// controls. A harness note (`/goal <text>`'s, [`Origin::System`]) is not
/// listed: it is not a message anyone typed or sent, so it does not show among
/// the queued ones (`None`).
pub(crate) fn pending_display(envelope: &Envelope) -> Option<String> {
    match &envelope.from {
        Origin::Peer(sender, kind) => Some(sender.presentation(&envelope.body.display, *kind)),
        Origin::System => None,
        _ => Some(envelope.body.display.clone()),
    }
}

/// An agent's own record of what it has emitted, in order. Shared between the
/// running agent (which appends) and a frontend (which replays).
///
/// Consumed events are dropped once every reader has seen them
/// ([`Events::compact`]), so a long session does not retain every token delta
/// it ever streamed — `base` keeps cursors stable across that.
#[derive(Default)]
pub struct Events {
    events: std::collections::VecDeque<crate::AgentEvent>,
    /// When each of `events` was recorded, index for index: the moment the
    /// agent did it, which a reader that catches up later cannot know.
    recorded_at: std::collections::VecDeque<std::time::Instant>,
    /// Absolute index of `events[0]` — cursors are absolute, so compaction is
    /// invisible to a reader.
    base: usize,
    /// The tool calls started here and not yet ended, in start order.
    ///
    /// Kept beside the log rather than derived from it, because the log is not a
    /// durable record: a frontend that keeps up compacts each event away as it
    /// folds it ([`Events::compact`]), so by the time a turn crashes the
    /// `ToolStart` whose entry is still spinning has usually already been
    /// dropped. This index survives that, which is what lets a crashed turn
    /// close the calls it left open (see [`AgentRegistry::open_tool_ends`]).
    open_tools: Vec<OpenTool>,
    /// `ToolEnd`s of calls an interrupted turn moved out of itself, held back
    /// because a later call with the same id is in flight (a server that numbers
    /// its calls per response reuses `call_0`). The transcript closes the
    /// newest open block with an id, so written now the end would settle that
    /// later call's block; it is written right after that call's own `ToolEnd`,
    /// when the parked block is the open one again. See
    /// [`AgentRegistry::record_parked_tool_end`].
    held_parked_ends: Vec<crate::AgentEvent>,
}

/// How much of a running call's streamed output [`OpenTool`] keeps: enough to
/// hold its last line, never the whole stream. A line longer than this is kept
/// from its end.
const OPEN_TOOL_OUTPUT_TAIL_MAX_BYTES: usize = 4 * 1024;

/// One tool call in flight on an agent: what it is, since when, and the tail of
/// what it has printed so far — what a parent is told about a sub-agent it
/// cannot see ([`OpenTool::last_output_line`]).
#[derive(Debug, Clone)]
pub struct OpenTool {
    pub id: String,
    pub name: String,
    /// When its `ToolStart` was recorded.
    pub started: std::time::Instant,
    /// The end of its streamed output, at most
    /// [`OPEN_TOOL_OUTPUT_TAIL_MAX_BYTES`], cut on a char boundary.
    output_tail: String,
}

impl OpenTool {
    fn new(id: &str, name: &str) -> Self {
        Self {
            id: id.to_string(),
            name: name.to_string(),
            started: std::time::Instant::now(),
            output_tail: String::new(),
        }
    }

    fn push_output(&mut self, chunk: &str) {
        // Only a chunk's own tail can survive, so copy no more than that.
        let chunk = output_tail(chunk);
        let excess =
            (self.output_tail.len() + chunk.len()).saturating_sub(OPEN_TOOL_OUTPUT_TAIL_MAX_BYTES);
        if excess > 0 {
            let cut = self.output_tail.ceil_char_boundary(excess);
            self.output_tail.drain(..cut);
        }
        self.output_tail.push_str(chunk);
    }

    /// The last line of output this call has printed that is not blank
    /// ([`last_output_line`]). `None` until it has printed something.
    pub fn last_output_line(&self, max_chars: usize) -> Option<String> {
        last_output_line(&self.output_tail, max_chars)
    }
}

/// The last [`OPEN_TOOL_OUTPUT_TAIL_MAX_BYTES`] of `output`, cut on a char
/// boundary.
fn output_tail(output: &str) -> &str {
    let start =
        output.ceil_char_boundary(output.len().saturating_sub(OPEN_TOOL_OUTPUT_TAIL_MAX_BYTES));
    &output[start..]
}

/// The last line of `output` that is not blank, as one line of plain text:
/// read from the end of the output only ([`output_tail`]), escape sequences
/// dropped and what a carriage return overwrote reduced to what a terminal
/// would show ([`hrdr_tools::ansi::clean`]), every other control character
/// turned into a space, and cut to `max_chars`. `None` when nothing but blank
/// lines was printed.
pub(crate) fn last_output_line(output: &str, max_chars: usize) -> Option<String> {
    let cleaned = hrdr_tools::ansi::clean(output_tail(output));
    let line = cleaned.lines().rev().find(|l| !l.trim().is_empty())?;
    Some(hrdr_tools::truncate_inline(
        one_plain_line(line).trim(),
        max_chars,
    ))
}

/// `text` with every control character turned into a space, so it cannot
/// break the line it is quoted on.
pub(crate) fn one_plain_line(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

impl Events {
    pub fn push(&mut self, ev: crate::AgentEvent) {
        match &ev {
            crate::AgentEvent::ToolStart { id, name, .. } => {
                self.open_tools.push(OpenTool::new(id, name));
            }
            crate::AgentEvent::ToolOutput { id, chunk } => {
                if let Some(open) = self.open_tools.iter_mut().rev().find(|t| &t.id == id) {
                    open.push_output(chunk);
                }
            }
            crate::AgentEvent::ToolEnd { id, .. } => self.open_tools.retain(|t| &t.id != id),
            _ => {}
        }
        self.events.push_back(ev);
        self.recorded_at.push_back(std::time::Instant::now());
    }

    /// The tool calls still running, in start order. A round can put several in
    /// flight at once — a batch of read-only calls runs concurrently — so this
    /// is a list, not a single call.
    pub fn open_tools(&self) -> &[OpenTool] {
        &self.open_tools
    }

    /// Append `events` in order, each `ToolEnd` followed by the parked ends held
    /// for its id ([`Self::held_parked_ends`]): once a call reusing a parked
    /// call's id has ended, the parked block is the open one with that id again,
    /// so its end can only reach it. Returns everything appended, in order — what
    /// the durable transcript has to write.
    pub(crate) fn push_releasing(
        &mut self,
        events: Vec<crate::AgentEvent>,
    ) -> Vec<crate::AgentEvent> {
        let mut written = Vec::with_capacity(events.len());
        for ev in events {
            let released: Vec<crate::AgentEvent> = match &ev {
                crate::AgentEvent::ToolEnd { id, .. } if !self.held_parked_ends.is_empty() => {
                    let (released, held) = std::mem::take(&mut self.held_parked_ends)
                        .into_iter()
                        .partition(
                            |h| matches!(h, crate::AgentEvent::ToolEnd { id: h, .. } if h == id),
                        );
                    self.held_parked_ends = held;
                    released
                }
                _ => Vec::new(),
            };
            self.push(ev.clone());
            written.push(ev);
            for r in released {
                self.push(r.clone());
                written.push(r);
            }
        }
        written
    }

    /// Take the newest in-flight call `id` out of [`Self::open_tools`]: an
    /// interrupted turn moved it out of itself (parked or waited out), so it is
    /// no longer this agent's call in flight, and a later call reusing the id
    /// is told apart from it.
    pub(crate) fn detach_open_tool(&mut self, id: &str) {
        if let Some(i) = self.open_tools.iter().rposition(|t| t.id == id) {
            self.open_tools.remove(i);
        }
    }

    /// Forget what was in flight — a fresh turn is starting on this agent, and
    /// nothing from the last one is still running (see
    /// [`AgentRegistry::begin_turn`]).
    pub fn clear_open_tools(&mut self) {
        self.open_tools.clear();
    }

    /// Everything from absolute index `from`, and the cursor to resume at. A
    /// cursor behind what has been compacted away yields what is still held —
    /// never a panic, and never a replay of something already folded in.
    pub fn since(&self, from: usize) -> (Vec<crate::AgentEvent>, usize) {
        let (timed, next) = self.since_timed(from);
        (timed.into_iter().map(|(ev, _)| ev).collect(), next)
    }

    /// [`Self::since`], each event with when it was recorded.
    pub fn since_timed(
        &self,
        from: usize,
    ) -> (Vec<(crate::AgentEvent, std::time::Instant)>, usize) {
        let start = from.saturating_sub(self.base).min(self.events.len());
        let tail = self
            .events
            .iter()
            .zip(self.recorded_at.iter())
            .skip(start)
            .map(|(ev, at)| (ev.clone(), *at))
            .collect();
        (tail, self.base + self.events.len())
    }

    /// Drop everything before `upto` — the reader has folded it into its view.
    pub fn compact(&mut self, upto: usize) {
        let drop = upto.saturating_sub(self.base).min(self.events.len());
        self.events.drain(..drop);
        self.recorded_at.drain(..drop);
        self.base += drop;
    }

    pub fn len(&self) -> usize {
        self.base + self.events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }
}

/// One agent's background-task registry paired with its owning display label
/// (`None` for the session's main agent, `Some(owner)` for a delegated
/// sub-agent).
pub type BackgroundTaskSource = (Option<String>, Arc<Mutex<Vec<hrdr_tools::BackgroundTask>>>);

/// An agent's event record, shared between the agent and its frontend.
pub type EventLog = Arc<Mutex<Events>>;

/// A fresh, empty event log.
pub fn event_log() -> EventLog {
    Arc::new(Mutex::new(Events::default()))
}

/// What happened to a prompt handed to an agent — see [`AgentRegistry::send_prompt`].
#[derive(Debug)]
pub enum PromptDelivery {
    /// The message was queued on the agent's mailbox: a turn in flight takes it
    /// at its next round boundary, and an agent that had finished and is still
    /// retained starts another turn over it with its context intact.
    Delivered,
    /// The message did not reach the agent: it was idle or gone (released,
    /// cancelled, never started), so **nothing was delivered** and no turn was
    /// started.
    Declined,
    /// The agent was live but its mailbox refused the message at one of its
    /// bounds, so **nothing was delivered** and no turn was started.
    QueueFull,
    /// The message is larger than the agent's whole queue budget, so it could
    /// never be delivered — not even to an empty queue. **Nothing was queued.**
    TooLarge,
}

/// Why a finished run has nothing left to steer — what a
/// [`PromptDelivery::Declined`] turned out to be, read back off the entry so the
/// message can say which end the run had.
///
/// The ways it can end are not the same thing to say: a window that closed
/// released a wait that had been there and can be quoted, while a run with
/// nothing waiting behind it left no wait to release, so naming a window for it
/// describes a wait the run never had. Neither is the never-release sentinel,
/// which closes nothing and has no window to quote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeclineReason {
    /// Nothing was left behind the entry to take the prompt: its turn failed, a
    /// cancel took the wait it had, or it never settled at all. None of those
    /// released it by time, so no window is named.
    NothingWaiting,
    /// Its wait ran out: the settle is past the window that wait armed, quoted
    /// here as the message should name it — the window the run was actually
    /// held for, which a config reload since need not agree with.
    WindowClosed(String),
    /// The never-release sentinel was in force: no window to be inside or past,
    /// and none to quote.
    NoWindow,
}

/// What [`AgentRegistry::release`] decided for a delegated run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReleaseOutcome {
    /// The settled run was dropped from the registry (its `Agent`, mailbox,
    /// transcript handle, and retention bookkeeping are gone; the transcript
    /// file on disk and session cost totals remain untouched).
    Released,
    /// The run is still active — a turn is in flight, the run has not settled,
    /// or a queued steer is waking its retained worker — so releasing it would
    /// drop work in flight.
    Running,
    /// The run has settled, but its report has not been delivered to its parent
    /// yet, so releasing it would throw away the answer the parent is waiting
    /// for.
    ReportOwed,
    /// No background sub-agent entry with this key exists (already gone,
    /// [`MAIN_KEY`], restored history, or not a background sub-agent).
    NotFound,
}

/// What [`AgentRegistry::continue_or_finish`] decided for a turn that just
/// ended.
pub enum TurnEnd {
    /// Another message is already queued: run it as the next turn.
    Continue,
    /// Nothing queued. The agent is idle, still addressable for its retention
    /// window; the `Notify` fires when [`AgentRegistry::send_prompt`] accepts a
    /// further prompt, which [`AgentRegistry::await_steer`] waits on.
    Retained(Arc<tokio::sync::Notify>),
    /// The entry was released while the turn ran.
    Gone,
}

/// How a turn ended, for whoever asked for it.
#[derive(Debug, Default)]
pub struct TurnOutcome {
    /// What went wrong, rendered for the user. `None` when the turn completed.
    pub error: Option<String>,
    /// The turn **panicked** rather than failing cleanly. A frontend that shares
    /// the terminal with the panic hook needs to know: the hook has already left
    /// the alt screen, so the display must be restored before drawing again.
    pub panicked: bool,
}

/// Best-effort text of a caught panic payload, for turning a crashed turn into a
/// reported error instead of a hung spinner.
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_string()
    }
}

/// A sub-agent run that came back from a saved session: the durable record it was
/// spawned with, and the transcript it was showing when the process ended.
///
/// Shared behind an `Arc` between the registry entry and the pane displaying it, so
/// the pane's per-frame diff is a pointer comparison and the history is installed
/// once rather than rebuilt (or re-cloned) every frame.
pub struct RestoredRun {
    /// The persisted pointer and scope, exactly as recorded at spawn.
    pub record: crate::PersistedSubagentRun,
    /// What the run's saved state folded to: its messages' display transcript, or
    /// the one line that says the transcript is gone.
    pub history: Vec<crate::Entry>,
    /// Why rebuilding this run into a live steerable `Agent` failed closed, when
    /// it stayed view-only. `None` for a run that rebuilt cleanly or was
    /// registered directly as view-only history without attempting a rebuild.
    pub rebuild_error: Option<String>,
}

/// What a finished delegated run keeps so it stays addressable: when it settled,
/// and — while its own task is still waiting — the handle that wakes that wait.
///
/// Default is "not a finished run": no time, no wait. A run stamps
/// [`Retention::finished_at`] the moment its report is published, so the window
/// starts from the settle rather than from the first prune after it.
#[derive(Clone, Default)]
pub struct Retention {
    /// When the run last settled or was cancelled. `None` while it runs.
    pub finished_at: Option<std::time::SystemTime>,
    /// The run was cancelled while a stretch was still running **and** no report
    /// was owed to the parent, so the report that stretch would have produced was
    /// discarded and none is coming. Set only for that case — a cancel that finds
    /// a report still owed leaves it `false`, since that report stays deliverable —
    /// which is what lets `session_message` tell a discarded run from one that finished,
    /// since the background row is pruned before this entry is.
    pub cancelled: bool,
    /// Set while the run's own task waits for one more prompt inside the window
    /// ([`AgentRegistry::await_steer`]). [`AgentRegistry::send_prompt`] accepts an
    /// idle agent **only** when this is `Some`, and fires it; an entry that is
    /// finished without one — its turn failed, or it was cancelled, released, or
    /// past its window — has nothing behind it to run a turn.
    pub linger: Option<Arc<tokio::sync::Notify>>,
    /// The retention window that wait armed, recorded as it armed it
    /// ([`AgentRegistry::await_steer`]). A refused prompt reads the boundary the
    /// wait actually ran to, rather than a config a reload has moved since — the
    /// window in force is set at the settle and the wait keeps it. `None` for a
    /// run that settled with no wait behind it (a failed turn), and while it runs.
    pub armed_window: Option<std::time::Duration>,
}

/// A live sibling sub-agent in the same session, as returned by
/// [`AgentRegistry::sibling_peers`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SiblingPeer {
    /// Frontend registry key for this sibling.
    pub key: u64,
    /// Model-facing background task id (`task#<bg_id>`).
    pub bg_id: u64,
    /// Human-readable task label.
    pub label: String,
    /// Whether a turn is currently in flight on this sibling.
    pub running: bool,
}

/// One agent the frontend can address — the session's own, or a delegated one.
///
/// Deliberately not `Debug`: it holds an `Agent`, whose config carries an API
/// key.
pub struct AgentEntry {
    /// Frontend-facing identity, unique across every agent in the session.
    pub key: u64,
    /// The background run id (`task#N`) the model sees, when this is a background
    /// run. `None` otherwise — a blocking or session agent the model never names.
    pub bg_id: Option<u64>,
    /// The `task` tool call that spawned it, when there was one.
    pub tool_id: Option<String>,
    pub label: String,
    pub model: String,
    /// Provider this sub-agent runs on, when it names one. Shown on the parent's
    /// `task` block, which reports *what was delegated to* rather than replaying
    /// the sub-agent's output.
    pub provider: Option<String>,
    /// Endpoint it is talking to — it need not be the parent's (a sub-agent can
    /// be delegated to a different provider entirely).
    pub base_url: String,
    /// Reasoning effort in force for *this* agent.
    pub effort: Option<String>,
    /// Whether this agent compacts itself when its context fills, and the buffer it
    /// keeps below the window. Both are per-agent — a sub-agent on a small local
    /// model has its own — and they set where its context gauge turns red.
    pub auto_compact: bool,
    pub compaction_reserved: u32,
    /// The token count this agent would actually compact at, resolved from its
    /// own policy (configured size, window, reserve and floor) — the threshold
    /// its context gauge turns red at. `None` when it cannot decide: an unset
    /// size with an unknown window, or a share whose window is not known yet.
    /// The `auto_compact` toggle is applied by whoever draws the gauge, not here.
    pub auto_compact_at: Option<u32>,
    /// The filesystem confinement this agent's tools enforce — what a frontend
    /// shows as the sandbox badge on the status bar. Set once from the agent's
    /// policy at registration; it is fixed for the agent's lifetime.
    pub sandbox: hrdr_tools::SandboxMode,
    /// This agent's TODO list — the live one its todo tools write. Every agent
    /// has its own; a frontend showing this agent shows *its* list.
    pub todos: Arc<Mutex<Vec<hrdr_tools::TodoItem>>>,
    /// This agent's goal — the live one its goal tools write.
    pub goal: Arc<Mutex<Option<hrdr_tools::Goal>>>,
    /// This agent's background task registry — the live one its `shell` tool
    /// writes detached commands into. Every agent owns delivery and retention of
    /// its own rows; exposing the handle here lets frontends observe background
    /// commands session-wide without holding the registry lock while rendering.
    pub background_tasks: Arc<Mutex<Vec<hrdr_tools::BackgroundTask>>>,
    /// Its own token/cost counters, folded from every call it makes — by
    /// [`AgentRegistry::send_prompt`] for a turn the user drove, and by the `task`
    /// tool for the delegated run. A frontend showing this agent reads its usage
    /// from here; nothing has to be watching for the figures to be right.
    pub usage: crate::AgentUsage,
    /// **Everything this agent has emitted**, in order — the record a frontend
    /// replays to build its transcript ([`AgentRegistry::events_since`]).
    ///
    /// The agent keeps it itself because it is the agent's own history, and
    /// because the alternative does not work: a *background* sub-agent's `task`
    /// call returns the moment it is spawned, so there is no live tool call left
    /// to stream its output through — it emitted nothing to a frontend at all, and
    /// its pane stayed empty however long it worked. A blocking one streamed only
    /// flattened text through its parent's call, so its tool calls rendered as
    /// prose. Recording the events themselves fixes both, and means a frontend
    /// that attaches late still sees the whole run.
    pub events: EventLog,
    /// Whether the model's thinking stream is open — the last recorded event
    /// was a `Reasoning` delta. A notice (or another aside, such as a parked
    /// call's `ToolEnd`) arriving while it is open is deferred (see
    /// [`AgentEntry::pending_notices`]) so the thinking block is never split
    /// into two running halves.
    pub reasoning_open: bool,
    /// Notices and other asides that arrived while the thinking stream was
    /// open, in order.
    /// Written to the event log and the durable transcript together, just
    /// before whatever event closes the stream, so the record reads
    /// `[reasoning][notice][closing]` and the fold shows one complete thought
    /// with the notice below it.
    pub pending_notices: Vec<crate::AgentEvent>,
    /// The clock on its current turn: how long the model has worked, its
    /// throughput, whether it is inferring or waiting on a tool. Every agent has
    /// turns, so every agent has one — a frontend showing this agent shows *its*
    /// loader, not the main agent's.
    pub turn: crate::TurnStats,
    /// The agent itself, retained so a frontend can drive a further turn on it
    /// once its delegated task has landed.
    ///
    /// `None` for a run **restored** from a saved session ([`AgentEntry::restored`]):
    /// nothing builds an `Agent` for it until slice 2 rebuilds one from the scope
    /// that run was spawned with. A restored entry that held a default-built agent
    /// would carry the full write-capable tool set a read-only run never had — the
    /// tool set is decided at construction, so "we only hold it, never run it" is
    /// not a guarantee, and the run is view-only until the scope can be rebuilt
    /// exactly.
    pub agent: Option<Arc<tokio::sync::Mutex<Agent>>>,
    /// The mailbox its `run` is draining. Push here to inject a message into the
    /// turn already in flight.
    pub mailbox: Arc<Mailbox>,
    /// A turn is in flight on this agent (a delegated task, or one the user drove
    /// from its view).
    pub running: bool,
    /// It is summarizing its own context — a `/compact`, or a self-compaction it
    /// decided on when its window filled. The agent sets this: it is the one that
    /// knows, and a sub-agent compacting itself on a small local model is exactly as
    /// worth showing as the main agent doing it.
    pub compacting: bool,
    /// Its delegated task has finished.
    pub done: bool,
    /// Its result has reached the main agent (a blocking tool result, or a
    /// delivered background answer). Until then it is owed and must be kept.
    pub delivered: bool,
    /// A frontend is displaying it, so it must be kept even once finished and
    /// delivered. The frontend clears this when it stops showing it.
    pub pinned: bool,
    /// This agent's durable transcript writer (append-only jsonl), when it has
    /// one. Every event recorded against this agent — its delegated run OR a
    /// steered turn — is appended here, so the on-disk transcript is complete
    /// regardless of which path drove the turn.
    pub transcript: Option<std::sync::Arc<std::sync::Mutex<crate::transcript_log::TranscriptLog>>>,
    /// The directory this run's transcript is written to, when it has one — half
    /// of the run's durable identity ([`AgentEntry::transcript_stem`] is the
    /// other). `None` for the session's own agent and for a run that never got a
    /// transcript.
    ///
    /// Here so [`AgentRegistry::register_restored_run`] can tell "a run this
    /// process still has live" from "a pointer from the saved session" without
    /// asking the transcript file, which may not have opened.
    pub transcript_dir: Option<std::path::PathBuf>,
    /// The file stem of this run's transcript in
    /// [`AgentEntry::transcript_dir`] (`NNN-<slug>`).
    pub transcript_stem: Option<String>,
    /// The saved session this row was **restored** from, when it did not come from
    /// a run spawned in this process. `None` for every live agent.
    ///
    /// A restored run has no live events — its own `Agent`, its mailbox and its
    /// event log all died with the process that ran it — so its pane's
    /// transcript comes from [`RestoredRun::history`] instead of a replay. Slice 2
    /// is what gives it an `Agent` again: it rebuilds one from
    /// [`RestoredRun::record`]'s scope (`read_only`, `allowed_tools`, `sandbox`,
    /// model, endpoint) and **never** from a default. Until then it is view-only.
    pub restored: Option<Arc<RestoredRun>>,
    /// When a delegated run settled, and the wait its task holds while it stays
    /// addressable for one more prompt. See [`Retention`].
    ///
    /// Kept on the entry rather than in a side map because it is a property of
    /// *this* run: `AgentEntry::disposable` decides retention from it, and
    /// `task_cancel` stamps it for a run it aborted mid-flight.
    pub retention: Retention,
    /// Whether this background sub-agent is currently granted same-session peer
    /// DM access to its live siblings. Always `false` by default and dropped
    /// automatically when the task ends, is cancelled, or is released.
    pub peer_access: bool,
}

impl AgentEntry {
    /// This is the agent the session belongs to. **The one asymmetry**, stated
    /// here so nobody restates it: it is never pruned and never unpinned, because
    /// it is the conversation rather than a task within it. Everything else about
    /// an agent is its configuration.
    pub fn owns_session(&self) -> bool {
        self.key == MAIN_KEY
    }

    /// Whether this entry is a **view-only** restored run — history from a
    /// previous session with no live [`Agent`] behind it. A restored run that
    /// rebuilt into a live steerable agent still keeps its [`Self::restored`]
    /// history for initial pane seeding, so `agent.is_none()` is what
    /// distinguishes view-only history from a live rebuilt run.
    pub fn is_view_only_restored(&self) -> bool {
        self.restored.is_some() && self.agent.is_none()
    }

    /// Whether this entry may be dropped: its work is done, its caller has its
    /// result, nobody is looking at it, and — for a delegated run — its retention
    /// window has passed.
    fn disposable(&self, window: std::time::Duration) -> bool {
        // A view-only restored row is not work — it is the session's own durable
        // history of a run that finished before this process started, and pruning
        // it would delete the only view of a transcript that still exists on disk
        // (nothing re-registers it until the next adopt).
        !self.owns_session()
            && !self.is_view_only_restored()
            && !self.running
            && self.done
            && self.delivered
            && !self.pinned
            && self.retention_passed(window)
    }

    /// Whether a finished delegated run's retention window is over. Everything
    /// that is not a delegated run (`bg_id` is the model-facing `task#N`) passes
    /// at once: only a `task` sub-agent is retained past its delivery, so one more
    /// prompt can reach the agent that has the context.
    ///
    /// A run whose own task is still waiting ([`Retention::linger`]) is never over:
    /// the task is what would run a further prompt, and the wait ends only by
    /// accepting one or by the same window closing — see
    /// [`AgentRegistry::await_steer`]. Pruning it here would drop the agent out
    /// from under a `send_prompt` that already reported `Delivered`.
    fn retention_passed(&self, window: std::time::Duration) -> bool {
        self.bg_id.is_none()
            || (self.retention.linger.is_none()
                && crate::turn_state::retention_expired(
                    self.retention.finished_at,
                    std::time::SystemTime::now(),
                    window,
                ))
    }
}

/// Remote peer delivery handles shared by the main agent's cross-session
/// messaging tools (`session_list`/`session_message`).
#[derive(Clone)]
pub struct RemotePeerContext {
    pub transport: Arc<crate::messaging::NetworkTransport>,
    pub peers: Arc<Vec<crate::messaging::PeerConfig>>,
    pub outbox: Arc<crate::messaging::Outbox>,
}

/// Live cross-session messaging handles attached to an [`AgentRegistry`] for
/// the main agent's role-aware messaging tools. Sub-agents have no
/// cross-session route; they only reach their own main and siblings in-process.
#[derive(Clone)]
pub struct CrossSessionPeerContext {
    pub messaging: tokio::sync::watch::Receiver<Option<Arc<crate::messaging::Messaging>>>,
    pub peer_discovery: Option<Arc<crate::messaging::PeerDiscovery>>,
    pub remote: Option<RemotePeerContext>,
}

/// Every agent in the session, shared between the agents and their frontend.
#[derive(Clone)]
pub struct AgentRegistry {
    entries: Arc<Mutex<Vec<AgentEntry>>>,
    /// Which turn currently owns each agent, as a monotonic counter bumped by
    /// [`Self::begin_turn`].
    ///
    /// A cancelled turn's [`RunGuard`] does not run at `abort()` — it runs
    /// whenever the runtime next polls the aborted task, which can be *after*
    /// its replacement has already started. Without this, the dying turn's
    /// guard marks the agent idle while the live one is mid-flight: the loader
    /// stops, the status bar lies, and a steer sent to it is refused as if the
    /// agent had finished. The guard carries the generation it was born with and
    /// stands down when it no longer matches.
    turns: Arc<Mutex<std::collections::HashMap<u64, u64>>>,
    /// The durable pointer of every sub-agent run this process spawned
    /// ([`crate::PersistedSubagentRun`]) — what a frontend folds into the
    /// session it saves so a resumed one can find the transcripts again.
    ///
    /// Beside the entries rather than on one: an entry is pruned once its answer
    /// is delivered, and the pointer must outlive that — the panes it restores
    /// are exactly the runs that are already finished.
    ///
    /// Replaced wholesale when a session is adopted ([`Self::set_subagent_runs`]):
    /// the runs of the session just left are not the adopted one's.
    runs: Arc<Mutex<Vec<crate::PersistedSubagentRun>>>,
    /// How long a finished delegated run stays addressable: the configured
    /// sub-agent retention window (`retention_subagent_purge_after`, resolved by
    /// [`AgentConfig::subagent_retention_window`]) unless a test or a frontend
    /// overrides it. [`std::time::Duration::MAX`] is the config's never-release
    /// sentinel: such a run stays until the process ends. The same window decides
    /// when its `BackgroundTask` row may be pruned and when the run's own task
    /// stops waiting for one more prompt.
    retention_window: Arc<Mutex<std::time::Duration>>,
    /// How long a finished background `shell` command keeps its registry row so
    /// `/background` can still show its output
    /// (`retention_command_purge_after`, resolved by
    /// [`AgentConfig::command_retention_window`]) unless a test or a frontend
    /// overrides it. [`std::time::Duration::MAX`] is the config's never-purge
    /// sentinel: the row stays until the process ends.
    command_retention_window: Arc<Mutex<std::time::Duration>>,
    /// Optional live cross-session messaging handles (local IPC watch + remote
    /// peer discovery / outbox), attached for the main agent's role-aware
    /// messaging tools. Sub-agents have no cross-session route.
    cross_session_messaging: Arc<Mutex<Option<CrossSessionPeerContext>>>,
    /// Wakes a frontend waiting on the main agent's mailbox when same-session
    /// ingress (a sub-agent's verified message) is queued there.
    main_wake: Arc<tokio::sync::Notify>,
    /// The session's id counter: every agent key, sub-agent `task#N`,
    /// sub-agent transcript number and background entry id in this session is
    /// minted here, so a sub-agent's `task#N`, its pane key and its `NNN-`
    /// transcript file are one number. Seeded on resume above every id the
    /// session file carries ([`crate::SessionState::highest_persisted_id`]).
    ids: hrdr_tools::SessionIds,
    /// The `(transcript_dir, transcript_stem)` of every run this process
    /// spawned ([`Self::record_subagent_run`]). Unlike `runs`, never replaced
    /// by an adopt: it is what tells a record this process may stamp
    /// ([`Self::finish_subagent_run`]) from one adopted from an earlier process.
    spawned_runs: Arc<Mutex<std::collections::HashSet<(std::path::PathBuf, String)>>>,
    /// The session's spend: the estimated USD of every model call made by any
    /// agent in it, and whether any call was left out of that total as
    /// unpriced. The session's agent takes both from here at construction
    /// ([`Self::session_spend`]) and hands them to every sub-agent it
    /// delegates to, so each call is added exactly once, by the agent that
    /// made it.
    ///
    /// Held here so [`Self::record`] folds the live total onto the main entry
    /// whenever *any* agent reports a call, rather than only when the main
    /// agent's own `Usage` event copies it there.
    cost_total: Arc<Mutex<f64>>,
    cost_partial: Arc<std::sync::atomic::AtomicBool>,
}

impl Default for AgentRegistry {
    fn default() -> Self {
        Self {
            entries: Default::default(),
            turns: Default::default(),
            runs: Default::default(),
            retention_window: Arc::new(Mutex::new(std::time::Duration::from_secs(
                crate::DEFAULT_RETENTION_SUBAGENT_PURGE_AFTER,
            ))),
            command_retention_window: Arc::new(Mutex::new(std::time::Duration::from_secs(
                crate::DEFAULT_RETENTION_COMMAND_PURGE_AFTER,
            ))),
            cross_session_messaging: Arc::new(Mutex::new(None)),
            main_wake: Arc::new(tokio::sync::Notify::new()),
            ids: hrdr_tools::SessionIds::new(),
            spawned_runs: Default::default(),
            cost_total: Default::default(),
            cost_partial: Default::default(),
        }
    }
}

type TranscriptWriter = Arc<Mutex<crate::transcript_log::TranscriptLog>>;

/// Record one event on an entry while the registry's entries lock is already
/// held, returning the transcript writer and copied events when the entry has
/// one so the caller can flush outside the lock.
pub(crate) fn record_event_on_entry(
    e: &mut AgentEntry,
    ev: &crate::AgentEvent,
) -> Option<(TranscriptWriter, Vec<crate::AgentEvent>)> {
    e.usage.record_event(ev);
    e.turn.record(ev);
    let aside = matches!(
        ev,
        crate::AgentEvent::Notice(_) | crate::AgentEvent::PeerRelayed { .. }
    );
    log_event_on_entry(e, ev, aside)
}

/// Close the entry's thinking stream and release the asides held behind it,
/// returning them for the caller to write ahead of whatever closes it — `None`
/// when nothing was open or held.
fn take_held_asides(e: &mut AgentEntry) -> Option<Vec<crate::AgentEvent>> {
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
/// with the aside below it.
fn log_event_on_entry(
    e: &mut AgentEntry,
    ev: &crate::AgentEvent,
    aside: bool,
) -> Option<(TranscriptWriter, Vec<crate::AgentEvent>)> {
    let mut to_write: Vec<crate::AgentEvent> = Vec::new();
    match ev {
        // A reasoning delta opens — or continues — the model's thinking stream.
        crate::AgentEvent::Reasoning(_) => {
            e.reasoning_open = true;
            to_write.push(ev.clone());
        }
        _ if aside && e.reasoning_open => {
            e.pending_notices.push(ev.clone());
        }
        _ => {
            // The stream is over: flush any held notices ahead of the event that
            // closed it.
            if let Some(mut held) = take_held_asides(e) {
                to_write.append(&mut held);
            }
            to_write.push(ev.clone());
        }
    }
    let to_write = e
        .events
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push_releasing(to_write);
    e.transcript.clone().map(|t| (t, to_write))
}

/// Close the entry's thinking stream where nothing else will — its turn
/// ended, or its log is being re-pointed — and write the asides held behind it
/// (a notice, a parked call's end) to the event log and the durable
/// transcript, so they are neither lost nor left to hold the next aside too.
fn close_reasoning_stream(e: &mut AgentEntry) {
    let Some(held) = take_held_asides(e) else {
        return;
    };
    let written = e
        .events
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push_releasing(held);
    if let Some(ts) = &e.transcript {
        flush_transcript_events(ts, &written);
    }
}

pub(crate) fn flush_transcript_events(ts: &TranscriptWriter, to_write: &[crate::AgentEvent]) {
    let mut w = ts.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    for ev in to_write {
        match crate::transcript_log::Record::from_event(ev) {
            Some(rec) => w.write(&rec),
            None => w.flush(),
        }
    }
}

impl AgentRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// How long a finished delegated run stays addressable.
    pub fn retention_window(&self) -> std::time::Duration {
        *self
            .retention_window
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    /// Move the retention window away from the configured default.
    ///
    /// [`Agent::new`](crate::Agent::new) sets it from
    /// [`crate::AgentConfig::subagent_retention_window`], and the frontend re-resolves it
    /// on a config reload for what comes next: a run that settles afterwards, and
    /// which transcripts the sweep is told to keep. A wait already inside
    /// [`Self::await_steer`] keeps the window it read when it started, and a
    /// refusal quotes that armed window rather than this one — what a refusal
    /// reads from here is only whether the session is the never-release sentinel,
    /// for an entry that armed no wait at all ([`Self::decline_reason`]). Public
    /// for tests too, which need to reach an expiry without waiting the shipped
    /// window out.
    pub fn set_retention_window(&self, window: std::time::Duration) {
        *self
            .retention_window
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = window;
    }

    /// How long a finished background `shell` command keeps its row for
    /// `/background`.
    pub fn command_retention_window(&self) -> std::time::Duration {
        *self
            .command_retention_window
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    /// Move the finished-command window away from the configured default.
    ///
    /// [`Agent::new`](crate::Agent::new) sets it from
    /// [`crate::AgentConfig::command_retention_window`], and the frontend re-resolves it
    /// on a config reload: the next `drain_background` prunes by the window the
    /// file now names, which is where the policy is read — the agent's
    /// `drain_background` holds no window of its own. Public for tests too, which
    /// need a short window without waiting one out.
    pub fn set_command_retention_window(&self, window: std::time::Duration) {
        *self
            .command_retention_window
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = window;
    }

    /// Why `key` has nothing left to steer, for the message a refused prompt
    /// (`PromptDelivery::Declined`) leaves behind. The end and, when a window
    /// closed it, the duration that message quotes are read off the entry — the
    /// window its own wait armed — so the two callers that word a refusal cannot
    /// name different ends or quote a different window for the same state. Only
    /// an entry that armed no wait reads the live window, and only to tell the
    /// never-release sentinel from an ordinary one.
    ///
    /// `None` when the key names no entry. Call it for a prompt that was
    /// refused; a run that still waits ([`Retention::linger`]) took the prompt
    /// instead.
    pub fn decline_reason(&self, key: u64) -> Option<DeclineReason> {
        let live = self.retention_window();
        let now = std::time::SystemTime::now();
        self.with(|v| {
            let e = v.iter().find(|e| e.key == key)?;
            // The window its wait armed, not whatever the config says by now: a
            // reload after the settle must not reclassify a wait that is already
            // over.
            let Some(window) = e.retention.armed_window else {
                // Nothing armed a wait, so no window can have released it: a
                // failed turn settles with no wait behind it, and the live window
                // must not type it — a reload that shortens the window would
                // otherwise turn that failed turn into a closed one. The
                // never-release sentinel still answers for itself.
                return Some(if live == std::time::Duration::MAX {
                    DeclineReason::NoWindow
                } else {
                    DeclineReason::NothingWaiting
                });
            };
            Some(if window == std::time::Duration::MAX {
                DeclineReason::NoWindow
            } else if e.retention.finished_at.is_none() {
                // Nothing settled here, so no window released it:
                // `retention_expired` reads a missing stamp as long expired.
                DeclineReason::NothingWaiting
            } else if crate::turn_state::retention_expired(e.retention.finished_at, now, window) {
                DeclineReason::WindowClosed(crate::turn_loop::format_duration(window))
            } else {
                DeclineReason::NothingWaiting
            })
        })
    }

    /// The transcript file stems (`<dir>/<stem>`, without a suffix) of every run
    /// this process still holds, so the retention sweep can leave them alone.
    ///
    /// A finished run's `End` frame is not final while the run can still be
    /// steered: a prompt inside the window runs another stretch, which appends to
    /// the same file. Compressing or purging it then unlinks the plaintext the
    /// writer still holds, and the stretch is lost. An entry is held while it is
    /// `running`, while its task waits ([`Retention::linger`]), or while its
    /// settle is still inside the live window; past that it is history the sweep
    /// owns.
    pub fn retained_transcript_stems(&self) -> std::collections::HashSet<std::path::PathBuf> {
        let window = self.retention_window();
        let now = std::time::SystemTime::now();
        self.with(|v| {
            v.iter()
                .filter(|e| {
                    e.bg_id.is_some()
                        && (e.running
                            || e.retention.linger.is_some()
                            || !crate::turn_state::retention_expired(
                                e.retention.finished_at,
                                now,
                                window,
                            ))
                })
                .filter_map(|e| {
                    Some(
                        e.transcript_dir
                            .as_ref()?
                            .join(e.transcript_stem.as_deref()?),
                    )
                })
                .collect()
        })
    }

    /// Mint the next id from the session's counter — an agent key, a `task#N`,
    /// a background entry id: one space for all of them.
    pub fn next_id(&self) -> u64 {
        self.ids.next()
    }

    /// The session's id counter, shared: a clone mints from the same space.
    pub fn ids(&self) -> hrdr_tools::SessionIds {
        self.ids.clone()
    }

    /// Run `f` over the entries under the lock. A poisoned lock is recovered
    /// rather than propagated: losing the pane list must never fail a turn.
    pub fn with<R>(&self, f: impl FnOnce(&mut Vec<AgentEntry>) -> R) -> R {
        let mut v = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        f(&mut v)
    }

    /// Snapshot every live agent's background-task registry paired with its
    /// display owner label (`None` for the session's main agent, `Some(owner)`
    /// for a delegated sub-agent).
    ///
    /// Releases the registry lock before returning so callers can inspect each
    /// agent's `background_tasks` one by one without ever nesting
    /// `AgentRegistry` -> `background_tasks` (which would invert the crate's
    /// `background_tasks` -> `AgentRegistry` lock order).
    pub fn background_task_sources(&self) -> Vec<BackgroundTaskSource> {
        self.with(|entries| {
            entries
                .iter()
                .filter(|e| !e.is_view_only_restored())
                .map(|e| {
                    let owner = if e.owns_session() {
                        None
                    } else if let Some(bg_id) = e.bg_id {
                        let label = e.label.trim();
                        if label.is_empty() {
                            Some(format!("task#{bg_id}"))
                        } else {
                            Some(format!("task#{bg_id} ({label})"))
                        }
                    } else {
                        let label = e.label.trim();
                        if label.is_empty() {
                            Some(format!("agent#{}", e.key))
                        } else {
                            Some(label.to_string())
                        }
                    };
                    (owner, Arc::clone(&e.background_tasks))
                })
                .collect()
        })
    }

    /// The generation of the turn that currently owns agent `key`.
    fn turn_gen(&self, key: u64) -> u64 {
        let g = self.turns.lock().unwrap_or_else(|p| p.into_inner());
        g.get(&key).copied().unwrap_or(0)
    }

    /// Register an agent.
    pub fn register(&self, entry: AgentEntry) {
        self.with(|v| v.push(entry));
    }

    /// Register the session's own agent, so it is an entry in the registry like
    /// every delegated one — same record, same counters, same chrome.
    ///
    /// This is what makes a frontend able to stop special-casing it: it builds
    /// this agent's view by replaying its record, exactly as it builds any
    /// other's. Idempotent.
    pub fn register_session(
        &self,
        agent: Arc<tokio::sync::Mutex<Agent>>,
        mailbox: Arc<Mailbox>,
        model: String,
        provider: Option<String>,
        base_url: String,
        usage: crate::AgentUsage,
    ) {
        // The sandbox policy is fixed for the agent's lifetime, so capture the
        // mode once here; a busy lock (impossible at registration time) falls
        // back to the unconfined default rather than failing the call.
        let sandbox = agent
            .try_lock()
            .map(|a| a.sandbox_policy().mode)
            .unwrap_or(hrdr_tools::SandboxMode::None);
        self.with(|v| {
            if v.iter().any(|e| e.key == MAIN_KEY) {
                return;
            }
            v.push(AgentEntry {
                key: MAIN_KEY,
                bg_id: None,
                tool_id: None,
                label: "main".to_string(),
                model,
                provider,
                base_url,
                // Republished by the agent itself the moment it attaches
                // (`Agent::attach_live`) — it is the source of these, not us.
                effort: None,
                auto_compact: true,
                compaction_reserved: 0,
                auto_compact_at: None,
                sandbox,
                todos: Default::default(),
                goal: Default::default(),
                background_tasks: Default::default(),
                usage,
                events: event_log(),
                reasoning_open: false,
                pending_notices: Vec::new(),
                turn: crate::TurnStats::default(),
                // Nobody delegated to it and nothing waits on its answer — the
                // reason `done`/`delivered` below are meaningless for it.
                agent: Some(agent),
                mailbox,
                running: false,
                compacting: false,
                // The session's agent is never finished, never owed, never pruned
                // (`AgentEntry::owns_session`).
                done: false,
                delivered: false,
                pinned: true,
                // Attached later via `attach_transcript`, once the session id is
                // assigned and its jsonl path is known — the same durable
                // event-fold transcript every delegated agent gets. `None` until
                // then (a brand-new session before its first save has no id yet).
                transcript: None,
                // The session's own transcript is not a delegated run's: nothing
                // restores it from a run pointer, so it has no durable run dir +
                // stem to be matched against one.
                transcript_dir: None,
                transcript_stem: None,
                // It is the live conversation.
                restored: None,
                retention: Default::default(),
                peer_access: false,
            });
        });
    }

    /// Register a run restored from a saved session as a **view-only** row.
    ///
    /// It is an [`AgentEntry`] like any other — same key space, same pane, same
    /// chrome — with three differences, each of which exists because nothing about
    /// it is live:
    ///
    /// * `agent` is `None`. No `Agent` is built for it: that would mean choosing a
    ///   tool set, and the default one is the full write-capable set the run may
    ///   never have had. Slice 2 rebuilds it from `record`'s recorded scope or not
    ///   at all — until then the row cannot be steered
    ///   ([`Self::send_prompt`] refuses an entry that is not running, and
    ///   [`Self::start_turn`] finds no agent).
    /// * `bg_id` is `None`. The row has no worker and no background row, so no
    ///   `task#N` may address it: tools that take an id would find an entry they
    ///   cannot act on. Its old `spawn_bg_id` stays on `record`, where only the
    ///   view-only refusal reads it. The durable id is the transcript's dir +
    ///   stem, which `record` carries.
    /// * `running: false`, `done: true`, `delivered: true` — it is history, not
    ///   work owed to anyone. `delivered: false` would make a main agent that never
    ///   asked for this run owe it a completion.
    ///
    /// `history` is the transcript its saved state folded to (a gone one carries the
    /// line that says so — see [`RestoredRun::history`]); `usage` its saved token
    /// counters, so the pane it opens shows what the run actually spent.
    ///
    /// **`None` when the run is already here, live.** A session adopted away and
    /// back keeps the registry entries of the runs this process spawned (they are
    /// not work from a previous process, and killing them would stop real work),
    /// while the adopted session file still carries their pointers — so registering
    /// the pointer would show the same run twice: once live and once restored.
    /// `(transcript_dir, transcript_stem)` is the run's durable identity
    /// (the key [`Self::record_subagent_run`] dedups on), so a live entry holding
    /// it means this record names a run already on screen, and the live row is
    /// the better one.
    pub fn register_restored_run(
        &self,
        record: crate::PersistedSubagentRun,
        history: Vec<crate::Entry>,
        usage: crate::AgentUsage,
    ) -> Option<u64> {
        self.register_restored_run_with_reason(record, history, usage, None)
    }

    /// Like [`Self::register_restored_run`], recording `rebuild_error` when a
    /// live rebuild failed closed so `session_message` and the TUI pane can explain
    /// why the run stayed view-only.
    pub fn register_restored_run_with_reason(
        &self,
        record: crate::PersistedSubagentRun,
        history: Vec<crate::Entry>,
        usage: crate::AgentUsage,
        rebuild_error: Option<String>,
    ) -> Option<u64> {
        let already_live = self.with(|v| {
            v.iter().any(|e| {
                e.agent.is_some()
                    && e.transcript_dir.as_deref() == Some(record.transcript_dir.as_path())
                    && e.transcript_stem.as_deref() == Some(record.transcript_stem.as_str())
            })
        });
        if already_live {
            return None;
        }
        let key = self.next_id();
        self.register(AgentEntry {
            key,
            bg_id: None,
            tool_id: None,
            label: record.label.clone(),
            model: record.model.model().to_string(),
            provider: Some(record.model.provider().to_string()),
            base_url: record.base_url.clone(),
            // Reasoning effort is a limit, not scope, and is deliberately not part
            // of the persisted record.
            effort: None,
            // Auto-compaction is the live agent's own policy, published by the
            // agent itself once it attaches — there is none here to publish it.
            auto_compact: true,
            compaction_reserved: 0,
            auto_compact_at: None,
            sandbox: record.sandbox,
            todos: Default::default(),
            goal: Default::default(),
            background_tasks: Default::default(),
            usage,
            events: event_log(),
            reasoning_open: false,
            pending_notices: Vec::new(),
            turn: crate::TurnStats::default(),
            agent: None,
            mailbox: Mailbox::new(),
            running: false,
            compacting: false,
            done: true,
            delivered: true,
            // The pane the user opens pins it; nothing else does.
            pinned: false,
            // Nothing more will be appended to this run's transcript from here:
            // the row is a view of what was already written.
            transcript: None,
            // The durable identity, kept for the same dedup on a later adopt.
            transcript_dir: Some(record.transcript_dir.clone()),
            transcript_stem: Some(record.transcript_stem.clone()),
            restored: Some(Arc::new(RestoredRun {
                record,
                history,
                rebuild_error,
            })),
            // History, not a finished run: nothing here waits for a prompt, and
            // the row is never pruned until the next adopt.
            retention: Default::default(),
            peer_access: false,
        });
        Some(key)
    }

    /// Whether `key` names a **view-only** run restored from a saved session — a
    /// row a frontend can read and cannot drive.
    ///
    /// Callers use this to refuse a conversation-scoped action rather than run it
    /// against an agent that is not the one on screen: [`Self::handle`] already
    /// answers `None` for such a key, and a frontend that substitutes its session
    /// agent for that `None` would act on the wrong conversation.
    pub fn restored(&self, key: u64) -> bool {
        self.with(|v| {
            v.iter()
                .find(|e| e.key == key)
                .is_some_and(AgentEntry::is_view_only_restored)
        })
    }

    /// Why view-only restored entry `key` could not be rebuilt into a live agent,
    /// if a rebuild failed closed.
    pub fn restored_rebuild_error(&self, key: u64) -> Option<String> {
        self.with(|v| {
            v.iter()
                .find(|e| e.key == key && e.is_view_only_restored())
                .and_then(|e| e.restored.as_ref()?.rebuild_error.clone())
        })
    }

    /// Drop every view-only row restored from a session other than the current one.
    ///
    /// Run pointers are per-session, so the rows of the session just left are not
    /// the adopted one's — and a row that outlived its session would show one
    /// conversation's runs beside another's.
    pub fn clear_restored(&self) {
        self.with(|v| v.retain(|e| !e.is_view_only_restored()));
    }

    /// Drop every **live rebuilt** restored entry (`restored.is_some() &&
    /// agent.is_some()`) whose durable `(transcript_dir, transcript_stem)` is
    /// not in `keep`, returning their `bg_id`s so the caller can abort their
    /// worker handles and remove their `BackgroundTask` rows.
    ///
    /// Preserves entries that belong to `keep` (idempotent adopt of the same
    /// session) and never touches freshly spawned runs (`restored.is_none()`).
    pub fn retain_live_restored(&self, keep: &[crate::PersistedSubagentRun]) -> Vec<u64> {
        let mut removed = Vec::new();
        self.with(|v| {
            let mut i = 0;
            while i < v.len() {
                let stale = v[i].restored.is_some()
                    && v[i].agent.is_some()
                    && !keep.iter().any(|r| {
                        v[i].transcript_dir.as_deref() == Some(r.transcript_dir.as_path())
                            && v[i].transcript_stem.as_deref() == Some(r.transcript_stem.as_str())
                    });
                if stale {
                    removed.push(v.remove(i));
                } else {
                    i += 1;
                }
            }
        });
        let mut bg_ids = Vec::new();
        let mut turns = self.turns.lock().unwrap_or_else(|p| p.into_inner());
        for mut entry in removed {
            if let Some(id) = entry.bg_id {
                bg_ids.push(id);
            }
            if let Some(linger) = entry.retention.linger.take() {
                linger.notify_one();
            }
            turns.remove(&entry.key);
            drop(entry);
        }
        bg_ids
    }

    /// Record the durable pointer of a run this process spawned.
    ///
    /// Keyed by `(transcript_dir, transcript_stem)`, the run's identity on disk:
    /// the stem on its own is not unique, because every session's runs live in
    /// a dir of its own. The pair is also remembered as spawned here, which is
    /// what lets [`Self::finish_subagent_run`] stamp it.
    pub fn record_subagent_run(&self, run: crate::PersistedSubagentRun) {
        self.spawned_runs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert((run.transcript_dir.clone(), run.transcript_stem.clone()));
        let mut runs = self.runs.lock().unwrap_or_else(|p| p.into_inner());
        match runs.iter_mut().find(|r| Self::same_run(r, &run)) {
            Some(slot) => *slot = run,
            None => runs.push(run),
        }
    }

    /// Replace the whole run list — what adopting a session does, so the
    /// pointers of the session just left are dropped rather than merged into the
    /// adopted one's file.
    pub fn set_subagent_runs(&self, runs: Vec<crate::PersistedSubagentRun>) {
        *self.runs.lock().unwrap_or_else(|p| p.into_inner()) = runs;
    }

    /// Drop every recorded run — `/clear` starts a new session, whose sub-agent
    /// dir is new and holds none of the old session's runs.
    pub fn clear_subagent_runs(&self) {
        self.set_subagent_runs(Vec::new());
    }

    /// Whether two records name the same run: the durable location, never a
    /// per-process id.
    fn same_run(a: &crate::PersistedSubagentRun, b: &crate::PersistedSubagentRun) -> bool {
        a.transcript_dir == b.transcript_dir && a.transcript_stem == b.transcript_stem
    }

    /// Stamp a run finished, so what is persisted says when. A run that already
    /// has a time is left alone: a cancel, a release and a settle can race here,
    /// and the first answer is the true one.
    ///
    /// Only a run this process spawned ([`Self::record_subagent_run`]) is ever
    /// stamped. A record adopted from an earlier process ended there — or died
    /// with it — and nothing that happens to an id in this process says when.
    pub fn finish_subagent_run(&self, spawn_bg_id: u64, at: std::time::SystemTime) {
        self.with_spawned_run(spawn_bg_id, |run| {
            run.finished_at.get_or_insert(at);
        });
    }

    /// Clear a run's finish time: a prompt reopened it after it settled, so it
    /// is running again and its record must say so until the next settle
    /// stamps it ([`Self::continue_or_finish`]). Only a run this process
    /// spawned, as for [`Self::finish_subagent_run`].
    fn reopen_subagent_run(&self, spawn_bg_id: u64) {
        self.with_spawned_run(spawn_bg_id, |run| run.finished_at = None);
    }

    /// Apply `f` to the record of run `spawn_bg_id`, if this process spawned it.
    fn with_spawned_run(&self, spawn_bg_id: u64, f: impl FnOnce(&mut crate::PersistedSubagentRun)) {
        let spawned = self.spawned_runs.lock().unwrap_or_else(|p| p.into_inner());
        let mut runs = self.runs.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(run) = runs.iter_mut().find(|r| {
            r.spawn_bg_id == spawn_bg_id
                && spawned.contains(&(r.transcript_dir.clone(), r.transcript_stem.clone()))
        }) {
            f(run);
        }
    }

    /// Every run recorded this process, in spawn order — the list a session
    /// save folds in beside its live background tasks.
    pub fn subagent_runs(&self) -> Vec<crate::PersistedSubagentRun> {
        self.runs.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Apply `f` to the entry with `key`, if it is still present.
    pub fn update(&self, key: u64, f: impl FnOnce(&mut AgentEntry)) {
        self.with(|v| {
            if let Some(e) = v.iter_mut().find(|e| e.key == key) {
                f(e);
            }
        });
    }

    /// Record one of sub-agent `key`'s events against it: append it to the agent's
    /// event log, and fold it into the agent's usage counters.
    ///
    /// Every path a sub-agent's events travel calls this — its delegated run
    /// (blocking or background) and any later turn the user drives on it — so what
    /// the agent did and what it spent are recorded in one place, by the agent,
    /// with nothing required to be watching.
    pub fn record(&self, key: u64, ev: &crate::AgentEvent) {
        let is_usage = matches!(ev, crate::AgentEvent::Usage { .. });
        // Record usage/turn/events under the registry lock; the transcript
        // writers are cloned out so the file I/O below runs outside it.
        let (out, cost) = self.with(|v| {
            let spend = |v: &[AgentEntry]| {
                v.iter()
                    .find(|e| e.owns_session())
                    .map(|e| (e.usage.cost_usd, e.usage.cost_partial))
            };
            // Read before the event lands: the session's own `Usage` event moves
            // the figure itself.
            let before = if is_usage { spend(v) } else { None };
            let out = v
                .iter_mut()
                .find(|e| e.key == key)
                .and_then(|e| record_event_on_entry(e, ev));
            let mut cost = None;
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
            (out, cost)
        });
        if let Some((ts, to_write)) = out {
            flush_transcript_events(&ts, &to_write);
        }
        if let Some(ts) = cost {
            // The counter is read under the writer's lock, so two agents' calls
            // landing together write their lines in counter order and the last
            // line in the file is the total.
            let mut w = ts.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let (usd, partial) = self.session_spend_now();
            w.write(&crate::transcript_log::Record::Cost(
                crate::transcript_log::TranscriptCost::from_usd(usd, partial),
            ));
        }
    }

    /// Record a notice on agent `key`'s live entry only, without writing it to
    /// its durable transcript. For a failure the transcript already carries as
    /// its own `Record::Error` (which replays as a notice), so writing this one
    /// too would show the error twice after a resume.
    pub(crate) fn record_live_notice(&self, key: u64, text: &str) {
        let ev = crate::AgentEvent::Notice(text.to_string());
        let out = self.with(|v| {
            let e = v.iter_mut().find(|e| e.key == key)?;
            e.usage.record_event(&ev);
            e.turn.record(&ev);
            // Close any open reasoning stream first: asides held behind it go
            // to the event log and the transcript as usual, while the notice
            // itself lands only on the event log.
            let held = take_held_asides(e).unwrap_or_default();
            let to_write = {
                let mut log = e
                    .events
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let to_write = log.push_releasing(held);
                log.push(ev);
                to_write
            };
            e.transcript.clone().map(|t| (t, to_write))
        });
        if let Some((ts, to_write)) = out {
            flush_transcript_events(&ts, &to_write);
        }
    }

    /// The session's spend counters as they read now: the total and whether
    /// it is only a floor.
    fn session_spend_now(&self) -> (f64, bool) {
        (
            *self.cost_total.lock().unwrap_or_else(|p| p.into_inner()),
            self.cost_partial.load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    /// Seed the session's spend counters — what a resumed session already
    /// spent, and whether that total is a floor — before the session's
    /// transcript is attached, so the first `cost` line the resumed session
    /// writes counts on from its own total, not the one it replaced.
    pub fn seed_session_spend(&self, cost_usd: f64, cost_partial: bool) {
        *self.cost_total.lock().unwrap_or_else(|p| p.into_inner()) = cost_usd;
        self.cost_partial
            .store(cost_partial, std::sync::atomic::Ordering::Relaxed);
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
    pub(crate) fn record_parked_tool_end(&self, key: u64, ev: &crate::AgentEvent) {
        let out = self.with(|v| {
            let e = v.iter_mut().find(|e| e.key == key)?;
            if let crate::AgentEvent::ToolEnd { id, .. } = ev {
                let mut log = e
                    .events
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if log.open_tools().iter().any(|t| &t.id == id) {
                    log.held_parked_ends.push(ev.clone());
                    return None;
                }
            }
            log_event_on_entry(e, ev, true)
        });
        if let Some((ts, to_write)) = out {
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
    pub fn end_open_tools(&self, key: u64, reason: &str) -> Vec<crate::AgentEvent> {
        let ends = self.open_tool_ends(key, reason);
        for ev in &ends {
            let out = self.with(|v| {
                v.iter_mut()
                    .find(|e| e.key == key)
                    .and_then(|e| log_event_on_entry(e, ev, false))
            });
            if let Some((ts, to_write)) = out {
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

    /// The session's shared spend counters, for the session's agent to account
    /// every call against — its own and, through the handles it passes on, each
    /// sub-agent's. See the `cost_total` field.
    pub(crate) fn session_spend(&self) -> (Arc<Mutex<f64>>, Arc<std::sync::atomic::AtomicBool>) {
        (Arc::clone(&self.cost_total), Arc::clone(&self.cost_partial))
    }

    /// Bring the session's figure up to the live spend: the counter every agent
    /// adds to, read now rather than copied off whichever event arrived last.
    ///
    /// Read, never summed from the entries: a sub-agent's entry is pruned once
    /// its run is delivered, a restored run's saved usage was already in the
    /// resumed session's total, and a retained run reopened for another turn
    /// keeps adding to the same counter — a sum over entries would lose the
    /// first and count the other two twice. The same rules as the event fold
    /// (`AgentUsage::record_event`): no figure until something was priced, and
    /// the partial mark latches.
    fn fold_session_spend(&self, usage: &mut crate::AgentUsage) {
        let (total, partial) = self.session_spend_now();
        if total > 0.0 {
            usage.cost_usd = total;
        }
        usage.cost_partial |= partial;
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
    pub fn open_tool_ends(&self, key: u64, reason: &str) -> Vec<crate::AgentEvent> {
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
                .map(|t| crate::AgentEvent::ToolEnd {
                    id: t.id.clone(),
                    name: t.name.clone(),
                    result: format!("(this call never returned — {reason})"),
                    ok: false,
                })
                .collect()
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
        let writer = Arc::new(Mutex::new(writer));
        self.update(key, |e| {
            if e.transcript.is_none() {
                e.transcript = Some(writer);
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
        self.update(key, |e| {
            close_reasoning_stream(e);
            e.transcript = None;
            e.events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .held_parked_ends
                .clear();
        });
    }

    /// A turn is starting on agent `key`: start its clock.
    /// Returns the generation this turn owns — see `Self::turns`. Callers that
    /// only want the state change (a frontend faking a turn, a test) can drop it.
    pub fn begin_turn(&self, key: u64) -> u64 {
        let generation = {
            let mut g = self.turns.lock().unwrap_or_else(|p| p.into_inner());
            let slot = g.entry(key).or_insert(0);
            *slot += 1;
            *slot
        };
        self.update(key, |e| {
            e.running = true;
            e.turn.begin();
            // Nothing is in flight at the start of a turn. Said here because the
            // one path that can leave a call open — a turn aborted mid-tool, where
            // the future is simply dropped and no `ToolEnd` is ever emitted — has
            // no handler to clear it, so without this the ids accumulate and the
            // NEXT crash would close a call from a turn that is long over,
            // stamping it with the wrong turn's reason.
            e.events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear_open_tools();
        });
        generation
    }

    /// Agent `key`'s turn is over: stop its clock and mark it idle.
    pub fn end_turn(&self, key: u64) {
        self.update(key, |e| {
            e.running = false;
            e.turn.end();
            // An interrupted turn can stop mid-thought, with nothing left to
            // close the stream.
            close_reasoning_stream(e);
            // The turn's last delta may still be buffered in the transcript
            // writer, and the next event on this agent could be minutes away (or
            // never). An idle agent's on-disk record must be its whole record:
            // this is what a resume folds back, and what a crash leaves behind.
            if let Some(ts) = &e.transcript {
                ts.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .flush();
            }
        });
    }

    /// Whether agent `key` has a turn in flight.
    pub fn is_running(&self, key: u64) -> bool {
        self.with(|v| v.iter().any(|e| e.key == key && e.running))
    }

    /// Whether any background sub-agent is currently active: either a turn is
    /// in flight (`running == true`) or a settled, retained sub-agent has a
    /// queued steer waiting for its worker to wake and reopen
    /// (`retention.linger.is_some() && !mailbox.is_empty()`).
    ///
    /// Ignores the session's own agent ([`MAIN_KEY`], whose `bg_id` is `None`)
    /// and idle retained sub-agents waiting for a follow-up prompt with an
    /// empty mailbox.
    pub fn has_running_subagent(&self) -> bool {
        self.with(|v| {
            v.iter().any(|e| {
                e.bg_id.is_some()
                    && (e.running || (e.retention.linger.is_some() && !e.mailbox.is_empty()))
            })
        })
    }

    /// Whether agent `key` is summarizing its own context.
    pub fn is_compacting(&self, key: u64) -> bool {
        self.with(|v| v.iter().any(|e| e.key == key && e.compacting))
    }

    /// Queue a message for agent `key`, to reach it before its next request.
    ///
    /// The queue is the agent's, not a frontend's: what is waiting to be said to an
    /// agent is a fact about that agent. A frontend reads it back with
    /// [`Self::pending`] to show it, and does not keep a copy.
    ///
    /// The merge rule and the bounds both live on the [`Mailbox`], so an envelope
    /// is refused rather than silently dropped when the mailbox is full
    /// ([`SendStatus::QueueFull`]) or when no live entry holds `key`
    /// ([`SendStatus::Unavailable`]): a caller that cannot lose the message must
    /// handle the status.
    pub fn enqueue(&self, key: u64, envelope: Envelope) -> SendStatus {
        self.with(|v| {
            v.iter()
                .find(|e| e.key == key)
                .map_or(SendStatus::Unavailable, |e| e.mailbox.send(envelope))
        })
    }

    /// How many **user** messages are waiting on agent `key`'s queue. Peer,
    /// tool and system deliveries are excluded: the Ctrl+Enter flush delivers
    /// what the user queued and leaves everything else to the normal queue.
    pub fn pending_humans(&self, key: u64) -> usize {
        self.with(|v| {
            v.iter().find(|e| e.key == key).map_or(0, |e| {
                e.mailbox
                    .snapshot()
                    .iter()
                    .filter(|envelope| matches!(envelope.from, Origin::User))
                    .count()
            })
        })
    }

    /// How many peer messages are waiting on the agent's queue.
    pub fn pending_peers(&self, key: u64) -> usize {
        self.with(|v| {
            v.iter().find(|e| e.key == key).map_or(0, |e| {
                e.mailbox
                    .snapshot()
                    .iter()
                    .filter(|envelope| envelope.from.is_peer())
                    .count()
            })
        })
    }

    /// What is still waiting to reach agent `key`, with peers attributed and
    /// terminal-safe rather than presented as human input. Input held behind a
    /// queued command is included, after the rest ([`Mailbox::waiting`]).
    pub fn pending(&self, key: u64) -> Vec<String> {
        self.with(|v| {
            v.iter().find(|e| e.key == key).map_or_else(Vec::new, |e| {
                e.mailbox
                    .waiting()
                    .iter()
                    .filter_map(pending_display)
                    .collect()
            })
        })
    }

    /// Take the message at the head of agent `key`'s queue, provenance and all.
    pub fn take_pending(&self, key: u64) -> Option<Envelope> {
        self.with(|v| {
            v.iter()
                .find(|e| e.key == key)
                .and_then(|e| e.mailbox.try_recv())
        })
    }

    /// Take the newest user message for editing, leaving every peer, tool and
    /// system envelope queued. Unlike [`Self::take_pending`], this skips
    /// anything that is not the user's rather than converting an agent's words
    /// or a report into a human draft.
    pub fn take_newest_human_pending(&self, key: u64) -> Option<Envelope> {
        self.with(|v| {
            v.iter().find(|e| e.key == key).and_then(|e| {
                e.mailbox
                    .take_newest(|envelope| matches!(envelope.from, Origin::User))
            })
        })
    }

    /// Atomically take all queued messages, retaining provenance for the caller
    /// to distinguish user drafts from peer, tool and system deliveries. Input
    /// held behind a queued command comes last, and the queued commands are
    /// dropped ([`Mailbox::drain_all`]).
    pub fn drain_pending(&self, key: u64) -> Vec<Envelope> {
        self.with(|v| {
            v.iter()
                .find(|e| e.key == key)
                .map(|e| e.mailbox.drain_all())
                .unwrap_or_default()
        })
    }

    /// Drop everything queued for agent `key`, returning how many were discarded
    /// (a cancelled turn must not leak them into the next one).
    pub fn clear_pending(&self, key: u64) -> usize {
        self.drain_pending(key).len()
    }

    /// After a turn ends: if another message is already queued for `key`, keep the
    /// agent running (the next `run` drains it as the opening) and return
    /// `TurnEnd::Continue`; otherwise mark it idle (running = false, clock
    /// stopped, finished at now, owed a fresh report) and hand back the retention
    /// marker the run's task waits on — `TurnEnd::Retained`.
    ///
    /// It does NOT pop (a queue-driven `run` drains the opening itself), it only
    /// decides continue-vs-settle under the entry lock — so a steer arriving
    /// concurrently (via `send_prompt`, which takes the same lock) can neither be
    /// lost nor spin the loop. Both this and `send_prompt` lock the entry before
    /// its queue, so a prompt cannot be accepted after the worker decides it is
    /// finished.
    ///
    /// Marking the entry idle here, rather than in a second pass, is what makes the
    /// retention window exact: `send_prompt` accepts a finished agent only through
    /// the marker this stamps, and the same lock is what decides which of the two
    /// it is.
    ///
    /// A settle also stamps the run's persisted record
    /// ([`Self::finish_subagent_run`]) with the same time: the run waits out its
    /// retention window from here, and a process that exits during that wait
    /// must still leave a record saying when it settled, or a resume would read
    /// it as interrupted and give it a fresh window.
    pub fn continue_or_finish(&self, key: u64) -> TurnEnd {
        let (end, settled) = self.with(|v| {
            let Some(e) = v.iter_mut().find(|e| e.key == key) else {
                return (TurnEnd::Gone, None);
            };
            // Poison-free by construction: the mailbox recovers a poisoned lock.
            let has_more = !e.mailbox.is_empty();
            if has_more {
                return (TurnEnd::Continue, None);
            }
            e.running = false;
            e.turn.end();
            e.done = true;
            e.peer_access = false;
            // A settle always means a report for this row is about to be
            // published, so the entry is owed again. Without this a delivery from
            // an earlier stretch (the parent draining while the steered turn ran)
            // would leave it "delivered", and `AgentEntry::disposable` could prune
            // the pane whose fresh report nobody has read.
            e.delivered = false;
            let at = std::time::SystemTime::now();
            e.retention.finished_at = Some(at);
            let notify = Arc::clone(
                e.retention
                    .linger
                    .get_or_insert_with(|| Arc::new(tokio::sync::Notify::new())),
            );
            (TurnEnd::Retained(notify), e.bg_id.map(|id| (id, at)))
        });
        if let Some((id, at)) = settled {
            self.finish_subagent_run(id, at);
        }
        end
    }

    /// How much of `key`'s retention window is left, counted from the settle the
    /// entry stamped rather than from the moment a wait started.
    ///
    /// `None` when the entry is gone. A missing stamp is read as "now", so such a
    /// run still gets a full window; a stamp in the future (a clock that stepped
    /// back) is clamped to "now" for the same reason, instead of being read as a
    /// wait that already ran out. A window that runs past any representable
    /// settle-plus-window instant comes back whole — the config's never-release
    /// sentinel is one, and so is any window too long to add — and
    /// [`Self::await_steer`] arms no deadline for it.
    fn retention_remaining(
        &self,
        key: u64,
        window: std::time::Duration,
    ) -> Option<std::time::Duration> {
        self.with(|v| {
            let e = v.iter().find(|e| e.key == key)?;
            let now = std::time::SystemTime::now();
            let at = e.retention.finished_at.map_or(now, |at| at.min(now));
            Some(match at.checked_add(window) {
                Some(end) => end.duration_since(now).unwrap_or_default(),
                None => window,
            })
        })
    }

    /// Wait for a prompt to land on settled agent `key` before `window` closes.
    ///
    /// `notify` is the marker [`Self::continue_or_finish`] handed back with
    /// `TurnEnd::Retained`; [`Self::send_prompt`] fires it, so a prompt arriving
    /// the instant before this starts waiting still wakes it. Returns `true` when a
    /// message is queued to run as the next turn, `false` when the window closed
    /// (the marker is dropped, so a later prompt is refused rather than queued into
    /// a task that is leaving) or the entry was released underneath it.
    ///
    /// A never-release window has no deadline: the wait ends only when a prompt
    /// lands (or the entry leaves), which is what "the run stays steerable until
    /// the process ends" means.
    pub async fn await_steer(
        &self,
        key: u64,
        notify: &tokio::sync::Notify,
        window: std::time::Duration,
    ) -> bool {
        // Record the window this wait runs to, so a refusal after it reads the
        // boundary the wait had rather than a config that moved in the meantime.
        self.update(key, |e| e.retention.armed_window = Some(window));
        // The window is counted from the settle the entry stamped — the same
        // boundary the prune's `disposable` reads — not from when this wait
        // started, so the prune and this wait cannot disagree about when the run
        // is over.
        let remaining = self.retention_remaining(key, window).unwrap_or_default();
        // No deadline for the never-release sentinel, and none for a finite window
        // no clock can reach: `checked_add` reports that before the addition
        // panics.
        let deadline = if remaining == std::time::Duration::MAX {
            None
        } else {
            tokio::time::Instant::now().checked_add(remaining)
        };
        loop {
            // Register interest BEFORE reading the queue: a `send_prompt` between
            // the two stores a permit in the `Notify`, and the select below then
            // resolves at once instead of missing it.
            let woken = notify.notified();
            tokio::pin!(woken);
            match self.retained_prompt(key) {
                // The entry is gone: nothing is waiting here any more.
                None => return false,
                Some(true) => return true,
                Some(false) => {}
            }
            match deadline {
                Some(deadline) => tokio::select! {
                    _ = &mut woken => {}
                    _ = tokio::time::sleep_until(deadline) => {
                        // Decided under the entry lock, exactly like the queue check
                        // above, so a prompt that lands in the same instant is run
                        // rather than reported as accepted into nothing.
                        return self.stop_retaining(key);
                    }
                },
                None => woken.await,
            }
        }
    }

    /// Whether a prompt is waiting on `key`'s queue; `None` when the entry is
    /// gone.
    fn retained_prompt(&self, key: u64) -> Option<bool> {
        self.with(|v| {
            let e = v.iter().find(|e| e.key == key)?;
            Some(!e.mailbox.is_empty())
        })
    }

    /// The retention window has closed: drop the marker so no further prompt is
    /// accepted, unless one is already queued (then it is this run's next turn —
    /// the marker is the caller's to clear with [`Self::reopen_retained`]).
    fn stop_retaining(&self, key: u64) -> bool {
        self.with(|v| {
            let Some(e) = v.iter_mut().find(|e| e.key == key) else {
                return false;
            };
            let queued = !e.mailbox.is_empty();
            if !queued {
                e.retention.linger = None;
                e.peer_access = false;
            }
            queued
        })
    }

    /// Take a retained agent out of its wait and open it for another turn: the
    /// marker is consumed, the entry is running again, and it is owed a fresh
    /// result (a steered stretch is a new delivery, not a continuation of the one
    /// already handed over).
    ///
    /// `false` when the entry is gone or no longer retaining — the caller's task
    /// then exits instead of running a turn nobody asked for. The turn generation
    /// is bumped by the caller's [`RunGuard::begin_next_turn`], so this leaves the
    /// guard owning whatever it already owned until that call.
    pub fn reopen_retained(&self, key: u64) -> bool {
        let reopened = self.with(|v| {
            let e = v.iter_mut().find(|e| e.key == key)?;
            e.retention.linger.take()?;
            e.running = true;
            e.done = false;
            e.delivered = false;
            e.retention.finished_at = None;
            // The next settle arms its own window; this stretch is running.
            e.retention.armed_window = None;
            Some(e.bg_id)
        });
        let Some(bg_id) = reopened else {
            return false;
        };
        // The settle stamped the persisted record; the run is live again.
        if let Some(id) = bg_id {
            self.reopen_subagent_run(id);
        }
        true
    }

    /// A snapshot of `key`'s turn clock, for the frontend showing that agent.
    pub fn turn(&self, key: u64) -> Option<crate::TurnStats> {
        self.with(|v| v.iter().find(|e| e.key == key).map(|e| e.turn))
    }

    /// Agent `key`'s events from `from` onwards, and the new cursor.
    ///
    /// A frontend keeps a cursor per pane and folds what it hasn't seen yet, so a
    /// pane opened long after the agent started still shows the whole run — and one
    /// that was never opened costs nothing to keep up to date.
    pub fn events_since(&self, key: u64, from: usize) -> Option<(Vec<crate::AgentEvent>, usize)> {
        let (timed, next) = self.timed_events_since(key, from)?;
        Some((timed.into_iter().map(|(ev, _)| ev).collect(), next))
    }

    /// [`Self::events_since`], each event with when the agent recorded it.
    pub fn timed_events_since(
        &self,
        key: u64,
        from: usize,
    ) -> Option<(Vec<(crate::AgentEvent, std::time::Instant)>, usize)> {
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

    /// A snapshot of `key`'s usage, for a frontend showing that agent.
    pub fn usage(&self, key: u64) -> Option<crate::AgentUsage> {
        self.with(|v| v.iter().find(|e| e.key == key).map(|e| e.usage.clone()))
    }

    /// The mailbox and agent handle for `key`, if it is still live.
    ///
    /// `None` when the key names no entry **and** when it names a restored
    /// (view-only) row: such a row has no `Agent` of its own, and handing out
    /// anything else — the session's agent, a freshly built one — would run a turn
    /// on the wrong agent, or on one with a tool scope the restored run never had.
    pub fn handle(&self, key: u64) -> Option<(Arc<tokio::sync::Mutex<Agent>>, Arc<Mailbox>)> {
        self.with(|v| {
            v.iter()
                .find(|e| e.key == key)
                .and_then(|e| Some((Arc::clone(e.agent.as_ref()?), Arc::clone(&e.mailbox))))
        })
    }

    /// Send a user prompt to sub-agent `key`.
    ///
    /// **Every message a sub-agent receives comes through here** — the user's,
    /// typed into its pane, and the main agent's `session_message`, which is a message
    /// from the user in lieu of the user. The whole decision is the router's
    /// (`Router::deliver_prompt`), not a frontend's or a tool's,
    /// because it is the same rule for any agent, driven by anything; this
    /// answers it as a [`PromptDelivery`].
    ///
    /// * a turn is **in flight** → the prompt is *steering*. It goes into the very
    ///   queue that agent's `run` is draining, so the model reads it before its next
    ///   request. Identical to steering the main agent.
    /// * the agent is **finished but retained** — its report delivered or still
    ///   owed, its own task still waiting inside the configured sub-agent
    ///   retention window (`retention_subagent_purge_after`) counted from the
    ///   settle → the prompt is `Delivered` too: it lands on that agent's queue and
    ///   the waiting task runs it as another turn **on the same agent**, with its
    ///   context intact, waking over the marker [`Self::continue_or_finish`]
    ///   installed.
    /// * the agent is **released** — expired, cancelled, never started — the prompt
    ///   is **refused** ([`PromptDelivery::Declined`]) and nothing is queued.
    /// * the message alone is **larger than the whole queue** — refused
    ///   ([`PromptDelivery::TooLarge`]), because no amount of draining will fit it.
    /// * its **mailbox is full** — the prompt is refused
    ///   ([`PromptDelivery::QueueFull`]) and nothing is queued.
    ///
    /// A run restored from a saved session is refused here too: it is registered
    /// idle and has no `Agent` to run, which is what keeps a restore view-only
    /// until a rebuilt scope gives it one.
    ///
    /// `None` when the sub-agent has already been released (finished, delivered and
    /// pruned), so a caller can say so rather than swallow the prompt.
    pub fn send_prompt(&self, key: u64, envelope: Envelope) -> Option<PromptDelivery> {
        match self.router().deliver_prompt(key, envelope) {
            Err(Refused::Unregistered) => None,
            Err(Refused::TooLarge) => Some(PromptDelivery::TooLarge),
            Err(_) => Some(PromptDelivery::Declined),
            Ok(SendStatus::Accepted) => Some(PromptDelivery::Delivered),
            Ok(SendStatus::QueueFull) => Some(PromptDelivery::QueueFull),
            // Anything else means nothing was delivered.
            Ok(_) => Some(PromptDelivery::Declined),
        }
    }

    /// **Run a turn on agent `key`.** The one turn driver: whatever asked for the
    /// turn — a delegated run, a user's message in any frontend, a steer that
    /// arrived while the agent was idle — the turn itself happens here.
    ///
    /// What the caller supplies is how to *surface* the turn, never how to run it:
    ///
    /// * `on_event` sees each event after it has been recorded. A frontend uses it
    ///   to wake itself; nothing needs to be folded there, because the event is
    ///   already in the agent's own record ([`Self::record`]) and a pane is built
    ///   by replaying that.
    /// * `on_done` runs once, after the turn settles, with what went wrong (if
    ///   anything). Async, so a frontend can flush its own queue before it reports
    ///   the turn finished.
    ///
    /// Returns the task handle, so a caller that offers cancellation can abort the
    /// turn — for **any** agent, not only the session's.
    ///
    /// `None` if `key` names no agent (released, or never registered).
    pub fn start_turn<F, D, Fut>(&self, key: u64, on_event: F, on_done: D) -> Option<JoinHandle<()>>
    where
        F: FnMut(crate::AgentEvent) + Send + 'static,
        D: FnOnce(TurnOutcome) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send,
    {
        let (agent, mailbox) = self.handle(key)?;
        // The turn clock belongs to the agent whose turn it is, so a frontend
        // showing that agent shows its loader.
        let generation = self.begin_turn(key);
        let live = self.clone();
        let handle = tokio::spawn(async move {
            // The guard marks the agent idle again on every exit — including
            // cancellation, where nothing after the await below would run. It
            // carries this turn's generation so an aborted predecessor, whose
            // guard may not run until after this turn started, cannot mark the
            // agent idle out from under it.
            let _guard = RunGuard::new(live.clone(), key, generation);
            // A handle kept out of the event closure below, which takes `live` by
            // value: the failure path still needs the registry once the turn is
            // over.
            let crashed = live.clone();
            let mut on_event = on_event;
            // Recorded on the agent's own entry rather than by whoever is watching:
            // what a turn did and what it spent are facts about the agent, not
            // about the fact that someone happened to be looking at it.
            let mut on_event = move |ev: crate::AgentEvent| {
                live.record(key, &ev);
                on_event(ev);
            };
            // A tool that panics unwinds this task. Guarded, so a crash becomes a
            // finished turn carrying an error instead of an agent stuck `running`
            // forever behind a spinner that never stops. (Cancellation aborts the
            // task, dropping the future — `catch_unwind` does not intercept that,
            // and the guard above is what ends the turn on that path.)
            let run = async {
                let mut a = agent.lock().await;
                a.run(mailbox, &mut on_event).await
            };
            let outcome = match std::panic::AssertUnwindSafe(run).catch_unwind().await {
                Ok(Ok(())) => TurnOutcome::default(),
                Ok(Err(e)) => TurnOutcome {
                    error: Some(format!("{e:#}")),
                    panicked: false,
                },
                Err(payload) => TurnOutcome {
                    error: Some(format!("turn crashed: {}", panic_message(&*payload))),
                    panicked: true,
                },
            };
            if let Some(error) = &outcome.error {
                // A panicking tool unwinds the turn between its `ToolStart` and the
                // `ToolEnd` that finishing it would have emitted, so the call is
                // left open on every frontend — a spinner that runs forever, on a
                // tool that died with the turn. Close what is open before saying
                // the turn is over, so the crash lands on the call that caused it
                // rather than beside it. Run for a clean error too: nothing on that
                // path leaves a call open today, and if something ever does the
                // repair is the same one — it costs a lock and an empty vector
                // when there is nothing in flight.
                for ev in crashed.open_tool_ends(key, error) {
                    on_event(ev);
                }
                on_event(crate::AgentEvent::Notice(format!("[error] {error}")));
                // `run` only emits `TurnDone` on success; whoever is watching still
                // needs to know the turn is over.
                on_event(crate::AgentEvent::TurnDone);
            }
            on_done(outcome).await;
        });
        Some(handle)
    }

    /// The frontend key of background sub-agent `bg_id`, if it still has a live
    /// entry in the registry.
    pub fn key_for_bg(&self, bg_id: u64) -> Option<u64> {
        self.with(|v| v.iter().find(|e| e.bg_id == Some(bg_id)).map(|e| e.key))
    }

    /// Every background sub-agent currently in the registry, as
    /// `(key, bg_id, label)` in registration order.
    pub fn background_subagents(&self) -> Vec<(u64, u64, String)> {
        self.with(|v| {
            v.iter()
                .filter_map(|e| Some((e.key, e.bg_id?, e.label.clone())))
                .collect()
        })
    }

    /// Attach or clear the session's live cross-session messaging handles so
    /// granted sub-agents can discover and message other sessions.
    pub fn set_cross_session_messaging(&self, ctx: Option<CrossSessionPeerContext>) {
        *self
            .cross_session_messaging
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = ctx;
    }

    /// Snapshot the session's cross-session messaging handles, if attached.
    pub fn cross_session_messaging(&self) -> Option<CrossSessionPeerContext> {
        self.cross_session_messaging
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Wake a frontend waiting on the main agent's mailbox. Fired when
    /// same-session ingress is accepted onto it, so an idle main agent wakes
    /// even when cross-session messaging is disabled.
    pub fn main_wake(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.main_wake)
    }

    /// Register a minimal [`MAIN_KEY`] entry for a headless run.
    ///
    /// A headless run drives its own `Agent` directly (there is no frontend
    /// pane and no `Agent` handle stored here), but it still needs the session's
    /// main entry so same-session sub-agent messages can relay onto its mailbox,
    /// record `PeerRelayed`/`PeerDelivered` notices, and wake its wait loop via
    /// [`Self::main_wake`]. Idempotent.
    pub fn register_headless_main(
        &self,
        mailbox: Arc<Mailbox>,
        model: String,
        provider: Option<String>,
        base_url: String,
        sandbox: hrdr_tools::SandboxMode,
    ) {
        self.with(|v| {
            if v.iter().any(|e| e.key == MAIN_KEY) {
                return;
            }
            v.push(AgentEntry {
                key: MAIN_KEY,
                bg_id: None,
                tool_id: None,
                label: "main".to_string(),
                model,
                provider,
                base_url,
                effort: None,
                auto_compact: true,
                compaction_reserved: 0,
                auto_compact_at: None,
                sandbox,
                todos: Default::default(),
                goal: Default::default(),
                background_tasks: Default::default(),
                usage: crate::AgentUsage::default(),
                events: event_log(),
                reasoning_open: false,
                pending_notices: Vec::new(),
                turn: crate::TurnStats::default(),
                agent: None,
                mailbox,
                running: false,
                compacting: false,
                done: false,
                delivered: false,
                pinned: true,
                transcript: None,
                transcript_dir: None,
                transcript_stem: None,
                restored: None,
                retention: Default::default(),
                peer_access: false,
            });
        });
    }

    /// Relay a direct verified peer message from live background sub-agent
    /// `from_key` to the session's main agent, without ending the sub-agent's
    /// run.
    ///
    /// Sends an [`Envelope::subagent_to_main`] through the session's router,
    /// which records the [`crate::AgentEvent::PeerRelayed`] acceptance notice on
    /// [`MAIN_KEY`] and wakes an idle main agent through [`Self::main_wake`].
    /// Returns [`SendStatus::Unavailable`] when no [`MAIN_KEY`] entry is
    /// registered. The sub-agent needs no `peer_access` grant for this route;
    /// only sibling DMs and cross-session main traffic are gated.
    pub fn relay_subagent_to_main(
        &self,
        from_key: u64,
        body: String,
    ) -> Result<SendStatus, String> {
        let router = self.router();
        let delivered = router.sender(from_key).and_then(|sender| {
            router.deliver(
                crate::AgentId::Main,
                Envelope::subagent_to_main(crate::PeerMessage {
                    sender,
                    body,
                    content_type: crate::messaging::DEFAULT_CONTENT_TYPE.into(),
                    attachments: Vec::new(),
                }),
            )
        });
        match delivered {
            Ok(status) => Ok(status),
            Err(Refused::EmptyBody) => Err(EMPTY_MESSAGE.to_string()),
            Err(Refused::OverLimit | Refused::TooLarge) => Err(over_limit_message()),
            Err(Refused::SenderUnregistered) => Err(SENDER_UNREGISTERED.to_string()),
            Err(Refused::SenderNotSubagent) => {
                Err("only live background sub-agents can message their main agent".to_string())
            }
            Err(
                Refused::Unregistered
                | Refused::ViewOnly
                | Refused::Retired
                | Refused::NoPeerAccess
                | Refused::SelfMessage,
            ) => Ok(SendStatus::Unavailable),
        }
    }

    /// Grant or revoke same-session sibling peer DM access for live background
    /// sub-agent `key`.
    ///
    /// Returns `false` if `key` is not found, names [`MAIN_KEY`], is not a
    /// background sub-agent (`bg_id.is_none()`), is a view-only restored row,
    /// or (when granting) is confined to [`hrdr_tools::SandboxMode::Jail`] or
    /// is no longer live (neither running nor retained).
    pub fn set_peer_access(&self, key: u64, enabled: bool) -> bool {
        if key == MAIN_KEY {
            return false;
        }
        self.with(|v| {
            let Some(e) = v.iter_mut().find(|e| e.key == key) else {
                return false;
            };
            if e.owns_session()
                || e.bg_id.is_none()
                || e.is_view_only_restored()
                || e.agent.is_none()
            {
                return false;
            }
            if enabled
                && (e.sandbox == hrdr_tools::SandboxMode::Jail
                    || (!e.running && e.retention.linger.is_none()))
            {
                return false;
            }
            e.peer_access = enabled;
            true
        })
    }

    /// Whether background sub-agent `key` currently holds same-session sibling
    /// peer DM access.
    pub fn has_peer_access(&self, key: u64) -> bool {
        if key == MAIN_KEY {
            return false;
        }
        self.with(|v| {
            v.iter()
                .find(|e| e.key == key)
                .is_some_and(|e| !e.owns_session() && !e.is_view_only_restored() && e.peer_access)
        })
    }

    /// Live sibling background sub-agents in the same session, excluding
    /// [`MAIN_KEY`], `caller_key`, view-only restored rows, and finished runs
    /// that are no longer retained.
    pub fn sibling_peers(&self, caller_key: u64) -> Vec<SiblingPeer> {
        self.with(|v| {
            v.iter()
                .filter_map(|e| {
                    if e.owns_session()
                        || e.key == caller_key
                        || e.is_view_only_restored()
                        || e.agent.is_none()
                        || (!e.running && e.retention.linger.is_none())
                    {
                        return None;
                    }
                    let bg_id = e.bg_id?;
                    Some(SiblingPeer {
                        key: e.key,
                        bg_id,
                        label: e.label.clone(),
                        running: e.running,
                    })
                })
                .collect()
        })
    }

    /// Relay a direct peer message from granted sub-agent `from_key` to live
    /// sibling sub-agent `task#<to_bg_id>`.
    ///
    /// Sends an [`Envelope::sibling_peer`] through the session's router, which
    /// checks `from_key` holds `peer_access`, delivers onto the addressed
    /// sibling's [`Mailbox`] (waking its retention `linger`, as
    /// [`Self::send_prompt`] does) and records one
    /// [`crate::AgentEvent::PeerRelayed`] notice on [`MAIN_KEY`] without
    /// pushing anything into [`MAIN_KEY`]'s mailbox.
    pub fn relay_sibling_dm(
        &self,
        from_key: u64,
        to_bg_id: u64,
        body: String,
    ) -> Result<SendStatus, String> {
        let router = self.router();
        let delivered = router.sender(from_key).and_then(|sender| {
            router.deliver(
                crate::AgentId::Task(to_bg_id),
                Envelope::sibling_peer(crate::PeerMessage {
                    sender,
                    body,
                    content_type: crate::messaging::DEFAULT_CONTENT_TYPE.into(),
                    attachments: Vec::new(),
                }),
            )
        });
        delivered.map_err(|refused| match refused {
            Refused::EmptyBody => EMPTY_MESSAGE.to_string(),
            Refused::OverLimit | Refused::TooLarge => over_limit_message(),
            Refused::SenderUnregistered => SENDER_UNREGISTERED.to_string(),
            Refused::SenderNotSubagent => {
                "only live background sub-agents can send sibling peer DMs".to_string()
            }
            Refused::NoPeerAccess => "peer access is not granted for this sub-agent; ask the \
                                      main agent to grant it with `agent_peer_access`"
                .to_string(),
            Refused::Unregistered | Refused::ViewOnly => format!(
                "no live sibling sub-agent task#{to_bg_id}; call `session_list` for the current \
                 list"
            ),
            Refused::SelfMessage => "cannot send a peer DM to yourself".to_string(),
            Refused::Retired => {
                format!("sibling sub-agent task#{to_bg_id} is no longer accepting messages")
            }
        })
    }

    /// Drop a settled, delivered background sub-agent from the registry on
    /// demand, ending its retention window immediately.
    ///
    /// Refuses a run that is still active (running, unsettled, or waking on a
    /// queued steer) with [`ReleaseOutcome::Running`], and refuses one whose
    /// report has not been delivered yet (`report_owed || !e.delivered`) with
    /// [`ReleaseOutcome::ReportOwed`]. Non-background entries (including
    /// [`MAIN_KEY`] and restored history) and unknown keys return
    /// [`ReleaseOutcome::NotFound`].
    ///
    /// On [`ReleaseOutcome::Released`], the entry (its `Agent`, mailbox,
    /// transcript handle, and retention bookkeeping) is dropped outside the
    /// entries lock, any lingering [`Self::await_steer`] wait is woken so its
    /// worker exits promptly, and the transcript file on disk, persisted run
    /// pointer, and session cost totals remain untouched.
    pub fn release(&self, key: u64, report_owed: bool) -> ReleaseOutcome {
        let removed = self.with(|v| {
            let Some(pos) = v.iter().position(|e| e.key == key) else {
                return Err(ReleaseOutcome::NotFound);
            };
            let e = &v[pos];
            if e.owns_session() || e.bg_id.is_none() || e.is_view_only_restored() {
                return Err(ReleaseOutcome::NotFound);
            }
            if e.running || !e.done || (e.retention.linger.is_some() && !e.mailbox.is_empty()) {
                return Err(ReleaseOutcome::Running);
            }
            if report_owed || !e.delivered {
                return Err(ReleaseOutcome::ReportOwed);
            }
            Ok(v.remove(pos))
        });
        match removed {
            Ok(mut entry) => {
                entry.peer_access = false;
                if let Some(linger) = entry.retention.linger.take() {
                    linger.notify_one();
                }
                self.turns
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&key);
                drop(entry);
                ReleaseOutcome::Released
            }
            Err(outcome) => outcome,
        }
    }

    /// Drop every entry whose work is over and that nobody is reading: a **live**
    /// agent that is finished, delivered and unpinned, once its retention window
    /// (for a delegated run) has passed. Called by the agent at turn end, so a
    /// frontend that never pins cannot leak sub-agents.
    ///
    /// A row restored from a saved session is never dropped: it is history, not
    /// work (`AgentEntry::disposable`), and nothing re-registers it until the
    /// next adopt.
    pub fn prune(&self) {
        let window = self.retention_window();
        self.with(|v| v.retain(|e| !e.disposable(window)));
    }

    /// How many entries are currently retained (tests, `/doctor`).
    pub fn len(&self) -> usize {
        self.with(|v| v.len())
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Age out finished/cancelled TODO items in place. Stamps each completed or
/// cancelled item with the `turn` it was first seen finished (in `stamps`,
/// keyed by content), then drops any terminal item that has been finished for
/// `ttl` turns. Stamps for items no longer present as terminal are forgotten,
/// so a re-finished item ages from scratch. Pending / in-progress items are kept.
///
/// This lives beside the agent, not in a frontend, because the TODO list is the
/// agent's own state: the model reads it every turn. Ageing it only in the TUI
/// meant a headless run — and every delegated sub-agent — accumulated terminal
/// items forever, growing the context they read from.
pub fn age_completed_todos(
    todos: &mut Vec<hrdr_tools::TodoItem>,
    stamps: &mut std::collections::HashMap<String, u64>,
    turn: u64,
    ttl: u64,
) {
    for t in todos.iter() {
        if t.status == "completed" || t.status == "cancelled" {
            stamps.entry(t.content.clone()).or_insert(turn);
        }
    }
    todos.retain(|t| {
        (t.status != "completed" && t.status != "cancelled")
            || stamps
                .get(&t.content)
                .is_none_or(|&done| turn.saturating_sub(done) < ttl)
    });
    stamps.retain(|content, _| {
        todos
            .iter()
            .any(|t| (t.status == "completed" || t.status == "cancelled") && &t.content == content)
    });
}

/// Marks a sub-agent idle on **every** exit path — including task cancellation,
/// where the code after `run(...).await` simply never executes.
///
/// Without this, a cancelled turn (`/new`, Esc, quit) leaves its sub-agents stuck
/// at `running: true, done: false`: never `disposable()`, so retained forever,
/// each still holding an `Agent` — and shown to the user as a live pane they can
/// "steer", with nothing on the other end.
pub struct RunGuard {
    live: AgentRegistry,
    key: u64,
    /// The generation this guard's turn owns. See [`AgentRegistry::turns`].
    generation: u64,
}

impl RunGuard {
    pub fn new(live: AgentRegistry, key: u64, generation: u64) -> Self {
        Self {
            live,
            key,
            generation,
        }
    }

    /// Start the next turn of the run this guard covers — a steer landed, so the
    /// agent keeps going — and take ownership of it. Starting it any other way
    /// would leave the guard holding the previous turn's generation, and an
    /// abort during the continuation would then skip the cleanup it exists for.
    pub fn begin_next_turn(&mut self) {
        self.generation = self.live.begin_turn(self.key);
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        // A cancelled turn's guard can run long after `abort()`, by which point
        // a replacement turn may already own the agent. Only the turn that still
        // owns it may declare it finished.
        if self.live.turn_gen(self.key) != self.generation {
            return;
        }
        self.live.update(self.key, |e| {
            e.running = false;
            e.done = true;
            e.peer_access = false;
            // Stop its clock too, or a cancelled agent's loader spins forever.
            e.turn.end();
        });
    }
}

#[cfg(test)]
pub(crate) mod tests;
