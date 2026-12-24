//! What the session and each of its agents have spent: the shared counters and
//! the figures read from them.

use std::sync::{Arc, Mutex};

use super::AgentRegistry;

impl AgentRegistry {
    /// The session's spend counters as they read now: the total and whether
    /// it is only a floor.
    pub(super) fn session_spend_now(&self) -> (f64, bool) {
        (
            *self.cost_total.lock().unwrap_or_else(|p| p.into_inner()),
            self.cost_partial.load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    /// Seed the session's spend counters — what a resumed session already
    /// spent, and whether that total is a floor — before the session's
    /// transcript is attached, so the first `cost` line the resumed session
    /// writes counts on from its own total, not the one it replaced. A negative
    /// or non-finite total (a corrupted session file) starts at 0 with the
    /// total marked partial.
    pub fn seed_session_spend(&self, cost_usd: f64, cost_partial: bool) {
        let (cost_usd, cost_partial) = crate::trusted_spend(cost_usd, cost_partial);
        *self.cost_total.lock().unwrap_or_else(|p| p.into_inner()) = cost_usd;
        self.cost_partial
            .store(cost_partial, std::sync::atomic::Ordering::Relaxed);
    }

    /// The session's shared spend counters, for the session's agent to account
    /// every call against — its own and, through the handles it passes on, each
    /// sub-agent's. See the `cost_total` field.
    pub(crate) fn session_spend(&self) -> (Arc<Mutex<f64>>, Arc<std::sync::atomic::AtomicBool>) {
        (Arc::clone(&self.cost_total), Arc::clone(&self.cost_partial))
    }

    /// Bring the session's figure up to the live spend: the counter every agent
    /// adds to, read now rather than copied off whichever event arrived last.
    ///
    /// Read, never summed from the entries: a sub-agent's entry is pruned once
    /// its run is delivered, a restored run's saved usage was already in the
    /// resumed session's total, and a retained run reopened for another turn
    /// keeps adding to the same counter — a sum over entries would lose the
    /// first and count the other two twice. The same rules as the event fold
    /// (`AgentUsage::record_event`): no figure until something was priced, and
    /// the partial mark latches.
    pub(super) fn fold_session_spend(&self, usage: &mut crate::AgentUsage) {
        let (total, partial) = self.session_spend_now();
        if total > 0.0 {
            usage.cost_usd = total;
        }
        usage.cost_partial |= partial;
    }

    /// A snapshot of `key`'s usage, for a frontend showing that agent.
    pub fn usage(&self, key: u64) -> Option<crate::AgentUsage> {
        self.with(|v| v.iter().find(|e| e.key == key).map(|e| e.usage.clone()))
    }
}
