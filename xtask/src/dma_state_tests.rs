//! Adversarial host tests for the DMA frame-pool lifecycle state machine.
//!
//! `kernel/src/storage/dma_state.rs` has no `crate::` dependencies so it can be
//! compiled into this host crate and unit-tested off-target. These tests
//! exercise the exact ownership rules the kernel's `DmaPool` enforces.

// One host copy of the kernel's pool state machine, shared with the flow
// harness: a second `#[path]` include of the same file would give each harness
// its own distinct types (and fire `clippy::duplicate_mod`).
#[path = "../../kernel/src/storage/dma_state.rs"]
pub(crate) mod dma_state;

use dma_state::{BufferHandle, DmaPoolState, FrameState, PoolError, FRAME_BYTES};

fn small_pool() -> DmaPoolState {
    DmaPoolState::with_port(0, vec![0x1000, 0x2000, 0x3000, 0x4000]).unwrap()
}

/// Drive a frame through one full, legitimate lifecycle and release it.
fn full_cycle(p: &mut DmaPoolState, req: u64) -> BufferHandle {
    let h = p.alloc().unwrap();
    p.mark_submitted(h, req).unwrap();
    let done = p.mark_completed(req).unwrap();
    p.release(done, req).unwrap();
    h
}

#[test]
fn alloc_issues_monotonically_increasing_generations() {
    let mut p = small_pool();
    let a = p.alloc().unwrap();
    let b = p.alloc().unwrap();
    assert!(b.generation() > a.generation(), "generations must increase");
}

#[test]
fn fresh_pool_is_full_and_free() {
    let p = small_pool();
    assert_eq!(p.capacity(), 4);
    assert_eq!(p.available(), 4);
    assert_eq!(p.in_flight(), 0);
}

#[test]
fn premature_release_of_a_reserved_frame_fails() {
    let mut p = small_pool();
    let h = p.alloc().unwrap();
    // Reserved but never submitted: release must fail all the same — only a
    // bound completion authorizes reclaim.
    assert_eq!(p.release(h, 1), Err(PoolError::InFlight));
    assert_eq!(p.available(), 3);
    // The legitimate way back for an unused reservation is abort.
    assert_eq!(p.abort(h), Ok(()));
    assert_eq!(p.available(), 4);
}

#[test]
fn double_free_of_a_completed_frame_is_rejected() {
    let mut p = small_pool();
    let h = full_cycle(&mut p, 1);
    let _ = h;
    assert_eq!(p.available(), 4);
    // Releasing the same (now stale) handle again: generation still matches
    // the frame's (bumped? no — release does not bump; the frame is Free).
    // The state machine reports DoubleFree for a same-generation re-release.
    assert_eq!(p.release(h, 1), Err(PoolError::DoubleFree));
}

#[test]
fn stale_handle_after_reallocation_does_not_free_the_new_owner() {
    let mut p = DmaPoolState::new(vec![0x1000]).unwrap();
    let a = full_cycle(&mut p, 7);
    let old_gen = a.generation();

    let b = p.alloc().unwrap();
    assert_eq!(b.addr(), 0x1000);
    assert_ne!(b.generation(), old_gen);

    // Releasing the old handle must not touch the live allocation.
    assert_eq!(
        p.release(BufferHandle::new_for_test(0x1000, old_gen, 0), 7),
        Err(PoolError::StaleGeneration)
    );
    assert_eq!(p.in_flight(), 1);
    assert_eq!(p.available(), 0);

    // The current owner can still complete and release normally.
    p.mark_submitted(b, 8).unwrap();
    let done = p.mark_completed(8).unwrap();
    assert_eq!(p.release(done, 8), Ok(()));
}

#[test]
fn forged_address_from_a_different_pool_is_rejected() {
    let mut p = small_pool();
    assert_eq!(
        p.release(BufferHandle::new_for_test(0xDEAD_BEEF, 1, 0), 1),
        Err(PoolError::InvalidAddress)
    );
}

#[test]
fn fabricated_generation_for_a_valid_address_is_rejected() {
    let mut p = DmaPoolState::new(vec![0x1000]).unwrap();
    let h = full_cycle(&mut p, 3);
    // Right address, right port, wrong generation.
    assert_eq!(
        p.release(BufferHandle::new_for_test(0x1000, h.generation() + 5, 0), 3),
        Err(PoolError::StaleGeneration)
    );
}

#[test]
fn payload_access_is_rejected_when_frame_is_free() {
    let mut p = DmaPoolState::new(vec![0x1000]).unwrap();
    let h = p.alloc().unwrap();
    assert_eq!(p.abort(h), Ok(()));
    assert_eq!(p.validate_access(h, 1), Err(PoolError::AccessToFreeFrame));
}

#[test]
fn payload_access_bounds_length_to_frame_size() {
    let mut p = DmaPoolState::new(vec![0x1000]).unwrap();
    let h = p.alloc().unwrap();
    assert_eq!(p.validate_access(h, FRAME_BYTES), Ok(0));
    assert_eq!(
        p.validate_access(h, FRAME_BYTES + 1),
        Err(PoolError::LenExceedsFrame)
    );
}

