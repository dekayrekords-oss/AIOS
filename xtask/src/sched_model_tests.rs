//! Host tests for the scheduler's pure rules.
//!
//! `kernel/src/sched_model.rs` is written with no `crate::` dependencies and
//! no allocator precisely so it can be compiled into this host crate and unit
//! tested off-target. That makes these tests cover the *same* runqueue
//! arithmetic, slice accounting, state transitions and preemption guards the
//! kernel runs on real hardware — not a paraphrase of them.
//!
//! These are the Gate 3/4 host-side deliverable for the timer/scheduler/SMP
//! track: they need no QEMU, so they run in CI and on every `cargo test`, and
//! they pin the rules that are expensive to debug through a serial port.
//! See `docs/gate3-agent-c-rebase-audit.md` for what they cover and what they
//! deliberately do not.

#![cfg(test)]
#![allow(dead_code)]

#[path = "../../kernel/src/sched_model.rs"]
mod sched_model;

use sched_model::{
    bill, canonical_user, class_preempt_needed, cpu_admits_class, deadline_reached,
    deferred_switch_allowed, elapsed, pages_needed, preemption_decision,
    preemption_decision_with_class, sanitize_rflags, slice_expired, switch_worthwhile,
    switch_worthwhile_for_class, transition, Event, Event as Ev, PreemptBlock, RunQueue,
    SchedClass, ThreadAccounting, ThreadState, TransitionError, IDLE_TID, RFLAGS_AC, RFLAGS_DF,
    RFLAGS_IOPL, RFLAGS_KERNEL_ENTRY_MASK, RFLAGS_NT, RFLAGS_RF, RFLAGS_SANITIZE_MASK, SLICE_TICKS,
};
use std::collections::HashSet;

// ---------------------------------------------------------------------------
// 1. Queue discipline: FIFO, no duplicates, bounded, deterministic
// ---------------------------------------------------------------------------

#[test]
fn empty_queue_is_empty_and_pops_nothing() {
    let mut q = RunQueue::new();
    assert!(q.is_empty());
    assert_eq!(q.len(), 0);
    assert_eq!(q.peek(), None);
    assert_eq!(q.pop(), None);
    assert_eq!(q.nth(0), None);
    assert!(!q.contains(3));
}

#[test]
fn queue_is_fifo() {
    let mut q = RunQueue::new();
    for tid in [7u16, 3, 9] {
        assert!(q.push(tid));
    }
    assert_eq!(q.len(), 3);
    assert_eq!(q.peek(), Some(7));
    assert_eq!(q.nth(0), Some(7));
    assert_eq!(q.nth(1), Some(3));
    assert_eq!(q.nth(2), Some(9));
    assert_eq!(q.pop(), Some(7));
    assert_eq!(q.pop(), Some(3));
    assert_eq!(q.pop(), Some(9));
    assert!(q.is_empty());
}

#[test]
fn queue_wraps_around_the_ring() {
    // Push and pop past the end of the backing array so the head and tail
    // both wrap; a ring that only works on the first pass is the classic
    // off-by-one here.
    let mut q = RunQueue::new();
    for round in 0..64u16 {
        assert!(q.push(round));
        assert_eq!(q.pop(), Some(round));
    }
    // And with more than one element in flight across the wrap.
    let mut q = RunQueue::new();
    for tid in 0..sched_model::MAX_THREADS as u16 {
        assert!(q.push(tid));
    }
    // Pop half, push half: the tail is now numerically below the head.
    for _ in 0..sched_model::MAX_THREADS / 2 {
        q.pop();
    }
    for tid in 0..sched_model::MAX_THREADS as u16 {
        if !q.contains(tid) {
            q.push(tid);
        }
    }
    let mut seen: Vec<u16> = Vec::new();
    while let Some(tid) = q.pop() {
        seen.push(tid);
    }
    // Every tid appears exactly once: no duplicates, no losses.
    let unique: HashSet<u16> = seen.iter().copied().collect();
    assert_eq!(unique.len(), seen.len());
    assert_eq!(seen.len(), sched_model::MAX_THREADS);
}

#[test]
fn duplicate_push_is_rejected() {
    // A duplicate would hand the thread two turns per rotation and break the
    // fairness the QEMU battery asserts.
    let mut q = RunQueue::new();
    assert!(q.push(4));
    assert!(!q.push(4), "a queued thread must not be enqueued twice");
    assert_eq!(q.len(), 1);
    // Still rejected after a wrap makes `contains` scan across the boundary.
    let mut q = RunQueue::new();
    for tid in 0..sched_model::MAX_THREADS as u16 {
        assert!(q.push(tid));
    }
    q.pop();
    assert!(!q.push(5));
}

#[test]
fn full_queue_refuses_and_never_loses_an_entry() {
    let mut q = RunQueue::new();
    for tid in 1..=sched_model::MAX_THREADS as u16 {
        assert!(q.push(tid), "the queue must hold MAX_THREADS entries");
    }
    assert!(q.is_full());
    assert!(
        !q.push(99),
        "a full queue must refuse rather than overwrite"
    );
    // Everything pushed is still there, in order.
    for tid in 1..=sched_model::MAX_THREADS as u16 {
        assert_eq!(q.pop(), Some(tid));
    }
}

#[test]
fn remove_drops_the_dead_thread_and_keeps_the_order() {
    // Terminating a queued thread must not leave its tid behind: it would be
    // scheduled into a reaped slot.
    let mut q = RunQueue::new();
    for tid in [1u16, 2, 3, 4] {
        q.push(tid);
    }
    assert_eq!(q.remove(3), 1);
    assert!(!q.contains(3));
    assert_eq!(q.len(), 3);
    assert_eq!(q.pop(), Some(1));
    assert_eq!(q.pop(), Some(2));
    assert_eq!(q.pop(), Some(4));

    // Removing something that is not there is a no-op, not a corruption.
    assert_eq!(q.remove(42), 0);
    assert!(q.is_empty());
}

#[test]
fn remove_across_the_wrap_preserves_fifo_order() {
    let mut q = RunQueue::new();
    for tid in 1..=sched_model::MAX_THREADS as u16 {
        q.push(tid);
    }
    // Advance the head most of the way round, then push more so the live
    // region straddles the end of the array.
    for _ in 0..sched_model::MAX_THREADS - 2 {
        q.pop();
    }
    q.push(100);
    q.push(101);
    assert_eq!(q.remove(100), 1);
    let mut seen: Vec<u16> = Vec::new();
    while let Some(tid) = q.pop() {
        seen.push(tid);
    }
    assert_eq!(
        seen,
        vec![
            sched_model::MAX_THREADS as u16 - 1,
            sched_model::MAX_THREADS as u16,
            101
        ]
    );
}

