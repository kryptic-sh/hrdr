//! TEMPORARY, for the memory probe: never lands on `main`. Installs the tap a
//! session host installs (the TUI attaches one) and reads what it retains.

use std::sync::Arc;

use super::events::HostEvents;
use super::types::{
    EventCursor,
    SessionEventBody,
};
use crate::{
    AgentEvent,
    AgentRegistry,
};

pub(crate) struct Tapped(Arc<HostEvents>);

pub(crate) struct Retained {
    pub(crate) events: usize,
    pub(crate) histories: usize,
    pub(crate) history_bytes: usize,
}

pub(crate) fn tap(registry: &AgentRegistry) -> Tapped {
    let events = Arc::new(HostEvents::new(Vec::new()));
    super::stream::install_event_tap(registry, Arc::clone(&events));
    Tapped(events)
}

impl Tapped {
    pub(crate) fn retained(&self, history_bytes: fn(&[crate::Message]) -> usize) -> Retained {
        let mut retained = Retained {
            events: 0,
            histories: 0,
            history_bytes: 0,
        };
        for event in self.0.since(EventCursor::new(0)) {
            retained.events += 1;
            if let SessionEventBody::Live {
                event: AgentEvent::History(history),
                ..
            } = &event.body
            {
                retained.histories += 1;
                retained.history_bytes += history_bytes(history);
            }
        }
        retained
    }
}
