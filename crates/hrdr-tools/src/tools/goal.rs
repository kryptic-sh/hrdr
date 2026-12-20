use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use serde_json::json;

use crate::{GoalItem, Tool, ToolContext};

// ---- goal ----

/// A longer-horizon objective the model sets for itself and is reminded of
/// while it stays pending — when it tries to end a turn without having resolved
/// it, and again mid-turn once the reminder timeout elapses. The list holds
/// **only the current goal**: `add` replaces whatever was set before, `pause`
/// sets the goal aside so it stops driving the goal reminders, `resume` returns
/// a paused goal to pending, `cancel` removes the goal, and `list` shows what is
/// left. Where the todo tools track the task list, a goal is the one standing
/// intention the harness nags about.
pub struct GoalTool;

#[async_trait]
impl Tool for GoalTool {
    fn name(&self) -> &'static str {
        "goal"
    }
    fn description(&self) -> &'static str {
        "Track the one long-horizon goal the model set for itself. Unlike the todo list \
         (`todo_create`/`todo_update`), a goal is a standing intention the harness reminds you \
         of when you try to end a turn without having resolved it. `op: add` sets the current goal and replaces any \
         earlier one, `op: pause` sets the goal with `id` aside without losing it (stops the \
         goal reminders until resumed), `op: resume` returns a paused goal with `id` to active \
         pending, `op: cancel` removes the goal with `id` (say why), and `op: list` shows the \
         current goal."
    }
    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "op": {
                    "type": "string",
                    "enum": ["add", "pause", "resume", "cancel", "list"],
                    "description": "add: set the current goal with `content`, replacing any \
                                    earlier one. pause: set the goal with `id` aside (stays in \
                                    the list, stops the goal reminders). resume: return a paused \
                                    goal with `id` to active pending. cancel: remove the goal \
                                    with `id` (achieved or abandoned — say why). list: show the \
                                    current goal."
                },
                "content": {
                    "type": "string",
                    "default": "",
                    "description": "The goal, for `op: add`."
                },
                "id": {
                    "type": "integer",
                    "default": 0,
                    "description": "The goal's `#N` id, for `op: pause`, `op: resume`, or \
                                    `op: cancel`. Ids come from the `list` output or the add \
                                    result."
                }
            },
            "required": ["op"]
        })
    }
    /// `read_only` here means what it means everywhere else in the registry:
    /// *does not mutate the working tree*. `goal` mutates a `Vec<GoalItem>`
    /// behind a mutex in the agent's own [`ToolContext`] — no file, no process,
    /// nothing outside this agent's memory, exactly like the todo tools.
    fn read_only(&self) -> bool {
        true
    }
    /// …but opt back out of concurrency, which `read_only` would otherwise
    /// imply. `add`, `pause`, `resume`, and `cancel` all mutate the same shared
    /// list, so two of them in one batch are order-sensitive — sequential keeps
    /// "the last call the model made is the list it gets", which is what the
    /// turn-end goal check then reads back.
    fn concurrent(&self) -> bool {
        false
    }
    async fn execute(&self, args: serde_json::Value, ctx: &ToolContext) -> Result<String> {
        let a: GoalArgs = crate::tool_args("goal", args)?;
        match a.op.as_str() {
            "add" => {
                let content = a
                    .content
                    .map(|content| crate::normalize_cron_goal_content(&content))
                    .filter(|content| !content.is_empty())
                    .ok_or_else(|| anyhow!("`goal` with `op: add` needs a non-empty `content`"))?;
                let mut goals = ctx
                    .goals
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                // One current goal: a new intention replaces whatever was set
                // before, so the nudge and the popup never carry a stale one.
                let replaced = goals.len();
                let id = ctx.ids.next();
                goals.clear();
                goals.push(GoalItem {
                    content,
                    id,
                    status: "pending".to_string(),
                });
                let replaced = if replaced == 0 {
                    String::new()
                } else {
                    format!(" (replaced {replaced} earlier)")
                };
                Ok(format!(
                    "goal #{id} set{replaced}: {}\n\n{}",
                    goals.last().unwrap().content,
                    render_goals(&goals)
                ))
            }
            "pause" => {
                let id =
                    a.id.ok_or_else(|| anyhow!("`goal` with `op: pause` needs an `id`"))?;
                let mut goals = ctx
                    .goals
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let Some(goal) = goals.iter_mut().find(|g| g.id == id) else {
                    bail!("no goal #{id}. Ids come from `goal`'s list output or an add result.");
                };
                if !goal.is_live() {
                    bail!("goal #{id} is cancelled and cannot be paused.");
                }
                let content = goal.content.clone();
                let was_paused = goal.is_paused();
                if !was_paused {
                    goal.status = "paused".to_string();
                }
                let rendered = render_goals(&goals);
                if was_paused {
                    Ok(format!(
                        "goal #{id} is already paused: {content}\n\n{rendered}"
                    ))
                } else {
                    Ok(format!("goal #{id} paused: {content}\n\n{rendered}"))
                }
            }
            "resume" => {
                let id =
                    a.id.ok_or_else(|| anyhow!("`goal` with `op: resume` needs an `id`"))?;
                let mut goals = ctx
                    .goals
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let Some(goal) = goals.iter_mut().find(|g| g.id == id) else {
                    bail!("no goal #{id}. Ids come from `goal`'s list output or an add result.");
                };
                if !goal.is_live() {
                    bail!("goal #{id} is cancelled and cannot be resumed.");
                }
                let content = goal.content.clone();
                let was_active = goal.is_active();
                if !was_active {
                    goal.status = "pending".to_string();
                }
                let rendered = render_goals(&goals);
                if was_active {
                    Ok(format!(
                        "goal #{id} is already active: {content}\n\n{rendered}"
                    ))
                } else {
                    Ok(format!("goal #{id} resumed: {content}\n\n{rendered}"))
                }
            }
            "cancel" => {
                let id =
                    a.id.ok_or_else(|| anyhow!("`goal` with `op: cancel` needs an `id`"))?;
                let mut goals = ctx
                    .goals
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let Some(index) = goals.iter().position(|g| g.id == id) else {
                    bail!("no goal #{id}. Ids come from `goal`'s list output or an add result.");
                };
                let goal = goals.remove(index);
                let rendered = render_goals(&goals);
                Ok(format!(
                    "goal #{id} cancelled: {}\n\n{rendered}",
                    goal.content
                ))
            }
            "list" => {
                let goals = ctx
                    .goals
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                Ok(render_goals(&goals))
            }
            other => {
                bail!(
                    "unknown goal op `{other}` — use `add`, `pause`, `resume`, `cancel`, or `list`"
                )
            }
        }
    }
}