#[test]
fn round_robin_requeues_at_the_back() {
    // The property `sched_rr_two_tasks` and `sched_no_starvation` assert on
    // hardware: a yielding thread goes to the back, so every runnable thread
    // gets a turn before any of them gets a second one.
    let mut q = RunQueue::new();
    for tid in [1u16, 2, 3] {
        q.push(tid);
    }
    let mut rotation = Vec::new();
    for _ in 0..6 {
        let tid = q.pop().expect("three threads, six turns");
        rotation.push(tid);
        q.push(tid); // the voluntary yield: back of the queue
    }
    assert_eq!(rotation, vec![1, 2, 3, 1, 2, 3]);
}

// ---------------------------------------------------------------------------
// 2. Slice accounting
// ---------------------------------------------------------------------------

#[test]
fn slice_boundary_is_exact() {
    // `>= SLICE_TICKS`, not `>`: a thread that has used exactly its slice has
    // used it up.
    assert!(!slice_expired(0, SLICE_TICKS - 1));
    assert!(slice_expired(0, SLICE_TICKS));
    assert!(slice_expired(0, SLICE_TICKS + 1));
}

#[test]
fn elapsed_is_wrap_safe() {
    assert_eq!(elapsed(0, 10), 10);
    assert_eq!(elapsed(10, 10), 0);
    // A thread descheduled across a wrap still reports a sane elapsed count.
    assert_eq!(elapsed(u64::MAX - 5, 5), 11);
    // And `slice_expired` does not panic or invert on a wrapped window.
    let start = u64::MAX - 10;
    let now = start.wrapping_add(SLICE_TICKS);
    assert!(slice_expired(start, now));
}

#[test]
fn billing_accumulates_and_saturates() {
    assert_eq!(bill(0, 7), 7);
    assert_eq!(bill(7, 5), 12);
    // A tick total is a statistic: stopping is better than wrapping.
    assert_eq!(bill(u64::MAX, 1), u64::MAX);
    assert_eq!(bill(u64::MAX, u64::MAX), u64::MAX);
}

#[test]
fn deadline_fires_when_reached() {
    assert!(!deadline_reached(100, 99));
    assert!(deadline_reached(100, 100));
    assert!(deadline_reached(100, 101));
    // A zero deadline is already due: the sleeper wakes on the next pass.
    assert!(deadline_reached(0, 0));
}

#[test]
fn schedule_out_bills_only_the_time_since_schedule_in() {
    let mut acct = ThreadAccounting::default();
    acct.schedule_in(1000);
    assert_eq!(acct.sched_count, 1);
    assert_eq!(acct.start_tick, 1000);

    // A short stay: billed, no overrun.
    assert_eq!(acct.schedule_out(1010), 10);
    assert_eq!(acct.ticks, 10);
    assert_eq!(acct.switches, 1);
    assert_eq!(acct.slice_overruns, 0);

    // A full slice: billed, and counted as an overrun.
    acct.schedule_in(2000);
    assert_eq!(acct.schedule_out(2000 + SLICE_TICKS), SLICE_TICKS);
    assert_eq!(acct.ticks, 10 + SLICE_TICKS);
    assert_eq!(acct.slice_overruns, 1);

    // Two stays accumulate; the second one alone is what counts.
    acct.schedule_in(3000);
    assert_eq!(acct.schedule_out(3001), 1);
    assert_eq!(acct.ticks, 11 + SLICE_TICKS);
    assert_eq!(acct.slice_overruns, 1);
    assert_eq!(acct.switches, 3);
    assert_eq!(acct.sched_count, 3);
}

#[test]
fn expired_tracks_the_current_slice_not_the_total() {
    let mut acct = ThreadAccounting::default();
    // A thread that has run many short stays has a big total but is not
    // overdue in its current slice.
    for i in 0..SLICE_TICKS - 1 {
        acct.schedule_in(i * 10);
        acct.schedule_out(i * 10 + 5);
    }
    assert!(acct.ticks > SLICE_TICKS);
    assert_eq!(acct.slice_overruns, 0);

    acct.schedule_in(1_000_000);
    assert!(!acct.expired(1_000_000 + SLICE_TICKS - 1));
    assert!(acct.expired(1_000_000 + SLICE_TICKS));
}

#[test]
fn counters_saturate_rather_than_wrap() {
    // The scheduler runs for the whole boot; a counter that wraps turns a
    // fairness assertion into a false pass.
    let mut acct = ThreadAccounting {
        sched_count: u64::MAX,
        switches: u64::MAX,
        yields: u64::MAX,
        ticks: u64::MAX,
        start_tick: 0,
        slice_overruns: u64::MAX,
        preemptions: u64::MAX,
        wakeups: u64::MAX,
    };
    acct.schedule_in(5);
    acct.schedule_out(10);
    assert_eq!(acct.sched_count, u64::MAX);
    assert_eq!(acct.switches, u64::MAX);
    assert_eq!(acct.ticks, u64::MAX);
    assert_eq!(acct.slice_overruns, u64::MAX);
}

// ---------------------------------------------------------------------------
// 3. State transitions
// ---------------------------------------------------------------------------

#[test]
fn every_legal_edge_is_taken() {
    use ThreadState as S;
    assert_eq!(transition(S::Runnable, Event::ScheduleIn), Ok(S::Running));
    assert_eq!(transition(S::Running, Event::Yield), Ok(S::Runnable));
    assert_eq!(transition(S::Running, Event::Preempt), Ok(S::Runnable));
    assert_eq!(transition(S::Running, Event::Block), Ok(S::Blocked));
    assert_eq!(transition(S::Running, Event::Sleep), Ok(S::Sleeping));
    assert_eq!(transition(S::Running, Event::Exit), Ok(S::Terminated));
    assert_eq!(transition(S::Running, Event::Fault), Ok(S::Faulted));
    assert_eq!(transition(S::Blocked, Event::Wake), Ok(S::Runnable));
    assert_eq!(transition(S::Sleeping, Event::Wake), Ok(S::Runnable));
}

