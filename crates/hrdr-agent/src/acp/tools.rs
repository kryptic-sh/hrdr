//! Canonical ACP tool categories, tool-args shaping for the transcript and PWA,
//! and ACP `Plan` reconciliation against hrdr's todo list.

use serde_json::Value;

use super::session::format_acp_locations;

/// Map an ACP tool `kind` to hrdr's canonical tool category, used as the
/// `ToolStart`/`ToolEnd` name. Absent, blank or `other` kinds become `tool`;
/// unknown kinds pass through trimmed and ASCII-lowercased, never the prose
/// title.
pub(crate) fn canonical_tool_kind(kind: Option<&str>) -> String {
    let Some(kind) = kind.map(str::trim).filter(|s| !s.is_empty()) else {
        return "tool".to_string();
    };
    let normalized = kind.to_ascii_lowercase();
    match normalized.as_str() {
        "read" => "read".to_string(),
        "edit" | "delete" | "move" => "edit".to_string(),
        "search" => "grep".to_string(),
        "execute" => "shell".to_string(),
        "fetch" => "fetch".to_string(),
        "think" => "think".to_string(),
        "switch_mode" => "switch_mode".to_string(),
        "other" => "tool".to_string(),
        _ => normalized,
    }
}

fn non_blank_str(value: &Value) -> Option<&str> {
    value.as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn field_is_unset(map: &serde_json::Map<String, Value>, key: &str) -> bool {
    match map.get(key) {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.trim().is_empty(),
        Some(_) => false,
    }
}

fn input_map(value: &Value) -> serde_json::Map<String, Value> {
    let mut map = serde_json::Map::new();
    map.insert("input".to_string(), value.clone());
    map
}

fn fallback_raw_input_map(raw_input: Option<&Value>) -> serde_json::Map<String, Value> {
    match raw_input {
        Some(Value::Object(map)) => map.clone(),
        Some(value) if !value.is_null() => input_map(value),
        _ => serde_json::Map::new(),
    }
}

fn insert_title_and_locations(
    map: &mut serde_json::Map<String, Value>,
    title: Option<&str>,
    formatted_locations: &str,
) {
    if field_is_unset(map, "title")
        && let Some(title) = title
    {
        map.insert("title".to_string(), Value::String(title.to_string()));
    }
    if field_is_unset(map, "locations") && !formatted_locations.is_empty() {
        map.insert(
            "locations".to_string(),
            Value::String(formatted_locations.to_string()),
        );
    }
}

/// Build the JSON args string for an ACP tool call in the shape
/// [`crate::transcript::tool_display`] and the hub PWA render cleanly.
///
/// The canonical category decides which fields are lifted out of `rawInput`,
/// while `title` stays a display label (stored as `title`, or `description`
/// for `shell`) and `locations` remains a fallback path or detail row.
pub(crate) fn format_acp_tool_args(
    name: &str,
    title: Option<&str>,
    raw_input: Option<&Value>,
    locations: &[Value],
) -> String {
    let title = title.map(str::trim).filter(|s| !s.is_empty());
    let formatted_locations = format_acp_locations(locations);
    let map = match name {
        "shell" => {
            let mut map = match raw_input {
                Some(Value::Object(map)) => map.clone(),
                Some(Value::String(command)) => {
                    let mut map = serde_json::Map::new();
                    map.insert("command".to_string(), Value::String(command.clone()));
                    map
                }
                Some(value) if !value.is_null() => input_map(value),
                _ => serde_json::Map::new(),
            };
            if field_is_unset(&map, "description")
                && let Some(title) = title
            {
                map.insert("description".to_string(), Value::String(title.to_string()));
            }
            map
        }
        "read" | "edit" => {
            let mut map = match raw_input {
                Some(Value::Object(map)) => map.clone(),
                Some(Value::String(path)) if !path.trim().is_empty() => {
                    let mut map = serde_json::Map::new();
                    map.insert("path".to_string(), Value::String(path.clone()));
                    map
                }
                Some(value) if !value.is_null() => input_map(value),
                _ => serde_json::Map::new(),
            };
            let has_path = crate::transcript::TOOL_PATH_ARG_KEYS.iter().any(|key| {
                map.get(*key)
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty())
            });
            if !has_path
                && let Some(path) = locations
                    .iter()
                    .find_map(|loc| loc.get("path").and_then(non_blank_str))
            {
                map.insert("path".to_string(), Value::String(path.to_string()));
            }
            insert_title_and_locations(&mut map, title, &formatted_locations);
            map
        }
        "grep" => {
            let mut map = fallback_raw_input_map(raw_input);
            insert_title_and_locations(&mut map, title, &formatted_locations);
            let has_pattern = map
                .get("pattern")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            if has_pattern
                && field_is_unset(&map, "path")
                && let Some(path) = locations
                    .iter()
                    .find_map(|loc| loc.get("path").and_then(non_blank_str))
            {
                map.insert("path".to_string(), Value::String(path.to_string()));
            }
            map
        }
        _ => {
            let mut map = fallback_raw_input_map(raw_input);
            insert_title_and_locations(&mut map, title, &formatted_locations);
            map
        }
    };
    if map.is_empty() {
        formatted_locations
    } else {
        Value::Object(map).to_string()
    }
}

