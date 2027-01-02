//! ACP session lifecycle, prompt conversion, tool-output formatting, and
//! permission forwarding over [`hrdr_tools::AskQueue`].

use std::path::PathBuf;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use hrdr_llm::ChatMessage;
use hrdr_tools::{
    AskKind,
    AskQueue,
    AskReply,
    AskRequest,
    MAX_ASK_OPTIONS,
};
use serde_json::Value;
use tokio::sync::oneshot;

use super::{
    AcpClient,
    AcpCommandInfo,
    AcpConfigOption,
    AcpServerSpec,
    ContentBlock,
    PermissionOption,
    PermissionOptionKind,
    PermissionOutcome,
    PermissionRequestParams,
    SessionModeState,
};

/// Live ACP subprocess session owned by an [`crate::Agent`].
///
/// Reused across turns while `(spec, cwd)` matches; dropped (closing the
/// transport and killing any spawned child process via [`AcpClient`]'s `Drop`)
/// on provider switch, `clear()`, `set_cwd()`, or `Agent` drop.
pub(crate) struct AcpSession {
    pub(crate) spec: AcpServerSpec,
    pub(crate) cwd: PathBuf,
    pub(crate) client: Arc<AcpClient>,
    pub(crate) session_id: String,
    pub(crate) model_id: Option<String>,
    pub(crate) modes: Option<SessionModeState>,
    /// The session's current ACP config options (`configOptions`), seeded from
    /// `session/new` / `session/load` / `session/resume` and updated by
    /// `config_option_update` and `session/set_config_option` replies.
    pub(crate) config_options: Vec<AcpConfigOption>,
    /// Whether the session result advertised a `models` state. A session
    /// without one switches models through its `category: "model"` config
    /// option instead of `session/set_model`.
    pub(crate) models_advertised: bool,
    pub(crate) tier: Option<String>,
    pub(crate) available_commands: Vec<AcpCommandInfo>,
    /// The auth methods the server advertised in `initialize`, kept so an
    /// `authRequired` (`-32000`) turn error can name them.
    pub(crate) auth_methods: Vec<super::AcpAuthMethod>,
    /// Whether the server can resume or load this session in a new process, so
    /// the agent holding it may be dropped.
    pub(crate) reopenable: bool,
    /// The session's reported cost so far, per currency, shared with the
    /// running turn's [`super::cost::AcpTurnCost`].
    pub(crate) cost: Arc<std::sync::Mutex<super::cost::AcpCostTracker>>,
    /// An earlier metered turn did work but reported no USD cost, so this
    /// session's agent is known not to price its turns.
    pub(crate) reported_no_cost: bool,
    /// Whether the agent accepts image content blocks in `session/prompt`;
    /// false only when it explicitly advertised `promptCapabilities.image:
    /// false`. Agents that omit `promptCapabilities` keep receiving images,
    /// intentionally deviating from the ACP spec's default-false
    /// `promptCapabilities` for compatibility.
    pub(crate) supports_image_prompt: bool,
    pub(crate) _mcp_bridge: Option<super::mcp_bridge::AcpMcpBridge>,
}

impl AcpSession {
    /// Replace the session's config options and keep the state they advertise
    /// in sync: a `category: "model"` option's non-blank current value becomes
    /// [`Self::model_id`], and a `category: "mode"` option replaces
    /// [`Self::modes`] with its current value and choices. An empty batch is
    /// ignored, so an empty or malformed `config_option_update` never wipes
    /// the cached options.
    pub(crate) fn apply_config_options(&mut self, config_options: Vec<AcpConfigOption>) {
        if config_options.is_empty() {
            return;
        }
        if let Some(model_id) = super::config_options_model_state(&config_options)
            .and_then(|models| models.current_model_id)
            .filter(|id| !id.trim().is_empty())
        {
            self.model_id = Some(model_id);
        }
        if let Some(modes) = super::config_options_mode_state(&config_options) {
            self.modes = Some(modes);
        }
        self.config_options = config_options;
    }

