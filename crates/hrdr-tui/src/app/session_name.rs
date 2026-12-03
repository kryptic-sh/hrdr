//! The model's `rename_session` tool.
//!
//! A session named from its first message (or its directory) may be renamed by
//! the agent when the work has moved on. A name the user set — `/rename`,
//! `/new <name>` — is pinned: retention must not purge it and the agent must not
//! quietly replace it, so the tool refuses and asks the user to do it.

use std::sync::{Arc, Mutex};

use anyhow::{Result, bail};
use async_trait::async_trait;
use hrdr_tools::{Tool, ToolContext};
use serde_json::{Value, json};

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
}

#[async_trait]
impl Tool for RenameSessionTool {
    fn name(&self) -> &'static str {
        "rename_session"
    }

    fn description(&self) -> &'static str {
        "Rename this session so its name matches what the work has become. Only an \
         automatically derived name can be changed: a name the user set is refused, \
         and you should ask them to rename it with `/rename` instead."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "The new session name, a few words."
                }
            },
            "required": ["name"]
        })
    }

    /// It changes session metadata, not the working tree — the same reading of
    /// `read_only` the `todo` tool uses. It is still serialized (`concurrent`
    /// false): the last rename of a batch is the one that should survive.
    fn read_only(&self) -> bool {
        true
    }

    fn concurrent(&self) -> bool {
        false
    }

    async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<String> {
        let raw = args.get("name").and_then(Value::as_str).unwrap_or_default();
        // One line, no control characters and no bidi/zero-width/invisible marks:
        // the name reaches the status bar and the name stored in the session
        // file. `/rename` keeps whatever the editor submitted; this path does not.
        let filtered: String = raw
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .filter(|c| {
                !c.is_control()
                    && !matches!(
                        c,
                        '\u{00ad}'
                            | '\u{061c}'
                            | '\u{180e}'
                            | '\u{200b}'..='\u{200f}'
                            | '\u{2028}'..='\u{202e}'
                            | '\u{2060}'..='\u{206f}'
                            | '\u{1bca0}'..='\u{1bca3}'
                            | '\u{1d173}'..='\u{1d17a}'
                            | '\u{fff9}'..='\u{fffb}'
                            | '\u{e0000}'..='\u{e007f}'
                            | '\u{feff}'
                    )
            })
            .collect();
        // Trim before capping, so 60 leading spaces cannot swallow the word.
        let name: String = filtered
            .trim()
            .chars()
            .take(hrdr_agent::SESSION_NAME_MAX_CHARS)
            .collect();
        if name.is_empty() {
            bail!("`name` must be a non-empty session name");
        }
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
        Ok(format!("session renamed to {name:?}"))
    }
}

/// Give the interactive main agent the tool. `state` is the cell the app keeps
/// current as sessions open, resume and are renamed by the user.
pub(crate) fn register_tools(agent: &mut hrdr_agent::Agent, state: SharedSessionName) {
    agent.register_tool(Arc::new(RenameSessionTool { state }));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> ToolContext {
        ToolContext::new(".")
    }

    #[tokio::test]
    async fn an_auto_named_session_accepts_a_rename() {
        let state = shared();
        let call = RenameSessionTool {
            state: state.clone(),
        };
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
        let error = RenameSessionTool { state }
            .execute(json!({"name": "release checks"}), &ctx())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("named by the user"), "{error}");
    }

    #[tokio::test]
    async fn an_empty_name_is_refused_and_a_long_one_is_capped() {
        let state = shared();
        let tool = RenameSessionTool {
            state: state.clone(),
        };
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
        RenameSessionTool {
            state: state.clone(),
        }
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
}
