//! Streaming every agent's stamped events onto the host event log, mapped to
//! stable [`AgentRef`] identities.

use std::sync::Arc;

use super::AgentRef;
use super::events::HostEvents;
use super::types::SessionEventBody;
use crate::{
    AgentEvent,
    AgentRegistry,
    MAIN_KEY,
    StampedEvent,
};

/// The registry key of `target`, when it names a live agent.
pub(super) fn key_for_agent_ref(registry: &AgentRegistry, target: &AgentRef) -> Option<u64> {
    match target {
        AgentRef::Main => Some(MAIN_KEY),
        AgentRef::Sub(_) => registry.with(|entries| {
            entries.iter().find_map(|entry| {
                (entry.key != MAIN_KEY && entry.agent_ref().as_ref() == Some(target))
                    .then_some(entry.key)
            })
        }),
    }
}

/// The stable reference of the agent at `key`.
pub(super) fn agent_ref_for_key(registry: &AgentRegistry, key: u64) -> Option<AgentRef> {
    if key == MAIN_KEY {
        Some(AgentRef::Main)
    } else {
        registry.agent_ref(key)
    }
}

/// Install the registry tap that mirrors every stamped event of every agent
/// onto `events`.
pub(super) fn install_event_tap(registry: &AgentRegistry, events: Arc<HostEvents>) {
    let lookup = registry.clone();
    let tap: crate::EventTap = Arc::new(move |key: u64, event: &StampedEvent| {
        let Some(agent) = agent_ref_for_key(&lookup, key) else {
            // A key without a stable transcript identity (a sub-agent row that
            // never attached, or one released between record and tap) cannot
            // be named on the seam; drop it rather than attributing it to Main.
            return;
        };
        forward(&events, agent, event);
    });
    registry.set_event_tap(Some(tap));
}

fn forward(events: &HostEvents, agent: AgentRef, event: &StampedEvent) {
    let payload = event.event();
    if let Some(body) = payload.as_transcript() {
        if let Some(stamp) = event.stamp() {
            events.push(SessionEventBody::Record {
                agent,
                record: hrdr_transcript::Event {
                    seq: stamp.seq,
                    at_ms: stamp.at_ms,
                    body,
                },
            });
        }
        return;
    }
    if matches!(
        payload,
        AgentEvent::Usage { .. }
            | AgentEvent::Quota(_)
            | AgentEvent::History { .. }
            | AgentEvent::TodoUpdated(_)
            // A retry is a live status the agent is waiting out, not a line:
            // the frontend counts it down (a TUI row) or prints it once
            // (`hrdr run`), and it never reaches the durable transcript.
            | AgentEvent::Retry(_)
    ) {
        events.push(SessionEventBody::Live {
            agent,
            event: payload.clone(),
        });
    }
}
