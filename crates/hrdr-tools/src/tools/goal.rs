use anyhow::{
    Result,
    anyhow,
    bail,
};
use async_trait::async_trait;
use serde_json::{
    Value,
    json,
};

use crate::{
    Tool,
    ToolContext,
};

/// The session's one goal, set by `goal_set` — a longer-horizon objective the model
/// set for itself and is nudged about when it tries to end a turn without having
/// resolved it. Distinct from a TODO: a TODO is the current task list
/// (replace-whole-list, statuses including `in_progress`); a goal is the one
/// standing intention the harness reminds it of at turn end, mirroring the TODO
/// nudge. There is only ever one, so it has no id: `goal_set` replaces it, and
/// `goal_pause`, `goal_resume` and `goal_clear` act on it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Goal {
    pub content: String,
    pub status: GoalStatus,
}

/// Whether the goal drives the goal reminders. Clearing removes the goal, so
/// there is no cleared state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GoalStatus {
    /// Drives the turn-end and mid-turn goal reminders.
    Pending,
    /// Set aside by `goal_pause` or the frontend's `/goal pause`: still
    /// the current intention, but it drives no reminder until resumed.
    Paused,
}

impl GoalStatus {
    /// The status as it is persisted and shown: `pending` or `paused`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Paused => "paused",
        }
    }
}

impl Goal {
    /// A newly set goal, `pending`.
    pub fn new(content: String) -> Self {
        Self {
            content,
            status: GoalStatus::Pending,
        }
    }

    /// Whether this goal drives the goal reminders — turn-end and mid-turn —
    /// `pending` only. A paused goal is still the current intention but is not
    /// standing right now.
    pub fn is_active(&self) -> bool {
        self.status == GoalStatus::Pending
    }

    /// A paused goal stays set and in the popup without counting as active or
    /// driving the nudge.
    pub fn is_paused(&self) -> bool {
        self.status == GoalStatus::Paused
    }

    /// Pause the goal, returning whether it changed (`false` when it was
    /// already paused).
    pub fn pause(&mut self) -> bool {
        let changed = self.is_active();
        self.status = GoalStatus::Paused;
        changed
    }

    /// Return a paused goal to pending, returning whether it changed (`false`
    /// when it was already pending).
    pub fn resume(&mut self) -> bool {
        let changed = self.is_paused();
        self.status = GoalStatus::Pending;
        changed
    }
}

/// A change to the session's goal: what `goal_set`, `goal_pause`,
/// `goal_resume` and `goal_clear` do, and what the `/goal` slash command does.
/// Both go through [`Goal::apply`], so a goal changes one way whoever asks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoalOp {
    /// Set the goal to this text (normalized first), replacing any earlier one.
    Set(String),
    Pause,
    Resume,
    Clear,
}

/// What a [`GoalOp`] did, carrying the goal it acted on so the caller can say
/// so.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoalOutcome {
    /// The goal was set; `replaced` says whether one was set before.
    Set {
        goal: Goal,
        replaced: bool,
    },
    Paused(Goal),
    AlreadyPaused(Goal),
    Resumed(Goal),
    AlreadyActive(Goal),
    /// The goal was removed; this is what it was.
    Cleared(Goal),
    /// Pause, resume or clear with no goal set.
    NoGoal,
    /// A set whose text is empty once normalized; nothing changed.
    EmptyContent,
}

impl GoalOutcome {
    /// Whether the goal changed, so a frontend knows to save the session.
    pub fn changed(&self) -> bool {
        matches!(
            self,
            Self::Set { .. } | Self::Paused(_) | Self::Resumed(_) | Self::Cleared(_)
        )
    }
}

impl Goal {
    /// Apply `op` to the goal slot: the one implementation of every change to a
    /// goal.
    pub fn apply(slot: &mut Option<Goal>, op: GoalOp) -> GoalOutcome {
        match op {
            GoalOp::Set(content) => {
                let content = crate::normalize_goal_content(&content);
                if content.is_empty() {
                    return GoalOutcome::EmptyContent;
                }
                let goal = Goal::new(content);
                let replaced = slot.replace(goal.clone()).is_some();
                GoalOutcome::Set { goal, replaced }
            }
            GoalOp::Pause => match slot.as_mut() {
                None => GoalOutcome::NoGoal,
                Some(goal) => {
                    if goal.pause() {
                        GoalOutcome::Paused(goal.clone())
                    } else {
                        GoalOutcome::AlreadyPaused(goal.clone())
                    }
                }
            },
            GoalOp::Resume => match slot.as_mut() {
                None => GoalOutcome::NoGoal,
                Some(goal) => {
                    if goal.resume() {
                        GoalOutcome::Resumed(goal.clone())
                    } else {
                        GoalOutcome::AlreadyActive(goal.clone())
                    }
                }
            },
            GoalOp::Clear => slot
                .take()
                .map_or(GoalOutcome::NoGoal, GoalOutcome::Cleared),
        }
    }
}

