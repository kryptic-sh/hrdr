use std::collections::{
    HashMap,
    HashSet,
};

use anyhow::{
    Context,
    Result,
    anyhow,
    bail,
};
use async_trait::async_trait;
use serde_json::{
    Map,
    Value,
    json,
};

use crate::{
    TodoItem,
    Tool,
    ToolContext,
};

// ---- todo_list / todo_create / todo_update ----
//
// Three tools instead of one replace-the-whole-list `todo`: no call can drop an
// item it did not name. There is no delete and no replace — an item leaves the
// open list by being marked `completed` or `cancelled`. Every result echoes the
// whole list, so the model always sees what it is working from.

/// The `waits_on` description, as a macro so `concat!` can extend it for
/// `todo_update`.
macro_rules! waits_on_description {
    () => {
        "The id of what this item cannot progress without: another todo, a running background \
         `shell` command or watch, or an `agent` sub-agent — `#N` from its own \
         output. While that todo is open or that task runs, ending your turn does not count the \
         item as left unfinished. Only for pending or in_progress items; no self-links and no \
         cycles. A link to a task that has already finished is dropped with a note."
    };
}

/// `todo_create`'s `waits_on` description.
const WAITS_ON_DESCRIPTION: &str = waits_on_description!();

/// `todo_update`'s `waits_on` description: how to clear a link besides. The
/// schema stays `"type": "integer"` — no tool schema uses a type union — and
/// the parser reads `null`.
const WAITS_ON_UPDATE_DESCRIPTION: &str = concat!(
    waits_on_description!(),
    " Send `null` to clear the link; leave it out to keep it."
);

/// The `status` description shared by `todo_create` and `todo_update`.
const STATUS_DESCRIPTION: &str = "pending: not started. in_progress: being worked on; any number \
     of items may be in_progress at a time. completed: done (needs `evidence`). cancelled: \
     abandoned.";

/// The `evidence` description shared by `todo_create` and `todo_update`.
const EVIDENCE_DESCRIPTION: &str = "How you verified this item: the command you ran and what it \
     reported (e.g. `cargo test -p x: 12 passed`). REQUIRED to move an item to `completed` — the \
     call is refused without it. Omit for every other status.";

/// The other names `todo_create` reads its `items` list from.
const CREATE_LIST_ALIASES: [&str; 2] = ["todos", "tasks"];

/// The other names `todo_update` reads its `updates` list from.
const UPDATE_LIST_ALIASES: [&str; 2] = ["items", "todos"];

pub struct TodoListTool;

#[async_trait]
impl Tool for TodoListTool {
    fn name(&self) -> &'static str {
        "todo_list"
    }
    fn description(&self) -> &'static str {
        "Show the current task list: each item's `#id`, status, content and what it waits on. \
         Read-only; change items with `todo_update`, add them with `todo_create`."
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }
    /// Reads the agent's own list and changes nothing.
    fn read_only(&self) -> bool {
        true
    }
    async fn execute(&self, _args: Value, ctx: &ToolContext) -> Result<String> {
        Ok(render_todos(&lock_todos(ctx)))
    }
}

pub struct TodoCreateTool;

#[async_trait]
impl Tool for TodoCreateTool {
    /// The names `extract_list` also reads the list from.
    fn extra_arg_keys(&self) -> Vec<&'static str> {
        CREATE_LIST_ALIASES.to_vec()
    }
    fn name(&self) -> &'static str {
        "todo_create"
    }
    fn description(&self) -> &'static str {
        "Add items to the task list for the current work — always a list, one item or many. \
         Use it to plan and track multi-step coding tasks. Appends; never touches existing \
         items. Returns the new ids and the whole list. Any number of items may be `in_progress` \
         at once — one per parallel slice or sub-agent."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "items": {
                    "type": "array",
                    "description": "The items to add, in order.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "content": {"type": "string", "description": "The task, in a few words."},
                            "status": {"type": "string", "enum": ["pending", "in_progress", "completed", "cancelled"], "default": "pending", "description": STATUS_DESCRIPTION},
                            "evidence": {"type": "string", "description": EVIDENCE_DESCRIPTION},
                            "waits_on": {"type": "integer", "description": WAITS_ON_DESCRIPTION}
                        },
                        "required": ["content"]
                    }
                }
            },
            "required": ["items"]
        })
    }
    /// `read_only` here means what it means everywhere else in the registry:
    /// *does not mutate the working tree*. The todo tools change a
    /// `Vec<TodoItem>` behind a mutex in the agent's own [`ToolContext`] — no
    /// file, no process, nothing outside this agent's memory. Classifying them
    /// as mutating would cost a read-only agent the tools and, with them, the
    /// tool-gated `todo.md` planning section that matches their presence.
    fn read_only(&self) -> bool {
        true
    }
    /// …but opt back out of concurrency, which `read_only` would otherwise
    /// imply: two calls in one batch change the same list, and the order the
    /// model wrote them in is the order they apply in.
    fn concurrent(&self) -> bool {
        false
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<String> {
        let items: Vec<NewItem> = extract_list(args, "items", &CREATE_LIST_ALIASES)
            .and_then(|entries| entries.into_iter().map(parse_new_item).collect())
            .context("invalid todo_create args")?;
        if items.is_empty() {
            bail!("`items` is empty — send at least one {{content, status}} item");
        }
        let targets = LinkTargets::read(ctx);
        let mut todos = lock_todos(ctx);
        let mut next = todos.clone();
        let mut links = Vec::new();
        let mut created = Vec::new();
        for new in items {
            // Minted before validation, so a refused call spends ids, which is
            // harmless: ids only need to be unique.
            let id = ctx.ids.next();
            created.push(id);
            if let Some(target) = new.waits_on {
                links.push((id, target));
            }
            next.push(TodoItem {
                content: new.content,
                id,
                status: new.status,
                evidence: new.evidence,
                waits_on: new.waits_on,
            });
        }
        let notes = settle(&todos, &mut next, &links, &targets, Call::Create)?;
        let rendered = render_todos(&next);
        *todos = next;
        Ok(format!(
            "Created {}.\n{notes}{rendered}",
            created
                .iter()
                .map(|id| format!("#{id}"))
                .collect::<Vec<_>>()
                .join(", ")
        ))
    }
}

pub struct TodoUpdateTool;

#[async_trait]
impl Tool for TodoUpdateTool {
    /// The names `extract_list` also reads the list from.
    fn extra_arg_keys(&self) -> Vec<&'static str> {
        UPDATE_LIST_ALIASES.to_vec()
    }
    fn name(&self) -> &'static str {
        "todo_update"
    }
    fn description(&self) -> &'static str {
        "Change items on the task list by id — always a list, one change or many. Each change \
         names an item's `id` and sets only the fields it gives (`status`, `content`, \
         `evidence`, `waits_on`; `waits_on: null` clears the link); every item it does not name \
         stays as it was. Applied whole or not at all. There is no delete: an item leaves by \
         being marked `completed` (with `evidence`) or `cancelled`. Returns the whole list."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "updates": {
                    "type": "array",
                    "description": "The changes, one per item.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "id": {"type": "integer", "description": "The item's `#N` id, from `todo_list` or an earlier todo result."},
                            "status": {"type": "string", "enum": ["pending", "in_progress", "completed", "cancelled"], "description": STATUS_DESCRIPTION},
                            "content": {"type": "string", "description": "New wording for the task. Leave out to keep the stored text."},
                            "evidence": {"type": "string", "description": EVIDENCE_DESCRIPTION},
                            "waits_on": {"type": "integer", "description": WAITS_ON_UPDATE_DESCRIPTION}
                        },
                        "required": ["id"]
                    }
                }
            },
            "required": ["updates"]
        })
    }
    /// See [`TodoCreateTool::read_only`].
    fn read_only(&self) -> bool {
        true
    }
    /// See [`TodoCreateTool::concurrent`].
    fn concurrent(&self) -> bool {
        false
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<String> {
        let updates: Vec<Update> = extract_list(args, "updates", &UPDATE_LIST_ALIASES)
            .and_then(|entries| entries.into_iter().map(parse_update).collect())
            .context("invalid todo_update args")?;
        if updates.is_empty() {
            bail!("`updates` is empty — send at least one {{id, …}} change");
        }
        let targets = LinkTargets::read(ctx);
        let mut todos = lock_todos(ctx);
        let mut next = todos.clone();
        let mut named = HashSet::new();
        let mut links = Vec::new();
        for update in &updates {
            if !named.insert(update.id) {
                bail!(
                    "#{} is named twice — send one change per item, with every field it needs",
                    update.id
                );
            }
            let Some(item) = next.iter_mut().find(|t| t.id == update.id) else {
                bail!(
                    "no todo #{} — the list holds {}. Add new work with `todo_create`.",
                    update.id,
                    listed_ids(&next)
                );
            };
            if let Some(content) = &update.content {
                item.content.clone_from(content);
            }
            if let Some(status) = &update.status {
                // Reopening an item takes back the claim it was verified, so
                // completing it again needs evidence again.
                if status != "completed" {
                    item.evidence = None;
                }
                item.status.clone_from(status);
            }
            if update.evidence.is_some() {
                item.evidence.clone_from(&update.evidence);
            }
            if let Some(waits_on) = update.waits_on {
                item.waits_on = waits_on;
                if let Some(target) = waits_on {
                    links.push((item.id, target));
                }
            }
        }
        let notes = settle(&todos, &mut next, &links, &targets, Call::Update)?;
        let rendered = render_todos(&next);
        *todos = next;
        let ids: Vec<String> = updates.iter().map(|u| format!("#{}", u.id)).collect();
        Ok(format!("Updated {}.\n{notes}{rendered}", ids.join(", ")))
    }
}