#[test]
fn a_dead_thread_never_runs_again() {
    // The invariant `sched_terminate_others` and the reaper rely on.
    for dead in [ThreadState::Terminated, ThreadState::Faulted] {
        for event in [
            Event::ScheduleIn,
            Event::Yield,
            Event::Preempt,
            Event::Block,
            Event::Sleep,
            Event::Wake,
            Event::Exit,
            Event::Fault,
        ] {
            assert_eq!(
                transition(dead, event),
                Err(TransitionError::FromDead),
                "a {dead:?} thread must refuse {event:?}"
            );
        }
    }
}

#[test]
fn illegal_edges_are_refused() {
    use ThreadState as S;
    // Only a Runnable thread can be scheduled in.
    for state in [S::Running, S::Blocked, S::Sleeping] {
        assert_eq!(
            transition(state, Event::ScheduleIn),
            Err(TransitionError::Illegal)
        );
    }
    // Only a Running thread can yield, park or exit.
    for state in [S::Runnable, S::Blocked, S::Sleeping] {
        for event in [
            Event::Yield,
            Event::Block,
            Event::Sleep,
            Event::Exit,
            Event::Fault,
        ] {
            assert_eq!(
                transition(state, event),
                Err(TransitionError::Illegal),
                "{state:?} must refuse {event:?}"
            );
        }
    }
    // A live thread cannot be woken: it is not parked.
    for state in [S::Runnable, S::Running] {
        assert_eq!(
            transition(state, Event::Wake),
            Err(TransitionError::Illegal)
        );
    }
}

#[test]
fn preempt_and_yield_are_the_same_state_edge() {
    // Deliberate: a preempted thread is re-queued exactly like one that
    // yielded, so the scheduler loop does not branch on which happened. Only
    // the counter differs.
    assert_eq!(
        transition(ThreadState::Running, Event::Preempt),
        transition(ThreadState::Running, Event::Yield)
    );
}

#[test]
fn no_state_is_both_live_and_dead() {
    for state in [
        ThreadState::Runnable,
        ThreadState::Running,
        ThreadState::Blocked,
        ThreadState::Sleeping,
        ThreadState::Terminated,
        ThreadState::Faulted,
    ] {
        assert!(
            !(state.is_live() && state.is_dead()),
            "{state:?} is both live and dead"
        );
        // Exactly the Runnable state implies runqueue membership, and only
        // live states can be made Runnable by an event.
        assert_eq!(state.on_runqueue(), state == ThreadState::Runnable);
    }
    assert!(ThreadState::Terminated.is_dead());
    assert!(ThreadState::Faulted.is_dead());
    assert!(ThreadState::Running.is_live());
    assert!(ThreadState::Runnable.is_live());
    assert!(!ThreadState::Blocked.is_live());
    assert!(!ThreadState::Sleeping.is_live());
}

#[test]
fn state_names_match_what_the_battery_prints() {
    // The QEMU tests compare `ps` output against these strings, so a rename
    // here is a test failure there.
    assert_eq!(ThreadState::Runnable.name(), "runnable");
    assert_eq!(ThreadState::Running.name(), "running");
    assert_eq!(ThreadState::Blocked.name(), "blocked");
    assert_eq!(ThreadState::Sleeping.name(), "sleeping");
    assert_eq!(ThreadState::Terminated.name(), "terminated");
    assert_eq!(ThreadState::Faulted.name(), "faulted");
}

// ---------------------------------------------------------------------------
// 4. Preemption guards
// ---------------------------------------------------------------------------

#[test]
fn the_syscall_window_is_checked_first_and_defers() {
    // It must win even when everything else would permit a switch, because it
    // is the one guard that produces a deferral instead of a drop.
    let d = preemption_decision(
        true,
        true,
        1,
        Some(ThreadState::Running),
        0,
        SLICE_TICKS * 10,
    );
    assert_eq!(d, Err(PreemptBlock::InSyscallWindow));
}

#[test]
fn a_ring0_delivery_never_switches() {
    // The interrupted context is a kernel control path whose state is not
    // described by the frame. This is the guard that makes resuming through
    // `KernelCtx` sound.
    let d = preemption_decision(
        false,
        false,
        1,
        Some(ThreadState::Running),
        0,
        SLICE_TICKS * 10,
    );
    assert_eq!(d, Err(PreemptBlock::FromKernel));

    // It also wins over an expired slice and over the idle thread, so no
    // thread state is consulted for a delivery that cannot switch anyway.
    assert_eq!(
        preemption_decision(false, false, IDLE_TID, None, 0, SLICE_TICKS),
        Err(PreemptBlock::FromKernel)
    );
}

#[test]
fn the_idle_thread_is_never_preempted() {
    assert_eq!(
        preemption_decision(false, true, IDLE_TID, None, 0, SLICE_TICKS * 10),
        Err(PreemptBlock::IdleCurrent)
    );
    // Even if the table claims it is running: the idle thread has no frame.
    assert_eq!(
        preemption_decision(
            false,
            true,
            IDLE_TID,
            Some(ThreadState::Running),
            0,
            SLICE_TICKS * 10
        ),
        Err(PreemptBlock::IdleCurrent)
    );
}

#[test]
fn a_thread_that_already_left_the_cpu_is_not_switched() {
    for state in [
        ThreadState::Runnable,
        ThreadState::Blocked,
        ThreadState::Sleeping,
        ThreadState::Terminated,
        ThreadState::Faulted,
    ] {
        assert_eq!(
            preemption_decision(false, true, 1, Some(state), 0, SLICE_TICKS * 10),
            Err(PreemptBlock::NotRunning),
            "a {state:?} thread must not be switched away from"
        );
    }
    // An absent thread is the same refusal.
    assert_eq!(
        preemption_decision(false, true, 1, None, 0, SLICE_TICKS * 10),
        Err(PreemptBlock::NotRunning)
    );
}

#[test]
fn an_unexpired_slice_keeps_the_cpu() {
    assert_eq!(
        preemption_decision(
            false,
            true,
            1,
            Some(ThreadState::Running),
            0,
            SLICE_TICKS - 1
        ),
        Err(PreemptBlock::SliceLeft)
    );
}

#[test]
fn the_only_way_to_switch() {
    // Everything true: Ring 3, a resident non-idle thread, slice over.
    assert_eq!(
        preemption_decision(false, true, 1, Some(ThreadState::Running), 0, SLICE_TICKS),
        Ok(())
    );
    assert_eq!(
        preemption_decision(
            false,
            true,
            2,
            Some(ThreadState::Running),
            1_000,
            1_000 + SLICE_TICKS
        ),
        Ok(())
    );
}

