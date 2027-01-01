//! The transcript model itself lives in [`hrdr_transcript`]; this module
//! re-exports it under its `hrdr_agent` paths, folds an [`AgentEvent`] through
//! its reducer, and classifies tool calls for display.

use crate::{
    AgentEvent,
    StampedEvent,
};
pub use hrdr_transcript::Event;
pub(crate) use hrdr_transcript::finish_open_reasoning_at;
pub use hrdr_transcript::{
    DisplayEntry,
    ERROR_NOTICE_MARKER,
    Entry,
    EntryId,
    EntryKey,
    EntryKind,
    EventBody,
    TranscriptMutation,
    find_hits,
    settle_interrupted_entries,
    settle_restored_entries,
    settle_restored_entries_with_reason,
    time_from_system,
    time_from_unix,
    time_from_unix_ms,
    transcript_to_text,
};

/// Current wall-clock time in unix milliseconds.
pub(crate) fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

/// An event's own time when it carries a stamp, else the current wall clock.
pub(crate) fn event_at_ms(ev: &StampedEvent) -> i64 {
    ev.stamp().map_or_else(now_ms, |s| s.at_ms)
}

impl AgentEvent {
    /// This event as the transcript sees it, or `None` for an event that adds
    /// no row: usage and quota reports, history saves, TODO updates, a retry
    /// being waited out (a live status, not a line) and the end of a turn.
    pub fn as_transcript(&self) -> Option<EventBody> {
        Some(match self {
            AgentEvent::Reasoning(t) => EventBody::Reasoning(t.clone()),
            AgentEvent::Text(t) => EventBody::Text(t.clone()),
            AgentEvent::ToolStart { id, name, args } => EventBody::ToolStart {
                id: id.clone(),
                name: name.clone(),
                args: args.clone(),
            },
            AgentEvent::ToolOutput { id, chunk } => EventBody::ToolOutput {
                id: id.clone(),
                chunk: chunk.clone(),
            },
            AgentEvent::ToolEnd {
                id,
                name,
                result,
                ok,
            } => EventBody::ToolEnd {
                id: id.clone(),
                name: name.clone(),
                result: result.clone(),
                ok: *ok,
            },
            AgentEvent::Notice(t) => EventBody::Notice(t.clone()),
            AgentEvent::PeerDelivered { sender, text } => EventBody::PeerDelivered {
                sender: sender.clone(),
                text: text.clone(),
            },
            AgentEvent::PeerRelayed { from, to, text } => EventBody::PeerRelayed {
                from: from.clone(),
                to: to.clone(),
                text: text.clone(),
            },
            AgentEvent::Steered(t) => EventBody::Steered(t.clone()),
            AgentEvent::Usage { .. }
            | AgentEvent::Quota(_)
            | AgentEvent::History(_)
            | AgentEvent::TodoUpdated(_)
            | AgentEvent::Retry(_)
            | AgentEvent::TurnDone => return None,
        })
    }
}

/// Fold a stamped agent event into a transcript through the shared reducer
/// ([`hrdr_transcript::apply_event`]), using the event's own stamp — no clock
/// read and no sequence scan. An unstamped canonical event folds through
/// [`hrdr_transcript::apply_unstamped_event`], keeping `seq` and `first_at_ms`
/// unset while its wire `time` falls back to the current wall clock. A
/// bookkeeping event adds no row and still settles an open reasoning block, at
/// its own time when it carries one.
///
/// A retry additionally makes its boundary — the reply block and the thought the
/// stream broke off in both end there: it is the stream breaking off, so the
/// reply the next attempt streams is a block of its own rather than an append to
/// the partial one, and the thought it was thinking settles at the retry's own
/// time rather than running on through the wait.
pub fn apply_event(transcript: &mut Vec<Entry>, ev: &StampedEvent) -> TranscriptMutation {
    match (ev.event().as_transcript(), ev.stamp()) {
        (Some(body), Some(stamp)) => hrdr_transcript::apply_event(
            transcript,
            &Event {
                seq: stamp.seq,
                at_ms: stamp.at_ms,
                body,
            },
        ),
        (Some(body), None) => {
            hrdr_transcript::apply_unstamped_event(transcript, &body, jiff::Timestamp::now())
        }
        (None, _) => {
            if matches!(ev.event(), AgentEvent::Retry(_)) {
                hrdr_transcript::apply_retry_boundary(transcript, Some(event_at_ms(ev)))
            } else {
                TranscriptMutation::settle_open_reasoning(transcript, Some(event_at_ms(ev)))
            }
        }
    }
}

