//! Delivering one queued message into the turn.

use super::*;

/// Byte budget for per-turn **relevance recall** injected alongside the opening
/// user message (the full text of the most relevant memories). It stays small
/// next to the always-loaded pointer index (~25 KB) while giving the model room
/// for a few complete facts; recall truncates/drops entries to never exceed it.
const MEMORY_RECALL_BUDGET: usize = 4 * 1024;

impl Agent {
    /// Deliver one queued envelope into the turn: a verified peer send is framed
    /// for its trust scenario (never the external untrusted wrapper) and recorded
    /// as peer provenance, with no human prompt processing; a background report
    /// is context recorded as tool provenance,
    /// with no hook, recall or [`AgentEvent::Steered`]; a user message is
    /// (opening only) run through the `user_prompt` hook, then emitted as
    /// [`AgentEvent::Steered`] carrying the display form and pushed — with its
    /// history provenance — into history.
    ///
    /// The single path a queued message takes to reach the model, whether it
    /// opens a turn or steers one already in flight — so a normal message and a
    /// steering message are the same thing (a queued message), differing only in
    /// *when* they are drained. Both announce themselves with `Steered`, so every
    /// user turn is in the event stream.
    ///
    /// Returns `Err` (typed [`UserPromptHookBlocked`]) only when a `user_prompt`
    /// hook blocks the turn (opening only); a mid-turn steer never runs the hook,
    /// so it never blocks.
    pub(crate) async fn deliver_user_message<F: FnMut(AgentEvent)>(
        &mut self,
        envelope: Envelope,
        opening: bool,
        on_event: &mut F,
    ) -> Result<()> {
        if envelope.is_peer_control() {
            return Ok(());
        }
        let Envelope {
            from,
            body: msg,
            content_type,
            peer_attachments,
        } = envelope;
        // Routing is explicit for every origin rather than "peer vs everything
        // else": a background report or a harness nudge is not the user speaking.
        // Taking the user path below would give either `user_prompt` hooks,
        // memory recall and a human-looking `Steered` row it must not have.
        match &from {
            Origin::Peer(sender, kind) => {
                let text = PeerMessage {
                    sender: sender.clone(),
                    body: msg.sent,
                    content_type: content_type
                        .unwrap_or_else(|| crate::messaging::DEFAULT_CONTENT_TYPE.to_string()),
                    attachments: peer_attachments,
                }
                .framed_for(*kind);
                on_event(AgentEvent::PeerDelivered {
                    sender: sender.clone(),
                    text: text.clone(),
                });
                self.push_user_message(text, MessageOrigin::Peer);
                return Ok(());
            }
            // A report is context, not a turn, and a harness note (`/goal
            // <text>`'s) is the harness speaking: no hook, no recall, no
            // `Steered` row — exactly what a direct push with that provenance
            // does.
            Origin::Tool(_) | Origin::System => {
                self.push_user_message(msg.sent, from.message_origin());
                return Ok(());
            }
            Origin::User | Origin::Orchestrator => {}
        }
        let mut sent = msg.sent;
        // The user's original text, before any hook/recall augmentation — recall
        // keys on what the user actually typed, not the expanded form.
        let query = sent.clone();
        // `user_prompt` hooks see the message before the turn starts: a block
        // (exit 2, or fail-closed on timeout / spawn failure / crash) fails
        // the turn before anything enters history; hook stdout rides along as
        // extra context for the model (the frontend still displays only what
        // the user typed). This fires for the turn opener, not for a mid-turn
        // steer — preserving today's behavior.
        if opening
            && !sent.trim().is_empty()
            && self.has_event_hooks(hrdr_tools::HookEvent::UserPrompt)
        {
            let payload = serde_json::json!({
                "event": "user_prompt",
                "prompt": sent,
                "cwd": self.ctx.cwd.display().to_string(),
                "model": self.client.model,
            });
            let out = hrdr_tools::run_event_hooks(
                &self.event_hooks,
                hrdr_tools::HookEvent::UserPrompt,
                None,
                &payload,
                &self.ctx.cwd,
            )
            .await;
            for note in out.notes {
                on_event(AgentEvent::Notice(note));
            }
            if let Some(reason) = out.block {
                return Err(UserPromptHookBlocked { reason }.into());
            }
            if !out.context.is_empty() {
                sent.push_str("\n\n[hook context]\n");
                sent.push_str(&out.context.join("\n"));
            }
        }
        // Relevance recall (opening only, same shape as the hook context above):
        // surface the full text of the memories most relevant to the user's
        // original message into the model-facing `sent`, so it has the facts, not
        // just the always-loaded pointer index. Keyed on `query` (what the user
        // typed), never the hook-augmented text. `recall` is sync `std::fs` over
        // small files and best-effort — safe to call here without `spawn_blocking`.
        // The transcript/`Steered` display stays `msg.display`; a mid-turn steer
        // never recalls (guarded on `opening`, exactly like the hook).
        // The project root goes through the context's claimer so a folder a
        // colliding cwd claimed since session start re-resolves to its hashed
        // sibling; a failed resolution falls back to the stored root instead of
        // dropping recall.
        if opening
            && self.memory_enabled
            && self.sandbox_mode != hrdr_tools::SandboxMode::Jail
            && !query.trim().is_empty()
        {
            let project_memory = hrdr_tools::memory::project_root(&self.ctx, false)
                .ok()
                .flatten()
                .or_else(|| self.ctx.memory_project.clone());
            if let Some(block) = hrdr_tools::memory::recall(
                project_memory.as_deref(),
                self.ctx.memory_global.as_deref(),
                &query,
                MEMORY_RECALL_BUDGET,
            ) {
                sent.push_str("\n\n");
                sent.push_str(&block);
            }
        }
        // The model reads the expanded (`sent`) form; the transcript shows what was
        // typed (`display`). The origin marker records WHO sent a message, not when
        // it arrived.
        on_event(AgentEvent::Steered(msg.display));
        self.push_user_message_with(sent, from.message_origin(), msg.attachments);
        Ok(())
    }
}
