//! Watched-file changes: feeding tool events to the tracker, flushing it, and
//! showing each change in its agent's pane.

use super::*;

impl App {
    /// Close the file watcher's turn as the session agent's turn ends, flushing
    /// what it still holds.
    pub(crate) fn end_watched_turn(&mut self) {
        // The same catch-up as `flush_due_file_watch`: a sub-agent call that
        // started since the last sync must be known before the flush puts its
        // writes down to the turn.
        self.sync_panes();
        let watched = self.file_watch.end_turn();
        self.emit_watched_file_changes(watched);
    }

    /// Next instant when a debounced watched-file change is due to flush.
    pub(crate) fn file_watch_deadline(&self) -> Option<Instant> {
        self.file_watch.next_flush_deadline()
    }

    /// Flush any debounced watched-file changes whose quiet window has elapsed
    /// by `now`. Returns `true` if at least one transcript entry was appended.
    pub(crate) fn flush_due_file_watch(&mut self, now: Instant) -> bool {
        // A sub-agent's calls reach the watcher only when the panes sync, which
        // may not have happened since it started writing: catch up first, or
        // its edit is flushed as nobody's and lands in the main pane.
        if self
            .file_watch
            .next_flush_deadline()
            .is_some_and(|due| due <= now)
        {
            self.sync_panes();
        }
        let changes = self.file_watch.flush_due(now);
        let emitted = !changes.is_empty();
        self.emit_watched_file_changes(changes);
        emitted
    }

    /// Show each change in its agent's pane. A change whose sub-agent has been
    /// released since is dropped: no pane is left that it belongs to.
    pub(super) fn emit_watched_file_changes(&mut self, changes: Vec<hrdr_app::WatchedFileChange>) {
        for change in changes {
            let entries =
                std::iter::once(Entry::system(change.notice)).chain(change.diff.map(Entry::diff));
            if change.pane.is_main() {
                entries.for_each(|e| self.push_entry(e));
            } else if let Some(pane) = self.panes.pane_mut(change.pane) {
                entries.for_each(|e| pane.append_transcript(e));
            }
        }
    }
}

/// Show one of `pane`'s agent's tool events, which it emitted at `at`, to the
/// file watcher, returning the changes the event settles.
pub(super) fn track_watched_tool_event(
    file_watch: &mut hrdr_app::FileWatchTracker,
    pane: hrdr_app::PaneId,
    ev: &AgentEvent,
    at: Instant,
) -> Vec<hrdr_app::WatchedFileChange> {
    match ev {
        AgentEvent::ToolStart { id, name, args } => {
            file_watch.on_tool_start(pane, id, name, args, at);
            Vec::new()
        }
        AgentEvent::ToolEnd {
            id,
            name,
            result,
            ok,
        } => file_watch.on_tool_end(pane, id, name, result, *ok, at),
        _ => Vec::new(),
    }
}
