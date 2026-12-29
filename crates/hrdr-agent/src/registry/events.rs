//! An agent's own record of what it emitted: the event log, and the tool calls
//! still in flight with the tail of what each has printed.

use std::sync::{
    Arc,
    Mutex,
};

#[cfg(doc)]
use super::AgentRegistry;

/// An agent's own record of what it has emitted, in order. Shared between the
/// running agent (which appends) and a frontend (which replays).
///
/// Consumed events are dropped once every reader has seen them
/// ([`Events::compact`]), so a long session does not retain every token delta
/// it ever streamed — `base` keeps cursors stable across that.
#[derive(Default)]
pub struct Events {
    events: std::collections::VecDeque<crate::StampedEvent>,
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
    pub(super) held_parked_ends: Vec<crate::StampedEvent>,
}

/// How much of a running call's streamed output [`OpenTool`] keeps: enough to
/// hold its last line, never the whole stream. A line longer than this is kept
/// from its end.
pub(super) const OPEN_TOOL_OUTPUT_TAIL_MAX_BYTES: usize = 4 * 1024;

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
    pub(super) output_tail: String,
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

/// What [`Events::push_releasing`] appended.
pub(crate) struct Appended {
    /// Every event appended to the log, in order — what the durable transcript
    /// has to write.
    pub(crate) written: Vec<crate::StampedEvent>,
    /// Parked ends appended after an input event, in order: in the log, but
    /// not themselves input, so the caller notifies them after the event that
    /// released them.
    pub(crate) released_after: Vec<crate::StampedEvent>,
}

impl Events {
    pub fn push(&mut self, ev: impl Into<crate::StampedEvent>) {
        let ev = ev.into();
        match ev.event() {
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
    /// so its end can only reach it. [`Appended::written`] is everything
    /// appended, in order — what the durable transcript has to write — and
    /// [`Appended::released_after`] the parked ends appended after an input
    /// event, so callers notify them after the event that released them.
    pub(crate) fn push_releasing(&mut self, events: Vec<crate::StampedEvent>) -> Appended {
        let mut written = Vec::with_capacity(events.len());
        let mut released_after = Vec::new();
        for ev in events {
            let released: Vec<crate::StampedEvent> = match ev.event() {
                crate::AgentEvent::ToolEnd { id, .. } if !self.held_parked_ends.is_empty() => {
                    let (released, held) = std::mem::take(&mut self.held_parked_ends)
                        .into_iter()
                        .partition(
                            |h| matches!(h.event(), crate::AgentEvent::ToolEnd { id: h, .. } if h == id),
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
                written.push(r.clone());
                released_after.push(r);
            }
        }
        Appended {
            written,
            released_after,
        }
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
    pub fn since(&self, from: usize) -> (Vec<crate::StampedEvent>, usize) {
        let (timed, next) = self.since_timed(from);
        (timed.into_iter().map(|(ev, _)| ev).collect(), next)
    }

    /// [`Self::since`], each event with when it was recorded.
    pub fn since_timed(
        &self,
        from: usize,
    ) -> (Vec<(crate::StampedEvent, std::time::Instant)>, usize) {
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

/// An agent's event record, shared between the agent and its frontend.
pub type EventLog = Arc<Mutex<Events>>;

/// A fresh, empty event log.
pub fn event_log() -> EventLog {
    Arc::new(Mutex::new(Events::default()))
}
