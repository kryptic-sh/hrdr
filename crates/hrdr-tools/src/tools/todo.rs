use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use serde_json::{Value, json};

use crate::{TodoItem, Tool, ToolContext};

// ---- todo ----

pub struct TodoTool;

#[async_trait]
impl Tool for TodoTool {
    fn name(&self) -> &'static str {
        "todo"
    }
    fn description(&self) -> &'static str {
        "Replace the task list for the current work. Use it to plan and track multi-step \
         coding tasks: mark exactly one item `in_progress`, the rest \
         `pending`/`completed`/`cancelled`."
    }
    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "todos": {
                    "type": "array",
                    "description": "The full task list, replacing whatever was there before.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "content": {"type": "string", "description": "The task, in a few words."},
                            "status": {"type": "string", "enum": ["pending", "in_progress", "completed", "cancelled"], "description": "pending: not started. in_progress: exactly one item at a time. completed: done. cancelled: abandoned."},
                            "evidence": {"type": "string", "description": "How you verified this item: the command you ran and what it reported (e.g. `cargo test -p x: 12 passed`). REQUIRED to move an item to `completed` — the call is rejected without it. Omit for every other status."},
                            "waits_on": {"type": "integer", "description": "The id of a running background `shell` command or `agent` sub-agent this item cannot progress without. While that task runs, ending your turn does not count the item as left unfinished; when it reports, reassess the item. Only for pending or in_progress items."},
                            "waits_on_todo": {"type": "integer", "description": "The id of another TODO item this one cannot progress without — `#N` from the list. While that item is pending or in_progress, ending your turn does not count this one as left unfinished. Only for pending or in_progress items; no self-links and no cycles."}
                        },
                        "required": ["content", "status"]
                    }
                }
            },
            "required": ["todos"]
        })
    }
    /// `read_only` here means what it means everywhere else in the registry:
    /// *does not mutate the working tree*. `todo` replaces a `Vec<TodoItem>`
    /// behind a mutex in the agent's own [`ToolContext`] — no file, no process,
    /// nothing outside this agent's memory. Classifying it as mutating cost a
    /// read-only agent the tool while the unconditional prompt kept telling it to
    /// plan with `todo`, which is the one combination that cannot be right.
    fn read_only(&self) -> bool {
        true
    }
    /// …but opt back out of concurrency, which `read_only` would otherwise
    /// imply. Each call *replaces* the whole list, so two of them in one batch
    /// are order-sensitive: run concurrently, whichever mutex acquisition landed
    /// last would decide the surviving list. Sequential keeps "the last call the
    /// model made is the list it gets", which is what the turn-end TODO checks
    /// then read back.
    fn concurrent(&self) -> bool {
        false
    }
    async fn execute(&self, args: serde_json::Value, ctx: &ToolContext) -> Result<String> {
        let mut items = parse_todos(args).context("invalid todo args")?;
        // Reject *before* the list is replaced, so a refused call leaves the
        // previous list exactly as it was and the retry is a straight re-send.
        {
            let prior = ctx
                .todos
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(err) = unevidenced_completions(&prior, &items) {
                bail!(err);
            }
            if let Some(err) = invalid_watch_links(ctx, &items) {
                bail!(err);
            }
            // Ids must be settled before a link is validated: the model rarely
            // echoes them, so `assign_ids` re-derives them from the prior list,
            // and a link may legitimately name an id that only appears there.
            if let Some(err) = assign_ids(&prior, &mut items) {
                bail!(err);
            }
            if let Some(err) = invalid_todo_ids(&items) {
                bail!(err);
            }
            if let Some(err) = invalid_todo_links(&items) {
                bail!(err);
            }
        }
        let rendered = render_todos(&items);
        // A poisoned lock must not silently report success with a stale list.
        *ctx.todos
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = items;
        Ok(rendered)
    }
}

