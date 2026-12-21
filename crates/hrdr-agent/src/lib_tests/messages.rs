use super::*;

// ---- timestamps + durations ----

/// A real user turn is prefixed with an immutable local-time stamp, in the
/// content itself, so it reaches the model, persists to the session file,
/// and never re-renders (cache-stable). It's a `Role::User` message.
#[test]
fn timestamped_user_message_stamps_the_content_immutably() {
    let m = timestamped_user_message("fix the bug");
    assert_eq!(m.role, Role::User);
    let body = m.content.as_deref().unwrap();
    assert!(body.ends_with("fix the bug"), "{body}");
    // Leads with a bracketed timestamp: `[YYYY-MM-DD HH:MM:SS ±HH:MM] `.
    assert!(body.starts_with('['), "{body}");
    let stamp = &body[1..body.find(']').unwrap()];
    assert_eq!(stamp.len(), "2026-07-16 14:30:05 +08:00".len(), "{stamp}");
    // Same input twice: the STAMP may differ (time moved) but each is fixed
    // once created — this just proves the payload is preserved verbatim.
    assert!(
        timestamped_user_message("hi")
            .content
            .unwrap()
            .ends_with("hi")
    );
}

/// `strip_user_timestamp` reverses the stamp for human-facing text (session
/// names, labels) and is a no-op on anything that isn't actually stamped.
#[test]
fn strip_user_timestamp_reverses_the_stamp_only_when_present() {
    // Round-trips the real stamp.
    let stamped = timestamped_user_message("first message").content.unwrap();
    assert_eq!(strip_user_timestamp(&stamped), "first message");
    // A message that merely starts with a bracket group that ISN'T a
    // timestamp is left untouched.
    assert_eq!(
        strip_user_timestamp("[TODO] refactor this"),
        "[TODO] refactor this"
    );
    // No bracket at all: unchanged.
    assert_eq!(strip_user_timestamp("plain message"), "plain message");
    // A bracketed but malformed timestamp: unchanged.
    assert_eq!(
        strip_user_timestamp("[2026-13-99] nope"),
        "[2026-13-99] nope"
    );
    // Existing sessions written by chrono use `YYYY-MM-DD HH:MM:SS ±HH:MM`
    // and must continue to strip cleanly across positive, negative, UTC,
    // and half-hour offsets.
    for legacy in [
        "[2026-07-16 14:30:05 +08:00] legacy east",
        "[2026-07-16 02:30:05 -04:00] legacy west",
        "[2026-07-16 06:30:05 +00:00] legacy utc",
        "[2026-07-16 12:00:05 +05:30] legacy india",
    ] {
        let expected = legacy.split_once("] ").unwrap().1;
        assert_eq!(strip_user_timestamp(legacy), expected, "{legacy}");
    }
    // Missing offset or trailing garbage inside brackets is not stripped.
    assert_eq!(
        strip_user_timestamp("[2026-07-16 14:30:05] no offset"),
        "[2026-07-16 14:30:05] no offset"
    );
    assert_eq!(
        strip_user_timestamp("[2026-07-16 14:30:05 +08:00 extra] bad"),
        "[2026-07-16 14:30:05 +08:00 extra] bad"
    );
}

// ---- flatten_tool_protocol ----

/// The compaction summarizer and the max-steps wrap-up round both send a
/// request with no `tools`, so the native Anthropic backend 400s if any
/// tool_use/tool_result block survives in the history. `flatten_tool_protocol`
/// must remove every trace of the protocol: no `Role::Tool` message, and no
/// assistant message with `tool_calls` set.
#[test]
fn flatten_tool_protocol_strips_every_tool_protocol_message() {
    let msgs = vec![
        ChatMessage::user("do the thing"),
        assistant_with_calls(&["a"]), // tool_calls only, no text
        ChatMessage::tool_result("a", "42"),
        ChatMessage::assistant("the answer is 42"), // plain text, untouched
    ];
    let flat = flatten_tool_protocol(&msgs);

    assert_eq!(flat.len(), msgs.len(), "message count is preserved");
    assert!(
        flat.iter().all(|m| m.role != Role::Tool),
        "no Role::Tool message may survive"
    );
    assert!(
        flat.iter().all(|m| m.tool_calls.is_none()),
        "no message may carry tool_calls"
    );

    // The tool-calls-only assistant turn becomes a text note naming the call.
    assert_eq!(flat[1].role, Role::Assistant);
    assert_eq!(flat[1].content.as_deref(), Some("[called tools: t]"));

    // The tool result becomes a plain user message carrying the same content.
    assert_eq!(flat[2].role, Role::User);
    assert_eq!(flat[2].content.as_deref(), Some("[tool result] 42"));
    assert_eq!(flat[2].tool_call_id, None, "no longer bound to a call id");

    // An ordinary text turn is passed through unchanged.
    assert_eq!(flat[3].content.as_deref(), Some("the answer is 42"));
}