/// Close the still-streaming reasoning block at the tail of the transcript
/// against the current wall clock. Compatibility wrapper for callers that
/// settle an open thought outside the reducer.
pub fn finish_open_reasoning(transcript: &mut [Entry]) {
    let _ = finish_open_reasoning_at(transcript, Some(now_ms()));
}

/// Extract the `command` field from a JSON tool-args string, if any.
/// Returns `None` for non-shell tools or malformed args.
pub fn extract_shell_command(name: &str, args: &str) -> Option<String> {
    if name != "shell" {
        return None;
    }
    serde_json::from_str::<serde_json::Value>(args)
        .ok()
        .and_then(|v| v.get("command")?.as_str().map(String::from))
}

/// How a tool call's detail area should be painted. Frontends map each variant
/// onto their own renderer; the classification (which tool shows what) lives
/// here so every frontend agrees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolBody {
    /// Shell call: the command, rendered as its own `$ …` line above the output.
    Shell {
        command: String,
    },
    /// `write`: the file contents from the args, syntax-highlighted as `lang`
    /// (the path's extension, which syntect resolves as a token).
    Code {
        lang: String,
        content: String,
    },
    /// `edit`: the result is a unified diff — color it as one.
    Diff,
    /// `read`: the result's *tail* is the interesting part (the file content,
    /// not the preamble).
    Read,
    /// Any other call (`task`, `todo_create`, an MCP tool): its arguments as
    /// `key: value` rows below the tool's name, rather than raw JSON beside it.
    /// Values are single-line; the caller decides how far to truncate them.
    Details(Vec<(String, String)>),
    Text,
}

/// The headline (shown after the tool name) plus the detail body for one tool
/// call, derived from its name and raw JSON args.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolDisplay {
    /// Short summary shown on the header line: a path, a pattern, a shell
    /// description, or an args preview. Empty when there is nothing to show
    /// beside the tool name.
    pub headline: String,
    pub body: ToolBody,
}

/// Pull a string field out of a JSON tool-args object.
fn arg_str(v: &serde_json::Value, key: &str) -> Option<String> {
    v.get(key)?.as_str().map(String::from)
}

/// Tool-args path keys tried in order, led by `path`. Shared with ACP args
/// shaping; the hub PWA keeps its own list in sync.
pub(crate) const TOOL_PATH_ARG_KEYS: [&str; 7] = [
    "path",
    "file_path",
    "filepath",
    "file",
    "filename",
    "file_name",
    "path_to_file",
];