/// Forgivingly extract the todo list from `todo` arguments. The schema is
/// the standard `{"todos": [{content, status}, …]}`, but smaller models often
/// echo the JSON-Schema shape into the value or drop/rename the wrapper, so we
/// also accept `{"todos": {"items": […]}}` (the schema-echo mistake), a bare
/// `{"items": […]}` / `{"tasks": […]}`, and a top-level array.
pub(crate) fn parse_todos(args: serde_json::Value) -> Result<Vec<TodoItem>> {
    let arr = match args {
        Value::Array(a) => a,
        Value::Object(mut m) => {
            let v = m
                .remove("todos")
                .or_else(|| m.remove("items"))
                .or_else(|| m.remove("tasks"))
                .ok_or_else(|| anyhow!("expected a `todos` array of {{content, status}} items"))?;
            match v {
                Value::Array(a) => a,
                // `{"todos": {"items": […]}}` — the model copied the schema's
                // `items` keyword instead of emitting a bare array.
                Value::Object(mut inner) => {
                    match inner.remove("items").or_else(|| inner.remove("todos")) {
                        Some(Value::Array(a)) => a,
                        _ => bail!("`todos` must be an array of {{content, status}} items"),
                    }
                }
                // The array JSON-encoded into a string — some models send a
                // structured argument that way (pi repairs the same for `edits`).
                Value::String(text) => match serde_json::from_str(&text) {
                    Ok(Value::Array(a)) => a,
                    _ => bail!("`todos` must be an array of {{content, status}} items"),
                },
                // A single item object instead of a one-element array.
                other => vec![other],
            }
        }
        _ => bail!("expected an object with a `todos` array"),
    };
    arr.into_iter().map(parse_item).collect()
}

/// Parse one todo item, tolerating `task`/`text`/`title` aliases for the content
/// and a range of status spellings (see [`normalize_status`]).
fn parse_item(v: serde_json::Value) -> Result<TodoItem> {
    let Value::Object(mut m) = v else {
        bail!("each todo must be an object with a `content` string");
    };
    let content = m
        .remove("content")
        .or_else(|| m.remove("task"))
        .or_else(|| m.remove("text"))
        .or_else(|| m.remove("title"))
        .and_then(|c| match c {
            Value::String(s) => Some(s),
            _ => None,
        })
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow!("each todo needs a non-empty `content` string"))?;
    let status = m
        .remove("status")
        .or_else(|| m.remove("state"))
        .and_then(|s| s.as_str().map(normalize_status))
        .unwrap_or_else(|| "pending".to_string());
    let id = m.remove("id").and_then(|v| v.as_u64()).unwrap_or(0);
    let evidence = m
        .remove("evidence")
        .or_else(|| m.remove("verified_by"))
        .or_else(|| m.remove("verification"))
        .and_then(|e| match e {
            Value::String(s) => Some(s),
            // A model that answers with `true` has said nothing checkable, and
            // treating it as evidence would hand back the free tick the field
            // exists to take away.
            _ => None,
        })
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let waits_on = m.remove("waits_on").and_then(|w| w.as_u64());
    let waits_on_todo = match m.remove("waits_on_todo") {
        None | Some(Value::Null) => None,
        Some(value) => Some(parse_link(&value).ok_or_else(|| {
            anyhow!("`waits_on_todo` must be the target item's #N — an integer or a \"#N\" string")
        })?),
    };
    Ok(TodoItem {
        content,
        id,
        status,
        evidence,
        waits_on,
        waits_on_todo,
    })
}

/// The error owed when a call moves items to `completed` without saying how they
/// were verified, or `None` when every new completion carries its evidence.
///
/// Scoped to items *newly* completed: an item that was already `completed` in
/// the previous list rides along in every later call, and demanding evidence
/// again would make the list impossible to resend. `cancelled` is exempt —
/// abandoning work is not a claim that it was done.
fn unevidenced_completions(prior: &[TodoItem], next: &[TodoItem]) -> Option<String> {
    let was_completed = |content: &str| {
        prior
            .iter()
            .any(|p| p.content == content && p.status == "completed")
    };
    let offenders: Vec<&str> = next
        .iter()
        .filter(|t| t.status == "completed" && t.evidence.is_none() && !was_completed(&t.content))
        .map(|t| t.content.as_str())
        .collect();
    if offenders.is_empty() {
        return None;
    }
    Some(format!(
        "cannot mark {} completed without `evidence`: {}\n\
         Give each newly completed item an `evidence` string naming the check you ran and what it \
         reported (e.g. \"cargo test -p hrdr-tools: 155 passed\"). If you have not run it yet, run \
         it now and send the list again — leave the item `in_progress` until you have.",
        if offenders.len() == 1 {
            "an item"
        } else {
            "items"
        },
        offenders
            .iter()
            .map(|c| format!("`{c}`"))
            .collect::<Vec<_>>()
            .join(", "),
    ))
}

