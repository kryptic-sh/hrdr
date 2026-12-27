use super::super::*;

/// A write slot is not handed out while another run holds the same tree, and
/// the waiter's slot keeps the count once it does arrive — so the resumed
/// turn is counted live, and released again by its own drop. The wake comes
/// from the holder's drop through the `Notify`, not from a poll: nothing
/// sleeps and nothing schedules the waiter, so a missed registration would
/// hang this test.
#[tokio::test]
async fn a_waited_for_slot_arrives_only_once_the_holder_lets_go() {
    let slots = Arc::new(SubagentSlots::default());
    let tree = slot_tree(&PathBuf::from("/tree"));
    let holder = slots
        .acquire(true, Some(1), &tree)
        .expect("the tree's only write slot");

    let waiting = {
        let slots = Arc::clone(&slots);
        let tree = tree.clone();
        async move { acquire_waiting(&slots, true, Some(1), &tree).await }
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
        .expect("the wait ends once the holder hands the tree back")
        .expect("a slot was free");
    assert_eq!(slots.live(true), 1, "the continued turn holds its slot");
    drop(slot);
    assert_eq!(slots.live(true), 0, "and hands it back when it is done");
}

/// A cap of zero admits nothing, so the wait must not spin on it forever — it
/// gives up at once, and the timeout is what turns a hang into a failure.
#[tokio::test]
async fn a_zero_cap_gives_up_instead_of_waiting() {
    let slots = Arc::new(SubagentSlots::default());
    let tree = slot_tree(&PathBuf::from("/tree"));
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            acquire_waiting(&slots, true, Some(0), &tree)
        )
        .await
        .expect("the zero cap gives up instead of hanging")
        .is_none(),
        "nothing can ever be admitted under a cap of zero"
    );
}

/// A waiter whose tree is held blocks even when the cap has room for it: the
/// tree alone is what stands in the way, and the holder's drop is what ends
/// the wait.
#[tokio::test]
async fn a_waiter_blocks_on_its_tree_alone_when_the_cap_would_admit_it() {
    let slots = Arc::new(SubagentSlots::default());
    let tree = slot_tree(&PathBuf::from("/tree"));
    let holder = slots
        .acquire(true, Some(2), &tree)
        .expect("the tree's writer");
    let waiting = {
        let slots = Arc::clone(&slots);
        let tree = tree.clone();
        async move { acquire_waiting(&slots, true, Some(2), &tree).await }
    };
    tokio::pin!(waiting);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(150), &mut waiting)
            .await
            .is_err(),
        "the held tree blocks the waiter although the cap has room"
    );
    assert_eq!(slots.live(true), 1, "still only the holder");
    drop(holder);
    let slot = tokio::time::timeout(std::time::Duration::from_secs(5), &mut waiting)
        .await
        .expect("the holder's drop ends the wait")
        .expect("the tree is free");
    drop(slot);
    assert_eq!(slots.live(true), 0);
}

/// Both trees held and both waiters polled before any drop: each stays
/// pending while its own tree is held, one holder's drop resolves only its
/// own waiter while the other stays pending, and the second holder's drop
/// resolves the second.
#[tokio::test]
async fn waiters_for_two_trees_are_each_woken_by_a_drop() {
    let slots = Arc::new(SubagentSlots::default());
    let tree_a = slot_tree(&PathBuf::from("/tree-a"));
    let tree_b = slot_tree(&PathBuf::from("/tree-b"));
    let holder_a = slots.acquire(true, None, &tree_a).expect("tree-a's writer");
    let holder_b = slots.acquire(true, None, &tree_b).expect("tree-b's writer");

    let wait_a = {
        let slots = Arc::clone(&slots);
        let tree = tree_a.clone();
        async move { acquire_waiting(&slots, true, None, &tree).await }
    };
    tokio::pin!(wait_a);
    let wait_b = {
        let slots = Arc::clone(&slots);
        let tree = tree_b.clone();
        async move { acquire_waiting(&slots, true, None, &tree).await }
    };
    tokio::pin!(wait_b);

    // Polled while both trees are held: neither waiter is admitted.
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(150), &mut wait_a)
            .await
            .is_err(),
        "tree-a's waiter stays pending while its tree is held"
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(150), &mut wait_b)
            .await
            .is_err(),
        "tree-b's waiter stays pending while its tree is held"
    );
    assert_eq!(slots.live(true), 2, "only the two holders run");

    drop(holder_a);
    let slot_a = tokio::time::timeout(std::time::Duration::from_secs(5), &mut wait_a)
        .await
        .expect("tree-a's waiter is woken by the drop")
        .expect("tree-a is free");
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(150), &mut wait_b)
            .await
            .is_err(),
        "tree-b's waiter is still pending: only tree-a freed"
    );

    drop(holder_b);
    let slot_b = tokio::time::timeout(std::time::Duration::from_secs(5), &mut wait_b)
        .await
        .expect("tree-b's waiter is woken by its own holder's drop")
        .expect("tree-b is free");
    assert_eq!(slots.live(true), 2, "both trees hold their writer");
    drop(slot_a);
    drop(slot_b);
    assert_eq!(slots.live(true), 0);
}
