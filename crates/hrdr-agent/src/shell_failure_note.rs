//! Reminder appended (model-only) to the first [`MAX_NOTES_PER_TURN`] failing
//! `shell` results of a turn: when the model knows why a command failed, ask
//! whether the next session would hit it too, and save or report it if so.
//!
//! Prompt wording alone did not make the model save a fact it found out by
//! failing — it explained the cause in its final message and saved nothing
//! (docs/prompt.md, "Memory placement") — so the reminder sits on the failure
//! itself.

use std::sync::Mutex;
use std::sync::atomic::{
    AtomicBool,
    Ordering,
};

use hrdr_tools::ToolRegistry;

/// How many failing `shell` results in a turn get the reminder. Two rather
/// than one because a harmless probe (a missing directory makes `ls` exit 2)
/// can spend a single note and leave the real failure later in the turn
/// without one.
const MAX_NOTES_PER_TURN: usize = 2;

/// Per-turn state for the shell-failure reminder: the note text for this
/// agent's channels, and how many failing shell results have already been
/// annotated this turn.
pub(crate) struct ShellFailureNote {
    notes_given: usize,
    note: String,
}

impl ShellFailureNote {
    /// Build the note for an agent's tool set and role.
    pub(crate) fn for_agent(tools: &ToolRegistry, delegated: bool) -> Self {
        let mut state = Self {
            notes_given: 0,
            note: String::new(),
        };
        state.begin_turn(tools, delegated);
        state
    }

    /// Reset for a new turn: the next [`MAX_NOTES_PER_TURN`] failing shell
    /// results get the note again.
    pub(crate) fn begin_turn(&mut self, tools: &ToolRegistry, delegated: bool) {
        self.notes_given = 0;
        self.note = note_text(tools, delegated);
    }

    /// The note to append to the model's copy of a tool result, when
    /// `tool_name` is `shell` and it failed, among this turn's first
    /// [`MAX_NOTES_PER_TURN`].
    pub(crate) fn on_tool_result(&mut self, tool_name: &str, failed: bool) -> Option<String> {
        if tool_name != "shell" {
            return None;
        }
        self.on_shell_failure(failed)
    }

    /// The note to append to a shell result's model-facing text, when it
    /// failed and is among this turn's first [`MAX_NOTES_PER_TURN`].
    pub(crate) fn on_shell_failure(&mut self, failed: bool) -> Option<String> {
        if !failed || self.notes_given >= MAX_NOTES_PER_TURN {
            return None;
        }
        self.notes_given += 1;
        Some(format!("\n\n{}", self.note))
    }
}

/// Move a parked shell call's failure signal into the agent's background set,
/// keyed by the background entry the call became, so its delivery can carry
/// the reminder. The id is recorded only while the entry is still present and
/// not cancelled, so a cancelled or pruned task leaves none behind. Every other
/// tool leaves its slot empty.
pub(crate) fn record_parked_shell_failure(
    id: u64,
    shell_failure: &AtomicBool,
    background_tasks: &Mutex<Vec<hrdr_tools::BackgroundTask>>,
    background_shell_failures: &Mutex<std::collections::HashSet<u64>>,
) {
    if !shell_failure.load(Ordering::Acquire) {
        return;
    }
    let tasks = background_tasks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if tasks.iter().any(|t| t.id == id && !t.cancelled) {
        background_shell_failures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id);
    }
}