/// The provider's reasoning state leaves with the tool protocol it belongs
/// to. An Anthropic thinking block and a Responses reasoning item are minted
/// alongside the call they preceded and replayed as opaque state claiming it
/// is still there; keeping one while stripping the call describes a turn
/// that never happened, and the Responses API rejects exactly that shape.
#[test]
fn flatten_tool_protocol_strips_the_provider_reasoning_state_too() {
    let mut calling = assistant_with_calls(&["t"]);
    calling.anthropic_thinking_blocks = vec![serde_json::json!({
        "type": "thinking", "thinking": "…", "signature": "sig"
    })];
    calling.responses_reasoning_items = vec![serde_json::json!({
        "type": "reasoning", "id": "rs_1", "encrypted_content": "ENC"
    })];
    // A plain text turn can carry them as well — same rule applies.
    let mut talking = ChatMessage::assistant("done");
    talking.responses_reasoning_items = vec![serde_json::json!({
        "type": "reasoning", "id": "rs_2", "encrypted_content": "ENC2"
    })];

    let flat = flatten_tool_protocol(&[
        ChatMessage::user("go"),
        calling,
        ChatMessage::tool_result("t", "42"),
        talking,
    ]);

    assert!(
        flat.iter().all(|m| m.anthropic_thinking_blocks.is_empty()),
        "no thinking block may survive the flattening"
    );
    assert!(
        flat.iter().all(|m| m.responses_reasoning_items.is_empty()),
        "no reasoning item may survive the flattening"
    );
    // The turns themselves still read correctly.
    assert_eq!(flat[1].content.as_deref(), Some("[called tools: t]"));
    assert_eq!(flat[3].content.as_deref(), Some("done"));
}

/// An assistant message that has *both* text and tool_calls keeps its text
/// verbatim — only the `tool_calls` field is dropped, no note is invented.
#[test]
fn flatten_tool_protocol_keeps_existing_text_over_the_call_note() {
    let mut with_text = assistant_with_calls(&["a"]);
    with_text.content = Some("let me check that".to_string());
    let flat = flatten_tool_protocol(std::slice::from_ref(&with_text));
    assert_eq!(flat[0].content.as_deref(), Some("let me check that"));
    assert!(flat[0].tool_calls.is_none());
}

/// Regression for the Esc-cancelled-tool-round case (`/compact` right after
/// a turn was cancelled mid tool-call): the last assistant message has
/// `tool_calls` with no matching `Role::Tool` result at all — a dangling
/// tool_use that a native Anthropic request would reject outright. Since
/// `flatten_tool_protocol` strips `tool_calls` unconditionally, it resolves
/// this case too, without needing `repair_dangling_tool_calls` to run first.
#[test]
fn flatten_tool_protocol_resolves_a_dangling_cancelled_tool_round() {
    let msgs = vec![
        ChatMessage::user("go"),
        assistant_with_calls(&["a", "b"]), // cancelled before any result landed
    ];
    let flat = flatten_tool_protocol(&msgs);

    assert!(
        flat.iter().all(|m| m.tool_calls.is_none()),
        "the dangling tool_calls must not survive flattening"
    );
    assert!(flat.iter().all(|m| m.role != Role::Tool));
    assert_eq!(flat.last().unwrap().role, Role::Assistant);
    assert!(
        flat.last().unwrap().content.is_some(),
        "the dangling turn becomes a plain text note instead of vanishing"
    );
}