/// Convert ACP `SessionUpdate::Plan` entries into `hrdr` [`hrdr_tools::TodoItem`]s,
/// reconciling each entry against the existing list by trimmed content.
///
/// ACP `Plan` is a full snapshot by protocol, so unmatched existing todos drop.
/// The agent's reported statuses are mirrored verbatim, including several
/// `in_progress` entries in one snapshot. Matched entries keep their existing
/// `id` and `evidence`, and keep `waits_on` only while the entry stays open
/// (`pending` or `in_progress`) and not waiting on itself; entries with no
/// match mint a fresh id from the session counter. Duplicate-content entries
/// consume distinct existing todos in order.
pub(crate) fn acp_plan_entries_to_todos(
    entries: &[Value],
    existing: &[hrdr_tools::TodoItem],
    ids: &hrdr_tools::SessionIds,
) -> Vec<hrdr_tools::TodoItem> {
    let mut consumed = vec![false; existing.len()];
    let mut todos = Vec::new();
    for entry in entries {
        let Some(content) = entry
            .get("content")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let status = match entry.get("status").and_then(Value::as_str) {
            Some("in_progress") => "in_progress",
            Some("completed") => "completed",
            Some("cancelled") => "cancelled",
            _ => "pending",
        };
        let matched = existing
            .iter()
            .zip(consumed.iter_mut())
            .find_map(|(todo, consumed)| {
                (!*consumed && todo.content.trim() == content).then(|| {
                    *consumed = true;
                    todo
                })
            });
        todos.push(match matched {
            Some(todo) => {
                let open = matches!(status, "pending" | "in_progress");
                hrdr_tools::TodoItem {
                    content: content.to_string(),
                    id: todo.id,
                    status: status.to_string(),
                    evidence: todo.evidence.clone(),
                    waits_on: if open && todo.waits_on != Some(todo.id) {
                        todo.waits_on
                    } else {
                        None
                    },
                }
            }
            None => hrdr_tools::TodoItem {
                content: content.to_string(),
                id: ids.next(),
                status: status.to_string(),
                evidence: None,
                waits_on: None,
            },
        });
    }
    todos
}

#[cfg(test)]
mod tests {
    use super::*;
    use hrdr_tools::{
        SessionIds,
        TodoItem,
    };
    use serde_json::json;

    #[test]
    fn canonical_tool_kind_maps_acp_kinds_to_hrdr_categories() {
        for (kind, expected) in [
            (Some("read"), "read"),
            (Some("edit"), "edit"),
            (Some("delete"), "edit"),
            (Some("move"), "edit"),
            (Some("search"), "grep"),
            (Some("execute"), "shell"),
            (Some("fetch"), "fetch"),
            (Some("think"), "think"),
            (Some("switch_mode"), "switch_mode"),
            (Some("other"), "tool"),
            (Some("  READ "), "read"),
            (Some("Execute"), "shell"),
            (Some("Custom_Kind"), "custom_kind"),
            (Some("   "), "tool"),
            (None, "tool"),
        ] {
            assert_eq!(canonical_tool_kind(kind), expected, "{kind:?}");
        }
    }