    /// Record `mode_id` as the current mode while keeping the mode state and a
    /// `category: "mode"` config option's `current_value` in agreement.
    pub(crate) fn set_current_mode(&mut self, mode_id: &str) {
        match &mut self.modes {
            Some(modes) => modes.current_mode_id = Some(mode_id.to_string()),
            None => {
                self.modes = Some(SessionModeState {
                    current_mode_id: Some(mode_id.to_string()),
                    available_modes: Vec::new(),
                });
            }
        }
        if let Some(option) = self
            .config_options
            .iter_mut()
            .find(|option| option.category.as_deref() == Some("mode"))
        {
            option.current_value = Some(mode_id.to_string());
        }
    }

    /// The session's last reported cumulative cost per currency.
    pub(crate) fn reported_cost(&self) -> std::collections::BTreeMap<String, f64> {
        self.cost
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .totals()
            .clone()
    }
}

/// Drop guard that sends `session/cancel` to the ACP server if an in-flight
/// `session/prompt` turn is aborted (dropped) before completing.
pub(crate) struct AcpCancelGuard {
    pub(crate) client: Arc<AcpClient>,
    pub(crate) session_id: String,
    pub(crate) completed: bool,
}

impl Drop for AcpCancelGuard {
    fn drop(&mut self) {
        if !self.completed
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            let client = Arc::clone(&self.client);
            let session_id = self.session_id.clone();
            handle.spawn(async move {
                let _ = client.session_cancel(&session_id).await;
            });
        }
    }
}

/// Convert newly delivered user/peer `ChatMessage`s (plus any image
/// attachments) into ACP `session/prompt` content blocks.
pub(crate) fn messages_to_acp_blocks(messages: &[ChatMessage]) -> Vec<ContentBlock> {
    let mut blocks = Vec::new();
    for msg in messages {
        for attachment in &msg.attachments {
            if attachment.media_type().is_image() {
                blocks.push(ContentBlock::image(
                    STANDARD.encode(attachment.bytes()),
                    attachment.media_type().mime(),
                ));
            }
        }
        if let Some(text) = msg.content.as_deref()
            && !text.is_empty()
        {
            blocks.push(ContentBlock::text(text));
        }
    }
    blocks
}

/// Auto-select an approval option for `--yolo` (`SandboxMode::None`) sessions:
/// prefer the first `allow_once` or `allow_always` option, falling back to the
/// first option if none carries an allow kind, or `Cancelled` when empty.
pub(crate) fn auto_approve_permission(options: &[PermissionOption]) -> PermissionOutcome {
    let picked = options
        .iter()
        .find(|opt| {
            matches!(
                opt.kind,
                PermissionOptionKind::AllowOnce | PermissionOptionKind::AllowAlways
            )
        })
        .or_else(|| options.first());
    match picked {
        Some(opt) => PermissionOutcome::Selected {
            option_id: opt.option_id.clone(),
        },
        None => PermissionOutcome::Cancelled,
    }
}

/// Format a concise user-facing prompt string for an incoming ACP
/// `session/request_permission` `toolCall` payload.
pub(crate) fn format_permission_question(tool_call: &Value) -> String {
    let title = tool_call
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let kind = tool_call
        .get("kind")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let detail = tool_call
        .get("rawInput")
        .and_then(|v| {
            v.get("command")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| (!v.is_null()).then(|| v.to_string()))
        })
        .filter(|s| !s.trim().is_empty());

    match (title.or(kind), detail) {
        (Some(name), Some(input)) => format!("Allow ACP tool `{name}`?\n{input}"),
        (Some(name), None) => format!("Allow ACP tool `{name}`?"),
        (None, Some(input)) => format!("Allow ACP tool request?\n{input}"),
        (None, None) => "Allow ACP tool request?".to_string(),
    }
}

