//! Keeping the history a strict server accepts, and spotting replies that are
//! not what they look like.

use super::*;

/// Repair a history left dangling by an interrupted turn. An assistant message
/// with `tool_calls` must be followed by a `role:"tool"` result for every call
/// id, or strict servers (OpenAI, and infr) reject the next request. Any
/// tool-calling assistant message missing results (the turn was cancelled
/// mid tool-call) gets a stub result appended for each unanswered id, inserted
/// right after that turn's existing results so ordering stays correct.
///
/// Scans the **whole** history, not just the most recent tool-calling turn: a
/// resumed or hand-edited session can carry an older dangling turn buried
/// earlier in the messages (e.g. two interrupted turns before a save), and
/// leaving it unrepaired would keep the session permanently invalid even after
/// the newest turn is fixed.
/// What hrdr says when its endpoint hands back a tool call as prose.
///
/// The failure it describes is silent by construction. An OpenAI-compatible
/// server that has not been told how to *parse* its model's tool-call syntax
/// still answers 200 with a perfectly well-formed completion — the tool call is
/// just sitting in `content` as text, and `tool_calls` is empty. vLLM does
/// exactly this when started without `--enable-auto-tool-choice
/// --tool-call-parser <parser>`: it returns the raw text rather than erroring,
/// so nothing in the response says anything is wrong. hrdr sees a model that
/// narrates tool use and never calls a tool, forever, with no error to retry.
pub(super) const UNPARSED_TOOL_CALL_NOTICE: &str = "⚠ this endpoint returned a tool call as plain text — it looks like the server isn't \
     parsing tool calls. vLLM needs `--enable-auto-tool-choice --tool-call-parser <parser>`; \
     llama.cpp needs `--jinja` (and a template that supports tools).";

/// Whether `text` looks like a tool call the server failed to parse.
///
/// Keyed on the wrappers the chat templates emit, not on JSON: a model
/// *discussing* a tool call writes its name and arguments, but it does not
/// reproduce the template's control markers. Deliberately narrow — this drives a
/// warning about the operator's setup, and crying wolf about it is worse than
/// staying quiet.
///
/// Host is not part of the test. The symptom only occurs on a self-hosted
/// server (a hosted API parses its own models' output), and "self-hosted" is not
/// something an endpoint's hostname tells you — a vLLM box behind private DNS on
/// another machine is the common case, not the exception.
pub(super) fn looks_like_unparsed_tool_call(text: &str) -> bool {
    const MARKERS: &[&str] = &[
        "<tool_call>",           // Qwen, Hermes, many others
        "<|tool_call",           // Granite / assorted pipe-delimited templates
        "<|python_tag|>",        // Llama 3.x
        "<function=",            // Llama 3.1 built-in / functionary
        "<tool▁call▁begin｜>",   // DeepSeek (its own unicode delimiters)
        "<|tool▁calls▁begin|>",  // DeepSeek R1
        "[TOOL_CALLS]",          // Mistral
        "<|channel|>commentary", // gpt-oss / harmony
        "functools[",            // assorted fine-tunes
    ];
    MARKERS.iter().any(|m| text.contains(m))
}

/// The stub an interrupted turn's dangling tool calls get when nothing says
/// better: the call was killed, so there is no result to wait for.
pub(super) const INTERRUPTED_TOOL_RESULT: &str = "[interrupted]";

pub(crate) fn repair_dangling_tool_calls(messages: &mut Vec<ChatMessage>) {
    repair_dangling_tool_calls_with_reason(messages, INTERRUPTED_TOOL_RESULT, None);
}