/// The note text for `tools` and `delegated`: every agent gets a note naming
/// the channels it has: a save channel where it has one, and its report (to the
/// user for a main agent, to its parent for a sub-agent). `AGENTS.md` is named
/// only for a main agent that can edit it, memory only when `memory_write` is
/// registered, and a sub-agent always reports project setup rather than editing
/// `AGENTS.md`.
fn note_text(tools: &ToolRegistry, delegated: bool) -> String {
    let can_edit = tools.get("edit").is_some() || tools.get("replace").is_some();
    let has_memory = tools.get("memory_write").is_some();
    let can_save = if delegated {
        has_memory
    } else {
        can_edit || has_memory
    };
    let cause = if can_save { "save" } else { "report" };
    let destination = if delegated {
        if has_memory {
            "Save a missing tool or a limit with `memory_write` in global memory, starting with \
             the machine's name. Report project setup in your report."
        } else {
            "Report a missing tool, a limit, or project setup in your report."
        }
    } else {
        match (can_edit, has_memory) {
            (true, true) => {
                "Save a missing tool or a limit with `memory_write` in global memory, starting \
                 with the machine's name. Add project setup to AGENTS.md by its rules; only when \
                 the task lists the only files you may change, report it instead."
            }
            (true, false) => {
                "Report a missing tool or a limit in your report to the user. Add project setup \
                 to AGENTS.md by its rules; only when the task lists the only files you may \
                 change, report it instead."
            }
            (false, true) => {
                "Save a missing tool or a limit with `memory_write` in global memory, starting \
                 with the machine's name. Report project setup in your report to the user."
            }
            (false, false) => "Report a missing tool, a limit, or project setup in your report.",
        }
    };
    format!(
        "[note: if the next session would hit this failure too (undocumented setup, a missing \
         tool, a limit of this machine or sandbox), {cause} the cause before you finish: that \
         is part of this task, not extra scope, even if it is easy to find out again. \
         {destination} An ordinary bug or a mistyped command is not such a fact.]"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use hrdr_tools::{
        Tool,
        ToolContext,
    };

    struct Named(&'static str);

    #[async_trait]
    impl Tool for Named {
        fn name(&self) -> &'static str {
            self.0
        }
        fn description(&self) -> &'static str {
            "test tool"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(
            &self,
            _args: serde_json::Value,
            _ctx: &ToolContext,
        ) -> anyhow::Result<String> {
            Ok(String::new())
        }
    }

    const WORD_LIMIT: usize = 100;

    fn registry(names: &[&'static str]) -> ToolRegistry {
        let mut registry = ToolRegistry::new();
        for name in names {
            registry.register(std::sync::Arc::new(Named(name)));
        }
        registry
    }

    fn note_from(names: &[&'static str], delegated: bool) -> Option<String> {
        let note = ShellFailureNote::for_agent(&registry(names), delegated)
            .on_tool_result("shell", true)?;
        assert!(
            note.split_whitespace().count() <= WORD_LIMIT,
            "note too long: {note}"
        );
        Some(note)
    }

    /// The first two failing shell results of a turn get the note, a third one
    /// does not, and a new turn gets the note again.
    #[test]
    fn the_first_two_failing_shell_results_of_a_turn_get_the_note() {
        let tools = registry(&["edit"]);
        let mut state = ShellFailureNote::for_agent(&tools, false);

        assert!(
            state.on_tool_result("shell", true).is_some(),
            "the first failing shell result gets the note"
        );
        assert!(
            state.on_tool_result("shell", true).is_some(),
            "the second failing shell result gets the note"
        );
        assert!(
            state.on_tool_result("shell", true).is_none(),
            "a third failing shell result in the same turn does not"
        );

        state.begin_turn(&tools, false);
        assert!(
            state.on_tool_result("shell", true).is_some(),
            "a new turn gets the note again"
        );
    }

    /// A successful shell result and a non-shell tool do not earn the note.
    #[test]
    fn success_and_other_tools_do_not_get_the_note() {
        let tools = registry(&["edit"]);
        let mut state = ShellFailureNote::for_agent(&tools, false);

        assert!(
            state.on_tool_result("shell", false).is_none(),
            "a successful shell result gets no note"
        );
        assert!(
            state.on_tool_result("read", true).is_none(),
            "a non-shell tool gets no note"
        );
        assert!(
            state.on_tool_result("shell", true).is_some(),
            "a real failure still gets the note afterwards"
        );
    }

    /// The note names only the channels the agent actually has: every agent
    /// gets a note, with a save channel where it has one and its report
    /// otherwise.
    #[test]
    fn the_note_text_follows_the_agents_channels() {
        // Main agent with an editor and memory: memory for a limit, AGENTS.md
        // for project setup.
        let main_both = "[note: if the next session would hit this failure too (undocumented setup, \
                          a missing tool, a limit of this machine or sandbox), save the cause \
                          before you finish: that is part of this task, not extra scope, even if \
                          it is easy to find out again. Save a missing tool or a limit with \
                          `memory_write` in global memory, starting with the machine's name. Add \
                          project setup to AGENTS.md by its rules; only when the task lists the \
                          only files you may change, report it instead. An ordinary bug or a \
                          mistyped command is not such a fact.]";
        for editors in [
            &["edit", "memory_write"][..],
            &["replace", "memory_write"][..],
        ] {
            let note = note_from(editors, false).expect("main agent with both channels");
            assert_eq!(note.trim_start(), main_both);
        }

        // Main agent with edit/replace only: AGENTS.md for project setup, and
        // machine limits or missing tools reported to the user.
        for editors in [&["edit"][..], &["replace"][..]] {
            let note = note_from(editors, false).expect("main agent with an editor");
            assert!(note.contains("AGENTS.md"), "{note}");
            assert!(
                note.contains("Report a missing tool or a limit in your report to the user"),
                "{note}"
            );
            assert!(!note.contains("global memory"), "{note}");
            assert!(!note.contains("memory_write"), "{note}");
        }

        // Main agent with memory only: memory is named with its scope and
        // project setup goes in the report (it cannot edit `AGENTS.md`).
        let note = note_from(&["memory_write"], false).expect("main agent with memory");
        assert!(note.contains("global memory"), "{note}");
        assert!(note.contains("starting with the machine's name"), "{note}");
        assert!(
            note.contains("Report project setup in your report to the user"),
            "{note}"
        );
        assert!(!note.contains("AGENTS.md"), "{note}");

        // Sub-agent with memory: memory plus its report, never AGENTS.md.
        for tools in [
            &["edit", "memory_write"][..],
            &["replace", "memory_write"][..],
            &["memory_write"][..],
        ] {
            let note = note_from(tools, true).expect("sub-agent with memory");
            assert!(note.contains("global memory"), "{note}");
            assert!(note.contains("starting with the machine's name"), "{note}");
            assert!(
                note.contains("Report project setup in your report"),
                "{note}"
            );
            assert!(!note.contains("AGENTS.md"), "{note}");
        }

        // Sub-agent with an editor but no memory_write, or with neither
        // channel, has only its report; a main agent with neither has only its
        // report too — and every variant still names where a missing tool goes.
        for (tools, delegated) in [
            (&["edit"][..], true),
            (&["replace"][..], true),
            (&["read", "shell"][..], true),
            (&["read", "shell"][..], false),
            (&["write"][..], false),
        ] {
            let note = note_from(tools, delegated).expect("an agent with a report channel");
            assert_eq!(
                note.trim_start(),
                "[note: if the next session would hit this failure too (undocumented setup, a \
                 missing tool, a limit of this machine or sandbox), report the cause before you \
                 finish: that is part of this task, not extra scope, even if it is easy to find \
                 out again. Report a missing tool, a limit, or project setup in your report. An \
                 ordinary bug or a mistyped command is not such a fact.]",
                "tools {tools:?}, delegated {delegated}"
            );
        }
    }

    /// Every variant says saving or reporting the fact is part of the task,
    /// not extra scope, even when it could be found out again, and keeps the
    /// ordinary-bug exception last.
    #[test]
    fn every_variant_answers_the_extra_scope_and_rediscovery_objections() {
        let variants: &[(&[&str], bool)] = &[
            (&["edit", "memory_write"], false),
            (&["edit"], false),
            (&["memory_write"], false),
            (&["read", "shell"], false),
            (&["edit", "memory_write"], true),
            (&["memory_write"], true),
            (&["edit"], true),
            (&["read", "shell"], true),
        ];
        for (tools, delegated) in variants {
            let note = note_from(tools, *delegated).expect("every agent has a channel");
            assert!(note.contains("part of this task"), "{note}");
            assert!(note.contains("not extra scope"), "{note}");
            assert!(
                note.contains(
                    "if the next session would hit this failure too (undocumented setup, a \
                     missing tool, a limit of this machine or sandbox)"
                ),
                "{note}"
            );
            assert!(
                note.contains("even if it is easy to find out again"),
                "{note}"
            );
            assert!(note.contains("missing tool"), "{note}");
            assert!(
                note.ends_with("An ordinary bug or a mistyped command is not such a fact.]"),
                "{note}"
            );
        }
    }

    /// A parked shell call's failure signal is carried into the agent's
    /// background set under the entry's id only while that entry is still
    /// present and not cancelled.
    #[test]
    fn a_parked_shell_failure_is_recorded_only_for_a_live_background_entry() {
        let live = Mutex::new(vec![hrdr_tools::BackgroundTask {
            id: 7,
            ..Default::default()
        }]);
        let failures = Mutex::new(std::collections::HashSet::new());
        record_parked_shell_failure(7, &AtomicBool::new(true), &live, &failures);
        assert!(
            failures.lock().unwrap().contains(&7),
            "the parked call's failure is keyed by its background id"
        );

        let failures = Mutex::new(std::collections::HashSet::new());
        record_parked_shell_failure(7, &AtomicBool::new(false), &live, &failures);
        assert!(
            failures.lock().unwrap().is_empty(),
            "a parked call that did not fail records nothing"
        );

        let cancelled = Mutex::new(vec![hrdr_tools::BackgroundTask {
            id: 9,
            cancelled: true,
            ..Default::default()
        }]);
        let failures = Mutex::new(std::collections::HashSet::new());
        record_parked_shell_failure(9, &AtomicBool::new(true), &cancelled, &failures);
        assert!(
            failures.lock().unwrap().is_empty(),
            "a cancelled entry leaves no id behind"
        );

        let pruned = Mutex::new(Vec::new());
        let failures = Mutex::new(std::collections::HashSet::new());
        record_parked_shell_failure(10, &AtomicBool::new(true), &pruned, &failures);
        assert!(
            failures.lock().unwrap().is_empty(),
            "a pruned entry leaves no id behind"
        );
    }
}