/// Classify a tool call for display: what goes on the header line, and how the
/// detail area is rendered. Falls back to a truncated args preview + plain text
/// for tools with no special treatment (including MCP tools).
pub fn tool_display(name: &str, args: &str, unix_style_paths: bool) -> ToolDisplay {
    let v: serde_json::Value = serde_json::from_str(args).unwrap_or_default();
    let path_keys: &[&str] = if matches!(name, "read" | "write" | "edit") {
        &TOOL_PATH_ARG_KEYS
    } else {
        &TOOL_PATH_ARG_KEYS[..1]
    };
    let path = path_keys
        .iter()
        .find_map(|key| arg_str(&v, key).filter(|value| !value.trim().is_empty()));
    let title = arg_str(&v, "title")
        .map(|title| crate::sanitize_display_label(&title))
        .filter(|title| !title.is_empty());
    let path_label = |fallback: &str| {
        hrdr_tools::display_path(
            std::path::Path::new(path.as_deref().unwrap_or(fallback)),
            unix_style_paths,
        )
    };
    let path_or_title = |fallback: &str| {
        if path.is_some() {
            path_label(fallback)
        } else {
            title.clone().unwrap_or_else(|| fallback.to_string())
        }
    };
    let plain = |headline: String| ToolDisplay {
        headline,
        body: ToolBody::Text,
    };
    match name {
        "shell" => ToolDisplay {
            headline: arg_str(&v, "description")
                .map(|description| crate::sanitize_display_label(&description))
                .unwrap_or_default(),
            body: ToolBody::Shell {
                command: arg_str(&v, "command").unwrap_or_default(),
            },
        },
        "write" => {
            let lang = std::path::Path::new(path.as_deref().unwrap_or("?"))
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_string();
            ToolDisplay {
                headline: path_or_title("?"),
                body: ToolBody::Code {
                    lang,
                    content: arg_str(&v, "content").unwrap_or_default(),
                },
            }
        }
        // `edit` and `replace` return the patch they applied — the diff IS the
        // point of the call, so both render in full whether collapsed or not.
        "edit" | "replace" => ToolDisplay {
            headline: path_or_title("?"),
            body: ToolBody::Diff,
        },
        "read" => ToolDisplay {
            headline: read_args_summary(&v, path_or_title("?")),
            body: ToolBody::Read,
        },
        "grep" | "find" => {
            let mut s = arg_str(&v, "pattern").unwrap_or_default();
            if s.trim().is_empty() {
                s = if path.is_none() {
                    title.clone().unwrap_or_default()
                } else {
                    String::new()
                };
            }
            if path.is_some() {
                if !s.is_empty() {
                    s.push_str("  ");
                }
                s.push_str(&format!("in {}", path_label(".")));
            }
            if let Some(g) = arg_str(&v, "glob") {
                if !s.is_empty() {
                    s.push_str("  ");
                }
                s.push_str(&format!("({g})"));
            }
            plain(s)
        }
        "ls" | "tree" => plain(path_label(".")),
        // The tool result already contains the whole normalized list.
        // Rendering the input too duplicates every item and can disagree with
        // normalization performed by the tool.
        "todo_list" | "todo_create" | "todo_update" => plain(String::new()),
        // Git: show the subcommand and its args inline, like `git status --short`,
        // rather than rendering each field as a separate details row. The first
        // element of `args` is the subcommand; the rest are its flags.
        "git" => {
            let parts: Vec<&str> = v
                .get("args")
                .and_then(|a| a.as_array())
                .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
                .unwrap_or_default();
            let sub = parts.first().copied().unwrap_or_default();
            let args_str = if parts.len() > 1 {
                format!(" {}", parts[1..].join(" "))
            } else {
                String::new()
            };
            plain(format!("{sub}{args_str}"))
        }
        // `task` and every MCP tool: their arguments, one per row.
        _ => ToolDisplay {
            headline: String::new(),
            body: ToolBody::Details(arg_details(&v)),
        },
    }
}