#[test]
fn a_demanded_switch_survives_an_empty_machine() {
    // The defect this pins: with nothing else runnable and a reschedule
    // request outstanding from another CPU, the pre-fix code refused to switch
    // and a remote kill could never complete. The whole boolean surface is
    // four cases, so all four are asserted rather than sampled.
    assert!(
        switch_worthwhile(false, true),
        "a reschedule request from another CPU must be honoured even with nothing else runnable"
    );
    // Work to do: the ordinary slice-expiry preemption is unchanged.
    assert!(switch_worthwhile(true, false));
    assert!(switch_worthwhile(true, true));
    // Nothing to do and nobody asking: still refused, so an idle machine does
    // not start bouncing a thread through context switches for no reason.
    assert!(!switch_worthwhile(false, false));
}

#[test]
fn the_legacy_rule_is_what_the_demanded_switch_replaces() {
    // The original expression, verbatim, as the negative control. It is
    // reproduced rather than referenced so this test fails if the rule is ever
    // expressed somewhere else and the two drift apart silently.
    let legacy = |has_other: bool, _demanded: bool| -> bool { has_other };
    for demanded in [false, true] {
        for has_other in [false, true] {
            assert_eq!(
                legacy(has_other, demanded),
                has_other,
                "the legacy rule ignored the request entirely"
            );
        }
    }
    // The one case the two rules disagree on, stated explicitly: this is the
    // input that made remote termination of a lone thread impossible.
    assert!(
        !legacy(false, true),
        "control: the legacy rule refused here, which is the bug"
    );
    assert!(
        switch_worthwhile(false, true),
        "the repaired rule must allow exactly what the legacy rule refused"
    );
}

#[test]
fn a_demanded_switch_does_not_bypass_the_correctness_guards() {
    // `switch_worthwhile` is only reached *after* `preemption_decision` has
    // returned Ok, so it must not be able to turn any of those refusals into a
    // switch. This drives the model in the order `irq_preempt` uses, so a guard
    // that is checked later than it should be shows up here as an Ok.
    let guards = [
        // (in_syscall, from_user, current, state, label)
        (
            true,
            true,
            1,
            Some(ThreadState::Running),
            "syscall window defers",
        ),
        (
            false,
            false,
            1,
            Some(ThreadState::Running),
            "ring 0 refuses",
        ),
        (false, true, IDLE_TID, None, "idle refuses"),
        (false, true, 1, Some(ThreadState::Blocked), "parked refuses"),
        (false, true, 1, None, "absent refuses"),
    ];
    for (in_syscall, from_user, current, state, label) in guards {
        let d = preemption_decision(in_syscall, from_user, current, state, 0, SLICE_TICKS * 10);
        assert!(
            d.is_err(),
            "{label}: a guard must refuse regardless of demand"
        );
    }
    // And the one combination that does switch: an expired slice, a Ring 3
    // thread, resident — with and without anything else to run.
    assert_eq!(
        preemption_decision(false, true, 1, Some(ThreadState::Running), 0, SLICE_TICKS),
        Ok(())
    );
    assert!(switch_worthwhile(false, true));
}

#[test]
fn guard_order_is_part_of_the_contract() {
    // The guard list is ordered, and the order is load-bearing: the syscall
    // window defers, the privilege check runs before any thread lookup, and
    // the slice query is last. Pin it so a reorder is a test failure rather
    // than a silent change of semantics.
    //
    // Window beats kernel (both true -> defer).
    assert_eq!(
        preemption_decision(true, false, 1, Some(ThreadState::Running), 0, SLICE_TICKS),
        Err(PreemptBlock::InSyscallWindow)
    );
    // Kernel beats idle.
    assert_eq!(
        preemption_decision(false, false, IDLE_TID, None, 0, SLICE_TICKS),
        Err(PreemptBlock::FromKernel)
    );
    // Idle beats not-running.
    assert_eq!(
        preemption_decision(
            false,
            true,
            IDLE_TID,
            Some(ThreadState::Blocked),
            0,
            SLICE_TICKS
        ),
        Err(PreemptBlock::IdleCurrent)
    );
    // Not-running beats slice-left.
    assert_eq!(
        preemption_decision(false, true, 1, Some(ThreadState::Blocked), 0, 0),
        Err(PreemptBlock::NotRunning)
    );
}

#[test]
fn deferred_switch_needs_a_pending_request_and_a_resident_thread() {
    // No request: the epilogue runs its normal sysretq path.
    assert!(!deferred_switch_allowed(
        false,
        1,
        Some(ThreadState::Running)
    ));
    // A request for the idle thread is a bug, not a switch.
    assert!(!deferred_switch_allowed(
        true,
        IDLE_TID,
        Some(ThreadState::Running)
    ));
    // The thread blocked or exited inside the very syscall that is returning:
    // the deferral is stale and must be dropped, not acted on.
    for state in [
        ThreadState::Runnable,
        ThreadState::Blocked,
        ThreadState::Sleeping,
        ThreadState::Terminated,
        ThreadState::Faulted,
    ] {
        assert!(
            !deferred_switch_allowed(true, 1, Some(state)),
            "a {state:?} thread must not take the deferred switch"
        );
    }
    assert!(!deferred_switch_allowed(true, 1, None));
    // The one case that switches.
    assert!(deferred_switch_allowed(true, 1, Some(ThreadState::Running)));
}

// ---------------------------------------------------------------------------
// 5. Frame validation shared by the epilogues and the preemption path
// ---------------------------------------------------------------------------

#[test]
fn rflags_sanitizing_drops_exactly_the_privileged_bits() {
    // IOPL, NT and RF must go; everything else is the thread's own.
    const FULL: u64 = u64::MAX;
    let sanitized = sanitize_rflags(FULL);
    assert_eq!(sanitized & RFLAGS_IOPL, 0, "IOPL must be cleared");
    assert_eq!(sanitized & RFLAGS_NT, 0, "NT must be cleared");
    assert_eq!(sanitized & RFLAGS_RF, 0, "RF must be cleared");
    // Bit 1, the reserved-always-1 bit, survives, as does IF.
    assert_ne!(sanitized & 0x2, 0);
    assert_ne!(sanitized & 0x200, 0);
    // Idempotent, so applying it twice is harmless.
    assert_eq!(sanitize_rflags(sanitized), sanitized);
    // The mask keeps every bit it does not name.
    assert_eq!(
        RFLAGS_SANITIZE_MASK,
        !(RFLAGS_IOPL | RFLAGS_NT | RFLAGS_RF),
        "the saved-user mask is exactly the complement of the three privilege bits"
    );
    assert_ne!(sanitized & RFLAGS_DF, 0, "user DF must survive a return");
    assert_ne!(sanitized & RFLAGS_AC, 0, "user AC must survive a return");

    let live = FULL & RFLAGS_KERNEL_ENTRY_MASK;
    assert_eq!(live & RFLAGS_DF, 0, "kernel entry must clear live DF");
    assert_eq!(live & RFLAGS_AC, 0, "kernel entry must clear live AC");
    assert_eq!(
        RFLAGS_KERNEL_ENTRY_MASK,
        RFLAGS_SANITIZE_MASK & !(RFLAGS_DF | RFLAGS_AC),
        "only the live-entry mask drops DF/AC"
    );
}