/// Resolve an incoming ACP `session/request_permission` request.
///
/// - In `--yolo` mode (`auto_approve == true`): immediately selects an allow
///   option via [`auto_approve_permission`] without prompting.
/// - In normal mode: forwards the question and options through `ask_queue`
///   when attached (interactive TUI), mapping the user's chosen option back to
///   [`PermissionOutcome::Selected`]. Returns [`PermissionOutcome::Cancelled`]
///   on `Esc`/cancel, "Chat about this", dropped channel, empty options, or
///   headless runs with no `AskQueue`.
pub(crate) async fn resolve_acp_permission(
    params: PermissionRequestParams,
    auto_approve: bool,
    ask_queue: Option<AskQueue>,
) -> PermissionOutcome {
    if auto_approve {
        return auto_approve_permission(&params.options);
    }
    if params.options.is_empty() {
        return PermissionOutcome::Cancelled;
    }
    let Some(queue) = ask_queue else {
        return PermissionOutcome::Cancelled;
    };

    let shown: Vec<&PermissionOption> = params.options.iter().take(MAX_ASK_OPTIONS).collect();
    let labels: Vec<String> = shown
        .iter()
        .map(|opt| {
            let trimmed = opt.name.trim();
            if trimmed.is_empty() {
                opt.option_id.clone()
            } else {
                trimmed.to_string()
            }
        })
        .collect();
    let question = format_permission_question(&params.tool_call);

    let (reply_tx, reply_rx) = oneshot::channel();
    if queue
        .send(AskRequest::new(
            AskKind::ProviderPermission {
                title: params
                    .tool_call
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
            },
            question,
            labels,
            Some(reply_tx),
        ))
        .is_err()
    {
        return PermissionOutcome::Cancelled;
    }

    match reply_rx.await {
        Ok(AskReply::Chosen { option, .. }) => {
            if let Some(picked) = option.checked_sub(1).and_then(|idx| shown.get(idx)) {
                PermissionOutcome::Selected {
                    option_id: picked.option_id.clone(),
                }
            } else {
                PermissionOutcome::Cancelled
            }
        }
        Ok(AskReply::ChatAboutIt | AskReply::Cancelled) | Err(_) => PermissionOutcome::Cancelled,
    }
}