/// The agent's todo list, through a poisoned lock too: a poisoned lock must not
/// silently report success with a stale list.
fn lock_todos(ctx: &ToolContext) -> std::sync::MutexGuard<'_, Vec<TodoItem>> {
    ctx.todos
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Which tool is settling a list: their refusals advise different fixes.
#[derive(Clone, Copy, PartialEq)]
enum Call {
    Create,
    Update,
}

/// What a `waits_on` target can be besides a todo in the list, read before the
/// todo list is locked so this never holds two of the context's locks at once.
struct LinkTargets {
    /// Background `shell` commands, watches and `agent` sub-agents still
    /// running: the tasks a todo can wait on.
    waitable: HashSet<u64>,
    /// Live things a todo cannot wait on — the user's own `!command` and
    /// detached tool calls — with what each is, for the refusal.
    other: HashMap<u64, &'static str>,
    /// The highest id the session has given out.
    last_id: u64,
}

impl LinkTargets {
    fn read(ctx: &ToolContext) -> Self {
        let mut waitable = HashSet::new();
        let mut other = HashMap::new();
        for task in ctx
            .background_tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
        {
            if task_can_be_waited_on(task) {
                waitable.insert(task.id);
            } else if !task.done && !task.cancelled {
                let what = if task.user_command.is_some() {
                    "a command the user started (it does not report back to you)"
                } else {
                    "a running detached tool call"
                };
                other.insert(task.id, what);
            }
        }
        Self {
            waitable,
            other,
            last_id: ctx.ids.last(),
        }
    }
}

/// Validate the list a call would leave, `next`, against the list before it,
/// `prior`, and settle what the call linked. `links` holds each
/// `(item, target)` pair the call itself set.
///
/// Refuses — leaving the stored list as it was — a new completion without
/// evidence, a link on a finished item, a self-link, a link to a live detached
/// tool call, a link to an id the session never handed out, and a waiting loop
/// between open todos. A link to an id
/// that is gone — a finished task, a todo aged out or cleared, a run from
/// before a restart — is dropped from `next`, and the note returned says so.
/// A finished item keeps no link.
fn settle(
    prior: &[TodoItem],
    next: &mut [TodoItem],
    links: &[(u64, u64)],
    targets: &LinkTargets,
    call: Call,
) -> Result<String> {
    if let Some(err) = unevidenced_completions(prior, next, call) {
        bail!(err);
    }
    let listed: HashSet<u64> = next.iter().map(|t| t.id).collect();
    let mut problems = Vec::new();
    let mut dropped = Vec::new();
    for &(id, target) in links {
        let Some(item) = next.iter().find(|t| t.id == id) else {
            continue;
        };
        if !is_open(item) {
            problems.push(format!(
                "#{id} `{}` is {} — only pending or in_progress items can wait",
                item.content, item.status
            ));
        } else if target == id {
            problems.push(format!("#{id} `{}` waits on itself", item.content));
        } else if listed.contains(&target) || targets.waitable.contains(&target) {
            // A todo (open or finished — a finished prerequisite is simply
            // done) or a running task: the link stands.
        } else if let Some(what) = targets.other.get(&target) {
            problems.push(format!(
                "#{id} `{}` waits on #{target}, which is {what}, not a todo or a running \
                 `shell` command or `agent`",
                item.content
            ));
        } else if target > targets.last_id {
            problems.push(format!(
                "#{id} `{}` waits on #{target}, an id this session never gave out",
                item.content
            ));
        } else {
            dropped.push((id, target));
        }
    }
    // A finished item waits on nothing, and a dropped link is gone: clear both
    // before looking for a loop, so a finished item's old link cannot close one.
    for t in next.iter_mut() {
        if !is_open(t) || dropped.iter().any(|&(id, _)| id == t.id) {
            t.waits_on = None;
        }
    }
    if let Some(mut cycle) = todo_cycle(next) {
        cycle.push(cycle[0]);
        problems.push(format!(
            "the links form a loop: {}",
            cycle
                .iter()
                .map(|id| format!("#{id}"))
                .collect::<Vec<_>>()
                .join(" → ")
        ));
    }
    if !problems.is_empty() {
        bail!(
            "invalid `waits_on`: {}\nLink an open item only to another todo in the list or to a \
             background `shell` command or `agent` sub-agent that is still running — never to \
             itself and never in a loop — or leave `waits_on` out.",
            problems.join("; ")
        );
    }
    Ok(dropped
        .iter()
        .map(|(id, target)| {
            format!(
                "Note: dropped #{id}'s `waits_on` #{target} — it is gone (a task that has \
                 finished, an item no longer listed, or a run from before a restart), so there \
                 is nothing to wait on.\n"
            )
        })
        .collect())
}

/// Whether `item` is still work to do: `pending` or `in_progress`.
fn is_open(item: &TodoItem) -> bool {
    matches!(item.status.as_str(), "pending" | "in_progress")
}

