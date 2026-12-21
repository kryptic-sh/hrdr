use super::*;

/// Live sub-agent slots, by capability. Acquired before a `task` spawns and
/// released when it finishes, so the caps bound *concurrent* sub-agents rather
/// than how many a turn may issue in total.
#[derive(Debug, Default)]
pub(crate) struct SubagentSlots {
    read_only: std::sync::atomic::AtomicUsize,
    write: std::sync::atomic::AtomicUsize,
}

impl SubagentSlots {
    /// Take a slot, or `None` when `max` are already running. The compare-and-set
    /// loop matters: several `task` calls in one turn run concurrently, so a
    /// load-then-store would let them all pass a cap of 1.
    pub(crate) fn acquire(self: &Arc<Self>, write: bool, max: usize) -> Option<SubagentSlot> {
        use std::sync::atomic::Ordering;
        let counter = if write { &self.write } else { &self.read_only };
        counter
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                (n < max).then_some(n + 1)
            })
            .ok()?;
        Some(SubagentSlot {
            slots: Arc::clone(self),
            write,
        })
    }

    pub(crate) fn live(&self, write: bool) -> usize {
        use std::sync::atomic::Ordering;
        let counter = if write { &self.write } else { &self.read_only };
        counter.load(Ordering::SeqCst)
    }
}

/// A held sub-agent slot; releases on drop, so a panicking or aborted sub-agent
/// can't leak one.
pub(crate) struct SubagentSlot {
    slots: Arc<SubagentSlots>,
    write: bool,
}

impl Drop for SubagentSlot {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering;
        let counter = if self.write {
            &self.slots.write
        } else {
            &self.slots.read_only
        };
        let _ = counter.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
            Some(n.saturating_sub(1))
        });
    }
}

/// How long a steered continuation waits between attempts to take a cap slot.
/// The counter has no waker, so it polls; this is small next to a turn.
const SLOT_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(50);

/// Wait for a slot of `write`'s capability to be free, then take it.
///
/// A spawned run is handed a slot by its caller, but a retained run's steered
/// continuation starts while other runs may already hold every slot. It must
/// wait for one rather than run uncounted: a resumed writer running beside a
/// newly spawned one is exactly what the one-writer-per-cap cap exists to
/// prevent.
///
/// The wait is **unbounded by design**: every holder is a turn, and every turn
/// ends (or is aborted, releasing its slot on drop), so the cap frees a slot on
/// its own. There is no deadline to derive — timing a continuation out would
/// drop the prompt the parent already had accepted rather than run it.
///
/// `None` only when `cap` is zero, which admits nothing at all — waiting there
/// would hang the run on a prompt that can never start.
pub(super) async fn acquire_waiting(
    slots: &Arc<SubagentSlots>,
    write: bool,
    cap: usize,
) -> Option<SubagentSlot> {
    if cap == 0 {
        return None;
    }
    loop {
        if let Some(slot) = slots.acquire(write, cap) {
            return Some(slot);
        }
        tokio::time::sleep(SLOT_RETRY_DELAY).await;
    }
}
