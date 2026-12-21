use super::super::*;
use crate::MessageRole;

/// A session first named after a compaction must not take its name from the
/// summary — the summary is user-role but is not the user speaking, and
/// neither is a nudge or a detached sub-agent report. Named from the first
/// real user turn only; falls back to `"untitled"` when there is none.
#[test]
fn session_name_skips_compaction_summary_and_other_synthetic_user_roles() {
    let summary = Message {
        role: MessageRole::User,
        content: Some("This conversation was compacted…".to_string()),
        reasoning_content: None,
        anthropic_thinking_blocks: vec![],
        responses_reasoning_items: vec![],
        attachments: vec![],
        origin: crate::MessageOrigin::Summary(crate::CompactionReason::ContextOverflow),
        tool_calls: None,
        tool_call_id: None,
        name: None,
    };
    let nudge = Message {
        origin: crate::MessageOrigin::Nudge,
        ..summary.clone()
    };
    assert_eq!(
        session_name_from(&[summary.clone(), Message::user("Deploy the fix")]),
        Some("Deploy the fix".to_string()),
        "the summary does not name the session; the first real user turn does"
    );
    assert_eq!(
        session_name_from(&[nudge, summary.clone(), Message::user("Ship it")]),
        Some("Ship it".to_string())
    );
    assert_eq!(
        session_name_from(&[summary]),
        None,
        "no real user turn → no derived name; the caller supplies the default"
    );
}

/// The default session name is the working directory's basename, so an
/// unnamed session reads "my-app" in the `/resume` picker instead of
/// "untitled" — "untitled" survives only for a cwd with no basename.
#[test]
fn default_session_name_is_the_cwd_basename() {
    assert_eq!(default_session_name("/home/me/Projects/my-app"), "my-app");
    assert_eq!(default_session_name("/home/me/My Project"), "My Project");
    assert_eq!(default_session_name("/"), "untitled");
    assert_eq!(default_session_name(""), "untitled");
}

/// The default name is capped like the message-derived one: a long directory
/// name must not push the `/resume` picker's other columns off a narrow
/// terminal.
#[test]
fn default_session_name_caps_a_long_directory_name() {
    let long = "x".repeat(SESSION_NAME_MAX_CHARS + 20);
    let name = default_session_name(&format!("/home/me/{long}"));
    assert_eq!(name.chars().count(), SESSION_NAME_MAX_CHARS);
    assert_eq!(name, "x".repeat(SESSION_NAME_MAX_CHARS));
}

// ── sanitize_name ─────────────────────────────────────────────────────────

#[test]
fn sanitize_name_lowercases_and_slugifies() {
    assert_eq!(sanitize_name("Hello World"), "hello-world");
    assert_eq!(sanitize_name("  UPPER  "), "upper");
    assert_eq!(sanitize_name("foo/bar.baz"), "foo-bar-baz");
}

#[test]
fn sanitize_name_fallback_on_empty() {
    assert_eq!(sanitize_name(""), "session");
    assert_eq!(sanitize_name("!!!"), "session");
}

#[test]
fn sanitize_name_caps_at_48_chars() {
    let long = "a".repeat(100);
    assert!(
        sanitize_name(&long).len() <= 48,
        "sanitized name must be ≤48 chars"
    );
}