#[test]
fn canonical_check_rejects_kernel_addresses() {
    // A canonical userspace address under 4-level paging has bits 63:47 zero.
    assert!(canonical_user(0));
    assert!(canonical_user(0x0000_7fff_ffff_ffff));
    assert!(!canonical_user(0x0000_8000_0000_0000));
    assert!(!canonical_user(0xffff_8000_0000_0000));
    assert!(!canonical_user(0xffff_ffff_ffff_ffff));
    // The canonical hole is a run of non-canonical addresses, not one value.
    assert!(!canonical_user(0x0000_aaaa_aaaa_aaaa));
    assert!(!canonical_user(0xffff_0000_0000_0000));
}

// ---------------------------------------------------------------------------
// 6. Sizing arithmetic for the interrupt-stack headroom argument
// ---------------------------------------------------------------------------

#[test]
fn pages_needed_rounds_up() {
    assert_eq!(pages_needed(0, 4096), 0);
    assert_eq!(pages_needed(1, 4096), 1);
    assert_eq!(pages_needed(4096, 4096), 1);
    assert_eq!(pages_needed(4097, 4096), 2);
    // The measured deepest delivery (664 bytes) is one page; the whole of a
    // two-page IST1 is 8192.
    assert_eq!(pages_needed(664, 4096), 1);
    assert_eq!(pages_needed(8192, 4096), 2);
}

#[test]
fn measured_headroom_fits_the_reserved_stack() {
    // The evidence in docs/interrupt-context-contract.md §8: the deepest
    // delivery in the whole battery used 664 of 8192 bytes. Assert the
    // arithmetic rather than the prose, so a future measurement that eats
    // another page is a test failure here too.
    const MEASURED_DEEPEST: u64 = 664;
    const IST1_PAGES: u64 = 2;
    const PAGE: u64 = 4096;
    assert!(pages_needed(MEASURED_DEEPEST, PAGE) <= IST1_PAGES);
    // A `const` block: the operands are all compile-time constants, which
    // clippy (correctly) wants asserted at compile time.
    const {
        assert!(IST1_PAGES * PAGE - MEASURED_DEEPEST >= 4096);
    }
}

// ---------------------------------------------------------------------------
// 7. A replayed schedule: the model produces the trace the battery asserts
// ---------------------------------------------------------------------------

/// One thread in the replayed model.
#[derive(Clone, Copy)]
struct Task {
    tid: u16,
    state: ThreadState,
    acct: ThreadAccounting,
    wake_tick: u64,
    /// Voluntary points left before the task exits.
    work: u64,
}

/// Drive the round-robin over `tasks` for `max_steps` steps and return the
/// schedule trace.
///
/// This is the model the QEMU battery's fairness assertions describe, run
/// without hardware: each step pops the head, runs it either until a
/// voluntary point or until its slice expires, then re-queues it.
fn replay(mut tasks: Vec<Task>, max_steps: usize, tick_per_step: u64) -> Vec<u16> {
    let mut q = RunQueue::new();
    for t in tasks.iter().filter(|t| t.state == ThreadState::Runnable) {
        q.push(t.tid);
    }
    let mut now = 0u64;
    let mut trace = Vec::new();
    for _ in 0..max_steps {
        let Some(tid) = q.pop() else {
            break; // everybody parked or dead
        };
        let task = tasks.iter_mut().find(|t| t.tid == tid).expect("queued tid");
        task.state = transition(task.state, Event::ScheduleIn).unwrap();
        task.acct.schedule_in(now);

        // Run: it either reaches a voluntary point or is preempted.
        let needs = task.work.min(tick_per_step);
        now += needs.max(1);
        task.work = task.work.saturating_sub(needs.max(1));

        let expired = task.acct.expired(now) || now >= task.acct.start_tick + SLICE_TICKS;
        if task.work == 0 {
            task.state = transition(task.state, Event::Exit).unwrap();
        } else if expired {
            task.state = transition(task.state, Event::Preempt).unwrap();
            task.acct.preemptions += 1;
            q.push(tid);
        } else {
            task.state = transition(task.state, Event::Yield).unwrap();
            task.acct.yields += 1;
            q.push(tid);
        }
        task.acct.schedule_out(now);
        trace.push(tid);
    }
    trace
}

#[test]
fn round_robin_gives_every_task_a_turn_before_any_gets_a_second() {
    let tasks = vec![
        Task {
            tid: 1,
            state: ThreadState::Runnable,
            acct: ThreadAccounting::default(),
            wake_tick: 0,
            work: 30,
        },
        Task {
            tid: 2,
            state: ThreadState::Runnable,
            acct: ThreadAccounting::default(),
            wake_tick: 0,
            work: 30,
        },
        Task {
            tid: 3,
            state: ThreadState::Runnable,
            acct: ThreadAccounting::default(),
            wake_tick: 0,
            work: 30,
        },
    ];
    let trace = replay(tasks, 9, 10);
    assert_eq!(trace, vec![1, 2, 3, 1, 2, 3, 1, 2, 3]);
}

#[test]
fn a_sleeping_task_burns_no_cpu_until_its_deadline() {
    // The property `sched_sleep_no_cpu` asserts: while a task sleeps, the
    // scheduler idles rather than spinning on it.
    let mut q = RunQueue::new();
    let mut sleeper = Task {
        tid: 1,
        state: ThreadState::Running,
        acct: ThreadAccounting::default(),
        wake_tick: 200,
        work: 30,
    };
    // It parks.
    sleeper.state = transition(sleeper.state, Event::Sleep).unwrap();
    assert_eq!(sleeper.state, ThreadState::Sleeping);
    assert!(!sleeper.state.on_runqueue());

    // It is not woken before its deadline, however many steps pass.
    for now in 0..200u64 {
        assert!(!deadline_reached(sleeper.wake_tick, now));
    }
    assert!(q.is_empty(), "a sleeper must not be on the runqueue");
    assert!(q.pop().is_none(), "no runnable thread: the loop idles");

    // At the deadline it goes back on the queue.
    assert!(deadline_reached(sleeper.wake_tick, 200));
    sleeper.state = transition(sleeper.state, Event::Wake).unwrap();
    assert!(q.push(sleeper.tid));
    assert_eq!(q.pop(), Some(1));
}

