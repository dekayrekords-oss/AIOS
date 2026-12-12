//! Host tests for the Gate 5B TLB-shootdown state machine.
//!
//! `kernel/src/mm/shootdown.rs` is written with no `crate::` dependencies,
//! no allocator and no `arch` types precisely so it compiles into this host
//! crate and is unit tested off-target. These tests prove the
//! generation/target/ack protocol the kernel will run — including the six
//! scenarios the Gate 5B brief requires — without QEMU and independently of
//! Gate 5A's scheduler work.
//!
//! The tests model CPUs, CR3 loads (`enter`), CR3 switches (`leave`), IPI
//! send (`Ticket::targets`) and remote INVLPG+ack (`ack`) as plain method
//! calls. The initiating CPU flushes itself synchronously, so `begin`'
//! targets never include it. Time is a logical tick advanced explicitly.

#![cfg(test)]
#![allow(dead_code)]
// `kernel/src/mm/shootdown.rs:109` is a kernel-owned site the kernel leg
// reports; fixing it in the kernel moves the certified image identity, so the
// finding stays there rather than being re-reported by this host harness.
#![allow(clippy::manual_is_multiple_of)]

#[path = "../../kernel/src/mm/shootdown.rs"]
mod shootdown;

use shootdown::{
    AckResult, Completion, EnterReceipt, Gen, LeaveOutcome, Op, Shootdown, ShootdownError, SpaceId,
    VaRange,
};

const TIMEOUT: u64 = 1_000;

const SPACE_A: SpaceId = 3;
const SPACE_B: SpaceId = 7;

const INITIATOR: u8 = 0;

/// Two-CPU machine with a registered space; cpu0 resident (and the
/// initiator in most scenarios), cpu1 online but elsewhere.
fn two_cpu_machine() -> Shootdown {
    let mut m = Shootdown::new(TIMEOUT);
    for cpu in [0u8, 1] {
        m.set_online(cpu).unwrap();
    }
    m.register_space(SPACE_A).unwrap();
    m.enter(SPACE_A, INITIATOR).unwrap();
    m
}

/// Three-CPU machine, space A registered, cpu0 and cpu1 resident.
fn three_cpu_machine() -> Shootdown {
    let mut m = Shootdown::new(TIMEOUT);
    for cpu in [0u8, 1, 2] {
        m.set_online(cpu).unwrap();
    }
    m.register_space(SPACE_A).unwrap();
    m.enter(SPACE_A, INITIATOR).unwrap();
    m.enter(SPACE_A, 1).unwrap();
    m
}

// ---------------------------------------------------------------------------
// 1. Revoke write while another CPU accesses the page
// ---------------------------------------------------------------------------

/// The brief's scenario: cpu0 revokes write access to a page that cpu1 is
/// actively using. The IPI must go to cpu1 only; the revocation may not
/// return until cpu1 has flushed and acknowledged; while the revocation is
/// in flight the page is "protected" (any pending-range check covers it),
/// and after the ack the revocation completes and the stale writable
/// translation is provably accounted for.
#[test]
fn revoke_write_while_another_cpu_accesses_the_page() {
    let mut m = three_cpu_machine(); // cpu0 (initiator) and cpu1 share the page
    let page = VaRange::page(0x50_0000).unwrap();

    // cpu0 revokes write. cpu1 is mid-write to that page (modelled by the
    // pending-range check below).
    let ticket = m.begin(SPACE_A, Op::RevokeWrite, page, INITIATOR).unwrap();
    assert_eq!(ticket.gen, 1);
    assert_eq!(
        ticket.targets.as_slice(),
        &[1],
        "IPI goes to cpu1 only: cpu0 flushes locally, cpu2 does not hold the space"
    );
    assert!(!ticket.immediate);

    // While the revocation is in flight the page is protected, and the
    // revocation must not return.
    assert!(m.pending_covers(SPACE_A, 0x50_0000).unwrap());
    assert!(
        !m.pending_covers(SPACE_A, 0x50_2000).unwrap(),
        "the range is exactly one page"
    );
    match m.try_complete(SPACE_A).unwrap() {
        Completion::Pending { gen, missing, .. } => {
            assert_eq!(gen, 1);
            assert_eq!(missing.as_slice(), &[1], "cpu1 owes the only ack");
        }
        other => panic!(
            "revocation returned while cpu1 may still hold a writable translation: {other:?}"
        ),
    }

    // cpu1's write faulted (modelled implicitly); it INVLPG'd and acked.
    // Only then does the revocation return.
    assert_eq!(m.ack(SPACE_A, 1, ticket.gen).unwrap(), AckResult::Recorded);
    assert!(!m.pending_covers(SPACE_A, 0x50_0000).unwrap());
    match m.try_complete(SPACE_A).unwrap() {
        Completion::Complete(g) => assert_eq!(g, 1),
        other => panic!("expected completion after the only ack: {other:?}"),
    }
}

/// Only CPUs that may hold the space's translations are targeted: resident,
/// online, and not the initiator.
#[test]
fn ipi_targets_are_resident_online_and_not_the_initiator() {
    let mut m = three_cpu_machine();
    // cpu2 is online but does not hold the space.
    let page = VaRange::page(0x30_0000).unwrap();
    let t = m.begin(SPACE_A, Op::Unmap, page, INITIATOR).unwrap();
    assert_eq!(t.targets.as_slice(), &[1], "resident cpu1 only");

    // Take cpu1 out of the space: now nobody but the initiator holds it.
    m.leave(SPACE_A, 1).unwrap();
    let t2 = m.begin(SPACE_A, Op::Unmap, page, INITIATOR).unwrap();
    assert!(t2.immediate, "no remote resident means no IPI at all");
}

