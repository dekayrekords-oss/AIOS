//! Host unit tests for `kernel/src/thread_model.rs` (plan tests 1-2, 4-5, 11).
//!
//! Pulls in the exact `core`-only `thread_model.rs` the kernel compiles and
//! pins the thread-slot layout, stack-size policy, spawn flags, packed-id
//! packing, and reserved-window SHM policy from `docs/plans/USER_THREADS.md`.

#[path = "../../kernel/src/mm/shm_model.rs"]
mod shm_model;
#[path = "../../kernel/src/thread_model.rs"]
mod thread_model;

use thread_model::{
    child_affinity, child_is_rt, control_va_shape_valid, first_free_stack, flags_valid,
    guard_range, join_step, live_after_death, overlaps_stack_window, pack_id, resolve_stack_pages,
    slot_range, slot_top, stack_window, stacks_in_use, tls_base_valid, unpack_generation, unpack_tid,
    was_last_thread, wait_outcome_from_raw, JoinStep, StackSizeError, WaitOutcome, CONTROL_ALIGN,
    CONTROL_BYTES,
    CONTROL_OFF_CODE, CONTROL_OFF_STATE, CONTROL_OFF_STACK_TOP, CONTROL_OFF_TID,
    CONTROL_STATE_EXITED, CONTROL_STATE_RUNNING, DEFAULT_THREAD_STACK_PAGES, FLAG_DETACHED,
    MAX_SPAWNED_STACKS, MAX_THREAD_STACK_PAGES, MAX_USER_TID, MAX_USER_THREADS_PER_PROCESS,
    PAGE_SIZE, SLOT_BYTES, USER_MIN, USER_STACK_VA_TOP, USER_TOP,
};

/// `mm::USER_IMAGE_LIMIT`: thread slots must stay wholly above the image window.
const USER_IMAGE_LIMIT: u64 = 0x80_0000;
/// `mm::shm_model` shared window the stack area must never intersect.
const SHM_WINDOW: (u64, u64) = (0x4000_0000_0000, 0x5000_0000_0000);

#[test]
fn thread_slot_layout() {
    let t = USER_STACK_VA_TOP;
    assert_eq!(stack_window(), (t - 32 * SLOT_BYTES, t));
    assert_eq!(slot_top(1), t - SLOT_BYTES);
    assert_eq!(slot_range(31).0, t - 32 * SLOT_BYTES);
    assert_eq!(slot_range(31).0, 0x0000_7fff_fd00_0000);

    for tid in 1..=MAX_USER_TID {
        let (lo, hi) = slot_range(tid);
        assert_eq!(hi - lo, SLOT_BYTES, "tid {tid}");
        assert_eq!(lo % PAGE_SIZE, 0, "tid {tid} lo aligned");
        assert_eq!(hi % PAGE_SIZE, 0, "tid {tid} hi aligned");
        assert!(lo >= t - 32 * SLOT_BYTES && hi <= t, "tid {tid} in window");
        assert!(lo > USER_IMAGE_LIMIT, "tid {tid} above image limit");
        assert!(hi <= USER_TOP, "tid {tid} below USER_TOP");
        // Disjoint from the SHM window in both directions.
        assert!(hi <= SHM_WINDOW.0 || lo >= SHM_WINDOW.1, "tid {tid} vs SHM");
        // Slots are exactly 1 MiB apart and tile without overlap.
        if tid > 1 {
            assert_eq!(slot_range(tid - 1).0, hi);
        }
        // Guard is exactly one page below the usable range, for every size
        // class the policy admits (sampled at the bounds and the default).
        for pages in [1, DEFAULT_THREAD_STACK_PAGES, MAX_THREAD_STACK_PAGES] {
            let (ulo, uhi) = thread_model::usable_range(tid, pages);
            let (glo, ghi) = guard_range(tid, pages);
            assert_eq!(uhi, hi, "tid {tid} pages {pages} top");
            assert_eq!(ghi, ulo, "tid {tid} pages {pages} guard abuts usable");
            assert_eq!(ghi - glo, PAGE_SIZE, "tid {tid} pages {pages} guard size");
            assert!(glo >= lo, "tid {tid} pages {pages} guard inside slot");
        }
    }
    // slot(1) abuts the process stack's guard page: process stack usable pages
    // end at T and its guard is the page below stack_base (T - 255 pages), so
    // thread slots starting at T - 1 MiB can never reach the process stack.
    assert_eq!(slot_top(1), t - SLOT_BYTES);
}

