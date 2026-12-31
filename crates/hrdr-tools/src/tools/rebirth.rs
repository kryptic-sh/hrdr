//! The `rebirth` tool: asks the interactive frontend to restart the running
//! session in place once the agent has wrapped up its work.

use anyhow::{
    Result,
    anyhow,
    bail,
};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{
    Value,
    json,
};
use tokio::sync::{
    mpsc,
    oneshot,
};

use crate::{
    Tool,
    ToolContext,
    tool_args,
};

/// The continuation prompt `rebirth` sends when the model leaves `note` out.
pub const DEFAULT_REBIRTH_NOTE: &str =
    "Rebirth complete — continue the work from where you left off.";

/// Error returned when `rebirth` is called without an interactive frontend
/// hook (headless runs, a sub-agent, or a frontend that attached none).
const NO_INTERACTIVE_FRONTEND: &str = "no interactive frontend is attached to restart this \
     session — rebirth is available only in the interactive TUI";

/// The interactive frontend's answer to a [`RebirthRequest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RebirthReply {
    /// The frontend accepted the request: it saves the session, cancels the
    /// running turn and restarts hrdr in place. The tool call never returns a
    /// result.
    Accepted,
    /// The frontend refused; the reason becomes the tool's ordinary error.
    Refused {
        /// Why the restart was refused, naming what is still live.
        reason: String,
    },
}

/// A request to restart the running session in place, sent from [`RebirthTool`]
/// to the interactive frontend.
#[derive(Debug)]
pub struct RebirthRequest {
    /// The resolved continuation prompt sent after the restart.
    pub note: String,
    /// How the frontend answers acceptance or a refusal.
    pub reply: oneshot::Sender<RebirthReply>,
}

/// The interactive frontend's rebirth receiver was dropped, so the request
/// could not be delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RebirthSendError;

impl std::fmt::Display for RebirthSendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the interactive rebirth receiver is gone")
    }
}

impl std::error::Error for RebirthSendError {}

/// Cloneable sender handle carried on [`ToolContext::rebirth`] so [`RebirthTool`]
/// can hand a restart request to the interactive frontend.
#[derive(Debug, Clone)]
pub struct RebirthHook {
    tx: mpsc::UnboundedSender<RebirthRequest>,
}

impl RebirthHook {
    /// Wrap an existing unbounded sender.
    pub fn new(tx: mpsc::UnboundedSender<RebirthRequest>) -> Self {
        Self { tx }
    }

    /// Create a connected `(RebirthHook, UnboundedReceiver<RebirthRequest>)` pair.
    pub fn channel() -> (Self, mpsc::UnboundedReceiver<RebirthRequest>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Self { tx }, rx)
    }

    /// Send a rebirth request to the frontend. Returns `Err` if the frontend's
    /// receiver has been dropped.
    pub fn send(&self, request: RebirthRequest) -> Result<(), RebirthSendError> {
        self.tx.send(request).map_err(|_| RebirthSendError)
    }
}

/// The live session state a rebirth would discard, captured by the interactive
/// frontend before it answers a [`RebirthRequest`].
///
/// One pure snapshot so [`validate_rebirth_preconditions`] is unit tested
/// without a TUI: the frontend fills every field from its live state in the
/// hook handler.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RebirthPreconditions {
    /// Live running sub-agents in the registry.
    pub running_subagents: usize,
    /// Finished sub-agents the registry still retains.
    pub retained_subagents: usize,
    /// Active background commands and watches.
    pub active_background: usize,
    /// Tool calls a `Park` abort is still letting finish (`ParkWaitOuts`).
    pub parked_waitouts: usize,
    /// User prompts queued for the main agent (`pending_humans`).
    pub queued_user_prompts: usize,
    /// Peer messages queued for the main agent (`pending_peers`).
    pub queued_peer_input: usize,
    /// Held commands (`queued_commands`).
    pub held_commands: usize,
    /// Whether the composer holds non-empty unsent text (`editor.content()`).
    pub composer_draft: bool,
    /// Images/PDFs attached to the unsent composer message.
    pub pending_attachments: usize,
    /// Drafts put aside with Ctrl+S.
    pub stashed_drafts: usize,
    /// Non-empty unsent drafts held on other panes (`PaneView::draft`).
    pub pane_drafts: usize,
    /// Whether the session is compacting right now.
    pub compacting: bool,
    /// Whether the session is attached to the remote hub.
    pub hub_attached: bool,
    /// The session's persisted id, which the restarted process resumes. `None`
    /// until the session has been saved.
    pub session_id: Option<String>,
}