/// The error owed when an item names a `waits_on` that is not a running
/// background `shell` command or `agent` sub-agent, or `None` when every link is
/// valid. A link on a finished item is refused too: only work still to do can
/// be blocked.
fn invalid_watch_links(ctx: &ToolContext, items: &[TodoItem]) -> Option<String> {
    let tasks = ctx
        .background_tasks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let problems: Vec<String> = items
        .iter()
        .filter_map(|t| {
            let watch = t.waits_on?;
            if !matches!(t.status.as_str(), "pending" | "in_progress") {
                return Some(format!(
                    "`{}` is {} — only pending or in_progress items can wait on a background \
                     command or task",
                    t.content, t.status
                ));
            }
            (!waits_on_running_watch(t, &tasks)).then(|| {
                format!(
                    "`{}` waits on #{watch}, which is not a running background command or task",
                    t.content
                )
            })
        })
        .collect();
    if problems.is_empty() {
        return None;
    }
    Some(format!(
        "invalid `waits_on`: {}\nLink an item only to a background `shell` command or `agent` \
         sub-agent that is still running (the id `shell` with `background: true` or `agent` \
         returned), or drop `waits_on`.",
        problems.join("; ")
    ))
}

/// Whether `item` is blocked on a background `shell` command or `agent`
/// sub-agent that is still running — the one case in which an unfinished item
/// is waiting rather than neglected. A link to a finished, cancelled, cron, or
/// unknown task is inert.
pub fn waits_on_running_watch(item: &TodoItem, tasks: &[crate::BackgroundTask]) -> bool {
    item.waits_on.is_some_and(|watch| {
        tasks.iter().any(|task| {
            task.id == watch
                && matches!(
                    task.kind,
                    crate::BackgroundKind::Command | crate::BackgroundKind::Task
                )
                && !task.done
                && !task.cancelled
        })
    })
}

/// The error owed when two items carry the same nonzero id, or `None` when
/// every id is unique. Kept separate from the link errors: duplicated ids are
/// their own problem and the link advice below does not apply to them.
fn invalid_todo_ids(items: &[TodoItem]) -> Option<String> {
    let mut seen = std::collections::HashSet::new();
    let duplicates: Vec<u64> = items
        .iter()
        .filter(|t| t.id != 0 && !seen.insert(t.id))
        .map(|t| t.id)
        .collect();
    if duplicates.is_empty() {
        return None;
    }
    Some(format!(
        "invalid TODO ids: {} — every item needs its own id",
        duplicates
            .iter()
            .map(|id| format!("#{id}"))
            .collect::<Vec<_>>()
            .join(", ")
    ))
}

/// The error owed when an item names a `waits_on_todo` that cannot block it, or
/// `None` when every link is valid: only open items can wait, the target must be
/// in the list, no item waits on itself, and the links must not form a cycle.
/// A link to an already completed or cancelled item is allowed and inert — the
/// prerequisite is simply done.
fn invalid_todo_links(items: &[TodoItem]) -> Option<String> {
    let mut problems = Vec::new();
    for t in items {
        let Some(target) = t.waits_on_todo else {
            continue;
        };
        if !matches!(t.status.as_str(), "pending" | "in_progress") {
            problems.push(format!(
                "`{}` is {} — only pending or in_progress items can wait on another item",
                t.content, t.status
            ));
            continue;
        }
        if target == t.id {
            problems.push(format!("`{}` waits on itself (#{target})", t.content));
            continue;
        }
        if !items.iter().any(|other| other.id == target) {
            problems.push(format!(
                "`{}` waits on #{target}, which is not in the list",
                t.content
            ));
        }
    }
    if let Some(mut cycle) = todo_cycle(items) {
        cycle.push(cycle[0]);
        problems.push(format!(
            "the links form a cycle: {}",
            cycle
                .iter()
                .map(|id| format!("#{id}"))
                .collect::<Vec<_>>()
                .join(" → ")
        ));
    }
    if problems.is_empty() {
        return None;
    }
    Some(format!(
        "invalid `waits_on_todo`: {}\nLink an item only to another open item in the same list, \
         never to itself and never in a circle — or drop `waits_on_todo`.",
        problems.join("; ")
    ))
}

/// The first cycle found among `waits_on_todo` links, as the ids in order, or
/// `None` when the links are acyclic. Ids not present in the list end the walk:
/// they are reported as missing links instead.
fn todo_cycle(items: &[TodoItem]) -> Option<Vec<u64>> {
    let by_id: std::collections::HashMap<u64, &TodoItem> = items
        .iter()
        .filter(|t| t.id != 0)
        .map(|t| (t.id, t))
        .collect();
    for start in by_id.keys() {
        let mut seen: Vec<u64> = Vec::new();
        let mut current = Some(*start);
        while let Some(id) = current {
            if let Some(pos) = seen.iter().position(|seen| *seen == id) {
                return Some(seen[pos..].to_vec());
            }
            seen.push(id);
            current = by_id
                .get(&id)
                .and_then(|t| t.waits_on_todo)
                .filter(|next| *next != id);
        }
    }
    None
}

