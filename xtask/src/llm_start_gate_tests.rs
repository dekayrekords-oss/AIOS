//! Host tests for the assistant transport's start-attempt policy.
//!
//! `kernel/src/desktop/llm_start_gate.rs` has no `crate::` dependency and no
//! allocator, so this compiles the exact file the kernel runs and tests the
//! decision `ensure_started` makes: try again, up, or given up with queued
//! prompts failed. The spawn itself (`llm_bridge_glue::start`) is kernel-only
//! and is not reachable from here.

#![cfg(test)]

#[path = "../../kernel/src/desktop/llm_start_gate.rs"]
pub mod llm_start_gate;

use llm_start_gate::{MAX_START_ATTEMPTS, StartGate};

/// One start attempt through the gate, exactly as `ensure_started` does it.
fn attempt(gate: &mut StartGate, up: bool) -> bool {
    assert!(gate.begin(), "the gate refused an attempt it had budget for");
    let started = gate.finish(up);
    assert_eq!(started, up, "finish must return the start result unchanged");
    started
}

#[test]
fn the_third_consecutive_failure_gives_up_on_that_attempt() {
    let mut gate = StartGate::new();
    assert!(!gate.is_started());
    assert!(!gate.gave_up());

    assert!(!attempt(&mut gate, false));
    assert!(!gate.gave_up(), "two failures still leave one attempt");
    assert!(!attempt(&mut gate, false));
    assert!(!gate.gave_up());

    assert!(!attempt(&mut gate, false));
    assert!(
        gate.gave_up(),
        "the failed last attempt itself must set the flag: the window checks \
         gave_up() after the same service pass, not a tick later"
    );
    assert!(!gate.is_started());
    assert!(
        !gate.begin(),
        "a given-up gate must refuse every further attempt"
    );
    assert!(gate.gave_up(), "the failure flag is sticky for this window");
}

#[test]
fn a_third_attempt_that_succeeds_still_delivers() {
    let mut gate = StartGate::new();
    assert!(!attempt(&mut gate, false));
    assert!(!attempt(&mut gate, false));
    assert!(
        attempt(&mut gate, true),
        "the last allowed attempt can still bring the transport up"
    );
    assert!(gate.is_started());
    assert!(
        !gate.gave_up(),
        "success must not leave the give-up flag from an earlier failure"
    );
    assert!(
        !gate.begin(),
        "an up transport is idempotent, not another start attempt"
    );
    assert!(gate.is_started());
}

#[test]
fn queued_prompts_can_spend_the_attempts_in_one_service_pass() {
    // The window drains its pending queue with one `submit` per prompt per
    // pass. Three prompts typed before the transport is up therefore reach the
    // gate three times in one tick; the gate counts attempts, not ticks, so the
    // third failure gives up then and there. This is the documented policy.
    let mut gate = StartGate::new();
    let mut spent_in_one_tick: u32 = 0;
    for _ in 0..MAX_START_ATTEMPTS {
        assert!(gate.begin());
        assert!(!gate.finish(false));
        spent_in_one_tick += 1;
    }
    assert_eq!(spent_in_one_tick, MAX_START_ATTEMPTS);
    assert!(gate.gave_up());
}

#[test]
fn a_new_window_tries_again() {
    let mut gate = StartGate::new();
    for _ in 0..MAX_START_ATTEMPTS {
        assert!(gate.begin());
        assert!(!gate.finish(false));
    }
    assert!(gate.gave_up());

    // `llm_bridge_glue::stop` replaces the glue — and with it this gate — with
    // `Glue::new()`, so closing and reopening the assistant has the full budget
    // again rather than staying given up for the life of the kernel.
    gate = StartGate::new();
    assert!(!gate.gave_up());
    assert!(!gate.is_started());
    assert!(attempt(&mut gate, true));
    assert!(gate.is_started());
}