// ---------------------------------------------------------------------------
// 2. Unmap shared memory after remote use
// ---------------------------------------------------------------------------

/// Three spaces worth of CPUs share a physical frame: cpu0+cpu1 map it in
/// space A, cpu2 maps it in space B. Unmapping from both requires two
/// independent shootdowns, each gated on its own residents' acks; the frame
/// may be reused only when both generations are acknowledged.
#[test]
fn unmap_shared_memory_after_remote_use() {
    let mut m = Shootdown::new(TIMEOUT);
    for cpu in [0u8, 1, 2] {
        m.set_online(cpu).unwrap();
    }
    m.register_space(SPACE_A).unwrap();
    m.register_space(SPACE_B).unwrap();
    m.enter(SPACE_A, INITIATOR).unwrap(); // cpu0 maps the shared page in A
    m.enter(SPACE_A, 1).unwrap(); // cpu1 maps it in A too
    m.enter(SPACE_B, 2).unwrap(); // cpu2 maps it in B

    let page = VaRange::page(0x60_0000).unwrap();

    let ta = m.begin(SPACE_A, Op::Unmap, page, INITIATOR).unwrap();
    let tb = m.begin(SPACE_B, Op::Unmap, page, 2).unwrap();
    assert_eq!(ta.targets.as_slice(), &[1]);
    assert_eq!(
        tb.targets.as_slice(),
        &[],
        "cpu2 is B's only remote resident... and it is the initiator"
    );

    // B completed immediately (single-CPU fast path); A still waits on cpu1.
    assert!(matches!(
        m.try_complete(SPACE_B).unwrap(),
        Completion::Complete(_)
    ));
    assert!(matches!(
        m.try_complete(SPACE_A).unwrap(),
        Completion::Pending { .. }
    ));

    // Frame reuse is gated per generation: not while A's unmap is pending.
    assert!(!m.can_reuse(SPACE_A, ta.gen).unwrap());
    assert!(m.can_reuse(SPACE_B, tb.gen).unwrap());
    m.ack(SPACE_A, 1, ta.gen).unwrap();

    // Both generations acknowledged: the frame may be handed out again.
    assert!(m.can_reuse(SPACE_A, ta.gen).unwrap());
    assert!(m.can_reuse(SPACE_B, tb.gen).unwrap());
}

// ---------------------------------------------------------------------------
// 3. Destroy immediately after migration
// ---------------------------------------------------------------------------

/// A process is migrated away from its CPU: the source CPU's CR3 switch
/// (leave) discharges any outstanding shootdown obligation, and once the
/// space is vacated it can be retired and destroyed immediately.
#[test]
fn destroy_immediately_after_migration() {
    let mut m = three_cpu_machine(); // cpu0 and cpu1 resident in A
    m.register_space(SPACE_B).unwrap();

    // Begin an unmap while the process runs on cpu0/cpu1.
    let page = VaRange::page(0x70_0000).unwrap();
    let t = m.begin(SPACE_A, Op::Unmap, page, INITIATOR).unwrap();
    assert_eq!(t.targets.as_slice(), &[1]);

    // Migration: the target CPU switches away. It held translations, but
    // the CR3 switch flushed them, so its departure completes the op —
    // no IPI round-trip, no waiting.
    assert_eq!(
        m.leave(SPACE_A, 1).unwrap(),
        LeaveOutcome::CompletedOp { gen: 1 },
        "cpu1 was the last unacknowledged target; its departure completes the op"
    );
    assert!(matches!(
        m.try_complete(SPACE_A).unwrap(),
        Completion::Complete(1)
    ));

    // The initiator also switches away (to space B on another CPU's behalf
    // of bookkeeping); cpu1 enters B.
    m.leave(SPACE_A, INITIATOR).unwrap();
    m.enter(SPACE_B, 1).unwrap();

    // Retire + destroy the vacated space immediately: allowed, because the
    // active mask is empty and nothing is pending.
    m.retire(SPACE_A).unwrap();
    // A retired space refuses new residency even before destruction...
    assert_eq!(
        m.enter(SPACE_A, 1),
        Err(ShootdownError::SpaceRetired(SPACE_A))
    );
    // ...and once destroyed the slot is gone entirely.
    m.destroy(SPACE_A).unwrap();
    assert_eq!(
        m.enter(SPACE_A, 1),
        Err(ShootdownError::NoSuchSpace(SPACE_A))
    );
}

/// The delayed-destruction gate: destroy is refused while any CPU is still
/// resident, and the error names them.
#[test]
fn destroy_is_refused_while_cpus_are_resident() {
    let mut m = two_cpu_machine();
    m.retire(SPACE_A).unwrap();
    match m.destroy(SPACE_A) {
        Err(ShootdownError::SpaceNotEmpty { space, active }) => {
            assert_eq!(space, SPACE_A);
            assert_eq!(
                active.as_slice(),
                &[INITIATOR],
                "error names the resident CPU"
            );
        }
        other => panic!("destroy must be refused while cpu0 is resident: {other:?}"),
    }
    // Once the CPU leaves (CR3 switch at teardown), destroy succeeds.
    m.leave(SPACE_A, INITIATOR).unwrap();
    m.destroy(SPACE_A).unwrap();
}

// ---------------------------------------------------------------------------
// 4. Reuse a physical frame after acknowledged invalidation
// ---------------------------------------------------------------------------