/// [`Goal::apply`] on a shared goal, under its lock. A poisoned lock still
/// yields its data, as it does for every other goal reader.
pub fn apply_goal_op(goal: &std::sync::Mutex<Option<Goal>>, op: GoalOp) -> GoalOutcome {
    Goal::apply(
        &mut goal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        op,
    )
}

// ---- goal_set / goal_show / goal_pause / goal_resume / goal_clear ----
//
// The one longer-horizon objective the model sets for itself and is reminded of
// while it stays pending — when it tries to end a turn without having resolved
// it, and again mid-turn once the reminder timeout elapses. Where the todo
// tools track the task list, a goal is the one standing intention the harness
// nags about. There is only ever one goal, so no tool takes an id, and each
// subcommand is its own tool with an exact schema, as the todo tools are.

/// The refusal of `pause`, `resume` or `clear` when no goal is set.
fn no_goal(what: &str) -> anyhow::Error {
    anyhow!("no goal is set, so there is nothing to {what}.")
}

pub struct GoalSetTool;

#[async_trait]
impl Tool for GoalSetTool {
    fn name(&self) -> &'static str {
        "goal_set"
    }
    fn description(&self) -> &'static str {
        "Set the one long-horizon goal you are working toward, replacing any earlier one. \
         Unlike the todo list, a goal is a standing intention the harness reminds you of when \
         you try to end a turn without having resolved it. See it with `goal_show`, set it \
         aside with `goal_pause` / `goal_resume`, and remove it with `goal_clear` once it is \
         achieved or abandoned."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "content": {"type": "string", "description": "The goal, in a sentence."}
            },
            "required": ["content"]
        })
    }
    /// `read_only` here means what it means everywhere else in the registry:
    /// *does not mutate the working tree*. The goal tools change an
    /// `Option<Goal>` behind a mutex in the agent's own [`ToolContext`] — no
    /// file, no process, nothing outside this agent's memory, exactly like the
    /// todo tools.
    fn read_only(&self) -> bool {
        true
    }
    /// …but opt back out of concurrency, which `read_only` would otherwise
    /// imply: two calls in one batch change the same goal, and the order the
    /// model wrote them in is the order they apply in.
    fn concurrent(&self) -> bool {
        false
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<String> {
        #[derive(serde::Deserialize)]
        struct Args {
            content: String,
        }
        let a: Args = crate::tool_args("goal_set", args)?;
        match apply_goal_op(&ctx.goal, GoalOp::Set(a.content)) {
            GoalOutcome::Set { goal, replaced } => {
                let replaced = if replaced {
                    " (replaced the earlier goal)"
                } else {
                    ""
                };
                Ok(format!("goal set{replaced}: {}", goal.content))
            }
            _ => bail!("`goal_set` needs a non-empty `content`"),
        }
    }
}

pub struct GoalShowTool;

#[async_trait]
impl Tool for GoalShowTool {
    fn name(&self) -> &'static str {
        "goal_show"
    }
    fn description(&self) -> &'static str {
        "Show the goal and its status (`pending` or `paused`). Read-only; set it with \
         `goal_set`."
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }
    /// Reads the agent's own goal and changes nothing.
    fn read_only(&self) -> bool {
        true
    }
    async fn execute(&self, _args: Value, ctx: &ToolContext) -> Result<String> {
        let goal = ctx
            .goal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(render_goal(goal.as_ref()))
    }
}

pub struct GoalPauseTool;

#[async_trait]
impl Tool for GoalPauseTool {
    fn name(&self) -> &'static str {
        "goal_pause"
    }
    fn description(&self) -> &'static str {
        "Set the goal aside without losing it: it stays set, but stops the goal reminders \
         until `goal_resume`."
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }
    /// See [`GoalSetTool::read_only`].
    fn read_only(&self) -> bool {
        true
    }
    /// See [`GoalSetTool::concurrent`].
    fn concurrent(&self) -> bool {
        false
    }
    async fn execute(&self, _args: Value, ctx: &ToolContext) -> Result<String> {
        match apply_goal_op(&ctx.goal, GoalOp::Pause) {
            GoalOutcome::Paused(goal) => Ok(format!("goal paused: {}", goal.content)),
            GoalOutcome::AlreadyPaused(goal) => {
                Ok(format!("the goal is already paused: {}", goal.content))
            }
            _ => Err(no_goal("pause")),
        }
    }
}