/// Check that a session has nothing live a rebirth would discard, naming every
/// blocker in one refusal.
///
/// # Errors
///
/// Returns an error naming every live sub-agent, active background command or
/// watch, parked tool call, queued user prompt or peer message, held command,
/// unsent composer draft, pending attachment, Ctrl+S stashed draft, other-pane
/// draft, in-progress compaction, hub attachment or missing persisted session
/// id.
pub fn validate_rebirth_preconditions(preconditions: &RebirthPreconditions) -> Result<()> {
    let mut blockers: Vec<String> = Vec::new();
    if preconditions.running_subagents > 0 {
        blockers.push(format!(
            "{} running sub-agent(s) — finish or cancel them with `agent_cancel`",
            preconditions.running_subagents
        ));
    }
    if preconditions.retained_subagents > 0 {
        blockers.push(format!(
            "{} retained sub-agent(s) — release them with `agent_release`",
            preconditions.retained_subagents
        ));
    }
    if preconditions.active_background > 0 {
        blockers.push(format!(
            "{} active background command(s) or watch(es) — stop them with `agent_cancel`",
            preconditions.active_background
        ));
    }
    if preconditions.parked_waitouts > 0 {
        blockers.push(format!(
            "{} parked tool call(s) still running",
            preconditions.parked_waitouts
        ));
    }
    if preconditions.queued_user_prompts > 0 {
        blockers.push(format!(
            "{} queued user prompt(s) waiting for the agent",
            preconditions.queued_user_prompts
        ));
    }
    if preconditions.queued_peer_input > 0 {
        blockers.push(format!(
            "{} queued peer message(s) waiting for the agent",
            preconditions.queued_peer_input
        ));
    }
    if preconditions.held_commands > 0 {
        blockers.push(format!("{} held command(s)", preconditions.held_commands));
    }
    if preconditions.composer_draft {
        blockers.push(
            "the composer holds an unsent draft — send or clear it before rebirth".to_string(),
        );
    }
    if preconditions.pending_attachments > 0 {
        blockers.push(format!(
            "{} pending attachment(s) in the composer — send or remove them before rebirth",
            preconditions.pending_attachments
        ));
    }
    if preconditions.stashed_drafts > 0 {
        blockers.push(format!(
            "{} stashed draft(s) from Ctrl+S — restore or clear them before rebirth",
            preconditions.stashed_drafts
        ));
    }
    if preconditions.pane_drafts > 0 {
        blockers.push(format!(
            "{} unsent draft(s) on other panes — send or clear them before rebirth",
            preconditions.pane_drafts
        ));
    }
    if preconditions.compacting {
        blockers.push("the session is compacting".to_string());
    }
    if preconditions.hub_attached {
        blockers.push("the session is attached to the hub".to_string());
    }
    if preconditions
        .session_id
        .as_deref()
        .is_none_or(|id| id.trim().is_empty())
    {
        blockers.push("the session has no persisted id to resume".to_string());
    }
    if blockers.is_empty() {
        return Ok(());
    }
    bail!("rebirth refused while still live: {}", blockers.join("; "))
}

/// Ask the interactive frontend to restart the running session in place.
///
/// The tool never execs hrdr itself: the frontend owns graceful shutdown, the
/// session save, the open-lock release and the relaunch.
pub struct RebirthTool;

#[derive(Deserialize)]
struct RebirthArgs {
    note: Option<String>,
}