/// A frame freed by an unmap may be handed to a new owner only after the
/// invalidation for its old virtual home is acknowledged by every target.
/// An unacknowledged generation blocks reuse; a stale generation never
/// un-blocks a newer one and never completes it.
#[test]
fn reuse_a_physical_frame_after_acknowledged_invalidation() {
    let mut m = three_cpu_machine();
    let page = VaRange::page(0x80_0000).unwrap();

    let t1 = m.begin(SPACE_A, Op::Unmap, page, INITIATOR).unwrap();
    assert_eq!(t1.targets.as_slice(), &[1]);

    // Not acknowledged: the frame is frozen — handing it out now would let
    // cpu1's stale translation write into the new owner's page.
    assert!(!m.can_reuse(SPACE_A, t1.gen).unwrap());
    m.ack(SPACE_A, 1, t1.gen).unwrap();
    assert_eq!(
        m.ack(SPACE_A, 1, t1.gen).unwrap(),
        AckResult::Stale,
        "the first ack completed the op; a duplicate ack for that generation is stale"
    );
    assert!(m.can_reuse(SPACE_A, t1.gen).unwrap());

    // A later generation supersedes the first; acks for the old generation
    // are stale and cannot complete or disturb the new op.
    let t2 = m.begin(SPACE_A, Op::RevokeWrite, page, INITIATOR).unwrap();
    assert_eq!(t2.gen, 2);
    assert_eq!(m.ack(SPACE_A, 1, t1.gen).unwrap(), AckResult::Stale);
    assert_eq!(
        m.ack(SPACE_A, INITIATOR, t2.gen).unwrap(),
        AckResult::Unexpected,
        "the initiator flushes locally and is never an acking target"
    );
    assert!(!m.can_reuse(SPACE_A, t2.gen).unwrap());
    m.ack(SPACE_A, 1, t2.gen).unwrap();
    assert!(m.can_reuse(SPACE_A, t2.gen).unwrap());
    // Old generations stay reusable once acknowledged.
    assert!(m.can_reuse(SPACE_A, t1.gen).unwrap());
}

// ---------------------------------------------------------------------------
// 5. Rapid map/unmap and permission cycling
// ---------------------------------------------------------------------------

/// Hammer the machine with alternating revocations and unmaps, each fully
/// acknowledged before the next: generations stay strictly monotonic, wait
/// sets never leak, and the machine returns to idle after every round.
#[test]
fn rapid_map_unmap_and_permission_cycling() {
    let mut m = three_cpu_machine();
    let page = VaRange::page(0x90_0000).unwrap();
    let rounds: Gen = 200;
    for i in 1..=rounds {
        let op = if i % 2 == 0 {
            Op::RevokeWrite
        } else {
            Op::Unmap
        };
        let t = m.begin(SPACE_A, op, page, INITIATOR).unwrap();
        assert_eq!(t.gen, i, "generations are strictly monotonic");
        assert_eq!(t.targets.as_slice(), &[1]);
        assert!(!m.can_reuse(SPACE_A, t.gen).unwrap());
        assert_eq!(m.ack(SPACE_A, 1, t.gen).unwrap(), AckResult::Recorded);
        match m.try_complete(SPACE_A).unwrap() {
            Completion::Complete(g) => assert_eq!(g, i),
            other => panic!("round {i} did not complete after all acks: {other:?}"),
        }
        assert!(m.pending(SPACE_A).unwrap().is_none());
        assert_eq!(m.waiting_mask(SPACE_A).unwrap(), 0);
    }
    assert_eq!(m.gen(SPACE_A).unwrap(), rounds);
}

/// Cycling with interleaved residency churn: CPUs enter and leave between
/// rounds, including mid-flight ack ordering.
#[test]
fn rapid_cycling_survives_residency_churn() {
    let mut m = Shootdown::new(TIMEOUT);
    for cpu in [0u8, 1, 2] {
        m.set_online(cpu).unwrap();
    }
    m.register_space(SPACE_A).unwrap();

    let page = VaRange::page(0x91_0000).unwrap();
    for i in 1..=100u32 {
        m.enter(SPACE_A, INITIATOR).unwrap();
        m.enter(SPACE_A, (i % 2) as u8).unwrap(); // alternate second resident 0/1
        let op = if i % 2 == 0 {
            Op::Unmap
        } else {
            Op::RevokeWrite
        };
        let t = m.begin(SPACE_A, op, page, INITIATOR).unwrap();
        // Ack from everyone who was targeted, in ascending order.
        let mut waiting = m.waiting_mask(SPACE_A).unwrap();
        while waiting != 0 {
            let cpu = waiting.trailing_zeros() as u8;
            assert_eq!(m.ack(SPACE_A, cpu, t.gen).unwrap(), AckResult::Recorded);
            waiting &= !(1u64 << cpu);
        }
        assert!(matches!(
            m.try_complete(SPACE_A).unwrap(),
            Completion::Complete(_)
        ));
        m.leave(SPACE_A, INITIATOR).unwrap();
        m.leave(SPACE_A, (i % 2) as u8).unwrap();
        m.leave(SPACE_A, 2).unwrap(); // never resident: NotResident is fine
    }
    assert_eq!(m.gen(SPACE_A).unwrap(), 100);
}

// ---------------------------------------------------------------------------
// 6. Controlled missing-ack failure
// ---------------------------------------------------------------------------