/// A JSON value as one display line: strings bare, everything else compact JSON.
/// Newlines and tabs collapse to spaces so a row stays a row.
fn detail_value(v: &serde_json::Value) -> String {
    let raw = match v {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let flat: String = raw
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .collect();
    flat.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A tool call's arguments as `(key, value)` rows, sorted by key — `serde_json`
/// deserializes an object into a `BTreeMap` unless `preserve_order` is on, so
/// the model's key order isn't available here. A non-object argument (rare, but
/// a tool may take a bare string or array) becomes a single unlabelled row.
fn arg_details(v: &serde_json::Value) -> Vec<(String, String)> {
    match v {
        serde_json::Value::Object(map) => map
            .iter()
            .map(|(k, val)| (k.clone(), detail_value(val)))
            .collect(),
        serde_json::Value::Null => Vec::new(),
        other => vec![(String::new(), detail_value(other))],
    }
}

/// Compact summary of `read` args: `path  (offset: N, limit: M)`.
fn read_args_summary(v: &serde_json::Value, mut s: String) -> String {
    let mut parts = Vec::new();
    if let Some(o) = v.get("offset").and_then(|o| o.as_u64()).filter(|&o| o > 1) {
        parts.push(format!("offset: {o}"));
    }
    if let Some(l) = v.get("limit").and_then(|l| l.as_u64()) {
        parts.push(format!("limit: {l}"));
    }
    if !parts.is_empty() {
        s.push_str(&format!("  ({})", parts.join(", ")));
    }
    s
}

/// How much of a tool call's argument and result text a rendered transcript keeps
/// per entry. Enough to see what a call did and what came back; not so much that
/// one `read` of a big file drowns the run around it.
pub const TRANSCRIPT_TOOL_BODY_MAX: usize = 600;

#[cfg(test)]
mod tool_display_tests {
    use super::*;

    #[test]
    fn builtin_path_headlines_follow_style_without_rewriting_payloads() {
        let path = r"docs\nested/backlog.rs";
        let pattern = r"a\b/c";
        for style in [true, false] {
            let expected = if cfg!(windows) {
                if style {
                    "docs/nested/backlog.rs"
                } else {
                    r"docs\nested\backlog.rs"
                }
            } else {
                path
            };
            let args = serde_json::json!({"path": path, "pattern": pattern,
                "glob": pattern, "content": pattern, "offset": 10, "limit": 5})
            .to_string();
            for name in [
                "write", "edit", "replace", "read", "grep", "find", "ls", "tree",
            ] {
                let d = tool_display(name, &args, style);
                let headline = match name {
                    "read" => format!("{expected}  (offset: 10, limit: 5)"),
                    "grep" | "find" => format!("{pattern}  in {expected}  ({pattern})"),
                    _ => expected.to_string(),
                };
                assert_eq!(d.headline, headline, "{name}, style={style}");
                if name == "write" {
                    assert_eq!(
                        d.body,
                        ToolBody::Code {
                            lang: "rs".into(),
                            content: pattern.into()
                        }
                    );
                }
            }
            for name in ["read", "write", "edit"] {
                for key in [
                    "file_path",
                    "filepath",
                    "file",
                    "filename",
                    "file_name",
                    "path_to_file",
                ] {
                    let args = serde_json::json!({key: path}).to_string();
                    assert_eq!(
                        tool_display(name, &args, style).headline,
                        expected,
                        "{name} {key}"
                    );
                }
            }
            let args = serde_json::json!({"path": path, "pattern": pattern}).to_string();
            assert_eq!(
                tool_display("mcp__files__read", &args, style).body,
                ToolBody::Details(vec![
                    ("path".into(), path.into()),
                    ("pattern".into(), pattern.into())
                ])
            );
            let args = serde_json::json!({"command": pattern}).to_string();
            assert_eq!(
                tool_display("shell", &args, style).body,
                ToolBody::Shell {
                    command: pattern.into()
                }
            );
        }
    }

    #[test]
    fn shell_puts_the_command_in_the_body_not_the_headline() {
        let d = tool_display("shell", r#"{"command":"ls -la"}"#, true);
        assert!(d.headline.is_empty());
        assert_eq!(
            d.body,
            ToolBody::Shell {
                command: "ls -la".into()
            }
        );
    }

    #[test]
    fn shell_description_is_the_headline_and_the_command_stays_in_the_body() {
        let d = tool_display(
            "shell",
            r#"{"command":"cargo test","description":"Run unit tests"}"#,
            true,
        );
        assert_eq!(d.headline, "Run unit tests");
        assert_eq!(
            d.body,
            ToolBody::Shell {
                command: "cargo test".into()
            }
        );
    }

    #[test]
    fn shell_description_is_sanitized_and_blank_or_missing_keeps_the_row_as_today() {
        let plain = tool_display("shell", r#"{"command":"ls"}"#, true);
        assert_eq!(plain.headline, "");
        for args in [
            r#"{"command":"ls","description":""}"#,
            r#"{"command":"ls","description":"   \t\n  "}"#,
        ] {
            assert_eq!(tool_display("shell", args, true), plain, "{args}");
        }
        let dirty = serde_json::json!({
            "command": "ls",
            "description": "a\u{1b}[2Jb\u{202e}\u{200b}\nsecond"
        })
        .to_string();
        assert_eq!(tool_display("shell", &dirty, true).headline, "a[2Jb");
        let long = serde_json::json!({
            "command": "ls",
            "description": "x".repeat(hrdr_tools::DISPLAY_LABEL_MAX_CHARS + 20)
        })
        .to_string();
        assert_eq!(
            tool_display("shell", &long, true).headline.chars().count(),
            hrdr_tools::DISPLAY_LABEL_MAX_CHARS
        );
    }

    #[test]
    fn write_shows_path_and_contents_with_the_extension_as_lang() {
        let d = tool_display(
            "write",
            r#"{"path":"src/a.rs","content":"fn main() {}"}"#,
            true,
        );
        assert_eq!(d.headline, "src/a.rs");
        assert_eq!(
            d.body,
            ToolBody::Code {
                lang: "rs".into(),
                content: "fn main() {}".into()
            }
        );
    }

    #[test]
    fn edit_shows_the_path_and_renders_a_diff() {
        let d = tool_display(
            "edit",
            r#"{"path":"x.rs","old_string":"a","new_string":"b"}"#,
            true,
        );
        assert_eq!(d.headline, "x.rs");
        assert_eq!(d.body, ToolBody::Diff);
    }

    #[test]
    fn read_summarizes_offset_and_limit() {
        let d = tool_display("read", r#"{"path":"x.rs","offset":10,"limit":5}"#, true);
        assert_eq!(d.headline, "x.rs  (offset: 10, limit: 5)");
        assert_eq!(d.body, ToolBody::Read);
        // offset 1 is the default — not worth the noise.
        let d = tool_display("read", r#"{"path":"x.rs","offset":1}"#, true);
        assert_eq!(d.headline, "x.rs");
    }

    #[test]
    fn grep_shows_pattern_scope_and_glob() {
        let d = tool_display(
            "grep",
            r#"{"pattern":"fn ","path":"src","glob":"*.rs"}"#,
            true,
        );
        assert_eq!(d.headline, "fn   in src  (*.rs)");
        assert_eq!(d.body, ToolBody::Text);
    }

    #[test]
    fn title_is_a_fallback_headline_without_a_path_or_pattern() {
        for name in ["read", "write", "edit", "replace"] {
            let d = tool_display(name, r#"{"title":"Update manifest"}"#, true);
            assert_eq!(d.headline, "Update manifest", "{name}");
        }
        let d = tool_display(
            "read",
            r#"{"title":"Read Cargo.toml","offset":10,"limit":5}"#,
            true,
        );
        assert_eq!(d.headline, "Read Cargo.toml  (offset: 10, limit: 5)");

        for name in ["grep", "find"] {
            let d = tool_display(name, r#"{"title":"Find handlers"}"#, true);
            assert_eq!(d.headline, "Find handlers", "{name}");
            let d = tool_display(name, r#"{"title":"Find handlers","glob":"*.rs"}"#, true);
            assert_eq!(d.headline, "Find handlers  (*.rs)", "{name}");
        }
        let d = tool_display(
            "grep",
            r#"{"pattern":"","path":"  ","title":"Find handlers"}"#,
            true,
        );
        assert_eq!(d.headline, "Find handlers");

        let dirty = serde_json::json!({ "title": "Read\u{1b}[2J\nsecond" }).to_string();
        assert_eq!(tool_display("read", &dirty, true).headline, "Read[2J");

        // Blank path values count as absent and do not mask file_path.
        for name in ["read", "write", "edit", "replace"] {
            let d = tool_display(name, r#"{"path":"","title":"Update manifest"}"#, true);
            assert_eq!(d.headline, "Update manifest", "{name}");
        }
        for name in ["read", "write", "edit"] {
            let d = tool_display(name, r#"{"path":"  ","file_path":"real.rs"}"#, true);
            assert_eq!(d.headline, "real.rs", "{name}");
        }

        // A path, pattern or path scope still wins over the title.
        assert_eq!(
            tool_display("read", r#"{"path":"x.rs","title":"Ignored"}"#, true).headline,
            "x.rs"
        );
        assert_eq!(
            tool_display("edit", r#"{"path":"x.rs","title":"Ignored"}"#, true).headline,
            "x.rs"
        );
        assert_eq!(
            tool_display(
                "grep",
                r#"{"pattern":"needle","path":"src","title":"Ignored"}"#,
                true
            )
            .headline,
            "needle  in src"
        );
    }

    #[test]
    fn whitespace_only_grep_pattern_does_not_leave_a_leading_separator() {
        assert_eq!(
            tool_display("grep", r#"{"pattern":"  ","path":"src"}"#, true).headline,
            "in src"
        );
        assert_eq!(
            tool_display("find", r#"{"pattern":"\t","glob":"*.rs"}"#, true).headline,
            "(*.rs)"
        );
        assert_eq!(
            tool_display(
                "grep",
                r#"{"pattern":"  ","path":"src","glob":"*.rs"}"#,
                true
            )
            .headline,
            "in src  (*.rs)"
        );
    }

    /// Every other tool — `agent`, MCP calls — shows its arguments as `key: value`
    /// rows below the name, never raw JSON beside it.
    #[test]
    fn other_tools_show_their_args_as_detail_rows() {
        let d = tool_display(
            "agent",
            r#"{"agent":"explorer","description":"Explore the crate","prompt":"You are\n  an agent"}"#,
            true,
        );
        assert_eq!(d.headline, "", "nothing beside the tool name");
        assert_eq!(
            d.body,
            // Sorted by key: serde_json's Map is a BTreeMap here.
            ToolBody::Details(vec![
                ("agent".into(), "explorer".into()),
                ("description".into(), "Explore the crate".into()),
                // Newlines and runs of spaces collapse: a row stays one row.
                ("prompt".into(), "You are an agent".into()),
            ])
        );

        // Non-string values render as compact JSON, not as Rust debug output.
        let d = tool_display("mcp__x__y", r#"{"a":1,"b":true,"c":[1,2],"d":null}"#, true);
        assert_eq!(
            d.body,
            ToolBody::Details(vec![
                ("a".into(), "1".into()),
                ("b".into(), "true".into()),
                ("c".into(), "[1,2]".into()),
                ("d".into(), "null".into()),
            ])
        );

        // No args at all: no rows, and nothing beside the name.
        let d = tool_display("mcp__x__y", "{}", true);
        assert_eq!(d.body, ToolBody::Details(vec![]));

        // A bare (non-object) argument becomes one unlabelled row.
        let d = tool_display("mcp__x__y", r#""just a string""#, true);
        assert_eq!(
            d.body,
            ToolBody::Details(vec![(String::new(), "just a string".into())])
        );

        // Malformed args must not panic: they parse as null, so no rows.
        assert_eq!(
            tool_display("mcp__x__y", "not json", true).body,
            ToolBody::Details(vec![])
        );
        assert_eq!(tool_display("write", "not json", true).headline, "?");
    }

    /// The todo tools render only the whole list from the result.
    #[test]
    fn todo_tools_do_not_duplicate_their_input_items() {
        for (name, args) in [
            ("todo_create", r#"{"items":[{"content":"first"}]}"#),
            (
                "todo_update",
                r#"{"updates":[{"id":1,"status":"in_progress"}]}"#,
            ),
            ("todo_list", "{}"),
        ] {
            let d = tool_display(name, args, true);
            assert_eq!(d.headline, "", "{name}");
            assert_eq!(d.body, ToolBody::Text, "{name}");
        }
    }

    #[test]
    fn git_shows_subcommand_and_args_inline() {
        let d = tool_display("git", r#"{"args":["status","--short","--branch"]}"#, true);
        assert_eq!(d.headline, "status --short --branch");
        assert_eq!(d.body, ToolBody::Text);
    }

    #[test]
    fn git_without_args_shows_only_subcommand() {
        let d = tool_display("git", r#"{"args":["log"]}"#, true);
        assert_eq!(d.headline, "log");
        assert_eq!(d.body, ToolBody::Text);
    }

    #[test]
    fn git_with_empty_args_array_shows_only_subcommand() {
        let d = tool_display("git", r#"{"args":["status"]}"#, true);
        assert_eq!(d.headline, "status");
        assert_eq!(d.body, ToolBody::Text);
    }

    #[test]
    fn git_malformed_args_falls_back_to_empty_headline() {
        let d = tool_display("git", "not json", true);
        assert_eq!(d.headline, "");
        assert_eq!(d.body, ToolBody::Text);
    }

    #[test]
    fn git_no_args_falls_back_to_empty_headline() {
        let d = tool_display("git", "{}", true);
        assert_eq!(d.headline, "");
        assert_eq!(d.body, ToolBody::Text);
    }
}

#[cfg(test)]
mod apply_event_tests {
    use super::*;
    use crate::StampSource;

    #[test]
    fn invisible_events_settle_open_reasoning() {
        let events = [
            AgentEvent::Usage {
                prompt_tokens: 0,
                completion_tokens: 0,
                decode_ms: 0,
                cached_prompt_tokens: None,
                cache_creation_tokens: None,
                reasoning_tokens: None,
                cost_usd: None,
                session_cost_usd: None,
                cost_partial: false,
                rate_limits: None,
                quota: None,
            },
            AgentEvent::Quota(None),
            AgentEvent::History(std::sync::Arc::new(Vec::new())),
            AgentEvent::TurnDone,
            AgentEvent::TodoUpdated(Vec::new()),
        ];

        for event in &events {
            let mut transcript = Vec::new();
            let source = StampSource::new();
            apply_event(
                &mut transcript,
                &source.stamp(AgentEvent::Reasoning("thought".into())),
            );
            assert_eq!(
                apply_event(&mut transcript, &StampedEvent::from(event)).earliest_dirty,
                Some(0),
                "{event:?} must invalidate the reasoning row it settles"
            );
            assert!(
                matches!(
                    transcript[0].kind,
                    EntryKind::Reasoning {
                        took_ms: Some(_),
                        ..
                    }
                ),
                "{event:?} must settle open reasoning"
            );
        }
    }

    /// An event that adds no row, with no thought open to settle, changes
    /// nothing.
    #[test]
    fn a_row_less_event_with_nothing_open_changes_nothing() {
        let mut transcript = vec![Entry::user("steer")];
        assert_eq!(
            apply_event(&mut transcript, &StampedEvent::from(AgentEvent::TurnDone)).earliest_dirty,
            None
        );
    }
}