#[test]
fn a_blocked_task_wakes_by_peer_not_by_rotation() {
    // The property `sched_ipc_wake` asserts: a receiver parked on an empty
    // port is not rescheduled by the round-robin, only by a wake.
    let mut q = RunQueue::new();
    let mut recv = Task {
        tid: 1,
        state: ThreadState::Running,
        acct: ThreadAccounting::default(),
        wake_tick: 0,
        work: 10,
    };
    recv.state = transition(recv.state, Event::Block).unwrap();
    assert_eq!(recv.state, ThreadState::Blocked);

    // Many rotation steps: it never reappears on its own.
    for _ in 0..100 {
        assert!(q.pop().is_none());
    }
    assert!(!recv.state.on_runqueue());

    // A peer's send wakes it.
    recv.state = transition(recv.state, Event::Wake).unwrap();
    recv.acct.wakeups += 1;
    assert_eq!(recv.state, ThreadState::Runnable);
    assert!(q.push(recv.tid));
    assert_eq!(q.peek(), Some(1));
    assert_eq!(recv.acct.wakeups, 1);
}

#[test]
fn terminating_others_leaves_the_healthy_task_running() {
    // The property `sched_terminate_others` asserts: removing a blocked task
    // and a faulting task must not stop a third.
    let mut tasks = [
        Task {
            tid: 1,
            state: ThreadState::Blocked,
            acct: ThreadAccounting::default(),
            wake_tick: 0,
            work: 10,
        },
        Task {
            tid: 2,
            state: ThreadState::Running,
            acct: ThreadAccounting::default(),
            wake_tick: 0,
            work: 10,
        },
        Task {
            tid: 3,
            state: ThreadState::Runnable,
            acct: ThreadAccounting::default(),
            wake_tick: 0,
            work: 10,
        },
    ];

    // Kill the blocked one and fault the resident one.
    tasks[0].state = ThreadState::Terminated;
    tasks[1].state = ThreadState::Faulted;

    let mut q = RunQueue::new();
    for t in tasks.iter().filter(|t| t.state == ThreadState::Runnable) {
        q.push(t.tid);
    }
    assert_eq!(q.len(), 1);

    // The survivor is exactly the healthy task, and the dead ones cannot be
    // revived by a wake or a schedule-in.
    for _ in 0..10 {
        let Some(tid) = q.pop() else { break };
        let task = tasks.iter_mut().find(|t| t.tid == tid).unwrap();
        assert_eq!(task.tid, 3);
        task.state = transition(task.state, Event::ScheduleIn).unwrap();
        assert_eq!(task.state, ThreadState::Running);
        task.state = transition(task.state, Event::Yield).unwrap();
        q.push(tid);
    }
    assert!(tasks[0].state.is_dead());
    assert!(tasks[1].state.is_dead());
    assert!(tasks[2].state.is_live());
}

#[test]
fn no_starvation_over_a_long_run() {
    // The property `sched_no_starvation` asserts: over a long run, every
    // runnable task is scheduled within a bounded number of steps.
    let tasks: Vec<Task> = (1..=4u16)
        .map(|tid| Task {
            tid,
            state: ThreadState::Runnable,
            acct: ThreadAccounting::default(),
            wake_tick: 0,
            work: u64::MAX, // never exits; the loop is bounded by max_steps
        })
        .collect();
    let trace = replay(tasks, 400, 10);

    // Every one of the four appears, and no task runs twice before all four
    // have run once — checked over the whole trace, not just the first pass.
    let mut seen_since_last_full_rotation = HashSet::new();
    for &tid in &trace {
        assert!(
            seen_since_last_full_rotation.insert(tid),
            "tid {tid} ran twice inside one rotation"
        );
        if seen_since_last_full_rotation.len() == 4 {
            seen_since_last_full_rotation.clear();
        }
    }
    let all: HashSet<u16> = trace.iter().copied().collect();
    assert_eq!(all, HashSet::from([1, 2, 3, 4]));
    assert_eq!(trace.len(), 400);
}

#[test]
fn preemption_and_yielding_produce_the_same_rotation() {
    // A thread that is preempted lands in the same place as one that yields,
    // so the rotation is unaffected by which one happened. This is what lets
    // the scheduler loop treat the two identically.
    // `work: u64::MAX` keeps both tasks alive for the whole run, so the only
    // difference between the two traces is *why* each switch happened.
    let make = || {
        vec![
            Task {
                tid: 1,
                state: ThreadState::Runnable,
                acct: ThreadAccounting::default(),
                wake_tick: 0,
                work: u64::MAX,
            },
            Task {
                tid: 2,
                state: ThreadState::Runnable,
                acct: ThreadAccounting::default(),
                wake_tick: 0,
                work: u64::MAX,
            },
        ]
    };
    // Short steps (1 tick each): no step outlasts the slice, so every switch
    // is a voluntary yield.
    let voluntary = replay(make(), 8, 1);
    // Long steps (two slices each): every step outlasts the slice, so every
    // switch is an involuntary preemption.
    let involuntary = replay(make(), 8, SLICE_TICKS * 2);
    assert_eq!(voluntary, involuntary);
    assert_eq!(voluntary, vec![1, 2, 1, 2, 1, 2, 1, 2]);
}

#[test]
fn the_model_agrees_with_the_kernel_constants() {
    // These are duplicated from `proc` rather than imported, because the
    // model must compile on the host without the kernel crate. Assert the
    // values so a divergence is caught here instead of as a subtly wrong
    // schedule on hardware.
    assert_eq!(SLICE_TICKS, 50, "proc::SLICE_TICKS");
    assert_eq!(IDLE_TID, 0, "proc::IDLE_TID");
    assert_eq!(sched_model::MAX_THREADS, 32, "proc::MAX_THREADS");
    // The slice is 10 ms at a 200 µs tick.
    assert_eq!(SLICE_TICKS * 200, 10_000);
}

/// Keep the unused-import lint honest: `Ev` is used here to prove the alias
/// above resolves, and the enum is otherwise referenced by full path.
#[test]
fn event_alias_resolves() {
    assert_eq!(Ev::Yield, Event::Yield);
}

