#[path = "../../kernel/src/svcmgr_model.rs"]
mod model;

use model::{next_epoch, restart_allowed, writer_epoch_matches};

#[test]
fn epoch_is_nonzero_and_monotonic_across_wrap() {
    assert_eq!(next_epoch(0), 1);
    assert_eq!(next_epoch(41), 42);
    assert_eq!(next_epoch(u16::MAX), 1);
}

#[test]
fn restart_budget_stops_after_cap() {
    let cap = 10;
    for restarts in 0..cap {
        assert!(restart_allowed(restarts, cap));
    }
    assert!(!restart_allowed(cap, cap));
    assert!(!restart_allowed(cap + 1, cap));
}

#[test]
fn stale_writer_epoch_is_rejected() {
    assert!(writer_epoch_matches(7, 7));
    assert!(!writer_epoch_matches(6, 7));
    assert!(!writer_epoch_matches(8, 7));
}