/// The list's ids for an error, or `no items` when it is empty.
fn listed_ids(todos: &[TodoItem]) -> String {
    if todos.is_empty() {
        return "no items".to_string();
    }
    todos
        .iter()
        .map(|t| format!("#{}", t.id))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Forgivingly extract the list argument `key`. Smaller models often echo the
/// JSON-Schema shape into the value or drop or rename the wrapper, so the list
/// is also read from an `aliases` key, from `{key: {"items": […]}}` (the
/// schema-echo mistake), from the array JSON-encoded into a string, from a
/// single object instead of a one-element array, and from a top-level array.
fn extract_list(args: Value, key: &str, aliases: &[&str]) -> Result<Vec<Value>> {
    let wrong = || anyhow!("`{key}` must be an array of objects");
    match args {
        Value::Array(a) => Ok(a),
        Value::Object(mut m) => {
            let v = std::iter::once(key)
                .chain(aliases.iter().copied())
                .find_map(|k| m.remove(k))
                .ok_or_else(|| anyhow!("expected a `{key}` array"))?;
            match v {
                Value::Array(a) => Ok(a),
                Value::Object(mut inner)
                    if !inner.contains_key("content") && !inner.contains_key("id") =>
                {
                    match inner.remove("items").or_else(|| inner.remove(key)) {
                        Some(Value::Array(a)) => Ok(a),
                        _ => Err(wrong()),
                    }
                }
                Value::String(text) => match serde_json::from_str(&text) {
                    Ok(Value::Array(a)) => Ok(a),
                    _ => Err(wrong()),
                },
                other @ Value::Object(_) => Ok(vec![other]),
                _ => Err(wrong()),
            }
        }
        _ => bail!("expected an object with a `{key}` array"),
    }
}

/// One item for `todo_create`.
struct NewItem {
    content: String,
    status: String,
    evidence: Option<String>,
    waits_on: Option<u64>,
}

/// One change for `todo_update`: `None` leaves a field as stored. `waits_on`
/// is `Some(None)` for an explicit `null`, which clears the link.
struct Update {
    id: u64,
    content: Option<String>,
    status: Option<String>,
    evidence: Option<String>,
    waits_on: Option<Option<u64>>,
}

/// An entry of the list argument as an object, with the removed
/// `waits_on_todo` refused by name: serde-style leniency would otherwise drop
/// it silently and leave the item looking neglected.
fn entry_object(v: Value, what: &str) -> Result<Map<String, Value>> {
    let Value::Object(m) = v else {
        bail!("each {what} must be an object");
    };
    if m.contains_key("waits_on_todo") {
        bail!(
            "`waits_on_todo` is gone — every id names one thing now, so pass the todo's id as \
             `waits_on`"
        );
    }
    Ok(m)
}

fn parse_new_item(v: Value) -> Result<NewItem> {
    let mut m = entry_object(v, "item")?;
    let content = take_content(&mut m)?
        .ok_or_else(|| anyhow!("each item needs a non-empty `content` string"))?;
    Ok(NewItem {
        content,
        status: take_status(&mut m)?.unwrap_or_else(|| "pending".to_string()),
        evidence: take_evidence(&mut m)?,
        waits_on: match m.remove("waits_on") {
            None | Some(Value::Null) => None,
            Some(value) => waits_on_arg(&value)?,
        },
    })
}

/// A `waits_on` target, or `None` for zero in any spelling `id_arg` reads
/// (`0`, `"0"`, `"#0"`, `"task#0"`). Ids start at 1 (`SessionIds`), so zero
/// names nothing: it is what a model puts in an optional field it has nothing
/// for.
fn waits_on_arg(value: &Value) -> Result<Option<u64>> {
    let id = crate::id_arg("waits_on", value)?;
    Ok((id != 0).then_some(id))
}

fn parse_update(v: Value) -> Result<Update> {
    let mut m = entry_object(v, "update")?;
    let id = match m.remove("id") {
        None | Some(Value::Null) => bail!("each update needs the `id` of the item it changes"),
        Some(value) => crate::id_arg("id", &value)?,
    };
    let update = Update {
        id,
        content: take_content(&mut m)?,
        status: take_status(&mut m)?,
        evidence: take_evidence(&mut m)?,
        waits_on: match m.remove("waits_on") {
            None => None,
            Some(Value::Null) => Some(None),
            // Zero clears the link, as `null` does.
            Some(value) => Some(waits_on_arg(&value)?),
        },
    };
    if update.content.is_none()
        && update.status.is_none()
        && update.evidence.is_none()
        && update.waits_on.is_none()
    {
        let ignored: Vec<String> = m.keys().map(|k| format!("`{k}`")).collect();
        bail!(
            "the update for #{id} changes nothing{} — give `status`, `content`, `evidence` or \
             `waits_on`",
            if ignored.is_empty() {
                String::new()
            } else {
                let verb = if ignored.len() == 1 {
                    "is not a field"
                } else {
                    "are not fields"
                };
                format!(" ({} {verb})", ignored.join(", "))
            }
        );
    }
    Ok(update)
}

/// Take the first of `keys` present in `m` that is not `null`, with the key
/// it was found under.
fn take_field(m: &mut Map<String, Value>, keys: &[&'static str]) -> Option<(&'static str, Value)> {
    keys.iter()
        .find_map(|k| m.remove(*k).map(|v| (*k, v)))
        .filter(|(_, v)| !v.is_null())
}

/// The refusal for field `key` holding a value of the wrong JSON type, naming
/// the type it needs and echoing what it got — the shape `id_arg` refuses in.
fn wrong_type(key: &str, expected: &str, value: &Value) -> anyhow::Error {
    anyhow!(
        "`{key}` must be {expected}, got {}: {value}",
        crate::json_type(value)
    )
}

/// The `content` field, or its `task`/`text`/`title` aliases: `None` when
/// absent or `null`, an error when given but not a non-empty string.
fn take_content(m: &mut Map<String, Value>) -> Result<Option<String>> {
    match take_field(m, &["content", "task", "text", "title"]) {
        None => Ok(None),
        Some((_, Value::String(s))) if !s.trim().is_empty() => Ok(Some(s)),
        Some((key, Value::String(_))) => bail!("`{key}` must be a non-empty string"),
        Some((key, other)) => Err(wrong_type(key, "a non-empty string", &other)),
    }
}

/// The `status` field (or `state`), normalized; `None` when absent or `null`,
/// an error when it is not a string.
fn take_status(m: &mut Map<String, Value>) -> Result<Option<String>> {
    match take_field(m, &["status", "state"]) {
        None => Ok(None),
        Some((_, Value::String(s))) => Ok(Some(normalize_status(&s))),
        Some((key, other)) => Err(wrong_type(key, "a string", &other)),
    }
}

/// The `evidence` field (or `verified_by`/`verification`), trimmed; `None`
/// when absent, `null` or blank, an error when it is not a string. A model
/// that answers with `true` has said nothing checkable, and treating it as
/// evidence would hand back the free tick the field exists to take away;
/// resending `CORRECTED_EVIDENCE_PLACEHOLDER` verbatim is the same free tick
/// with the instruction still in it, so it is refused by name.
fn take_evidence(m: &mut Map<String, Value>) -> Result<Option<String>> {
    match take_field(m, &["evidence", "verified_by", "verification"]) {
        None => Ok(None),
        Some((_, Value::String(s))) => {
            let s = s.trim().to_string();
            if s == CORRECTED_EVIDENCE_PLACEHOLDER {
                bail!(
                    "replace `{CORRECTED_EVIDENCE_PLACEHOLDER}` with the check you actually ran \
                     and what it reported"
                );
            }
            Ok(Some(s).filter(|s| !s.is_empty()))
        }
        Some((key, other)) => Err(wrong_type(key, "a string", &other)),
    }
}

/// The placeholder the corrected call puts in `evidence`: what the model must
/// replace with the check it actually ran and what that reported.
const CORRECTED_EVIDENCE_PLACEHOLDER: &str = "<check you ran and what it reported>";

/// The error owed when a call moves items to `completed` without saying how
/// they were verified, or `None` when every new completion carries its
/// evidence.
///
/// Scoped to items *newly* completed (by id): an item already `completed`
/// before the call needs nothing new to stay so. `cancelled` is exempt —
/// abandoning work is not a claim that it was done.
///
/// Besides naming every offender, the message carries the corrected call for
/// the first one — built with `json!`, so a `content` full of quotes still
/// yields valid JSON — because a refusal that only names the rule gets the
/// same call resent unchanged until the repeat guard trips.
fn unevidenced_completions(prior: &[TodoItem], next: &[TodoItem], call: Call) -> Option<String> {
    let was_completed = |id: u64| prior.iter().any(|p| p.id == id && p.status == "completed");
    let offenders: Vec<&TodoItem> = next
        .iter()
        .filter(|t| t.status == "completed" && t.evidence.is_none() && !was_completed(t.id))
        .collect();
    let first = *offenders.first()?;
    let listed: Vec<String> = offenders
        .iter()
        .map(|t| format!("#{} `{}`", t.id, t.content))
        .collect();
    let corrected = match call {
        Call::Update => json!({
            "updates": [{
                "id": first.id,
                "status": "completed",
                "evidence": CORRECTED_EVIDENCE_PLACEHOLDER,
            }],
        }),
        Call::Create => json!({
            "items": [{
                "content": first.content,
                "status": "completed",
                "evidence": CORRECTED_EVIDENCE_PLACEHOLDER,
            }],
        }),
    };
    let tool = match call {
        Call::Update => "todo_update",
        Call::Create => "todo_create",
    };
    let corrected_line = if offenders.len() == 1 {
        format!("Corrected `{tool}` call (keep any other fields from your call):")
    } else {
        format!(
            "Corrected `{tool}` call for the first item (do the same for the rest, keeping any \
             other fields from your call):"
        )
    };
    Some(format!(
        "cannot mark {kind} completed without `evidence`: {listed}\n\
         Give each newly completed item an `evidence` string naming the check you ran and what it \
         reported (e.g. \"cargo test -p hrdr-tools: 155 passed\"). If you have not run it yet, run \
         it now and send the change again — leave the item `in_progress` until you have.\n\
         {corrected_line}\n{corrected}",
        kind = if offenders.len() == 1 {
            "an item"
        } else {
            "items"
        },
        listed = listed.join(", "),
    ))
}

/// Whether `task` is something a todo can wait on while it runs: a background
/// `shell` command, a watch — one-shot or repeating — or an `agent` sub-agent,
/// not yet finished or cancelled. A repeating watch stays running, but each run
/// reports back and wakes the agent to the item, so the link is a wait, not a
/// lost cause. The user's own `!command` is not, since its end never reaches
/// the model.
fn task_can_be_waited_on(task: &crate::BackgroundTask) -> bool {
    matches!(
        task.kind,
        crate::BackgroundKind::Command | crate::BackgroundKind::Task
    ) && task.user_command.is_none()
        && !task.done
        && !task.cancelled
}

/// Whether `item` is blocked on a background `shell` command, watch or `agent`
/// sub-agent that is still running. A link to a finished, cancelled, or
/// unknown task is inert.
pub fn waits_on_running_watch(item: &TodoItem, tasks: &[crate::BackgroundTask]) -> bool {
    item.waits_on.is_some_and(|watch| {
        tasks
            .iter()
            .any(|task| task.id == watch && task_can_be_waited_on(task))
    })
}

/// The first loop found among links between todos, as the ids in order, or
/// `None` when there is none. A link to an id not in the list ends the walk.
fn todo_cycle(items: &[TodoItem]) -> Option<Vec<u64>> {
    let by_id: HashMap<u64, &TodoItem> = items.iter().map(|t| (t.id, t)).collect();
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
                .and_then(|t| t.waits_on)
                .filter(|next| *next != id && by_id.contains_key(next));
        }
    }
    None
}

