//! Sending the main agent's instruction to one of its own sub-agents.

use super::*;

/// Send a main agent's instruction to one of its own sub-agents. This is the one
/// path behind `session_message`'s `target: task#<id>` route: delivered as a
/// plain user-like orchestrator instruction (never a peer or untrusted wrapper),
/// preserving queue/wake/retention/cap/attachment/refusal semantics.
pub(crate) fn send_subagent_instruction(
    live: &AgentRegistry,
    max_attachment_bytes: Option<usize>,
    id: u64,
    prompt: &str,
    args: &serde_json::Value,
    ctx: &hrdr_tools::ToolContext,
) -> anyhow::Result<String> {
    // Which agent this id names, and the model it runs on — one lookup, so
    // the attachments are judged against the sub-agent's own model rather
    // than the parent's (they can differ, `task` takes a `model` argument).
    // An id naming nothing stops here, before the files are read: a file
    // error about a task that does not exist would send the model off fixing
    // the wrong problem.
    let target = live.with(|entries| {
        entries
            .iter()
            .find(|e| e.bg_id == Some(id))
            .map(|e| (e.key, e.model.clone()))
    });
    let Some((key, model)) = target else {
        let view_only_reason = live.with(|entries| {
            entries.iter().find_map(|e| {
                let restored = e.restored.as_ref()?;
                (e.is_view_only_restored() && restored.record.spawn_bg_id == id).then(|| {
                    (
                        restored.record.label.clone(),
                        restored.rebuild_error.clone(),
                    )
                })
            })
        });
        if let Some((label, Some(reason))) = view_only_reason {
            anyhow::bail!(
                "background task #{id} ({label}) is view-only: {reason}. {}",
                running_tasks_hint(live)
            );
        }
        anyhow::bail!(
            "no background task #{id}. Ids come from `agent`'s own return value. \
             {RESTORED_RUNS_ARE_VIEW_ONLY} {}",
            running_tasks_hint(live)
        );
    };
    let attachments = attachments_arg(args, ctx, &model, max_attachment_bytes)?;
    // Built by the one builder a user's own message goes through
    // (`hrdr_app::Outgoing::into_steer`), and delivered by the one deliverer
    // (`AgentRegistry::send_prompt`): a message the main agent sends to a
    // sub-agent is a message from the user in lieu of the user, so it takes
    // the user's path rather than a parallel one.
    let message = Steer::plain(prompt).with_labelled_attachments(attachments);
    // Read before the send, so it describes the run the message reached rather
    // than a turn the message itself may have started.
    let background = background_activity(live);
    let activity = live.with(|entries| {
        entries
            .iter()
            .find(|e| e.key == key)
            .and_then(|e| tool_activity(e, background.get(&key)))
    });
    match live.send_prompt(key, crate::Envelope::orchestrator(message)) {
        Some(PromptDelivery::Delivered) => Ok(match activity {
            Some(activity) => {
                format!("Queued instruction for background task #{id}. It is {activity}.")
            }
            None => format!("Queued instruction for background task #{id}."),
        }),
        // The message alone is over the queue's whole budget: waiting for the
        // agent to drain cannot help, so the caller has to change the message.
        Some(PromptDelivery::TooLarge) => anyhow::bail!(
            "background task #{id} was not messaged: the message is larger than the \
             sub-agent's queue can hold, even when it is empty — shorten it or split it \
             into several messages. {}",
            running_tasks_hint(live)
        ),
        // The agent is live but its queue is at its bound: the prompt is not
        // delivered and no turn was started, which is a different thing to say
        // than the run being gone.
        Some(PromptDelivery::QueueFull) => anyhow::bail!(
            "background task #{id} was not messaged: the sub-agent's queue is full, so the \
             prompt was not delivered. Try again once its turn has drained what is queued. {}",
            running_tasks_hint(live)
        ),
        // Finished or cancelled, and past its retention window: its agent is
        // gone, so there is nothing left to run a turn. Which of the two it
        // was decides what happened to the report: a cancelled run's was
        // discarded, a finished one's was either delivered when it settled or
        // is still owed. Read off the entry, because the background row that
        // also knew is pruned before the entry is.
        Some(PromptDelivery::Declined) => {
            let (cancelled, delivered) = live.with(|entries| {
                entries
                    .iter()
                    .find(|e| e.bg_id == Some(id))
                    .map_or((false, true), |e| (e.retention.cancelled, e.delivered))
            });
            if cancelled {
                anyhow::bail!(
                    "background task #{id} was cancelled and is no longer retained — a \
                     cancelled run cannot be messaged. Its report was discarded when it was \
                     cancelled, so none is coming; to continue the work with its context, \
                     spawn a fresh task. {}",
                    running_tasks_hint(live)
                )
            }
            // Why it accepts no more messages is not always a window: a run whose
            // turn failed — or which a cancel took with its report still owed —
            // settled with no wait left behind it, and says so rather than naming
            // a window it was never messageable in. Under the never-release
            // sentinel there is likewise no window to name. All
            // three come from one read of the entry, so the toast in the pane
            // and this refusal cannot name different ends for the same state.
            let situation = match live.decline_reason(key) {
                Some(crate::DeclineReason::NothingWaiting) => {
                    "has finished with nothing left to steer — its turn failed, or a cancel \
                     took the wait it had, so no further prompt can reach it."
                        .to_string()
                }
                Some(crate::DeclineReason::WindowClosed(window)) => format!(
                    "has finished and is no longer retained — a run accepts follow-up \
                     messages only within its retention window ({window}) from the moment it \
                     settles."
                ),
                Some(crate::DeclineReason::NoWindow) => {
                    "has finished and is no longer accepting messages — this session never \
                     releases a finished run, so one accepts follow-up messages only while its \
                     own turn is still waiting for a prompt; a turn that failed or was cancelled \
                     leaves nothing to message."
                        .to_string()
                }
                // Released between the refusal and this read: a prune won the race,
                // so there is no state left to describe.
                None => anyhow::bail!(
                    "background task #{id} has finished and been released — there is \
                     nothing left to steer. {}",
                    running_tasks_hint(live)
                ),
            };
            if delivered {
                anyhow::bail!(
                    "background task #{id} {situation} Its result was delivered to you \
                     automatically when it settled; to continue the work with its context, \
                     spawn a fresh task. {}",
                    running_tasks_hint(live)
                );
            }
            // Released with its report still owed: saying it was delivered
            // would send the parent looking for an answer it does not have.
            anyhow::bail!(
                "background task #{id} {situation} Its result is still owed to you and \
                 will be delivered, so there is nothing to redo; to continue the work with \
                 its context, spawn a fresh task. {}",
                running_tasks_hint(live)
            )
        }
        // Released between the lookup above and the send: gone, not finished.
        None => anyhow::bail!(
            "no background task #{id}. Ids come from `agent`'s own return value. \
             {RESTORED_RUNS_ARE_VIEW_ONLY} {}",
            running_tasks_hint(live)
        ),
    }
}

/// What `session_message` says about restored rows when an unknown id is passed:
/// runs that rebuilt live carry a newly minted `task#N`, while runs that stayed
/// view-only have no task id and cannot be steered.
const RESTORED_RUNS_ARE_VIEW_ONLY: &str = "Restored runs that rebuilt live receive a fresh task id; any run that stayed view-only has no task id.";