/// [`repair_dangling_tool_calls`] with the reason to record, and — when the
/// caller has it in scope — the background registry to consult.
///
/// A call the interrupted turn *parked* instead of killing
/// (`BackgroundKind::Tool`) is answered with a stub naming its task, so the
/// model knows a result will arrive rather than reading the call as lost; a
/// task that was cancelled in the meantime never delivers one, so its call keeps
/// the generic reason. The registry is optional because every other caller (a
/// resumed session, which reloads a snapshot that has no live registry) can only
/// say the generic reason.
pub(crate) fn repair_dangling_tool_calls_with_reason(
    messages: &mut Vec<ChatMessage>,
    reason: &str,
    background: Option<&Mutex<Vec<hrdr_tools::BackgroundTask>>>,
) -> usize {
    // One lock for the whole repair: the parked ids do not change during it,
    // and a per-call lookup would lock once per missing result.
    let parked: std::collections::HashMap<String, u64> = match background {
        Some(tasks) => {
            let tasks = tasks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Newest wins per `tool_id`: push order puts the latest entry last.
            // Cancellation is applied *after* that pick, so an older entry with
            // the same id cannot answer for a newer call that was cancelled.
            let newest: std::collections::HashMap<String, u64> = tasks
                .iter()
                .filter(|task| task.kind == hrdr_tools::BackgroundKind::Tool)
                .filter_map(|task| task.tool_id.clone().map(|id| (id, task.id)))
                .collect();
            let cancelled: std::collections::HashSet<u64> = tasks
                .iter()
                .filter(|task| task.kind == hrdr_tools::BackgroundKind::Tool && task.cancelled)
                .map(|task| task.id)
                .collect();
            newest
                .into_iter()
                .filter(|(_, id)| !cancelled.contains(id))
                .collect()
        }
        None => std::collections::HashMap::new(),
    };
    let mut repaired = 0;
    let mut idx = 0;
    while idx < messages.len() {
        if messages[idx].role != Role::Assistant || messages[idx].tool_calls.is_none() {
            idx += 1;
            continue;
        }
        let call_ids: Vec<String> = messages[idx]
            .tool_calls
            .as_ref()
            .map(|calls| calls.iter().map(|c| c.id.clone()).collect())
            .unwrap_or_default();
        // This turn's own results are the contiguous run of `role:"tool"`
        // messages immediately following it — the next non-tool message starts
        // a different turn, so it can't answer this one's calls.
        let mut end = idx + 1;
        while end < messages.len() && messages[end].role == Role::Tool {
            end += 1;
        }
        let answered: std::collections::HashSet<&str> = messages[idx + 1..end]
            .iter()
            .filter_map(|m| m.tool_call_id.as_deref())
            .collect();
        let missing: Vec<String> = call_ids
            .into_iter()
            .filter(|id| !answered.contains(id.as_str()))
            .collect();
        let inserted = missing.len();
        for (offset, id) in missing.into_iter().enumerate() {
            let stub = match parked.get(&id) {
                Some(task) => format!(
                    "[moved to background task #{task} — its result will arrive when it finishes]"
                ),
                None => reason.to_string(),
            };
            messages.insert(end + offset, ChatMessage::tool_result(id, stub));
        }
        repaired += inserted;
        idx = end + inserted;
    }
    repaired
}