/// Whether `item` is waiting rather than neglected: on a running task, or on
/// another todo that is still pending or in progress. Callers pass the current
/// list so a chain of items is exempt from the turn-end nudge until its
/// prerequisite is done.
pub fn todo_is_blocked(
    item: &TodoItem,
    tasks: &[crate::BackgroundTask],
    todos: &[TodoItem],
) -> bool {
    waits_on_running_watch(item, tasks)
        || item.waits_on.is_some_and(|id| {
            id != item.id && todos.iter().any(|other| other.id == id && is_open(other))
        })
}

/// What the task the open items wait on is doing, for [`watch_dependents_note`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitState {
    /// The task has ended — met, failed, timed out, cancelled or stopped — so
    /// the link is inert and the item is no longer waiting.
    Ended,
    /// One run of the repeating watch `id` just reported and the watch is
    /// still listening, so the link stands and the report may have made the
    /// item actionable.
    StillListening,
}

/// The note naming the open TODO items that wait on task `id`, or `None` when
/// nothing waits on it. What it asks depends on `state`: an ended task leaves
/// those items unblocked, so each one is to be finished, changed or cancelled
/// with its `waits_on` cleared; a watch that just reported a run is still
/// listening — the same report says so (`deliver_watch_run`'s footline) — so
/// each item is reassessed now and keeps its link while it still waits on it.
pub fn watch_dependents_note(todos: &[TodoItem], id: u64, state: WaitState) -> Option<String> {
    let waiting: Vec<String> = todos
        .iter()
        .filter(|t| t.waits_on == Some(id) && is_open(t))
        .map(|t| format!("#{} {}", t.id, t.content))
        .collect();
    if waiting.is_empty() {
        return None;
    }
    let items = waiting.join("\n");
    Some(match state {
        WaitState::Ended => format!(
            "\n\n[TODO items waiting on #{id}, which has ended — reassess each now with \
             `todo_update`: finish it, change it, or cancel it, and clear its `waits_on`:\n{items}]"
        ),
        WaitState::StillListening => format!(
            "\n\n[TODO items waiting on #{id}, which just reported a run and is still listening — \
             reassess each now with `todo_update`: the report may have made it actionable, so \
             finish it, change it, or cancel it; keep its `waits_on` while it still waits on \
             #{id}:\n{items}]"
        ),
    })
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
        return "(no todos)".to_string();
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
        if let Some(target) = t.waits_on {
            out.push_str(&format!(" (waits on #{target})"));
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

    fn item(id: u64, content: &str, status: &str) -> TodoItem {
        TodoItem {
            content: content.to_string(),
            id,
            status: status.to_string(),
            evidence: None,
            waits_on: None,
        }
    }

    fn task(id: u64, kind: crate::BackgroundKind, done: bool) -> crate::BackgroundTask {
        crate::BackgroundTask {
            id,
            kind,
            done,
            ..Default::default()
        }
    }

    /// A context holding `todos`, with the session counter past every id in
    /// them, as it is in a real session.
    fn ctx_with(todos: Vec<TodoItem>) -> ToolContext {
        let ctx = ToolContext::new(".");
        ctx.ids
            .seed_above(todos.iter().map(|t| t.id).max().unwrap_or(0));
        *ctx.todos.lock().unwrap() = todos;
        ctx
    }

    async fn create(ctx: &ToolContext, items: Value) -> Result<String> {
        TodoCreateTool.execute(json!({ "items": items }), ctx).await
    }

    async fn update(ctx: &ToolContext, updates: Value) -> Result<String> {
        TodoUpdateTool
            .execute(json!({ "updates": updates }), ctx)
            .await
    }

    fn stored(ctx: &ToolContext) -> Vec<TodoItem> {
        ctx.todos.lock().unwrap().clone()
    }

    /// The defect the three tools exist for: one call naming one item must not
    /// drop, reword or re-status any other.
    #[tokio::test]
    async fn an_update_leaves_every_item_it_does_not_name_as_it_was() {
        let ctx = ctx_with(vec![
            item(3, "write the fix", "in_progress"),
            TodoItem {
                waits_on: Some(3),
                ..item(4, "add a test", "pending")
            },
            TodoItem {
                evidence: Some("cargo test: 3 passed".into()),
                ..item(5, "reproduce it", "completed")
            },
        ]);
        let before = stored(&ctx);
        update(
            &ctx,
            json!([{"id": 3, "status": "completed", "evidence": "cargo test: 4 passed"}]),
        )
        .await
        .unwrap();
        let after = stored(&ctx);
        assert_eq!(after.len(), before.len(), "nothing dropped: {after:?}");
        assert_eq!(after[0].status, "completed");
        for (b, a) in before.iter().zip(&after).skip(1) {
            assert_eq!(
                (&a.content, a.id, &a.status, &a.evidence, a.waits_on),
                (&b.content, b.id, &b.status, &b.evidence, b.waits_on),
                "an unnamed item changed"
            );
        }
    }

    #[tokio::test]
    async fn an_update_that_leaves_out_content_keeps_the_stored_text() {
        let ctx = ctx_with(vec![item(7, "multi\nline\ttask", "pending")]);
        update(&ctx, json!([{"id": 7, "status": "in_progress"}]))
            .await
            .unwrap();
        let todo = &stored(&ctx)[0];
        assert_eq!(todo.content, "multi\nline\ttask");
        assert_eq!(todo.status, "in_progress");

        update(&ctx, json!([{"id": "#7", "content": "reworded"}]))
            .await
            .unwrap();
        let todo = &stored(&ctx)[0];
        assert_eq!(todo.content, "reworded");
        assert_eq!(
            todo.status, "in_progress",
            "a content change keeps the status"
        );
    }

    /// One bad change refuses the call, and the good changes beside it do not
    /// land either.
    #[tokio::test]
    async fn an_update_with_one_invalid_change_changes_nothing() {
        let ctx = ctx_with(vec![
            item(1, "first", "in_progress"),
            item(2, "second", "pending"),
        ]);
        let before = format!("{:?}", stored(&ctx));
        for (updates, why, says) in [
            (
                json!([{"id": 2, "content": "renamed"}, {"id": 99, "status": "cancelled"}]),
                "an unknown id",
                "no todo #99",
            ),
            (
                json!([{"id": 2, "content": "renamed"}, {"id": 1, "status": "completed"}]),
                "a completion without evidence",
                "without `evidence`",
            ),
            (
                json!([{"id": 2, "content": "renamed"}, {"id": 2, "status": "cancelled"}]),
                "an item named twice",
                "named twice",
            ),
            (
                json!([{"id": 1, "waits_on": 2}, {"id": 2, "waits_on": 1}]),
                "a waiting loop",
                "loop",
            ),
            (
                json!([{"id": 2, "waits_on": 2}]),
                "a self-link",
                "waits on itself",
            ),
            (
                json!([{"id": 2, "status": "cancelled", "waits_on": 1}]),
                "a link on a finished item",
                "only pending or in_progress items can wait",
            ),
        ] {
            let err = format!("{:#}", update(&ctx, updates).await.unwrap_err());
            assert!(err.contains(says), "{why}: {err}");
            assert_eq!(
                format!("{:?}", stored(&ctx)),
                before,
                "{why} changed the list"
            );
        }
        // The unknown-id refusal lists the ids there are.
        let err = format!(
            "{:#}",
            update(&ctx, json!([{"id": 99, "status": "cancelled"}]))
                .await
                .unwrap_err()
        );
        assert!(err.contains("#1, #2"), "{err}");
    }

    #[tokio::test]
    async fn a_create_with_one_invalid_item_adds_nothing() {
        let ctx = ctx_with(vec![item(1, "kept", "in_progress")]);
        for items in [
            json!([{"content": "fine"}, {"content": "done", "status": "completed"}]),
            json!([{"content": "fine"}, {"status": "pending"}]),
        ] {
            assert!(create(&ctx, items.clone()).await.is_err(), "{items}");
            assert_eq!(stored(&ctx).len(), 1, "{items} added something");
        }
    }

    /// A link to a task that has finished is not worth refusing the call over:
    /// the change lands, the link does not, and the result says why.
    #[tokio::test]
    async fn a_link_to_a_finished_task_is_dropped_with_a_note() {
        let ctx = ctx_with(vec![item(1, "deploy", "in_progress")]);
        let finished = ctx.ids.next();
        ctx.background_tasks.lock().unwrap().push(task(
            finished,
            crate::BackgroundKind::Command,
            true,
        ));

        let out = update(
            &ctx,
            json!([{"id": 1, "content": "deploy, then check", "waits_on": finished}]),
        )
        .await
        .expect("a stale link does not refuse the call");
        assert!(
            out.contains(&format!("dropped #1's `waits_on` #{finished}")),
            "{out}"
        );
        let todo = &stored(&ctx)[0];
        assert_eq!(todo.content, "deploy, then check", "the rest landed");
        assert_eq!(todo.waits_on, None, "the stale link did not");

        // On create too, and for an id the session handed out whose task has
        // since been pruned from the list.
        let pruned = ctx.ids.next();
        let out = create(&ctx, json!([{"content": "verify", "waits_on": pruned}]))
            .await
            .unwrap();
        assert!(out.contains(&format!("`waits_on` #{pruned}")), "{out}");
        assert_eq!(stored(&ctx)[1].waits_on, None);
    }

    /// An id above anything the session has given out cannot be a finished
    /// task, so it is refused. (A small list position is usually at or below
    /// the counter: that is dropped as gone, or refused when it names a live
    /// non-waitable thing.)
    #[tokio::test]
    async fn a_link_to_an_id_never_given_out_is_refused() {
        let ctx = ctx_with(vec![item(1, "deploy", "pending")]);
        let err = format!(
            "{:#}",
            update(&ctx, json!([{"id": 1, "waits_on": 500}]))
                .await
                .unwrap_err()
        );
        assert!(err.contains("never gave out"), "{err}");
    }

    #[tokio::test]
    async fn waits_on_todo_is_refused_naming_waits_on() {
        let ctx = ctx_with(vec![item(1, "first", "pending")]);
        for err in [
            create(&ctx, json!([{"content": "b", "waits_on_todo": 1}]))
                .await
                .unwrap_err(),
            update(&ctx, json!([{"id": 1, "waits_on_todo": 1}]))
                .await
                .unwrap_err(),
        ] {
            let err = format!("{err:#}");
            assert!(err.contains("`waits_on_todo` is gone"), "{err}");
            assert!(err.contains("as `waits_on`"), "{err}");
        }
        assert_eq!(stored(&ctx).len(), 1);
    }

    #[tokio::test]
    async fn create_returns_the_new_ids_from_the_session_counter() {
        let ctx = ctx_with(vec![item(4, "existing", "pending")]);
        ctx.ids.seed_above(9);
        let out = create(
            &ctx,
            json!([{"content": "one"}, {"content": "two", "status": "in_progress"}]),
        )
        .await
        .unwrap();
        assert!(out.starts_with("Created #10, #11.\n"), "{out}");
        let ids: Vec<u64> = stored(&ctx).iter().map(|t| t.id).collect();
        assert_eq!(ids, [4, 10, 11], "appended after what was there");
    }

    /// Whatever the call, the model sees the whole list it is working from.
    #[tokio::test]
    async fn every_result_echoes_the_whole_list() {
        let ctx = ctx_with(vec![
            item(1, "first", "in_progress"),
            item(2, "second", "pending"),
        ]);
        let created = create(&ctx, json!([{"content": "third"}])).await.unwrap();
        let updated = update(&ctx, json!([{"id": 2, "content": "second, reworded"}]))
            .await
            .unwrap();
        let listed = TodoListTool.execute(json!({}), &ctx).await.unwrap();
        for out in [&created, &updated, &listed] {
            assert!(out.contains("#1 ⠋ first"), "{out}");
            assert!(out.contains("#2   second"), "{out}");
            assert!(out.contains("third"), "{out}");
        }
        assert!(updated.contains("#2   second, reworded"), "{updated}");
        assert_eq!(
            TodoListTool
                .execute(json!({}), &ToolContext::new("."))
                .await
                .unwrap(),
            "(no todos)"
        );
    }

    #[tokio::test]
    async fn the_marks_render_and_evidence_is_echoed_under_its_completion() {
        let ctx = ctx_with(vec![]);
        let out = create(
            &ctx,
            json!([
                {"content": "pending task"},
                {"content": "active task", "status": "in_progress"},
                {"content": "done task", "status": "completed", "evidence": "ran it"},
                {"content": "stopped task", "status": "cancelled"}
            ]),
        )
        .await
        .unwrap();
        assert!(out.contains("  pending task"), "{out}");
        assert!(out.contains("⠋ active task"), "{out}");
        assert!(out.contains("✓ done task\n    ↳ ran it"), "{out}");
        assert!(out.contains("✗ stopped task"), "{out}");
        // Only a completion shows it: in-progress "evidence" is a claim about
        // work that is not finished.
        assert!(
            !render_todos(&[TodoItem {
                evidence: Some("half a run".into()),
                ..item(1, "x", "in_progress")
            }])
            .contains("↳")
        );
    }

    #[tokio::test]
    async fn completing_needs_evidence_and_a_yes_is_not_evidence() {
        // A blank or `null` evidence is no evidence; `true` or `1` is not even
        // a string, and is refused as the wrong type.
        for (junk, says) in [
            (json!("   "), "#1 `fix it`"),
            (json!(null), "#1 `fix it`"),
            (
                json!(true),
                "`evidence` must be a string, got a boolean: true",
            ),
            (json!(1), "`evidence` must be a string, got a number: 1"),
        ] {
            let ctx = ctx_with(vec![item(1, "fix it", "in_progress")]);
            let err = update(&ctx, json!([{"id": 1, "status": "done", "evidence": junk}]))
                .await
                .unwrap_err();
            assert!(format!("{err:#}").contains(says), "{junk}: {err:#}");
            assert_eq!(stored(&ctx)[0].status, "in_progress");
        }
        let ctx = ctx_with(vec![item(1, "fix it", "in_progress")]);
        update(
            &ctx,
            json!([{"id": 1, "status": "completed", "evidence": "ran it"}]),
        )
        .await
        .unwrap();
        // Already completed: rewording it needs nothing new…
        update(&ctx, json!([{"id": 1, "content": "fixed it"}]))
            .await
            .unwrap();
        // …but reopening takes the evidence back, so completing again needs it.
        update(&ctx, json!([{"id": 1, "status": "in_progress"}]))
            .await
            .unwrap();
        assert!(
            update(&ctx, json!([{"id": 1, "status": "completed"}]))
                .await
                .is_err()
        );
        // Cancelling is not a claim the work was done.
        update(&ctx, json!([{"id": 1, "status": "cancelled"}]))
            .await
            .unwrap();
    }

    /// The corrected-call JSON line the missing-`evidence` refusal embeds,
    /// parsed: a refusal whose example is not valid JSON teaches nothing.
    fn corrected_call(err: &str) -> Value {
        let line = err
            .lines()
            .find(|l| l.starts_with('{'))
            .unwrap_or_else(|| panic!("no corrected JSON call in: {err}"));
        line.parse()
            .unwrap_or_else(|e| panic!("the corrected call is not valid JSON ({e}): {line}"))
    }

    /// A refusal that only restates the rule gets the same call resent until
    /// the repeat guard trips, so the error carries a corrected `todo_update`
    /// call naming the first offending item.
    #[tokio::test]
    async fn a_completion_without_evidence_shows_the_corrected_update_call() {
        let ctx = ctx_with(vec![
            item(3, "first task", "pending"),
            item(4, "second task", "pending"),
        ]);
        let err = format!(
            "{:#}",
            update(
                &ctx,
                json!([
                    {"id": 3, "status": "completed"},
                    {"id": 4, "status": "completed"},
                ]),
            )
            .await
            .unwrap_err()
        );
        assert!(err.contains("#3 `first task`, #4 `second task`"), "{err}");
        assert!(
            err.contains(
                "Corrected `todo_update` call for the first item (do the same for the rest, \
                 keeping any other fields from your call):"
            ),
            "{err}"
        );
        let corrected = corrected_call(&err);
        assert_eq!(corrected["updates"][0]["id"], json!(3), "{err}");
        assert_eq!(
            corrected["updates"][0]["status"],
            json!("completed"),
            "{err}"
        );
        let evidence = corrected["updates"][0]["evidence"]
            .as_str()
            .unwrap_or_else(|| panic!("evidence is a string: {err}"));
        assert_eq!(evidence, CORRECTED_EVIDENCE_PLACEHOLDER, "{err}");
        assert_eq!(stored(&ctx).len(), 2, "the refused call changed nothing");
        assert!(stored(&ctx).iter().all(|t| t.status == "pending"), "{err}");
    }

    /// The same corrected call for `todo_create`, keyed on `content` — built
    /// with `json!` so quotes in the content stay valid JSON.
    #[tokio::test]
    async fn a_create_completion_without_evidence_shows_the_corrected_create_call() {
        let ctx = ctx_with(vec![]);
        let content = "ship \"the fix\" and say so";
        let err = format!(
            "{:#}",
            create(
                &ctx,
                json!([
                    {"content": content, "status": "completed"},
                    {"content": "left pending", "status": "pending"},
                ]),
            )
            .await
            .unwrap_err()
        );
        assert!(err.contains(&format!("#1 `{content}`")), "{err}");
        assert!(
            err.contains("Corrected `todo_create` call (keep any other fields from your call):"),
            "{err}"
        );
        assert!(!err.contains("do the same for the rest"), "{err}");
        let corrected = corrected_call(&err);
        assert_eq!(corrected["items"][0]["content"], json!(content), "{err}");
        assert_eq!(corrected["items"][0]["status"], json!("completed"), "{err}");
        let evidence = corrected["items"][0]["evidence"]
            .as_str()
            .unwrap_or_else(|| panic!("evidence is a string: {err}"));
        assert_eq!(evidence, CORRECTED_EVIDENCE_PLACEHOLDER, "{err}");
        assert!(stored(&ctx).is_empty(), "the refused call changed nothing");
    }

    /// The corrected call's placeholder is the instruction to replace it, not
    /// evidence: a model that resends the example verbatim is refused, and
    /// the stored list is left exactly as it was.
    #[tokio::test]
    async fn resending_the_corrected_placeholder_as_evidence_is_refused() {
        let wants = "replace `<check you ran and what it reported>` with the check you actually \
                     ran and what it reported";
        let ctx = ctx_with(vec![item(5, "fix it", "in_progress")]);
        let err = format!(
            "{:#}",
            update(
                &ctx,
                json!([
                    {"id": 5, "status": "completed", "evidence": CORRECTED_EVIDENCE_PLACEHOLDER},
                ]),
            )
            .await
            .unwrap_err()
        );
        assert!(err.contains(wants), "{err}");
        assert_eq!(stored(&ctx)[0].status, "in_progress", "{err}");

        let ctx = ctx_with(vec![]);
        let err = format!(
            "{:#}",
            create(
                &ctx,
                json!([
                    {"content": "ship it", "status": "completed",
                     "evidence": format!("  {CORRECTED_EVIDENCE_PLACEHOLDER}  ")},
                ]),
            )
            .await
            .unwrap_err()
        );
        assert!(err.contains(wants), "{err}");
        assert!(stored(&ctx).is_empty(), "the refused call changed nothing");
    }

    /// Smaller models echo the schema into the value, rename the wrapper, send
    /// one object instead of a list, or JSON-encode the list into a string.
    #[tokio::test]
    async fn the_list_argument_is_read_forgivingly() {
        let one = json!({"content": "a", "status": "doing"});
        for args in [
            json!({"items": [one]}),
            json!({"items": {"items": [one]}}),
            json!({"todos": [one]}),
            json!({"tasks": [one]}),
            json!({"items": one}),
            json!({"items": serde_json::to_string(&json!([one])).unwrap()}),
            json!([one]),
        ] {
            let ctx = ctx_with(vec![]);
            TodoCreateTool
                .execute(args.clone(), &ctx)
                .await
                .unwrap_or_else(|e| panic!("{args}: {e:#}"));
            let todos = stored(&ctx);
            assert_eq!(
                (
                    todos.len(),
                    todos[0].content.as_str(),
                    todos[0].status.as_str()
                ),
                (1, "a", "in_progress"),
                "{args}"
            );
        }
        let ctx = ctx_with(vec![]);
        assert!(
            TodoCreateTool
                .execute(json!({"items": "not a list"}), &ctx)
                .await
                .is_err()
        );
    }

    #[test]
    fn statuses_and_content_aliases_are_normalized() {
        for (status, want) in [
            ("DONE", "completed"),
            ("doing", "in_progress"),
            ("canceled", "cancelled"),
            ("wat", "pending"),
        ] {
            assert_eq!(normalize_status(status), want, "{status}");
        }
        let parsed = parse_new_item(json!({"title": "w", "state": "wip"})).unwrap();
        assert_eq!(
            (parsed.content.as_str(), parsed.status.as_str()),
            ("w", "in_progress")
        );
        assert_eq!(
            parse_new_item(json!({"text": "z"})).unwrap().status,
            "pending"
        );
    }

    /// Zero in every spelling is no link: create stores none, update clears the
    /// one there, and neither reports a dropped link. Completing an item with it
    /// works.
    #[tokio::test]
    async fn a_waits_on_of_zero_names_nothing() {
        // Create: no link, no dropped-note, nothing refused.
        for form in [json!(0), json!("0"), json!("#0"), json!("task#0")] {
            let ctx = ctx_with(vec![]);
            let out = create(
                &ctx,
                json!([{"content": "add a test", "waits_on": form, "evidence": ""}]),
            )
            .await
            .unwrap_or_else(|e| panic!("create with waits_on {form}: {e:#}"));
            assert_eq!(stored(&ctx)[0].waits_on, None, "{form}");
            assert!(
                !out.contains("dropped"),
                "a waits_on of {form} is not a stale link to drop: {out}"
            );
        }

        // Update on an open item that already waits on something: 0 clears,
        // with no dropped-note either — it is not a stale link.
        for form in [json!(0), json!("0"), json!("#0"), json!("task#0")] {
            let ctx = ctx_with(vec![TodoItem {
                waits_on: Some(1),
                ..item(2, "add a test", "pending")
            }]);
            let out = update(&ctx, json!([{"id": 2, "waits_on": form}]))
                .await
                .unwrap_or_else(|e| panic!("update with waits_on {form}: {e:#}"));
            assert_eq!(stored(&ctx)[0].waits_on, None, "{form}");
            assert!(!out.contains("dropped"), "{form}: {out}");
        }

        // The defect seen live: the completing call itself carries `waits_on: 0`.
        let ctx = ctx_with(vec![]);
        let out = create(
            &ctx,
            json!([{"content": "reproduce it", "waits_on": 0, "status": "in_progress"}]),
        )
        .await
        .unwrap_or_else(|e| panic!("create for completion: {e:#}"));
        let id = out
            .lines()
            .next()
            .and_then(|l| l.strip_prefix("Created #"))
            .and_then(|s| s.strip_suffix('.'))
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or_else(|| panic!("no single id in: {out}"));
        update(
            &ctx,
            json!([{
                "id": id,
                "status": "completed",
                "evidence": "cargo test: 3 passed",
                "waits_on": 0,
            }]),
        )
        .await
        .unwrap_or_else(|e| panic!("complete with waits_on 0: {e:#}"));
        let done = &stored(&ctx)[0];
        assert_eq!(done.status, "completed");
        assert_eq!(done.waits_on, None);
    }

    /// `"26"`, `"#26"` and `26` all name item or task 26 in every field that
    /// takes an id: the update's `id` and `waits_on`.
    #[tokio::test]
    async fn every_todo_id_field_takes_a_number_or_a_string_holding_one() {
        for form in [json!(26), json!("26"), json!("#26"), json!("task#26")] {
            let ctx = ctx_with(vec![item(26, "write the fix", "pending")]);
            ctx.background_tasks.lock().unwrap().push(task(
                30,
                crate::BackgroundKind::Command,
                false,
            ));
            ctx.ids.seed_above(30);
            update(&ctx, json!([{"id": form, "status": "in_progress"}]))
                .await
                .unwrap_or_else(|e| panic!("{form}: {e:#}"));
            create(&ctx, json!([{"content": "add a test", "waits_on": form}]))
                .await
                .unwrap_or_else(|e| panic!("{form}: {e:#}"));
            let todos = stored(&ctx);
            assert_eq!(todos[0].status, "in_progress", "{form}");
            assert_eq!(todos[1].waits_on, Some(26), "{form} links the item");
        }
        let ctx = ctx_with(vec![item(1, "a", "pending")]);
        let err = format!(
            "{:#}",
            update(&ctx, json!([{"id": 1, "waits_on": "soon"}]))
                .await
                .unwrap_err()
        );
        assert!(
            err.contains("`waits_on`: expected an id") && err.contains("a string: \"soon\""),
            "{err}"
        );
    }

    /// The user's own `!command` never reports to the model, so a todo linked
    /// to it would stay blocked with nothing to wake on.
    #[test]
    fn a_users_command_cannot_be_waited_on() {
        let mut mine = task(50, crate::BackgroundKind::Command, false);
        mine.user_command = Some("npm run dev".to_string());
        let mut todo = item(1, "wait for the server", "pending");
        todo.waits_on = Some(50);
        assert!(!waits_on_running_watch(&todo, &[mine]));
    }

    /// `waits_on` takes a running background command or sub-agent, or a todo;
    /// a link to a task that has finished is dropped with a note.
    #[tokio::test]
    async fn waits_on_names_a_running_task_or_a_todo() {
        use crate::BackgroundKind::{
            Command,
            Task,
        };
        let ctx = ctx_with(vec![item(1, "prerequisite", "in_progress")]);
        ctx.background_tasks.lock().unwrap().extend([
            task(50, Command, false),
            task(51, Task, false),
            task(52, Command, true),
        ]);
        ctx.ids.seed_above(52);
        let out = create(
            &ctx,
            json!([
                {"content": "wait for build", "waits_on": 50},
                {"content": "wait for subagent", "waits_on": 51},
                {"content": "wait for the prerequisite", "waits_on": 1},
                {"content": "wait for a finished build", "waits_on": 52}
            ]),
        )
        .await
        .unwrap();
        let todos = stored(&ctx);
        let links: Vec<Option<u64>> = todos[1..].iter().map(|t| t.waits_on).collect();
        assert_eq!(links, [Some(50), Some(51), Some(1), None], "{out}");
        assert!(out.contains("wait for build (waits on #50)"), "{out}");
        let dropped_from = todos[4].id;
        assert!(
            out.contains(&format!(
                "Note: dropped #{dropped_from}'s `waits_on` #52 — it is gone (a task that has \
                 finished"
            )),
            "{out}"
        );

        let tasks = ctx.background_tasks.lock().unwrap().clone();
        assert!(todo_is_blocked(&todos[1], &tasks, &todos));
        assert!(
            todo_is_blocked(&todos[3], &tasks, &todos),
            "an open todo blocks"
        );
        assert!(!todo_is_blocked(&todos[0], &tasks, &todos));
        let mut done = todos.clone();
        done[0].status = "completed".into();
        assert!(
            !todo_is_blocked(&done[3], &tasks, &done),
            "a finished prerequisite stops blocking"
        );
        let mut ended = tasks.clone();
        ended[0].done = true;
        assert!(
            !todo_is_blocked(&todos[1], &ended, &todos),
            "an ended task is inert"
        );
    }

    /// A live detached tool call is not gone, so a link to one is not dropped
    /// as stale: it is refused, saying what the id names.
    #[tokio::test]
    async fn a_link_to_something_live_that_cannot_block_is_refused_naming_it() {
        use crate::BackgroundKind::Tool;
        let ctx = ctx_with(vec![item(1, "deploy", "pending")]);
        ctx.background_tasks
            .lock()
            .unwrap()
            .push(task(52, Tool, false));
        ctx.ids.seed_above(52);
        let err = format!(
            "{:#}",
            update(&ctx, json!([{"id": 1, "waits_on": 52}]))
                .await
                .unwrap_err()
        );
        assert!(
            err.contains(
                "waits on #52, which is a running detached tool call, not a todo or a running \
                 `shell` command or `agent`"
            ),
            "{err}"
        );
        assert_eq!(stored(&ctx)[0].waits_on, None);
    }

    /// A repeating watch stays running, but each run reports back and wakes the
    /// agent, so an item waiting on one is waiting, not neglected: the link
    /// stands and counts as blocked.
    #[tokio::test]
    async fn a_link_to_a_repeating_watch_stands_and_blocked_counts_it() {
        let ctx = ctx_with(vec![item(1, "answer the message", "pending")]);
        let watch = ctx.ids.next();
        let row = crate::BackgroundTask {
            repeat: Some(crate::RepeatSpec::Command("listen".to_string())),
            ..task(watch, crate::BackgroundKind::Command, false)
        };
        ctx.background_tasks.lock().unwrap().push(row);
        let out = update(&ctx, json!([{"id": 1, "waits_on": watch}]))
            .await
            .unwrap_or_else(|e| panic!("link to watch #{watch}: {e:#}"));
        assert!(!out.contains("dropped"), "{out}");
        let todos = stored(&ctx);
        assert_eq!(todos[0].waits_on, Some(watch), "{out}");
        let tasks = ctx.background_tasks.lock().unwrap().clone();
        assert!(waits_on_running_watch(&todos[0], &tasks));
        assert!(todo_is_blocked(&todos[0], &tasks, &todos));
    }

    /// A finished item's old link is cleared before the loop check, so it
    /// cannot close a loop with an open item that waits on it.
    #[tokio::test]
    async fn a_finished_items_link_does_not_count_as_a_loop() {
        let ctx = ctx_with(vec![
            TodoItem {
                waits_on: Some(1),
                ..item(2, "prerequisite", "in_progress")
            },
            item(1, "dependent", "pending"),
        ]);
        update(
            &ctx,
            json!([
                {"id": 2, "status": "completed", "evidence": "cargo test: 3 passed"},
                {"id": 1, "waits_on": 2}
            ]),
        )
        .await
        .expect("a completed item waits on nothing");
        let todos = stored(&ctx);
        assert_eq!((todos[0].waits_on, todos[1].waits_on), (None, Some(2)));
    }

    /// Parallel slices and sub-agents leave several todo items genuinely active
    /// at once (owner, 2027-01-01), so `todo_create` adds as many `in_progress`
    /// items as the call gives, beside any already in progress.
    #[tokio::test]
    async fn create_accepts_several_in_progress_items() {
        let ctx = ctx_with(vec![item(3, "current", "in_progress")]);
        let out = create(
            &ctx,
            json!([
                {"content": "next", "status": "in_progress"},
                {"content": "after", "status": "in_progress"}
            ]),
        )
        .await
        .unwrap();
        assert!(out.contains("Created #4, #5."), "{out}");
        assert!(
            out.contains("#3 ⠋ current") && out.contains("#4 ⠋ next") && out.contains("#5 ⠋ after"),
            "every in_progress item is kept and echoed: {out}"
        );
        assert_eq!(
            stored(&ctx)
                .iter()
                .map(|t| t.status.clone())
                .collect::<Vec<_>>(),
            ["in_progress", "in_progress", "in_progress"]
        );

        // Two added to an empty list both stay in progress.
        let ctx = ctx_with(vec![]);
        create(
            &ctx,
            json!([
                {"content": "next", "status": "in_progress"},
                {"content": "after", "status": "in_progress"}
            ]),
        )
        .await
        .unwrap();
        assert_eq!(
            stored(&ctx)
                .iter()
                .map(|t| t.status.clone())
                .collect::<Vec<_>>(),
            ["in_progress", "in_progress"]
        );
    }

    /// `todo_update` leaves the prior `in_progress` item alone and marks a
    /// second one, and marks two more in one call.
    #[tokio::test]
    async fn update_accepts_several_in_progress_items() {
        let ctx = ctx_with(vec![
            item(1, "prior", "in_progress"),
            item(2, "second", "pending"),
            item(3, "third", "pending"),
            item(4, "fourth", "pending"),
        ]);
        let before = stored(&ctx)[0].clone();
        update(&ctx, json!([{"id": 2, "status": "in_progress"}]))
            .await
            .unwrap();
        let todos = stored(&ctx);
        assert_eq!(
            todos.iter().map(|t| t.status.as_str()).collect::<Vec<_>>(),
            ["in_progress", "in_progress", "pending", "pending"]
        );
        assert_eq!(
            (
                &todos[0].content,
                &todos[0].status,
                &todos[0].evidence,
                todos[0].waits_on
            ),
            (
                &before.content,
                &before.status,
                &before.evidence,
                before.waits_on
            ),
            "the prior in_progress item is left alone"
        );

        // Two pending items marked in one call beside the two already active.
        let out = update(
            &ctx,
            json!([
                {"id": 1, "content": "prior, reworded"},
                {"id": 3, "status": "in_progress"},
                {"id": 4, "status": "in_progress"}
            ]),
        )
        .await
        .unwrap();
        assert!(out.contains("#1 ⠋ prior, reworded"), "{out}");
        assert!(out.contains("#2 ⠋ second"), "{out}");
        assert!(out.contains("#3 ⠋ third"), "{out}");
        assert!(out.contains("#4 ⠋ fourth"), "{out}");
        assert_eq!(
            stored(&ctx)
                .iter()
                .map(|t| t.status.clone())
                .collect::<Vec<_>>(),
            ["in_progress", "in_progress", "in_progress", "in_progress"]
        );
    }

    /// A field sent with the wrong JSON type is refused, naming the field, the
    /// type it needs and the type it got — never read as absent, which made
    /// `{"status": 1}` look like an update that changes nothing.
    #[tokio::test]
    async fn a_field_of_the_wrong_type_is_refused_naming_it() {
        let ctx = ctx_with(vec![item(3, "fix it", "pending")]);
        for (change, says) in [
            (
                json!([{"id": 3, "status": 1}]),
                "`status` must be a string, got a number: 1",
            ),
            (
                json!([{"id": 3, "state": ["done"]}]),
                "`state` must be a string, got an array: [\"done\"]",
            ),
            (
                json!([{"id": 3, "content": 7}]),
                "`content` must be a non-empty string, got a number: 7",
            ),
            (
                json!([{"id": 3, "evidence": {"ran": "it"}}]),
                "`evidence` must be a string, got an object",
            ),
            (
                json!([{"id": 3, "waits_on": true}]),
                "`waits_on`: expected an id such as 26, \"26\" or \"#26\", got a boolean: true",
            ),
        ] {
            let err = format!("{:#}", update(&ctx, change.clone()).await.unwrap_err());
            assert!(err.contains(says), "{change}: {err}");
            assert!(!err.contains("changes nothing"), "{change}: {err}");
        }
        let err = format!(
            "{:#}",
            create(&ctx, json!([{"content": "x", "status": false}]))
                .await
                .unwrap_err()
        );
        assert!(
            err.contains("`status` must be a string, got a boolean: false"),
            "{err}"
        );
        assert_eq!(stored(&ctx).len(), 1, "nothing was added");
    }

    /// An update that names an item but no field it knows changes nothing, and
    /// says so rather than reporting success.
    #[tokio::test]
    async fn an_update_that_changes_nothing_is_refused_naming_the_fields() {
        let ctx = ctx_with(vec![item(3, "fix it", "pending")]);
        for (change, extra) in [
            (json!([{"id": 3}]), None),
            (
                json!([{"id": 3, "done": true}]),
                Some("(`done` is not a field)"),
            ),
            (
                json!([{"id": 3, "done": true, "finished": true}]),
                Some("(`done`, `finished` are not fields)"),
            ),
        ] {
            let err = format!("{:#}", update(&ctx, change.clone()).await.unwrap_err());
            assert!(
                err.contains("the update for #3 changes nothing"),
                "{change}: {err}"
            );
            assert!(
                err.contains("give `status`, `content`, `evidence` or `waits_on`"),
                "{err}"
            );
            if let Some(extra) = extra {
                assert!(err.contains(extra), "{err}");
            }
        }
    }

    /// Finishing an item clears its link: it waits on nothing any more.
    #[tokio::test]
    async fn a_finished_item_keeps_no_link() {
        let ctx = ctx_with(vec![
            item(1, "prerequisite", "in_progress"),
            TodoItem {
                waits_on: Some(1),
                ..item(2, "dependent", "pending")
            },
        ]);
        update(&ctx, json!([{"id": 2, "status": "cancelled"}]))
            .await
            .unwrap();
        assert_eq!(stored(&ctx)[1].waits_on, None);
        assert_eq!(stored(&ctx)[0].status, "in_progress");
    }

    #[test]
    fn only_open_items_waiting_on_an_ended_task_are_named() {
        let open = TodoItem {
            waits_on: Some(40),
            ..item(3, "confirm", "in_progress")
        };
        let closed = TodoItem {
            waits_on: Some(40),
            ..item(4, "old", "completed")
        };
        let note = watch_dependents_note(&[open, closed], 40, WaitState::Ended).unwrap();
        assert!(note.contains("#3 confirm"), "{note}");
        assert!(note.contains("`todo_update`"), "{note}");
        assert!(note.contains("has ended"), "{note}");
        assert!(note.contains("clear its `waits_on`"), "{note}");
        assert!(!note.contains("#4 old"), "{note}");
        assert!(watch_dependents_note(&[], 40, WaitState::Ended).is_none());
    }

    /// A run's report is not the watch's end: its note says the watch is still
    /// listening and keeps the link, matching the footline `deliver_watch_run`
    /// appends to the same message.
    #[test]
    fn a_watch_that_just_reported_keeps_the_link_its_dependents_name() {
        let open = TodoItem {
            waits_on: Some(81),
            ..item(3, "answer the message", "in_progress")
        };
        let note = watch_dependents_note(&[open], 81, WaitState::StillListening).unwrap();
        assert!(note.contains("#3 answer the message"), "{note}");
        assert!(note.contains("still listening"), "{note}");
        assert!(note.contains("keep its `waits_on`"), "{note}");
        assert!(!note.contains("has ended"), "{note}");
        assert!(!note.contains("clear"), "{note}");
    }
}
