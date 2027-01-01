//! The `ask` tool: queues a question with a bounded list of options for the
//! interactive user and returns at once, so the turn carries on while the
//! question waits for an answer.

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
    SessionIds,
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
    /// A question with model-supplied options ([`AskTool`]): queued, not
    /// blocking.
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

impl AskKind {
    /// Whether the tool call that asked is waiting for the answer: a guardrail
    /// approval and a provider permission gate safety and block until settled,
    /// while a queued question's tool call has already returned and its answer
    /// arrives later as a message.
    pub fn is_blocking(&self) -> bool {
        !matches!(self, Self::Question)
    }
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
    /// The id [`AskQueue::send`] minted for this request from the session's id
    /// counter; shown to the user as `question#N`. Zero until it is queued.
    pub id: u64,
    pub kind: AskKind,
    pub question: String,
    pub options: Vec<String>,
    /// The agent asking, when its queue was tagged with one.
    pub agent: Option<hrdr_transcript::AgentRef>,
    /// The channel a blocking ask waits on. `None` for a queued question
    /// ([`AskKind::Question`]): its tool call has already returned, so the
    /// frontend delivers the answer to the asking agent as a message instead.
    pub reply: Option<oneshot::Sender<AskReply>>,
}

impl AskRequest {
    /// A request for `kind`, which [`AskQueue::send`] gives its id and the
    /// asking agent's tag.
    pub fn new(
        kind: AskKind,
        question: String,
        options: Vec<String>,
        reply: Option<oneshot::Sender<AskReply>>,
    ) -> Self {
        Self {
            id: 0,
            kind,
            question,
            options,
            agent: None,
            reply,
        }
    }
}

/// Cloneable sender handle carried on [`ToolContext::ask`] so [`AskTool`] can
/// hand questions to the interactive frontend.
#[derive(Debug, Clone)]
pub struct AskQueue {
    tx: mpsc::UnboundedSender<AskRequest>,
    owner: Option<hrdr_transcript::AgentRef>,
    /// The session's id counter, shared with the session it belongs to so an
    /// ask's id never repeats an agent key, a `task#N` or a question the user
    /// already answered.
    ids: SessionIds,
}

impl AskQueue {
    /// Wrap an existing unbounded sender, minting ids from a fresh counter.
    pub fn new(tx: mpsc::UnboundedSender<AskRequest>) -> Self {
        Self {
            tx,
            owner: None,
            ids: SessionIds::new(),
        }
    }

    /// Create a connected `(AskQueue, UnboundedReceiver<AskRequest>)` pair,
    /// minting ids from a fresh counter.
    pub fn channel() -> (Self, mpsc::UnboundedReceiver<AskRequest>) {
        Self::channel_with_ids(SessionIds::new())
    }

    /// Create a connected pair whose asks take their ids from `ids`, the
    /// session's own counter.
    pub fn channel_with_ids(ids: SessionIds) -> (Self, mpsc::UnboundedReceiver<AskRequest>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            Self {
                tx,
                owner: None,
                ids,
            },
            rx,
        )
    }

    /// A clone of this queue that tags every request it sends with `owner`.
    pub fn with_owner(&self, owner: hrdr_transcript::AgentRef) -> Self {
        Self {
            tx: self.tx.clone(),
            owner: Some(owner),
            ids: self.ids.clone(),
        }
    }

    /// Enqueue a question for the frontend and return the id it was given
    /// (`question#N`). Returns `Err` if the frontend's receiver has been
    /// dropped.
    pub fn send(&self, mut request: AskRequest) -> Result<u64, AskSendError> {
        let id = self.ids.next();
        request.id = id;
        if request.agent.is_none() {
            request.agent.clone_from(&self.owner);
        }
        self.tx.send(request).map_err(|_| AskSendError)?;
        Ok(id)
    }
}

/// Queue a question with a bounded list of options for the interactive user.
///
/// The tool returns as soon as the question is queued (`question#N`): there is
/// no answer yet, and the turn carries on with work that needs no user input.
/// The user's answer reaches the asking agent later as a message naming the
/// question, so this never blocks a turn.
///
/// Overrides [`Tool::wraps_own_output`] to `true`, like `shell`: the reply the
/// user gives is their own, not untrusted third-party content, so it opts out
/// of the registry's untrusted-content envelope.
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

