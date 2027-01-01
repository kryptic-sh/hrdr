//! The full-diff popup: what a middle-truncated `edit`/`replace` block opens
//! when clicked.

use super::*;

impl App {
    /// Open the full-diff popup for the truncated `edit`/`replace` diff block at
    /// transcript index `idx`. A stale index — a pruned or replaced entry — does
    /// nothing.
    pub(crate) fn open_diff_popup(&mut self, idx: usize) {
        let Some(text) = self.diff_popup_text(idx) else {
            return;
        };
        self.popup = Some(NoticePopup::diff(text));
    }

    /// The popup's text for the diff block at `idx`: its heading (`edit
    /// src/lib.rs`) on the title row, then the call's whole diff, which the
    /// modal colors like the transcript does.
    fn diff_popup_text(&self, idx: usize) -> Option<String> {
        let transcript = self.panes.active_transcript();
        let entry = transcript.get(idx)?;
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