/// A CPU never acknowledges. The timeout must fire, name exactly the
/// missing CPUs, name the generation (and op/range), and — critically — the
/// caller must NOT see completion: the unmap may not return and the frame
/// may not be reused.
#[test]
fn controlled_missing_ack_failure_names_missing_cpus_and_generation() {
    let mut m = Shootdown::new(TIMEOUT);
    for cpu in [0u8, 1, 2, 3] {
        m.set_online(cpu).unwrap();
    }
    m.register_space(SPACE_A).unwrap();
    m.enter(SPACE_A, INITIATOR).unwrap();
    m.enter(SPACE_A, 1).unwrap();
    m.enter(SPACE_A, 2).unwrap();
    m.enter(SPACE_A, 3).unwrap();

    let range = VaRange::new(0xA0_0000, 4).unwrap();
    let t = m.begin(SPACE_A, Op::Unmap, range, INITIATOR).unwrap();
    assert_eq!(t.targets.as_slice(), &[1, 2, 3]);

    // cpu1 and cpu2 ack; cpu3 goes silent.
    m.ack(SPACE_A, 1, t.gen).unwrap();
    m.ack(SPACE_A, 2, t.gen).unwrap();

    // Before the timeout: pending, not timed out.
    m.advance_ticks(TIMEOUT - 1);
    match m.try_complete(SPACE_A).unwrap() {
        Completion::Pending {
            gen,
            missing,
            elapsed,
        } => {
            assert_eq!(gen, t.gen);
            assert_eq!(missing.as_slice(), &[3]);
            assert_eq!(elapsed, TIMEOUT - 1);
        }
        other => panic!("must still be pending before the timeout: {other:?}"),
    }

    // One tick later the bounded timeout fires.
    m.advance_tick();
    match m.try_complete(SPACE_A).unwrap() {
        Completion::TimedOut(diag) => {
            assert_eq!(diag.gen, t.gen, "diagnostic names the generation");
            assert_eq!(diag.space, SPACE_A);
            assert_eq!(diag.op, Op::Unmap);
            assert_eq!(diag.range, range);
            assert_eq!(
                diag.missing.as_slice(),
                &[3],
                "diagnostic names the missing CPU"
            );
            assert_eq!(diag.elapsed_ticks, TIMEOUT);
            let text = format!("{diag}");
            assert!(
                text.contains("generation 1"),
                "text names the generation: {text}"
            );
            assert!(
                text.contains("CPU(s) [3]"),
                "text names the missing CPU: {text}"
            );
            assert!(text.contains("Unmap"), "text names the op: {text}");
        }
        other => panic!("expected a timeout diagnostic: {other:?}"),
    }

    // The timeout is diagnostic, not completion: the frame stays frozen.
    assert!(!m.can_reuse(SPACE_A, t.gen).unwrap());
    assert!(m.pending(SPACE_A).unwrap().is_some());

    // When the straggler finally acks (late), the op still completes
    // correctly and the diagnostic path is exited cleanly.
    m.ack(SPACE_A, 3, t.gen).unwrap();
    assert!(matches!(
        m.try_complete(SPACE_A).unwrap(),
        Completion::Complete(1)
    ));
    assert!(m.can_reuse(SPACE_A, t.gen).unwrap());
}