pub struct GoalResumeTool;

#[async_trait]
impl Tool for GoalResumeTool {
    fn name(&self) -> &'static str {
        "goal_resume"
    }
    fn description(&self) -> &'static str {
        "Return a paused goal to pending, so the goal reminders resume."
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }
    /// See [`GoalSetTool::read_only`].
    fn read_only(&self) -> bool {
        true
    }
    /// See [`GoalSetTool::concurrent`].
    fn concurrent(&self) -> bool {
        false
    }
    async fn execute(&self, _args: Value, ctx: &ToolContext) -> Result<String> {
        match apply_goal_op(&ctx.goal, GoalOp::Resume) {
            GoalOutcome::Resumed(goal) => Ok(format!("goal resumed: {}", goal.content)),
            GoalOutcome::AlreadyActive(goal) => {
                Ok(format!("the goal is already active: {}", goal.content))
            }
            _ => Err(no_goal("resume")),
        }
    }
}

pub struct GoalClearTool;

#[async_trait]
impl Tool for GoalClearTool {
    fn name(&self) -> &'static str {
        "goal_clear"
    }
    fn description(&self) -> &'static str {
        "Remove the goal once it is achieved or abandoned, saying which and why in `reason`. \
         A cleared goal is a resolved goal."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "reason": {
                    "type": "string",
                    "description": "Whether the goal was achieved or abandoned, and why."
                }
            },
            "required": ["reason"]
        })
    }
    /// See [`GoalSetTool::read_only`].
    fn read_only(&self) -> bool {
        true
    }
    /// See [`GoalSetTool::concurrent`].
    fn concurrent(&self) -> bool {
        false
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<String> {
        #[derive(serde::Deserialize)]
        struct Args {
            reason: String,
        }
        let a: Args = crate::tool_args("goal_clear", args)?;
        let reason = a.reason.trim();
        if reason.is_empty() {
            bail!(
                "`goal_clear` needs a non-empty `reason`: was the goal achieved or abandoned, and why?"
            );
        }
        match apply_goal_op(&ctx.goal, GoalOp::Clear) {
            GoalOutcome::Cleared(goal) => {
                Ok(format!("goal cleared: {}\nreason: {reason}", goal.content))
            }
            _ => Err(no_goal("clear")),
        }
    }
}

