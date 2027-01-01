#[path = "../../kernel/src/svcmgr_model.rs"]
mod model;

use model::{next_epoch, restart_allowed, writer_epoch_matches, ReplyWindow, ServiceStatus};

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

#[test]
fn service_status_variants_are_distinct() {
    let states = [
        ServiceStatus::Alive,
        ServiceStatus::Dead,
        ServiceStatus::Pending,
        ServiceStatus::Retired,
    ];
    for (i, &a) in states.iter().enumerate() {
        for (j, &b) in states.iter().enumerate() {
            assert_eq!(a == b, i == j);
        }
    }
}

#[test]
fn reply_window_validates_key_nonce_and_cancel() {
    let mut win = ReplyWindow::default();
    let owner = (1u64 << 32) | 7u64;
    let other = (1u64 << 32) | 8u64;

    assert_eq!(win.begin(None), None);
    assert_eq!(win.begin(Some(1u64 << 32)), None);
    assert_eq!(win.begin(Some(7u64)), None);
    assert_eq!(win.begin(Some(owner | 0x0001_0000)), None);
    assert!(!win.accept(Some(owner), owner, &1u64.to_le_bytes()));

    let first = win.begin(Some(owner)).expect("valid owner key opens window");
    assert_eq!(first, 1);
    assert_eq!(win.begin(Some(owner)), None);
    win.cancel();
    assert!(!win.accept(Some(owner), owner, &first.to_le_bytes()));

    let second = win.begin(Some(owner)).expect("reopen after cancel");
    assert_eq!(second, 2);
    let mut body = [0u8; 10];
    body[..8].copy_from_slice(&second.to_le_bytes());
    body[8..].copy_from_slice(&[0xaa, 0xbb]);
    assert!(!win.accept(None, owner, &body));
    assert!(!win.accept(Some(other), owner, &body));
    assert!(!win.accept(Some(owner), other, &body));
    assert!(!win.accept(Some(owner), owner, &first.to_le_bytes()));
    assert!(!win.accept(Some(owner), owner, &body[..7]));

    assert!(win.accept(Some(owner), owner, &body));
    assert!(!win.accept(Some(owner), owner, &body));
}