    #[test]
    fn format_acp_tool_args_lifts_shell_title_into_description() {
        let args = format_acp_tool_args(
            "shell",
            Some("  Run unit tests  "),
            Some(&json!({ "command": "cargo test" })),
            &[],
        );
        let v: Value = serde_json::from_str(&args).expect("json args");
        assert_eq!(v["command"], "cargo test");
        assert_eq!(v["description"], "Run unit tests");

        let existing = format_acp_tool_args(
            "shell",
            Some("Run unit tests"),
            Some(&json!({ "command": "cargo test", "description": "Existing" })),
            &[],
        );
        let v: Value = serde_json::from_str(&existing).expect("json args");
        assert_eq!(v["description"], "Existing");

        let bare = format_acp_tool_args("shell", None, Some(&json!("ls -la")), &[]);
        let v: Value = serde_json::from_str(&bare).expect("json args");
        assert_eq!(v["command"], "ls -la");
    }

    #[test]
    fn format_acp_tool_args_populates_read_and_edit_paths_from_locations() {
        let locations = vec![json!({ "path": "src/app.rs", "line": 7 })];
        for name in ["read", "edit"] {
            let args = format_acp_tool_args(
                name,
                Some("  Edit file  "),
                Some(&json!({ "command": "ignored" })),
                &locations,
            );
            let v: Value = serde_json::from_str(&args).expect("json args");
            assert_eq!(v["path"], "src/app.rs", "{name}");
            assert_eq!(v["title"], "Edit file", "{name}");
            assert_eq!(v["command"], "ignored", "{name}");

            let bare = format_acp_tool_args(name, None, Some(&json!("src/lib.rs")), &[]);
            let v: Value = serde_json::from_str(&bare).expect("json args");
            assert_eq!(v["path"], "src/lib.rs", "{name}");
        }
    }

    #[test]
    fn format_acp_tool_args_keeps_existing_path_and_falls_back_when_empty() {
        let args = format_acp_tool_args(
            "read",
            Some("Read manifest"),
            Some(&json!({ "file_path": "Cargo.toml" })),
            &[json!({ "path": "ignored.rs" })],
        );
        let v: Value = serde_json::from_str(&args).expect("json args");
        assert_eq!(v["file_path"], "Cargo.toml");
        assert!(v.get("path").is_none());
        assert_eq!(v["title"], "Read manifest");

        let title_only = format_acp_tool_args("read", Some("Read it"), None, &[]);
        let v: Value = serde_json::from_str(&title_only).expect("json args");
        assert_eq!(v["title"], "Read it");

        assert_eq!(format_acp_tool_args("read", None, None, &[]), "");
        let location_only =
            format_acp_tool_args("read", None, None, &[json!({ "path": "a.rs", "line": 3 })]);
        let v: Value = serde_json::from_str(&location_only).expect("json args");
        assert_eq!(v["path"], "a.rs");
        assert_eq!(
            format_acp_tool_args("shell", None, None, &[json!({ "path": "a.rs", "line": 3 })]),
            "a.rs:3"
        );
    }

    #[test]
    fn format_acp_tool_args_preserves_non_object_raw_input() {
        for (name, raw) in [
            ("shell", json!(["a", "b"])),
            ("shell", json!(7)),
            ("read", json!(["a", "b"])),
            ("read", json!(7)),
            ("edit", json!(["a", "b"])),
            ("edit", json!(7)),
        ] {
            let args = format_acp_tool_args(name, None, Some(&raw), &[]);
            let v: Value = serde_json::from_str(&args).expect("json args");
            assert_eq!(v["input"], raw, "{name}");
        }
        for name in ["shell", "read", "edit"] {
            assert_eq!(
                format_acp_tool_args(name, None, Some(&json!(null)), &[]),
                ""
            );
        }
    }

