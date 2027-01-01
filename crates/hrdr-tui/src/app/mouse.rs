//! Mouse handling: hover, clicks on buttons, panel rows and tool blocks, the
//! wheel, drag selection and copying it.

use super::*;
use crossterm::event::{
    MouseButton,
    MouseEvent,
    MouseEventKind,
};

/// Rows scrolled per mouse-wheel notch.
const MOUSE_SCROLL_LINES: usize = 3;

impl App {
    /// Whether an active modal other than the notice popup — a selector or the
    /// login modal — intercepts all mouse events beyond `[X]`. The ask page is
    /// even stricter and is checked before this. The notice popup swallows
    /// clicks too, but leaves the status bar's running-command count live.
    fn modal_swallows_all_mouse(&self) -> bool {
        self.model_selector.is_some()
            || self.session_selector.is_some()
            || self.theme_selector.is_some()
            || self.effort_selector.is_some()
            || self.command_selector.is_some()
            || self.login_modal.is_some()
    }

    /// The clickable rectangle currently under the pointer, if any.
    ///
    /// Mirrors [`Self::on_mouse`] priority: when a full-page modal owns the
    /// transcript, its `[X]` close button wins and widgets behind the modal are
    /// never hovered, while the status bar's background count stays live under
    /// a notice popup (selectors and the login modal intercept all mouse events
    /// beyond `[X]`). Otherwise checks the floating jump buttons, the status
    /// bar's background count, live-panel rows, and tool/thought blocks in that
    /// order.
    ///
    /// Hover targets are exactly the published click/expand targets, so a block
    /// with no action (a verbose-expanded section, a full-fit `edit`/`replace`
    /// diff) has no rect here, while a truncated diff is hoverable because it
    /// publishes its rect in `tool_hits`. The scrollbar is
    /// deliberately click-only: its rect spans the whole column, so a hover
    /// highlight would paint the entire strip rather than the thumb.
    pub(crate) fn hovered_rect(&self) -> Option<HitRect> {
        let (col, row) = self.hover?;
        if self.modal_owns_page() {
            if let Some(rect) = self.modal_close
                && rect.contains(col, row)
            {
                return Some(rect);
            }
            if self.ask_open() {
                if let Some((rect, _)) = self.ask_hits.iter().find(|(r, _)| r.contains(col, row)) {
                    return Some(*rect);
                }
                return None;
            }
            if !self.modal_swallows_all_mouse()
                && let Some(rect) = self.background_button
                && rect.contains(col, row)
            {
                return Some(rect);
            }
            return None;
        }
        if let Some(rect) = self.end_button
            && rect.contains(col, row)
        {
            return Some(rect);
        }
        if let Some(rect) = self.home_button
            && rect.contains(col, row)
        {
            return Some(rect);
        }
        if let Some(rect) = self.background_button
            && rect.contains(col, row)
        {
            return Some(rect);
        }
        // The sticky excerpt band is painted over the transcript's first row, so
        // it sits above whatever block or panel row that row would otherwise
        // have been.
        if let Some((rect, _)) = self.sticky_hit
            && rect.contains(col, row)
        {
            return Some(rect);
        }
        if let Some((rect, _)) = self.row_hits.iter().find(|(r, _)| r.contains(col, row)) {
            return Some(*rect);
        }
        if let Some((rect, _)) = self.tool_hits.iter().find(|(r, _)| r.contains(col, row)) {
            return Some(*rect);
        }
        None
    }

    /// Record the pointer's cell and report whether the hovered clickable
    /// rectangle changed. Pointer motion across non-clickable cells or within
    /// the same target returns `false` so the driver skips redrawing.
    pub(crate) fn on_mouse_moved(&mut self, col: u16, row: u16) -> bool {
        let before = self.hovered_rect();
        self.hover = Some((col, row));
        self.hovered_rect() != before
    }

