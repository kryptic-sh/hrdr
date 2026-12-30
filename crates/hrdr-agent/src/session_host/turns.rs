//! One agent turn's task: lock the agent handle, run the agent, catch a panic,
//! close open tools, classify the outcome and hand the guard to `finish_turn`,
//! which ends the registry turn after releasing the host state lock and then
//! settles the host state under it.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use futures_util::FutureExt;
use tokio::task::JoinHandle;

use super::AgentRef;
use super::host::SessionHost;
use super::types::{
    FailureKind,
    TurnOutcome,
};
use crate::{
    AgentEvent,
    ERROR_NOTICE_MARKER,
    RunGuard,
    StampedEvent,
};

/// Spawn the task that runs one reserved turn on `key`, gated until the host
/// registers its handle so a cancel/close can never miss a turn that has not
/// started. Returns the task handle and the gate's sender.
pub(super) fn launch_turn(
    host: &Arc<SessionHost>,
    agent_ref: AgentRef,
    key: u64,
    generation: u64,
    turn_id: u64,
) -> Result<(JoinHandle<()>, tokio::sync::oneshot::Sender<()>), ()> {
    let runtime = tokio::runtime::Handle::try_current().map_err(|_| ())?;
    let host = Arc::clone(host);
    let (go, ready) = tokio::sync::oneshot::channel();
    let handle = runtime.spawn(async move {
        if ready.await.is_err() {
            return;
        }
        // Keep the guard alive across `finish_turn`: `finish_turn` releases the
        // host state lock before calling `registry.end_turn(key)`, then settles
        // the host state, so the guard's drop must not clear `running` ahead of
        // that. The guard checks `turn_generation` on drop, so once a follow-up turn's
        // reservation has bumped the generation, the drop is a no-op.
        let (outcome, _guard) = run_turn(&host, key, generation).await;
        host.finish_turn(&agent_ref, key, turn_id, generation, outcome)
            .await;
    });
    Ok((handle, go))
}

async fn run_turn(host: &Arc<SessionHost>, key: u64, generation: u64) -> (TurnOutcome, RunGuard) {
    let registry = host.registry.clone();
    let guard = RunGuard::new(registry.clone(), key, generation);
    let Some((agent, mailbox)) = registry.handle(key) else {
        return (
            TurnOutcome::Failed {
                kind: FailureKind::Config,
                message: format!("agent {key} is not available"),
                panicked: false,
            },
            guard,
        );
    };
    let live = registry.clone();
    let result = AssertUnwindSafe(async move {
        let mut guard = agent.lock().await;
        let recorder = live.clone();
        let mut on_event = move |event: StampedEvent| {
            recorder.record(key, event);
        };
        let outcome = guard.run(mailbox, &mut on_event).await;
        let end_reason = guard.last_turn_end();
        match outcome {
            Ok(()) => TurnOutcome::Ended(end_reason),
            Err(error) => {
                let kind = classify_failure(&error);
                let message = crate::redact_secrets(&format!("{error:#}"), &host.redaction_secrets);
                for event in live.open_tool_ends(key, &message) {
                    live.record(key, event);
                }
                live.record(
                    key,
                    AgentEvent::Notice(format!("{ERROR_NOTICE_MARKER}{message}")),
                );
                live.record(key, AgentEvent::TurnDone);
                TurnOutcome::Failed {
                    kind,
                    message,
                    panicked: false,
                }
            }
        }
    })
    .catch_unwind()
    .await;
    let outcome = match result {
        Ok(outcome) => outcome,
        Err(payload) => {
            let message = crate::redact_secrets(
                &format!(
                    "turn crashed: {}",
                    crate::registry::panic_message(&*payload)
                ),
                &host.redaction_secrets,
            );
            for event in registry.open_tool_ends(key, &message) {
                registry.record(key, event);
            }
            registry.record(
                key,
                AgentEvent::Notice(format!("{ERROR_NOTICE_MARKER}{message}")),
            );
            registry.record(key, AgentEvent::TurnDone);
            TurnOutcome::Failed {
                kind: FailureKind::Provider,
                message,
                panicked: true,
            }
        }
    };
    (outcome, guard)
}

fn classify_failure(error: &anyhow::Error) -> FailureKind {
    if error.downcast_ref::<crate::BudgetCapReached>().is_some() {
        FailureKind::MaxCost
    } else if error
        .downcast_ref::<crate::UnpricedBudgetRefusal>()
        .is_some()
    {
        FailureKind::Config
    } else if error
        .downcast_ref::<crate::UserPromptHookBlocked>()
        .is_some()
    {
        FailureKind::Hook
    } else {
        FailureKind::Provider
    }
}
