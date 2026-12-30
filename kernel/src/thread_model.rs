//! Pure, host-testable userspace-thread policy (`docs/plans/USER_THREADS.md`).
//!
//! No `crate::` dependencies and no allocator, so `xtask/src/thread_model_tests.rs`
//! compiles this exact module on the host and tests the slot layout, packed-id
//! packing, spawn-flag validation, control-record layout, and stack-size policy
//! before any syscall exists.
//!
//! The two constants that duplicate kernel definitions carry kernel-side
//! equality asserts so they cannot drift silently:
//! [`USER_STACK_VA_TOP`] vs `mm::stack::USER_STACK_VA_TOP`, and [`PAGE_SIZE`]
//! vs `mm::PAGE_SIZE` (both asserted in `mm/stack.rs`).

/// Page size the slot arithmetic is expressed in. Must equal `mm::PAGE_SIZE`.
pub const PAGE_SIZE: u64 = 4096;

/// Virtual address every process stack ends at. Must equal
/// `mm::stack::USER_STACK_VA_TOP`.
pub const USER_STACK_VA_TOP: u64 = 0x0000_7fff_ff00_0000;

/// One thread slot: 1 MiB of VA per kernel tid, immediately below the process
/// stack. Slot `i` is `[T - (i+1) * SLOT_BYTES, T - i * SLOT_BYTES)`.
pub const SLOT_BYTES: u64 = 1 << 20;

/// Highest kernel tid a user thread can hold. `MAX_THREADS` (32) includes the
/// idle thread at tid 0, so user threads live in `1..=31`.
pub const MAX_USER_TID: u16 = 31;

/// User threads per process, main thread included.
pub const MAX_USER_THREADS_PER_PROCESS: u16 = 8;

/// Spawned thread stacks a process can hold at once (the main thread uses the
/// process stack, so the per-process thread-stack array has this many entries).
pub const MAX_SPAWNED_STACKS: usize = (MAX_USER_THREADS_PER_PROCESS - 1) as usize;

/// Thread-stack size when the first spawn passes `stack_bytes == 0` (64 KiB).
pub const DEFAULT_THREAD_STACK_PAGES: u64 = 16;

/// Largest thread stack: 255 usable pages (plus the guard page), matching the
/// process stack's usable size.
pub const MAX_THREAD_STACK_PAGES: u64 = 255;

/// `SYS_THREAD_SPAWN` flag: the thread is detached (no control record, no join).
pub const FLAG_DETACHED: u64 = 1;

/// Control record size in bytes. 32-byte aligned and never crossing a page when
/// placed at a 32-byte-aligned address inside one page by userlib.
pub const CONTROL_BYTES: usize = 32;

/// Control record alignment.
pub const CONTROL_ALIGN: usize = 32;

/// Control `state` while the thread runs.
pub const CONTROL_STATE_RUNNING: u32 = 0;

/// Control `state` after `SYS_THREAD_EXIT` publishes the exit code.
pub const CONTROL_STATE_EXITED: u32 = 1;

/// Byte offset of `state` (u32) in the control record.
pub const CONTROL_OFF_STATE: usize = 0;
/// Byte offset of `code` (i64) in the control record.
pub const CONTROL_OFF_CODE: usize = 8;
/// Byte offset of `tid` (packed u64) in the control record.
pub const CONTROL_OFF_TID: usize = 16;
/// Byte offset of `stack_top` (u64) in the control record.
pub const CONTROL_OFF_STACK_TOP: usize = 24;

/// Shape-only validity of a control record address (plan section 2.1): 32-byte
/// aligned, inside `[USER_MIN, USER_TOP)`, the whole 32 bytes in range and in
/// one page. Ownership/writability are kernel-side page-table checks (step 5's
/// syscall arm); this is the part host tests can pin (plan test 3).
pub fn control_va_shape_valid(va: u64) -> bool {
    va % CONTROL_ALIGN as u64 == 0
        && (USER_MIN..USER_TOP).contains(&va)
        && va.checked_add(CONTROL_BYTES as u64).is_some_and(|end| end <= USER_TOP)
        && (va & (PAGE_SIZE - 1)) + CONTROL_BYTES as u64 <= PAGE_SIZE
}

/// Top of thread slot `tid` (one past its last usable byte): `T - tid * 1 MiB`.
pub fn slot_top(tid: u16) -> u64 {
    USER_STACK_VA_TOP - tid as u64 * SLOT_BYTES
}