/// A fully silent space times out naming every target.
#[test]
fn timeout_with_no_acks_names_every_target() {
    let mut m = three_cpu_machine();
    let _t = m
        .begin(
            SPACE_A,
            Op::RevokeWrite,
            VaRange::page(0xB0_0000).unwrap(),
            INITIATOR,
        )
        .unwrap();
    m.advance_ticks(TIMEOUT);
    match m.try_complete(SPACE_A).unwrap() {
        Completion::TimedOut(diag) => {
            assert_eq!(
                diag.missing.as_slice(),
                &[1],
                "every remote target is named"
            );
        }
        other => panic!("expected timeout: {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Enter/leave during shootdown (the migration race the brief calls out)
// ---------------------------------------------------------------------------

/// A CPU entering mid-shootdown flushes itself and is never waited on: the
/// op completes on the original targets' acks alone, and the entering CPU
/// cannot deadlock the protocol by being slow.
#[test]
fn cpu_entering_during_shootdown_flushes_itself_and_is_not_waited_on() {
    let mut m = three_cpu_machine();
    let page = VaRange::page(0xC0_0000).unwrap();
    let t = m.begin(SPACE_A, Op::Unmap, page, INITIATOR).unwrap();
    assert_eq!(t.targets.as_slice(), &[1]);

    // cpu2 enters while the shootdown is in flight.
    match m.enter(SPACE_A, 2).unwrap() {
        EnterReceipt::FlushPending { gen, op, range } => {
            assert_eq!(gen, t.gen);
            assert_eq!(op, Op::Unmap);
            assert_eq!(range, page);
            // The receipt obliges cpu2 to flush the range locally (its CR3
            // load already flushed everything else).
        }
        other => panic!("entering mid-shootdown must return FlushPending: {other:?}"),
    }
    // It is not added to the wait set...
    assert_eq!(m.waiting_mask(SPACE_A).unwrap(), 1 << 1);
    // ...so cpu1's ack alone completes the op.
    m.ack(SPACE_A, 1, t.gen).unwrap();
    assert!(matches!(
        m.try_complete(SPACE_A).unwrap(),
        Completion::Complete(1)
    ));
}

/// A CPU leaving mid-shootdown discharges its obligation (CR3 switch); the
/// op completes when the last target either acks or leaves.
#[test]
fn cpu_leaving_during_shootdown_discharges_its_ack() {
    let mut m = Shootdown::new(TIMEOUT);
    for cpu in [0u8, 1, 2, 3] {
        m.set_online(cpu).unwrap();
    }
    m.register_space(SPACE_A).unwrap();
    for cpu in [0u8, 1, 2, 3] {
        m.enter(SPACE_A, cpu).unwrap();
    }

    let t = m
        .begin(
            SPACE_A,
            Op::Unmap,
            VaRange::page(0xC1_0000).unwrap(),
            INITIATOR,
        )
        .unwrap();
    assert_eq!(t.targets.as_slice(), &[1, 2, 3]);

    // cpu1 leaves while two targets still owe acks.
    assert_eq!(m.leave(SPACE_A, 1).unwrap(), LeaveOutcome::WasResident);
    assert_eq!(m.waiting_mask(SPACE_A).unwrap(), (1 << 2) | (1 << 3));

    // cpu2 acks.
    m.ack(SPACE_A, 2, t.gen).unwrap();
    assert_eq!(m.waiting_mask(SPACE_A).unwrap(), 1 << 3);

    // cpu3 — the last target — leaves instead of acking: its CR3 switch
    // discharged it, and the op completes on that departure alone.
    assert_eq!(
        m.leave(SPACE_A, 3).unwrap(),
        LeaveOutcome::CompletedOp { gen: t.gen }
    );
    assert!(matches!(
        m.try_complete(SPACE_A).unwrap(),
        Completion::Complete(g) if g == t.gen
    ));
}

/// Leaving a space one is not resident in is a no-op, not an error: the
/// scheduler's switch-away path may run for a CPU that never entered.
#[test]
fn leaving_a_non_resident_space_is_a_noop() {
    let mut m = two_cpu_machine();
    assert_eq!(m.leave(SPACE_A, 1).unwrap(), LeaveOutcome::NotResident);
    assert_eq!(m.active_mask(SPACE_A).unwrap(), 1);
}

// ---------------------------------------------------------------------------
// Global (kernel-mapping) invalidation
// ---------------------------------------------------------------------------

/// Kernel mapping changes are visible in every address space (and, with the
/// GLOBAL page bit, survive CR3 switches), so a global flush targets every
/// online CPU except the initiator and is gated on all their acks.
#[test]
fn global_flush_targets_all_online_cpus() {
    let mut m = Shootdown::new(TIMEOUT);
    for cpu in [0u8, 1, 2, 3] {
        m.set_online(cpu).unwrap();
    }
    m.register_space(SPACE_A).unwrap();
    m.enter(SPACE_A, 1).unwrap(); // residency is irrelevant to global ops

    let t = m.begin_global(INITIATOR).unwrap();
    assert_eq!(t.targets.as_slice(), &[1, 2, 3]);
    match m.try_complete_global(t.gen) {
        Completion::Pending { missing, .. } => assert_eq!(missing.as_slice(), &[1, 2, 3]),
        other => panic!("global flush must wait for all CPUs: {other:?}"),
    }
    for cpu in [1u8, 2] {
        assert_eq!(m.ack_global(cpu, t.gen).unwrap(), AckResult::Recorded);
    }
    assert!(matches!(
        m.try_complete_global(t.gen),
        Completion::Pending { .. }
    ));
    m.ack_global(3, t.gen).unwrap();
    assert!(matches!(
        m.try_complete_global(t.gen),
        Completion::Complete(1)
    ));
    // Stale and duplicate acks are ignored.
    assert_eq!(m.ack_global(3, t.gen).unwrap(), AckResult::Unexpected);
    assert_eq!(
        m.ack_global(1, t.gen.wrapping_sub(1)).unwrap(),
        AckResult::Stale
    );
}

/// With no other online CPUs a global flush is immediate (boot-time kernel
/// mapping changes before SMP bring-up).
#[test]
fn global_flush_with_no_other_cpus_is_immediate() {
    let mut m = Shootdown::new(TIMEOUT);
    m.set_online(INITIATOR).unwrap();
    let t = m.begin_global(INITIATOR).unwrap();
    assert!(t.immediate);
    assert!(matches!(m.try_complete_global(t.gen), Completion::Complete(g) if g == t.gen));
}

/// A second global flush cannot start while one is in flight.
#[test]
fn global_flushes_are_serialized() {
    let mut m = Shootdown::new(TIMEOUT);
    for cpu in [0u8, 1] {
        m.set_online(cpu).unwrap();
    }
    let t = m.begin_global(INITIATOR).unwrap();
    assert_eq!(
        m.begin_global(INITIATOR),
        Err(ShootdownError::GlobalFlushInFlight { gen: t.gen })
    );
    m.ack_global(1, t.gen).unwrap();
    let t2 = m.begin_global(INITIATOR).unwrap();
    assert_eq!(t2.gen, 2);
}

/// Generation reuse would let a stale ack or completion query alias a new
/// ticket. Exhaustion must fail closed instead of wrapping.
#[test]
fn global_generation_exhaustion_fails_closed() {
    let mut m = Shootdown::new(TIMEOUT);
    m.set_online(INITIATOR).unwrap();
    m.seed_global_gen_for_test(u64::MAX - 1);

    let last = m.begin_global(INITIATOR).unwrap();
    assert_eq!(last.gen, u64::MAX);
    assert!(last.immediate);
    assert_eq!(
        m.begin_global(INITIATOR),
        Err(ShootdownError::GlobalGenerationExhausted)
    );
    assert_eq!(m.global_gen(), u64::MAX);
}

/// A non-initiator may poll a global flush, but polling must not acknowledge
/// or clear it. Once the last target acknowledges, a successor can start
/// before the original initiator consumes its completion; the original
/// ticket must still report its own generation, not the successor's pending
/// state.
#[test]
fn global_flush_waiter_cannot_steal_or_misattribute_a_ticket() {
    let mut m = Shootdown::new(TIMEOUT);
    for cpu in [0u8, 1, 2] {
        m.set_online(cpu).unwrap();
    }

    let first = m.begin_global(0).unwrap();
    assert_eq!(first.targets.as_slice(), &[1, 2]);
    assert_eq!(
        m.begin_global(1),
        Err(ShootdownError::GlobalFlushInFlight { gen: first.gen })
    );

    // CPU1 is both a prospective second caller and a target of CPU0's flush.
    // Its observations do not discharge either target's obligation.
    for _ in 0..3 {
        assert!(matches!(
            m.try_complete_global(first.gen),
            Completion::Pending { gen, missing, .. }
                if gen == first.gen && missing.as_slice() == &[1, 2]
        ));
    }
    assert_eq!(m.ack_global(2, first.gen).unwrap(), AckResult::Recorded);
    assert!(matches!(
        m.try_complete_global(first.gen),
        Completion::Pending { missing, .. } if missing.as_slice() == &[1]
    ));
    assert_eq!(m.ack_global(1, first.gen).unwrap(), AckResult::Recorded);

    // The target can immediately become the next initiator.
    let second = m.begin_global(1).unwrap();
    assert_eq!(second.gen, 2);
    assert_eq!(second.targets.as_slice(), &[0, 2]);

    // CPU0 has not yet taken its post-transport completion snapshot. It must
    // see gen1 complete even though gen2 is currently pending.
    assert!(matches!(
        m.try_complete_global(first.gen),
        Completion::Complete(gen) if gen == first.gen
    ));
    assert!(matches!(
        m.try_complete_global(second.gen),
        Completion::Pending { gen, missing, .. }
            if gen == second.gen && missing.as_slice() == &[0, 2]
    ));

    // A successor timing out cannot turn the already-complete first ticket
    // into a timeout, nor can its diagnostic generation leak to a waiter for
    // the first ticket.
    m.advance_ticks(TIMEOUT);
    assert!(matches!(
        m.try_complete_global(first.gen),
        Completion::Complete(gen) if gen == first.gen
    ));
    assert!(matches!(
        m.try_complete_global(second.gen),
        Completion::TimedOut(diag) if diag.gen == second.gen
    ));

    for cpu in [0u8, 2] {
        assert_eq!(m.ack_global(cpu, second.gen).unwrap(), AckResult::Recorded);
    }
    assert!(matches!(
        m.try_complete_global(second.gen),
        Completion::Complete(gen) if gen == second.gen
    ));
}

// ---------------------------------------------------------------------------
// Serialization, topology and fast-path invariants
// ---------------------------------------------------------------------------

/// Only one shootdown per space at a time; operations are serialized by the
/// space's mm lock on the kernel side, and the model refuses overlap rather
/// than silently queueing.
#[test]
fn overlapping_ops_on_one_space_are_refused() {
    let mut m = three_cpu_machine();
    m.begin(
        SPACE_A,
        Op::Unmap,
        VaRange::page(0xD0_0000).unwrap(),
        INITIATOR,
    )
    .unwrap();
    match m.begin(
        SPACE_A,
        Op::RevokeWrite,
        VaRange::page(0xD0_1000).unwrap(),
        INITIATOR,
    ) {
        Err(ShootdownError::OpInFlight { space, gen }) => {
            assert_eq!(space, SPACE_A);
            assert_eq!(gen, 1);
        }
        other => panic!("second op must be refused: {other:?}"),
    }
}

/// The single-CPU fast path: no resident remote CPUs means no IPI, no
/// waiting, and immediate frame reuse.
#[test]
fn no_ipi_when_no_cpu_holds_the_space() {
    let mut m = two_cpu_machine(); // only the initiator is resident
    let page = VaRange::page(0xD1_0000).unwrap();
    let t = m.begin(SPACE_A, Op::Unmap, page, INITIATOR).unwrap();
    assert!(t.immediate, "no remote resident must complete without IPIs");
    assert!(t.targets.is_empty());
    assert!(matches!(
        m.try_complete(SPACE_A).unwrap(),
        Completion::Complete(1)
    ));
    assert!(m.can_reuse(SPACE_A, t.gen).unwrap());
}

/// An offline CPU is never a target, and cannot be taken offline while it
/// owes an ack.
#[test]
fn offline_cpus_are_never_targets_and_owe_no_acks() {
    let mut m = two_cpu_machine();
    m.enter(SPACE_A, 1).unwrap();
    let t = m
        .begin(
            SPACE_A,
            Op::Unmap,
            VaRange::page(0xD2_0000).unwrap(),
            INITIATOR,
        )
        .unwrap();
    assert_eq!(t.targets.as_slice(), &[1]);
    assert_eq!(
        m.set_offline(1),
        Err(ShootdownError::CpuOwesAck { cpu: 1, gen: t.gen }),
        "an offline CPU can never ack; taking it down mid-shootdown would hang the op"
    );
    m.ack(SPACE_A, 1, t.gen).unwrap();
    m.set_offline(1).unwrap();
    m.set_online(1).unwrap();
    m.leave(SPACE_A, 1).unwrap();
    // Now nobody but the initiator holds the space: immediate again.
    let t2 = m
        .begin(
            SPACE_A,
            Op::Unmap,
            VaRange::page(0xD2_0000).unwrap(),
            INITIATOR,
        )
        .unwrap();
    assert!(t2.immediate);
}

/// Destroy is refused while a shootdown on the space is unacknowledged:
/// page tables (and the CR3 value they can be reloaded from) must outlive
/// every in-flight generation.
#[test]
fn destroy_is_refused_while_shootdown_is_pending() {
    let mut m = three_cpu_machine();
    m.retire(SPACE_A).unwrap();
    let t = m
        .begin(
            SPACE_A,
            Op::Unmap,
            VaRange::page(0xD3_0000).unwrap(),
            INITIATOR,
        )
        .unwrap();
    match m.destroy(SPACE_A) {
        Err(ShootdownError::DestroyWithPending { space, gen }) => {
            assert_eq!(space, SPACE_A);
            assert_eq!(gen, t.gen);
        }
        other => panic!("destroy must wait for the in-flight generation: {other:?}"),
    }
    m.ack(SPACE_A, 1, t.gen).unwrap();
    m.leave(SPACE_A, INITIATOR).unwrap();
    m.leave(SPACE_A, 1).unwrap();
    m.destroy(SPACE_A).unwrap();
}

/// Generations are strictly monotonic across ops; an ack for a generation
/// that never existed (or already ended) is ignored and changes nothing.
#[test]
fn generations_are_monotonic_and_unknown_acks_are_ignored() {
    let mut m = three_cpu_machine();
    assert_eq!(m.gen(SPACE_A).unwrap(), 0);
    let t = m
        .begin(
            SPACE_A,
            Op::Unmap,
            VaRange::page(0xD4_0000).unwrap(),
            INITIATOR,
        )
        .unwrap();
    assert_eq!(m.ack(SPACE_A, 1, 99).unwrap(), AckResult::Stale);
    assert_eq!(
        m.ack(SPACE_A, 1, t.gen.wrapping_add(1)).unwrap(),
        AckResult::Stale
    );
    assert_eq!(
        m.waiting_mask(SPACE_A).unwrap(),
        1 << 1,
        "bogus acks change nothing"
    );
    m.ack(SPACE_A, 1, t.gen).unwrap();
    assert_eq!(m.gen(SPACE_A).unwrap(), 1);
    // Destroying the slot and re-registering it starts at gen 0 again, but
    // stale acks from the old incarnation are still ignored.
    m.leave(SPACE_A, INITIATOR).unwrap();
    m.leave(SPACE_A, 1).unwrap();
    m.destroy(SPACE_A).unwrap();
    m.register_space(SPACE_A).unwrap();
    assert_eq!(m.gen(SPACE_A).unwrap(), 0);
    assert_eq!(m.ack(SPACE_A, 1, t.gen).unwrap(), AckResult::Unexpected);
}

// ---------------------------------------------------------------------------
// 8. The inspection order the kernel's reaper depends on
// ---------------------------------------------------------------------------

/// `from_mask` names exactly the CPUs the mask sets, lowest index first.
///
/// The kernel needs this to print a diagnostic from an active-mask read —
/// "CPUs 2 and 5 are still resident" — where it has a mask rather than a
/// ticket it never saw.
#[test]
fn from_mask_names_exactly_the_set_cpus() {
    let list = shootdown::CpuList::from_mask(0b1010u64);
    assert_eq!(list.as_slice(), &[1, 3]);
    assert_eq!(list.len(), 2);
    assert!(list.contains(1));
    assert!(!list.contains(2));
    assert_eq!(shootdown::CpuList::from_mask(0).as_slice(), &[] as &[u8]);
    // A target list and the mask it came from agree, which is what makes the
    // transport's `mask_of` a faithful round-trip.
    let mut m = three_cpu_machine();
    let t = m
        .begin(
            SPACE_A,
            Op::Unmap,
            VaRange::page(0xE0_0000).unwrap(),
            INITIATOR,
        )
        .unwrap();
    assert_eq!(
        shootdown::CpuList::from_mask(1 << 1).as_slice(),
        t.targets.as_slice()
    );
}

/// **An outstanding generation always has a resident CPU to wait for.**
///
/// This is the invariant that makes `mm::shootdown_rt::destroy_gate`'s
/// residency-first ordering *terminate* rather than hang.
///
/// The gate reports `Resident` while CPUs are present and `Pending` otherwise,
/// and `reap` keeps the page tables alive on either. But `Pending` is
/// unreachable unless `waiting` can be non-empty while `active` is empty — so
/// unless that is impossible, a gate that checks residency first will report
/// "wait for cpu N to leave" forever on a space whose real problem is a
/// generation nobody will ever acknowledge.
///
/// It is impossible, for two reasons that the other tests pin separately:
/// `leave` drops the leaver from `waiting` (a CR3 switch flushed it, so it
/// owes nothing) and clears the op when the last one goes; and `set_offline`
/// is *refused* for a CPU that owes an ack. So the wait set is always a subset
/// of the active mask, and a resident CPU leaving is always progress.
#[test]
fn an_outstanding_generation_always_has_a_resident_cpu_to_wait_for() {
    let mut m = three_cpu_machine(); // cpu0 + cpu1 resident, cpu2 online
    let t = m
        .begin(
            SPACE_A,
            Op::Unmap,
            VaRange::page(0xE1_0000).unwrap(),
            INITIATOR,
        )
        .unwrap();
    assert!(!t.immediate);
    assert_eq!(t.targets.as_slice(), &[1]);

    // waiting ⊆ active, and both shrink together.
    assert_eq!(m.waiting_mask(SPACE_A).unwrap(), 1 << 1);
    assert_eq!(m.active_mask(SPACE_A).unwrap(), (1 << 0) | (1 << 1));
    assert!(m.waiting_mask(SPACE_A).unwrap() & !m.active_mask(SPACE_A).unwrap() == 0);

    // The initiator leaving shrinks the active mask but discharges nothing:
    // cpu1 still owes the only ack. Still: pending would imply resident.
    m.leave(SPACE_A, INITIATOR).unwrap();
    assert!(
        m.pending(SPACE_A).unwrap().is_some(),
        "cpu1 still owes an ack"
    );
    assert_eq!(
        m.active_mask(SPACE_A).unwrap(),
        1 << 1,
        "and it is still resident"
    );
    assert!(m.waiting_mask(SPACE_A).unwrap() & !m.active_mask(SPACE_A).unwrap() == 0);

    // Taking cpu1 offline is refused precisely because it owes that ack —
    // an offline CPU can never ack, so the op would hang until timeout.
    assert!(matches!(
        m.set_offline(1),
        Err(ShootdownError::CpuOwesAck { cpu: 1, gen }) if gen == t.gen
    ));

    // And the last resident CPU leaving *is* the ack: the generation
    // completes on the departure alone, leaving nothing to wait for.
    assert_eq!(
        m.leave(SPACE_A, 1).unwrap(),
        LeaveOutcome::CompletedOp { gen: t.gen }
    );
    assert!(m.pending(SPACE_A).unwrap().is_none());
    assert_eq!(m.active_mask(SPACE_A).unwrap(), 0);

    // Only now is the space destroyable, and no gate arm can disagree.
    m.retire(SPACE_A).unwrap();
    m.destroy(SPACE_A).unwrap();
}

// ---------------------------------------------------------------------------
// A3: range overflow must not describe a smaller range than the caller changed
// ---------------------------------------------------------------------------

#[test]
fn varange_overflow_is_rejected() {
    assert!(VaRange::new(0x1000, 0).is_none());
    assert!(VaRange::new(0x1001, 1).is_none());
    // pages * 4096 overflows u64
    assert!(VaRange::new(0, u64::MAX).is_none());
    // start + bytes overflows
    assert!(VaRange::new(u64::MAX - 4095, 2).is_none());
    assert!(VaRange::page(0x2000).is_some());
    // The named whole-space range is the const, not `new(0, u64::MAX)`.
    assert_eq!(VaRange::EVERYTHING.pages, u64::MAX);
}

#[test]
fn varange_covering_rounds_outward_never_in() {
    let r = VaRange::covering(0x1000, 0x1000).unwrap();
    assert_eq!(r.start, 0x1000);
    assert_eq!(r.pages, 1);
    // Unaligned start/len must cover every changed byte.
    let r = VaRange::covering(0x1001, 1).unwrap();
    assert_eq!(r.start, 0x1000);
    assert_eq!(r.pages, 1);
    let r = VaRange::covering(0x1fff, 2).unwrap();
    assert_eq!(r.start, 0x1000);
    assert_eq!(r.pages, 2);
    assert!(r.covers(0x1000));
    assert!(r.covers(0x2000));
    assert!(!r.covers(0x3000));
    assert!(VaRange::covering(0, 0).is_none());
    assert!(VaRange::covering(u64::MAX, 1).is_none());
}

/// Two remote targets: reuse is forbidden until every one of them acks.
#[test]
fn two_remote_targets_must_all_ack_before_reuse() {
    let mut m = Shootdown::new(TIMEOUT);
    for cpu in [0u8, 1, 2] {
        m.set_online(cpu).unwrap();
    }
    m.register_space(SPACE_A).unwrap();
    m.enter(SPACE_A, INITIATOR).unwrap();
    m.enter(SPACE_A, 1).unwrap();
    m.enter(SPACE_A, 2).unwrap();

    let page = VaRange::page(0xF0_0000).unwrap();
    let t = m.begin(SPACE_A, Op::Unmap, page, INITIATOR).unwrap();
    assert_eq!(t.targets.as_slice(), &[1, 2]);
    assert!(!m.can_reuse(SPACE_A, t.gen).unwrap());

    m.ack(SPACE_A, 1, t.gen).unwrap();
    assert!(
        !m.can_reuse(SPACE_A, t.gen).unwrap(),
        "one silent remote still blocks reuse"
    );

    m.ack(SPACE_A, 2, t.gen).unwrap();
    assert!(matches!(
        m.try_complete(SPACE_A).unwrap(),
        Completion::Complete(g) if g == t.gen
    ));
    assert!(m.can_reuse(SPACE_A, t.gen).unwrap());
}

/// Empty target set (initiator only / no-target) completes immediately and
/// allows reuse — the single-CPU and self-target fast path.
#[test]
fn no_target_begin_allows_reuse_immediately() {
    let mut m = two_cpu_machine(); // cpu0 resident and initiator; cpu1 elsewhere
    let page = VaRange::page(0xF1_0000).unwrap();
    let t = m.begin(SPACE_A, Op::Unmap, page, INITIATOR).unwrap();
    assert!(t.immediate);
    assert!(t.targets.is_empty());
    assert!(m.can_reuse(SPACE_A, t.gen).unwrap());
}

/// A recycled slot must not inherit the predecessor's completed generation.
#[test]
fn destroy_then_register_does_not_alias_generations() {
    let mut m = two_cpu_machine();
    let page = VaRange::page(0xF2_0000).unwrap();
    let t = m.begin(SPACE_A, Op::Unmap, page, INITIATOR).unwrap();
    assert!(t.immediate);
    assert!(m.can_reuse(SPACE_A, t.gen).unwrap());
    m.leave(SPACE_A, INITIATOR).unwrap();
    m.retire(SPACE_A).unwrap();
    m.destroy(SPACE_A).unwrap();
    assert!(
        m.can_reuse(SPACE_A, t.gen).is_err(),
        "destroyed slot is not a reuse oracle"
    );
    m.register_space(SPACE_A).unwrap();
    assert_eq!(m.gen(SPACE_A).unwrap(), 0);
    assert!(
        !m.can_reuse(SPACE_A, t.gen).unwrap(),
        "new slot starts at gen 0; old gen must not look completed"
    );
}