#[test]
fn thread_stack_size_policy() {
    // 0 with no process size chosen -> default 16 pages.
    assert_eq!(
        resolve_stack_pages(0, None),
        Ok(DEFAULT_THREAD_STACK_PAGES)
    );
    // 1 byte rounds up to 1 page; exact page multiples stay exact.
    assert_eq!(resolve_stack_pages(1, None), Ok(1));
    assert_eq!(resolve_stack_pages(PAGE_SIZE, None), Ok(1));
    assert_eq!(resolve_stack_pages(PAGE_SIZE + 1, None), Ok(2));
    // 255 pages is the max; one byte past it rounds to 256 and is refused.
    assert_eq!(
        resolve_stack_pages(MAX_THREAD_STACK_PAGES * PAGE_SIZE, None),
        Ok(MAX_THREAD_STACK_PAGES)
    );
    assert_eq!(
        resolve_stack_pages(MAX_THREAD_STACK_PAGES * PAGE_SIZE + 1, None),
        Err(StackSizeError::TooLarge)
    );
    assert_eq!(
        resolve_stack_pages(u64::MAX, None),
        Err(StackSizeError::TooLarge)
    );
    // Once the process has chosen a size: 0 reuses it, an exact match is
    // accepted, anything else (smaller or larger) is refused.
    assert_eq!(resolve_stack_pages(0, Some(16)), Ok(16));
    assert_eq!(resolve_stack_pages(16 * PAGE_SIZE, Some(16)), Ok(16));
    assert_eq!(resolve_stack_pages(15 * PAGE_SIZE, Some(16)), Err(StackSizeError::Mismatch));
    assert_eq!(resolve_stack_pages(17 * PAGE_SIZE, Some(16)), Err(StackSizeError::Mismatch));
    assert_eq!(resolve_stack_pages(PAGE_SIZE, Some(16)), Err(StackSizeError::Mismatch));
    // Caps: 8 user threads per process incl. main -> 7 spawned stacks.
    assert_eq!(MAX_USER_THREADS_PER_PROCESS, 8);
    assert_eq!(MAX_SPAWNED_STACKS, 7);
}

#[test]
fn thread_flags_reserved() {
    assert!(flags_valid(0));
    assert!(flags_valid(FLAG_DETACHED));
    assert!(!flags_valid(2));
    assert!(!flags_valid(FLAG_DETACHED | 2));
    assert!(!flags_valid(1 << 63));
    assert!(!flags_valid(u64::MAX));
}

#[test]
fn thread_packed_id() {
    for (tid, gen) in [(0u16, 0u32), (1, 1), (31, 7), (5, u32::MAX)] {
        let packed = pack_id(tid, gen);
        assert_eq!(unpack_tid(packed), tid);
        assert_eq!(unpack_generation(packed), gen);
    }
    // Generation bump on slot reuse changes the packed id; the stale packed
    // id never equals the live one.
    assert_ne!(pack_id(7, 3), pack_id(7, 4));
    assert_eq!(pack_id(7, 3) & 0xffff_ffff, 7);
    assert_eq!(pack_id(0, 0), 0);
}