/// Parse a `waits_on_todo` value: an integer id, or a string like `"3"` or
/// `"#3"`. Anything else is an error at the call site rather than a silently
/// dropped link — a model that writes `"#3"` has said something checkable.
fn parse_link(value: &Value) -> Option<u64> {
    match value {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().trim_start_matches('#').trim().parse().ok(),
        _ => None,
    }
}

/// Whether `item` is waiting rather than neglected: on a running watch, or on
/// another item that is still pending or in progress. Callers pass the current
/// list so a chain of items is exempt from the turn-end nudge until its
/// prerequisite is done.
pub fn todo_is_blocked(
    item: &TodoItem,
    tasks: &[crate::BackgroundTask],
    todos: &[TodoItem],
) -> bool {
    waits_on_running_watch(item, tasks)
        || item.waits_on_todo.is_some_and(|id| {
            todos.iter().any(|other| {
                other.id == id && matches!(other.status.as_str(), "pending" | "in_progress")
            })
        })
}

/// The note naming the unfinished TODO items that wait on watch `id`, now that
/// the watch has ended — or `None` when nothing waits on it. Whatever the
/// outcome (met, failed, timed out, cancelled), those items are no longer
/// blocked, so the agent is asked to reassess each one rather than leave it
/// waiting on a watch that will never report again.
pub fn watch_dependents_note(todos: &[TodoItem], id: u64) -> Option<String> {
    let waiting: Vec<String> = todos
        .iter()
        .filter(|t| {
            t.waits_on == Some(id) && matches!(t.status.as_str(), "pending" | "in_progress")
        })
        .map(|t| format!("#{} {}", t.id, t.content))
        .collect();
    (!waiting.is_empty()).then(|| {
        format!(
            "\n\n[TODO items waiting on watch #{id}, which has ended — reassess each now: finish \
             it, update it, or cancel it, and drop its `waits_on`:\n{}]",
            waiting.join("\n")
        )
    })
}

/// Give every incoming item with `id == 0` a stable reference id.
///
/// The model replaces the whole list on every call and rarely echoes the ids
/// back, so the prior list is the source of truth: an item whose content
/// already carried a nonzero id reuses it (ids survive a full-list
/// replacement), and everything else — new items and legacy id-0 items from
/// sessions saved before the field existed — gets a freshly minted id, starting
/// one past the largest id seen across prior ∪ incoming so an echoed new id
/// never collides with a minted one.
fn assign_ids(prior: &[TodoItem], items: &mut [TodoItem]) -> Option<String> {
    let highest = prior
        .iter()
        .chain(items.iter())
        .filter(|t| t.id != 0)
        .map(|t| t.id)
        .max()
        .unwrap_or(0)
        .max(1);
    // `id` comes from untrusted tool arguments. `next` is `None` only when the
    // list already carries `u64::MAX`, which is an error only if an id must be
    // minted; echoing that id with nothing new is fine, and `MAX` itself is
    // mintable when the list stops one below it.
    let mut next = highest.checked_add(1);
    let mut used: std::collections::HashSet<u64> =
        items.iter().filter(|t| t.id != 0).map(|t| t.id).collect();
    for t in items.iter_mut() {
        if t.id != 0 {
            continue;
        }
        // A prior identity is reusable only once: two items with the same
        // content in the incoming list must not both inherit one id, or the
        // duplicate would look like an echoed id the model never sent.
        let reused = prior
            .iter()
            .find(|p| p.content == t.content && p.id != 0 && !used.contains(&p.id))
            .map(|p| p.id);
        t.id = match reused {
            Some(id) => id,
            None => {
                let Some(id) = next else {
                    return Some(format!(
                        "invalid TODO ids: no id can be minted past #{highest}; \
                         reset the list with lower ids"
                    ));
                };
                next = id.checked_add(1);
                id
            }
        };
        used.insert(t.id);
    }
    None
}

/// Map a free-form status string onto one of `pending | in_progress | completed | cancelled`.
/// Unknown values fall back to `pending`, so a bad status never fails the call.
fn normalize_status(s: &str) -> String {
    match s
        .trim()
        .to_ascii_lowercase()
        .replace([' ', '-'], "_")
        .as_str()
    {
        "completed" | "complete" | "done" | "finished" | "x" | "[x]" => "completed",
        "in_progress" | "inprogress" | "doing" | "active" | "current" | "wip" | "started"
        | "ongoing" => "in_progress",
        "cancelled" | "canceled" | "canceling" | "cancelling" | "abandoned" | "skipped"
        | "removed" | "stale" => "cancelled",
        _ => "pending",
    }
    .to_string()
}