/// Guard against an assistant turn carrying neither text nor a tool call.
///
/// `Accumulator::into_message` leaves both `content` and `tool_calls` unset
/// when the model's reply was genuinely empty (e.g. a `stop` with no delta
/// and no tool call), which serializes as a bare `{"role":"assistant"}` on
/// the wire. Some strict OpenAI-compatible servers 400 on *any* request whose
/// history contains one of those, wedging every later request in the
/// session. A short placeholder keeps the message round-trippable; nothing
/// else about it (in particular, no `tool_calls`) changes, so no
/// tool-call/result pairing invariant is affected.
pub(super) fn ensure_assistant_has_content(msg: &mut ChatMessage) {
    let empty_text = msg
        .content
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .is_empty();
    if empty_text && msg.tool_calls.is_none() {
        msg.content = Some("(no response)".to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock_server::assistant_with_calls;

    /// The unparsed-tool-call detector fires on the template markers a server
    /// leaks when it isn't parsing tool calls, and stays quiet for a model that
    /// is merely *talking* about tools — the false positive that would matter,
    /// since this drives a warning about the operator's setup.
    #[test]
    fn unparsed_tool_call_detection_keys_on_template_markers() {
        for leaked in [
            "<tool_call>\n{\"name\": \"read\", \"arguments\": {}}\n</tool_call>",
            "let me look: <|python_tag|>read(path=\"a.rs\")",
            "<function=read>{\"path\": \"a.rs\"}</function>",
            "[TOOL_CALLS] [{\"name\": \"read\"}]",
            "<|channel|>commentary to=functions.read",
            "functools[{\"name\": \"read\"}]",
        ] {
            assert!(
                looks_like_unparsed_tool_call(leaked),
                "must detect leaked markup: {leaked}"
            );
        }
        for innocent in [
            "I'll call the `read` tool with {\"path\": \"a.rs\"} next.",
            "The tool_call field was empty, so nothing ran.",
            "Use tools like read and grep to explore.",
            "",
        ] {
            assert!(
                !looks_like_unparsed_tool_call(innocent),
                "must not fire on ordinary prose: {innocent}"
            );
        }
    }

    /// A dangling call that was parked is answered with a stub naming its task —
    /// not `[interrupted]` — so the model knows the result is still coming. A
    /// call with no matching entry, or one whose parked task was cancelled (its
    /// result is then never delivered), keeps the generic reason.
    #[test]
    fn dangling_call_repair_names_a_parked_calls_task() {
        let registry = Mutex::new(vec![
            hdrr_task(7, "parked", false),
            hdrr_task(8, "cancelled", true),
        ]);
        let mut msgs = vec![
            ChatMessage::user("go"),
            crate::mock_server::assistant_with_calls(&["parked", "cancelled", "killed"]),
        ];
        let repaired = repair_dangling_tool_calls_with_reason(
            &mut msgs,
            INTERRUPTED_TOOL_RESULT,
            Some(&registry),
        );
        assert_eq!(repaired, 3, "all three calls were dangling");
        assert_eq!(msgs.len(), 5);
        let parked = &msgs[2];
        assert_eq!(parked.tool_call_id.as_deref(), Some("parked"));
        assert_eq!(
            parked.content.as_deref(),
            Some("[moved to background task #7 — its result will arrive when it finishes]"),
            "the parked call names its task"
        );
        let cancelled = &msgs[3];
        assert_eq!(cancelled.tool_call_id.as_deref(), Some("cancelled"));
        assert_eq!(
            cancelled.content.as_deref(),
            Some(INTERRUPTED_TOOL_RESULT),
            "a cancelled task never delivers, so its call is just interrupted"
        );
        let killed = &msgs[4];
        assert_eq!(killed.tool_call_id.as_deref(), Some("killed"));
        assert_eq!(
            killed.content.as_deref(),
            Some(INTERRUPTED_TOOL_RESULT),
            "an un-parked call keeps the generic reason"
        );
    }

    /// A [`hrdr_tools::BackgroundKind::Tool`] registry entry for the repair test.
    fn hdrr_task(id: u64, tool_id: &str, cancelled: bool) -> hrdr_tools::BackgroundTask {
        hrdr_tools::BackgroundTask {
            id,
            kind: hrdr_tools::BackgroundKind::Tool,
            tool_id: Some(tool_id.to_string()),
            label: "shell: cargo test".to_string(),
            cancelled,
            ..Default::default()
        }
    }

    #[test]
    fn repair_backfills_missing_tool_results_after_interrupt() {
        // Interrupted after the first of two calls got its result.
        let mut msgs = vec![
            ChatMessage::user("go"),
            assistant_with_calls(&["a", "b"]),
            ChatMessage::tool_result("a", "done a"),
        ];
        repair_dangling_tool_calls(&mut msgs);
        // A stub was appended for the unanswered "b" — history is now valid.
        assert_eq!(msgs.len(), 4);
        let last = msgs.last().unwrap();
        assert_eq!(last.role, Role::Tool);
        assert_eq!(last.tool_call_id.as_deref(), Some("b"));
        assert_eq!(last.content.as_deref(), Some("[interrupted]"));
    }

    #[test]
    fn repair_is_a_noop_when_all_calls_are_answered() {
        let mut msgs = vec![
            assistant_with_calls(&["a"]),
            ChatMessage::tool_result("a", "done"),
        ];
        let before = msgs.len();
        repair_dangling_tool_calls(&mut msgs);
        assert_eq!(msgs.len(), before);
    }

    #[test]
    fn repair_ignores_history_with_no_tool_calls() {
        let mut msgs = vec![ChatMessage::user("hi"), ChatMessage::assistant("hello")];
        repair_dangling_tool_calls(&mut msgs);
        assert_eq!(msgs.len(), 2);
    }

    // ---- repair_dangling_tool_calls (additional cases) ----

    #[test]
    fn repair_no_op_when_all_answered_then_user_turn() {
        // A complete turn followed by a subsequent user message should not get
        // stubs appended — the tool results are all present.
        let mut msgs = vec![
            ChatMessage::user("first"),
            assistant_with_calls(&["a", "b"]),
            ChatMessage::tool_result("a", "done_a"),
            ChatMessage::tool_result("b", "done_b"),
            ChatMessage::user("second"),
        ];
        let before = msgs.len();
        repair_dangling_tool_calls(&mut msgs);
        assert_eq!(
            msgs.len(),
            before,
            "no stubs expected when all calls answered"
        );
    }

    #[test]
    fn repair_partially_answered_three_calls() {
        // Three tool calls; only first two answered → stub for third only.
        let mut msgs = vec![
            ChatMessage::user("go"),
            assistant_with_calls(&["x", "y", "z"]),
            ChatMessage::tool_result("x", "rx"),
            ChatMessage::tool_result("y", "ry"),
        ];
        repair_dangling_tool_calls(&mut msgs);
        assert_eq!(msgs.len(), 5, "exactly one stub expected");
        let stub = msgs.last().unwrap();
        assert_eq!(stub.role, Role::Tool);
        assert_eq!(stub.tool_call_id.as_deref(), Some("z"));
        assert_eq!(stub.content.as_deref(), Some("[interrupted]"));
    }

    #[test]
    fn repair_leaves_already_answered_turn_untouched_when_a_later_turn_dangles() {
        // An already-complete earlier turn must not get a spurious extra stub
        // just because a later turn also needs repairing.
        let mut msgs = vec![
            ChatMessage::user("first request"),
            // First tool-calling turn: fully answered.
            assistant_with_calls(&["a"]),
            ChatMessage::tool_result("a", "result for a"),
            // User continues; second tool-calling turn is left dangling.
            ChatMessage::user("second request"),
            assistant_with_calls(&["b"]),
        ];
        repair_dangling_tool_calls(&mut msgs);
        // Exactly one stub for "b" appended; the already-answered "a" must be
        // left strictly untouched (no second stub for it).
        assert_eq!(msgs.len(), 6, "exactly one stub expected");
        let stub = msgs.last().unwrap();
        assert_eq!(stub.role, Role::Tool);
        assert_eq!(stub.tool_call_id.as_deref(), Some("b"));
        assert_eq!(stub.content.as_deref(), Some("[interrupted]"));
        // Ensure "a" still has exactly its original result and no extra stub.
        let a_results: Vec<_> = msgs
            .iter()
            .filter(|m| m.role == Role::Tool && m.tool_call_id.as_deref() == Some("a"))
            .collect();
        assert_eq!(
            a_results.len(),
            1,
            "no duplicate stub for already-answered 'a'"
        );
    }

    #[test]
    fn repair_fixes_every_dangling_turn_not_just_the_latest() {
        // A resumed/hand-edited session can carry more than one dangling
        // tool-calling turn (e.g. two separate interruptions before a save).
        // Before this fix, only the single most-recent dangling turn was
        // repaired (via `rposition`), so an older dangling turn stayed
        // permanently invalid even after the newest one was fixed.
        let mut msgs = vec![
            ChatMessage::user("first request"),
            // First tool-calling turn: left dangling (no results at all).
            assistant_with_calls(&["a", "b"]),
            ChatMessage::user("second request"),
            // Second tool-calling turn: partially answered.
            assistant_with_calls(&["c", "d"]),
            ChatMessage::tool_result("c", "done c"),
        ];
        repair_dangling_tool_calls(&mut msgs);

        // Stub results for "a" and "b" must be inserted immediately after the
        // first assistant turn — not appended at the very end of the history,
        // which would put them after the unrelated second turn.
        assert_eq!(msgs[2].role, Role::Tool);
        assert_eq!(msgs[2].tool_call_id.as_deref(), Some("a"));
        assert_eq!(msgs[2].content.as_deref(), Some("[interrupted]"));
        assert_eq!(msgs[3].role, Role::Tool);
        assert_eq!(msgs[3].tool_call_id.as_deref(), Some("b"));
        assert_eq!(msgs[3].content.as_deref(), Some("[interrupted]"));

        // The second turn's missing "d" gets its own stub, after "c"'s result.
        let d_stub = msgs
            .iter()
            .find(|m| m.role == Role::Tool && m.tool_call_id.as_deref() == Some("d"))
            .expect("second dangling turn must also be repaired");
        assert_eq!(d_stub.content.as_deref(), Some("[interrupted]"));

        // Every call id across both turns now has exactly one answer.
        for id in ["a", "b", "c", "d"] {
            let count = msgs
                .iter()
                .filter(|m| m.role == Role::Tool && m.tool_call_id.as_deref() == Some(id))
                .count();
            assert_eq!(count, 1, "call '{id}' must have exactly one result");
        }
    }

    // ---- ensure_assistant_has_content ----

    /// An assistant reply with neither text nor a tool call serializes as a bare
    /// `{"role":"assistant"}` on the wire, which some strict OpenAI-compatible
    /// servers reject on every later request. The guard must give it placeholder
    /// text so the message round-trips.
    #[test]
    fn ensure_assistant_has_content_fills_a_genuinely_empty_reply() {
        let mut empty = ChatMessage {
            role: Role::Assistant,
            content: None,
            reasoning_content: None,
            anthropic_thinking_blocks: vec![],
            responses_reasoning_items: vec![],
            attachments: vec![],
            origin: MessageOrigin::User,
            tool_calls: None,
            tool_call_id: None,
            name: None,
        };
        ensure_assistant_has_content(&mut empty);
        assert_eq!(empty.content.as_deref(), Some("(no response)"));
        assert!(empty.tool_calls.is_none());
    }

    /// A reply with actual text, or one that only called tools, is left
    /// untouched — the guard only fires when there is truly nothing at all.
    #[test]
    fn ensure_assistant_has_content_leaves_text_or_tool_calls_alone() {
        let mut with_text = ChatMessage::assistant("hi");
        ensure_assistant_has_content(&mut with_text);
        assert_eq!(with_text.content.as_deref(), Some("hi"));

        let mut with_calls = assistant_with_calls(&["a"]);
        ensure_assistant_has_content(&mut with_calls);
        assert_eq!(
            with_calls.content, None,
            "a tool-calls-only reply is not the empty case this guards against"
        );
        assert!(with_calls.tool_calls.is_some());
    }
}