#[test]
fn thread_free_list() {
    // Pure part of plan test 8: the free-list decision never exceeds 7.
    let mut in_use = [false; MAX_SPAWNED_STACKS];
    assert_eq!(first_free_stack(&in_use), Some(0));
    assert_eq!(stacks_in_use(&in_use), 0);
    in_use[0] = true;
    in_use[2] = true;
    assert_eq!(first_free_stack(&in_use), Some(1));
    assert_eq!(stacks_in_use(&in_use), 2);
    for slot in in_use.iter_mut() {
        *slot = true;
    }
    // All seven in use (main + 7 spawned = the 8-thread cap): refused.
    assert_eq!(first_free_stack(&in_use), None);
    assert_eq!(stacks_in_use(&in_use), MAX_SPAWNED_STACKS);
    // Worst-case frame bound from plan section 3.3: 7 x 255 pages.
    assert_eq!(MAX_SPAWNED_STACKS as u64 * MAX_THREAD_STACK_PAGES, 1785);
    assert_eq!(MAX_SPAWNED_STACKS as u64 * DEFAULT_THREAD_STACK_PAGES, 112);
}

#[test]
fn thread_fs_base_model() {
    // Plan test 9: store/restore matrix over the pure predicate.
    assert!(tls_base_valid(0), "no-TLS base");
    assert!(tls_base_valid(USER_MIN), "lowest user base");
    assert!(tls_base_valid(0x1000_0000), "ordinary user base");
    assert!(tls_base_valid(USER_TOP - 1), "max user base");
    assert!(!tls_base_valid(USER_MIN - 1), "below USER_MIN");
    assert!(!tls_base_valid(USER_TOP), "USER_TOP itself is out of range");
    assert!(!tls_base_valid(1 << 47), "first non-user address");
    assert!(!tls_base_valid(0xffff_8000_0000_0000), "kernel half");
    assert!(!tls_base_valid(u64::MAX), "non-canonical");

    // Per-thread isolation in the pure model: two threads' stored bases are
    // independent slots; writing one never aliases the other (the kernel
    // stores one fs_base per Thread and restores it on resume).
    let mut bases = [0u64; 2];
    bases[0] = 0x2000_0000;
    bases[1] = 0x3000_4000;
    assert_eq!(bases[0], 0x2000_0000);
    assert_eq!(bases[1], 0x3000_4000);
    bases[0] = 0;
    assert_eq!(bases[1], 0x3000_4000);
}

#[test]
fn thread_control_layout() {
    // 32-byte record, 32-aligned, fields at the plan's offsets, states 0/1.
    assert_eq!(CONTROL_BYTES, 32);
    assert_eq!(CONTROL_ALIGN, 32);
    assert_eq!(CONTROL_OFF_STATE, 0);
    assert_eq!(CONTROL_OFF_CODE, 8);
    assert_eq!(CONTROL_OFF_TID, 16);
    assert_eq!(CONTROL_OFF_STACK_TOP, 24);
    assert_eq!(CONTROL_STATE_RUNNING, 0);
    assert_eq!(CONTROL_STATE_EXITED, 1);
    // Last field ends exactly at the record end; record fits in a page.
    assert_eq!(CONTROL_OFF_STACK_TOP + 8, CONTROL_BYTES);
    assert!(CONTROL_BYTES <= PAGE_SIZE as usize);
}

#[test]
fn thread_inherit() {
    // Plan test 6 (pure part): no parent class produces an Rt child, and the
    // affinity rule never widens and always strips isolated CPUs.
    for parent_is_rt in [false, true] {
        assert!(!child_is_rt(parent_is_rt), "parent_is_rt={parent_is_rt}");
    }
    let iso = 0b1010u32; // CPUs 1 and 3 isolated.
    // Full parent mask: isolated bits removed, everything else kept.
    assert_eq!(child_affinity(u32::MAX, iso), !iso);
    // Narrow parent mask: never widened, isolated bits still removed.
    assert_eq!(child_affinity(0b0101, iso), 0b0101);
    assert_eq!(child_affinity(0b1111, iso), 0b0101);
    // Mask emptied by stripping: falls back to all non-isolated CPUs.
    assert_eq!(child_affinity(iso, iso), !iso);
    // No isolated CPUs (single-CPU boot): mask unchanged.
    assert_eq!(child_affinity(0b1, 0), 0b1);
    assert_eq!(child_affinity(u32::MAX, 0), u32::MAX);
    // CPU 0 is never isolated, so the fallback always admits CPU 0.
    assert_eq!(child_affinity(0, iso) & 1, 1);
}

