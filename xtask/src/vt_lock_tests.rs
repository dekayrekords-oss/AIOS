//! Host tests for the desktop terminal's place in the lock hierarchy
//! (`kernel/src/desktop/vt_policy.rs`).
//!
//! `vt_policy.rs` has no `crate::` dependencies and no allocator, so it
//! compiles into this host crate and these tests check its claim against the
//! **real** `sync_diag` table rather than against a copy of it.
//!
//! What is being checked, and why it is worth a test:
//!
//! The desktop terminal's grid is protected by a named IRQ-masking lock,
//! `vt.grid`, whose rank is declared in `vt_policy.rs` as 6 — innermost. The
//! rank is what makes "nothing logs while the grid is locked" a rule rather
//! than a hope, because rank 6 means acquiring `console` (5) underneath it is
//! an inversion. That number is written in two places a reviewer would have to
//! remember to keep in step: `vt_policy.rs` and `sync_diag::LOCK_CLASSES`.
//! These tests are the memory.
//!
//! The honest caveat, recorded as a test rather than as a sentence: `vt` is
//! **not registered yet**, so today the rank is policy, not enforcement. The
//! tripwire below fails the moment it *is* registered, which is the signal to
//! invert it and delete the caveat.
//!
//! See `docs/WORKBUDDY_TEXT_RENDER_ADAPTER_HANDOFF_20261005.md` for the
//! registration proposal to the table's owner.

#[path = "../../kernel/src/desktop/vt_policy.rs"]
mod vt_policy;

// `sync_diag.rs` is already compiled into this crate by `sync_diag_tests`,
// which declares its include as a *private* module, so the table cannot be
// reached from here by `use`. Duplicating the include is deliberate: it keeps
// this file self-contained (the shape every other per-lane test module in
// `main.rs` has) and avoids editing another lane's test file to widen a
// module's visibility. The cost is a second copy of the module's statics,
// which is harmless because every assertion below is a pure function of
// `LOCK_CLASSES` / `check_lock_order` and reads no global state — nothing here
// calls `test_reset_globals` or acquires a lock.
//
// Consolidating the two includes into one `#[path]` at the crate root would
// remove this allowance, and belongs with whoever next edits
// `xtask/src/main.rs` for a reason of their own.
#[allow(clippy::duplicate_mod)]
#[path = "../../kernel/src/sync_diag.rs"]
mod sync_diag;

use sync_diag::{check_lock_order, lock_class, rank_of, OrderCheck, LOCK_CLASSES, NO_CPU};
use vt_policy::{VT_CLASS, VT_CPU_UNRESOLVED, VT_INSTANCE, VT_RANK, VT_SNAPSHOT_BYTES};

/// The kernel stack is 16 pages (`mm::stack::STACK_PAGES`). The snapshot has
/// to stay a small fraction of it; asserted at compile time because both sides
/// are constants, which is stronger than a test that would be folded away.
const KERNEL_STACK_BYTES: usize = 16 * 4096;
const _: () = assert!(VT_SNAPSHOT_BYTES * 8 <= KERNEL_STACK_BYTES);

/// The class rank the lock must sit above, read from the published table
/// rather than restated — if `console` ever moves, this moves with it.
fn console_rank() -> u8 {
    rank_of("console").expect("`console` is a published lock class")
}

/// The outermost rank in the published table.
fn max_registered_rank() -> u8 {
    LOCK_CLASSES
        .iter()
        .map(|(_, r)| *r)
        .max()
        .expect("LOCK_CLASSES is not empty")
}

#[test]
fn vt_rank_is_innermost_above_every_registered_class() {
    // The whole point of `VT_RANK`: it is above everything the table names, so
    // nothing may be acquired while `vt.grid` is held. If someone adds a
    // class at rank 6 or above, this fires and the new lock has to be
    // reviewed against the terminal's rules.
    assert!(
        VT_RANK > max_registered_rank(),
        "vt_policy::VT_RANK is {VT_RANK} but LOCK_CLASSES already reaches rank {}; \
         vt must stay innermost or its no-logging rule stops holding",
        max_registered_rank()
    );
    // ...and specifically above `console`, which is the one nest the print
    // path needs (a line fanned out to serial and to the desktop terminal).
    assert!(
        VT_RANK > console_rank(),
        "vt_policy::VT_RANK ({VT_RANK}) must exceed the console rank ({}), \
         or `console` -> `vt` would be an inversion",
        console_rank()
    );
}

#[test]
fn vt_instance_name_parses_to_its_declared_class() {
    // `sync_diag::rank_of` derives the class from the part of the name before
    // the first `.`. If the instance name ever loses its prefix, the rank
    // silently stops applying to it and every ordering claim above becomes
    // about a name nobody uses.
    assert_eq!(lock_class(VT_INSTANCE), VT_CLASS);
    assert_eq!(lock_class(VT_INSTANCE), "vt");
}

