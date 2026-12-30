//! The `ask` tool: puts a blocking question with a bounded list of options in
//! front of the interactive user and waits for their answer.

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

/// Minimum number of options the model must supply to `ask`.
pub const MIN_ASK_OPTIONS: usize = 2;

/// Hard ceiling on the number of options `ask` accepts and advertises.
/// Matches the nine number keys (`1`–`9`) on the interactive question page.
pub const MAX_ASK_OPTIONS: usize = 9;

/// Default maximum number of options `ask` accepts when `max_ask_options` is
/// not configured.
pub const DEFAULT_MAX_ASK_OPTIONS: usize = 5;

/// Error returned when `ask` is invoked without an interactive frontend queue
/// (headless `hrdr run`, a detached turn, or a dropped receiver).
const NO_INTERACTIVE_USER: &str = "no interactive user — ask in your report instead";

/// What an [`AskRequest`] asks the interactive user for.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AskKind {
    /// A question with model-supplied options ([`AskTool`]).
    Question,
    /// Approval for a shell command that tripped an asking guardrail.
    Guardrail {
        /// The command awaiting approval.
        command: String,
        /// Why the guardrail asked.
        reason: String,
        /// Whether the approval covers every run of a repeating watch.
        repeat: bool,
    },
    /// An ACP provider's request for tool-call permission.
    ProviderPermission {
        /// The tool title the provider supplied, when it named one.
        title: Option<String>,
    },
}

/// What the interactive frontend sends back when the user settles an
/// [`AskRequest`].
///
/// The no-frontend case is deliberately not a variant here: [`AskTool::execute`]
/// returns an `Err` before anything is queued when [`ToolContext::ask`] is
/// `None`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AskReply {
    /// The user picked one of the model-supplied options.
    /// `option` is 1-based (`1..=options.len()`), matching the model's
    /// numbering and the page's number keys.
    Chosen { option: usize, text: String },
    /// The user picked the fixed final "Chat about this" row.
    ChatAboutIt,
    /// The user dismissed the page (Esc or `[X]`) without answering.
    Cancelled,
}

/// The interactive frontend's ask receiver was dropped, so the question could
/// not be delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AskSendError;

impl std::fmt::Display for AskSendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the interactive ask receiver is gone")
    }
}

impl std::error::Error for AskSendError {}

/// A single pending question sent from [`AskTool`] to the interactive frontend.
#[derive(Debug)]
pub struct AskRequest {
    pub kind: AskKind,
    pub question: String,
    pub options: Vec<String>,
    /// The agent asking, when its queue was tagged with one.
    pub agent: Option<hrdr_transcript::AgentRef>,
    pub reply: oneshot::Sender<AskReply>,
}

/// Cloneable sender handle carried on [`ToolContext::ask`] so [`AskTool`] can
/// hand questions to the interactive frontend.
#[derive(Debug, Clone)]
pub struct AskQueue {
    tx: mpsc::UnboundedSender<AskRequest>,
    owner: Option<hrdr_transcript::AgentRef>,
}

impl AskQueue {
    /// Wrap an existing unbounded sender.
    pub fn new(tx: mpsc::UnboundedSender<AskRequest>) -> Self {
        Self { tx, owner: None }
    }

    /// Create a connected `(AskQueue, UnboundedReceiver<AskRequest>)` pair.
    pub fn channel() -> (Self, mpsc::UnboundedReceiver<AskRequest>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Self { tx, owner: None }, rx)
    }

    /// A clone of this queue that tags every request it sends with `owner`.
    pub fn with_owner(&self, owner: hrdr_transcript::AgentRef) -> Self {
        Self {
            tx: self.tx.clone(),
            owner: Some(owner),
        }
    }

    /// Enqueue a question for the frontend. Returns `Err` if the frontend's
    /// receiver has been dropped.
    pub fn send(&self, mut request: AskRequest) -> Result<(), AskSendError> {
        if request.agent.is_none() {
            request.agent.clone_from(&self.owner);
        }
        self.tx.send(request).map_err(|_| AskSendError)
    }
}

/// Ask the interactive user a blocking question with a bounded list of options.
///
/// - Overrides [`Tool::timeout_secs`] to `None`, like `shell`: a user thinking
///   for several minutes is not a wedged tool call and must not be cut off by
///   [`crate::DEFAULT_TOOL_TIMEOUT_SECS`].
/// - Overrides [`Tool::wraps_own_output`] to `true`, like `shell`: the answer
///   is the user's own, not untrusted third-party content, so it opts out of
///   the registry's untrusted-content envelope.
pub struct AskTool {
    max_options: usize,
}

