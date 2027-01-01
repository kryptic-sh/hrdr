//! The full-diff popup: what a middle-truncated `edit`/`replace` block opens
//! when clicked.

use super::*;

impl App {
    /// Open the full-diff popup for the truncated `edit`/`replace` diff block at
    /// transcript index `idx`, provided entry `id` is still the one there. A
    /// stale index — an entry pruned or replaced since the frame that published
    /// the hit — does nothing.
    pub(crate) fn open_diff_popup(&mut self, idx: usize, id: hrdr_transcript::EntryId) {
        let Some(text) = self.diff_popup_text(idx, id) else {
            return;
        };
        self.popup = Some(NoticePopup::diff(text));
    }

    /// The popup's text for the diff block at `idx`: its heading (`edit
    /// src/lib.rs`) on the title row, then the call's whole diff, which the
    /// modal colors like the transcript does. `None` when entry `id` is no
    /// longer at `idx` or is not a finished, successful `edit`/`replace`.
    fn diff_popup_text(&self, idx: usize, id: hrdr_transcript::EntryId) -> Option<String> {
        let transcript = self.panes.active_transcript();
        let entry = transcript.get(idx)?;
        if entry.id() != id {
            return None;
        }
        let DisplayEntry::Tool {
            name,
            args,
            result,
            ok: true,
            done: true,
            ..
        } = entry.display()
        else {
            return None;
        };
        if !hrdr_transcript::is_always_full_tool(name) {
            return None;
        }
        let disp = hrdr_app::tool_display(name, &args, self.unix_style_paths());
        let title = if disp.headline.is_empty() {
            name.to_string()
        } else {
            format!("{name} {}", disp.headline)
        };
        Some(format!("{title}\n{result}"))
    }
}