#[test]
fn vt_registration_tripwire() {
    // TRIPWIRE, not an invariant.
    //
    // `vt` is not in `LOCK_CLASSES`, so `rank_of` returns `None` for it and
    // `check_lock_order` skips it by design -- "unknown classes are not
    // order-checked; the table is the authority and grows only by review".
    // The rank above is therefore obeyed by the terminal's own code and not
    // enforced by the kernel.
    //
    // When the registration lands (proposal: add `("vt", 6)` to
    // `LOCK_CLASSES` and the matching row to `docs/lock-ordering.md`), this
    // assertion starts failing. That is the intent: invert it to
    // `assert_eq!(rank_of(VT_INSTANCE), Some(VT_RANK))`, move the
    // `console -> vt` case from the "mechanism" test into a direct one, and
    // delete the "Status: policy, not enforcement -- yet" section from
    // `vt_policy.rs`.
    assert_eq!(
        rank_of(VT_INSTANCE),
        None,
        "`vt` now has a rank in LOCK_CLASSES -- the registration landed, so \
         flip this tripwire to assert_eq!(rank_of(VT_INSTANCE), Some(VT_RANK)) \
         and update vt_policy.rs's status section"
    );
    // The class is unknown too, which is the same fact stated at the class
    // level (`rank_of` looks up the class, so these cannot disagree).
    assert!(
        !LOCK_CLASSES.iter().any(|(c, _)| *c == VT_CLASS),
        "a `{VT_CLASS}` entry exists in LOCK_CLASSES"
    );
}

#[test]
fn order_check_mechanism_enforces_strict_increase_on_the_real_table() {
    // The negative control for the claim above: prove the mechanism that will
    // enforce `vt`'s rank actually rejects the shapes it must, using locks
    // that *are* registered. Without this, "rank 5 makes it illegal" would be
    // an assertion about a checker nothing had ever shown to fire.
    //
    // Legal: outermost first, strictly increasing.
    assert_eq!(check_lock_order("console", &["sched.runq"]), OrderCheck::Ok);
    assert_eq!(
        check_lock_order("sched.runq", &["ipc.ports"]),
        OrderCheck::Ok
    );
    assert_eq!(
        check_lock_order(
            "console",
            &["ipc.ports", "vmm.pt", "pmm.frames", "sched.runq"]
        ),
        OrderCheck::Ok,
        "a full strictly-increasing nest is legal"
    );

    // Inverted: the console lock is innermost, so acquiring anything while
    // holding it is a violation. This is the exact shape `vt` -> `console`
    // would have.
    match check_lock_order("sched.runq", &["console"]) {
        OrderCheck::Violation(v) => {
            assert_eq!(v.acquiring, "sched.runq");
            assert_eq!(v.acquiring_rank, 3);
            assert_eq!(v.held, "console");
            // `heap.alloc` is rank 4. `console` moved out to 5.
            assert_eq!(v.held_rank, 5);
        }
        OrderCheck::Ok => panic!("acquiring sched.runq while holding console must be a violation"),
    }

    // Equal rank is a violation both ways: no lock here is re-entrant, which
    // is the property the terminal lock's no-recursion rule depends on.
    assert!(matches!(
        check_lock_order("fs.files", &["fs.mmio_windows"]),
        OrderCheck::Violation(_)
    ));
    assert!(matches!(
        check_lock_order("ipc.ports", &["shm.reg"]),
        OrderCheck::Violation(_)
    ));

    // Unclassified names are skipped, which is why the tripwire above is
    // needed at all: an unregistered `vt.grid` is invisible to this checker.
    assert_eq!(
        check_lock_order("not-a-class.x", &["console"]),
        OrderCheck::Ok
    );
}

#[test]
fn unresolved_cpu_sentinel_matches_the_machinery_it_describes() {
    // `vt_policy` states that an unresolvable CPU id folds into the no-owner
    // value and is handled by `sync_diag`'s own guards. That statement is
    // only true while the two numbers agree.
    assert_eq!(VT_CPU_UNRESOLVED, NO_CPU);
    assert_eq!(VT_CPU_UNRESOLVED, u16::MAX);
}

#[test]
fn snapshot_budget_matches_the_grid_and_fits_the_stack() {
    // `terminal.rs` pins `size_of::<Cell>() == 4` and
    // `TERM_COLS * TERM_ROWS * size_of::<Cell>() == VT_SNAPSHOT_BYTES` at
    // compile time. This checks the other end of the same claim from the side
    // that can see the arithmetic.
    assert_eq!(VT_SNAPSHOT_BYTES, 80 * 25 * 4);

    // The stack-fraction half of the claim is the module-level `const _`
    // above; this states the same fact as a number a reader can check, and
    // fails if the snapshot ever grows past an eighth of the stack.
    assert_eq!(
        VT_SNAPSHOT_BYTES * 100 / KERNEL_STACK_BYTES,
        12,
        "the snapshot should be about an eighth of the {KERNEL_STACK_BYTES}-byte kernel stack"
    );
}