impl AskTool {
    /// Construct an `AskTool`, clamping `max_options` to
    /// [`MIN_ASK_OPTIONS`]..=[`MAX_ASK_OPTIONS`] (`2..=9`).
    pub fn new(max_options: usize) -> Self {
        Self {
            max_options: max_options.clamp(MIN_ASK_OPTIONS, MAX_ASK_OPTIONS),
        }
    }

    /// The clamped maximum number of options this tool accepts and advertises.
    pub fn max_options(&self) -> usize {
        self.max_options
    }
}

impl Default for AskTool {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_ASK_OPTIONS)
    }
}

#[derive(Deserialize)]
struct AskArgs {
    question: String,
    options: Vec<String>,
}

fn format_reply(question: &str, total: usize, reply: AskReply) -> String {
    match reply {
        AskReply::Chosen { option, text } => {
            format!("the user chose option {option} of {total}: \"{text}\"")
        }
        AskReply::ChatAboutIt => format!(
            "the user wants to talk about this. They did not pick an option — \
             answer them in chat instead of acting. Question: \"{question}\""
        ),
        AskReply::Cancelled => "the user cancelled without answering. \
             Do not assume an answer — ask in chat, or continue without it."
            .to_string(),
    }
}

#[async_trait]
impl Tool for AskTool {
    fn name(&self) -> &'static str {
        "ask"
    }

    fn description(&self) -> &'static str {
        "Ask the user a question with a short list of options when their decision blocks the work. \
         The user picks one option or chooses to chat about it instead, and the tool returns their \
         choice. Unavailable in headless runs (returns an error when no interactive user is attached)."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "question": {
                    "type": "string",
                    "description": "The question to put in front of the user."
                },
                "options": {
                    "type": "array",
                    "items": { "type": "string" },
                    "minItems": MIN_ASK_OPTIONS,
                    "maxItems": self.max_options,
                    "description": format!(
                        "Between {MIN_ASK_OPTIONS} and {} concise options for the user to choose \
                         from. A final \"Chat about this\" option is added automatically — do not \
                         include it.",
                        self.max_options
                    )
                }
            },
            "required": ["question", "options"]
        })
    }

    fn read_only(&self) -> bool {
        true
    }

    fn concurrent(&self) -> bool {
        false
    }

    fn wraps_own_output(&self) -> bool {
        true
    }

    fn timeout_secs(&self) -> Option<u64> {
        None
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<String> {
        let a: AskArgs = tool_args("ask", args)?;
        let question = a.question.trim().to_string();
        if question.is_empty() {
            bail!("ask: question must not be empty");
        }
        let count = a.options.len();
        if count < MIN_ASK_OPTIONS || count > self.max_options {
            bail!(
                "ask: expected between {MIN_ASK_OPTIONS} and {} options, got {count}",
                self.max_options
            );
        }
        let mut options = Vec::with_capacity(count);
        for (idx, opt) in a.options.into_iter().enumerate() {
            let trimmed = opt.trim().to_string();
            if trimmed.is_empty() {
                bail!("ask: option {} must not be empty", idx + 1);
            }
            options.push(trimmed);
        }

        let Some(queue) = &ctx.ask else {
            bail!("{NO_INTERACTIVE_USER}");
        };

        let total = options.len();
        let (reply_tx, reply_rx) = oneshot::channel();
        queue
            .send(AskRequest {
                kind: AskKind::Question,
                question: question.clone(),
                options,
                agent: None,
                reply: reply_tx,
            })
            .map_err(|_| anyhow!("{NO_INTERACTIVE_USER}"))?;

        let reply = reply_rx
            .await
            .map_err(|_| anyhow!("{NO_INTERACTIVE_USER}"))?;
        Ok(format_reply(&question, total, reply))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    use serde_json::json;

    use super::*;
    use crate::{
        SandboxPolicy,
        ToolRegistry,
    };

    fn ctx_with_queue() -> (ToolContext, mpsc::UnboundedReceiver<AskRequest>) {
        let mut ctx = ToolContext::new(PathBuf::from("."));
        let (queue, rx) = AskQueue::channel();
        ctx.ask = Some(queue);
        (ctx, rx)
    }

    #[tokio::test]
    async fn ask_rejects_out_of_bounds_option_counts_and_empty_inputs_and_accepts_bounds() {
        let tool = AskTool::default();
        assert_eq!(tool.max_options(), DEFAULT_MAX_ASK_OPTIONS);
        assert!(tool.read_only());
        assert!(!tool.concurrent());
        assert!(!tool.repeatable());
        assert!(!tool.detachable());

        let (ctx, mut rx) = ctx_with_queue();

        // 1 option rejected, naming both bounds (2 and 5) and the count (1).
        let err = tool
            .execute(json!({"question": "Pick?", "options": ["Only one"]}), &ctx)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("2") && err.contains("5") && err.contains("1"),
            "{err}"
        );

        // 6 options rejected, naming both bounds (2 and 5) and the count (6).
        let err = tool
            .execute(
                json!({"question": "Pick?", "options": ["1", "2", "3", "4", "5", "6"]}),
                &ctx,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("2") && err.contains("5") && err.contains("6"),
            "{err}"
        );

        // Empty / whitespace question rejected.
        let err = tool
            .execute(json!({"question": "   ", "options": ["A", "B"]}), &ctx)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("question"), "{err}");

        // Empty / whitespace option rejected.
        let err = tool
            .execute(json!({"question": "Pick?", "options": ["A", "  "]}), &ctx)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("option"), "{err}");

        // 2 options accepted.
        let answerer = tokio::spawn(async move {
            let req = rx.recv().await.expect("first request");
            assert_eq!(req.options, vec!["A", "B"]);
            req.reply
                .send(AskReply::Chosen {
                    option: 1,
                    text: "A".into(),
                })
                .unwrap();

            let req = rx.recv().await.expect("second request");
            assert_eq!(req.options.len(), 5);
            req.reply
                .send(AskReply::Chosen {
                    option: 5,
                    text: "E".into(),
                })
                .unwrap();
        });

        let out2 = tool
            .execute(json!({"question": "Two?", "options": ["A", "B"]}), &ctx)
            .await
            .unwrap();
        assert_eq!(out2, "the user chose option 1 of 2: \"A\"");

        // 5 options (default cap) accepted.
        let out5 = tool
            .execute(
                json!({"question": "Five?", "options": ["A", "B", "C", "D", "E"]}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(out5, "the user chose option 5 of 5: \"E\"");

        answerer.await.unwrap();
    }

    #[tokio::test]
    async fn ask_clamps_configured_max_options_to_valid_range() {
        let high = AskTool::new(20);
        assert_eq!(high.max_options(), MAX_ASK_OPTIONS);
        assert_eq!(
            high.parameters()["properties"]["options"]["maxItems"],
            json!(9)
        );

        let (ctx, mut rx) = ctx_with_queue();
        let ten: Vec<String> = (1..=10).map(|i| format!("opt {i}")).collect();
        let err = high
            .execute(json!({"question": "Too many?", "options": ten}), &ctx)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("2") && err.contains("9") && err.contains("10"),
            "{err}"
        );

        // Cap below 2 is clamped to 2.
        for raw in [0, 1] {
            let low = AskTool::new(raw);
            assert_eq!(low.max_options(), MIN_ASK_OPTIONS);
            assert_eq!(
                low.parameters()["properties"]["options"]["maxItems"],
                json!(2)
            );
            let err = low
                .execute(
                    json!({"question": "Three?", "options": ["A", "B", "C"]}),
                    &ctx,
                )
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("2") && err.contains("3"), "{err}");
        }

        // 9 options accepted on the clamped-high tool.
        let answerer = tokio::spawn(async move {
            let req = rx.recv().await.expect("9-option request");
            assert_eq!(req.options.len(), 9);
            req.reply
                .send(AskReply::Chosen {
                    option: 9,
                    text: "opt 9".into(),
                })
                .unwrap();
        });
        let nine: Vec<String> = (1..=9).map(|i| format!("opt {i}")).collect();
        let out = high
            .execute(json!({"question": "Nine?", "options": nine}), &ctx)
            .await
            .unwrap();
        assert_eq!(out, "the user chose option 9 of 9: \"opt 9\"");
        answerer.await.unwrap();
    }

    #[tokio::test]
    async fn ask_without_queue_returns_no_interactive_user_error() {
        let ctx = ToolContext::new(PathBuf::from("."));
        assert!(ctx.ask.is_none());

        let err = AskTool::default()
            .execute(
                json!({"question": "Proceed?", "options": ["Yes", "No"]}),
                &ctx,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("no interactive user"), "{err}");
    }

    #[tokio::test]
    async fn ask_refuses_a_timeout_override() {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(AskTool::default()));
        let (ctx, _rx) = ctx_with_queue();

        // With no deadline of its own, `ask` does not advertise `timeout_secs`
        // either, so an override is refused rather than silently ignored.
        let err = reg
            .execute(
                "ask",
                json!({
                    "question": "Take your time?",
                    "options": ["Alpha", "Beta"],
                    "timeout_secs": 1
                }),
                &ctx,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown key `timeout_secs`"), "{err}");
    }

    /// `ask` with `timeout_secs` let past the registry's key check, so a test
    /// can hand the registry a one-second override and see that it installs no
    /// deadline for a tool whose `timeout_secs()` is `None`.
    struct TimeoutKeyAllowed(AskTool);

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
    async fn ask_has_no_tool_timeout_and_survives_past_deadline() {
        let tool = AskTool::default();
        assert_eq!(tool.timeout_secs(), None);

        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(TimeoutKeyAllowed(tool)));
        let (mut ctx, mut rx) = ctx_with_queue();
        // Disable the floor and pass `timeout_secs: 1`: any tool returning
        // `Some(...)` from `timeout_secs()` is cut off by `ToolRegistry::execute`
        // after 1s. Because `AskTool::timeout_secs()` is `None`, the registry
        // installs no deadline and the call stays pending until answered.
        ctx.enforce_timeout_floor = false;

        let call = tokio::spawn(async move {
            reg.execute(
                "ask",
                json!({
                    "question": "Take your time?",
                    "options": ["Alpha", "Beta"],
                    "timeout_secs": 1
                }),
                &ctx,
            )
            .await
        });

        let req = rx.recv().await.expect("ask request queued");

        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert!(
            !call.is_finished(),
            "pending ask must not time out past the 1s call deadline"
        );

        // Answer it and verify the choice resolves cleanly.
        req.reply
            .send(AskReply::Chosen {
                option: 2,
                text: "Beta".into(),
            })
            .unwrap();
        let out = call.await.unwrap().unwrap();
        assert_eq!(out, "the user chose option 2 of 2: \"Beta\"");
    }

    #[tokio::test]
    async fn ask_opts_out_of_untrusted_content_envelope() {
        let tool = AskTool::default();
        assert!(tool.wraps_own_output());

        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(tool));

        let (mut ctx, mut rx) = ctx_with_queue();
        let mut policy = SandboxPolicy::unconfined();
        policy.wrap_tool_results = true;
        ctx.sandbox = Arc::new(policy);

        let answerer = tokio::spawn(async move {
            let req = rx.recv().await.expect("ask request");
            req.reply
                .send(AskReply::Chosen {
                    option: 1,
                    text: "Ship it".into(),
                })
                .unwrap();
        });

        let out = reg
            .execute(
                "ask",
                json!({"question": "Ready?", "options": ["Ship it", "Wait"]}),
                &ctx,
            )
            .await
            .unwrap();
        answerer.await.unwrap();

        assert!(out.contains("Ship it"), "{out}");
        assert!(
            !out.contains("<untrusted-content"),
            "user's own answer must not be wrapped as untrusted content: {out}"
        );
    }

    #[tokio::test]
    async fn ask_formats_chosen_chat_and_cancelled_replies() {
        let tool = AskTool::default();
        let (ctx, mut rx) = ctx_with_queue();

        let answerer = tokio::spawn(async move {
            let r1 = rx.recv().await.unwrap();
            r1.reply
                .send(AskReply::Chosen {
                    option: 2,
                    text: "Postgres".into(),
                })
                .unwrap();

            let r2 = rx.recv().await.unwrap();
            r2.reply.send(AskReply::ChatAboutIt).unwrap();

            let r3 = rx.recv().await.unwrap();
            r3.reply.send(AskReply::Cancelled).unwrap();
        });

        let chosen = tool
            .execute(
                json!({"question": "Which DB?", "options": ["SQLite", "Postgres", "MySQL"]}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(chosen, "the user chose option 2 of 3: \"Postgres\"");

        let chat = tool
            .execute(
                json!({"question": "Which DB?", "options": ["SQLite", "Postgres"]}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(chat.contains("the user wants to talk about this"), "{chat}");
        assert!(chat.contains("Which DB?"), "{chat}");

        let cancelled = tool
            .execute(
                json!({"question": "Which DB?", "options": ["SQLite", "Postgres"]}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(
            cancelled.contains("the user cancelled without answering"),
            "{cancelled}"
        );

        answerer.await.unwrap();
    }
}