/// Render the goal for `goal_show` — a status mark, the status, and the content.
fn render_goal(goal: Option<&Goal>) -> String {
    let Some(goal) = goal else {
        return "(no goal)".to_string();
    };
    let mark = if goal.is_paused() { "⏸" } else { "○" };
    format!("{mark} {}: {}", goal.status.as_str(), goal.content)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::GoalStatus;

    async fn run(ctx: &ToolContext, tool: &dyn Tool, args: Value) -> Result<String> {
        tool.execute(args, ctx).await
    }

    async fn set(ctx: &ToolContext, content: &str) -> String {
        run(ctx, &GoalSetTool, json!({"content": content}))
            .await
            .unwrap()
    }

    fn current(ctx: &ToolContext) -> Option<Goal> {
        ctx.goal.lock().unwrap().clone()
    }

    #[tokio::test]
    async fn set_replaces_the_current_goal() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        assert_eq!(
            set(&ctx, "ship the release").await,
            "goal set: ship the release"
        );
        assert_eq!(
            set(&ctx, "fix the CI").await,
            "goal set (replaced the earlier goal): fix the CI"
        );
        assert_eq!(current(&ctx), Some(Goal::new("fix the CI".to_string())));
    }

    /// Setting a goal mints nothing from the session's id counter: a goal has
    /// no id, so the next todo gets the id it would have had anyway.
    #[tokio::test]
    async fn set_mints_no_session_id() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let before = ctx.ids.next();
        set(&ctx, "ship it").await;
        assert_eq!(ctx.ids.next(), before + 1);
    }

    /// `content` is required: a call without it is refused by the tool's own
    /// argument parse, and one whose content normalizes to nothing is refused
    /// too. Neither sets a goal.
    #[tokio::test]
    async fn set_refuses_missing_or_empty_content() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let err = run(&ctx, &GoalSetTool, json!({}))
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(err, "invalid goal_set args: missing field `content`");
        let err = run(
            &ctx,
            &GoalSetTool,
            json!({"content": "\u{1b}\r\u{1}\u{85}\u{9f}"}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert_eq!(err, "`goal_set` needs a non-empty `content`");
        assert_eq!(current(&ctx), None);
    }

    #[tokio::test]
    async fn set_normalizes_content() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let out = set(&ctx, " \u{1b}ship\r\n\tthe 日本語 release\u{85} ").await;
        assert_eq!(out, "goal set: ship\n\tthe 日本語 release");
        assert_eq!(current(&ctx).unwrap().content, "ship\n\tthe 日本語 release");
    }

    /// `goal_pause`, `goal_resume` and `goal_clear` act on the one goal there
    /// is, with no id; pause and resume are idempotent.
    #[tokio::test]
    async fn pause_resume_and_clear_act_on_the_current_goal() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        set(&ctx, "ship the release").await;

        let out = run(&ctx, &GoalPauseTool, json!({})).await.unwrap();
        assert_eq!(out, "goal paused: ship the release");
        assert_eq!(current(&ctx).unwrap().status, GoalStatus::Paused);
        let out = run(&ctx, &GoalPauseTool, json!({})).await.unwrap();
        assert_eq!(out, "the goal is already paused: ship the release");
        assert_eq!(current(&ctx).unwrap().status, GoalStatus::Paused);

        let out = run(&ctx, &GoalResumeTool, json!({})).await.unwrap();
        assert_eq!(out, "goal resumed: ship the release");
        assert_eq!(current(&ctx).unwrap().status, GoalStatus::Pending);
        let out = run(&ctx, &GoalResumeTool, json!({})).await.unwrap();
        assert_eq!(out, "the goal is already active: ship the release");
        assert_eq!(current(&ctx).unwrap().status, GoalStatus::Pending);

        run(&ctx, &GoalPauseTool, json!({})).await.unwrap();
        let out = run(
            &ctx,
            &GoalClearTool,
            json!({"reason": " achieved: v1.0 is out "}),
        )
        .await
        .unwrap();
        assert_eq!(
            out,
            "goal cleared: ship the release\nreason: achieved: v1.0 is out"
        );
        assert_eq!(current(&ctx), None, "a paused goal is cleared too");
    }

    /// `reason` is required: a clear without one, or with a blank one, is
    /// refused and the goal stays.
    #[tokio::test]
    async fn clear_refuses_a_missing_or_blank_reason() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        set(&ctx, "ship it").await;
        let err = run(&ctx, &GoalClearTool, json!({}))
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(err, "invalid goal_clear args: missing field `reason`");
        let err = run(&ctx, &GoalClearTool, json!({"reason": "  "}))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("`goal_clear` needs a non-empty `reason`"),
            "{err}"
        );
        assert_eq!(current(&ctx), Some(Goal::new("ship it".to_string())));
    }

    #[tokio::test]
    async fn pause_resume_and_clear_without_a_goal_say_there_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        for (tool, args, what) in [
            (&GoalPauseTool as &dyn Tool, json!({}), "pause"),
            (&GoalResumeTool, json!({}), "resume"),
            (&GoalClearTool, json!({"reason": "done"}), "clear"),
        ] {
            let err = run(&ctx, tool, args).await.unwrap_err().to_string();
            assert_eq!(
                err,
                format!("no goal is set, so there is nothing to {what}.")
            );
        }
        assert_eq!(current(&ctx), None);
    }

    #[tokio::test]
    async fn show_renders_the_goal_and_its_status() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        assert_eq!(
            run(&ctx, &GoalShowTool, json!({})).await.unwrap(),
            "(no goal)"
        );
        set(&ctx, "ship it").await;
        assert_eq!(
            run(&ctx, &GoalShowTool, json!({})).await.unwrap(),
            "○ pending: ship it"
        );
        run(&ctx, &GoalPauseTool, json!({})).await.unwrap();
        assert_eq!(
            run(&ctx, &GoalShowTool, json!({})).await.unwrap(),
            "⏸ paused: ship it"
        );
    }

    /// Each schema is exact: a key a goal tool does not declare — an `id`, an
    /// `op` from the old single tool, `reason` on `goal_set`, `content` on
    /// `goal_clear` — is refused by the registry before the tool runs.
    #[test]
    fn a_key_a_goal_tool_does_not_take_is_refused() {
        for (tool, args, refusal) in [
            (
                &GoalPauseTool as &dyn Tool,
                json!({"id": 1}),
                "invalid goal_pause args: unknown key `id`\n",
            ),
            (
                &GoalShowTool,
                json!({"op": "list"}),
                "invalid goal_show args: unknown key `op`\n",
            ),
            (
                &GoalResumeTool,
                json!({"content": "x"}),
                "invalid goal_resume args: unknown key `content`\n",
            ),
            (
                &GoalSetTool,
                json!({"content": "x", "reason": "y"}),
                "invalid goal_set args: unknown key `reason`\n",
            ),
            (
                &GoalClearTool,
                json!({"reason": "y", "content": "x"}),
                "invalid goal_clear args: unknown key `content`\n",
            ),
        ] {
            let schema = tool.timed_parameters();
            let err = crate::check_arg_keys(tool, &schema, &args)
                .unwrap_err()
                .to_string();
            assert!(err.starts_with(refusal), "{}: {err}", tool.name());
            assert!(!err.contains("did you mean"), "{}: {err}", tool.name());
        }
    }

    /// The shared API every caller goes through: each op's outcome, and
    /// whether it changed the goal.
    #[test]
    fn apply_reports_what_each_op_did() {
        let mut slot = None;
        assert_eq!(Goal::apply(&mut slot, GoalOp::Pause), GoalOutcome::NoGoal);
        assert_eq!(Goal::apply(&mut slot, GoalOp::Resume), GoalOutcome::NoGoal);
        assert_eq!(Goal::apply(&mut slot, GoalOp::Clear), GoalOutcome::NoGoal);
        assert_eq!(
            Goal::apply(&mut slot, GoalOp::Set(" \u{1b} ".to_string())),
            GoalOutcome::EmptyContent
        );
        assert_eq!(slot, None);

        let goal = Goal::new("ship it".to_string());
        let set = Goal::apply(&mut slot, GoalOp::Set(" ship it ".to_string()));
        assert_eq!(
            set,
            GoalOutcome::Set {
                goal: goal.clone(),
                replaced: false
            }
        );
        assert!(set.changed());
        let mut paused = goal.clone();
        paused.pause();
        assert_eq!(
            Goal::apply(&mut slot, GoalOp::Pause),
            GoalOutcome::Paused(paused.clone())
        );
        let again = Goal::apply(&mut slot, GoalOp::Pause);
        assert_eq!(again, GoalOutcome::AlreadyPaused(paused.clone()));
        assert!(!again.changed());
        assert_eq!(
            Goal::apply(&mut slot, GoalOp::Resume),
            GoalOutcome::Resumed(goal.clone())
        );
        assert_eq!(
            Goal::apply(&mut slot, GoalOp::Resume),
            GoalOutcome::AlreadyActive(goal.clone())
        );
        assert_eq!(
            Goal::apply(&mut slot, GoalOp::Set("next".to_string())),
            GoalOutcome::Set {
                goal: Goal::new("next".to_string()),
                replaced: true
            }
        );
        assert_eq!(
            Goal::apply(&mut slot, GoalOp::Clear),
            GoalOutcome::Cleared(Goal::new("next".to_string()))
        );
        assert_eq!(slot, None);
    }

    /// The default registry carries the five goal tools and not the old single
    /// `goal` tool, which has no alias.
    #[test]
    fn the_registry_has_the_goal_tools_and_no_goal_tool() {
        let registry = crate::ToolRegistry::with_defaults();
        let names: Vec<&str> = registry.all_tools().iter().map(|t| t.name()).collect();
        for name in [
            "goal_set",
            "goal_show",
            "goal_pause",
            "goal_resume",
            "goal_clear",
        ] {
            assert!(names.contains(&name), "{name} is registered: {names:?}");
        }
        assert!(!names.contains(&"goal"), "{names:?}");
    }

    /// The one status rule the panel, the popup and the nudge share: only
    /// `pending` drives the nudge; `paused` stays set but quiet.
    #[test]
    fn is_active_means_pending_and_paused_is_set_but_quiet() {
        let mut goal = Goal::new("keep releases green".to_string());
        assert!(goal.is_active());
        assert!(!goal.is_paused());
        assert!(goal.pause());
        assert!(!goal.is_active());
        assert!(goal.is_paused());
        assert!(!goal.pause(), "pausing a paused goal changes nothing");
        assert!(goal.resume());
        assert!(goal.is_active());
        assert!(!goal.resume(), "resuming a pending goal changes nothing");
    }

    /// The persisted shape: content and a lowercase status, no id.
    #[test]
    fn a_goal_serializes_as_content_and_status_only() {
        let mut goal = Goal::new("ship it".to_string());
        goal.pause();
        let value = serde_json::to_value(&goal).unwrap();
        assert_eq!(value, json!({"content": "ship it", "status": "paused"}));
        assert_eq!(serde_json::from_value::<Goal>(value).unwrap(), goal);
    }
}