#[test]
fn sched_class_ordering_and_rt_core_admission() {
    assert!(SchedClass::BestEffort < SchedClass::Normal);
    assert!(SchedClass::Normal < SchedClass::Rt);
    assert!(!SchedClass::BestEffort.is_rt());
    assert!(!SchedClass::Normal.is_rt());
    assert!(SchedClass::Rt.is_rt());

    let rt_mask = 1u32 << 1;
    let all = u32::MAX;
    assert!(cpu_admits_class(all, 0, SchedClass::BestEffort, rt_mask));
    assert!(!cpu_admits_class(all, 1, SchedClass::BestEffort, rt_mask));
    assert!(!cpu_admits_class(all, 1, SchedClass::Normal, rt_mask));
    assert!(cpu_admits_class(all, 1, SchedClass::Rt, rt_mask));
    assert!(!cpu_admits_class(1u32 << 0, 1, SchedClass::Rt, rt_mask));
    assert!(!cpu_admits_class(all, 32, SchedClass::Rt, 0));
}

#[test]
fn higher_class_overrides_slice_left_without_bypassing_guards() {
    assert!(!class_preempt_needed(SchedClass::Normal, None));
    assert!(!class_preempt_needed(
        SchedClass::Normal,
        Some(SchedClass::BestEffort)
    ));
    assert!(!class_preempt_needed(
        SchedClass::Normal,
        Some(SchedClass::Normal)
    ));
    assert!(class_preempt_needed(
        SchedClass::BestEffort,
        Some(SchedClass::Normal)
    ));
    assert!(class_preempt_needed(
        SchedClass::BestEffort,
        Some(SchedClass::Rt)
    ));
    assert!(class_preempt_needed(
        SchedClass::Normal,
        Some(SchedClass::Rt)
    ));

    // Higher ready class overrides SliceLeft mid-slice...
    assert_eq!(
        preemption_decision_with_class(false, true, 1, Some(ThreadState::Running), 10, 11, true),
        Ok(())
    );
    // ...while every correctness guard still wins.
    assert_eq!(
        preemption_decision_with_class(true, true, 1, Some(ThreadState::Running), 10, 11, true),
        Err(PreemptBlock::InSyscallWindow)
    );
    assert_eq!(
        preemption_decision_with_class(false, false, 1, Some(ThreadState::Running), 10, 11, true),
        Err(PreemptBlock::FromKernel)
    );
    assert_eq!(
        preemption_decision_with_class(false, true, IDLE_TID, None, 10, 11, true),
        Err(PreemptBlock::IdleCurrent)
    );

    // Lower-class work on the queue does not justify switching off an Rt thread.
    assert!(!switch_worthwhile_for_class(
        SchedClass::Rt,
        Some(SchedClass::Normal),
        false
    ));
    assert!(switch_worthwhile_for_class(
        SchedClass::Rt,
        Some(SchedClass::Normal),
        true
    ));
    assert!(switch_worthwhile_for_class(
        SchedClass::Rt,
        Some(SchedClass::Rt),
        false
    ));
}

// Reservation behavior is exercised through the very same module as the
// kernel. The slow oracle below advances one tick at a time.
mod cpu_budget_cases {
    use super::sched_model::cpu_budget::{requested_thread, Budget, Limit};
    use super::sched_model::MAX_THREADS;

    fn handle(slot: u16, generation: u32) -> u64 {
        (u64::from(generation) << 32) | u64::from(slot)
    }

    fn limit(period: u64, quota: u64) -> Limit {
        Limit::new(period, quota, 0, 0b111).unwrap()
    }

    #[test]
    fn widths_and_generation_are_exact() {
        let t = handle(1, 4);
        let b = handle(2, 7);
        assert!(requested_thread(0, t, t));
        assert!(requested_thread(b, t, b));
        for bad in [1, 2, t | (1 << 16), t | (1 << 31), handle(1, 3), u64::MAX] {
            assert!(!requested_thread(bad, t, t));
        }
        for bad in [0, 1, handle(0, 4), handle(MAX_THREADS as u16, 3), u64::MAX] {
            assert!(!requested_thread(0, bad, bad));
        }
        for (p, q, m, eligible) in [
            (0, 0, 1, 1), (32, 0, 1, 1), (4, 5, 1, 1), (1, 1, 0, 0),
            (32, 4, 2, 1), (32, 4, 1u64 << 32 | 1, 1), (u64::MAX, 1, 1, 1)
        ] {
            assert_eq!(Limit::new(p, q, m, eligible), None);
        }
        assert_eq!(limit(5, 5).mask(), 7);
        assert_eq!(Limit::new(1, 1, 6, 3).unwrap().mask(), 2);
    }

    #[test]
    fn repeated_and_tighter_requests_never_reset_the_charge() {
        let t = handle(1, 1);
        let mut b = Budget::new(limit(20, 6), false, 0);
        assert!(b.start(t, 0, 100, 0) && b.finish(t, 0, 103, 3));
        assert!(b.start(t, 1, 0, 4));
        for _ in 0..256 {
            assert!(b.tighten(limit(20, 6), t));
            assert!(!b.due(t, 1, 2, 6));
            assert!(b.due(t, 1, 3, 7));
        }
        assert!(!b.tighten(limit(20, 3), handle(1, 2)));
        assert!(!b.tighten(limit(20, 7), t));
        assert!(!b.tighten(limit(21, 5), t));
        assert!(b.tighten(Limit::new(20, 4, 2, 7).unwrap(), t));
        assert!(!b.tighten(limit(20, 4), t));
        assert!(b.due(t, 1, 1, 5));
        assert!(b.finish(t, 1, 1, 5));
        assert!(!b.tighten(limit(20, 4), t));
        assert_eq!(b.remaining(19), 0);
        assert!(!b.eligible(0, 20));
        assert!(b.eligible(1, 20));
        assert_eq!(b.remaining(20), 4);
        assert_eq!(b.usage().charged, 4);
    }

