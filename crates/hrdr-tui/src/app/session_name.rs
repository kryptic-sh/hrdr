//! The model's `session_rename` tool.
//!
//! A session named from its first message (or its directory) may be renamed by
//! the agent when the work has moved on. A name the user set — `/rename`,
//! `/new <name>` — is pinned: retention must not purge it and the agent must not
//! quietly replace it, so the tool refuses and asks the user to do it.

use std::sync::{
    Arc,
    Mutex,
};

use anyhow::{
    Result,
    anyhow,
    bail,
};
use async_trait::async_trait;
use hrdr_agent::messaging::CONTENT_TYPE_SESSION_RENAME;
use hrdr_tools::{
    Tool,
    ToolContext,
};
use serde_json::{
    Value,
    json,
};

use super::messaging_tools::{
    MessagingView,
    RemoteMessaging,
    format_send_status,
    resolve_target_optional,
    running,
    send_remote_text,
};

/// The app's authoritative mirror of the name policy, shared with the tool.
#[derive(Debug, Default)]
pub(crate) struct SessionNameState {
    /// Whether the user set the current name; such a name is never renamed.
    pub(crate) named_by_user: bool,
    /// A rename the model asked for, applied by the app on the next turn save.
    pub(crate) pending: Option<String>,
    /// Bumped whenever the policy is set authoritatively (a user rename, an
    /// adopted session). A deferred `/clear` reset captures it and only resets
    /// if nothing pinned the cell in between.
    pub(crate) generation: u64,
}

pub(crate) type SharedSessionName = Arc<Mutex<SessionNameState>>;

pub(crate) fn shared() -> SharedSessionName {
    Arc::new(Mutex::new(SessionNameState::default()))
}

pub(crate) struct RenameSessionTool {
    pub(crate) state: SharedSessionName,
    pub(crate) messaging: Option<MessagingView>,
    pub(crate) remote: Option<RemoteMessaging>,
}

fn optional_non_empty_str(args: &Value, field: &str) -> Result<Option<String>> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                bail!("session_rename `{field}` must be a non-empty string when provided");
            }
            Ok(Some(trimmed.to_owned()))
        }
        Some(_) => bail!("session_rename `{field}` must be a string"),
    }
}

#[async_trait]
impl Tool for RenameSessionTool {
    fn name(&self) -> &'static str {
        "session_rename"
    }

    fn description(&self) -> &'static str {
        "Rename this session — or another live local or paired remote session — so its \
         name matches what the work has become. Omit `session_id`, `cwd`, and `peer` to \
         rename the current session. Supply `session_id` and/or `cwd` (plus optional \
         `peer` for a paired remote machine) to send a signed rename request to another \
         session without waking its model. Only an automatically derived name can be \
         changed: a name the user set is pinned and refused."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "The new session name, a few words."
                },
                "session_id": {
                    "type": "string",
                    "description": "Optional target peer session_id (from `session_list`) to rename another session instead of this one."
                },
                "cwd": {
                    "type": "string",
                    "description": "Optional target peer working directory (from `session_list`) to narrow or identify a local peer session."
                },
                "peer": {
                    "type": "string",
                    "description": "Optional paired remote peer name (from `session_list` `peers`) for cross-machine rename. Requires `session_id`."
                }
            },
            "required": ["name"],
            "additionalProperties": false
        })
    }

    /// It changes session metadata, not the working tree — the same reading of
    /// `read_only` the todo tools use. It is still serialized (`concurrent`
    /// false): the last rename of a batch is the one that should survive.
    fn read_only(&self) -> bool {
        true
    }

    fn concurrent(&self) -> bool {
        false
    }

    async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<String> {
        let raw = args.get("name").and_then(Value::as_str).unwrap_or_default();
        let name = hrdr_agent::sanitize_display_label(raw);
        if name.is_empty() {
            bail!("`name` must be a non-empty session name");
        }
        let session_id = optional_non_empty_str(&args, "session_id")?;
        let cwd = optional_non_empty_str(&args, "cwd")?;
        let peer = optional_non_empty_str(&args, "peer")?;

        if session_id.is_none() && cwd.is_none() && peer.is_none() {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.named_by_user {
                bail!(
                    "this session was named by the user, so its name is pinned; ask them to \
                     rename it with `/rename`"
                );
            }
            state.pending = Some(name.clone());
            return Ok(format!("session renamed to {name:?}"));
        }

        let body = json!({ "name": name }).to_string();
        if let Some(peer_name) = peer {
            let Some(target_session_id) = session_id else {
                bail!("session_rename with `peer` requires `session_id`");
            };
            return send_remote_text(
                self.remote.as_ref(),
                &peer_name,
                &target_session_id,
                body,
                Some(CONTENT_TYPE_SESSION_RENAME),
            )
            .await;
        }

        let Some(view) = &self.messaging else {
            bail!(
                "session messaging is not running for this session: it is disabled \
                 (`session_messaging`), or it failed to start and said why"
            );
        };
        let runtime = running(view).await?;
        let target = resolve_target_optional(
            runtime.discover_detailed().await?,
            &runtime.descriptor().endpoint,
            session_id.as_deref(),
            cwd.as_deref(),
        )?;
        let status = runtime
            .send_with_content_type(&target, CONTENT_TYPE_SESSION_RENAME, body)
            .await
            .map_err(|error| {
                anyhow!(
                    "delivery outcome unknown ({error}); the rename request may have arrived, \
                     so do not resend it automatically"
                )
            })?;
        let (status, meaning) = format_send_status(status);
        Ok(json!({
            "status": status,
            "name": name,
            "session_id": target.session_id,
            "meaning": meaning,
        })
        .to_string())
    }
}

