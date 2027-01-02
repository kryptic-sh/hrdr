//! The order of a run's state writes.

use super::super::snapshot::WriteOrder;

/// A write started before an abort goes on by itself: one that arrives after a
/// newer one has landed is skipped.
#[test]
fn an_older_state_write_does_not_land_on_a_newer_one() {
    let order = WriteOrder::default();
    let older = order.ticket();
    let newer = order.ticket();
    let mut landed = Vec::new();

    order
        .write(newer, || {
            landed.push("newer");
            Ok(())
        })
        .unwrap();
    order
        .write(older, || {
            landed.push("older");
            Ok(())
        })
        .unwrap();

    assert_eq!(landed, ["newer"]);
}

/// A write that failed holds nothing back: the older state is better than none.
#[test]
fn a_failed_state_write_does_not_hold_back_an_older_one() {
    let order = WriteOrder::default();
    let older = order.ticket();
    let newer = order.ticket();
    let mut landed = false;

    assert!(order.write(newer, || anyhow::bail!("disk full")).is_err());
    order
        .write(older, || {
            landed = true;
            Ok(())
        })
        .unwrap();

    assert!(landed);
}
