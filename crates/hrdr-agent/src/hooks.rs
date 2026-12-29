//! Lifecycle event hooks — extracted from [`Agent`] into its own module to keep
//! `lib.rs` manageable.

use crate::{
    Agent,
    AgentEvent,
};

/// A `user_prompt` hook blocked the turn before it started.
///
/// Typed so a frontend can classify it as a generic failure rather than a
/// provider error, without matching the message text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserPromptHookBlocked {
    /// The hook's reason (exit-2 output, timeout, spawn failure, or crash).
    pub reason: String,
}

impl std::fmt::Display for UserPromptHookBlocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "blocked by user_prompt hook: {}", self.reason)
    }
}

impl std::error::Error for UserPromptHookBlocked {}

impl Agent {
    /// Whether any lifecycle hook is registered for `event` — the cheap check
    /// that keeps the hookless common path free of payload building.
    pub(crate) fn has_event_hooks(&self, event: hrdr_tools::HookEvent) -> bool {
        self.event_hooks.iter().any(|h| h.event == event)
    }

    /// Run every registered hook for `event` with the shared
    /// `{"event", "cwd", "model"}` payload, returning the failure notes (blocked
    /// output first, then stderr/notes). Keeps the hookless early-out, so the
    /// common path never builds the payload.
    async fn run_hooks(&self, event: hrdr_tools::HookEvent) -> Vec<String> {
        if !self.has_event_hooks(event) {
            return Vec::new();
        }
        let payload = serde_json::json!({
            "event": event.as_str(),
            "cwd": self.ctx.cwd.display().to_string(),
            "model": self.client.model,
        });
        let run =
            hrdr_tools::run_event_hooks(&self.event_hooks, event, None, &payload, &self.ctx.cwd);
        // Dropping the run kills the hook in progress, as an interrupted turn
        // does, and starts none of the rest.
        let out = tokio::select! {
            biased;
            () = self.servers.retired() => return Vec::new(),
            out = run => out,
        };
        out.notes.into_iter().chain(out.block).collect()
    }

    /// Run the `turn_end` hooks (both turn exits call this just before
    /// `TurnDone`). Failures surface as notices; nothing here can block.
    pub(crate) async fn fire_turn_end_hooks<F: FnMut(AgentEvent)>(&self, on_event: &mut F) {
        for note in self.run_hooks(hrdr_tools::HookEvent::TurnEnd).await {
            on_event(AgentEvent::Notice(note));
        }
    }

    /// Run the `session_start`/`session_end` hooks — driven by the frontend
    /// (the agent doesn't know when a session opens or the app quits). Returns
    /// the failure notes for the frontend to display. Retiring the agent
    /// ([`crate::AgentHandle::retire`]) stops these and the `turn_end` hooks, which
    /// then return nothing.
    pub async fn run_session_hooks(&self, event: hrdr_tools::HookEvent) -> Vec<String> {
        self.run_hooks(event).await
    }
}
