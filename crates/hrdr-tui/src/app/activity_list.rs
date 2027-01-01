//! The expansion state of activity sections: the three-state model
//! (`ActivitySectionState`) the section summary walks through, the member
//! bodies a listed section holds open, and the keyboard cursor that walks a
//! listed section's rows.

use super::*;
use crate::ui::ChunkTarget;
use hrdr_transcript::ActivitySectionState;

/// The row of a listed activity section the keyboard is on.
#[derive(Clone, Copy)]
pub(crate) struct ActivityListCursor {
    /// Transcript index of the section's head entry, re-checked against
    /// [`Self::head`] on every use so a pruned or replaced transcript drops the
    /// cursor instead of pointing at whatever now sits at that index.
    pub(crate) head_idx: usize,
    /// Stable identity of that head entry — what `tool_groups` keys the listed
    /// state by.
    pub(crate) head: EntryId,
    /// Row within the list: `0` is the section summary row, `1..` is the member
    /// at that position in the section, in transcript order.
    pub(crate) row: usize,
}

impl App {
    /// The three-state expansion of the activity section headed at `head`, from
    /// the listed set and the member bodies open under it.
    pub(crate) fn section_state(&self, head: usize) -> ActivitySectionState {
        let transcript = self.panes.active_transcript();
        let Some(head_entry) = transcript.get(head) else {
            return ActivitySectionState::Collapsed;
        };
        let listed = self.active_tool_group_is_open(head_entry.id());
        let open_member =
            hrdr_transcript::activity_section_at(transcript, head).is_some_and(|section| {
                section.members.iter().any(|&j| {
                    transcript
                        .get(j)
                        .is_some_and(|m| self.open_entries.contains(&m.id()))
                })
            });
        ActivitySectionState::of(listed, open_member)
    }