    #[test]
    fn format_acp_tool_args_records_all_read_edit_locations() {
        let locations = vec![
            json!({ "path": "src/a.rs", "line": 1 }),
            json!({ "path": "src/b.rs", "line": 2 }),
        ];
        for name in ["read", "edit"] {
            let args = format_acp_tool_args(name, None, None, &locations);
            let v: Value = serde_json::from_str(&args).expect("json args");
            assert_eq!(v["path"], "src/a.rs", "{name}");
            assert_eq!(v["locations"], "src/a.rs:1, src/b.rs:2", "{name}");
        }
    }

    #[test]
    fn format_acp_tool_args_enriches_grep_with_locations_path_when_pattern_exists() {
        let locations = vec![json!({ "path": "src/lib.rs", "line": 4 })];
        let args = format_acp_tool_args(
            "grep",
            Some("Search code"),
            Some(&json!({ "pattern": "needle" })),
            &locations,
        );
        let v: Value = serde_json::from_str(&args).expect("json args");
        assert_eq!(v["pattern"], "needle");
        assert_eq!(v["path"], "src/lib.rs");
        assert_eq!(v["title"], "Search code");
        assert_eq!(v["locations"], "src/lib.rs:4");

        let blank_path = format_acp_tool_args(
            "grep",
            None,
            Some(&json!({ "pattern": "needle", "path": "   " })),
            &locations,
        );
        let v: Value = serde_json::from_str(&blank_path).expect("json args");
        assert_eq!(v["path"], "src/lib.rs");

        let query_only = format_acp_tool_args(
            "grep",
            Some("Search code"),
            Some(&json!({ "query": "needle" })),
            &locations,
        );
        let v: Value = serde_json::from_str(&query_only).expect("json args");
        assert_eq!(v["query"], "needle");
        assert!(v.get("path").is_none());
        assert_eq!(v["title"], "Search code");
        assert_eq!(v["locations"], "src/lib.rs:4");
    }

    #[test]
    fn format_acp_tool_args_feeds_tool_display_clean_headlines() {
        use crate::transcript::{
            ToolBody,
            tool_display,
        };

        let shell_args = format_acp_tool_args(
            "shell",
            Some("Run unit tests"),
            Some(&json!({ "command": "cargo test" })),
            &[],
        );
        let shell = tool_display("shell", &shell_args, true);
        assert_eq!(shell.headline, "Run unit tests");
        assert_eq!(
            shell.body,
            ToolBody::Shell {
                command: "cargo test".into()
            }
        );

        let locations = vec![json!({ "path": "src/app.rs", "line": 7 })];
        let read_args = format_acp_tool_args(
            "read",
            Some("Read app"),
            Some(&json!({ "offset": 10, "limit": 5 })),
            &locations,
        );
        let read = tool_display("read", &read_args, true);
        assert_eq!(read.headline, "src/app.rs  (offset: 10, limit: 5)");
        assert_eq!(read.body, ToolBody::Read);

        let edit_args = format_acp_tool_args("edit", Some("Edit app"), None, &locations);
        let edit = tool_display("edit", &edit_args, true);
        assert_eq!(edit.headline, "src/app.rs");
        assert_eq!(edit.body, ToolBody::Diff);

        let fallback_args = format_acp_tool_args(
            "tool",
            Some("Custom action"),
            Some(&json!({ "url": "https://example.com" })),
            &locations,
        );
        let fallback = tool_display("tool", &fallback_args, true);
        assert_eq!(fallback.headline, "");
        assert_eq!(
            fallback.body,
            ToolBody::Details(vec![
                ("locations".into(), "src/app.rs:7".into()),
                ("title".into(), "Custom action".into()),
                ("url".into(), "https://example.com".into()),
            ])
        );

        let grep_args = format_acp_tool_args(
            "grep",
            Some("Find handlers"),
            Some(&json!({ "pattern": "fn " })),
            &locations,
        );
        let grep = tool_display("grep", &grep_args, true);
        assert_eq!(grep.headline, "fn   in src/app.rs");
        assert_eq!(grep.body, ToolBody::Text);
    }