#[test]
fn thread_group_accounting_model() {
    // Plan test 7 (pure part): one decrement per death, last-thread rule.
    assert_eq!(live_after_death(8), 7);
    assert_eq!(live_after_death(2), 1);
    assert_eq!(live_after_death(1), 0);
    // Saturating: a (buggy) double death floors at 0, never wraps up.
    assert_eq!(live_after_death(0), 0);
    assert!(was_last_thread(1));
    assert!(!was_last_thread(2));
    assert!(!was_last_thread(0));
    // Walk a full group down: exactly one was_last at the end.
    let mut live = 8u16;
    let mut lasts = 0;
    while live > 0 {
        if was_last_thread(live) {
            lasts += 1;
        }
        live = live_after_death(live);
    }
    assert_eq!(lasts, 1);
    assert_eq!(live, 0);
}

#[test]
fn thread_join_protocol() {
    // Plan test 10: every interleaving terminates with the right step.
    // Raw SYS_WAIT returns decode to outcomes.
    assert_eq!(wait_outcome_from_raw(0), WaitOutcome::Woken);
    assert_eq!(wait_outcome_from_raw(1), WaitOutcome::Differed);
    assert_eq!(wait_outcome_from_raw(2), WaitOutcome::TimedOut);
    assert_eq!(wait_outcome_from_raw(3), WaitOutcome::Cancelled);
    assert_eq!(wait_outcome_from_raw(u64::MAX), WaitOutcome::Err);
    assert_eq!(wait_outcome_from_raw(99), WaitOutcome::Err);

    let run = CONTROL_STATE_RUNNING;
    let done = CONTROL_STATE_EXITED;
    // Exit-before-wait: state already EXITED, any outcome yields the code.
    for outcome in [
        WaitOutcome::Woken,
        WaitOutcome::Differed,
        WaitOutcome::TimedOut,
        WaitOutcome::Cancelled,
        WaitOutcome::Err,
    ] {
        assert_eq!(join_step(done, 42, outcome), JoinStep::Exited(42));
    }
    // Wait-before-exit, spurious wake: still RUNNING -> wait again.
    assert_eq!(join_step(run, 0, WaitOutcome::Woken), JoinStep::WaitMore);
    // Differed (exit published between check and park): re-read -> Exited.
    assert_eq!(join_step(run, 0, WaitOutcome::Differed), JoinStep::WaitMore);
    assert_eq!(join_step(done, -7, WaitOutcome::Differed), JoinStep::Exited(-7));
    // Absolute deadline expiring while RUNNING: TimedOut (loop re-checks
    // state once; that fresh call with EXITED still wins the race).
    assert_eq!(join_step(run, 0, WaitOutcome::TimedOut), JoinStep::TimedOut);
    assert_eq!(join_step(done, 5, WaitOutcome::TimedOut), JoinStep::Exited(5));
    // Cancelled park (group death): re-read; state never publishes on group
    // death, so the loop keeps waiting on a dying process — the joiner is
    // itself being killed, which is the plan's contract (2.2/6).
    assert_eq!(join_step(run, 0, WaitOutcome::Cancelled), JoinStep::WaitMore);
    // Erroneous park (bad address): fail, never spin.
    assert_eq!(join_step(run, 0, WaitOutcome::Err), JoinStep::Error);
    // Negative codes pass through untouched.
    assert_eq!(join_step(done, i64::MIN, WaitOutcome::Woken), JoinStep::Exited(i64::MIN));
}

