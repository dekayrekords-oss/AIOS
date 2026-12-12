//! Where the desktop terminal's lock sits in the published lock hierarchy.
//!
//! The kernel's lock table is `sync_diag::LOCK_CLASSES`, mirrored by
//! `docs/lock-ordering.md` and pinned positionally by
//! `xtask/src/sync_diag_tests.rs`. That table is shared infrastructure: it is
//! owned by the sync/storage lanes, its rank numbers are quoted in prose in
//! two audit documents, and its host test pins the exact entry list. A lane
//! that needs a new class therefore does not edit it mid-flight; it states the
//! class here, and hands the registration over as a reviewed proposal.
//!
//! This file is written with **no `crate::` dependencies** — only `core` — for
//! the same reason `sync_diag.rs` and `sched_model.rs` are: so
//! `xtask/src/vt_lock_tests.rs` can pull it in with
//! `#[path = "../../kernel/src/desktop/vt_policy.rs"] mod vt_policy;` and
//! check the claim below against the *real* `sync_diag` table on the host.
//!
//! # The claim
//!
//! The desktop terminal's cell grid is protected by one named, IRQ-masking
//! lock: instance `vt.grid`, class `vt`, **rank 6 — innermost**. It sits
//! strictly above `console` (rank 5), so:
//!
//! * `console` → `vt` is legal, which is what the print path needs if a line
//!   is ever fanned out to both serial and the desktop terminal.
//! * `vt` → `console` is a violation, which is the same statement as the rule
//!   "nothing logs, prints or allocates while `vt.grid` is held".
//! * `vt` → anything else is a violation, because 6 is above every other rank
//!   in the table. `heap` (rank 4) and `console` (rank 5) are both below it,
//!   which is what keeps "nothing allocates while `vt.grid` is held" true
//!   once the allocator has a rank.
//!
//! # Status: policy, not enforcement — yet
//!
//! `vt` is **not yet in `LOCK_CLASSES`**. Until it is, `sync_diag::rank_of`
//! returns `None` for `vt.grid` and `check_lock_order` skips it by design
//! ("unknown classes are not order-checked; the table is the authority and
//! grows only by review"). The rank above is therefore a documented policy
//! that the lock's own code obeys, not a rule the kernel enforces.
//!
//! `xtask/src/vt_lock_tests.rs` records exactly that state as an executable
//! tripwire: `vt_class_is_innermost_above_every_registered_rank` fails if any
//! class is ever added at rank 6 or above without this file being revisited,
//! and `vt_is_unregistered_so_its_order_is_policy_not_enforcement` fails the
//! moment `vt` *is* registered — which is the signal to invert it, drop this
//! section, and delete the "not yet" from the heading.

// The kernel build reads only `VT_INSTANCE` (the lock's name) and
// `VT_SNAPSHOT_BYTES` (pinned by `terminal.rs`'s const assert). The class, the
// rank and the sentinel are read by `xtask/src/vt_lock_tests.rs`. Allowing
// dead code rather than deleting them keeps the policy in one place that both
// builds see -- and a constant the kernel does not read is exactly what a
// policy file is for.
#![allow(dead_code)]

/// The lock class, as `sync_diag::lock_class` parses it out of the instance
/// name (the part before the first `.`).
pub const VT_CLASS: &str = "vt";

/// The lock's registered instance name. `sync_diag`'s registry is keyed by
/// name, and the order checker derives the class from it.
pub const VT_INSTANCE: &str = "vt.grid";

/// The class rank. Rank 0 is outermost; a legal acquisition path touches
/// strictly increasing ranks, so 6 means "innermost — nothing may be acquired
/// while this is held". `heap` took rank 4 and `console` moved to 5 on
/// 2026-11-28; this stays one above the registered table.
pub const VT_RANK: u8 = 6;

/// A CPU that cannot resolve its own id has to be able to name itself for the
/// lock's owner tracking to work. The console lock does not share one owner
/// id across those CPUs: its token is the `CpuLocal` address in GS, and the
/// wait is bounded. `vt.grid` does not need its own sentinel: it uses
/// `sync_diag`'s owner machinery, which already folds an unresolvable id into
/// `CpuId::MAX`/`NO_CPU` and skips the recursion check for it
/// (`sync_diag.rs`'s `cpu != CpuId::MAX` guards). Named here so the two places
/// that reason about it agree on the number.
pub const VT_CPU_UNRESOLVED: u16 = u16::MAX;

/// The snapshot budget `render` spends on the kernel stack, in bytes.
///
/// 80x25 cells of 4 bytes is 8 000 bytes — an eighth of the 64 KiB kernel
/// stack (`mm::stack::STACK_PAGES` = 16 pages). It is stated as a number here
/// rather than derived from `desktop::terminal`'s constants so the host test
/// can check it without the kernel module graph; `terminal.rs` asserts the two
/// agree, and `xtask/src/vt_lock_tests.rs` checks the product.
pub const VT_SNAPSHOT_BYTES: usize = 8_000;
