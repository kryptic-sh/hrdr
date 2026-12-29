use super::*;

#[cfg(test)]
mod todo_panel_tests {
    use super::{
        goal_row,
        todo_row,
    };

    /// The panel row leads with the status mark — the spinner sits before the
    /// `#N` reference, which is the same shape the todo tools' render shows,
    /// so what the user sees and what the input box can point at (`todo#N`)
    /// agree.
    #[test]
    fn a_todo_row_leads_with_the_status_mark_then_the_stable_id() {
        let t = hrdr_tools::TodoItem {
            content: "fix it".to_string(),
            id: 7,
            status: "in_progress".to_string(),
            evidence: None,
            waits_on: None,
        };
        assert_eq!(todo_row(&t, "⠋"), "⠋ #7 fix it");
        // An id-less (legacy) item renders as `#0` — unassigned, but the shape
        // is unchanged.
        let t = hrdr_tools::TodoItem {
            content: "legacy".to_string(),
            id: 0,
            status: "completed".to_string(),
            evidence: None,
            waits_on: None,
        };
        assert_eq!(todo_row(&t, "✓"), "✓ #0 legacy");
    }

    #[test]
    fn an_active_goal_is_one_compact_row() {
        let goal = hrdr_tools::Goal::new("ship it".to_string());
        assert_eq!(goal_row(&goal), "○ /goal active");
    }

    #[test]
    fn a_paused_goal_says_paused() {
        let mut goal = hrdr_tools::Goal::new("ship it".to_string());
        goal.pause();
        assert_eq!(goal_row(&goal), "○ /goal paused");
    }

    /// A switcher row is a click target too: a wide sub-agent label must be cut
    /// by columns, not chars, or it wraps and shifts every row below it.
    #[test]
    fn an_agent_row_title_is_cut_to_columns() {
        use unicode_width::UnicodeWidthStr;
        let title = super::agent_row_title("⠹", "日本語のとても長いサブエージェント名", 12);
        assert!(
            UnicodeWidthStr::width(title.as_str()) <= 12,
            "{title:?} is {} columns",
            UnicodeWidthStr::width(title.as_str())
        );
        assert!(title.ends_with('…'), "{title:?}");
    }

    /// The cut is by display width, and a VS16 sequence counts as the two
    /// columns it renders as — measuring chars would let the row wrap.
    #[test]
    fn truncation_counts_display_columns_not_chars() {
        use unicode_width::UnicodeWidthStr;
        assert_eq!(super::truncate_columns("abc", 3), "abc");
        assert_eq!(super::truncate_columns("abcd", 3), "ab…");
        assert_eq!(super::truncate_columns("❤️❤️❤️", 3), "❤️…");
        for s in ["❤️❤️❤️", "日本語の文章です", "line\nbreak"] {
            let cut = super::truncate_columns(s, 7);
            assert!(
                UnicodeWidthStr::width(cut.as_str()) <= 7,
                "{cut:?} from {s:?} is {} columns",
                UnicodeWidthStr::width(cut.as_str())
            );
        }
    }
}

#[cfg(test)]
mod subagent_tests {
    use super::{
        agent_sort_key,
        subagent_scroll,
        todo_sort_key,
    };
    use hrdr_app::{
        PaneId,
        PaneRow,
        PaneStatus,
    };

    /// The TODO panel groups by status: in-progress on top, pending next, then
    /// completed, then cancelled — and stable within each group. A cancelled
    /// item listed before a completed one still sorts after it; an unknown
    /// status sorts with the pending ones.
    #[test]
    fn todos_sort_in_progress_then_pending_then_completed_then_cancelled() {
        let mut rows = [
            ("cancelled c", "cancelled"),
            ("done a", "completed"),
            ("pending a", "pending"),
            ("active", "in_progress"),
            ("mystery", "weird"),
            ("done b", "completed"),
            ("pending b", "pending"),
        ];
        rows.sort_by_key(|(_, status)| todo_sort_key(status));
        let order: Vec<&str> = rows.iter().map(|(c, _)| *c).collect();
        assert_eq!(
            order,
            vec![
                "active",
                "pending a",
                "mystery",
                "pending b",
                "done a",
                "done b",
                "cancelled c",
            ]
        );
    }

    /// The agent panel groups: main on top, running/idle in the middle, finished
    /// (Done) at the bottom — stable within each group.
    #[test]
    fn agents_sort_main_then_running_then_done() {
        let row = |id: PaneId, status: PaneStatus| PaneRow {
            id,
            title: String::new(),
            status,
            active: false,
        };
        let mut rows = [
            row(PaneId(1), PaneStatus::Done),
            row(PaneId(2), PaneStatus::Running),
            row(PaneId::MAIN, PaneStatus::Idle),
            row(PaneId(3), PaneStatus::Idle),
            row(PaneId(4), PaneStatus::Done),
        ];
        rows.sort_by_key(agent_sort_key);
        let order: Vec<PaneId> = rows.iter().map(|r| r.id).collect();
        assert_eq!(
            order,
            vec![
                PaneId::MAIN,
                PaneId(2), // running
                PaneId(3), // idle (not finished) stays with the middle group
                PaneId(1), // done
                PaneId(4),
            ]
        );
    }

    /// Rows past the panel's height scroll off the top, newest at the bottom.
    #[test]
    fn scroll_pins_the_newest_agent_to_the_bottom() {
        assert_eq!(subagent_scroll(2, 4), 0, "content fits");
        assert_eq!(subagent_scroll(0, 4), 0, "empty");
        assert_eq!(subagent_scroll(6, 4), 2, "two oldest scrolled off");
    }
}
