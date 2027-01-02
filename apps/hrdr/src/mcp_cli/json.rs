//! JSON projections of the seam's snapshot, report and turn outcome types for
//! the MCP session tools.

use hrdr_agent::session_host::TurnOutcome;
use hrdr_agent::{
    AgentUsage,
    FailureKind,
    SessionPolicy,
    SessionReport,
    SessionSnapshot,
    SessionStatus,
};
use serde_json::{
    Value,
    json,
};

/// The wire spelling of a session status.
pub(crate) fn status_str(status: &SessionStatus) -> &'static str {
    match status {
        SessionStatus::Idle => "idle",
        SessionStatus::Running { .. } => "running",
        SessionStatus::Waiting { .. } => "waiting",
        SessionStatus::Compacting => "compacting",
        SessionStatus::Cancelling => "cancelling",
    }
}

fn failure_kind_str(kind: FailureKind) -> &'static str {
    match kind {
        FailureKind::MaxCost => "max_cost",
        FailureKind::Config => "config",
        FailureKind::Provider => "provider",
        FailureKind::Hook => "hook",
    }
}

/// A turn outcome as a tagged JSON object.
pub(crate) fn outcome_json(outcome: &TurnOutcome) -> Value {
    match outcome {
        TurnOutcome::Ended(reason) => json!({
            "status": "ended",
            "reason": reason.as_str(),
        }),
        TurnOutcome::Cancelled => json!({ "status": "cancelled" }),
        TurnOutcome::Failed { kind, message, .. } => json!({
            "status": "failed",
            "kind": failure_kind_str(*kind),
            "message": message,
        }),
    }
}

/// Usage counters as JSON, with the shared session spend folded in.
pub(crate) fn usage_json(usage: &AgentUsage) -> Value {
    serde_json::to_value(usage).unwrap_or(Value::Null)
}

/// The policy as JSON.
pub(crate) fn policy_json(policy: &SessionPolicy) -> Value {
    serde_json::to_value(policy).unwrap_or(Value::Null)
}

/// A full session snapshot as JSON.
pub(crate) fn snapshot_json(snapshot: &SessionSnapshot) -> Value {
    json!({
        "session_id": snapshot.id.as_str(),
        "cwd": snapshot.cwd.display().to_string(),
        "model": snapshot.model.to_string(),
        "status": status_str(&snapshot.status),
        "queued": snapshot.queued,
        "last_turn": snapshot.last_turn.as_ref().map(outcome_json),
        "event_head": snapshot.event_head.get(),
        "updated_at_ms": snapshot.updated_at_ms,
        "usage": usage_json(&snapshot.usage),
        "cost_usd": snapshot.cost_usd,
        "cost_partial": snapshot.cost_partial,
        "max_cost_usd": snapshot.max_cost_usd,
        "policy": policy_json(&snapshot.policy),
        "trusted": snapshot.trusted,
    })
}

/// A session report as JSON; `error` is omitted when there is none.
pub(crate) fn report_json(report: &SessionReport) -> Value {
    let mut value = json!({
        "final_text": report.final_text,
        "from_cursor": report.from_cursor.get(),
        "turn_end": report.turn_end.as_ref().map(outcome_json),
        "usage": usage_json(&report.usage),
        "cost_usd": report.cost_usd,
        "cost_partial": report.cost_partial,
    });
    if let Some(error) = &report.error {
        value["error"] = Value::String(error.clone());
    }
    if report.missed_events > 0 {
        value["missed_events"] = report.missed_events.into();
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_report_names_missed_events_only_when_there_are_some() {
        let report = |missed_events| {
            report_json(&SessionReport {
                final_text: String::new(),
                from_cursor: hrdr_agent::EventCursor::new(0),
                turn_end: None,
                usage: Default::default(),
                cost_usd: 0.0,
                cost_partial: false,
                error: None,
                missed_events,
            })
        };
        assert_eq!(report(3)["missed_events"], 3);
        assert!(report(0).get("missed_events").is_none());
    }
}