/// The thread-stack window `[T - 32 MiB, T)` the slots tile exactly.
pub fn stack_window() -> (u64, u64) {
    (USER_STACK_VA_TOP - 32 * SLOT_BYTES, USER_STACK_VA_TOP)
}

/// True when `[vaddr, vaddr + pages * PAGE_SIZE)` intersects the reserved
/// thread-stack window. Saturating arithmetic makes an overflowing range fail
/// closed; a zero-page range is empty and never overlaps.
pub fn overlaps_stack_window(vaddr: u64, pages: u64) -> bool {
    if pages == 0 {
        return false;
    }
    let (lo, hi) = stack_window();
    let end = vaddr.saturating_add(pages.saturating_mul(PAGE_SIZE));
    vaddr < hi && lo < end
}

/// Full VA slot for `tid`: `[slot_top(tid) - 1 MiB, slot_top(tid))`.
pub fn slot_range(tid: u16) -> (u64, u64) {
    let top = slot_top(tid);
    (top - SLOT_BYTES, top)
}

/// Usable stack range for a thread of `pages` pages in slot `tid`:
/// `[top - pages * PAGE_SIZE, top)`.
pub fn usable_range(tid: u16, pages: u64) -> (u64, u64) {
    let top = slot_top(tid);
    (top - pages * PAGE_SIZE, top)
}

/// The single unmapped guard page directly below the usable range.
pub fn guard_range(tid: u16, pages: u64) -> (u64, u64) {
    let lo = usable_range(tid, pages).0;
    (lo - PAGE_SIZE, lo)
}

/// Packed thread id: tid in the low bits, generation in the high 32, so a
/// stale id cannot name a recycled slot. Mirrors `proc::thread_id_pack`.
pub fn pack_id(tid: u16, generation: u32) -> u64 {
    tid as u64 | ((generation as u64) << 32)
}

/// Tid half of a packed id.
pub fn unpack_tid(packed: u64) -> u16 {
    (packed & 0xffff_ffff) as u16
}

/// Generation half of a packed id.
pub fn unpack_generation(packed: u64) -> u32 {
    (packed >> 32) as u32
}

/// True when `flags` carries no bit outside `DETACHED`. There is deliberately
/// no class or RT bit: userspace can never ask for one (plan sections 2.1, 7).
pub fn flags_valid(flags: u64) -> bool {
    flags & !FLAG_DETACHED == 0
}

/// Why a requested thread-stack size was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StackSizeError {
    /// Nonzero request rounds above [`MAX_THREAD_STACK_PAGES`].
    TooLarge,
    /// Nonzero request rounds to a size other than the process's chosen size.
    Mismatch,
}

/// Resolve a spawn's `stack_bytes` to a usable page count (plan section 3.3).
///
/// `0` means "the process size", or [`DEFAULT_THREAD_STACK_PAGES`] when the
/// process has not chosen one yet. A nonzero request rounds up to whole pages;
/// it must land in `1..=255`, and once the process has chosen a size it must
/// round to exactly that size, so every free-list entry has one size and one VA.
pub fn resolve_stack_pages(
    request_bytes: u64,
    process_pages: Option<u64>,
) -> Result<u64, StackSizeError> {
    if request_bytes == 0 {
        return Ok(process_pages.unwrap_or(DEFAULT_THREAD_STACK_PAGES));
    }
    let pages = request_bytes.div_ceil(PAGE_SIZE);
    if pages > MAX_THREAD_STACK_PAGES {
        return Err(StackSizeError::TooLarge);
    }
    if let Some(chosen) = process_pages {
        if pages != chosen {
            return Err(StackSizeError::Mismatch);
        }
    }
    Ok(pages)
}

/// First free spawned-stack entry in a process's `[ThreadStack; 7]` array, or
/// `None` when every entry is in use (the 8th spawned thread is refused).
pub fn first_free_stack(in_use: &[bool; MAX_SPAWNED_STACKS]) -> Option<usize> {
    in_use.iter().position(|&u| !u)
}

/// How many spawned-stack entries are in use. Never exceeds
/// [`MAX_SPAWNED_STACKS`]: every spawn either reuses a free entry or takes the
/// first never-allocated one, and is refused when all seven are in use.
pub fn stacks_in_use(in_use: &[bool; MAX_SPAWNED_STACKS]) -> usize {
    in_use.iter().filter(|&&u| u).count()
}