#[derive(serde::Deserialize)]
struct GoalArgs {
    op: String,
    #[serde(default)]
    content: Option<String>,
    #[serde(default, deserialize_with = "crate::de_optional_id")]
    id: Option<u64>,
}

/// Render the goal list the way the todo tools render theirs — `#N` + status mark +
/// content — so the model reads ids back for pause, resume, or cancel.
fn render_goals(goals: &[GoalItem]) -> String {
    if goals.is_empty() {
        return "(no goals)".to_string();
    }
    let mut out = String::new();
    for g in goals {
        let mark = match g.status.as_str() {
            "cancelled" => "✗",
            "paused" => "⏸",
            _ => "○",
        };
        out.push_str(&format!("#{} {mark} {}\n", g.id, g.content));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool() -> GoalTool {
        GoalTool
    }

    #[tokio::test]
    async fn add_keeps_only_the_current_goal_and_ids_stay_increasing() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let out = tool()
            .execute(json!({"op": "add", "content": "ship the release"}), &ctx)
            .await
            .unwrap();
        assert!(out.contains("#1"), "{out}");
        assert!(!out.contains("replaced"), "{out}");
        let out = tool()
            .execute(json!({"op": "add", "content": "fix the CI"}), &ctx)
            .await
            .unwrap();
        assert!(out.contains("#2"), "{out}");
        assert!(out.contains("replaced 1 earlier"), "{out}");
        let goals = ctx.goals.lock().unwrap();
        assert_eq!(goals.len(), 1, "only the current goal survives: {goals:?}");
        assert_eq!(goals[0].id, 2);
        assert_eq!(goals[0].content, "fix the CI");
        assert_eq!(goals[0].status, "pending");
    }

    /// `"26"`, `"#26"` and `26` all name goal 26 for `pause`, `resume` and
    /// `cancel`.
    #[tokio::test]
    async fn a_goal_id_is_a_number_or_a_string_holding_one() {
        for form in [json!(26), json!("26"), json!("#26")] {
            let dir = tempfile::tempdir().unwrap();
            let ctx = ToolContext::new(dir.path());
            ctx.goals.lock().unwrap().push(GoalItem {
                content: "ship the release".to_string(),
                id: 26,
                status: "pending".to_string(),
            });
            for op in ["pause", "resume", "cancel"] {
                let out = tool()
                    .execute(json!({"op": op, "id": form}), &ctx)
                    .await
                    .unwrap_or_else(|e| panic!("{op} {form}: {e:#}"));
                assert!(out.starts_with("goal #26 "), "{op} {form}: {out}");
            }
            assert!(ctx.goals.lock().unwrap().is_empty(), "{form}: cancelled");
        }
        let error = format!(
            "{:#}",
            tool()
                .execute(
                    json!({"op": "cancel", "id": "soon"}),
                    &ToolContext::new(".")
                )
                .await
                .unwrap_err()
        );
        assert!(
            error.contains("args: id:") && error.contains("a string: \"soon\""),
            "a value that is not an id is echoed back: {error}"
        );
    }

    #[tokio::test]
    async fn add_requires_content() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let err = tool()
            .execute(json!({"op": "add"}), &ctx)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("content"), "{err}");
    }

    #[tokio::test]
    async fn add_normalizes_content_and_refuses_control_only_content() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let out = tool()
            .execute(
                json!({"op": "add", "content": " \u{1b}ship\r\n\tthe 日本語 release\u{85} "}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(out.contains("ship\n\tthe 日本語 release"), "{out}");
        assert!(
            !out.chars()
                .filter(|&c| !matches!(c, '\n' | '\t'))
                .any(char::is_control),
            "{out:?}"
        );
        assert_eq!(
            ctx.goals.lock().unwrap()[0].content,
            "ship\n\tthe 日本語 release"
        );

        let err = tool()
            .execute(
                json!({"op": "add", "content": "\u{1b}\r\u{1}\u{85}\u{9f}"}),
                &ctx,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("non-empty `content`"), "{err}");
    }

    #[tokio::test]
    async fn cancel_removes_the_named_goal() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        tool()
            .execute(json!({"op": "add", "content": "a"}), &ctx)
            .await
            .unwrap();
        tool()
            .execute(json!({"op": "add", "content": "b"}), &ctx)
            .await
            .unwrap();
        let out = tool()
            .execute(json!({"op": "cancel", "id": 2}), &ctx)
            .await
            .unwrap();
        assert!(out.contains("goal #2 cancelled"), "{out}");
        assert!(out.contains("(no goals)"), "{out}");
        assert!(ctx.goals.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn cancel_of_an_unknown_goal_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let err = tool()
            .execute(json!({"op": "cancel", "id": 9}), &ctx)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("no goal #9"), "{err}");
        tool()
            .execute(json!({"op": "add", "content": "a"}), &ctx)
            .await
            .unwrap();
        tool()
            .execute(json!({"op": "cancel", "id": 1}), &ctx)
            .await
            .unwrap();
        // A cancelled goal is removed, so a second cancel has nothing to find.
        let err = tool()
            .execute(json!({"op": "cancel", "id": 1}), &ctx)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("no goal #1"), "{err}");
    }

    /// The one status rule the panel, the popup, the nudge and `/goal clear`
    /// share: only `pending` drives the nudge; `paused` stays live but quiet,
    /// and a legacy `cancelled` item is a tombstone.
    #[test]
    fn is_active_means_pending_and_paused_is_live_but_quiet() {
        let pending = GoalItem {
            content: "keep releases green".to_string(),
            id: 1,
            status: "pending".to_string(),
        };
        assert!(pending.is_active());
        assert!(!pending.is_paused());
        assert!(pending.is_live());

        let paused = GoalItem {
            content: "on hold".to_string(),
            id: 2,
            status: "paused".to_string(),
        };
        assert!(!paused.is_active());
        assert!(paused.is_paused());
        assert!(paused.is_live());

        let cancelled = GoalItem {
            content: "old intention".to_string(),
            id: 3,
            status: "cancelled".to_string(),
        };
        assert!(!cancelled.is_active());
        assert!(!cancelled.is_paused());
        assert!(!cancelled.is_live());
    }

    #[tokio::test]
    async fn list_renders_the_current_goal_and_legacy_cancelled_marks() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let out = tool().execute(json!({"op": "list"}), &ctx).await.unwrap();
        assert!(out.contains("(no goals)"), "{out}");
        tool()
            .execute(json!({"op": "add", "content": "a"}), &ctx)
            .await
            .unwrap();
        tool()
            .execute(json!({"op": "add", "content": "b"}), &ctx)
            .await
            .unwrap();
        let out = tool().execute(json!({"op": "list"}), &ctx).await.unwrap();
        assert!(!out.contains("#1"), "{out}");
        assert!(out.contains("#2 ○ b"), "{out}");

        // Legacy sessions can still carry explicitly cancelled items; the
        // renderer marks them and paused goals so a resumed list reads honestly.
        let legacy = [
            GoalItem {
                content: "old".to_string(),
                id: 3,
                status: "cancelled".to_string(),
            },
            GoalItem {
                content: "on hold".to_string(),
                id: 5,
                status: "paused".to_string(),
            },
            GoalItem {
                content: "current".to_string(),
                id: 4,
                status: "pending".to_string(),
            },
        ];
        let rendered = render_goals(&legacy);
        assert!(rendered.contains("#3 ✗ old"), "{rendered}");
        assert!(rendered.contains("#5 ⏸ on hold"), "{rendered}");
    }

    #[tokio::test]
    async fn pause_transitions_pending_to_paused_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        tool()
            .execute(json!({"op": "add", "content": "ship the release"}), &ctx)
            .await
            .unwrap();

        let out = tool()
            .execute(json!({"op": "pause", "id": 1}), &ctx)
            .await
            .unwrap();
        assert!(out.contains("goal #1 paused: ship the release"), "{out}");
        assert!(out.contains("#1 ⏸ ship the release"), "{out}");
        {
            let goals = ctx.goals.lock().unwrap();
            assert_eq!(goals.len(), 1);
            assert!(goals[0].is_paused());
            assert!(!goals[0].is_active());
            assert!(goals[0].is_live());
        }

        // Pausing an already-paused goal is idempotent.
        let out = tool()
            .execute(json!({"op": "pause", "id": 1}), &ctx)
            .await
            .unwrap();
        assert!(
            out.contains("goal #1 is already paused: ship the release"),
            "{out}"
        );
        assert!(out.contains("#1 ⏸ ship the release"), "{out}");
        assert!(ctx.goals.lock().unwrap()[0].is_paused());
    }

    #[tokio::test]
    async fn pause_refuses_missing_id_unknown_id_and_cancelled_tombstone() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());

        let err = tool()
            .execute(json!({"op": "pause"}), &ctx)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("`goal` with `op: pause` needs an `id`"),
            "{err}"
        );

        let err = tool()
            .execute(json!({"op": "pause", "id": 9}), &ctx)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("no goal #9"), "{err}");

        ctx.goals.lock().unwrap().push(GoalItem {
            content: "legacy".to_string(),
            id: 3,
            status: "cancelled".to_string(),
        });
        let err = tool()
            .execute(json!({"op": "pause", "id": 3}), &ctx)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("cancelled"), "{err}");
        assert_eq!(ctx.goals.lock().unwrap()[0].status, "cancelled");
    }

    #[tokio::test]
    async fn resume_transitions_paused_to_pending_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        tool()
            .execute(json!({"op": "add", "content": "ship the release"}), &ctx)
            .await
            .unwrap();
        tool()
            .execute(json!({"op": "pause", "id": 1}), &ctx)
            .await
            .unwrap();

        let out = tool()
            .execute(json!({"op": "resume", "id": 1}), &ctx)
            .await
            .unwrap();
        assert!(out.contains("goal #1 resumed: ship the release"), "{out}");
        assert!(out.contains("#1 ○ ship the release"), "{out}");
        {
            let goals = ctx.goals.lock().unwrap();
            assert_eq!(goals.len(), 1);
            assert!(goals[0].is_active());
            assert!(!goals[0].is_paused());
        }

        // Resuming an already-pending goal is idempotent.
        let out = tool()
            .execute(json!({"op": "resume", "id": 1}), &ctx)
            .await
            .unwrap();
        assert!(
            out.contains("goal #1 is already active: ship the release"),
            "{out}"
        );
        assert!(out.contains("#1 ○ ship the release"), "{out}");
        assert!(ctx.goals.lock().unwrap()[0].is_active());
    }

    #[tokio::test]
    async fn resume_refuses_missing_id_unknown_id_and_cancelled_tombstone() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());

        let err = tool()
            .execute(json!({"op": "resume"}), &ctx)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("`goal` with `op: resume` needs an `id`"),
            "{err}"
        );

        let err = tool()
            .execute(json!({"op": "resume", "id": 9}), &ctx)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("no goal #9"), "{err}");

        ctx.goals.lock().unwrap().push(GoalItem {
            content: "legacy".to_string(),
            id: 3,
            status: "cancelled".to_string(),
        });
        let err = tool()
            .execute(json!({"op": "resume", "id": 3}), &ctx)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("cancelled"), "{err}");
        assert_eq!(ctx.goals.lock().unwrap()[0].status, "cancelled");
    }

    #[tokio::test]
    async fn cancel_removes_a_paused_goal_by_id() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        tool()
            .execute(json!({"op": "add", "content": "on hold"}), &ctx)
            .await
            .unwrap();
        tool()
            .execute(json!({"op": "pause", "id": 1}), &ctx)
            .await
            .unwrap();

        let out = tool()
            .execute(json!({"op": "cancel", "id": 1}), &ctx)
            .await
            .unwrap();
        assert!(out.contains("goal #1 cancelled: on hold"), "{out}");
        assert!(out.contains("(no goals)"), "{out}");
        assert!(ctx.goals.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn add_replaces_a_paused_goal() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        tool()
            .execute(json!({"op": "add", "content": "on hold"}), &ctx)
            .await
            .unwrap();
        tool()
            .execute(json!({"op": "pause", "id": 1}), &ctx)
            .await
            .unwrap();

        let out = tool()
            .execute(json!({"op": "add", "content": "new focus"}), &ctx)
            .await
            .unwrap();
        assert!(
            out.contains("goal #2 set (replaced 1 earlier): new focus"),
            "{out}"
        );
        assert!(out.contains("#2 ○ new focus"), "{out}");
        let goals = ctx.goals.lock().unwrap();
        assert_eq!(goals.len(), 1);
        assert_eq!(goals[0].id, 2);
        assert_eq!(goals[0].content, "new focus");
        assert!(goals[0].is_active());
    }
}