#[test]
fn exhausted_pool_refuses_allocation() {
    let mut p = DmaPoolState::new(vec![0x1000, 0x2000]).unwrap();
    let _ = p.alloc().unwrap();
    let _ = p.alloc().unwrap();
    assert!(p.alloc().is_none());
}

#[test]
fn generation_rollover_guard_prevents_wrap() {
    let mut p = DmaPoolState::new(vec![0x1000]).unwrap();
    p.alloc().unwrap();
    // Force the counter to the end of the line.
    p.force_next_gen(u64::MAX);
    // The next allocation would wrap; the pool refuses instead.
    assert!(p.alloc().is_none());
}

// --- A1: request lifecycle — the premature-release contract ---

// Regression for the defect the C5 review identified: at 0c88e4e the pool
// only tracked a free boolean, so releasing a frame whose request was still
// submitted (device may own it) succeeded, and the frame was immediately
// reusable while DMA could still target it. The lifecycle contract:
// release only after the bound completion; early release fails and the
// frame stays unavailable.
#[test]
fn a1_early_release_of_in_flight_frame_fails_and_frame_stays_unavailable() {
    let mut p = DmaPoolState::with_port(7, vec![0x1000]).unwrap();
    let h = p.alloc().unwrap();
    p.mark_submitted(h, 101).unwrap();
    // Early release while the device may still own the frame must fail...
    assert_eq!(p.release(h, 101), Err(PoolError::InFlight));
    // ...and the frame must be unavailable to new allocations.
    assert!(p.alloc().is_none());
    // Only the legitimate, bound completion reclaims it.
    let done = p.mark_completed(101).unwrap();
    assert_eq!(done.addr(), h.addr());
    assert_eq!(done.port(), 7);
    assert_eq!(p.release(done, 101), Ok(()));
    assert_eq!(p.available(), 1);
}

#[test]
fn a1_duplicate_completion_is_rejected_exactly_one_release() {
    let mut p = DmaPoolState::with_port(1, vec![0x1000]).unwrap();
    let h = p.alloc().unwrap();
    p.mark_submitted(h, 5).unwrap();
    let done = p.mark_completed(5).unwrap();
    assert_eq!(p.release(done, 5), Ok(()));
    // A second completion for the same request finds no submitted frame.
    assert_eq!(p.mark_completed(5), Err(PoolError::UnknownRequest));
}

#[test]
fn a1_completion_must_match_the_bound_request() {
    let mut p = DmaPoolState::with_port(1, vec![0x1000, 0x2000]).unwrap();
    let h = p.alloc().unwrap();
    p.mark_submitted(h, 11).unwrap();
    // A completion for a request that was never submitted cannot free it.
    assert_eq!(p.mark_completed(99), Err(PoolError::UnknownRequest));
    let done = p.mark_completed(11).unwrap();
    // Releasing with the wrong request id fails...
    assert_eq!(p.release(done, 12), Err(PoolError::NotCompleted));
    // ...and the frame is still held.
    assert_eq!(p.available(), 1);
    assert_eq!(p.release(done, 11), Ok(()));
}

#[test]
fn a1_cross_port_handle_is_rejected() {
    let mut a = DmaPoolState::with_port(1, vec![0x1000]).unwrap();
    let mut b = DmaPoolState::with_port(2, vec![0x1000]).unwrap(); // same PA, different port
    let ha = a.alloc().unwrap();
    let hb = b.alloc().unwrap();
    assert_eq!(ha.port(), 1);
    assert_eq!(hb.port(), 2);
    // A port-1 handle cannot drive the port-2 pool and vice versa.
    assert_eq!(b.release(ha, 1), Err(PoolError::WrongPort));
    assert_eq!(a.release(hb, 1), Err(PoolError::WrongPort));
    assert_eq!(b.validate_access(ha, 16), Err(PoolError::WrongPort));
}

#[test]
fn a1_quarantined_after_timeout_and_reclaimed_only_by_acknowledged_reset() {
    let mut p = DmaPoolState::with_port(1, vec![0x1000]).unwrap();
    let h = p.alloc().unwrap();
    p.mark_submitted(h, 21).unwrap();
    // Timeout alone does not prove completion: quarantine, not release.
    p.quarantine(21).unwrap();
    assert_eq!(p.release(h, 21), Err(PoolError::Quarantined));
    assert!(p.alloc().is_none());
    // A FAILED reset cannot recycle the quarantined buffer.
    assert_eq!(p.reclaim_after_reset(false), 0);
    assert!(p.alloc().is_none());
    // The acknowledged reset reclaims it, and stale handles die with it.
    assert_eq!(p.reclaim_after_reset(true), 1);
    assert_eq!(p.available(), 1);
    assert_eq!(p.validate_access(h, 1), Err(PoolError::StaleGeneration));
}