#[async_trait]
impl Tool for RebirthTool {
    fn name(&self) -> &'static str {
        "rebirth"
    }

    fn description(&self) -> &'static str {
        "Restart this interactive hrdr session in place on the current hrdr binary, then continue \
         the work with a continuation prompt (default: \"Rebirth complete — continue the work from \
         where you left off.\"). Wrap up before calling: finish, park or commit your work; update \
         todos, the goal and the backlog; stop background commands and watches; and release \
         sub-agents. The call is refused while any of that work or other live state remains \
         (compaction, hub attachment, an unsaved session), and when accepted it does not return a \
         result — the frontend saves the session and restarts it. Available only in the \
         interactive TUI; headless runs do not offer it."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "note": {
                    "type": "string",
                    "description": "Continuation prompt sent after the restart. Defaults to the standard wrap-up continuation.",
                    "default": DEFAULT_REBIRTH_NOTE
                }
            }
        })
    }

    fn read_only(&self) -> bool {
        true
    }

    fn concurrent(&self) -> bool {
        false
    }

    fn timeout_secs(&self) -> Option<u64> {
        None
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<String> {
        let a: RebirthArgs = tool_args("rebirth", args)?;
        let note = a
            .note
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| DEFAULT_REBIRTH_NOTE.to_string());

        let Some(hook) = &ctx.rebirth else {
            bail!("{NO_INTERACTIVE_FRONTEND}");
        };

        let (reply_tx, reply_rx) = oneshot::channel();
        hook.send(RebirthRequest {
            note,
            reply: reply_tx,
        })
        .map_err(|_| anyhow!("{NO_INTERACTIVE_FRONTEND}"))?;

        match reply_rx.await {
            // The frontend accepted: it cancels the running turn and restarts
            // the session, so this call never returns a tool result.
            Ok(RebirthReply::Accepted) => std::future::pending::<Result<String>>().await,
            Ok(RebirthReply::Refused { reason }) => bail!("{reason}"),
            Err(_) => {
                bail!("rebirth: the interactive frontend dropped the request without answering")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use serde_json::json;

    use super::*;

    fn ready_preconditions() -> RebirthPreconditions {
        RebirthPreconditions {
            session_id: Some("session-1".to_string()),
            ..Default::default()
        }
    }

    fn ctx_with_hook() -> (ToolContext, mpsc::UnboundedReceiver<RebirthRequest>) {
        let mut ctx = ToolContext::new(PathBuf::from("."));
        let (hook, rx) = RebirthHook::channel();
        ctx.rebirth = Some(hook);
        (ctx, rx)
    }

    #[test]
    fn rebirth_tool_schema_defaults_note_and_describes_wrapping_up() {
        let tool = RebirthTool;
        assert_eq!(tool.name(), "rebirth");
        assert!(tool.read_only());
        assert!(!tool.concurrent());
        assert!(!tool.repeatable());
        assert!(!tool.detachable());

        let params = tool.parameters();
        let note = &params["properties"]["note"];
        assert_eq!(note["type"], json!("string"));
        assert_eq!(note["default"], json!(DEFAULT_REBIRTH_NOTE));
        assert!(
            params.get("required").is_none(),
            "note must be optional: {params}"
        );

        let description = tool.description().to_lowercase();
        for needle in [
            "wrap",
            "finish",
            "commit",
            "todo",
            "goal",
            "backlog",
            "background",
            "sub-agent",
            "release",
        ] {
            assert!(
                description.contains(needle),
                "description should tell the agent to handle {needle}: {description}"
            );
        }

        let ctx = ToolContext::new(PathBuf::from("."));
        let recorded = tool.recorded_args(&json!({}), &ctx);
        assert_eq!(
            recorded.get("note"),
            Some(&json!(DEFAULT_REBIRTH_NOTE)),
            "a call without `note` must record the default it used"
        );
    }

    #[tokio::test]
    async fn rebirth_without_hook_refuses_without_side_effects() {
        let ctx = ToolContext::new(PathBuf::from("."));
        assert!(ctx.rebirth.is_none());

        let err = RebirthTool
            .execute(json!({}), &ctx)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("no interactive frontend"), "{err}");
    }

    #[tokio::test]
    async fn rebirth_sends_the_default_or_given_note_and_trims_it() {
        let (ctx, mut rx) = ctx_with_hook();

        let default_ctx = ctx.clone();
        let default_call =
            tokio::spawn(async move { RebirthTool.execute(json!({}), &default_ctx).await });
        let req = rx.recv().await.expect("default request");
        assert_eq!(req.note, DEFAULT_REBIRTH_NOTE);
        req.reply.send(RebirthReply::Accepted).unwrap();
        default_call.abort();
        let _ = default_call.await;

        let custom_ctx = ctx.clone();
        let custom_call = tokio::spawn(async move {
            RebirthTool
                .execute(json!({"note": "  pick up the deploy  "}), &custom_ctx)
                .await
        });
        let req = rx.recv().await.expect("custom request");
        assert_eq!(req.note, "pick up the deploy");
        req.reply.send(RebirthReply::Accepted).unwrap();
        custom_call.abort();
        let _ = custom_call.await;

        let blank_ctx = ctx;
        let blank_call = tokio::spawn(async move {
            RebirthTool
                .execute(json!({"note": "   "}), &blank_ctx)
                .await
        });
        let req = rx
            .recv()
            .await
            .expect("blank request falls back to default");
        assert_eq!(req.note, DEFAULT_REBIRTH_NOTE);
        req.reply.send(RebirthReply::Accepted).unwrap();
        blank_call.abort();
        let _ = blank_call.await;
    }

    #[tokio::test]
    async fn rebirth_refused_reply_is_an_ordinary_tool_error() {
        let (ctx, mut rx) = ctx_with_hook();
        let call = tokio::spawn(async move { RebirthTool.execute(json!({}), &ctx).await });

        let req = rx.recv().await.expect("rebirth request");
        req.reply
            .send(RebirthReply::Refused {
                reason: "rebirth refused while still live: 1 queued user prompt(s)".to_string(),
            })
            .unwrap();

        let err = call.await.unwrap().unwrap_err().to_string();
        assert!(
            err.contains("rebirth refused while still live: 1 queued user prompt(s)"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn rebirth_accepted_request_never_returns_a_tool_result() {
        let (ctx, mut rx) = ctx_with_hook();
        let mut call = tokio::spawn(async move { RebirthTool.execute(json!({}), &ctx).await });

        let req = rx.recv().await.expect("rebirth request");
        req.reply.send(RebirthReply::Accepted).unwrap();

        let finished = tokio::time::timeout(Duration::from_millis(50), &mut call).await;
        assert!(
            finished.is_err(),
            "accepted rebirth must not return a tool result: {finished:?}"
        );
        call.abort();
        let _ = call.await;
    }

    /// `rebirth` with `timeout_secs` let past the registry's key check, so the
    /// test can hand the registry a one-second override and see that an
    /// accepted request installs no deadline — the tool owns its own ending.
    struct TimeoutKeyAllowed(RebirthTool);

    #[async_trait]
    impl Tool for TimeoutKeyAllowed {
        fn name(&self) -> &'static str {
            self.0.name()
        }
        fn description(&self) -> &'static str {
            self.0.description()
        }
        fn parameters(&self) -> Value {
            self.0.parameters()
        }
        fn timeout_secs(&self) -> Option<u64> {
            self.0.timeout_secs()
        }
        fn extra_arg_keys(&self) -> Vec<&'static str> {
            vec!["timeout_secs"]
        }
        async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<String> {
            self.0.execute(args, ctx).await
        }
    }

    #[tokio::test]
    async fn rebirth_accepted_call_through_registry_survives_a_short_timeout_override() {
        assert_eq!(RebirthTool.timeout_secs(), None);
        let mut reg = crate::ToolRegistry::new();
        reg.register(std::sync::Arc::new(TimeoutKeyAllowed(RebirthTool)));
        let (mut ctx, mut rx) = ctx_with_hook();
        ctx.enforce_timeout_floor = false;

        let call = tokio::spawn(async move {
            reg.execute("rebirth", json!({"timeout_secs": 1}), &ctx)
                .await
        });
        let req = rx.recv().await.expect("rebirth request");
        req.reply.send(RebirthReply::Accepted).unwrap();

        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert!(
            !call.is_finished(),
            "an accepted rebirth must not turn into the registry's timeout error"
        );
        call.abort();
        let _ = call.await;
    }

    #[tokio::test]
    async fn rebirth_with_dropped_receiver_or_dropped_reply_is_an_error() {
        let mut ctx = ToolContext::new(PathBuf::from("."));
        let (hook, rx) = RebirthHook::channel();
        drop(rx);
        ctx.rebirth = Some(hook);
        let err = RebirthTool
            .execute(json!({}), &ctx)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("no interactive frontend"), "{err}");

        let (ctx, mut rx) = ctx_with_hook();
        let call = tokio::spawn(async move { RebirthTool.execute(json!({}), &ctx).await });
        let req = rx.recv().await.expect("rebirth request");
        drop(req.reply);
        let err = call.await.unwrap().unwrap_err().to_string();
        assert!(
            err.contains("dropped the request without answering"),
            "{err}"
        );
    }

    #[test]
    fn rebirth_preconditions_accept_a_quiet_saved_session() {
        validate_rebirth_preconditions(&ready_preconditions())
            .expect("a quiet session with a persisted id may rebirth");
    }

    #[test]
    fn rebirth_preconditions_refuse_every_live_state_and_name_it() {
        type Mutation = fn(&mut RebirthPreconditions);
        let cases: [(&str, Mutation, &str); 15] = [
            (
                "running sub-agent",
                |p| p.running_subagents = 2,
                "2 running sub-agent",
            ),
            (
                "retained sub-agent",
                |p| p.retained_subagents = 1,
                "1 retained sub-agent",
            ),
            (
                "active background work",
                |p| p.active_background = 3,
                "3 active background",
            ),
            (
                "parked waitout",
                |p| p.parked_waitouts = 1,
                "1 parked tool call",
            ),
            (
                "queued user prompt",
                |p| p.queued_user_prompts = 2,
                "2 queued user prompt",
            ),
            (
                "queued peer input",
                |p| p.queued_peer_input = 1,
                "1 queued peer message",
            ),
            ("held command", |p| p.held_commands = 4, "4 held command"),
            (
                "composer draft",
                |p| p.composer_draft = true,
                "unsent draft",
            ),
            (
                "pending attachments",
                |p| p.pending_attachments = 2,
                "2 pending attachment",
            ),
            ("stashed draft", |p| p.stashed_drafts = 1, "1 stashed draft"),
            (
                "pane draft",
                |p| p.pane_drafts = 2,
                "2 unsent draft(s) on other panes",
            ),
            ("compacting", |p| p.compacting = true, "compacting"),
            (
                "hub attached",
                |p| p.hub_attached = true,
                "attached to the hub",
            ),
            (
                "missing session id",
                |p| p.session_id = None,
                "no persisted id",
            ),
            (
                "blank session id",
                |p| p.session_id = Some("  ".to_string()),
                "no persisted id",
            ),
        ];

        for (label, mutate, expected) in cases {
            let mut preconditions = ready_preconditions();
            mutate(&mut preconditions);
            let err = validate_rebirth_preconditions(&preconditions)
                .expect_err(label)
                .to_string();
            assert!(
                err.contains(expected),
                "{label}: expected {expected:?} in {err:?}"
            );
        }
    }

    #[test]
    fn rebirth_preconditions_report_every_live_blocker_together() {
        let mut p = ready_preconditions();
        p.running_subagents = 1;
        p.queued_user_prompts = 2;
        p.hub_attached = true;

        let err = validate_rebirth_preconditions(&p)
            .expect_err("three live blockers")
            .to_string();
        for expected in [
            "1 running sub-agent",
            "2 queued user prompt",
            "attached to the hub",
        ] {
            assert!(err.contains(expected), "expected {expected:?} in {err:?}");
        }
    }
}