    #[test]
    fn format_acp_tool_args_preserves_raw_input_with_title_and_locations() {
        let locations = vec![json!({ "path": "src/app.rs", "line": 7 })];
        let args = format_acp_tool_args(
            "grep",
            Some("Find handlers"),
            Some(&json!({ "pattern": "fn " })),
            &locations,
        );
        let v: Value = serde_json::from_str(&args).expect("json args");
        assert_eq!(v["pattern"], "fn ");
        assert_eq!(v["title"], "Find handlers");
        assert_eq!(v["locations"], "src/app.rs:7");

        let bare =
            format_acp_tool_args("tool", Some("Custom"), Some(&json!(["a", "b"])), &locations);
        let v: Value = serde_json::from_str(&bare).expect("json args");
        assert_eq!(v["input"], json!(["a", "b"]));
        assert_eq!(v["title"], "Custom");
        assert_eq!(v["locations"], "src/app.rs:7");

        let existing = format_acp_tool_args(
            "fetch",
            Some("Ignored title"),
            Some(&json!({
                "url": "https://example.com",
                "title": "Keep",
                "locations": "keep.rs"
            })),
            &locations,
        );
        let v: Value = serde_json::from_str(&existing).expect("json args");
        assert_eq!(v["title"], "Keep");
        assert_eq!(v["locations"], "keep.rs");

        let locations_only = format_acp_tool_args("tool", None, None, &locations);
        let v: Value = serde_json::from_str(&locations_only).expect("json args");
        assert_eq!(v["locations"], "src/app.rs:7");
        assert_eq!(
            format_acp_tool_args("shell", None, None, &locations),
            "src/app.rs:7"
        );
    }

    fn todo(id: u64, content: &str, status: &str) -> TodoItem {
        TodoItem {
            content: content.to_string(),
            id,
            status: status.to_string(),
            evidence: None,
            waits_on: None,
        }
    }

    #[test]
    fn acp_plan_entries_convert_to_todo_items_with_fresh_ids() {
        let entries = vec![
            json!({ "content": "Inspect code", "status": "completed" }),
            json!({ "content": "Edit handler", "status": "in_progress" }),
            json!({ "content": "Run checks", "status": "pending" }),
            json!({ "content": "   ", "status": "pending" }),
        ];
        let ids = SessionIds::new();
        let todos = acp_plan_entries_to_todos(&entries, &[], &ids);
        assert_eq!(todos.len(), 3);
        assert_eq!(todos[0].id, 1);
        assert_eq!(todos[0].content, "Inspect code");
        assert_eq!(todos[0].status, "completed");
        assert_eq!(todos[1].id, 2);
        assert_eq!(todos[1].status, "in_progress");
        assert_eq!(todos[2].id, 3);
        assert_eq!(todos[2].status, "pending");
        assert_eq!(ids.last(), 3);
    }

    #[test]
    fn acp_plan_entries_preserve_ids_and_evidence_by_content() {
        let existing = vec![
            TodoItem {
                content: "Inspect code".to_string(),
                id: 7,
                status: "pending".to_string(),
                evidence: Some("ran the suite".to_string()),
                waits_on: Some(11),
            },
            todo(8, "Drop me", "pending"),
        ];
        let entries = vec![
            json!({ "content": "  Inspect code ", "status": "completed" }),
            json!({ "content": "New step", "status": "in_progress" }),
        ];
        let ids = SessionIds::new();
        ids.seed_above(10);
        let todos = acp_plan_entries_to_todos(&entries, &existing, &ids);
        assert_eq!(todos.len(), 2);
        assert_eq!(todos[0].id, 7);
        assert_eq!(todos[0].content, "Inspect code");
        assert_eq!(todos[0].status, "completed");
        assert_eq!(todos[0].evidence.as_deref(), Some("ran the suite"));
        assert_eq!(todos[0].waits_on, None);
        assert_eq!(todos[1].id, 11);
        assert_eq!(todos[1].content, "New step");
        assert_eq!(todos[1].status, "in_progress");
        assert_eq!(todos[1].evidence, None);
        assert_eq!(todos[1].waits_on, None);
        assert_eq!(ids.last(), 11);
    }