    /// Clear the tracked pointer cell when a terminal resize leaves it out of
    /// bounds.
    pub(crate) fn clear_hover_if_oob(&mut self, cols: u16, rows: u16) {
        if let Some((col, row)) = self.hover
            && (col >= cols || row >= rows)
        {
            self.hover = None;
        }
    }

    /// Move the transcript to the position of screen row `row` on the
    /// scrollbar. `scroll_offset` is measured up from the bottom, so the
    /// from-top position the scrollbar maps is subtracted from `max_scroll`.
    fn scroll_to_scrollbar_row(&mut self, row: u16) {
        let scroll = crate::ui::scrollbar_scroll_for_row(self.scrollbar_rect, row, self.max_scroll);
        self.scroll_offset = self.max_scroll.saturating_sub(scroll);
    }

    /// Mouse: wheel scrolls the transcript; a left click on the follow button
    /// resumes following the newest output. Returns `true` when the event
    /// should trigger a redraw (pointer motion only redraws when the hovered
    /// clickable rect changes).
    pub(crate) fn on_mouse(&mut self, m: MouseEvent) -> bool {
        // Motion alone is the pointer passing over, not the user attending.
        if m.kind == MouseEventKind::Moved {
            return self.on_mouse_moved(m.column, m.row);
        }
        self.note_user_input();
        self.disarm();
        // A modal page's `[X]` is the mouse's Esc: dismiss the modal before any
        // other click handling, so the surface underneath it never takes the
        // click. The rect is cleared so a second click before the next frame
        // cannot fire Esc again at whatever the layout puts under the pointer.
        if let MouseEventKind::Down(MouseButton::Left) = m.kind
            && self.modal_owns_page()
            && let Some(rect) = self.modal_close
            && rect.contains(m.column, m.row)
        {
            self.modal_close = None;
            self.selection = None;
            let _ = self.on_key(crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Esc,
                crossterm::event::KeyModifiers::empty(),
            ));
            return true;
        }
        // A full-page modal owns the mouse beyond its `[X]`: a drag or release
        // still in flight when the page took over is dropped rather than left
        // armed for the surface it hides.
        if self.modal_owns_page() {
            self.scrollbar_dragging = false;
            self.selection = None;
        }
        if self.ask_open() {
            if let MouseEventKind::Down(MouseButton::Left) = m.kind
                && let Some((_, row)) = self
                    .ask_hits
                    .iter()
                    .find(|(r, _)| r.contains(m.column, m.row))
            {
                let row = *row;
                self.selection = None;
                self.pick_ask_row(row);
            }
            return true;
        }
        if let Some(sel) = &mut self.model_selector {
            selector_wheel(sel, m.kind);
            return true;
        }
        if let Some(sel) = &mut self.session_selector {
            selector_wheel(sel, m.kind);
            return true;
        }
        if let Some(sel) = &mut self.theme_selector {
            selector_wheel(sel, m.kind);
            self.preview_selected_theme();
            return true;
        }
        if let Some(sel) = &mut self.effort_selector {
            selector_wheel(sel, m.kind);
            return true;
        }
        if let Some(sel) = &mut self.command_selector {
            selector_wheel(sel, m.kind);
            return true;
        }
        if let Some(LoginModal::Providers(sel)) = &mut self.login_modal {
            selector_wheel(sel, m.kind);
            return true;
        }
        // The login modal's other phases (the key field, the browser wait) own
        // the mouse outright: no list to scroll, and every click and wheel is
        // swallowed.
        if self.login_modal.is_some() {
            return true;
        }
        if self.popup.is_some() {
            // The wheel scrolls the page; everything else is the page's and
            // swallowed, so a click never reaches the composer or the transcript
            // under it. The one exception is the status bar's running-command
            // count: it is a live control below the page, and its rect is
            // published from the laid-out bar, so this only fires while the count
            // is actually on screen.
            if matches!(
                m.kind,
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
            ) {
                let popup = self.popup.as_mut().expect("popup just checked as Some");
                match &mut popup.kind {
                    PopupKind::BackgroundList { selected, items } => {
                        if !items.is_empty() {
                            match m.kind {
                                MouseEventKind::ScrollUp => {
                                    *selected = selected.saturating_sub(1);
                                }
                                MouseEventKind::ScrollDown => {
                                    *selected = (*selected + 1).min(items.len() - 1);
                                }
                                _ => {}
                            }
                        }
                    }
                    PopupKind::Notice
                    | PopupKind::Usage
                    | PopupKind::Diff
                    | PopupKind::BackgroundDetail { .. } => {
                        let step = MOUSE_SCROLL_LINES as u16;
                        match m.kind {
                            MouseEventKind::ScrollUp => {
                                popup.scroll = popup.scroll.saturating_sub(step);
                            }
                            MouseEventKind::ScrollDown => {
                                popup.scroll =
                                    popup.scroll.saturating_add(step).min(popup.max_scroll);
                            }
                            _ => {}
                        }
                    }
                }
                return true;
            }
            if let MouseEventKind::Down(MouseButton::Left) = m.kind
                && let Some(rect) = self.background_button
                && rect.contains(m.column, m.row)
            {
                self.background_cmd("");
            }
            return true;
        }
        match m.kind {
            MouseEventKind::ScrollUp => {
                // A live panel under the pointer is the specific target: its own
                // list scrolls, and the transcript behind it stays where the
                // reader left it — selection included, since no transcript row
                // moved.
                if let Some(id) = self.panel_under(m.column, m.row) {
                    self.panel_scroll[id.index()].wheel(true);
                    return true;
                }
                // The rows under a selection are about to be different rows.
                self.selection = None;
                self.scroll_offset = self.scroll_offset.saturating_add(MOUSE_SCROLL_LINES);
            }
            MouseEventKind::ScrollDown => {
                if let Some(id) = self.panel_under(m.column, m.row) {
                    self.panel_scroll[id.index()].wheel(false);
                    return true;
                }
                self.selection = None;
                self.scroll_offset = self.scroll_offset.saturating_sub(MOUSE_SCROLL_LINES);
            }
            MouseEventKind::Down(MouseButton::Left) => {
                // The predicate enforces the swallow itself, whatever arm above
                // handled (or failed to handle) the modal: a press on the layout
                // under the page never starts a selection. The popup's live
                // status-bar count was already given its click above.
                if self.modal_owns_page() {
                    return true;
                }
                self.selection = None;
                self.scrollbar_dragging = false;
                // The buttons are hit-tested before the scrollbar because at a
                // narrow width the HOME pill reaches the scrollbar column and
                // the button is the specific target there.
                if let Some(rect) = self.end_button
                    && rect.contains(m.column, m.row)
                {
                    self.scroll_offset = 0; // jump to the newest output
                    return true;
                }
                if let Some(rect) = self.home_button
                    && rect.contains(m.column, m.row)
                {
                    self.scroll_offset = self.max_scroll; // jump to the top
                    return true;
                }
                // The sticky excerpt band: jump the transcript to the user
                // message it names, the same jump `/goto` takes.
                if let Some((rect, msg)) = self.sticky_hit
                    && rect.contains(m.column, m.row)
                {
                    self.pending_goto = Some(msg);
                    return true;
                }
                // A press on the scrollbar starts a scroll drag; the column
                // holds no text, so it never starts a selection.
                if self.scrollbar_rect.contains(m.column, m.row) {
                    self.scrollbar_dragging = true;
                    self.scroll_to_scrollbar_row(m.row);
                    return true;
                }
                // The status bar's running-command count opens the command list.
                // Its rect is published from the laid-out bar, so this only fires
                // while the count is actually on screen.
                if let Some(rect) = self.background_button
                    && rect.contains(m.column, m.row)
                {
                    self.background_cmd("");
                    return true;
                }
                // A button going down is the start of a drag, not yet a click:
                // what it turns out to be is settled on the way up, once we know
                // whether the pointer moved. Select-to-copy works over the
                // transcript, the input pane and the status bar alike; whichever
                // area the press lands in bounds the drag.
                let area = if self.transcript_rect.contains(m.column, m.row) {
                    SelectionArea::Transcript
                } else if self.input_rect.contains(m.column, m.row) {
                    SelectionArea::Input
                } else if self.status_rect.contains(m.column, m.row) {
                    SelectionArea::Status
                } else {
                    return true;
                };
                self.selection = Some(MouseSelection {
                    anchor: (m.column, m.row),
                    head: (m.column, m.row),
                    area,
                    dragging: true,
                    moved: false,
                });
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                // The scrollbar drag follows the pointer's row, clamped to its
                // track; no text selection is in flight from that press.
                if self.scrollbar_dragging {
                    self.scroll_to_scrollbar_row(m.row);
                    return true;
                }
                // `MouseSelection` is `Copy`: take it out, move the head, put it
                // back — `area_rect` borrows `self` while the selection's own
                // borrow is live, so the two cannot overlap.
                let Some(mut sel) = self.selection else {
                    return true;
                };
                if !sel.dragging {
                    return true;
                }
                let head = self.area_rect(sel.area).clamp(m.column, m.row);
                sel.moved |= head != sel.anchor;
                sel.head = head;
                self.selection = Some(sel);
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if std::mem::take(&mut self.scrollbar_dragging) {
                    return true;
                }
                let Some(sel) = &mut self.selection else {
                    return true;
                };
                let (moved, area) = (sel.moved, sel.area);
                sel.dragging = false;
                if moved {
                    // A real drag: the next frame reads the cells under it back
                    // out and copies them.
                    self.pending_copy = true;
                } else {
                    // A click after all — the transcript's own hit targets get
                    // it. Elsewhere a click just clears the selection: pressing
                    // the input pane or status bar starts no other action.
                    self.selection = None;
                    if area == SelectionArea::Transcript {
                        self.click_transcript(m.column, m.row);
                    }
                }
            }
            _ => {}
        }
        true
    }

    /// The live panel under the pointer, when the pointer is over one: the
    /// panel's own list scrolls and the transcript stays put, its mouse
    /// selection included. A selection that overlaps the panel's own rows reads
    /// whatever the notch brought under those cells on the next copy; every
    /// other row it covers is unchanged.
    fn panel_under(&self, column: u16, row: u16) -> Option<crate::ui::PanelId> {
        self.panel_hits
            .iter()
            .find(|(rect, _)| rect.contains(column, row))
            .map(|(_, id)| *id)
    }

    /// Whether a full-page modal owns the page — the transcript area and the
    /// composer's rows. The popup, the selectors, the login modal and the ask
    /// question page all paint over that whole region, so draw leaves the input
    /// pane out, a paste goes nowhere, and a click belongs to the page and never
    /// reaches the blocks or composer it is covering.
    pub(crate) fn modal_owns_page(&self) -> bool {
        self.ask_open()
            || self.model_selector.is_some()
            || self.session_selector.is_some()
            || self.theme_selector.is_some()
            || self.effort_selector.is_some()
            || self.command_selector.is_some()
            || self.login_modal.is_some()
            || self.popup.is_some()
    }

    /// Answer a click inside the transcript. The live panels ride at its bottom,
    /// so their rows are hit-tested first — they are the specific targets; a tool
    /// block is the general one.
    pub(super) fn click_transcript(&mut self, col: u16, row: u16) {
        // A full-page modal covers the transcript: a click in it belongs to the
        // page, never to the blocks it is hiding.
        if self.modal_owns_page() {
            return;
        }
        if let Some(hit) = self
            .row_hits
            .iter()
            .find(|(r, _)| r.contains(col, row))
            .map(|(_, hit)| hit.clone())
        {
            match hit {
                // Switch the view to that agent: the transcript, the scroll
                // position and the input all follow it. Main is the first row,
                // so it is always the way back.
                crate::ui::RowHit::Agent(id) => self.focus_pane(id),
                crate::ui::RowHit::ToggleDoneTodos => {
                    self.show_done_todos = !self.show_done_todos;
                }
                crate::ui::RowHit::ToggleAllTodos => {
                    self.show_all_todos = !self.show_all_todos;
                }
                crate::ui::RowHit::ShowGoal => {
                    // The panel's row and a bare `/goal` are one implementation.
                    let mut host = commands::TuiHost {
                        app: self,
                        from_hub: false,
                        hub_error: None,
                    };
                    hrdr_app::CommandHost::show_goal(&mut host);
                }
                crate::ui::RowHit::Background(id, owner) => {
                    // The row and `/background <id>` are one implementation.
                    self.open_background_detail_for(id, owner, false);
                }
            }
            return;
        }
        self.toggle_tool_at(col, row);
    }

    /// Toggle the expansion of the chunk under `(col, row)`, if a click
    /// landed on one. The summary line (or a blank separator between member
    /// rows) folds or lists an activity section; a member row or an open member
    /// body toggles that member alone.
    fn toggle_tool_at(&mut self, col: u16, row: u16) {
        let rect = self
            .tool_hits
            .iter()
            .find(|(r, _)| r.contains(col, row))
            .copied();
        let Some((rect, target)) = rect else { return };
        self.click_tool_target(target, rect.y);
    }

    /// The screen rect of the pane a mouse selection is anchored in — the band
    /// its drag head clamps to and its copied rows are read over. Published
    /// during draw, exactly like the rects themselves.
    pub(crate) fn area_rect(&self, area: SelectionArea) -> HitRect {
        match area {
            SelectionArea::Transcript => self.transcript_rect,
            SelectionArea::Input => self.input_rect,
            SelectionArea::Status => self.status_rect,
        }
    }

    /// The selection as an ordered `(start, end)` pair of screen cells, reading
    /// order (top-left first). `None` when nothing is selected.
    pub(crate) fn selection_span(&self) -> Option<((u16, u16), (u16, u16))> {
        let sel = self.selection?;
        let (a, b) = (sel.anchor, sel.head);
        // Compare row-major: a selection flows through the ends of the rows it
        // crosses, like a terminal's own, not as a rectangular block.
        Some(if (a.1, a.0) <= (b.1, b.0) {
            (a, b)
        } else {
            (b, a)
        })
    }

    /// Put the text under the finished selection on the clipboard, and say so in
    /// a toast — the transcript belongs to the conversation, so copy feedback
    /// goes to the toast stack rather than pushing a notice into it.
    pub(crate) fn copy_selection(&mut self, text: &str) {
        let text = text.trim_end_matches('\n');
        if text.trim().is_empty() {
            return;
        }
        let lines = text.lines().count();
        let plural = if lines == 1 { "" } else { "s" };
        match hrdr_app::clipboard_copy(&mut self.clipboard, text) {
            hrdr_app::ClipboardWrite::Copied => {
                self.toasts
                    .info(format!("copied {lines} line{plural} to clipboard"));
            }
            hrdr_app::ClipboardWrite::Failed => {
                self.toasts.error("clipboard write failed");
            }
            hrdr_app::ClipboardWrite::Unavailable => {
                self.toasts.warn("clipboard unavailable");
            }
        }
    }
}

/// Wheel over an open picker: scroll lines move the highlight (which the view
/// follows); any other event is swallowed — the modal owns the mouse.
fn selector_wheel<T>(sel: &mut Selector<T>, kind: MouseEventKind) {
    match kind {
        MouseEventKind::ScrollUp => (0..MOUSE_SCROLL_LINES).for_each(|_| sel.up()),
        MouseEventKind::ScrollDown => (0..MOUSE_SCROLL_LINES).for_each(|_| sel.down()),
        _ => {}
    }
}
