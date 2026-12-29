//! The message that replaces the history: the summary's framing and the carried
//! todo list and goal.

use hrdr_llm::CompactionReason;
use hrdr_tools::{
    Goal,
    TodoItem,
};

use super::estimate::estimate_tokens_in_messages;
use crate::{
    Agent,
    ChatMessage,
};

/// The prose that introduces a reinjected summary.
///
/// Framing matters more than it looks. The model reading this has no memory of
/// the conversation the summary describes, so without being told what the text
/// IS it treats the contents as a plan rather than as a record — and redoes work
/// that is already finished, which is the characteristic failure of a compacted
/// agent. Two things it therefore has to say: the summary is a record of work
/// ALREADY DONE, and where the summary and the verbatim tail disagree the tail
/// wins.
///
/// That last point is load-bearing since the summarization request covers the
/// whole history rather than just the head: the tail is described by the summary
/// AND present verbatim, so the model sees the same events twice, at different
/// levels of detail and possibly with the summary's own inaccuracies.
///
/// `reason` opens it honestly — "ran out of context" is simply untrue of a
/// `/compact` the user chose to run.
pub(super) fn continuation_framing(reason: CompactionReason, has_tail: bool) -> String {
    let opening = match reason {
        CompactionReason::UserRequested => "This conversation was compacted at the user's request.",
        CompactionReason::ContextFilling => {
            "This conversation was compacted because it was filling the context window."
        }
        CompactionReason::ContextOverflow => {
            "This conversation was compacted because it exceeded the context window."
        }
        CompactionReason::ModelSwitch => {
            "This conversation was compacted so it could move to a model with a smaller context window."
        }
        CompactionReason::CacheExpiry => {
            "This conversation was compacted while its prompt cache was still warm, so the next turn would not have to re-read the whole history."
        }
    };
    let tail = if has_tail {
        " The most recent messages follow it verbatim: where they and the summary describe the \
         same events, the verbatim messages are authoritative and the summary is the condensed \
         account."
    } else {
        ""
    };
    format!(
        "{opening} The summary below was written by a model reading the full history, and it \
         REPLACES that history — it is a record of what has already happened, not a plan.{tail} \
         Work the summary describes as done IS done: continue from where it leaves off, and do \
         not repeat it. If you need a detail the summary does not carry, read it from the \
         source rather than assuming."
    )
}

/// The whole message that replaces the history ahead of the verbatim tail: the
/// framing, the summary, then the live lists from [`render_carried_lists`]. The
/// projection that decides whether a proactive pass is worth it builds it with
/// an empty summary, so it is charged for the lists too.
pub(super) fn continuation_message(
    reason: CompactionReason,
    has_tail: bool,
    summary: &str,
    lists: Option<&str>,
) -> String {
    let mut out = format!("{}\n\n{summary}", continuation_framing(reason, has_tail));
    if let Some(lists) = lists {
        out.push_str("\n\n");
        out.push_str(lists);
    }
    out
}

/// The most open todos the continuation message lists. Past it the rest are
/// counted, not shown: the store still holds them, and the section says how
/// many it left out.
pub(super) const CARRIED_LIST_MAX_ITEMS: usize = 50;

/// The most characters of rows one list (the open todos, or the goal) adds to
/// the continuation message. Rows are shown whole until this or
/// [`CARRIED_LIST_MAX_ITEMS`] would be passed, and the rest are counted. An item
/// is never cut to fit: a model that rewords an item from what it is shown
/// would store the cut text in place of the whole one.
pub(super) const CARRIED_LIST_MAX_CHARS: usize = 8_000;

/// How the carried todo list is changed — the one part of the carried section
/// that depends on the todo tools' shape. `todo_update` changes only the items
/// it names, so a todo the section only counts stays as it is; the model is
/// pointed at `todo_list` to see those.
pub(super) const CARRIED_TODO_UPDATE_RULE: &str = "Change a todo with `todo_update`, naming it by its id: \
     it changes only the items it names and leaves every other todo as it is, including those \
     counted below but not shown. Add new work with `todo_create`, and read the whole list, \
     finished items included, with `todo_list`.";