    #[test]
    fn acp_plan_entries_keep_waits_on_only_while_open_and_not_self_waiting() {
        let waiting = |id: u64, content: &str, waits_on: Option<u64>| TodoItem {
            content: content.to_string(),
            id,
            status: "pending".to_string(),
            evidence: None,
            waits_on,
        };
        for (new_status, expected) in [
            ("pending", Some(20)),
            ("in_progress", Some(20)),
            ("completed", None),
            ("cancelled", None),
        ] {
            let existing = vec![waiting(7, "Step", Some(20))];
            let entries = vec![json!({ "content": "Step", "status": new_status })];
            let ids = SessionIds::new();
            let todos = acp_plan_entries_to_todos(&entries, &existing, &ids);
            assert_eq!(todos[0].waits_on, expected, "{new_status}");
        }

        let existing = vec![waiting(7, "Step", Some(7))];
        let entries = vec![json!({ "content": "Step", "status": "pending" })];
        let ids = SessionIds::new();
        let todos = acp_plan_entries_to_todos(&entries, &existing, &ids);
        assert_eq!(todos[0].waits_on, None, "a self-wait is cleared");
    }

    #[test]
    fn acp_plan_entries_keep_multiple_in_progress_entries_as_reported() {
        let existing = vec![todo(4, "First", "pending")];
        let entries = vec![
            json!({ "content": "First", "status": "in_progress" }),
            json!({ "content": "Second", "status": "in_progress" }),
        ];
        let ids = SessionIds::new();
        ids.seed_above(9);
        let todos = acp_plan_entries_to_todos(&entries, &existing, &ids);
        assert_eq!(todos.len(), 2);
        assert_eq!(todos[0].id, 4);
        assert_eq!(todos[0].status, "in_progress");
        assert_eq!(todos[1].id, 10);
        assert_eq!(todos[1].status, "in_progress");
        assert_eq!(
            todos.iter().filter(|t| t.status == "in_progress").count(),
            2
        );
    }

    #[test]
    fn acp_plan_entries_give_duplicate_content_distinct_ids() {
        let existing = vec![todo(3, "Same", "pending"), todo(5, "Same", "pending")];
        let ids = SessionIds::new();
        ids.seed_above(20);
        let entries = vec![
            json!({ "content": "Same", "status": "in_progress" }),
            json!({ "content": "Same", "status": "completed" }),
            json!({ "content": "Same", "status": "pending" }),
        ];
        let todos = acp_plan_entries_to_todos(&entries, &existing, &ids);
        assert_eq!(
            todos.iter().map(|t| t.id).collect::<Vec<_>>(),
            vec![3, 5, 21]
        );
    }

    #[test]
    fn repeated_acp_plans_keep_stable_ids() {
        let ids = SessionIds::new();
        let first_entries = vec![
            json!({ "content": "Read file", "status": "completed" }),
            json!({ "content": "Apply patch", "status": "in_progress" }),
            json!({ "content": "Verify", "status": "pending" }),
        ];
        let first = acp_plan_entries_to_todos(&first_entries, &[], &ids);
        assert_eq!(
            first.iter().map(|t| t.id).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );

        let second_entries = vec![
            json!({ "content": "Apply patch", "status": "completed" }),
            json!({ "content": "Verify", "status": "in_progress" }),
            json!({ "content": "Ship", "status": "pending" }),
        ];
        let second = acp_plan_entries_to_todos(&second_entries, &first, &ids);
        assert_eq!(
            second.iter().map(|t| t.id).collect::<Vec<_>>(),
            vec![2, 3, 4]
        );
        assert_eq!(second[0].status, "completed");
        assert_eq!(second[1].status, "in_progress");
        assert_eq!(ids.last(), 4);
    }
}