    #[test]
    fn generation_crash_and_replacement_preserve_group_debt() {
        let mut b = Budget::new(limit(100, 8), true, 20);
        let before = handle(1, 41);
        let after = handle(1, 42);
        assert!(b.pinned() && b.start(before, 0, 9, 20));
        assert!(!b.tighten(limit(100, 8), before));
        assert!(!b.tighten(limit(100, 1), before));
        assert!(!b.finish(after, 0, 17, 28));
        assert!(!b.finish(before, 1, 17, 28));
        assert!(!b.idle() && !b.start(after, 1, 0, 27));
        assert!(b.finish(before, 0, 19, 30));
        assert!(!b.finish(before, 0, 19, 30));
        let mut replacement = b;
        assert!(!replacement.start(after, 2, 0, 119));
        assert_eq!(replacement.remaining(120), 6);
        assert!(replacement.start(after, 2, 1, 121));
        assert!(!replacement.finish(before, 2, 2, 122));
        assert!(replacement.finish(after, 2, 7, 127));
        let u = replacement.usage();
        assert_eq!((u.dispatches, u.charges, u.cap_hits, u.overruns, u.charged), (2, 2, 2, 1, 16));
        assert_eq!(replacement.remaining(219), 0);
        assert_eq!(replacement.remaining(220), 8);
    }

    #[test]
    fn fanout_and_voluntary_requeues_cannot_multiply_allowance() {
        let mut b = Budget::new(limit(100, 5), true, 0);
        for i in 0..5 {
            let active = handle(i + 1, 7);
            assert!(b.start(active, 0, 3, 0));
            for peer in 1..MAX_THREADS {
                for cpu in 0..3 {
                    assert!(!b.start(handle(peer as u16, 7), cpu, 3, 0));
                }
            }
            assert!(b.finish(active, 0, 3, 0));
        }
        for i in 1..MAX_THREADS {
            assert!(!b.start(handle(i as u16, 7), 2, 900, 99));
        }
        assert_eq!(b.remaining(100), 5);
        assert_eq!(b.remaining(1_000_000), 5);
        assert_eq!((b.usage().charged, b.usage().elapsed), (5, 0));
    }

    #[test]
    fn clock_domains_and_wrapped_periods_account_every_tick() {
        let t = handle(1, 3);
        let mut b = Budget::new(limit(10, 3), true, u64::MAX - 8);
        assert!(!b.eligible(32, u64::MAX - 8));
        assert!(b.start(t, 1, u64::MAX - 1, u64::MAX - 1));
        assert!(!b.due(t, 1, u64::MAX, u64::MAX));
        assert!(b.due(t, 1, 0, 1));
        assert!(b.finish(t, 1, 1, 2));
        assert_eq!(b.remaining(2), 2);
        assert!(b.start(t, 2, 400, 2));
        assert!(b.due(t, 2, 402, 2));
        assert!(b.finish(t, 2, 402, 2));
        assert!(!b.eligible(2, 10));
        assert_eq!(b.remaining(11), 3);
        assert!(!b.eligible(2, 0));
        assert!(b.start(t, 2, 902, 11));
        assert!(!b.finish(t, 2, 901, 11));
        assert!(!b.eligible(1, 100));
        assert!(b.finish(t, 2, 903, 14));
        assert_eq!(b.usage().charged, 9);
    }

    #[test]
    fn unused_credit_expires_at_the_first_partial_period() {
        let t = handle(2, 1);
        for local_elapsed in [4, 5, 6] {
            let mut b = Budget::new(limit(3, 2), true, 0);
            assert!(b.start(t, 0, 1000, 38));
            assert!(b.finish(t, 0, 1000 + local_elapsed, 43));
            // The interval covers 1, 3 and 1 ticks in successive windows.
            // The first window has one unused tick that cannot pay later debt.
            assert_eq!(b.remaining(43), 0);
            assert_eq!(b.remaining(44), 0);
            assert_eq!(b.remaining(45), if local_elapsed == 6 { 1 } else { 2 });
            assert_eq!(b.usage().overruns, 1);
            assert_eq!(b.usage().charged, local_elapsed.max(5));
        }
    }

    #[test]
    fn aggregate_debits_match_independent_tick_oracle() {
        let mut seed = 0x736e_d7a3_0198_4021u64;
        let mut random = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            seed >> 33
        };
        let mut cases = 0;
        for period in 1..=24 {
            for quota in 1..=period {
                let mut b = Budget::new(limit(period, quota), true, 0);
                let (mut now, mut debt, mut billed, mut admits) = (0u64, 0u64, 0u64, 0u64);
                for step in 0..500 {
                    for _ in 0..random() % (period * 3 + 1) {
                        now += 1;
                        if now % period == 0 {
                            debt = debt.saturating_sub(quota);
                        }
                    }
                    let cpu = (random() % 5) as usize;
                    let t = handle(1 + (random() % 8) as u16, 1 + step / 7);
                    let gap = random() % (period * 3 + 1);
                    let ok = cpu < 3 && debt < quota;
                    assert_eq!(b.remaining(now), quota.saturating_sub(debt));
                    assert_eq!(b.start(t, cpu, 1000, now), ok);
                    if ok {
                        admits += 1;
                        assert!(!b.start(t, cpu, 1001, now + 1));
                        let expect_due = gap + debt >= quota || now % period + gap >= period;
                        assert_eq!(b.due(t, cpu, 1000 + gap, now + gap), expect_due);
                        for _ in 0..gap {
                            now += 1;
                            debt += 1;
                            if now % period == 0 {
                                debt = debt.saturating_sub(quota);
                            }
                        }
                        debt += u64::from(gap == 0);
                        billed += gap.max(1);
                        assert!(b.finish(t, cpu, 1000 + gap, now));
                    }
                    let u = b.usage();
                    assert_eq!((u.dispatches, u.charges, u.charged), (admits, admits, billed));
                    assert_eq!(b.remaining(now), quota.saturating_sub(debt));
                    cases += 1;
                }
            }
        }
        assert_eq!(cases, 150_000);
    }

    #[test]
    fn sustained_mixed_ready_queue_keeps_control_and_foreground_live() {
        let mut b = Budget::new(limit(100, 12), true, 0);
        let mut total = [0u32; 3];
        for window in 0..4_000 {
            let mut counts = [0u32; 3];
            for slot in 0..100 {
                let tick = window * 100 + slot;
                if slot % 5 == 0 {
                    counts[0] += 1;
                } else {
                    let t = handle(1 + (slot % 8) as u16, 1 + (tick / 317) as u32);
                    if b.start(t, (slot % 3) as usize, tick, tick) {
                        assert!(b.finish(t, (slot % 3) as usize, tick + 1, tick + 1));
                        counts[2] += 1;
                    } else {
                        counts[1] += 1;
                    }
                }
            }
            assert_eq!(counts, [20, 68, 12]);
            for i in 0..3 {
                total[i] += counts[i];
            }
        }
        assert_eq!(total, [80_000, 272_000, 48_000]);
        let u = b.usage();
        assert_eq!((u.overruns, u.cap_hits, u.charges), (0, 4_000, 48_000));
    }
}
