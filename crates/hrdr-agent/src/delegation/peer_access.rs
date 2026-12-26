//! The `agent_peer_access` tool and the messaging tools a sub-agent gets.

use super::*;

/// `agent_peer_access`: grant or revoke sibling peer messaging access for a
/// background sub-agent (same-session siblings only).
pub(crate) struct TaskPeerAccessTool {
    pub(crate) live: AgentRegistry,
}

#[async_trait::async_trait]
impl hrdr_tools::Tool for TaskPeerAccessTool {
    fn name(&self) -> &'static str {
        "agent_peer_access"
    }
    fn description(&self) -> &'static str {
        "Grant or revoke peer messaging access for a live background sub-agent by its `id` \
         (as returned by `agent`). Peer access is off by default: when granted, the sub-agent \
         may list and message its live sibling sub-agents via `session_list` and \
         `session_message` (`target`: `task#<id>`). It does not gate the sub-agent messaging \
         its own main agent (`target`: `main`), nor main-to-own-sub-agent instructions, and \
         sub-agents cannot message other sessions. Access is revoked automatically when the \
         task ends, is cancelled, or is released. Every relayed message is recorded on your \
         transcript as an observational notice without steering your turn."
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "id": {
                    "type": "integer",
                    "description": "The background sub-agent task id, as returned by `agent`."
                },
                "grant": {
                    "type": "boolean",
                    "description": "Set true to grant peer messaging access, or false to revoke it."
                }
            },
            "required": ["id", "grant"],
            "additionalProperties": false
        })
    }
    fn read_only(&self) -> bool {
        false
    }
    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: &hrdr_tools::ToolContext,
    ) -> anyhow::Result<String> {
        let id = required_id_arg("agent_peer_access", &args, &self.live)?;
        let grant = args.get("grant").and_then(|v| v.as_bool()).ok_or_else(|| {
            anyhow::anyhow!("agent_peer_access needs a boolean `grant` (true or false)")
        })?;

        let non_subagent = {
            let tasks = ctx
                .background_tasks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            tasks
                .iter()
                .find(|t| t.id == id && t.kind != hrdr_tools::BackgroundKind::Task)
                .map(|t| t.kind)
        };
        if let Some(kind) = non_subagent {
            let noun = match kind {
                hrdr_tools::BackgroundKind::Command => "background shell command",
                hrdr_tools::BackgroundKind::Tool => "background tool call",
                hrdr_tools::BackgroundKind::Cron => "scheduled cron run",
                hrdr_tools::BackgroundKind::WatchRun { .. } => "background watch's run report",
                hrdr_tools::BackgroundKind::Task => "sub-agent",
            };
            anyhow::bail!(
                "#{id} is a {noun}, not a sub-agent — `agent_peer_access` only applies to \
                 background sub-agents."
            );
        }

        let Some(key) = self.live.key_for_bg(id) else {
            anyhow::bail!(
                "no live background sub-agent task#{id}. {}",
                running_tasks_hint(&self.live)
            );
        };

        let info = self.live.with(|entries| {
            entries.iter().find(|e| e.key == key).map(|e| {
                (
                    e.label.clone(),
                    e.sandbox == hrdr_tools::SandboxMode::Jail,
                    e.running || e.retention.linger.is_some(),
                )
            })
        });
        let Some((label, is_jailed, is_live)) = info else {
            anyhow::bail!(
                "no live background sub-agent task#{id}. {}",
                running_tasks_hint(&self.live)
            );
        };

        if !self.live.set_peer_access(key, grant) {
            if is_jailed {
                anyhow::bail!("task#{id} ({label}) is jailed and cannot be granted peer access.");
            }
            if !is_live {
                anyhow::bail!(
                    "task#{id} ({label}) has ended and is no longer accepting peer access."
                );
            }
            anyhow::bail!("could not update peer access for task#{id} ({label}).");
        }

        if grant {
            Ok(format!(
                "Granted peer messaging access to task#{id} ({label}). It can now list and \
                 message live sibling sub-agents via `session_list` and `session_message` \
                 (`target`: `task#<id>`); access is revoked automatically when the task ends. \
                 It can already message its own main agent."
            ))
        } else {
            Ok(format!(
                "Revoked peer messaging access from task#{id} ({label})."
            ))
        }
    }
}

/// Register the role-aware messaging tools (`session_list` and
/// `session_message`) on a delegated sub-agent. They expose only the sub-agent's
/// own main agent and (with `peer_access`) its siblings, and never cross-session
/// targets.
///
/// Jailed sub-agents never receive message tools: jail containment forbids
/// cross-agent messaging.
pub(super) fn register_subagent_peer_tools(sub: &mut Agent, live: AgentRegistry, caller_key: u64) {
    if sub.sandbox_mode == hrdr_tools::SandboxMode::Jail {
        return;
    }
    sub.tools
        .register(Arc::new(crate::session_tools::SessionListTool {
            live: live.clone(),
            caller: crate::session_tools::CallerRole::Subagent { key: caller_key },
        }));
    sub.tools
        .register(Arc::new(crate::session_tools::SessionMessageTool {
            live,
            caller: crate::session_tools::CallerRole::Subagent { key: caller_key },
            max_attachment_bytes: None,
        }));
    sub.refresh_system_prompt_in_place();
}
