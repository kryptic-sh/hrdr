//! The app's transcript view: appending, pruning and clearing it, and which
//! tool groups are open.

use super::*;

impl App {
    /// Like [`Self::with_agent`], but emits the standard "busy" system line when
    /// the agent is locked, so callers can `let Some(x) = …_or_busy(…) else {
    /// return; }`.
    /// The main agent's transcript — the session's conversation, and the very one
    /// its state persists. (Tests reach for this; the app goes through `panes`.)
    #[cfg(test)]
    pub(crate) fn transcript(&self) -> &Vec<Entry> {
        self.panes.main().transcript()
    }

    /// Mutable access to the main agent's transcript.
    #[cfg(test)]
    pub(crate) fn transcript_mut(&mut self) -> &mut Vec<Entry> {
        self.panes.main_mut().transcript_mut()
    }

    /// Append a chrome entry (a stats row, a cancel/compaction message) to the
    /// main pane's transcript. Notices no longer pass through here — they go to
    /// the toast stack ([`Self::system`]) or an Esc-dismissible popup.
    pub(super) fn push_entry(&mut self, e: Entry) {
        self.panes.main_mut().append_transcript(e);
        self.prune_scrollback();
    }

    /// Evict oldest entries from the transcript front when the scrollback cap
    /// is exceeded. The window of intro entries (the header banner + the
    /// welcome/config/project-docs notices — see `App::new`) is always kept
    /// so the user never loses the intro banner.
    pub(super) fn prune_scrollback(&mut self) {
        if self.panes.main().transcript().len() <= self.scrollback {
            return;
        }
        // Count leading `Header`/`Notice` entries: they form the intro block
        // (`Entry::header()` + one or more `Entry::notice(...)`s) and should
        // never be evicted. Everything else past them is fair game.
        //
        // Regression: this counted leading `EntryKind::System` entries, but
        // the intro is Header + Notice — so `head` was always 0 and the
        // welcome banner was the very first thing evicted.
        let head = self
            .panes
            .main()
            .transcript()
            .iter()
            .take_while(|e| matches!(e.kind, EntryKind::Header | EntryKind::Notice(_)))
            .count();
        let excess = self
            .panes
            .main()
            .transcript()
            .len()
            .saturating_sub(self.scrollback);
        // Ensure we always keep at least `head` entries.
        let remove = excess.min(self.panes.main().transcript().len().saturating_sub(head));
        if remove == 0 {
            return;
        }
        // Drop the oldest non-head entries.
        let keep_start = head
            .saturating_add(remove)
            .min(self.panes.main().transcript().len());
        // Stable IDs keep surviving thoughts associated with their own rows.
        // Remove only expansion state for main-pane entries actually evicted;
        // another pane's open thought must survive main scrollback pruning.
        // Evicting a section's head also closes the member bodies that section
        // held open — the survivors form a new section, and their ids would
        // otherwise open a body the reader never opened there.
        let evicted: Vec<EntryId> = {
            let transcript = self.panes.main().transcript();
            let len = transcript.len();
            let mut ids = Vec::new();
            let mut idx = head;
            // One pass over the runs between breakers: a run holding a
            // renderable member is a section, and a section whose head is
            // evicted closes every member body it held open, survivors
            // included. Rebuilding each section per evicted entry would re-walk
            // the run and re-parse its members' args once per entry.
            while idx < len && idx < keep_start {
                if hrdr_transcript::activity_role(&transcript[idx])
                    == hrdr_transcript::ActivityRole::Breaker
                {
                    if idx < keep_start {
                        ids.push(transcript[idx].id());
                    }
                    idx += 1;
                    continue;
                }
                let run_end = (idx..len)
                    .find(|&j| {
                        hrdr_transcript::activity_role(&transcript[j])
                            == hrdr_transcript::ActivityRole::Breaker
                    })
                    .unwrap_or(len);
                let section_head = (idx..run_end).find(|&j| {
                    hrdr_transcript::activity_role(&transcript[j])
                        == hrdr_transcript::ActivityRole::Member
                });
                let evicted_end = run_end.min(keep_start);
                match section_head {
                    Some(section_head) if section_head < keep_start => {
                        // Evicted absorbed entries before the head belong to no
                        // section; the section itself closes whole.
                        ids.extend(transcript[idx..section_head].iter().map(Entry::id));
                        ids.extend(transcript[section_head..run_end].iter().map(Entry::id));
                    }
                    _ => {
                        if idx < evicted_end {
                            ids.extend(transcript[idx..evicted_end].iter().map(Entry::id));
                        }
                    }
                }
                idx = run_end;
            }
            ids
        };
        for id in evicted {
            self.open_entries.remove(&id);
            if let Some(groups) = self.tool_groups.get_mut(&hrdr_app::PaneId::MAIN) {
                groups.remove(&id);
            }
        }
        if self
            .tool_groups
            .get(&hrdr_app::PaneId::MAIN)
            .is_some_and(|groups| groups.is_empty())
        {
            self.tool_groups.remove(&hrdr_app::PaneId::MAIN);
        }
        self.panes.main_mut().prune_transcript(head..keep_start);
        if self.panes.active().is_main() {
            self.clear_transcript_hits();
        }

        // Prune the render cache: any key with an entry_idx that has shifted
        // is stale.  Easiest way: clear the whole thread-local transcript cache
        // once (cheap — it rebuilds lazily on the next frame).
        crate::ui::clear_transcript_cache();
    }

    #[cfg(test)]
    pub(crate) fn active_tool_groups_mut(&mut self) -> &mut std::collections::HashSet<EntryId> {
        self.tool_groups.entry(self.panes.active()).or_default()
    }

    pub(crate) fn active_tool_groups(&self) -> Option<&std::collections::HashSet<EntryId>> {
        self.tool_groups.get(&self.panes.active())
    }

    pub(crate) fn active_tool_group_is_open(&self, id: EntryId) -> bool {
        self.tool_groups
            .get(&self.panes.active())
            .is_some_and(|groups| groups.contains(&id))
    }

    /// The active pane's latest tool entry with provider call id `call_id` — what
    /// a test means by "this call", now that expansion is keyed by entry.
    #[cfg(test)]
    pub(crate) fn active_tool_entry(&self, call_id: &str) -> EntryId {
        self.panes
            .active_transcript()
            .iter()
            .rev()
            .find(|e| crate::ui::tool_call_id(&e.kind) == Some(call_id))
            .map(Entry::id)
            .unwrap_or_else(|| panic!("no tool call `{call_id}` in the active pane"))
    }

    /// Invalidate assembled transcript views after an expansion state change.
    pub(crate) fn invalidate_transcript_view(&mut self) {
        self.transcript_view_revision = self
            .transcript_view_revision
            .checked_add(1)
            .expect("transcript view revision overflow");
        crate::ui::clear_transcript_cache();
    }

    /// Drop cached click targets and any pending click scroll pin when the
    /// active transcript's indices are invalidated or swapped before the next draw.
    pub(super) fn clear_transcript_hits(&mut self) {
        self.tool_hits.clear();
        self.row_hits.clear();
        self.panel_hits.clear();
        self.sticky_hit = None;
        self.user_marks.clear();
        self.pending_scroll_entry = None;
        self.pending_scroll_row = None;
        self.activity_cursor = None;
    }

    /// Clear the transcript.
    pub(super) fn clear_transcript(&mut self) {
        self.panes.main_mut().clear_transcript();
        // A wholesale clear invalidates every index-based view state.
        self.tool_groups.clear();
        self.open_entries.clear();
        self.clear_transcript_hits();
        crate::ui::clear_transcript_cache();
    }
}