/// The live todo list and goal, rendered for the continuation message that
/// replaces the history — `None` when there are no open todos and no goal.
///
/// A summary is a model's account of the session, and the todo list in it is
/// whatever that model chose to keep. Reading the list from the summary is how a
/// compacted agent lost every open item: it rebuilt the list from memory and the
/// replacing call dropped the rest. The store never lost them; the model's view
/// of it did. So the list comes from the store, verbatim, with ids, and says it
/// is authoritative.
///
/// Open todos (`pending`, `in_progress`) are listed with their status and wait
/// links; finished ones (`completed`, `cancelled`) are only counted, since
/// nothing is left to do on them, and [`CARRIED_TODO_UPDATE_RULE`] says how to
/// read them. The open todos are shown as whole rows within
/// [`CARRIED_LIST_MAX_ITEMS`] and [`CARRIED_LIST_MAX_CHARS`], and the rest are
/// counted. The goal, `pending` or `paused`, is listed with its status, whole,
/// when it fits [`CARRIED_LIST_MAX_CHARS`]; otherwise the section says it is
/// set and points at `goal_show`.
pub(super) fn render_carried_lists(todos: &[TodoItem], goal: Option<&Goal>) -> Option<String> {
    let open: Vec<&TodoItem> = todos
        .iter()
        .filter(|t| matches!(t.status.as_str(), "pending" | "in_progress"))
        .collect();
    let finished = todos.len() - open.len();
    if open.is_empty() && goal.is_none() {
        return None;
    }
    let mut body = format!(
        "The session's live todo list and goal, read from the session \
         itself at this compaction — not from the summary. They are authoritative: where the \
         summary says something else about tasks, this list wins. Keep working from it; never \
         rebuild the list from the summary. {CARRIED_TODO_UPDATE_RULE}\n"
    );
    if !open.is_empty() || finished > 0 {
        body.push_str("\nTodos (open):\n");
        let rows = open.iter().map(|t| {
            let mut row = format!("- #{} [{}] {}", t.id, t.status, carried_content(&t.content));
            if let Some(target) = t.waits_on {
                row.push_str(&format!(" (waits on #{target})"));
            }
            row.push('\n');
            row
        });
        let shown = push_bounded_rows(&mut body, rows);
        if open.is_empty() {
            body.push_str("(none)\n");
        }
        let hidden = open.len() - shown;
        if hidden > 0 {
            body.push_str(&format!("{} not shown.\n", counted(hidden, "open todo")));
        }
        if finished > 0 {
            body.push_str(&format!(
                "{} not shown.\n",
                counted(finished, "completed or cancelled todo")
            ));
        }
    }
    if let Some(goal) = goal {
        body.push_str("\nGoal:\n");
        if goal.is_paused() {
            body.push_str("A `paused` goal is on hold until it is resumed.\n");
        }
        let row = format!(
            "- [{}] {}\n",
            goal.status.as_str(),
            carried_content(&goal.content)
        );
        if push_bounded_rows(&mut body, std::iter::once(row)) == 0 {
            body.push_str("The goal is set but too long to show; read it with `goal_show`.\n");
        }
    }
    Some(hrdr_transcript::wrapper::session_lists_block(&body))
}

/// `n` and `noun`, with the noun's plural `s` when `n` is not one, and the verb
/// that agrees with it: "1 open todo is", "2 open todos are".
fn counted(n: usize, noun: &str) -> String {
    if n == 1 {
        format!("1 {noun} is")
    } else {
        format!("{n} {noun}s are")
    }
}

/// Appends whole `rows` to `out` until the next one would pass
/// [`CARRIED_LIST_MAX_ITEMS`] or [`CARRIED_LIST_MAX_CHARS`], and returns how
/// many it appended. It stops at the first row that does not fit rather than
/// skipping to a shorter one, so what is shown is always a prefix of the list.
fn push_bounded_rows(out: &mut String, rows: impl Iterator<Item = String>) -> usize {
    let mut shown = 0;
    let mut chars = 0;
    for row in rows.take(CARRIED_LIST_MAX_ITEMS) {
        chars += row.chars().count();
        if chars > CARRIED_LIST_MAX_CHARS {
            break;
        }
        out.push_str(&row);
        shown += 1;
    }
    shown
}

/// One item's content for [`render_carried_lists`], whole, on one line: every
/// control character (a newline among them) becomes a space, so a row cannot
/// break the list or forge another row. That is the one way the shown text
/// differs from the stored text: an item resent from this list stores its
/// newlines and tabs back as spaces.
fn carried_content(content: &str) -> String {
    content
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

impl Agent {
    /// This agent's own todo list and goal for the continuation message — a
    /// sub-agent's are its own, since it compacts through this same path.
    pub(super) fn carried_lists(&self) -> Option<String> {
        let todos = self.todos_owned();
        let goal = self
            .goal()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        render_carried_lists(&todos, goal.as_ref())
    }

    /// What the request after a compaction starting the tail at `tail_start`
    /// would cost, tools aside: the system prompt, the continuation (framing
    /// and the carried lists, with the summary charged at the full output
    /// allowance instead) and the verbatim tail.
    pub(crate) fn projected_prompt_tokens(
        &self,
        reason: CompactionReason,
        tail_start: usize,
    ) -> u32 {
        let target = self.client.token_target();
        let continuation = ChatMessage::user(continuation_message(
            reason,
            tail_start < self.messages.len(),
            "",
            self.carried_lists().as_deref(),
        ));
        estimate_tokens_in_messages(&self.messages[..1], target)
            .saturating_add(estimate_tokens_in_messages(
                std::slice::from_ref(&continuation),
                target,
            ))
            .saturating_add(estimate_tokens_in_messages(
                &self.messages[tail_start..],
                target,
            ))
            .saturating_add(self.compact_output_allowance())
    }
}
