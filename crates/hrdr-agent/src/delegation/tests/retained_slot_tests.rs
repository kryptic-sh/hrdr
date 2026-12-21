use super::super::*;

/// A write slot is not handed out while another run holds the only one, and
/// the waiter's slot keeps the count once it does arrive — so the resumed
/// turn is counted live, and released again by its own drop.
#[tokio::test]
async fn a_waited_for_slot_arrives_only_once_the_holder_lets_go() {
    let slots = Arc::new(SubagentSlots::default());
    let holder = slots.acquire(true, 1).expect("the only write slot");

    let waiting = {
        let slots = Arc::clone(&slots);
        async move { acquire_waiting(&slots, true, 1).await }
    };
    tokio::pin!(waiting);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(150), &mut waiting)
            .await
            .is_err(),
        "a second writer must not be admitted while the holder runs"
    );
    assert_eq!(slots.live(true), 1, "still only the holder");

    drop(holder);
    let slot = tokio::time::timeout(std::time::Duration::from_secs(5), &mut waiting)
        .await
        .expect("the wait ends once the holder hands the slot back")
        .expect("a slot was free");
    assert_eq!(slots.live(true), 1, "the continued turn holds its slot");
    drop(slot);
    assert_eq!(slots.live(true), 0, "and hands it back when it is done");
}

/// A cap of zero admits nothing, so the wait must not spin on it forever.
#[tokio::test]
async fn a_zero_cap_gives_up_instead_of_waiting() {
    let slots = Arc::new(SubagentSlots::default());
    assert!(
        acquire_waiting(&slots, true, 0).await.is_none(),
        "nothing can ever be admitted under a cap of zero"
    );
}
