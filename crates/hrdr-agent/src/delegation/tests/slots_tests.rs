use super::super::*;

/// Sub-agent slots cap how many run *at once*, per capability, and are
/// released when each finishes — including on panic, via the guard's `Drop`.
#[test]
fn subagent_slots_cap_concurrency_per_capability() {
    let slots = Arc::new(SubagentSlots::default());
    let (max_ro, max_w) = (2usize, 1usize);

    let a = slots.acquire(false, max_ro).expect("1st read-only");
    let b = slots.acquire(false, max_ro).expect("2nd read-only");
    assert!(
        slots.acquire(false, max_ro).is_none(),
        "read-only cap holds"
    );
    assert_eq!(slots.live(false), 2);

    // The write cap is counted separately — a full read-only pool doesn't
    // block a writer.
    let w = slots
        .acquire(true, max_w)
        .expect("a writer may still start");
    assert!(slots.acquire(true, max_w).is_none(), "write cap holds");
    assert_eq!(slots.live(true), 1);

    // Finishing frees a slot for the next one.
    drop(a);
    assert_eq!(slots.live(false), 1);
    let _c = slots.acquire(false, max_ro).expect("a slot came free");
    assert!(slots.acquire(false, max_ro).is_none(), "and only one");

    drop(w);
    assert_eq!(slots.live(true), 0, "the writer's slot came back");
    drop(b);

    // A cap of zero refuses everything rather than wrapping around.
    assert!(slots.acquire(false, 0).is_none());
    assert!(slots.acquire(true, 0).is_none());
}

/// A slot survives a panicking sub-agent: the guard is dropped as its stack
/// unwinds, so the cap doesn't leak a slot per crash.
#[test]
fn a_panicking_subagent_releases_its_slot() {
    let slots = Arc::new(SubagentSlots::default());
    let held = Arc::clone(&slots);
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _slot = held.acquire(true, 1).expect("acquired");
        panic!("sub-agent exploded");
    }));
    assert_eq!(slots.live(true), 0, "the slot came back");
    assert!(slots.acquire(true, 1).is_some(), "and can be taken again");
}