/// Extract displayable text from an ACP `tool_call_update`'s `rawOutput` or
/// `content` fields, rendering `type: "diff"` entries as unified diffs.
pub(crate) fn format_acp_tool_output(
    raw_output: Option<&Value>,
    content: Option<&Value>,
) -> String {
    if let Some(raw) = raw_output
        && !raw.is_null()
    {
        return match raw {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
    }
    let Some(content) = content.filter(|v| !v.is_null()) else {
        return String::new();
    };
    if let Some(s) = content.as_str() {
        return s.to_string();
    }
    if let Some(items) = content.as_array() {
        let mut parts = Vec::new();
        for item in items {
            if item.get("type").and_then(Value::as_str) == Some("diff") {
                let path = item
                    .get("path")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("file");
                let old_text = item.get("oldText").and_then(Value::as_str).unwrap_or("");
                let new_text = item.get("newText").and_then(Value::as_str).unwrap_or("");
                let diff = hrdr_tools::unified_diff(path, old_text, new_text);
                if !diff.is_empty() {
                    parts.push(diff.trim_end_matches('\n').to_string());
                }
                continue;
            }
            if let Some(text) = item
                .pointer("/content/text")
                .or_else(|| item.get("text"))
                .and_then(Value::as_str)
                && !text.is_empty()
            {
                parts.push(text.to_string());
            }
        }
        if !parts.is_empty() {
            return parts.join("\n");
        }
    }
    content.to_string()
}

/// Format file path(s) from an ACP tool call's `locations` array for display in
/// tool args: read/edit path fallback, grep `path` hint, and the `locations`
/// detail row (or the bare args string when the args object is empty).
pub(crate) fn format_acp_locations(locations: &[Value]) -> String {
    let mut paths = Vec::new();
    for loc in locations {
        if let Some(path) = loc
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Some(line) = loc.get("line").and_then(Value::as_u64) {
                paths.push(format!("{path}:{line}"));
            } else {
                paths.push(path.to_string());
            }
        }
    }
    paths.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn format_acp_tool_output_renders_diff_content_block_with_path() {
        let content = json!([
            {
                "type": "diff",
                "path": "src/lib.rs",
                "oldText": "fn greet() {\n    println!(\"old\");\n}\n",
                "newText": "fn greet() {\n    println!(\"new\");\n}\n"
            }
        ]);
        let rendered = format_acp_tool_output(None, Some(&content));
        assert!(rendered.contains("--- a/src/lib.rs"), "{rendered}");
        assert!(rendered.contains("+++ b/src/lib.rs"), "{rendered}");
        assert!(rendered.contains("-    println!(\"old\");"), "{rendered}");
        assert!(rendered.contains("+    println!(\"new\");"), "{rendered}");
    }

    #[test]
    fn format_acp_tool_output_renders_nested_and_plain_text_content_blocks() {
        let content = json!([
            {
                "type": "content",
                "content": { "type": "text", "text": "first line" }
            },
            {
                "text": "second line"
            }
        ]);
        assert_eq!(
            format_acp_tool_output(None, Some(&content)),
            "first line\nsecond line"
        );
    }

    #[test]
    fn format_acp_locations_joins_paths_and_optional_lines() {
        let locations = vec![
            json!({ "path": "src/main.rs", "line": 12 }),
            json!({ "path": "README.md" }),
            json!({ "path": "   " }),
        ];
        assert_eq!(
            format_acp_locations(&locations),
            "src/main.rs:12, README.md"
        );
    }

    fn test_session() -> AcpSession {
        let (c2s_client, _c2s_server) = tokio::io::duplex(1024);
        let (_, s2c_client) = tokio::io::duplex(1024);
        let client = Arc::new(AcpClient::from_io(
            tokio::io::BufReader::new(s2c_client),
            c2s_client,
        ));
        AcpSession {
            spec: crate::acp::AcpServerSpec {
                name: "fake".to_string(),
                command: "true".to_string(),
                args: Vec::new(),
                env: Default::default(),
                billing: crate::acp::AcpBilling::Subscription,
                billing_configured: false,
                reports_cost: true,
                auth_methods: Vec::new(),
            },
            cwd: PathBuf::from("/"),
            client,
            session_id: "sess-mode".to_string(),
            model_id: None,
            modes: None,
            config_options: Vec::new(),
            models_advertised: false,
            tier: None,
            available_commands: Vec::new(),
            auth_methods: Vec::new(),
            reopenable: false,
            cost: Arc::new(std::sync::Mutex::new(
                crate::acp::cost::AcpCostTracker::seeded(Default::default()),
            )),
            reported_no_cost: false,
            supports_image_prompt: false,
            _mcp_bridge: None,
        }
    }

    fn mode_option() -> AcpConfigOption {
        serde_json::from_value(json!({
            "id": "mode",
            "name": "Mode",
            "category": "mode",
            "currentValue": "default",
            "options": [
                { "value": "default", "name": "Default" },
                { "value": "plan", "name": "Plan" }
            ]
        }))
        .expect("mode config option")
    }

    #[tokio::test]
    async fn set_current_mode_keeps_a_mode_config_option_in_sync() {
        let mut session = test_session();
        session.apply_config_options(vec![mode_option()]);

        session.set_current_mode("plan");

        assert_eq!(
            session
                .modes
                .as_ref()
                .and_then(|modes| modes.current_mode_id.as_deref()),
            Some("plan")
        );
        assert_eq!(
            session.config_options[0].current_value.as_deref(),
            Some("plan"),
            "the mode config option's current value follows the mode update"
        );
        assert_eq!(
            session
                .modes
                .as_ref()
                .map(|modes| modes.available_modes.len()),
            Some(2),
            "the choices advertised by the config option survive"
        );
    }

    #[tokio::test]
    async fn set_current_mode_creates_modes_state_without_a_mode_config_option() {
        let mut session = test_session();
        assert!(session.modes.is_none());
        assert!(session.config_options.is_empty());

        session.set_current_mode("plan");

        let modes = session.modes.expect("set_current_mode creates modes state");
        assert_eq!(modes.current_mode_id.as_deref(), Some("plan"));
        assert!(modes.available_modes.is_empty());
    }

    #[tokio::test]
    async fn set_current_mode_syncs_a_mode_config_option_without_modes_state() {
        let mut session = test_session();
        session.config_options = vec![mode_option()];
        assert!(session.modes.is_none());

        session.set_current_mode("plan");

        let modes = session.modes.expect("set_current_mode creates modes state");
        assert_eq!(modes.current_mode_id.as_deref(), Some("plan"));
        assert_eq!(
            session.config_options[0].current_value.as_deref(),
            Some("plan"),
            "the mode config option's current value is synced"
        );
    }
}