/// Give the interactive main agent the tool. `state` is the cell the app keeps
/// current as sessions open, resume and are renamed by the user.
pub(crate) fn register_tools(
    agent: &mut hrdr_agent::Agent,
    state: SharedSessionName,
    messaging: Option<MessagingView>,
    remote: Option<RemoteMessaging>,
) {
    agent.register_tool(Arc::new(RenameSessionTool {
        state,
        messaging,
        remote,
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> ToolContext {
        ToolContext::new(".")
    }

    fn local_tool(state: SharedSessionName) -> RenameSessionTool {
        RenameSessionTool {
            state,
            messaging: None,
            remote: None,
        }
    }

    #[tokio::test]
    async fn an_auto_named_session_accepts_a_rename() {
        let state = shared();
        let call = local_tool(state.clone());
        let out = call
            .execute(json!({"name": "  release checks  "}), &ctx())
            .await
            .unwrap();
        assert!(out.contains("release checks"), "{out}");
        assert_eq!(
            state.lock().unwrap().pending.as_deref(),
            Some("release checks")
        );
    }

    #[tokio::test]
    async fn a_user_named_session_refuses_the_rename() {
        let state = shared();
        state.lock().unwrap().named_by_user = true;
        let error = local_tool(state)
            .execute(json!({"name": "release checks"}), &ctx())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("named by the user"), "{error}");
    }

    #[tokio::test]
    async fn an_empty_name_is_refused_and_a_long_one_is_capped() {
        let state = shared();
        let tool = local_tool(state.clone());
        assert!(tool.execute(json!({"name": "   "}), &ctx()).await.is_err());
        // A whitespace-only string with a valid word past the cap is refused only
        // if trimming happens before the cap.
        let padded = format!("{}release", " ".repeat(hrdr_agent::SESSION_NAME_MAX_CHARS));
        assert!(tool.execute(json!({"name": padded}), &ctx()).await.is_ok());

        let long = "x".repeat(hrdr_agent::SESSION_NAME_MAX_CHARS + 20);
        tool.execute(json!({"name": long}), &ctx()).await.unwrap();
        let pending = state.lock().unwrap().pending.clone().unwrap();
        assert_eq!(pending.chars().count(), hrdr_agent::SESSION_NAME_MAX_CHARS);
    }

    #[tokio::test]
    async fn the_name_is_one_line_without_control_or_bidi_characters() {
        let state = shared();
        local_tool(state.clone())
            .execute(
                // ESC is a control char; RLO, ZWSP and one char from each of the
                // U+2060, U+1BCA0 and U+1D173 ranges are invisible and must go.
                json!({"name": "a\u{1b}[2Jb\u{202e}\u{200b}\u{2060}\u{1bca0}\u{1d173}\nsecond"}),
                &ctx(),
            )
            .await
            .unwrap();
        assert_eq!(state.lock().unwrap().pending.as_deref(), Some("a[2Jb"));
    }

    #[tokio::test]
    async fn peer_rename_refuses_when_messaging_is_disabled_or_name_is_empty() {
        let state = shared();
        let tool = local_tool(state);

        let err = tool
            .execute(
                json!({"name": "worker-1", "session_id": "target-1"}),
                &ctx(),
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("session messaging is not running"), "{err}");

        let err = tool
            .execute(json!({"name": "   ", "session_id": "target-1"}), &ctx())
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("non-empty session name"), "{err}");
    }

    #[tokio::test]
    async fn peer_rename_delivers_signed_control_envelope_to_local_peer() {
        use hrdr_agent::messaging::Messaging;
        use hrdr_tools::local_ipc::UserDirectory;

        let sender_mailbox = hrdr_agent::Mailbox::new();
        let target_mailbox = hrdr_agent::Mailbox::new();
        let sender_rt = Arc::new(
            Messaging::start(
                UserDirectory::open().unwrap(),
                format!("rename-sender-{}", std::process::id()),
                "orchestrator".into(),
                "/orchestrator".into(),
                sender_mailbox,
            )
            .await
            .unwrap(),
        );
        let target_id = format!("rename-target-{}", std::process::id());
        let target_rt = Messaging::start(
            UserDirectory::open().unwrap(),
            target_id.clone(),
            "old-name".into(),
            "/worker/repo".into(),
            target_mailbox.clone(),
        )
        .await
        .unwrap();

        let (_tx, view) = tokio::sync::watch::channel(Some(sender_rt.clone()));
        let state = shared();
        let tool = RenameSessionTool {
            state: state.clone(),
            messaging: Some(view),
            remote: None,
        };

        let out = tool
            .execute(
                json!({
                    "name": "  backend api \u{202e}\nignored  ",
                    "session_id": target_id,
                    "cwd": "/worker/repo",
                }),
                &ctx(),
            )
            .await
            .unwrap();
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["status"], "accepted", "{out}");
        assert_eq!(parsed["name"], "backend api", "{out}");
        assert!(
            state.lock().unwrap().pending.is_none(),
            "peer rename must not rename the caller's own session"
        );

        let delivered = target_mailbox
            .try_recv()
            .expect("rename control envelope arrived in target mailbox");
        assert!(delivered.is_session_rename());
        assert_eq!(
            delivered.content_type.as_deref(),
            Some(CONTENT_TYPE_SESSION_RENAME)
        );
        let payload: Value = serde_json::from_str(&delivered.body.sent).unwrap();
        assert_eq!(payload["name"], "backend api");

        target_rt.close().await;
        sender_rt.close().await;
    }
}
