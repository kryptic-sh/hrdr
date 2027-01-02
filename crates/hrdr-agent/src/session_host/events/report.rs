//! What a session report says about the main agent, folded as events are
//! appended, so that it does not depend on what the log still holds: sub-agents
//! share the log's window and can push the main agent's answer out of it.

use std::collections::VecDeque;

use hrdr_transcript::EventBody;

use crate::session_host::types::{
    EventCursor,
    TurnOutcome,
};

/// Most bytes of text of the main agent's latest answer kept for a report; a
/// longer one loses its beginning, and the report says so.
pub(super) const FINAL_TEXT_MAX_BYTES: usize = 1024 * 1024;
/// Most bytes one [`Piece`] gathers from small deltas, and so about what is
/// dropped at a time.
const TEXT_PIECE_MAX_BYTES: usize = 4 * 1024;
/// Most bytes of the latest failed tool's message kept for a report.
const TOOL_ERROR_MAX_BYTES: usize = 16 * 1024;
const TEXT_DROPPED_MARKER: &str =
    "[the beginning of this answer is too long to be kept and was dropped]\n";
const ERROR_CUT_MARKER: &str = "\n[the rest of this message was dropped]";

/// What a report reads, restricted to what came after its cursor.
pub(in crate::session_host) struct Summary {
    pub(in crate::session_host) final_text: String,
    pub(in crate::session_host) turn_end: Option<TurnOutcome>,
    pub(in crate::session_host) tool_error: Option<String>,
}

/// Deltas of the answer in one allocation. A delta is often a few bytes, so one
/// allocation each would cost many times the text.
struct Piece {
    /// The cursor of the first delta.
    first: EventCursor,
    text: String,
    /// For each delta, how far its cursor is past `first` and where in `text`
    /// it ends: a report starts between any two.
    deltas: Vec<(u32, u32)>,
}

impl Piece {
    fn new(first: EventCursor) -> Self {
        Self {
            first,
            text: String::new(),
            deltas: Vec::new(),
        }
    }

    /// Whether the delta `text` at `cursor` still goes in this piece.
    fn takes(&self, cursor: EventCursor, text: &str) -> bool {
        self.text.len() + text.len() <= TEXT_PIECE_MAX_BYTES
            && u32::try_from(cursor.get() - self.first.get()).is_ok()
    }

    /// Add a delta that [`Self::takes`] accepts, or the first one.
    fn push(&mut self, cursor: EventCursor, text: &str) {
        self.text.push_str(text);
        let past = (cursor.get() - self.first.get()) as u32;
        self.deltas.push((past, self.text.len() as u32));
    }

    fn cursor_of(&self, past: u32) -> EventCursor {
        EventCursor::new(self.first.get() + u64::from(past))
    }

    /// The text of the deltas after `from`.
    fn after(&self, from: EventCursor) -> &str {
        let before = self
            .deltas
            .partition_point(|(past, _)| self.cursor_of(*past) <= from);
        let start = before
            .checked_sub(1)
            .map_or(0, |last| self.deltas[last].1 as usize);
        &self.text[start..]
    }
}

#[derive(Default)]
pub(super) struct ReportState {
    /// The text since the last thing that started a new answer.
    text: VecDeque<Piece>,
    text_bytes: usize,
    /// The newest piece of that text dropped for its size.
    text_dropped: Option<EventCursor>,
    tool_error: Option<(EventCursor, String)>,
    failed_in_turn: bool,
    turn_end: Option<(EventCursor, TurnOutcome)>,
}

impl ReportState {
    /// Fold one of the main agent's records.
    pub(super) fn record(&mut self, cursor: EventCursor, body: &EventBody) {
        match body {
            EventBody::Text(text) => self.push_text(cursor, text),
            EventBody::Steered(_) => {
                self.clear_text();
                self.tool_error = None;
                self.failed_in_turn = false;
            }
            EventBody::ToolStart { .. } | EventBody::PeerDelivered { .. } => self.clear_text(),
            EventBody::ToolEnd {
                name, ok, result, ..
            } => {
                self.clear_text();
                if !ok {
                    let mut error = format!("tool `{name}` failed: {result}");
                    if error.len() > TOOL_ERROR_MAX_BYTES {
                        error.truncate(error.floor_char_boundary(TOOL_ERROR_MAX_BYTES));
                        error.push_str(ERROR_CUT_MARKER);
                    }
                    self.tool_error = Some((cursor, error));
                    self.failed_in_turn = true;
                }
            }
            EventBody::Reasoning(_)
            | EventBody::ToolOutput { .. }
            | EventBody::Notice(_)
            | EventBody::PeerRelayed { .. } => {}
        }
    }

    /// Fold the end of one of the main agent's turns.
    pub(super) fn turn_ended(&mut self, cursor: EventCursor, outcome: &TurnOutcome) {
        if matches!(outcome, TurnOutcome::Ended(_)) && !self.failed_in_turn {
            self.tool_error = None;
        }
        self.failed_in_turn = false;
        self.turn_end = Some((cursor, outcome.clone()));
    }

    pub(super) fn since(&self, from: EventCursor) -> Summary {
        let mut final_text = String::new();
        if self.text_dropped.is_some_and(|dropped| dropped > from) {
            final_text.push_str(TEXT_DROPPED_MARKER);
        }
        for piece in &self.text {
            final_text.push_str(piece.after(from));
        }
        Summary {
            final_text,
            turn_end: self
                .turn_end
                .as_ref()
                .filter(|(cursor, _)| *cursor > from)
                .map(|(_, outcome)| outcome.clone()),
            tool_error: self
                .tool_error
                .as_ref()
                .filter(|(cursor, _)| *cursor > from)
                .map(|(_, error)| error.clone()),
        }
    }

    fn clear_text(&mut self) {
        self.text = VecDeque::new();
        self.text_bytes = 0;
        self.text_dropped = None;
    }

    fn push_text(&mut self, cursor: EventCursor, text: &str) {
        let start = text.ceil_char_boundary(text.len().saturating_sub(FINAL_TEXT_MAX_BYTES));
        if start > 0 {
            self.text_dropped = Some(cursor);
        }
        let kept = &text[start..];
        // An empty delta would cost memory that the byte limit does not see.
        if kept.is_empty() {
            return;
        }
        self.text_bytes += kept.len();
        match self.text.back_mut() {
            Some(piece) if piece.takes(cursor, kept) => piece.push(cursor, kept),
            _ => {
                let mut piece = Piece::new(cursor);
                piece.push(cursor, kept);
                self.text.push_back(piece);
            }
        }
        while self.text_bytes > FINAL_TEXT_MAX_BYTES && self.text.len() > 1 {
            let Some(oldest) = self.text.pop_front() else {
                break;
            };
            self.text_bytes -= oldest.text.len();
            // The newest delta may have marked itself above, as cut: the mark
            // never goes back to an older piece.
            let dropped = oldest
                .deltas
                .last()
                .map(|(past, _)| oldest.cursor_of(*past));
            self.text_dropped = self.text_dropped.max(dropped);
        }
    }
}