/// Lowest address the kernel accepts from userspace (`mm::audit::USER_MIN`).
/// Mirrored here for the TLS predicate; `mm::audit` asserts equality.
pub const USER_MIN: u64 = 0x1_0000;

/// Upper bound of the canonical user address space (`mm::audit::USER_TOP`).
/// Mirrored here for the TLS predicate; `mm::audit` asserts equality.
pub const USER_TOP: u64 = 0x0000_7fff_ffff_ffff;

/// True when `base` may be installed as a thread's FS base (`SYS_SET_TLS` /
/// spawn `fs_base`): 0 (no TLS) or a canonical user address in
/// `[USER_MIN, USER_TOP)`. The kernel never interprets TLS contents; this
/// only keeps the base out of the low null-derived region and the kernel
/// half. 16-byte alignment is userspace convention, not enforced (plan
/// section 5).
pub fn tls_base_valid(base: u64) -> bool {
    base == 0 || (USER_MIN..USER_TOP).contains(&base)
}

/// True when a spawned child may run in the RT class. Never: userspace spawn
/// has no class bit, and an Rt parent's child is demoted to Normal so the
/// isolated core stays the control loop's alone (plan section 7). Kept as a
/// function (not a bare `false` at call sites) so the rule has one tested
/// home; `parent_is_rt` is accepted so the demotion is explicit.
pub fn child_is_rt(_parent_is_rt: bool) -> bool {
    false
}

/// Child affinity: the parent's mask with every isolated RT CPU removed; if
/// that empties the mask, every non-isolated CPU. Never widens the parent's
/// mask (plan section 7). CPU 0 is never isolated, so the fallback is
/// non-empty on any bootable config.
pub fn child_affinity(parent_affinity: u32, isolated: u32) -> u32 {
    let narrowed = parent_affinity & !isolated;
    if narrowed == 0 {
        u32::MAX & !isolated
    } else {
        narrowed
    }
}

/// `live_threads` after one thread death: exactly one decrement, saturating
/// at 0 so a double-death bug floors at zero instead of wrapping to 65535
/// (plan test 7).
pub fn live_after_death(live_before: u16) -> u16 {
    live_before.saturating_sub(1)
}

/// True when the dying thread was the process's last live thread: the only
/// case where a normal thread exit zombifies the process (plan section 2.3).
pub fn was_last_thread(live_before: u16) -> bool {
    live_before == 1
}

/// How a `SYS_WAIT` park ended, by the userlib-visible return value
/// (`waitq` results): woken by `SYS_WAKE`/`wake_phys`, word differed,
/// absolute deadline expired, cancelled (group death), or error (`u64::MAX`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitOutcome {
    Woken,
    Differed,
    TimedOut,
    Cancelled,
    Err,
}

/// Decode a raw `SYS_WAIT` return value into a [`WaitOutcome`].
pub fn wait_outcome_from_raw(raw: u64) -> WaitOutcome {
    match raw {
        0 => WaitOutcome::Woken,
        1 => WaitOutcome::Differed,
        2 => WaitOutcome::TimedOut,
        3 => WaitOutcome::Cancelled,
        _ => WaitOutcome::Err,
    }
}

/// What the userspace join loop does next (plan section 4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoinStep {
    /// `state == EXITED`: return the published code.
    Exited(i64),
    /// Keep waiting: re-read the word and park again if still RUNNING.
    WaitMore,
    /// Deadline expired with the thread still running (after one re-check of
    /// `state`, which is a fresh `join_step` call).
    TimedOut,
    /// `SYS_WAIT` errored (bad address): fail the join, never spin on it.
    Error,
}

/// One join-loop decision. `state`/`code` are the control record's current
/// contents; `outcome` is how the last park ended. The state check comes
/// first on every call, which is what makes exit-before-wait and the
/// deadline/exit race both terminate correctly: a wakeup is never required
/// for progress once the word says EXITED.
pub fn join_step(state: u32, code: i64, outcome: WaitOutcome) -> JoinStep {
    if state == CONTROL_STATE_EXITED {
        return JoinStep::Exited(code);
    }
    match outcome {
        WaitOutcome::TimedOut => JoinStep::TimedOut,
        WaitOutcome::Err => JoinStep::Error,
        WaitOutcome::Woken | WaitOutcome::Differed | WaitOutcome::Cancelled => JoinStep::WaitMore,
    }
}