#[async_trait]
impl Tool for AskTool {
    fn name(&self) -> &'static str {
        "ask"
    }

    fn description(&self) -> &'static str {
        "Ask the user a question with a short list of options when a decision would block the \
         work. The question is queued for the user and the tool returns at once: there is no \
         answer yet. Carry on with work that needs no user input, and do not ask it again — the \
         user's answer arrives later as a message naming the question's id (`question#N`). The \
         user may instead pick to chat about it, or dismiss it. Unavailable in headless runs \
         (returns an error when no interactive user is attached)."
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

    /// Overrides [`Tool::timeout_secs`] to `None`: the tool returns as soon as
    /// the question is queued, so it has no deadline of its own and advertises
    /// no `timeout_secs` for the model to set.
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

        let id = queue
            .send(AskRequest::new(AskKind::Question, question, options, None))
            .map_err(|_| anyhow!("{NO_INTERACTIVE_USER}"))?;
        Ok(format!(
            "question#{id} is queued for the user — there is no answer yet. Carry on with work \
             that needs no user input, and do not ask this question again; the user's answer \
             reaches you later as a message naming question#{id}."
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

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

        // 2 options accepted, trimmed, and queued without waiting for an answer.
        let out2 = tool
            .execute(json!({"question": "Two?", "options": [" A ", " B "]}), &ctx)
            .await
            .unwrap();
        let req = rx.try_recv().expect("first question queued");
        assert_eq!(req.options, vec!["A", "B"]);
        assert_eq!(req.question, "Two?");
        assert_eq!(req.kind, AskKind::Question);
        assert!(req.reply.is_none(), "a queued question waits for no one");
        assert!(
            out2.contains(&format!("question#{}", req.id)),
            "the tool result names the id the host reports: {out2}"
        );
        assert!(out2.contains("no answer yet"), "{out2}");

        // 5 options (default cap) accepted.
        let out5 = tool
            .execute(
                json!({"question": "Five?", "options": ["A", "B", "C", "D", "E"]}),
                &ctx,
            )
            .await
            .unwrap();
        let req = rx.try_recv().expect("second question queued");
        assert_eq!(req.options.len(), 5);
        assert!(out5.contains(&format!("question#{}", req.id)), "{out5}");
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
        let nine: Vec<String> = (1..=9).map(|i| format!("opt {i}")).collect();
        high.execute(json!({"question": "Nine?", "options": nine}), &ctx)
            .await
            .unwrap();
        let req = rx.try_recv().expect("9-option question queued");
        assert_eq!(req.options.len(), 9);
    }

    #[tokio::test]
    async fn ask_queue_mints_each_request_id_from_the_session_counter() {
        let ids = SessionIds::new();
        // An id the session already spent on something else.
        let spent = ids.next();
        let (queue, mut rx) = AskQueue::channel_with_ids(ids.clone());

        let first = queue
            .send(AskRequest::new(
                AskKind::Question,
                "Which DB?".to_string(),
                vec!["SQLite".to_string(), "Postgres".to_string()],
                None,
            ))
            .expect("first request queued");
        assert_eq!(
            first,
            spent + 1,
            "the queue mints from the session counter, not a counter of its own"
        );
        let queued = rx.recv().await.expect("first request arrives");
        assert_eq!(queued.id, first, "the request carries the id send returned");

        let second = queue
            .send(AskRequest::new(
                AskKind::Question,
                "And which cache?".to_string(),
                vec!["Memory".to_string(), "Redis".to_string()],
                None,
            ))
            .expect("second request queued");
        assert_eq!(
            second,
            first + 1,
            "each request takes the counter's next id"
        );
        assert_eq!(
            queue
                .with_owner(hrdr_transcript::AgentRef::Main)
                .send(AskRequest::new(
                    AskKind::Question,
                    "Third?".to_string(),
                    vec!["A".to_string(), "B".to_string()],
                    None,
                )),
            Ok(second + 1),
            "a tagged clone shares the same counter"
        );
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
    async fn ask_returns_a_queued_result_without_waiting_for_an_answer() {
        let tool = AskTool::default();
        let (ctx, mut rx) = ctx_with_queue();

        // No answer task runs: the tool must return anyway, naming the question
        // the frontend was given, and the request waits with no reply channel.
        let out = tool
            .execute(
                json!({"question": "Which DB?", "options": ["SQLite", "Postgres"]}),
                &ctx,
            )
            .await
            .expect("ask returns once the question is queued");
        let req = rx.try_recv().expect("the question reached the frontend");
        assert_eq!(req.question, "Which DB?");
        assert_eq!(req.options, vec!["SQLite", "Postgres"]);
        assert_eq!(req.kind, AskKind::Question);
        assert!(
            req.reply.is_none(),
            "a queued question leaves no tool waiting for a reply"
        );
        assert!(
            out.contains(&format!("question#{}", req.id)),
            "the result names the queued question: {out}"
        );
        assert!(
            out.contains("Carry on with work that needs no user input"),
            "the model is told to keep working: {out}"
        );
    }

    #[tokio::test]
    async fn ask_opts_out_of_untrusted_content_envelope() {
        let tool = AskTool::default();
        assert!(tool.wraps_own_output());

        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(tool));

        let (mut ctx, _rx) = ctx_with_queue();
        let mut policy = SandboxPolicy::unconfined();
        policy.wrap_tool_results = true;
        ctx.sandbox = Arc::new(policy);

        let out = reg
            .execute(
                "ask",
                json!({"question": "Ready?", "options": ["Ship it", "Wait"]}),
                &ctx,
            )
            .await
            .unwrap();

        assert!(out.contains("queued for the user"), "{out}");
        assert!(
            !out.contains("<untrusted-content"),
            "ask's own queued result must not be wrapped as untrusted content: {out}"
        );
    }
}