    /// The identities of the members of the activity section headed at `head`,
    /// in list order.
    fn section_member_ids(&self, head: usize) -> Vec<EntryId> {
        let transcript = self.panes.active_transcript();
        hrdr_transcript::activity_section_at(transcript, head)
            .map(|section| {
                section
                    .members
                    .iter()
                    .filter_map(|&j| transcript.get(j).map(Entry::id))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The screen row of the activity summary block for `head`, when it is
    /// visible in the last frame.
    pub(crate) fn summary_row(&self, head: usize) -> Option<u16> {
        self.tool_hits
            .iter()
            .find(|(_, target)| *target == ChunkTarget::SectionSummary(head))
            .map(|(rect, _)| rect.y)
    }

    /// The screen row a listed member's own row is on, when visible.
    fn member_row(&self, idx: usize) -> Option<u16> {
        self.tool_hits
            .iter()
            .find(|(_, target)| *target == ChunkTarget::ActivityMember(idx))
            .map(|(rect, _)| rect.y)
    }

    /// Handle a click on an activity section's chunk: the summary — or a blank
    /// separator between member rows — folds or lists the section, a member row
    /// or an open member body toggles that member alone.
    pub(crate) fn click_tool_target(&mut self, target: ChunkTarget, row: u16) {
        match target {
            ChunkTarget::SectionSummary(head) => {
                let pin = self.summary_row(head);
                self.toggle_section(head, pin);
            }
            ChunkTarget::ActivityListGap(head) => {
                // A separator between member rows folds the list; it is only
                // drawn while the section is listed.
                let pin = self.summary_row(head);
                self.toggle_section(head, pin);
            }
            ChunkTarget::ActivityMember(idx) => {
                self.toggle_member(idx);
            }
            ChunkTarget::Diff(idx, id) => {
                self.open_diff_popup(idx, id);
            }
            ChunkTarget::Entry(idx) => {
                let transcript = self.panes.active_transcript();
                let Some(entry) = transcript.get(idx) else {
                    return;
                };
                let id = entry.id();
                // A peer message folds to its one summary line and opens to
                // the full message on a click, in place: the same
                // `open_entries` set the member bodies use, keyed by the
                // entry's stable id so expansion survives redraws and appends.
                if matches!(
                    entry.kind,
                    EntryKind::PeerReceived { .. } | EntryKind::PeerRelayed { .. }
                ) {
                    self.toggle_open_entry(id, idx, row);
                    return;
                }
                let reasoning = matches!(entry.kind, EntryKind::Reasoning { .. });
                // Only an activity member or a peer message has a body to
                // toggle; a stale or shifted hit on any other entry does
                // nothing.
                let Some(head) = hrdr_transcript::activity_section_head(transcript, idx) else {
                    return;
                };
                let listed = transcript
                    .get(head)
                    .is_some_and(|head| self.active_tool_group_is_open(head.id()));
                if listed && !self.verbose {
                    // An open member body in a listed section: closes that
                    // member alone, leaving the list up.
                    self.toggle_member(idx);
                } else if !(self.thinking && reasoning) {
                    // A folded thought line (`/verbose`, or a thought opened on
                    // its own): its own block changes height under the cursor.
                    self.activity_cursor = None;
                    self.toggle_open_entry(id, idx, row);
                }
            }
        }
    }

    /// Fold or list the activity section headed at `head`, through the shared
    /// three-state model: a collapsed section lists its members, and any listed
    /// state folds back, closing every member body the list held open. Pins the
    /// summary block to `pin_row` when it is on screen — the row under the
    /// pointer, so the view stays put as the rows come and go.
    fn toggle_section(&mut self, head: usize, pin_row: Option<u16>) {
        let Some(head_entry) = self.panes.active_transcript().get(head) else {
            return;
        };
        let id = head_entry.id();
        let state = self.section_state(head);
        match state.summary_toggled() {
            ActivitySectionState::Collapsed => {
                let members = self.section_member_ids(head);
                let pane = self.panes.active();
                if let Some(groups) = self.tool_groups.get_mut(&pane) {
                    groups.remove(&id);
                }
                if self
                    .tool_groups
                    .get(&pane)
                    .is_some_and(std::collections::HashSet::is_empty)
                {
                    self.tool_groups.remove(&pane);
                }
                for member in members {
                    self.open_entries.remove(&member);
                }
                if self
                    .activity_cursor
                    .as_ref()
                    .is_some_and(|cursor| cursor.head == id)
                {
                    self.activity_cursor = None;
                }
            }
            ActivitySectionState::Listed | ActivitySectionState::MemberOpen => {
                let pane = self.panes.active();
                self.tool_groups.entry(pane).or_default().insert(id);
                self.activity_cursor = Some(ActivityListCursor {
                    head_idx: head,
                    head: id,
                    row: 0,
                });
            }
        }
        self.invalidate_transcript_view();
        self.pending_scroll_entry = pin_row.map(|_| ChunkTarget::SectionSummary(head));
        self.pending_scroll_row = pin_row;
    }

    /// Open or close the body of the activity member at transcript index `idx`,
    /// holding its list row on the screen row it is on while the body grows or
    /// goes, and putting the keyboard cursor on that row.
    fn toggle_member(&mut self, idx: usize) {
        let Some(head) =
            hrdr_transcript::activity_section_head(self.panes.active_transcript(), idx)
        else {
            return;
        };
        let Some(entry) = self.panes.active_transcript().get(idx) else {
            return;
        };
        let id = entry.id();
        let thinking_row = self.thinking && matches!(entry.kind, EntryKind::Reasoning { .. });
        let open = !self.open_entries.contains(&id);
        // The shared model decides what a member toggle means: a body shows
        // only under a listed section, and one open member makes the section
        // `MemberOpen`.
        let next = self.section_state(head).member_toggled(open);
        if next == ActivitySectionState::Collapsed || thinking_row {
            return;
        }
        if open {
            self.open_entries.insert(id);
        } else {
            self.open_entries.remove(&id);
        }
        self.focus_member_row(head, idx);
        let pin = self.member_row(idx);
        self.pending_scroll_entry = pin.map(|_| ChunkTarget::ActivityMember(idx));
        self.pending_scroll_row = pin;
        self.invalidate_transcript_view();
    }

    /// Put the keyboard cursor on the row of the member at `idx` in the section
    /// headed at `head`.
    fn focus_member_row(&mut self, head: usize, idx: usize) {
        let Some(head_id) = self.panes.active_transcript().get(head).map(Entry::id) else {
            return;
        };
        let Some(section) =
            hrdr_transcript::activity_section_at(self.panes.active_transcript(), head)
        else {
            return;
        };
        let Some(position) = section.members.iter().position(|&j| j == idx) else {
            return;
        };
        self.activity_cursor = Some(ActivityListCursor {
            head_idx: head,
            head: head_id,
            row: position + 1,
        });
    }

    /// Toggle the folded detail of the entry at transcript index `idx` — a
    /// folded thought, or a peer message folded to its summary line — holding
    /// its block on screen row `row` so the viewport stays put while its height
    /// changes.
    fn toggle_open_entry(&mut self, id: EntryId, idx: usize, row: u16) {
        self.pending_scroll_entry = Some(ChunkTarget::Entry(idx));
        self.pending_scroll_row = Some(row);
        if !self.open_entries.remove(&id) {
            self.open_entries.insert(id);
        }
        self.invalidate_transcript_view();
    }

    /// The keyboard cursor over a listed activity section. `Some(action)` when
    /// the key belonged to the list: `Up`/`Down` (or `j`/`k` with the editor
    /// idle in Normal mode) walk the rows, `Enter`/`Space` toggles the row under
    /// the cursor (the summary row folds the list, a member row opens or closes
    /// its body), and `Esc` folds the list when neither the editor nor the
    /// interrupt arm would take it. `None` when there is no cursor, or the key
    /// is not the list's — the cursor is dropped then, so the next key goes to
    /// the editor as usual.
    pub(crate) fn activity_list_key(&mut self, key: KeyEvent) -> Option<Action> {
        let cursor = self.activity_cursor?;
        let (head_idx, head, row) = (cursor.head_idx, cursor.head, cursor.row);
        // Resolve the section again: a pruned, replaced or folded list leaves
        // the cursor nothing to walk.
        let resolved = {
            let transcript = self.panes.active_transcript();
            transcript
                .get(head_idx)
                .filter(|entry| entry.id() == head)
                .and_then(|_| hrdr_transcript::activity_section_at(transcript, head_idx))
                .filter(|_| self.active_tool_group_is_open(head))
        };
        let Some(section) = resolved else {
            self.activity_cursor = None;
            return None;
        };
        let last_row = section.members.len();
        let row = row.min(last_row);
        if !key.modifiers.is_empty() {
            self.activity_cursor = None;
            return None;
        }
        // A row scrolled out of the viewport publishes no hit rect: the cursor
        // must not keep taking keys for a list the reader cannot see.
        let target = if row == 0 {
            ChunkTarget::SectionSummary(head_idx)
        } else {
            ChunkTarget::ActivityMember(section.members[row - 1])
        };
        if self.hit_rect_for(target).is_none() {
            self.activity_cursor = None;
            return None;
        }
        // `j`/`k` only when the editor is not taking them as text: a plain
        // example inserts every character it is given.
        let vim_normal = self.editor.is_idle() && !self.editor.is_insert();
        match key.code {
            KeyCode::Up => {
                self.activity_cursor = Some(ActivityListCursor {
                    head_idx,
                    head,
                    row: row.saturating_sub(1),
                });
                Some(Action::None)
            }
            KeyCode::Down => {
                self.activity_cursor = Some(ActivityListCursor {
                    head_idx,
                    head,
                    row: (row + 1).min(last_row),
                });
                Some(Action::None)
            }
            KeyCode::Char('k') if vim_normal => {
                self.activity_cursor = Some(ActivityListCursor {
                    head_idx,
                    head,
                    row: row.saturating_sub(1),
                });
                Some(Action::None)
            }
            KeyCode::Char('j') if vim_normal => {
                self.activity_cursor = Some(ActivityListCursor {
                    head_idx,
                    head,
                    row: (row + 1).min(last_row),
                });
                Some(Action::None)
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                if row == 0 {
                    let pin = self.summary_row(head_idx);
                    self.toggle_section(head_idx, pin);
                } else {
                    self.toggle_member(section.members[row - 1]);
                }
                Some(Action::None)
            }
            // `Esc` folds the list only when nothing else would take the key:
            // the editor would not consume it (vim Insert/Visual, a pending
            // chord or a search prompt), and the interrupt double-press arm
            // would not either. Any other `Esc` drops the cursor and falls
            // through to the editor and the interrupt arm.
            KeyCode::Esc if self.editor.is_idle() && !self.interruptible() => {
                let pin = self.summary_row(head_idx);
                self.toggle_section(head_idx, pin);
                Some(Action::None)
            }
            _ => {
                self.activity_cursor = None;
                None
            }
        }
    }

    /// The screen rect of the row the list keyboard cursor is on, from the last
    /// frame's published hits. `None` while the list it walks is folded or its
    /// row is scrolled out of view.
    pub(crate) fn list_cursor_rect(&self) -> Option<HitRect> {
        let cursor = self.activity_cursor?;
        if !self.active_tool_group_is_open(cursor.head) {
            return None;
        }
        let transcript = self.panes.active_transcript();
        transcript
            .get(cursor.head_idx)
            .filter(|entry| entry.id() == cursor.head)?;
        let target = if cursor.row == 0 {
            ChunkTarget::SectionSummary(cursor.head_idx)
        } else {
            let section = hrdr_transcript::activity_section_at(transcript, cursor.head_idx)?;
            ChunkTarget::ActivityMember(*section.members.get(cursor.row - 1)?)
        };
        self.hit_rect_for(target)
    }

    /// The screen rect the last frame published for `target`, if it was drawn.
    fn hit_rect_for(&self, target: ChunkTarget) -> Option<HitRect> {
        self.tool_hits
            .iter()
            .find(|(_, hit)| *hit == target)
            .map(|(rect, _)| *rect)
    }
}