#[test]
fn a1_rejected_submission_returns_reserved_to_free() {
    let mut p = DmaPoolState::with_port(1, vec![0x1000]).unwrap();
    let h = p.alloc().unwrap();
    // Session refused before publish: the reservation aborts back to Free.
    p.abort(h).unwrap();
    assert_eq!(p.available(), 1);
    // Aborting an already-submitted frame is not an abort: the frame is no
    // longer Reserved, so the transition is refused and it stays held.
    let h2 = p.alloc().unwrap();
    p.mark_submitted(h2, 31).unwrap();
    assert_eq!(p.abort(h2), Err(PoolError::NotReserved));
    assert_eq!(p.state_of(0x1000), Some(FrameState::Submitted));
}

#[test]
fn a1_device_owned_frame_refuses_payload_access() {
    let mut p = DmaPoolState::with_port(1, vec![0x1000]).unwrap();
    let h = p.alloc().unwrap();
    // Staging before submission is allowed (Reserved).
    assert_eq!(p.validate_access(h, 512), Ok(0));
    p.mark_submitted(h, 41).unwrap();
    // While submitted the device owns it: no CPU access.
    assert_eq!(p.validate_access(h, 512), Err(PoolError::DeviceOwned));
    let done = p.mark_completed(41).unwrap();
    // Reaping after completion is allowed again.
    assert_eq!(p.validate_access(done, 512), Ok(0));
}

#[test]
fn a1_state_transitions_are_observable() {
    let mut p = DmaPoolState::with_port(1, vec![0x1000]).unwrap();
    assert_eq!(p.state_of(0x1000), Some(FrameState::Free));
    let h = p.alloc().unwrap();
    assert_eq!(p.state_of(0x1000), Some(FrameState::Reserved));
    p.mark_submitted(h, 51).unwrap();
    assert_eq!(p.state_of(0x1000), Some(FrameState::Submitted));
    p.quarantine(51).unwrap();
    assert_eq!(p.state_of(0x1000), Some(FrameState::Quarantined));
    p.reclaim_after_reset(true);
    assert_eq!(p.state_of(0x1000), Some(FrameState::Free));
    assert_eq!(p.state_of(0xDEAD), None);
}

#[test]
fn a1_reset_reclaims_multiple_frames_and_bumps_generations() {
    let mut p = DmaPoolState::with_port(1, vec![0x1000, 0x2000, 0x3000]).unwrap();
    let h1 = p.alloc().unwrap();
    p.mark_submitted(h1, 1).unwrap();
    let h2 = p.alloc().unwrap();
    p.mark_submitted(h2, 2).unwrap();
    p.quarantine(2).unwrap();
    let h3 = p.alloc().unwrap(); // Reserved, never submitted
    let g1 = h1.generation();
    let g2 = h2.generation();

    // Acknowledged reset: the two device-linked frames (Submitted +
    // Quarantined) are reclaimed; the merely-Reserved one stays checked out
    // (its reservation is the caller's, not the device's).
    assert_eq!(p.reclaim_after_reset(true), 2);
    assert_eq!(p.available(), 2);
    assert_eq!(p.state_of(0x1000), Some(FrameState::Free));
    assert_eq!(p.state_of(0x2000), Some(FrameState::Free));
    assert_eq!(p.state_of(0x3000), Some(FrameState::Reserved));
    // Old handles are dead.
    assert_eq!(
        p.release(BufferHandle::new_for_test(0x1000, g1, 1), 1),
        Err(PoolError::StaleGeneration)
    );
    assert_eq!(
        p.release(BufferHandle::new_for_test(0x2000, g2, 1), 2),
        Err(PoolError::StaleGeneration)
    );
    let _ = h3;
}

#[test]
fn dma_metadata_refusal_precedes_any_pinned_frame_allocation() {
    let mut calls = 0;
    let pool = DmaPoolState::from_allocator(7, usize::MAX, || {
        calls += 1;
        Some(0x1000)
    });
    assert!(pool.is_none());
    assert_eq!(calls, 0);
    assert!(DmaPoolState::from_allocator(7, 0, || panic!("empty pool needs no frames")).is_some());
}

#[test]
fn dma_frame_allocator_refusal_never_publishes_a_partial_pool() {
    let mut calls = 0;
    let pool = DmaPoolState::from_allocator(7, 3, || {
        calls += 1;
        if calls == 3 { None } else { Some(calls * 0x1000) }
    });
    assert!(pool.is_none());
    assert_eq!(calls, 3);
    // Earlier physical allocations stay pinned under the existing boot pool
    // policy. A successful construction still exposes exactly its own frames.
    let mut next = 0;
    let mut pool = DmaPoolState::from_allocator(8, 3, || {
        next += 0x1000;
        Some(next)
    }).unwrap();
    assert_eq!((pool.port(), pool.capacity(), pool.available()), (8, 3, 3));
    for expected in [0x1000, 0x2000, 0x3000] {
        assert_eq!(pool.alloc().unwrap().addr(), expected);
    }
    assert!(pool.alloc().is_none());
}