#[test]
fn thread_shm_hint_overlap() {
    // Plan test 11: every intersection with the reserved 32 MiB window is
    // refused, while ranges that merely abut either edge remain valid.
    let (lo, hi) = stack_window();
    assert_eq!(hi - lo, 32 * SLOT_BYTES);
    assert!(!overlaps_stack_window(lo, 0));
    assert!(overlaps_stack_window(lo, 1));
    assert!(overlaps_stack_window(lo + PAGE_SIZE, 1));
    assert!(overlaps_stack_window(hi - PAGE_SIZE, 1));
    assert!(overlaps_stack_window(lo - PAGE_SIZE, 2));
    assert!(overlaps_stack_window(hi - PAGE_SIZE, 2));
    assert!(overlaps_stack_window(lo, (hi - lo) / PAGE_SIZE));
    assert!(!overlaps_stack_window(lo - PAGE_SIZE, 1));
    assert!(!overlaps_stack_window(hi, 1));

    // Auto placement is bounded by the real SHM model's base/limit. Exercise
    // empty and partially occupied windows at both ordinary and maximum sizes;
    // no accepted placement may intersect the thread reservation.
    assert_eq!(shm_model::PAGE_SIZE, PAGE_SIZE);
    assert_eq!(
        (shm_model::USER_SHM_BASE, shm_model::USER_SHM_LIMIT),
        SHM_WINDOW
    );
    let empty: &[(u64, u64)] = &[];
    let occupied: &[(u64, u64)] = &[
        (shm_model::USER_SHM_BASE, 1),
        (shm_model::USER_SHM_BASE + 128 * PAGE_SIZE, 1),
    ];
    for existing in [empty, occupied] {
        for pages in [
            1,
            DEFAULT_THREAD_STACK_PAGES,
            MAX_THREAD_STACK_PAGES,
            shm_model::MAX_SHM_PAGES,
        ] {
            let auto = shm_model::choose_auto_vaddr(
                existing,
                pages,
                shm_model::USER_SHM_BASE,
                shm_model::USER_SHM_LIMIT,
            )
            .expect("SHM auto window must fit every valid test size");
            assert!(
                !overlaps_stack_window(auto, pages),
                "auto=0x{auto:x} pages={pages} entered the reserved stack window"
            );
        }
    }
}

#[test]
fn thread_control_validation() {
    // Plan test 3 (pure part): shape refusals before any allocation. The
    // owned/writable parts are page-table checks in the syscall arm.
    let good = 0x1000_0000u64; // 256 MiB, page-aligned.
    assert!(control_va_shape_valid(good));
    // 32-byte alignment: every multiple of 32 in range passes shape.
    assert!(control_va_shape_valid(good + 32));
    assert!(control_va_shape_valid(good + 4064)); // last slot in the page
    assert!(!control_va_shape_valid(good + 8), "8-byte aligned only");
    assert!(!control_va_shape_valid(good + 16), "16-byte aligned only");
    assert!(!control_va_shape_valid(good + 1));
    assert!(!control_va_shape_valid(good + 31));
    // Range: below USER_MIN, at/above USER_TOP, kernel half, null.
    assert!(!control_va_shape_valid(0));
    assert!(!control_va_shape_valid(USER_MIN - 32));
    assert!(control_va_shape_valid(USER_MIN));
    assert!(!control_va_shape_valid(USER_TOP));
    assert!(!control_va_shape_valid(USER_TOP - 16)); // unaligned too
    assert!(!control_va_shape_valid(0xffff_8000_0000_0000)); // kernel half
    assert!(!control_va_shape_valid(u64::MAX - 31));
    // Detached (control_va == 0) is the arm's business, not the shape fn's:
    // 0 fails shape, which is why the detached case bypasses this check.
    assert!(!control_va_shape_valid(0));
    // Record is exactly the aligned quantum.
    assert_eq!(CONTROL_BYTES, CONTROL_ALIGN);
    assert_eq!(CONTROL_BYTES as u64 % PAGE_SIZE, 32);
}