fn render_todos(todos: &[TodoItem]) -> String {
    if todos.is_empty() {
        return "(todo list cleared)".to_string();
    }
    let mut out = String::new();
    for t in todos {
        let mark = match t.status.as_str() {
            "completed" => "✓",
            "cancelled" => "✗",
            "in_progress" => "⠋",
            _ => " ",
        };
        out.push_str(&format!("#{} {mark} {}", t.id, t.content));
        if let Some(watch) = t.waits_on {
            out.push_str(&format!(" (waits on watch #{watch})"));
        }
        if let Some(todo) = t.waits_on_todo {
            out.push_str(&format!(" (waits on #{todo})"));
        }
        out.push('\n');
        // Echo the evidence back under its item. It is the model's own claim,
        // and putting it where the user reads the list is what makes an empty
        // one visible to somebody other than the model that wrote it.
        if let Some(e) = t.evidence.as_deref().filter(|_| t.status == "completed") {
            out.push_str(&format!("    ↳ {e}\n"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(content: &str, status: &str, evidence: Option<&str>) -> TodoItem {
        TodoItem {
            content: content.to_string(),
            id: 0,
            status: status.to_string(),
            evidence: evidence.map(str::to_string),
            waits_on: None,
            waits_on_todo: None,
        }
    }

    fn item_with_id(content: &str, status: &str, evidence: Option<&str>, id: u64) -> TodoItem {
        TodoItem {
            content: content.to_string(),
            id,
            status: status.to_string(),
            evidence: evidence.map(str::to_string),
            waits_on: None,
            waits_on_todo: None,
        }
    }

    /// Some models send a structured argument as its JSON encoding in a string;
    /// the list inside is taken as the list, and a string that is not one is
    /// still refused.
    #[test]
    fn a_todo_list_sent_as_a_json_string_is_read_as_the_list() {
        let encoded = r#"[{"content":"ship it","status":"pending"}]"#;
        let parsed = parse_todos(json!({ "todos": encoded })).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].content, "ship it");
        assert_eq!(parsed[0].status, "pending");

        assert!(parse_todos(json!({ "todos": "not a list" })).is_err());
    }

    #[test]
    fn a_new_completion_without_evidence_is_refused_and_names_the_item() {
        let err = unevidenced_completions(
            &[item("fix it", "in_progress", None)],
            &[item("fix it", "completed", None)],
        )
        .expect("a bare tick must be refused");
        assert!(err.contains("`fix it`"), "{err}");
    }

    #[test]
    fn a_new_completion_with_evidence_passes() {
        assert!(
            unevidenced_completions(
                &[item("fix it", "in_progress", None)],
                &[item(
                    "fix it",
                    "completed",
                    Some("cargo test -p hrdr-tools: 155 passed"),
                )],
            )
            .is_none()
        );
    }

    #[test]
    fn an_already_completed_item_rides_along_without_resending_evidence() {
        // Every later call resends the whole list. Demanding evidence again for
        // work already ticked would make the list impossible to resend.
        let prior = [item("fix it", "completed", Some("cargo test: 155 passed"))];
        let next = [
            item("fix it", "completed", None),
            item("next thing", "in_progress", None),
        ];
        assert!(unevidenced_completions(&prior, &next).is_none());
    }

    #[test]
    fn cancelling_needs_no_evidence_but_completing_several_names_them_all() {
        assert!(unevidenced_completions(&[], &[item("dropped", "cancelled", None)]).is_none());
        let err = unevidenced_completions(
            &[],
            &[
                item("one", "completed", None),
                item("two", "completed", Some("ran it")),
                item("three", "completed", None),
            ],
        )
        .expect("two bare ticks must be refused");
        assert!(err.contains("`one`") && err.contains("`three`"), "{err}");
        assert!(
            !err.contains("`two`"),
            "the evidenced item must not be named: {err}"
        );
    }

    #[test]
    fn evidence_must_be_something_checkable_not_a_yes() {
        // `true`, `1`, and whitespace are how a required field gets satisfied
        // without saying anything — which would hand back the free tick this
        // field exists to take away.
        for junk in [json!(true), json!(1), json!("   "), json!(null)] {
            let parsed = parse_todos(json!({"todos": [
                {"content": "fix it", "status": "completed", "evidence": junk}
            ]}))
            .unwrap();
            assert_eq!(
                parsed[0].evidence, None,
                "{junk} should not count as evidence"
            );
            assert!(unevidenced_completions(&[], &parsed).is_some());
        }
    }

    #[test]
    fn the_evidence_is_echoed_under_its_item() {
        let out = render_todos(&[item("fix it", "completed", Some("cargo test: 155 passed"))]);
        assert!(out.contains("✓ fix it"), "{out}");
        assert!(out.contains("↳ cargo test: 155 passed"), "{out}");
        // Not shown for anything but a completion — an in-progress item's
        // "evidence" is a claim about work that is not finished.
        let out = render_todos(&[item("fix it", "in_progress", Some("half a run"))]);
        assert!(!out.contains("↳"), "{out}");
    }

    #[test]
    fn rendered_rows_lead_with_the_stable_id() {
        let out = render_todos(&[item_with_id("fix it", "in_progress", None, 3)]);
        assert!(out.contains("#3 ⠋ fix it"), "{out}");
    }

    #[test]
    fn an_echoed_id_is_kept() {
        let prior: [TodoItem; 0] = [];
        let mut next = vec![item_with_id("fix it", "pending", None, 42)];
        assert!(assign_ids(&prior, &mut next).is_none());
        assert_eq!(next[0].id, 42, "a model that echoes an id keeps it");
    }

    #[test]
    fn the_highest_id_is_refused_only_when_a_new_id_must_be_minted() {
        let prior: [TodoItem; 0] = [];
        let mut echoed = vec![item_with_id("keep", "pending", None, u64::MAX)];
        assert!(
            assign_ids(&prior, &mut echoed).is_none(),
            "echoing the highest id with nothing new is fine"
        );

        let mut overflow = vec![
            item_with_id("keep", "pending", None, u64::MAX),
            item("new", "pending", None),
        ];
        assert!(
            assign_ids(&prior, &mut overflow).is_some(),
            "no id can be minted past the highest"
        );

        let mut last = vec![
            item_with_id("keep", "pending", None, u64::MAX - 1),
            item("new", "pending", None),
        ];
        assert!(assign_ids(&prior, &mut last).is_none());
        assert_eq!(last[1].id, u64::MAX, "MAX itself is mintable");
    }

    #[test]
    fn ids_survive_a_full_list_replacement_and_legacy_items_get_minted() {
        // The model replaces the whole list on every call and rarely echoes
        // ids: an item whose content already had an id reuses it, a brand-new
        // item is minted, and a legacy id-0 item (saved before the field
        // existed) is minted on the first call after upgrade.
        let prior = [
            item_with_id("keep me", "pending", None, 7),
            item_with_id("legacy", "pending", None, 0),
        ];
        let mut next = vec![
            item("keep me", "in_progress", None),
            item("brand new", "pending", None),
            item("legacy", "completed", Some("ran it")),
        ];
        assert!(assign_ids(&prior, &mut next).is_none());
        assert_eq!(next[0].id, 7, "same content reuses the prior id");
        assert_eq!(next[1].id, 8, "a new item gets the next minted id");
        assert_eq!(next[2].id, 9, "a legacy id-0 item is minted too");
        // Minting stays clear of an echoed nonzero id, whatever the order.
        let mut next = vec![
            item("new a", "pending", None),
            item_with_id("echoed", "pending", None, 100),
            item("new b", "pending", None),
        ];
        assert!(assign_ids(&prior, &mut next).is_none());
        assert_eq!(next[1].id, 100, "the echoed id is untouched");
        assert_eq!(
            next[0].id, 101,
            "minting starts past the largest id seen, echoed ones included"
        );
        assert_eq!(next[2].id, 102, "minting continues in order");
        // Two items with the same content as one prior id: the first reuses it,
        // the second is minted rather than sharing it.
        let prior = [item_with_id("dup", "pending", None, 5)];
        let mut next = vec![item("dup", "pending", None), item("dup", "pending", None)];
        assert!(assign_ids(&prior, &mut next).is_none());
        assert_eq!((next[0].id, next[1].id), (5, 6));
    }

    fn watch(id: u64, done: bool) -> crate::BackgroundTask {
        crate::BackgroundTask {
            id,
            kind: crate::BackgroundKind::Command,
            command_type: crate::ShellCommandType::Watch,
            done,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn waits_on_must_name_a_running_watch_and_renders_with_its_item() {
        let ctx = ToolContext::new(".");
        ctx.background_tasks
            .lock()
            .unwrap()
            .extend([watch(40, false), watch(41, true)]);
        let call = |todos: serde_json::Value| TodoTool.execute(json!({ "todos": todos }), &ctx);

        let listed = call(json!([
            {"content": "confirm the release", "status": "in_progress", "waits_on": 40}
        ]))
        .await
        .unwrap();
        assert!(
            listed.contains("confirm the release (waits on watch #40)"),
            "{listed}"
        );
        assert_eq!(ctx.todos.lock().unwrap()[0].waits_on, Some(40));

        for (todos, why) in [
            (
                json!([{"content": "a", "status": "pending", "waits_on": 41}]),
                "a finished watch",
            ),
            (
                json!([{"content": "a", "status": "pending", "waits_on": 99}]),
                "an unknown id",
            ),
            (
                json!([{"content": "a", "status": "cancelled", "waits_on": 40}]),
                "a finished item",
            ),
        ] {
            let error = call(todos).await.unwrap_err().to_string();
            assert!(error.contains("invalid `waits_on`"), "{why}: {error}");
        }
        assert_eq!(
            ctx.todos.lock().unwrap()[0].content,
            "confirm the release",
            "a refused call leaves the list as it was"
        );
    }

    #[test]
    fn only_a_running_watch_blocks_and_only_open_items_are_named_when_it_ends() {
        let tasks = [watch(40, false), watch(41, true)];
        let mut blocked = item("deploy", "pending", None);
        blocked.waits_on = Some(40);
        assert!(waits_on_running_watch(&blocked, &tasks));
        blocked.waits_on = Some(41);
        assert!(
            !waits_on_running_watch(&blocked, &tasks),
            "an ended watch is inert"
        );
        blocked.waits_on = None;
        assert!(!waits_on_running_watch(&blocked, &tasks));

        let mut open = item_with_id("confirm", "in_progress", None, 3);
        open.waits_on = Some(40);
        let mut closed = item_with_id("old", "completed", Some("ok"), 4);
        closed.waits_on = Some(40);
        let note = watch_dependents_note(&[open, closed], 40).unwrap();
        assert!(note.contains("#3 confirm"), "{note}");
        assert!(
            !note.contains("#4 old"),
            "a finished item is not reassessed: {note}"
        );
        assert!(watch_dependents_note(&[], 40).is_none());
    }

    #[tokio::test]
    async fn waits_on_accepts_running_background_command() {
        let ctx = ToolContext::new(".");
        ctx.background_tasks.lock().unwrap().extend([
            crate::BackgroundTask {
                id: 50,
                kind: crate::BackgroundKind::Command,
                command_type: crate::ShellCommandType::Verify,
                done: false,
                ..Default::default()
            },
            crate::BackgroundTask {
                id: 51,
                kind: crate::BackgroundKind::Command,
                command_type: crate::ShellCommandType::Normal,
                done: true,
                ..Default::default()
            },
            crate::BackgroundTask {
                id: 52,
                kind: crate::BackgroundKind::Task,
                done: false,
                ..Default::default()
            },
            crate::BackgroundTask {
                id: 53,
                kind: crate::BackgroundKind::Cron,
                done: false,
                ..Default::default()
            },
        ]);
        let listed = TodoTool
            .execute(
                json!({
                    "todos": [
                        {"content": "wait for build", "status": "in_progress", "waits_on": 50},
                        {"content": "wait for subagent", "status": "pending", "waits_on": 52}
                    ]
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(listed.contains("wait for build"), "{listed}");
        assert!(listed.contains("wait for subagent"), "{listed}");
        let cron_err = TodoTool
            .execute(
                json!({
                    "todos": [
                        {"content": "wait for cron", "status": "pending", "waits_on": 53}
                    ]
                }),
                &ctx,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(cron_err.contains("invalid `waits_on`"), "{cron_err}");
        let tasks = ctx.background_tasks.lock().unwrap().clone();
        let mut waiting = item("wait for build", "pending", None);
        waiting.waits_on = Some(50);
        assert!(waits_on_running_watch(&waiting, &tasks));
        waiting.waits_on = Some(51);
        assert!(
            !waits_on_running_watch(&waiting, &tasks),
            "a finished background command is inert"
        );
        waiting.waits_on = Some(52);
        assert!(waits_on_running_watch(&waiting, &tasks));
        waiting.waits_on = Some(53);
        assert!(
            !waits_on_running_watch(&waiting, &tasks),
            "a cron is not a valid waits_on target"
        );
    }

    #[tokio::test]
    async fn a_todo_can_wait_on_another_todo_and_renders_the_link() {
        let ctx = ToolContext::new(".");
        let call = |todos: serde_json::Value| TodoTool.execute(json!({ "todos": todos }), &ctx);
        let listed = call(json!([
            {"content": "write the fix", "status": "in_progress", "id": 3},
            {"content": "add a test", "status": "pending", "id": 4, "waits_on_todo": 3}
        ]))
        .await
        .unwrap();
        assert!(listed.contains("add a test (waits on #3)"), "{listed}");

        let todos = ctx.todos.lock().unwrap().clone();
        assert_eq!(todos[1].waits_on_todo, Some(3));
        assert!(
            todo_is_blocked(&todos[1], &[], &todos),
            "an item waiting on an open item is blocked"
        );
        assert!(
            !todo_is_blocked(&todos[0], &[], &todos),
            "the prerequisite itself is not blocked"
        );

        let mut done = todos.clone();
        done[0].status = "completed".into();
        assert!(
            !todo_is_blocked(&done[1], &[], &done),
            "a completed prerequisite stops blocking"
        );

        let mut cancelled = todos.clone();
        cancelled[0].status = "cancelled".into();
        assert!(
            !todo_is_blocked(&cancelled[1], &[], &cancelled),
            "a cancelled prerequisite stops blocking too"
        );
    }

    #[tokio::test]
    async fn invalid_todo_links_are_refused_and_leave_the_list_alone() {
        let ctx = ToolContext::new(".");
        let call = |todos: serde_json::Value| TodoTool.execute(json!({ "todos": todos }), &ctx);
        *ctx.todos.lock().unwrap() = vec![item_with_id("kept", "pending", None, 7)];

        for (todos, why) in [
            (
                json!([{"content": "a", "status": "pending", "id": 1, "waits_on_todo": 1}]),
                "a self-link",
            ),
            (
                json!([{"content": "a", "status": "pending", "id": 1, "waits_on_todo": 9}]),
                "an id not in the list",
            ),
            (
                json!([
                    {"content": "a", "status": "completed", "evidence": "ran it", "id": 1, "waits_on_todo": 2},
                    {"content": "b", "status": "pending", "id": 2}
                ]),
                "a finished item",
            ),
            (
                json!([
                    {"content": "a", "status": "pending", "id": 1, "waits_on_todo": 2},
                    {"content": "b", "status": "pending", "id": 2, "waits_on_todo": 1}
                ]),
                "a cycle",
            ),
        ] {
            let error = call(todos).await.unwrap_err().to_string();
            assert!(error.contains("invalid `waits_on_todo`"), "{why}: {error}");
        }
        let error = call(json!([
            {"content": "a", "status": "pending", "id": 5},
            {"content": "b", "status": "pending", "id": 5}
        ]))
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("invalid TODO ids"), "{error}");
        assert!(
            !error.contains("waits_on_todo"),
            "a duplicate id is not a link error: {error}"
        );
        assert_eq!(
            ctx.todos.lock().unwrap()[0].content,
            "kept",
            "a refused call leaves the list as it was"
        );
    }

    /// The model rarely echoes ids: a link names an id from the rendered list
    /// while the items themselves are sent without one, so validation has to run
    /// after `assign_ids` re-derives them from the prior list.
    #[tokio::test]
    async fn a_link_names_a_prior_id_without_the_target_echoing_it() {
        let ctx = ToolContext::new(".");
        let call = |todos: serde_json::Value| TodoTool.execute(json!({ "todos": todos }), &ctx);
        call(json!([
            {"content": "write the fix", "status": "in_progress"},
            {"content": "add a test", "status": "pending"}
        ]))
        .await
        .unwrap();
        let target = ctx.todos.lock().unwrap()[0].id;

        let listed = call(json!([
            {"content": "write the fix", "status": "in_progress"},
            {"content": "add a test", "status": "pending", "waits_on_todo": target}
        ]))
        .await
        .expect("a link to a prior id resolves without echoing it");
        assert!(
            listed.contains(&format!("add a test (waits on #{target})")),
            "{listed}"
        );
    }

    #[tokio::test]
    async fn a_hash_prefixed_link_is_accepted_and_junk_is_refused() {
        let ctx = ToolContext::new(".");
        let call = |todos: serde_json::Value| TodoTool.execute(json!({ "todos": todos }), &ctx);
        call(json!([
            {"content": "write the fix", "status": "pending"},
            {"content": "add a test", "status": "pending"}
        ]))
        .await
        .unwrap();
        let target = ctx.todos.lock().unwrap()[0].id;

        let listed = call(json!([
            {"content": "write the fix", "status": "pending"},
            {"content": "add a test", "status": "pending", "waits_on_todo": format!("# {target}")}
        ]))
        .await
        .unwrap();
        assert!(
            listed.contains(&format!("(waits on #{target})")),
            "{listed}"
        );

        let error = format!(
            "{:#}",
            call(json!([{"content": "a", "status": "pending", "waits_on_todo": "soon"}]))
                .await
                .unwrap_err()
        );
        assert!(error.contains("`waits_on_todo`"), "{error}");
    }
}
