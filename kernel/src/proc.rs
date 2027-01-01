//! Process model (Phase 2, ABI v1 "direct-call") + the phase-1 scheduler.
//!
//! # Process model
//!
//! - a fixed PCB table (`MAX_PROCS`) with per-image frame ownership,
//! - capability bits checked by the syscall dispatch,
//! - `spawn`/`wait`/`ps`/`kill` facing the shell.
//!
//! User images are loaded at their ELF virtual addresses into their own
//! address space; all physical frames a process owns — segments plus stack —
//! are released on `wait` (reap).
//!
//! # Scheduler (Agent 1, §2 phase 1)
//!
//! A thread control block table ([`Thread`], one thread per process in this
//! phase), a deterministic FIFO runqueue, one idle thread, fixed time-slice
//! accounting driven by the LAPIC timer ticks, and sleep/wake queues.
//!
//! **Scheduling is preemptive.** `apic_irq_dispatch` calls [`irq_preempt`] on
//! every timer delivery — after the EOI, which is what makes it safe — so a
//! thread that never yields, blocks, sleeps or exits still loses the CPU when
//! its slice is up. The voluntary points (`SYS_YIELD`, `SYS_SLEEP`, IPC
//! receive, exit) are unchanged and still switch through the same code. The
//! preemption path, its guards and the one case it has to defer are specified
//! in `docs/interrupt-context-contract.md` §7.
//!
//! ## Where the switch happens
//!
//! The scheduler loop lives on the BSP kernel stack and is the kernel's single
//! thread of control. Entering a thread is `arch::jump_user` (fresh) or
//! `arch::x86_64::resume_user` (resumed); both save the loop's nonvolatile
//! state into [`Sched::ctx`]. Leaving a thread — for a yield, a block, a
//! sleep, an exit or a fault — is `arch::resume_kernel(&SCHED.ctx, ..)`, which
//! returns to the instruction after the entry's `iretq`, i.e. back into
//! [`run_thread`]. No thread therefore owns a kernel stack, and a switch never
//! has to migrate a kernel stack pointer.
//!
//! ## What a switch copies
//!
//! The complete user state of a thread is its [`ThreadFrame`]: 15 GPRs in
//! `SyscallFrame` order followed by the five-qword IRET frame
//! (`rip`, `cs`, `rflags`, `user_rsp`, `ss`). It is 160 bytes — the IRQ
//! path's `IrqTrapFrame` carries the same registers plus a vector slot in 168
//! (see `arch::x86_64::IrqTrapFrame`, which cross-asserts both sizes) — so the
//! §3 preemption path can fill the same struct from an interrupt frame instead
//! of a syscall frame without changing the switcher.
//!
//! On top of the frame a switch needs CR3 (never in any frame) and the
//! [`KernelCtx`](crate::arch::KernelCtx) of the scheduler loop. Everything else — GS base,
//! `CpuLocal::in_syscall`, `CpuLocal::user_rsp` — is per-CPU state and is
//! re-established by the entry/exit paths, not copied.
//!
//! ## Address spaces
//!
//! The scheduler loop runs on the kernel PML4; [`run_thread`] loads the
//! incoming thread's PML4 as part of the entry sequence and
//! [`finish_thread`] puts the kernel PML4 back, so no thread ever runs on
//! another's page tables and no kernel code runs on a process's tables by
//! accident.
//!
//! ## How an involuntary switch works
//!
//! Involuntary preemption changes only *where* a switch starts, not what a
//! thread's state is. [`irq_preempt`] is the whole of it, and it reuses the
//! voluntary path end to end:
//!
//! | step | interface |
//! |------|-----------|
//! | decide whether to preempt | `sched_model::preemption_decision` |
//! | translate the IRQ frame | `arch::x86_64::IrqTrapFrame::to_thread_frame` |
//! | save the outgoing thread | the frame is stored directly; `save_syscall_frame` stays the syscall path's |
//! | pick and enter the next | [`run_thread`], through the normal scheduler loop |
//! | leave the interrupt | `arch::resume_kernel(&Sched::ctx, ..)` |
//!
//! The last row is the interesting one, and it is the opposite of what the
//! pre-§3 design assumed. A switch out of interrupt context does **not**
//! `iretq` out of the IRQ frame into the next thread: it resumes the
//! *scheduler loop*. That looks like a detour and is what makes the path safe:
//!
//! * `Sched::ctx` is only ever written by the loop's own entry calls, so it is
//!   live and correct whenever a thread is running — including when an IRQ is
//!   taken, because the IRQ runs on IST1 and never touches it.
//! * The next thread is then entered by [`run_thread`], which already knows a
//!   thread that has never run (`arch::jump_user`) from one being resumed
//!   (`arch::x86_64::resume_user`). A direct IRQ-to-thread switch would have to
//!   duplicate that decision in assembly, on the interrupt stack.
//! * Billing and re-queueing happen in [`finish_thread`] — the same code a
//!   yield goes through — so a preemption is accounted exactly like a yield
//!   and the only difference is which frame was saved.
//!
//! The interrupt stack is abandoned rather than returned through, which is
//! sound because the EOI has already been written and nothing below IST1
//! belongs to the delivery.
//!
//! Two preconditions the path honours, both recorded in
//! `docs/interrupt-context-contract.md` §7:
//!
//! * **The EOI stays in `apic_irq_dispatch`, before any scheduler call.** One
//!   EOI per delivered non-spurious IRQ; the `irq_eoi_balance` test
//!   (`eoi == delivered - spurious`, `unhandled == 0`) is the guard.
//! * **Do not preempt inside the syscall window.** While
//!   `CpuLocal::in_syscall` is non-zero the resume state is the *syscall*
//!   frame on `CpuLocal::syscall_rstack`, not the IRQ frame on IST1, and the
//!   two live on different stacks. The IRQ therefore only *records* the
//!   request (`CpuLocal::defer_preemption`) and the syscall dispatcher settles
//!   it in [`preempt_at_syscall_exit`], at the one point where the frame it
//!   holds is the frame that would be resumed.

#[path = "reap_storage.rs"]
mod reap_storage;

use crate::arch;
use crate::elf;
use crate::embedded;
use crate::lock_src::KernelLock;
use crate::mm;
use crate::mm::address_space::AddressSpace;
use crate::mm::shm_model;
pub use crate::mm::shm_model::{ResourceQuotas, ResourceUsage};
use crate::mm::shootdown_rt;
use crate::percpu;
use crate::sched_model;
pub use crate::sched_model::SchedClass;
use crate::sync_diag::{
    nonreturning_exit_policy, rank_of, LockSource, NonreturningExitPolicy, MAX_TRACKED_LOCKS,
};
use crate::syscall;
#[path = "spawn_refs.rs"]
mod spawn_refs;
#[path = "spawn_args.rs"]
mod spawn_args;

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

// ── Process table ──────────────────────────────────────────────────────────

/// Maximum processes in the fixed PCB table (slot 0 is the kernel).
pub const MAX_PROCS: usize = 32;
const ARGV_ENTER: u64 = 4096; // capacity for argv strings at stack top
const RSP_MARGIN: u64 = 8192; // stack headroom between rsp and argv block

/// Gate 5C argv-corruption probe: when set, `build_argv` dumps every string it
/// writes plus a checksum, and the first-dispatch path dumps the argc/argv it
/// hands to Ring 3. This attributes a degraded argv to build time (kernel
/// wrote wrong bytes) vs. dispatch time (slot fields stale between spawn and
/// an AP's first dispatch). Enabled only around the failing test.
static ARGV_DEBUG: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Toggle the argv build/dispatch probe. See [`ARGV_DEBUG`].
pub fn set_argv_debug(on: bool) {
    ARGV_DEBUG.store(on, core::sync::atomic::Ordering::Relaxed);
}

const S_EMPTY: u8 = 0;
const S_RUNNING: u8 = 1;
const S_ZOMBIE: u8 = 2;
const S_KILLED: u8 = 3;

/// A process with no spawned-thread stack.
const NO_THREAD_STACKS: rules::ThreadStacks = [None; 7];

pub struct Proc {
    present: bool,
    cpu_budget: Option<sched_model::cpu_budget::Budget>,
    pid: u16,
    /// Bumped every time this slot is handed to a new process, so a stale pid
    /// cannot name its successor — the same defence the thread table's
    /// `generation` gives threads. Never reset, so it is monotonic per slot
    /// for the lifetime of the boot.
    generation: u32,
    pub(crate) name: [u8; 16],
    state: u8,
    caps: u64,
    exit_code: i64,
    entry: u64,
    regions: Vec<(u64, u64, u64)>,
    /// Prebuilt before publication, returned to this slot after a refused reap.
    reap_runs: Vec<shootdown_rt::ReclaimRun>,
    /// First *usable* stack page. The guard page below it is deliberately not
    /// part of this range, so the ownership check never accepts a pointer
    /// into it.
    stack_base: u64,
    stack_pages: u64,
    /// The whole stack frame run, guard page included: what must be freed on
    /// reap. Kept apart from `stack_base`/`stack_pages` because the two answer
    /// different questions — what the process may touch, and what it owns.
    stack_run_base: u64,
    stack_run_pages: u64,
    /// This process's (single, in this phase) thread, 0 when none.
    thread: u16,
    /// Threads of this process that have not terminated or faulted: 1 at
    /// spawn; from Stage E4c2 every exit and kill path counts a thread out
    /// exactly once, and the reap resets it.
    live_threads: u16,
    /// Stacks of spawned threads, index `slot_tid - 2` (`thread_proc`). Empty
    /// until a spawn installs a record (Stage E5b); `owns_range` and
    /// `resource_counts` already read it.
    thread_stacks: rules::ThreadStacks,
    address_space: Option<AddressSpace>,
    /// Counted borrowers of this address space. A borrow keeps the raw PML4
    /// alive while a caller walks or mutates it outside `sched.runq`.
    aspace_pins: usize,
    /// Set by reap before private-page reclamation. New SHM authorization must
    /// refuse once the space is sealed; existing pins are drained first.
    aspace_sealed: bool,
    /// Claims teardown exactly once. Without this, two CPUs can both pass the
    /// dead-process checks and free the same address-space frames.
    reaping: bool,
    /// A reaped slot kept **reserved** because regions this process created are
    /// still pinned by other processes (`M2-1` MUST 2). The pid, generation and
    /// page charge stay occupied until the last such region retires, which is
    /// what stops a create → grant → exit → reap loop from handing out a fresh
    /// budget for already-pinned memory.
    ///
    /// The slot is *not* `present`: every existing liveness check (`terminate`,
    /// `join`, `kill`, `pml4_of`, handle lookups, `ps`) already treats a
    /// non-present slot as dead, so the process is genuinely gone while its
    /// charge still holds a slot. `alloc_pid` refuses it through `thread ==
    /// PID_RESERVED` (the same reservation spawn uses); only
    /// `release_shm_charge` clears that reservation.
    retained: bool,
    handles: crate::ipc::HandleTable,
    /// IPC ports this process has created through `SYS_IPC_CREATE`.
    ///
    /// Ports are a kernel object a process can ask for by name and nothing else:
    /// each one costs ~736 bytes of the 1 MiB kernel heap (a 16-slot `Vec` of
    /// 40-byte messages plus the registry slot), and nothing ever reclaims one,
    /// not even when its creator exits. Without a bound on this counter the only
    /// limit on heap consumption is how many times a process can loop, which
    /// turns an unprivileged `ipc_create_port()` call into a kernel-wide
    /// denial of service. See `port_quota_allows`.
    ///
    /// Per slot, and reset by `alloc_pid` with every other field, so a recycled
    /// pid inherits no stale allowance.
    ports: u16,
    /// Per-process resource ceilings (`M2-1`), configurable at spawn.
    quotas: ResourceQuotas,
    /// Live ordinary and pinned SHM pages; both follow the frames through
    /// grants and reap. Only `release_shm_charge` credits returned frames.
    shm_frames: shm_model::ShmFrameUsage,
    /// Live SHM regions created by this process (decremented on close/reap).
    shm_regions_created: u16,
    /// Live open files held by this process (decremented on close/reap).
    open_files: u16,
}

/// Default per-process resource quotas for a scheduling class (`M2-1`).
pub const fn default_quotas_for_class(class: SchedClass) -> ResourceQuotas {
    match class {
        SchedClass::BestEffort => ResourceQuotas::best_effort_default(),
        SchedClass::Normal => ResourceQuotas::normal_default(),
        SchedClass::Rt => ResourceQuotas::rt_default(),
    }
}

#[inline]
fn clamp_quotas(quotas: ResourceQuotas) -> ResourceQuotas {
    ResourceQuotas {
        max_handles: quotas.max_handles.min(crate::ipc::MAX_HANDLES as u16),
        max_shm_pages: quotas.max_shm_pages.min(shm_model::MAX_SHM_PAGES),
        max_shm_regions: quotas
            .max_shm_regions
            .min(crate::mm::shared_channel::MAX_SHARED_REGIONS as u16),
        max_open_files: quotas
            .max_open_files
            .min(crate::fileio::MAX_OPEN_FILES as u16),
        max_pinned_pages: quotas.max_pinned_pages.min(shm_model::MAX_PINNED_PAGES),
        max_dmem_bytes: quotas.max_dmem_bytes,
    }
}

#[inline]
fn proc_usage(p: &Proc) -> ResourceUsage {
    ResourceUsage {
        handles: p.handles.count() as u16,
        shm_pages: p.shm_frames.pages,
        shm_regions: p.shm_regions_created,
        open_files: p.open_files,
        pinned_pages: p.shm_frames.pinned_pages,
        // Device memory is charged by the future device allocator, not SHM.
        dmem_bytes: 0,
    }
}

struct ProcTable {
    cells: core::cell::UnsafeCell<core::mem::MaybeUninit<[Proc; MAX_PROCS]>>,
}

// SAFETY: `table` / `threads` hand out `&mut` only for the lifetime of a
// `sched.runq` guard, so two CPUs cannot both hold a live alias. `pml4_of`
// does not take that lock: it loads `PML4_PHYS`, published under the guard
// in the same critical section that installs or retires the address space.
// Audit rows 4-5; ledger §24.1.
unsafe impl Sync for ProcTable {}

static TABLE: ProcTable = ProcTable::new();

impl ProcTable {
    const fn new() -> Self {
        ProcTable {
            cells: core::cell::UnsafeCell::new(core::mem::MaybeUninit::uninit()),
        }
    }
}

// ── Threads ────────────────────────────────────────────────────────────────

/// Maximum threads. Slot 0 is the idle thread (see [`IDLE_TID`]); slots
/// 1..MAX_THREADS-1 hold user threads, one per process in this phase.
pub const MAX_THREADS: usize = 32;

/// The idle thread. It has no user context: the scheduler loop executes it in
/// place on the kernel stack, because it never blocks on anything and never
/// needs to be switched away from.
pub const IDLE_TID: u16 = 0;

/// Thread states. Named after the phase-1 model, not after the frozen
/// `contract::ThreadState` (which has no Sleeping/Faulted and is owned by the
/// supervisor — see the note in `docs/interrupt-context-contract.md`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum ThreadState {
    /// On the runqueue, waiting for the CPU.
    Runnable = 0,
    /// Currently resident on this CPU.
    Running = 1,
    /// Parked on a wait object (an IPC port); not on the runqueue.
    Blocked = 2,
    /// Parked until its tick deadline expires; not on the runqueue.
    Sleeping = 3,
    /// Exited or killed; awaiting reap.
    Terminated = 4,
    /// Terminated by a fault or a kill with a negative code.
    Faulted = 5,
}

impl ThreadState {
    pub fn name(self) -> &'static str {
        match self {
            ThreadState::Runnable => "runnable",
            ThreadState::Running => "running",
            ThreadState::Blocked => "blocked",
            ThreadState::Sleeping => "sleeping",
            ThreadState::Terminated => "terminated",
            ThreadState::Faulted => "faulted",
        }
    }

    /// True when the thread will never run again (it awaits a reap).
    pub fn is_dead(self) -> bool {
        matches!(self, ThreadState::Terminated | ThreadState::Faulted)
    }
}

/// One thread's complete user-visible register state.
///
/// The first 15 qwords are the general registers in `SyscallFrame` order, which
/// is also the order `resume_user` pops them in (`rax` first, `r15` last). The
/// last five are the IRET frame `resume_user` returns through. Total: 160
/// bytes.
///
/// The IRQ path's `IrqTrapFrame` carries the same information in 168 bytes:
/// the same 15 GPRs (in `SavedRegs` order, not `SyscallFrame` order — each
/// entry path saves in the order it naturally produces), the same five-qword
/// IRET tail, plus a vector slot the IRQ stub pushes. The two are converted
/// field-by-field by `IrqTrapFrame::to_thread_frame`, which is what §3's
/// involuntary preemption will use; see
/// `docs/interrupt-context-contract.md`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ThreadFrame {
    pub rax: u64,
    pub rcx: u64,
    pub r11: u64,
    pub rdi: u64,
    pub rsi: u64,
    pub rdx: u64,
    pub r10: u64,
    pub r8: u64,
    pub r9: u64,
    pub rbx: u64,
    pub rbp: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    // ── the five-qword IRET frame (offsets 120..168) ──
    pub rip: u64,
    pub cs: u64,
    pub rflags: u64,
    pub user_rsp: u64,
    pub user_ss: u64,
}

impl ThreadFrame {
    /// An all-zero frame (used for a never-run thread).
    pub const fn empty() -> Self {
        ThreadFrame {
            rax: 0,
            rcx: 0,
            r11: 0,
            rdi: 0,
            rsi: 0,
            rdx: 0,
            r10: 0,
            r8: 0,
            r9: 0,
            rbx: 0,
            rbp: 0,
            r12: 0,
            r13: 0,
            r14: 0,
            r15: 0,
            rip: 0,
            cs: 0,
            rflags: 0,
            user_rsp: 0,
            user_ss: 0,
        }
    }
}

const _: () = {
    assert!(
        core::mem::size_of::<ThreadFrame>() == 160,
        "ThreadFrame is 160 bytes"
    );
    assert!(core::mem::align_of::<ThreadFrame>() == 8);
    // Pop order, mirrored by `resume_user`.
    assert!(core::mem::offset_of!(ThreadFrame, rax) == 0);
    assert!(core::mem::offset_of!(ThreadFrame, rcx) == 8);
    assert!(core::mem::offset_of!(ThreadFrame, r11) == 16);
    assert!(core::mem::offset_of!(ThreadFrame, rdi) == 24);
    assert!(core::mem::offset_of!(ThreadFrame, rsi) == 32);
    assert!(core::mem::offset_of!(ThreadFrame, rdx) == 40);
    assert!(core::mem::offset_of!(ThreadFrame, r10) == 48);
    assert!(core::mem::offset_of!(ThreadFrame, r8) == 56);
    assert!(core::mem::offset_of!(ThreadFrame, r9) == 64);
    assert!(core::mem::offset_of!(ThreadFrame, rbx) == 72);
    assert!(core::mem::offset_of!(ThreadFrame, rbp) == 80);
    assert!(core::mem::offset_of!(ThreadFrame, r12) == 88);
    assert!(core::mem::offset_of!(ThreadFrame, r13) == 96);
    assert!(core::mem::offset_of!(ThreadFrame, r14) == 104);
    assert!(core::mem::offset_of!(ThreadFrame, r15) == 112);
    // The IRET half, in the order the CPU pops it.
    assert!(core::mem::offset_of!(ThreadFrame, rip) == 120);
    assert!(core::mem::offset_of!(ThreadFrame, cs) == 128);
    assert!(core::mem::offset_of!(ThreadFrame, rflags) == 136);
    assert!(core::mem::offset_of!(ThreadFrame, user_rsp) == 144);
    assert!(core::mem::offset_of!(ThreadFrame, user_ss) == 152);
};

// Stage E4a: `thread_proc` (pure, host-tested) mirrors the process states and
// builds a spawned thread's first frame. The build fails here if a mirror or
// the frame layout drifts from this file, `gdt` or the user-entry RFLAGS.
use crate::thread_proc as rules;

const _: () = {
    assert!(rules::S_EMPTY == S_EMPTY);
    assert!(rules::S_RUNNING == S_RUNNING);
    assert!(rules::S_ZOMBIE == S_ZOMBIE);
    assert!(rules::S_KILLED == S_KILLED);
    assert!(core::mem::size_of::<rules::InitialFrame>() == core::mem::size_of::<ThreadFrame>());
    assert!(core::mem::align_of::<rules::InitialFrame>() == core::mem::align_of::<ThreadFrame>());
    assert!(core::mem::offset_of!(rules::InitialFrame, rax) == core::mem::offset_of!(ThreadFrame, rax));
    assert!(core::mem::offset_of!(rules::InitialFrame, rcx) == core::mem::offset_of!(ThreadFrame, rcx));
    assert!(core::mem::offset_of!(rules::InitialFrame, r11) == core::mem::offset_of!(ThreadFrame, r11));
    assert!(core::mem::offset_of!(rules::InitialFrame, rdi) == core::mem::offset_of!(ThreadFrame, rdi));
    assert!(core::mem::offset_of!(rules::InitialFrame, rsi) == core::mem::offset_of!(ThreadFrame, rsi));
    assert!(core::mem::offset_of!(rules::InitialFrame, rdx) == core::mem::offset_of!(ThreadFrame, rdx));
    assert!(core::mem::offset_of!(rules::InitialFrame, r10) == core::mem::offset_of!(ThreadFrame, r10));
    assert!(core::mem::offset_of!(rules::InitialFrame, r8) == core::mem::offset_of!(ThreadFrame, r8));
    assert!(core::mem::offset_of!(rules::InitialFrame, r9) == core::mem::offset_of!(ThreadFrame, r9));
    assert!(core::mem::offset_of!(rules::InitialFrame, rbx) == core::mem::offset_of!(ThreadFrame, rbx));
    assert!(core::mem::offset_of!(rules::InitialFrame, rbp) == core::mem::offset_of!(ThreadFrame, rbp));
    assert!(core::mem::offset_of!(rules::InitialFrame, r12) == core::mem::offset_of!(ThreadFrame, r12));
    assert!(core::mem::offset_of!(rules::InitialFrame, r13) == core::mem::offset_of!(ThreadFrame, r13));
    assert!(core::mem::offset_of!(rules::InitialFrame, r14) == core::mem::offset_of!(ThreadFrame, r14));
    assert!(core::mem::offset_of!(rules::InitialFrame, r15) == core::mem::offset_of!(ThreadFrame, r15));
    assert!(core::mem::offset_of!(rules::InitialFrame, rip) == core::mem::offset_of!(ThreadFrame, rip));
    assert!(core::mem::offset_of!(rules::InitialFrame, cs) == core::mem::offset_of!(ThreadFrame, cs));
    assert!(core::mem::offset_of!(rules::InitialFrame, rflags) == core::mem::offset_of!(ThreadFrame, rflags));
    assert!(core::mem::offset_of!(rules::InitialFrame, user_rsp) == core::mem::offset_of!(ThreadFrame, user_rsp));
    assert!(core::mem::offset_of!(rules::InitialFrame, user_ss) == core::mem::offset_of!(ThreadFrame, user_ss));
    assert!(rules::USER_CS == arch::x86_64::gdt::USER_CS as u64);
    assert!(rules::USER_DS == arch::x86_64::gdt::USER_DS as u64);
    assert!(rules::USER_RFLAGS == 0x202);
    // Stage E4b: the fresh-thread RFLAGS survive both sanitize masks (the
    // syscall-return mask here and the scheduler's), so neither the resume
    // path nor a later save can change them.
    assert!((rules::USER_RFLAGS & RFLAGS_SANITIZE_MASK) == rules::USER_RFLAGS);
    assert!((rules::USER_RFLAGS & sched_model::RFLAGS_SANITIZE_MASK) == rules::USER_RFLAGS);
};

impl ThreadFrame {
    /// The saved frame of a never-run spawned thread, from the frame
    /// `thread_proc::initial_thread_frame` checked (same layout, asserted
    /// above). Stage E5b: `spawn_user_thread_locked` builds a child's first
    /// frame with it.
    pub(crate) const fn from_initial(f: rules::InitialFrame) -> Self {
        ThreadFrame {
            rax: f.rax,
            rcx: f.rcx,
            r11: f.r11,
            rdi: f.rdi,
            rsi: f.rsi,
            rdx: f.rdx,
            r10: f.r10,
            r8: f.r8,
            r9: f.r9,
            rbx: f.rbx,
            rbp: f.rbp,
            r12: f.r12,
            r13: f.r13,
            r14: f.r14,
            r15: f.r15,
            rip: f.rip,
            cs: f.cs,
            rflags: f.rflags,
            user_rsp: f.user_rsp,
            user_ss: f.user_ss,
        }
    }
}

/// Thread control block.
struct Thread {
    present: bool,
    tid: u16,
    /// Owning process (0 for the idle thread).
    pid: u16,
    /// Bumped every time the slot is recycled, so a stale tid cannot name a
    /// new thread (the same defence `contract::ThreadId` gives processes).
    generation: u32,
    name: [u8; 16],

    state: ThreadState,
    exit_code: i64,

    /// Saved user register state, valid when `has_ctx`.
    frame: ThreadFrame,
    /// Saved 64-byte-aligned FPU/SSE/AVX state, valid across switches.
    fpu: crate::fpu_model::FpuSaveArea,
    /// FS base (SET_TLS, syscall 46): 0 or a canonical user address. Loaded
    /// into `IA32_FS_BASE` by [`run_thread`] at every switch-in.
    fs_base: u64,
    /// False for a never-run thread: [`run_thread`] enters it through
    /// `arch::jump_user` with `entry`/`user_rsp`/`argc`/`argv` instead.
    has_ctx: bool,
    /// This thread's address space. Never zero for a user thread.
    cr3: u64,
    entry: u64,
    user_rsp: u64,
    argc: u64,
    argv: u64,

    // ── accounting ──
    /// Times this thread has been scheduled in.
    sched_count: u64,
    /// Times it has been descheduled (yields + blocks + exits).
    switches: u64,
    /// Voluntary `SYS_YIELD`s.
    yields: u64,
    /// Timer ticks billed to this thread (see [`SLICE_TICKS`]).
    ticks: u64,
    /// Tick stamp at the last schedule-in; the billing base.
    start_tick: u64,
    /// Times it held the CPU for a full slice or more between two voluntary
    /// points — the number §3's preemption would have interrupted.
    slice_overruns: u64,
    /// Times it was taken off the CPU involuntarily (§3). Kept apart from
    /// `switches`, which counts every deschedule including the voluntary ones,
    /// so a test can tell "the thread yielded" from "the kernel took the CPU".
    preemptions: u64,

    // ── waiting ──
    /// `Sleeping`: absolute tick deadline the sleep queue expires on.
    wake_tick: u64,
    /// `Blocked`: the wait object (an IPC port id); 0 when not blocked.
    blocked_on: u64,
    /// `Blocked` with a deadline: absolute tick this wait expires on. 0 means
    /// no deadline (block forever, until a send/close/cancel/kill). Checked by
    /// [`expire_recv_deadlines`] under the same scheduler lock [`wake_object_locked`]
    /// uses, so a delivery and a timeout can never both resolve the same wait.
    recv_deadline: u64,
    /// Times woken by [`wake_object_locked`] (i.e. by a peer, not by a timeout).
    wakeups: u64,

    // ── pending IPC delivery ──
    has_pending: bool,
    /// A real length is `0..=MAX_MSG_SIZE`. [`IPC_RECV_TIMED_OUT_LEN`] is an
    /// out-of-range sentinel meaning "this wakeup is a timeout or a
    /// cancellation, not a message" -- checked first in [`deliver_pending`],
    /// which never touches `pending_msg` for it.
    pending_len: usize,
    pending_msg: [u8; crate::ipc::MAX_MSG_SIZE],
    /// Sender pid of the message parked in `pending_msg`, stamped by the
    /// kernel in [`wake_object_locked`]; [`NO_SENDER`] when there is none.
    pending_sender: u64,
    /// Sender pid of the message this thread most recently *received*
    /// (queued or rendezvous). Read back by `SYS_IPC_LAST_SENDER`. Only the
    /// kernel writes it, so a receiver can authenticate who sent a message
    /// without trusting anything inside the payload.
    last_sender: u64,
    /// The buffer/length the blocked `SYS_IPC_RECV` handed us.
    recv_buf: u64,
    recv_len: usize,
    /// A message arrived that does not fit `recv_len`, so the parked `recv` must
    /// return an error instead of a length. See [`wake_object_locked`].
    recv_rejected: bool,
    /// The port this thread holds an in-flight IPC *operation* reference on, or 0.
    ///
    /// Set by [`resolve_port_op`] when it takes the reference, cleared by
    /// [`PortOp`]'s destructor or by the reference being converted into a
    /// waiter. It exists because the reference has to be **releasable by
    /// someone other than the code that took it**: a thread can be terminated on
    /// another CPU while it sits between resolving authority and finishing the
    /// access, and without this field that reference is unreachable and the port
    /// can never be reclaimed.
    ///
    /// At most one per thread, because a thread runs one syscall at a time and
    /// every operation is taken and released within a single syscall.
    held_port: u64,

    // ── futex wait queue (`waitq.rs`) ──
    waitq_active: bool,
    waitq_gen: u64,
    waitq_bucket: u8,
    waitq_deadline_ms: u64,
    waitq_has_result: bool,
    waitq_result: u64,
    waitq_cleanup: Option<(u8, u64)>,

    // ── CPU placement (Gate 5A) ──────────────────────────────────────────
    /// CPUs this thread may be scheduled on, bit `i` for `cpu_id` i.
    ///
    /// Starts as every bit set ([`AFFINITY_ALL`]), because a fresh thread has
    /// no reason to prefer anywhere. The only operation on it is *narrowing*:
    /// a thread that has been pinned to one CPU cannot widen itself back out,
    /// because "run anywhere again" is not a thing a thread should be able to
    /// grant itself after something else deliberately restricted it.
    affinity: u32,
    /// The CPU whose runqueue holds this thread ([`NO_CPU`] when it is on no
    /// queue).
    ///
    /// This is the ownership record for a *queued* thread, and it is what makes
    /// "take it off the queue" a direct operation rather than a scan of every
    /// CPU's queue while holding the global lock.
    assigned_cpu: u16,
    /// The CPU currently executing this thread ([`NO_CPU`] when it is not
    /// running).
    ///
    /// The field Gate 5A exists for. Exactly one CPU is named here at a time,
    /// and it is written under the scheduler lock in the same critical section
    /// that moves the thread to `Running` — which is what turns "a thread never
    /// runs on two CPUs at once" from an assertion into something a test can
    /// observe.
    run_cpu: u16,
    /// The CPU it last executed on ([`NO_CPU`] if it has never run).
    last_cpu: u16,
    /// Every CPU it has executed on since it was spawned.
    cpu_mask: u32,
    /// Times it was scheduled onto a CPU other than the one it last ran on.
    migrations: u64,
    /// Scheduling priority class (`BestEffort`, `Normal`, `Rt`).
    sched_class: sched_model::SchedClass,

    // ── remote kill (P0 hardening) ────────────────────────────────────────
    /// Set by [`terminate`] when the thread was resident on another CPU: the
    /// owning CPU finalizes the kill at its next scheduling point, the one
    /// moment the thread is provably off-CPU. A persistent state change, so
    /// the owner cannot miss it and the killer cannot miss the death — unlike
    /// polling for a transient `run_cpu == NO_CPU` window, which under TCG
    /// could expire inside a single slice (`kill_remote_hog` at smp8).
    ///
    /// `run_thread` refuses to enter a thread while it is set, so a deposited
    /// kill cannot be undone by the victim being picked up again — the window
    /// is closed rather than raced. Set and read under the scheduler lock,
    /// which is also the lock `run_thread` and `finish_thread` hold, so no
    /// extra ordering is needed and no atomicity is assumed of the plain
    /// `bool`.
    ///
    /// The three places it is cleared are the three that make the flag safe to
    /// have: where the kill lands (`finish_thread`), where the thread turns out
    /// to be dead already (`terminate`), and where the killer gives up
    /// (`terminate` after [`wait_kill_finalized`] refuses). A live, runnable
    /// thread left flagged is the one state this must never reach — it could
    /// neither run nor die.
    kill_requested: bool,
    /// The exit code [`terminate`] asked for, applied when the kill lands.
    kill_code: i64,

    /// Test-only: refuse timer preemption of this thread while it runs on one
    /// chosen CPU, so it stays resident in its user address space.
    ///
    /// A preemption switch reloads the kernel CR3 (`finish_thread`), which
    /// *leaves* the space and so discharges any outstanding shootdown
    /// obligation by definition. `multicore_test::test_tlb_revoke_fault` needs
    /// the opposite: a real AP user mapping that is still resident when a
    /// `RevokeWrite` is issued and still resident when it is acknowledged, so
    /// `Complete` proves a remote flush rather than a departure. See
    /// [`set_resident_hold`].
    ///
    /// `NO_CPU` means "not held". The IPI path is untouched (a shootdown must
    /// still land and be acked on the held CPU), and a slot reset clears it in
    /// [`alloc_tid`], so a recycled slot can never inherit a hold.
    resident_hold_cpu: u16,

    // ── thread group exit (Stage E4b fields, used from Stage E4c) ─────────
    /// The group exit operation a thread-only exit still holds, released by
    /// `finish_thread` once the thread is off its CPU. `None` until then.
    exit_group_op: Option<crate::thread_group::Op>,
    /// The group member that exit leaves, acknowledged with the operation.
    exit_group_id: Option<crate::thread_group::Id>,
}

/// The `cpu_id` meaning "none": not on a runqueue, not running.
///
/// `u16::MAX` rather than 0, because CPU 0 is a real CPU and reusing it as the
/// "nowhere" sentinel makes a placement bug present as a BSP bug.
pub const NO_CPU: u16 = u16::MAX;

/// Every CPU bit set: the affinity a fresh thread starts with.
pub const AFFINITY_ALL: u32 = u32::MAX;

impl Thread {
    const fn empty() -> Self {
        Thread {
            present: false,
            tid: 0,
            pid: 0,
            generation: 0,
            name: [0; 16],
            state: ThreadState::Terminated,
            exit_code: 0,
            frame: ThreadFrame::empty(),
            fpu: crate::fpu_model::FpuSaveArea::zeroed(),
            fs_base: 0,
            has_ctx: false,
            cr3: 0,
            entry: 0,
            user_rsp: 0,
            argc: 0,
            argv: 0,
            sched_count: 0,
            switches: 0,
            yields: 0,
            ticks: 0,
            start_tick: 0,
            slice_overruns: 0,
            preemptions: 0,
            wake_tick: 0,
            blocked_on: 0,
            recv_deadline: 0,
            wakeups: 0,
            has_pending: false,
            pending_len: 0,
            pending_msg: [0; crate::ipc::MAX_MSG_SIZE],
            pending_sender: NO_SENDER,
            last_sender: NO_SENDER,
            recv_buf: 0,
            recv_len: 0,
            recv_rejected: false,
            held_port: 0,
            waitq_active: false,
            waitq_gen: 0,
            waitq_bucket: 0,
            waitq_deadline_ms: 0,
            waitq_has_result: false,
            waitq_result: 0,
            waitq_cleanup: None,
            affinity: AFFINITY_ALL,
            assigned_cpu: NO_CPU,
            run_cpu: NO_CPU,
            last_cpu: NO_CPU,
            cpu_mask: 0,
            migrations: 0,
            sched_class: sched_model::SchedClass::Normal,
            kill_requested: false,
            kill_code: 0,
            resident_hold_cpu: NO_CPU,
            exit_group_op: None,
            exit_group_id: None,
        }
    }
}

struct ThreadTable {
    cells: core::cell::UnsafeCell<[Thread; MAX_THREADS]>,
}

// SAFETY: see `ProcTable`.
unsafe impl Sync for ThreadTable {}

static THREADS: ThreadTable = ThreadTable {
    cells: core::cell::UnsafeCell::new([const { Thread::empty() }; MAX_THREADS]),
};

/// Proof that `sched.runq` is held. The returned slice borrows the guard, so
/// it cannot outlive the critical section and cannot alias another `&mut` taken
/// from the same guard.
fn threads<'a>(_: &'a mut SchedGuard) -> &'a mut [Thread; MAX_THREADS] {
    // SAFETY: every slot is initialized at compile time. The guard is the
    // scheduler lock (`sched.runq`, rank 3, IRQ-masking). Callers that wait
    // (`wait_kill_finalized`, `wait_not_resident`, `drain_space`) drop it first.
    unsafe { &mut *THREADS.cells.get() }
}

// ── Scheduler state ────────────────────────────────────────────────────────

/// Timer ticks in one scheduling slice. The timer runs at 200 µs, so one slice
/// is 50 ticks = 10 ms. Phase 1 only *accounts* slices; §3 will enforce them.
pub const SLICE_TICKS: u64 = 50;

/// Idle spins `wait` will make before it gives up on a thread that never
/// finishes. Bounds the suite: a thread parked forever cannot hang the boot.
///
/// This counts only idles that nothing explains -- see
/// [`scheduler_has_pending_progress`]. An idle taken while the thread being
/// waited for is runnable on another CPU, or asleep until a tick the clock will
/// deliver, is progress in flight and is bounded by [`DRIVE_TICK_BUDGET`]
/// instead. Counting those against this budget is what made `wait` give up on a
/// live child.
const IDLE_SPIN_BUDGET: u64 = 5_000;
/// Upper bound, in guest ticks, on how long [`drive_until_dead`] keeps driving
/// while [`scheduler_has_pending_progress`] says progress is still possible.
///
/// A tick is 200 microseconds (`SLICE_TICKS`' own comment, and `tick_now`'s at
/// proc.rs:1935). `tick_now` is per-CPU, so this bound is one CPU's own clock:
/// `drive_until_dead` reads it before its loop and again inside it, on the same
/// CPU, and the subtraction is between a clock and itself. 60 000 of them is 12
/// seconds of guest time.
///
/// Sized from the slowest live wait this tree has *recorded*, not from a guess at
/// one. `EVIDENCE_SLEEP_TICKS` (ipctest.rs:6217-6229) documents an abandoned
/// experiment: 20 iterations at 2 000 ticks of deliberate sleep each, 40 000
/// ticks, which drew "did not finish, giving up" on a run with nothing wrong with
/// it. 60 000 clears that by half again, so re-running the longer experiment is
/// not failed by this bound. The suite's slowest wait today is far under it:
/// `interrupt.slow_write_probe` spawns `write_slowly` for 40 iterations at 40
/// ticks (ipctest.rs:6196), i.e. 1 600 ticks plus the writes.
///
/// It is still a bound. A thread parked with nothing to wake it has
/// `wake_tick == 0` and `recv_deadline == 0`, which the predicate rejects, so it
/// falls to [`IDLE_SPIN_BUDGET`] and gives up as before.
///
/// What this trades away is time-to-verdict on a genuinely stuck guest, and the
/// two bounds are closer in guest clock than the unit change suggests. A tick is
/// 200 microseconds, and an idle step cannot consume more than one of them:
/// `idle_spin` breaks on `tick_now() >= deadline`, where `deadline` is the tick read
/// before the step plus one (proc.rs:3438-3458). So `IDLE_SPIN_BUDGET`, the 5 000 this
/// replaces, was worth at most ~5 000 ticks -- about a second. That is a bound a
/// healthy 2-CPU `wait` could reach, which is the whole defect; it is not a
/// runaway loop. Measured as well as derived: 3 000 ticks of child sleep bought
/// *fewer* than 5 000 idles (the case passed through the unfixed drive loop in
/// 0.702s, `sched-pre`), and the same case with the budget temporarily at 200
/// gave up in 0.201s (`sched-pre-lowbudget`), so a billed idle costs 0.6-1.0 ticks
/// on this host. This bound is 60 000 of them: 12 seconds, paid only while the
/// scheduler can point at a thread that could still run, which is the difference
/// between a slow child and a hung kernel.
///
/// That measurement is also why this fix's regression case is not a long sleep.
/// Sleeping past the old budget needs over 5 000 ticks, which is a second of guest
/// time on every profile and every soak iteration, spent making a case that only
/// means anything against unfixed code. The falsification is by injection instead:
/// lower the budget, run the 3 000-tick case, and watch the give-up appear on the
/// unfixed loop and disappear on this one.
const DRIVE_TICK_BUDGET: u64 = 60_000;
/// `pause` rounds per idle spin before re-checking the runqueue.
const IDLE_PAUSE_ROUNDS: u64 = 64;
/// Pauses per round.
const IDLE_PAUSES: u64 = 64;

/// The scheduler state of the executing CPU.
///
/// Stage 5 moved the scheduler from one global [`SchedulerState`] to a
/// per-CPU [`crate::scheduler::Sched`]: this delegates to the current CPU's
/// slot. The `Sched` type itself, its per-CPU array and the `current()`
/// accessor live in `kernel/src/scheduler.rs`; this shim keeps the 43 call
/// sites here unchanged while everything underneath becomes per-CPU.
fn sched() -> &'static mut crate::scheduler::Sched {
    crate::scheduler::current()
}

// ── The scheduler lock ─────────────────────────────────────────────────────

/// The one lock the whole scheduler runs under.
///
/// Per-CPU runqueues do not remove the need for a global lock; they change what
/// it has to cover. Two CPUs can be looking at the same thread at the same
/// instant — one waking it while the other preempts it, or both trying to steal
/// it — and a thread's transition is never a single store: it is a state change
/// plus a queue change that have to be agreed on together.
///
/// It disables interrupts on the acquiring CPU, which is not an optimisation.
/// The timer IRQ calls straight back into the scheduler, so a CPU that took a
/// tick while holding this would otherwise deadlock against itself.
///
/// Held only for short critical sections. It is *never* held across
/// `arch::jump_user` / `resume_user` (a thread runs for an unbounded time) and
/// never across a load of a process's CR3 (a timer taken on those page tables
/// would spin here forever).
///
/// Lane C1: this is the scheduler class instance (`sched.runq`, rank 3) of
/// the fully instrumented IRQ-safe lock, so it gets the same diagnostics
/// (ownership, contention, hold-time, sleep gate, timeout naming the owner,
/// and the always-on lock-order check) as `ipc.ports` / `pmm.frames` / the
/// shootdown model's `sched.shootdown` — instead of the bare owner-tracking
/// `IrqSpinLock` it used to be.
static SCHED_LOCK: crate::sync_diag::IrqDiagSpinLock<
    SchedLockPayload,
    crate::lock_src::KernelLock,
> = crate::sync_diag::IrqDiagSpinLock::new_named(
    "sched.runq",
    SchedLockPayload(core::marker::PhantomData),
);

/// Acquire the scheduler lock. The guard restores this CPU's interrupt flag on
/// drop.
fn lock_sched() -> SchedGuard {
    SCHED_LOCK.lock()
}

/// The scheduler lock, for a module that must take it but is not `proc`.
///
/// `ipc` uses this so the IPC registry and the scheduler's own tables share one
/// lock rather than acquiring two. Two locks would need a documented order
/// between them, and the wake path (`wake_object`) needs the scheduler lock
/// *from inside* a registry operation -- so a second lock would either deadlock
/// or force every registry call site to drop it first. Sharing one lock makes
/// the ordering question disappear.
///
/// `pub(crate)`, not `pub`: this is not an API, it is a deliberate widening of one
/// lock's reach, and `source_guards.rs` pins the fact that the registry uses it.
pub(crate) fn lock_sched_pub() -> SchedGuard {
    SCHED_LOCK.lock()
}

/// Payload of the scheduler lock, so that a `SchedGuard` can only come from
/// `SCHED_LOCK`.
///
/// `SchedGuard` is the guard of an `IrqDiagSpinLock` carrying this payload. With
/// a `()` payload, any other lock that happened to carry no data would hand out
/// the same guard type; the field here is private, so this payload value can
/// only be built in this file, and so can a lock that holds one.
///
/// The field is `PhantomData<()>` rather than `()`: nothing reads the scheduler
/// lock's payload, and a tuple-struct field that is never read is dead code to
/// the compiler. The type is zero-sized either way.
pub(crate) struct SchedLockPayload(core::marker::PhantomData<()>);

pub(crate) type SchedGuard =
    crate::sync_diag::IrqDiagSpinLockGuard<'static, SchedLockPayload, crate::lock_src::KernelLock>;

/// Snapshot scheduler lock (`sched.runq`) acquisition and contention stats.
pub fn sched_lock_stats() -> crate::sync_diag::LockStats {
    SCHED_LOCK.diag().stats()
}

/// Physical PML4 of each process, 0 when the slot has no address space.
///
/// Published under `sched.runq` in the same critical section that stores or
/// takes `Proc::address_space`. Readers (the TLB-shootdown IPI included) load
/// it without taking `sched.runq`: that lock is the same rank as
/// `sched.shootdown`, and `shootdown_rt`'s record lock must not nest into it.
static PML4_PHYS: [core::sync::atomic::AtomicU64; MAX_PROCS] =
    [const { core::sync::atomic::AtomicU64::new(0) }; MAX_PROCS];

fn publish_pml4(pid: u16, phys: u64) {
    if (pid as usize) < MAX_PROCS {
        PML4_PHYS[pid as usize].store(phys, core::sync::atomic::Ordering::Release);
    }
}

/// `cpu_id` of the CPU executing this code.
fn this_cpu() -> usize {
    percpu::current().cpu_id.min(percpu::MAX_CPUS - 1)
}

/// How many CPUs the scheduler may place work on.
///
/// 1 until the gate turns multicore scheduling on. Every placement decision
/// below is bounded by this, so with it at 1 the machine behaves exactly as it
/// did before Gate 5A — which is what lets the existing single-stepped tests
/// keep their meaning.
fn sched_cpus() -> usize {
    crate::scheduler::active_cpus().min(percpu::online_count().max(1))
}

/// Whether CPU `cpu` runs a scheduler loop, i.e. whether work may be placed on
/// it.
///
/// CPU 0 always qualifies: it drives the scheduler from `join`/`wait` even when
/// the gate is off. An AP qualifies only once it has actually left its park
/// loop, which is the difference between "the CPU exists" and "the CPU is
/// taking work".
fn cpu_schedules(cpu: usize) -> bool {
    if cpu >= sched_cpus() {
        return false;
    }
    cpu == 0 || percpu::cpu_slot(cpu).is_scheduling()
}

/// Whether `tid` is allowed to run on `cpu`.
fn cpu_allowed(affinity: u32, cpu: usize) -> bool {
    if cpu >= percpu::MAX_CPUS {
        return false;
    }
    affinity & (1u32 << cpu) != 0
}

/// Bitmask of CPUs reserved strictly for `SchedClass::Rt` threads (`M1-2`).
///
/// CPU 0 (BSP) is never permitted in this mask so boot/harness paths remain
/// schedulable for `Normal` work.
static RT_ISOLATED_CPUS: AtomicU32 = AtomicU32::new(0);

/// Currently isolated RT CPU mask.
pub fn rt_isolated_cpus() -> u32 {
    RT_ISOLATED_CPUS.load(Ordering::Acquire)
}

/// True when `t` is permitted on `cpu` by both `t.affinity` and `RT_ISOLATED_CPUS`.
fn thread_cpu_allowed(t: &Thread, cpu: usize) -> bool {
    cpu < percpu::MAX_CPUS
        && sched_model::cpu_admits_class(t.affinity, cpu, t.sched_class, rt_isolated_cpus())
}

// The scheduler lock protects the process ledger. CPU zero provides a
// single period clock even if the worker moves between local tick domains.
fn budget_clock() -> u64 {
    percpu::cpu_slot(0).ticks()
}

fn budget_available(sg: &mut SchedGuard, tid: u16, cpu: usize) -> bool {
    if tid == IDLE_TID || tid as usize >= MAX_THREADS {
        return false;
    }
    let pid = threads(sg)[tid as usize].pid as usize;
    table(sg).get(pid).is_some_and(|p| {
        p.cpu_budget.as_ref().is_none_or(|b| p.present && b.eligible(cpu, budget_clock()))
    })
}

fn begin_cpu_charge(sg: &mut SchedGuard, tid: u16, cpu: usize, local: u64) -> bool {
    let t = &threads(sg)[tid as usize];
    let pid = t.pid as usize;
    let allowed = t.present && t.state == ThreadState::Runnable && t.run_cpu == NO_CPU
        && thread_cpu_allowed(t, cpu) && !t.sched_class.is_rt() && t.resident_hold_cpu == NO_CPU;
    let id = thread_id_pack_locked(sg, tid);
    let Some(p) = table(sg).get_mut(pid) else { return false };
    let live = p.present;
    p.cpu_budget.as_mut().is_none_or(|b| {
        live && allowed && b.start(id, cpu, local, budget_clock())
    })
}

fn cpu_charge_due(sg: &mut SchedGuard, tid: u16) -> bool {
    let pid = threads(sg)[tid as usize].pid as usize;
    let id = thread_id_pack_locked(sg, tid);
    table(sg)[pid].cpu_budget.as_ref().is_some_and(|b| {
        b.due(id, this_cpu(), tick_now(), budget_clock())
    })
}

fn end_cpu_charge(sg: &mut SchedGuard, tid: u16) {
    let t = &threads(sg)[tid as usize];
    let pid = t.pid as usize;
    let local = t.start_tick; // bill_ticks just sampled the local stop time
    let id = thread_id_pack_locked(sg, tid);
    if let Some(b) = table(sg)[pid].cpu_budget.as_mut() {
        if !b.finish(id, this_cpu(), local, budget_clock()) {
            // The failed ledger stays in place. Never invent fresh credit.
            invariant_hit(Invariant::DuplicateExecution);
        }
    }
}

fn ordinary_cpus(isolated: u32) -> u32 {
    (0..sched_cpus().min(32)).fold(0u32, |mask, cpu| {
        if cpu_schedules(cpu) { mask | (1u32 << cpu) } else { mask }
    }) & !isolated
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BudgetError {
    Invalid, Stale, Denied, Exhausted, Unavailable,
}

/// SET_BUDGET is a restriction on the calling process, never a grant of
/// priority. All checks precede a single commit while holding SCHED_LOCK.
pub(crate) fn set_budget(period: u64, quota: u64, mask: u64, selector: u64)
    -> Result<(), BudgetError>
{
    use sched_model::cpu_budget::{requested_thread, Budget, Limit};
    if quota == 0 || quota > period || period > i64::MAX as u64
        || mask > u64::from(u32::MAX) || selector & 0xffff_0000 != 0
    {
        return Err(BudgetError::Invalid);
    }
    let mut sg = lock_sched();
    let tid = sched().current;
    if tid == IDLE_TID || tid as usize >= MAX_THREADS {
        return Err(BudgetError::Denied);
    }
    let cpu = this_cpu();
    let caller = thread_id_pack_locked(&mut sg, tid);
    let member = if selector == 0 { tid } else {
        resolve_thread_locked(&mut sg, selector).map_err(|_| BudgetError::Stale)?
    };
    if !requested_thread(selector, caller, thread_id_pack_locked(&mut sg, member)) {
        return Err(BudgetError::Stale);
    }
    let t = &threads(&mut sg)[tid as usize];
    let pid = t.pid;
    if !t.present || t.state != ThreadState::Running || t.run_cpu as usize != cpu
        || t.kill_requested || pid == 0 || pid as usize >= MAX_PROCS
    {
        return Err(BudgetError::Denied);
    }
    let caller_mask = t.affinity;
    let selected = &threads(&mut sg)[member as usize];
    if selected.pid != pid || selected.state.is_dead() || selected.kill_requested {
        return Err(BudgetError::Denied);
    }
    let available = ordinary_cpus(rt_isolated_cpus());
    let limit = Limit::new(period, quota, mask, available & caller_mask).ok_or(BudgetError::Unavailable)?;
    let p = &table(&mut sg)[pid as usize];
    if !p.present || p.state != S_RUNNING || p.reaping {
        return Err(BudgetError::Stale);
    }
    if let Some(b) = p.cpu_budget.as_ref() {
        if b.pinned() || (mask != 0 && mask as u32 & !b.mask() != 0) {
            return Err(BudgetError::Denied);
        }
    }
    // Never convert parallel unmetered work into a partially metered
    // group. Already running siblings must first reach a safe point.
    for t in threads(&mut sg).iter().skip(1) {
        if !t.present || t.pid != pid || t.state.is_dead() { continue; }
        if t.sched_class.is_rt() || t.resident_hold_cpu != NO_CPU
            || t.affinity & limit.mask() == 0
        {
            return Err(BudgetError::Denied);
        }
        if t.tid != tid && t.run_cpu != NO_CPU {
            return Err(BudgetError::Unavailable);
        }
    }
    let now = budget_clock();
    let local = tick_now();
    let slot = &mut table(&mut sg)[pid as usize].cpu_budget;
    if let Some(b) = slot.as_mut() {
        if !b.tighten(limit, caller) {
            return Err(BudgetError::Denied);
        }
    } else {
        // Admit the running slice before applying a possibly disjoint
        // destination mask. It must be billed and switched on syscall exit.
        let initial = Limit::new(period, quota, 0, available)
            .ok_or(BudgetError::Unavailable)?;
        let mut b = Budget::new(initial, false, now);
        if !b.start(caller, cpu, local, now) || !b.tighten(limit, caller) {
            return Err(BudgetError::Exhausted);
        }
        *slot = Some(b);
    }
    for index in 1..MAX_THREADS {
        let t = &mut threads(&mut sg)[index];
        if !t.present || t.pid != pid || t.state.is_dead() { continue; }
        t.affinity &= limit.mask();
        if t.run_cpu == NO_CPU && t.state == ThreadState::Runnable
            && !cpu_allowed(t.affinity, t.assigned_cpu as usize)
            && runq_take(&mut sg, index as u16)
        {
            runq_push(&mut sg, index as u16);
            notify_target_cpu(&mut sg, index as u16);
        }
    }
    if cpu_charge_due(&mut sg, tid) {
        percpu::current().defer_preemption();
    }
    Ok(())
}
/// Reserve a mask of AP CPUs strictly for `SchedClass::Rt` threads (`mask == 0`
/// clears isolation). Refuses CPU 0, non-scheduling CPUs, single-CPU configs, or
/// masks leaving no CPU for `Normal` / `BestEffort` work.
pub fn set_rt_isolated_cpus(mask: u32) -> bool {
    if mask == 0 {
        RT_ISOLATED_CPUS.store(0, Ordering::SeqCst);
        return true;
    }
    let n = sched_cpus();
    if n < 2 || (mask & 1) != 0 {
        return false;
    }
    let mut non_rt_cpus = 0usize;
    for cpu in 0..n {
        if (mask & (1u32 << cpu)) != 0 {
            if !cpu_schedules(cpu) {
                return false;
            }
        } else if cpu_schedules(cpu) {
            non_rt_cpus += 1;
        }
    }
    if (mask & !((1u32 << n) - 1)) != 0 || non_rt_cpus == 0 {
        return false;
    }

    let nudge_mask = {
        let mut sg = lock_sched();
        let allowed = ordinary_cpus(mask);
        for tid in 1..MAX_THREADS {
            let t = &threads(&mut sg)[tid];
            if !t.present || t.state.is_dead() { continue; }
            let pid = t.pid as usize;
            let available = t.affinity & allowed;
            if table(&mut sg)[pid].cpu_budget.as_ref().is_some_and(|b| b.mask() & available == 0) {
                return false;
            }
        }
        RT_ISOLATED_CPUS.store(mask, Ordering::SeqCst);
        for tid in 1..MAX_THREADS {
            let need_requeue = {
                let t = &threads(&mut sg)[tid];
                t.present
                    && t.state == ThreadState::Runnable
                    && t.run_cpu == NO_CPU
                    && t.assigned_cpu != NO_CPU
                    && !sched_model::cpu_admits_class(
                        t.affinity,
                        t.assigned_cpu as usize,
                        t.sched_class,
                        mask,
                    )
            };
            if need_requeue && runq_take(&mut sg, tid as u16) {
                runq_push(&mut sg, tid as u16);
            }
        }
        let mut nudge = 0u32;
        for cpu in 1..n {
            if (mask & (1u32 << cpu)) == 0 || !cpu_schedules(cpu) {
                continue;
            }
            // SAFETY: lock held.
            let cur = unsafe { rq(cpu) }.current;
            if cur != IDLE_TID && (cur as usize) < MAX_THREADS {
                let t = &threads(&mut sg)[cur as usize];
                if t.present && !t.sched_class.is_rt() {
                    percpu::cpu_slot(cpu).request_reschedule();
                    nudge |= 1u32 << cpu;
                }
            }
        }
        nudge
    };
    for cpu in 1..n {
        if (nudge_mask & (1u32 << cpu)) != 0 {
            crate::arch::x86_64::smp::reschedule(cpu);
        }
    }
    true
}

/// Mutable reference to CPU `cpu`'s scheduler slot.
///
/// # Safety
///
/// The scheduler lock must be held, and only one slot's `&mut` may be live at a
/// time.
#[allow(clippy::mut_from_ref)]
unsafe fn rq(cpu: usize) -> &'static mut crate::scheduler::Sched {
    crate::scheduler::cpu_sched_mut(cpu)
}

// ── Init ───────────────────────────────────────────────────────────────────

/// Initialize the process and thread tables (exactly once, from `main`).
pub fn init() {
    let ptr = TABLE.cells.get() as *mut Proc;
    for i in 0..MAX_PROCS {
        // SAFETY: empty slots; distinct indices; called once before any use.
        unsafe {
            core::ptr::write(
                ptr.add(i),
                Proc {
                    present: false,
                    cpu_budget: None,
                    pid: i as u16,
                    generation: 0,
                    name: [0; 16],
                    state: S_EMPTY,
                    caps: 0,
                    exit_code: 0,
                    entry: 0,
                    regions: Vec::new(),
                    reap_runs: Vec::new(),
                    stack_base: 0,
                    stack_pages: 0,
                    stack_run_base: 0,
                    stack_run_pages: 0,
                    thread: 0,
                    live_threads: 0,
                    thread_stacks: NO_THREAD_STACKS,
                    address_space: None,
                    aspace_pins: 0,
                    aspace_sealed: false,
                    reaping: false,
                    retained: false,
                    handles: crate::ipc::HandleTable::new(),
                    ports: 0,
                    quotas: ResourceQuotas::normal_default(),
                    shm_frames: shm_model::ShmFrameUsage::EMPTY,
                    shm_regions_created: 0,
                    open_files: 0,
                },
            );
        }
    }
    init_idle();
    // Stamp each scheduler slot with the CPU it belongs to. The slots are a
    // static array with no notion of identity of their own, and every counter
    // in `CpuExecStats` is reported *as* a per-CPU figure — a slot that did not
    // know its own id would report CPU 0's work under whichever index it
    // happened to sit at.
    crate::scheduler::init_slots();
}

/// Create the idle thread: slot 0, no user context, always runnable.
fn init_idle() {
    let mut sg = lock_sched();
    let t = &mut threads(&mut sg)[IDLE_TID as usize];
    t.present = true;
    t.tid = IDLE_TID;
    t.pid = 0;
    t.generation = 0;
    t.name = fresh_name("idle");
    t.state = ThreadState::Runnable;
    t.cr3 = mm::kernel_pml4();
}

fn table<'a>(_: &'a mut SchedGuard) -> &'a mut [Proc; MAX_PROCS] {
    // SAFETY: `init` filled every element exactly once. The guard is
    // `sched.runq`; see [`threads`].
    unsafe { &mut *TABLE.cells.get().cast::<[Proc; MAX_PROCS]>() }
}

/// The process the *executing* CPU is running.
///
/// Derived from the per-CPU current-thread register rather than from one global
/// word, because with more than one CPU a global has no correct value: two CPUs
/// are running two different processes at the same instant and one of them would
/// be answered with the other's pid. Everything that asks is a security check —
/// `owns_range`, the capability gate, the handle table — so "which process is
/// this" is not a question that may be answered approximately.
///
/// Returns 0 (the kernel) when this CPU is idle or holds a stale id.
///
/// Caller holds `sched.runq`. Keeping the lookup separate avoids recursively
/// taking the scheduler lock in authorization paths that already hold it.
fn current_pid_locked(sg: &mut SchedGuard) -> u16 {
    let packed = match percpu::current().current_thread {
        Some(p) => p,
        None => return 0,
    };
    match resolve_thread_locked(sg, packed) {
        Ok(tid) => threads(sg)[tid as usize].pid,
        Err(_) => 0,
    }
}

/// The calling thread as `(pid, pid generation, tid, tid generation)`, or
/// `None` when this CPU is idle, runs a kernel thread or holds a stale id.
///
/// Caller holds `sched.runq`. The thread-syscall glue (`thread_kernel`) takes
/// the caller's identity only from here, never from a register.
pub(crate) fn current_identity_locked(sg: &mut SchedGuard) -> Option<(u16, u32, u16, u32)> {
    let packed = percpu::current().current_thread?;
    let tid = resolve_thread_locked(sg, packed).ok()?;
    let (pid, tid_generation) = {
        let t = &threads(sg)[tid as usize];
        (t.pid, t.generation)
    };
    if pid == 0 || pid as usize >= MAX_PROCS {
        return None;
    }
    let p = &table(sg)[pid as usize];
    if !p.present {
        return None;
    }
    Some((pid, p.generation, tid, tid_generation))
}

/// Stage E2 (OQ2): the CPU policy for the thread group of `pid`, created on
/// the first syscall 43-46 of the calling thread `tid`. Caller holds
/// `sched.runq`. The rule is `thread_proc::group_cpu_policy`; this only reads
/// the parent thread's affinity, the isolated RT CPUs, the ordinary CPUs that
/// take work, the process budget's mask and the budget clock. `None` refuses
/// the group (the call is Unavailable).
pub(crate) fn group_cpu_policy_locked(sg: &mut SchedGuard, pid: u16, tid: u16)
    -> Option<crate::thread_proc::GroupCpuPolicy>
{
    if pid == 0 || pid as usize >= MAX_PROCS || tid == IDLE_TID || tid as usize >= MAX_THREADS {
        return None;
    }
    let t = &threads(sg)[tid as usize];
    if !t.present || t.pid != pid {
        return None;
    }
    let parent_affinity = t.affinity;
    let rt_isolated = rt_isolated_cpus();
    let eligible = ordinary_cpus(rt_isolated);
    let budget_mask = table(sg)[pid as usize].cpu_budget.as_ref().map(|b| b.mask());
    crate::thread_proc::group_cpu_policy(parent_affinity, rt_isolated, eligible, budget_mask, budget_clock())
}

/// Returns 0 (the kernel) when this CPU is idle or holds a stale id.
fn current_pid_checked() -> u16 {
    let mut sg = lock_sched();
    current_pid_locked(&mut sg)
}

/// The currently running process (0 = kernel / idle).
/// `last_sender` value meaning "no message has been received".
pub const NO_SENDER: u64 = u64::MAX;

/// Record the sender of a message the current thread just dequeued directly
/// (the non-blocking recv path; the rendezvous path is stamped in
/// [`deliver_pending`]).
pub fn set_last_sender(sender: u64) {
    let mut sg = lock_sched();
    let tid = current_tid() as usize;
    threads(&mut sg)[tid].last_sender = sender;
}

/// Sender identity of the message the current thread most recently received,
/// or [`NO_SENDER`]: the sender's pid in the low 16 bits and its process
/// generation in the high 32 ([`pid_pack`]), so a recycled pid is a different
/// identity. Kernel-recorded, never taken from a payload.
pub fn last_sender() -> u64 {
    let mut sg = lock_sched();
    let tid = current_tid() as usize;
    threads(&mut sg)[tid].last_sender
}

pub fn current_pid() -> u16 {
    current_pid_checked()
}

/// The currently running thread ([`IDLE_TID`] when the CPU is idle).
pub fn current_tid() -> u16 {
    sched().current
}

/// Packed thread id for `CpuLocal::current_thread`: tid in the low 16 bits,
/// generation in the high 32, so a recycled slot is distinguishable.
pub fn thread_id_pack(tid: u16) -> u64 {
    let mut sg = lock_sched();
    thread_id_pack_locked(&mut sg, tid)
}

fn thread_id_pack_locked(sg: &mut SchedGuard, tid: u16) -> u64 {
    let t = &threads(sg)[tid as usize];
    tid as u64 | ((t.generation as u64) << 32)
}

/// Packed process id: pid in the low 16 bits, generation in the high 32.
pub fn pid_pack(pid: u16) -> u64 {
    let mut sg = lock_sched();
    pid_pack_locked(&mut sg, pid)
}

/// [`pid_pack`] for a caller that already holds `sched.runq`.
///
/// `ipc::port_send` is that caller. Taking the lock again deadlocks.
pub(crate) fn pid_pack_locked(sg: &mut SchedGuard, pid: u16) -> u64 {
    if pid as usize >= MAX_PROCS {
        return u64::MAX;
    }
    let p = &table(sg)[pid as usize];
    pid as u64 | ((p.generation as u64) << 32)
}

/// The generation of `tid`'s slot, if the slot is live.
pub fn thread_generation(tid: u16) -> Option<u32> {
    let mut sg = lock_sched();
    if tid as usize >= MAX_THREADS {
        return None;
    }
    let t = &threads(&mut sg)[tid as usize];
    t.present.then_some(t.generation)
}

/// The generation of `pid`'s slot, if the slot is live.
pub fn pid_generation(pid: u16) -> Option<u32> {
    let mut sg = lock_sched();
    if pid as usize >= MAX_PROCS {
        return None;
    }
    let p = &table(&mut sg)[pid as usize];
    p.present.then_some(p.generation)
}

/// Resolve a packed thread id, refusing one whose generation is stale.
///
/// This is the whole point of keeping the counter: index reuse is otherwise
/// invisible, and a caller holding a tid from a task that has since exited
/// and been replaced would silently name an unrelated task.
pub fn resolve_thread(packed: u64) -> Result<u16, &'static str> {
    let mut sg = lock_sched();
    resolve_thread_locked(&mut sg, packed)
}

fn resolve_thread_locked(sg: &mut SchedGuard, packed: u64) -> Result<u16, &'static str> {
    let tid = (packed & 0xFFFF) as u16;
    let generation = (packed >> 32) as u32;
    if tid as usize >= MAX_THREADS {
        return Err("thread id out of range");
    }
    let t = &threads(sg)[tid as usize];
    if !t.present || t.generation != generation {
        return Err("stale thread id");
    }
    Ok(tid)
}

/// Resolve a packed process id, refusing one whose generation is stale.
pub fn resolve_pid(packed: u64) -> Result<u16, &'static str> {
    let mut sg = lock_sched();
    resolve_pid_locked(&mut sg, packed)
}

fn resolve_pid_locked(sg: &mut SchedGuard, packed: u64) -> Result<u16, &'static str> {
    let pid = (packed & 0xFFFF) as u16;
    let generation = (packed >> 32) as u32;
    if pid as usize >= MAX_PROCS {
        return Err("pid out of range");
    }
    let p = &table(sg)[pid as usize];
    if !p.present || p.generation != generation {
        return Err("stale pid");
    }
    Ok(pid)
}

/// Whether a generation-packed process identity still names a live process.
pub fn pid_live(packed: u64) -> Result<bool, &'static str> {
    if packed == NO_SENDER {
        return Ok(false);
    }
    let pid = (packed & 0xFFFF) as u16;
    let generation = (packed >> 32) as u32;
    if pid as usize >= MAX_PROCS {
        return Err("pid out of range");
    }
    let mut sg = lock_sched();
    let p = &table(&mut sg)[pid as usize];
    // A retained slot keeps the generation and the charge, but it is not
    // `present`: the process is gone, so this is false for it.
    Ok(p.present && p.generation == generation)
}

// ── Queries used by the syscall layer ──────────────────────────────────────

/// True when `[addr, addr+len)` lies entirely inside memory that `pid` owns:
/// one of its loaded image regions, or its stack.
///
/// The `pid`-taking form exists so the ownership rule can be tested across
/// processes — "does A own B's stack?" is the question a cross-process read
/// asks, and it cannot be asked through [`current_owns_range`] because only
/// one process is ever current. The kernel services syscalls at CPL 0 on the
/// *current* process's mappings, so this comparison is the only thing keeping
/// one process from naming another's memory.
pub fn owns_range(pid: u16, addr: u64, len: u64) -> bool {
    if len == 0 {
        return false;
    }
    if pid == 0 || pid as usize >= MAX_PROCS {
        // The kernel owns no user memory, so nothing it names is owned.
        return false;
    }
    let end = match addr.checked_add(len) {
        Some(e) => e,
        None => return false,
    };

    let cr3 = {
        let mut sg = lock_sched();
        let p = &table(&mut sg)[pid as usize];
        if !p.present {
            return false;
        }

        for &(vaddr, _phys, pages) in &p.regions {
            if addr >= vaddr && end <= vaddr + pages * 4096 {
                return true;
            }
        }

        // The stack is checked with `mm::audit::stack_owns` rather than by hand:
        // `p.stack_base`/`p.stack_pages` describe only the *usable* pages, so the
        // guard page below the stack is outside this range and a syscall naming it
        // is refused here rather than faulting in the kernel. The shared rule says
        // the same thing and is host-tested, so there is one statement of it.
        if crate::mm::audit::stack_owns(
            crate::mm::audit::Range::new(p.stack_base, p.stack_pages),
            addr,
            len,
        ) {
            return true;
        }

        // Stage E4b: the usable pages of a live spawned thread's stack. Guard
        // pages, retired stacks and malformed records own nothing. No record
        // exists until Stage E5b, so today this refuses everything.
        if child_stack_owns(&p.thread_stacks, addr, len) {
            return true;
        }

        let phys = PML4_PHYS[pid as usize].load(core::sync::atomic::Ordering::Acquire);
        if phys == 0 {
            None
        } else {
            Some(phys)
        }
    };
    match cr3 {
        Some(cr3) => crate::mm::shared_channel::cr3_owns_range(cr3, addr, len),
        None => false,
    }
}

/// `owns_range`'s spawned-stack check (`rules::owns_child_stack`), kept
/// out of line: `owns_range` is on the syscall 43-46 copy path, and its own
/// frame stays as it was.
#[inline(never)]
fn child_stack_owns(stacks: &rules::ThreadStacks, addr: u64, len: u64) -> bool {
    rules::owns_child_stack(stacks, addr, len)
}

/// True when every page of `[addr, addr+len)` is present, writable and
/// user-accessible **in the calling process's own address space**.
///
/// This is what `UserAccess::Write` has always claimed to ask. Ownership
/// (`current_owns_range`) is a statement about a process's image regions and
/// stack, not about page permissions: a pointer into the caller's own read-only
/// `.text` is *owned* and not *writable*, and only a page-table walk tells those
/// apart.
///
/// It walks rather than touches. A faulting probe would also refuse, but it
/// refuses by killing the caller inside the copy, which is the wrong outcome for
/// a check the syscall can settle from the tables first — and for
/// `SYS_IPC_RECV` it is the difference between returning `-1` now and parking a
/// thread on a buffer the kernel can never write into.
///
/// Only valid for the *current* process: the walk needs its page tables, so this
/// cannot answer the question for another process's buffer. Callers doing that
/// (message delivery) use [`range_writable_in`] with the target's `cr3`.
pub fn current_range_writable(addr: u64, len: u64) -> bool {
    match pml4_of(current_pid_checked()) {
        Some(cr3) => range_writable_in(cr3, addr, len),
        None => false,
    }
}

/// The usable stack range of `pid` as `(base, pages)`, if that slot is live.
///
/// Deliberately not the whole allocated run: the guard page is outside this
/// range, which is what makes `owns_range` refuse it.
pub fn stack_of(pid: u16) -> Option<(u64, u64)> {
    let mut sg = lock_sched();
    if pid == 0 || pid as usize >= MAX_PROCS {
        return None;
    }
    let procs = table(&mut sg);
    let p = &procs[pid as usize];
    if !p.present {
        return None;
    }
    Some((p.stack_base, p.stack_pages))
}

/// The *physical* frame run backing `pid`'s stack as `(base, pages)`.
///
/// Every process maps its stack at the same virtual range, so the virtual
/// range cannot tell two processes' stacks apart — compare these instead. See
/// `mm::hostile::cross_process_check`.
pub fn stack_run_of(pid: u16) -> Option<(u64, u64)> {
    let mut sg = lock_sched();
    if pid == 0 || pid as usize >= MAX_PROCS {
        return None;
    }
    let procs = table(&mut sg);
    let p = &procs[pid as usize];
    if !p.present {
        return None;
    }
    Some((p.stack_run_base, p.stack_run_pages))
}

/// The first loaded image region of `pid` as `(vaddr, pages)`, if any.
pub fn image_of(pid: u16) -> Option<(u64, u64)> {
    let mut sg = lock_sched();
    if pid == 0 || pid as usize >= MAX_PROCS {
        return None;
    }
    let procs = table(&mut sg);
    let p = &procs[pid as usize];
    if !p.present {
        return None;
    }
    p.regions
        .first()
        .map(|&(vaddr, _phys, pages)| (vaddr, pages))
}

/// The PML4 `pid` runs on, if that slot is live and has an address space.
///
/// Needed to ask the question that actually isolates two processes: whether
/// one's memory is reachable through the *other's* page tables. Range
/// ownership alone cannot answer it.
pub fn pml4_of(pid: u16) -> Option<u64> {
    if pid == 0 || pid as usize >= MAX_PROCS {
        return None;
    }
    // No `sched.runq` here. Callers include the shootdown IPI and
    // `shootdown_rt::prepare_reclaim`, which already holds the reclaim record
    // lock and must not take the scheduler lock under it.
    let phys = PML4_PHYS[pid as usize].load(core::sync::atomic::Ordering::Acquire);
    if phys == 0 {
        None
    } else {
        Some(phys)
    }
}

/// A counted borrow of one process's page tables.
///
/// A raw PML4 frame number is not a lifetime guarantee: reap can return it to
/// the first-fit allocator, which may hand the same frame to a different
/// process. SHM authorization takes this pin in the same `sched.runq` critical
/// section that validates the Memory handle, and holds it through PTE and
/// mapping-record work. Reap seals the space and drains pins before teardown.
pub struct AspacePin {
    pid: u16,
    generation: u32,
    pml4: u64,
}

impl AspacePin {
    pub fn pml4(&self) -> u64 {
        self.pml4
    }
}

impl Drop for AspacePin {
    fn drop(&mut self) {
        let mut sg = lock_sched();
        let p = &mut table(&mut sg)[self.pid as usize];
        if p.present && p.generation == self.generation {
            p.aspace_pins = p
                .aspace_pins
                .checked_sub(1)
                .expect("address-space pin underflow");
        }
    }
}

/// Caller holds `sched.runq`.
fn pin_aspace_locked(sg: &mut SchedGuard, pid: u16) -> Option<AspacePin> {
    if pid == 0 || pid as usize >= MAX_PROCS {
        return None;
    }
    let p = &mut table(sg)[pid as usize];
    if !p.present || p.reaping || p.aspace_sealed {
        return None;
    }
    let space = p.address_space.as_ref()?;
    p.aspace_pins = p.aspace_pins.checked_add(1)?;
    Some(AspacePin {
        pid,
        generation: p.generation,
        pml4: space.pml4_phys(),
    })
}

/// Borrow `pid`'s address space so it cannot be destroyed while the pin lives.
pub fn pin_aspace(pid: u16) -> Option<AspacePin> {
    let mut sg = lock_sched();
    pin_aspace_locked(&mut sg, pid)
}

/// Number of current address-space borrows. Diagnostic and test-facing.
pub fn aspace_pin_count(pid: u16) -> usize {
    if pid == 0 || pid as usize >= MAX_PROCS {
        return 0;
    }
    let mut sg = lock_sched();
    table(&mut sg)[pid as usize].aspace_pins
}

/// Close new SHM authorization for one process generation.
pub fn seal_aspace(pid: u16, generation: u32) -> bool {
    if pid == 0 || pid as usize >= MAX_PROCS {
        return false;
    }
    let mut sg = lock_sched();
    let p = &mut table(&mut sg)[pid as usize];
    if !p.present || p.generation != generation || p.address_space.is_none() {
        return false;
    }
    p.aspace_sealed = true;
    true
}

const ASPACE_PIN_WAIT_ROUNDS: usize = 4096;

/// Wait for existing SHM authorization borrows to drain. Holds no lock while
/// spinning so the borrower can finish and drop its pin.
pub fn wait_for_aspace_pins(pid: u16, generation: u32) -> bool {
    for _ in 0..ASPACE_PIN_WAIT_ROUNDS {
        let (pins, valid) = {
            let mut sg = lock_sched();
            let p = &table(&mut sg)[pid as usize];
            (
                p.aspace_pins,
                p.present && p.generation == generation && p.address_space.is_some(),
            )
        };
        if !valid {
            return false;
        }
        if pins == 0 {
            return true;
        }
        core::hint::spin_loop();
    }
    let mut sg = lock_sched();
    let p = &table(&mut sg)[pid as usize];
    p.present && p.generation == generation && p.aspace_pins == 0
}

/// Reopen authorization after a reap attempt was refused before destruction.
pub fn reopen_aspace(pid: u16, generation: u32) {
    if pid == 0 || pid as usize >= MAX_PROCS {
        return;
    }
    let mut sg = lock_sched();
    let p = &mut table(&mut sg)[pid as usize];
    if p.present && p.generation == generation {
        p.aspace_sealed = false;
    }
}

/// True when `[addr, addr+len)` lies entirely inside memory the current
/// process owns: one of its loaded image regions, or its stack.
///
/// The kernel runs at CPL 0 and does **not** switch to the process page table
/// while servicing a syscall, so an address that merely looks like userspace
/// can still name kernel memory (page tables and other identity-mapped kernel
/// data live below `USER_TOP`). Bounds checks alone are therefore not
/// sufficient: every user pointer must be checked against what the process was
/// actually given.
///
/// Returns false for the kernel (pid 0), which owns no user memory.
pub fn current_owns_range(addr: u64, len: u64) -> bool {
    owns_range(current_pid_checked(), addr, len)
}

/// How many IPC ports one process may create through `SYS_IPC_CREATE`.
///
/// Generous by design: 32 ports is ~23 KiB of the kernel heap, roughly 2%, and
/// every program that ships here creates one. The point is not to ration
/// legitimate use, it is to make the cost of a hostile loop bounded by a
/// constant instead of by how long the loop runs.
pub const MAX_PORTS_PER_PROCESS: u16 = 32;

/// Whether `pid` may create another IPC port.
pub fn port_quota_allows(pid: u16) -> bool {
    let mut sg = lock_sched();
    if pid == 0 || pid as usize >= MAX_PROCS {
        // Kernel context is not rationed: kernel tests and the shell create
        // ports on programs' behalf, and they are not the adversary here.
        return true;
    }
    let procs = table(&mut sg);
    procs[pid as usize].ports < MAX_PORTS_PER_PROCESS
}

/// Record one port created by `pid`. Refused creations are not counted, so a
/// denied `SYS_IPC_CREATE` leaves the process's allowance exactly where it was.
pub fn note_port_created(pid: u16) {
    let mut sg = lock_sched();
    if pid == 0 || pid as usize >= MAX_PROCS {
        return;
    }
    let procs = table(&mut sg);
    let p = &mut procs[pid as usize];
    if p.present {
        p.ports = p.ports.saturating_add(1);
    }
}

/// Ports `pid` has created, for the resource accounting `uitest` asserts on.
pub fn port_count_of(pid: u16) -> u16 {
    let mut sg = lock_sched();
    if pid == 0 || pid as usize >= MAX_PROCS {
        return 0;
    }
    let procs = table(&mut sg);
    procs[pid as usize].ports
}

/// Configured resource quotas for `pid`, if live (`M2-1`).
pub fn quotas_of(pid: u16) -> Option<ResourceQuotas> {
    let mut sg = lock_sched();
    if pid == 0 || pid as usize >= MAX_PROCS {
        return None;
    }
    let p = &table(&mut sg)[pid as usize];
    p.present.then_some(p.quotas)
}

/// Live resource usage counters for `pid`, if live (`M2-1`).
pub fn resource_usage_of(pid: u16) -> Option<ResourceUsage> {
    let mut sg = lock_sched();
    if pid == 0 || pid as usize >= MAX_PROCS {
        return None;
    }
    let p = &table(&mut sg)[pid as usize];
    p.present.then(|| proc_usage(p))
}

/// Atomically check and reserve one per-process open-file slot before calling
/// `fileio` (`M2-1` / `M2-3` hook). Call [`release_open_file`] if `fileio` or
/// `allocate_handle` subsequently fails.
pub fn try_reserve_open_file(pid: u16) -> Result<(), &'static str> {
    if pid == 0 || pid as usize >= MAX_PROCS {
        return Ok(());
    }
    let mut sg = lock_sched();
    let p = &mut table(&mut sg)[pid as usize];
    if !p.present {
        return Err("no such process");
    }
    let usage = proc_usage(p);
    shm_model::check_open_file_quota(p.quotas, usage).map_err(|e| e.as_str())?;
    shm_model::check_handle_quota(p.quotas, usage).map_err(|e| e.as_str())?;
    p.open_files = p.open_files.saturating_add(1);
    Ok(())
}

/// Roll back a reservation made by [`try_reserve_open_file`].
pub fn release_open_file(pid: u16) {
    if pid == 0 || pid as usize >= MAX_PROCS {
        return;
    }
    let mut sg = lock_sched();
    let p = &mut table(&mut sg)[pid as usize];
    if p.present {
        p.open_files = p.open_files.saturating_sub(1);
    }
}

/// Whether the running process holds every bit in `caps`.
pub fn current_has_cap(caps: u64) -> bool {
    let pid = current_pid_checked();
    if pid == 0 {
        return true; // kernel
    }
    let mut sg = lock_sched();
    let p = &table(&mut sg)[pid as usize];
    p.present && p.caps & caps == caps
}

// ── Scheduler invariants ───────────────────────────────────────────────────

/// The scheduler invariants this kernel promises, as an enum so a violation
/// can be counted and named instead of only being asserted.
///
/// Each one is checked in two ways, because the two catch different bugs:
///
/// * **at the point of mutation** — the code that could break it counts a hit
///   when it is about to (or when it is asked to), so a transient violation
///   that heals before anyone looks is still recorded. These are the cumulative
///   counters [`InvariantCounts`] reports.
/// * **by a scan** — [`sched_audit`] walks every slot and every queue entry
///   and re-derives each invariant from the current state, so a violation that
///   no single mutation could have detected (an entry that became stale
///   because two updates disagreed) is still found.
///
/// The first kind is what makes the invariants *enforced* rather than merely
/// *tested*: `runq_push` refuses a duplicate instead of queueing a thread
/// twice, `irq_preempt` refuses to switch away from a thread whose state is
/// mid-update, and `run_thread` refuses to enter a dead one. The counter says
/// the guard actually fired, which is the only evidence a guard that passes
/// silently can give.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Invariant {
    /// A thread was pushed onto a queue it was already on: `runq_push` found
    /// its own entry and refused. One queue per thread, always.
    DoubleEnqueue,
    /// The thread resident on the CPU was also on the runqueue. A thread is
    /// either running or queued, never both.
    RunningAlsoQueued,
    /// A thread that will never run again was queued, or was handed to
    /// `run_thread`. An exited task must not come back.
    DeadScheduled,
    /// A parked thread had no wake source: `Blocked` with no wait object, or
    /// `Sleeping` with no deadline. Nothing could ever wake it.
    ParkedWithoutWakeSource,
    /// A `Blocked` or `Sleeping` thread was also on the runqueue: it is in two
    /// queues at once, and whichever loses will strand it.
    ParkedAlsoQueued,
    /// The runqueue held an out-of-range slot index.
    BadQueueSlot,
    /// The timer IRQ looked at `sched().current`, found a state that is not
    /// `Running`, and declined to switch.
    ///
    /// Refusals, not torn states. The name says the IRQ saw a scheduler caught
    /// mid-update, and that is one of the things it refuses -- but the count is
    /// the sum of every refusal, and section 28 measured the split: what it
    /// almost always finds is `current` naming a `Runnable` thread while this
    /// CPU is sitting inside its own scheduler loop, which is a stable state
    /// the IRQ has no business switching from. `irq_saw_counts()` is the
    /// per-state breakdown of this one number, recorded from the same read
    /// this guard decides from.
    IrqSawTransientState,
    /// A thread was about to be entered on a CPU while another CPU still had it
    /// resident: the same thread would have been executing in two places at
    /// once. `run_thread` refuses it and hands the thread back to the queue.
    ///
    /// This is the Gate 5A invariant. It has no single-CPU meaning, because on
    /// one CPU a thread is either resident or queued and there is nothing else
    /// it could be. The counter's resting value is therefore zero on a
    /// single-CPU machine and must stay zero however many CPUs are online.
    ///
    /// Both halves of that sentence need the machine-wide read to be worth
    /// anything: the guard fires in `run_thread`, on whichever CPU was refused,
    /// and `Sched::invariant_hits` is per-CPU. A gate that asks "did this fire
    /// anywhere in the battery" has to compare `invariant_counts_machine()`,
    /// because its own CPU's array cannot see another CPU's answer.
    DuplicateExecution,
    /// Every invariant, so the array can be sized and iterated.
    Count,
}

impl Invariant {
    /// Number of invariants; sizes the per-CPU `invariant_hits` arrays in
    /// [`crate::scheduler::Sched`].
    pub const COUNT: usize = Invariant::Count as usize;

    pub fn all() -> impl Iterator<Item = Invariant> {
        (0..Invariant::COUNT as u8).map(|i| {
            // SAFETY-free: every value below `Count` is a declared variant and
            // the enum is `repr(u8)`.
            match i {
                0 => Invariant::DoubleEnqueue,
                1 => Invariant::RunningAlsoQueued,
                2 => Invariant::DeadScheduled,
                3 => Invariant::ParkedWithoutWakeSource,
                4 => Invariant::ParkedAlsoQueued,
                5 => Invariant::BadQueueSlot,
                6 => Invariant::IrqSawTransientState,
                7 => Invariant::DuplicateExecution,
                _ => Invariant::Count,
            }
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Invariant::DoubleEnqueue => "one-queue",
            Invariant::RunningAlsoQueued => "running-not-queued",
            Invariant::DeadScheduled => "exited-never-resumes",
            Invariant::ParkedWithoutWakeSource => "blocked-has-wake-source",
            Invariant::ParkedAlsoQueued => "parked-not-queued",
            Invariant::BadQueueSlot => "queue-slot-in-range",
            Invariant::IrqSawTransientState => "irq-sees-stable-state",
            Invariant::DuplicateExecution => "one-cpu-at-a-time",
            Invariant::Count => "count",
        }
    }
}

/// Cumulative count of times each invariant's guard fired.
///
/// Which CPUs that covers is a property of the caller, not of the type:
/// `sched_audit()` and `invariant_counts()` report the executing CPU's own
/// array, `invariant_counts_machine()` sums every CPU's. The two agree exactly
/// when only one CPU has been scheduling, which is why the at-rest prints say
/// so even on an eight-CPU machine -- `sched_invariants` runs before
/// `multicore.ap_schedulers_start`. Ask the machine-wide question of the
/// per-CPU number and it will answer "never", whatever the other CPUs did.
#[derive(Clone, Copy)]
pub struct InvariantCounts {
    counts: [u64; Invariant::COUNT],
}

impl InvariantCounts {
    pub fn get(self, which: Invariant) -> u64 {
        self.counts[which as usize]
    }

    /// Total number of times any invariant guard fired since boot.
    pub fn total(self) -> u64 {
        self.counts.iter().sum()
    }
}

/// One machine-wide counter, on a cache line of its own.
///
/// The padding is the point: `runq_push` on four CPUs can fire the same
/// invariant in the same tick, and without it they would be read-modify-writing
/// one line while doing so.
#[repr(align(128))]
struct MachineHit(core::sync::atomic::AtomicU64);

/// Every guard firing since boot, summed over all CPUs.
///
/// `Sched::invariant_hits` is per-CPU because only the owning CPU's IRQ may
/// write it; `invariant_counts()` therefore answers "what did *this* CPU
/// decline", which is enough for a scan and not enough for a gate that asks
/// whether a guard fired anywhere. `Invariant::DuplicateExecution` is exactly
/// such a gate, and it fires in `run_thread` on whichever CPU was refused.
/// Rather than read other CPUs' `Sched` across the aliasing `rq()` hands out,
/// each firing is counted twice: into the owner's array, and here, with a
/// relaxed add on a value no one else mutates.
static INVARIANT_HITS_MACHINE: [MachineHit; Invariant::COUNT] =
    [const { MachineHit(core::sync::atomic::AtomicU64::new(0)) }; Invariant::COUNT];

/// Record that an invariant's guard fired.
fn invariant_hit(which: Invariant) {
    sched().invariant_hits[which as usize] =
        sched().invariant_hits[which as usize].saturating_add(1);
    INVARIANT_HITS_MACHINE[which as usize]
        .0
        .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
}

/// Cumulative guard firings across every CPU since boot.
///
/// The machine-wide counterpart to [`invariant_counts`]. Monotone, and each
/// entry is read exactly as its own relaxed add wrote it, so a caller can
/// compare a before/after pair without any lock and without inventing a value.
pub fn invariant_counts_machine() -> InvariantCounts {
    let mut counts = [0u64; Invariant::COUNT];
    for (i, slot) in INVARIANT_HITS_MACHINE.iter().enumerate() {
        counts[i] = slot.0.load(core::sync::atomic::Ordering::Relaxed);
    }
    InvariantCounts { counts }
}

/// Buckets for what the timer IRQ found when it declined to switch.
///
/// Indices 0..5 are [`ThreadState`]'s discriminants; 6 is `sched().current`
/// naming a slot that is not present at all, the one read the invariant counter
/// skips by design. `Running` is never recorded: the guard counts refusals, and
/// a `Running` current that still cannot be switched is refused for a reason the
/// model records elsewhere.
///
/// Section 24.3 recorded why this exists. `IrqSawTransientState` answers "how
/// many times did the IRQ decline"; it cannot answer "what did it see", so a
/// thread parked in a wait and a thread caught mid-park are the same number.
pub const IRQ_SAW_STATES: usize = 6;
/// `current` named a slot whose `present` bit was clear.
pub const IRQ_SAW_ABSENT: usize = 6;
/// Size of [`irq_saw_counts`]: the states, plus the absent-slot bucket.
pub const IRQ_SAW_COUNT: usize = IRQ_SAW_STATES + 1;

#[repr(align(128))]
struct IrqSawBucket(core::sync::atomic::AtomicU64);

static IRQ_SAW: [IrqSawBucket; IRQ_SAW_COUNT] =
    [const { IrqSawBucket(core::sync::atomic::AtomicU64::new(0)) }; IRQ_SAW_COUNT];

/// Note what this CPU's timer IRQ saw. Called only from `irq_preempt`, on the
/// same read of the same slot that the model's guard decides from.
fn irq_saw(bucket: usize) {
    IRQ_SAW[bucket]
        .0
        .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
}

/// The buckets, in order. See [`IRQ_SAW_STATES`] for what each index means.
pub fn irq_saw_counts() -> [u64; IRQ_SAW_COUNT] {
    let mut out = [0u64; IRQ_SAW_COUNT];
    for (i, slot) in IRQ_SAW.iter().enumerate() {
        out[i] = slot.0.load(core::sync::atomic::Ordering::Relaxed);
    }
    out
}

/// Bucket name, index-aligned with [`irq_saw_counts`].
pub fn irq_saw_name(i: usize) -> &'static str {
    match i {
        0 => ThreadState::Runnable.name(),
        1 => ThreadState::Running.name(),
        2 => ThreadState::Blocked.name(),
        3 => ThreadState::Sleeping.name(),
        4 => ThreadState::Terminated.name(),
        5 => ThreadState::Faulted.name(),
        IRQ_SAW_ABSENT => "absent-slot",
        _ => "out-of-range",
    }
}

/// A point-in-time scan of every scheduler invariant, plus the cumulative
/// counters kept since boot.
///
/// `scan_*` fields are the invariants the scan re-derives from current state;
/// they are what catches a stale disagreeing update. `hits` is the cumulative
/// record of guard firings.
#[derive(Clone, Copy)]
pub struct SchedAudit {
    /// Threads found on the runqueue more than once.
    pub scan_double_queued: usize,
    /// The resident thread was also queued.
    pub scan_running_queued: usize,
    /// A thread that will never run again was queued.
    pub scan_dead_queued: usize,
    /// A parked thread on the runqueue.
    pub scan_parked_queued: usize,
    /// A parked thread with nothing that could ever wake it.
    pub scan_no_wake_source: usize,
    /// Out-of-range or empty slots in the runqueue.
    pub scan_bad_slot: usize,
    /// A queued thread whose slot is not present.
    pub scan_absent_queued: usize,
    /// A thread resident on more than one CPU at the same instant.
    ///
    /// Re-derived by reading every CPU's resident-thread register rather than
    /// by trusting any single field, because the field that records residency
    /// is the field that could be wrong. Zero on a single-CPU machine by
    /// construction; must be zero at any CPU count.
    pub scan_duplicate_execution: usize,
    /// A thread recorded as resident on a CPU that is not actually holding it.
    ///
    /// The mirror image of `scan_duplicate_execution` and the more dangerous of
    /// the two in practice: if the kernel believes a thread is on CPU 1 when it
    /// is in fact on nobody's CPU, that thread is invisible to every placement
    /// decision and will never be picked up again.
    pub scan_stale_owner: usize,
    /// A `Runnable` thread that is on nobody's queue and nobody's CPU.
    ///
    /// The quiet failure the residency cross-check cannot see: the thread is
    /// not believed resident anywhere, so there is no stale owner to catch —
    /// it is simply forgotten. It would wait forever, which is why the scan
    /// derives placement from the queues themselves (every CPU's queue, not
    /// just the scanning CPU's) instead of trusting any single record.
    pub scan_lost_runnable: usize,
    /// Cumulative guard firings since boot.
    pub hits: InvariantCounts,
}

impl SchedAudit {
    /// True when the scan re-derived every invariant and found nothing broken.
    ///
    /// Deliberately *not* "no guard has ever fired": the cumulative counters
    /// record refusals, and a refusal is the invariant being defended rather
    /// than broken. Two of them (`irq-sees-stable-state` and
    /// `exited-never-resumes`) are non-zero on a healthy boot by design.
    pub fn clean(&self) -> bool {
        self.scan_violations() == 0
    }

    /// Total number of distinct violations observed by this scan.
    pub fn scan_violations(&self) -> usize {
        self.scan_double_queued
            + self.scan_running_queued
            + self.scan_dead_queued
            + self.scan_parked_queued
            + self.scan_no_wake_source
            + self.scan_bad_slot
            + self.scan_absent_queued
            + self.scan_duplicate_execution
            + self.scan_stale_owner
            + self.scan_lost_runnable
    }
}

/// Re-derive every scheduler invariant from the current state.
///
/// Safe to call from the shell or a test: it only reads. It is *not* safe to
/// call from interrupt context, and it does not need to be — the guards that
/// run there are the cumulative counters, not this scan.
///
/// It takes the scheduler lock for the duration of the scan. On one CPU that
/// was unnecessary; with several it is what makes "a point-in-time scan" mean
/// anything. The residency half reads *other* CPUs' resident-thread registers,
/// and without the lock it could observe a CPU between publishing `run_cpu`
/// and publishing its own `current` — a window that exists on every entry to
/// [`run_thread`] — and report a violation that never happened.
pub fn sched_audit() -> SchedAudit {
    let mut sg = lock_sched();
    let s = sched();
    let mut audit = SchedAudit {
        scan_double_queued: 0,
        scan_running_queued: 0,
        scan_dead_queued: 0,
        scan_parked_queued: 0,
        scan_no_wake_source: 0,
        scan_bad_slot: 0,
        scan_absent_queued: 0,
        scan_duplicate_execution: 0,
        scan_stale_owner: 0,
        scan_lost_runnable: 0,
        hits: invariant_counts(),
    };

    // One pass over every queue: with per-CPU runqueues (Gate 5A) auditing
    // only the scanning CPU's queue would vouch for a fraction of the
    // machine, so the queue halves of the scan walk each scheduling CPU's
    // ring under the same lock. `queued_on` is the derived placement record
    // the lost-runnable check below is measured against. Under the lock a
    // thread is on at most one queue, so the seen-set is global: a repeat
    // anywhere is a double enqueue.
    let mut seen = 0u32;
    let mut queued_on = [false; MAX_THREADS];
    for qcpu in 0..sched_cpus() {
        if !cpu_schedules(qcpu) {
            continue;
        }
        // SAFETY: lock held; `rq` returns the per-CPU scheduler state.
        let q = unsafe { rq(qcpu) };
        for i in 0..q.rq_len {
            let tid = q.rq[(q.rq_head + i) % q.rq.len()];
            if tid as usize >= MAX_THREADS {
                audit.scan_bad_slot += 1;
                continue;
            }
            let bit = 1u32 << tid;
            if seen & bit != 0 {
                audit.scan_double_queued += 1;
            }
            seen |= bit;
            queued_on[tid as usize] = true;

            let t = &threads(&mut sg)[tid as usize];
            if !t.present {
                audit.scan_absent_queued += 1;
                continue;
            }
            if tid == s.current && qcpu == this_cpu() {
                audit.scan_running_queued += 1;
            }
            if t.state.is_dead() {
                audit.scan_dead_queued += 1;
            }
            if matches!(t.state, ThreadState::Blocked | ThreadState::Sleeping) {
                audit.scan_parked_queued += 1;
            }
        }
    }

    // Every live thread that is parked needs something that can wake it.
    for tid in 1..MAX_THREADS {
        let t = &threads(&mut sg)[tid];
        if !t.present || t.state.is_dead() {
            continue;
        }
        let stranded = match t.state {
            ThreadState::Blocked => t.blocked_on == 0 && !t.waitq_active,
            ThreadState::Sleeping => t.wake_tick == 0,
            _ => false,
        };
        // Counted in the scan only. The cumulative counter is for guards that
        // *refused* something at the point of mutation; this scan is a
        // re-derivation, and folding it into the same counter would make the
        // two impossible to tell apart.
        if stranded {
            audit.scan_no_wake_source += 1;
        }
    }

    // Residency: derive, independently, which CPU is holding each thread.
    //
    // `resident` is read from every CPU's own register, and `recorded` from the
    // thread's own `run_cpu`. Neither is trusted to be right; the two are
    // compared against *each other*, so a bug in either shows up. A thread the
    // two disagree about is either running in two places (catastrophic) or
    // running nowhere but believed to be somewhere (it will never be picked up
    // again, which is quieter and worse).
    let mut resident = [(NO_CPU, NO_CPU); MAX_THREADS];
    for cpu in 0..sched_cpus() {
        if !cpu_schedules(cpu) {
            continue;
        }
        let tid = crate::scheduler::cpu_sched(cpu).current;
        if tid == IDLE_TID || tid as usize >= MAX_THREADS {
            continue;
        }
        let slot = &mut resident[tid as usize];
        if slot.0 == NO_CPU {
            slot.0 = cpu as u16;
        } else if slot.1 == NO_CPU {
            slot.1 = cpu as u16;
        }
    }
    for tid in 1..MAX_THREADS {
        let t = &threads(&mut sg)[tid];
        if !t.present || t.state.is_dead() {
            continue;
        }
        let (a, b) = resident[tid];
        if b != NO_CPU {
            audit.scan_duplicate_execution += 1;
            continue;
        }
        let recorded = t.run_cpu;
        if recorded != NO_CPU && a == NO_CPU {
            audit.scan_stale_owner += 1;
        } else if recorded == NO_CPU && a != NO_CPU {
            audit.scan_stale_owner += 1;
        } else if recorded != NO_CPU && a != NO_CPU && recorded != a {
            audit.scan_stale_owner += 1;
        }
        // Lost runnable: not resident (covered just above), not parked, not
        // dead, and on no queue — nothing will ever pick it up. The parked
        // states are excluded because their queue is the sleep/wait queue,
        // not a runqueue; the residency cross-check already vouches for the
        // running ones.
        if t.state == ThreadState::Runnable && recorded == NO_CPU && !queued_on[tid as usize] {
            audit.scan_lost_runnable += 1;
        }
    }
    audit
}

/// Strand a blocked thread: clear its wait object so nothing can ever wake it.
///
/// Test-only, and deliberately named like it. The point is to give the audit a
/// thread that really is broken, so `sched_invariants` can show that
/// `scan_no_wake_source` counts it instead of merely claiming it would. The
/// previous value is remembered so [`selftest_restore_wake_source`] can put
/// the thread back exactly as it was.
pub fn selftest_strand_thread(tid: u16) -> bool {
    let mut sg = lock_sched();
    if tid as usize >= MAX_THREADS {
        return false;
    }
    let t = &mut threads(&mut sg)[tid as usize];
    if !t.present || t.state != ThreadState::Blocked || t.blocked_on == 0 {
        return false;
    }
    // SAFETY: single kernel thread of control; the slot is only read back by
    // the matching restore below.
    unsafe { *TESTONLY_STRANDED.0.get() = (tid, t.blocked_on) };
    t.blocked_on = 0;
    true
}

/// Undo [`selftest_strand_thread`].
pub fn selftest_restore_wake_source(tid: u16) -> bool {
    let mut sg = lock_sched();
    // SAFETY: see `selftest_strand_thread`.
    let (saved_tid, object) = unsafe { *TESTONLY_STRANDED.0.get() };
    if saved_tid != tid || object == 0 {
        return false;
    }
    if tid as usize >= MAX_THREADS {
        return false;
    }
    let t = &mut threads(&mut sg)[tid as usize];
    if !t.present || t.state != ThreadState::Blocked {
        return false;
    }
    t.blocked_on = object;
    // SAFETY: see above; clearing it makes a second restore a no-op.
    unsafe { *TESTONLY_STRANDED.0.get() = (0, 0) };
    true
}

/// The `(tid, blocked_on)` a [`selftest_strand_thread`] call took away.
///
/// A wrapper rather than a bare `UnsafeCell` so the `Sync` obligation this
/// statics needs can be discharged for a local type: `UnsafeCell` is not
/// `Sync`, and `impl Sync for UnsafeCell<..>` is not allowed from here.
struct StrandedSlot(core::cell::UnsafeCell<(u16, u64)>);
// SAFETY: single kernel thread of control; the only writer is the test hook
// and the only reader is its matching restore.
unsafe impl Sync for StrandedSlot {}

static TESTONLY_STRANDED: StrandedSlot = StrandedSlot(core::cell::UnsafeCell::new((0, 0)));

/// Ask the runqueue to take a thread that is already on it.
///
/// Test-only. Returns true when the push was *refused* — which is the correct
/// answer, and the one the guard's counter records.
pub fn selftest_double_enqueue(tid: u16) -> bool {
    if tid as usize >= MAX_THREADS {
        return false;
    }
    let mut sg = lock_sched();
    let was_queued = runq_contains(tid);
    runq_push(&mut sg, tid);
    // A refusal leaves the queue exactly as it was: one copy of `tid`, in the
    // same place.
    was_queued && runq_contains(tid) && !runq_contains_twice(tid)
}

/// Ask the runqueue to take a thread that is parked.
///
/// Test-only. Returns true when the push was refused, which is what the
/// "a parked thread is on no other queue" guard is for.
pub fn selftest_enqueue_parked(tid: u16) -> bool {
    if tid as usize >= MAX_THREADS {
        return false;
    }
    let mut sg = lock_sched();
    runq_push(&mut sg, tid);
    !runq_contains(tid)
}

/// The cumulative invariant counters, as a snapshot.
pub fn invariant_counts() -> InvariantCounts {
    InvariantCounts {
        counts: sched().invariant_hits,
    }
}

// ── Runqueue ───────────────────────────────────────────────────────────────
//
// There is one FIFO runqueue per CPU. Every function in this section assumes
// the scheduler lock is held (see [`lock_sched`]) and that at most one `Sched`
// is borrowed at a time; the callers that are entry points take the lock and
// say so.
//
// Two rules make the rest of the scheduler tractable:
//
// * **A queued thread is on exactly one queue**, the one named by its
//   `assigned_cpu`. That is what lets `runq_take` find it without scanning
//   every CPU, and what makes "lost runnable task" a checkable claim.
// * **A queue only ever holds threads allowed to run on that CPU.** Affinity is
//   applied when a thread is *placed*, not when it is picked, so a pick never
//   has to skip an entry it is not allowed to take.

/// True when `tid` sits on CPU `cpu`'s runqueue.
///
/// Scans every CPU rather than trusting `assigned_cpu`: the duplicate-enqueue
/// guard is only worth having if it can catch a thread that ended up in two
/// places because two updates disagreed, and a guard that trusts the very field
/// it is checking cannot.
///
/// Lock must be held.
fn runq_contains_on(tid: u16, cpu: usize) -> bool {
    // SAFETY: lock held; the borrow ends with the function.
    let s = unsafe { rq(cpu) };
    (0..s.rq_len).any(|i| s.rq[(s.rq_head + i) % s.rq.len()] == tid)
}

/// Every CPU whose runqueue holds `tid`, as a bitmask. Lock must be held.
fn runq_holders(tid: u16) -> u32 {
    let mut mask = 0u32;
    for cpu in 0..sched_cpus() {
        if runq_contains_on(tid, cpu) {
            mask |= 1u32 << cpu;
        }
    }
    mask
}

/// Number of entries on CPU `cpu`'s runqueue. Lock must be held.
fn rq_len_of(cpu: usize) -> usize {
    // SAFETY: lock held; the borrow ends with the function.
    unsafe { rq(cpu) }.rq_len
}

/// Number of entries on CPU `qcpu`'s runqueue that `for_cpu` could actually
/// run: present, `Runnable`, and admitted there by affinity and class isolation.
/// Lock must be held.
fn rq_runnable_count(sg: &mut SchedGuard, qcpu: usize, for_cpu: usize) -> usize {
    // SAFETY: lock held; the borrow ends with the function.
    let s = unsafe { rq(qcpu) };
    let mut n = 0usize;
    for i in 0..s.rq_len {
        let tid = s.rq[(s.rq_head + i) % s.rq.len()];
        if tid as usize >= MAX_THREADS {
            continue;
        }
        if !budget_available(sg, tid, for_cpu) { continue; }
        let t = &threads(sg)[tid as usize];
        if t.present && t.state == ThreadState::Runnable && thread_cpu_allowed(t, for_cpu) {
            n += 1;
        }
    }
    n
}

/// Highest [`SchedClass`] among `Runnable` entries on CPU `qcpu`'s runqueue
/// that `for_cpu` is allowed to run. Lock must be held.
fn rq_highest_class_for(
    sg: &mut SchedGuard,
    qcpu: usize,
    for_cpu: usize,
) -> Option<sched_model::SchedClass> {
    // SAFETY: lock held; the borrow ends with the function.
    let s = unsafe { rq(qcpu) };
    let mut best: Option<sched_model::SchedClass> = None;
    for i in 0..s.rq_len {
        let tid = s.rq[(s.rq_head + i) % s.rq.len()];
        if tid as usize >= MAX_THREADS {
            continue;
        }
        if !budget_available(sg, tid, for_cpu) { continue; }
        let t = &threads(sg)[tid as usize];
        if t.present && t.state == ThreadState::Runnable && thread_cpu_allowed(t, for_cpu) {
            if best.is_none_or(|b| (t.sched_class as u8) > (b as u8)) {
                best = Some(t.sched_class);
            }
        }
    }
    best
}

/// Highest [`SchedClass`] CPU `cpu` could run next (own queue or stealable
/// peer with `rq_runnable_count > 1`, matching [`pick_for_cpu`]). Lock held.
fn highest_runnable_class_for(sg: &mut SchedGuard, cpu: usize) -> Option<sched_model::SchedClass> {
    let mut best = rq_highest_class_for(sg, cpu, cpu);
    if sched_cpus() <= 1 {
        return best;
    }
    for other in 0..sched_cpus() {
        if other == cpu || !cpu_schedules(other) {
            continue;
        }
        if rq_runnable_count(sg, other, cpu) > 1 {
            if let Some(c) = rq_highest_class_for(sg, other, cpu) {
                if best.is_none_or(|b| (c as u8) > (b as u8)) {
                    best = Some(c);
                }
            }
        }
    }
    best
}

/// Choose the CPU whose runqueue `tid` belongs on.
///
/// Keeps the thread where it already is when that is still legal — a preempted
/// thread goes back to the CPU that preempted it rather than bouncing — and
/// otherwise picks the allowed CPU with the shortest queue. Round-robin by
/// shortest queue is what spreads N hogs over N CPUs without a separate
/// balancer.
///
/// Lock must be held.
fn assign_cpu(sg: &mut SchedGuard, tid: u16) -> usize {
    let n = sched_cpus();
    let t = &threads(sg)[tid as usize];
    let cur = t.assigned_cpu as usize;
    if cur < n && cpu_schedules(cur) && thread_cpu_allowed(t, cur) {
        return cur;
    }
    let mut best = None;
    let mut best_len = usize::MAX;
    for cpu in 0..n {
        if !thread_cpu_allowed(t, cpu) || !cpu_schedules(cpu) {
            continue;
        }
        let len = rq_len_of(cpu);
        if len < best_len {
            best_len = len;
            best = Some(cpu);
        }
    }
    best.unwrap_or(0)
}

/// Push a thread onto the tail of the runqueue it belongs on.
///
/// A full queue is a programming error rather than a runtime condition: at most
/// one thread per slot can be runnable, so the queue cannot overflow.
///
/// Lock must be held.
fn runq_push(sg: &mut SchedGuard, tid: u16) {
    if tid as usize >= MAX_THREADS {
        invariant_hit(Invariant::BadQueueSlot);
        return;
    }
    {
        let t = &threads(sg)[tid as usize];
        if t.state.is_dead() {
            // An exited task must never be made runnable again.
            invariant_hit(Invariant::DeadScheduled);
            return;
        }
        if matches!(t.state, ThreadState::Blocked | ThreadState::Sleeping) {
            // It is waiting on something; putting it on the runqueue as well
            // would leave it in two queues, and whichever lost would strand it.
            invariant_hit(Invariant::ParkedAlsoQueued);
            return;
        }
    }

    // A thread is never queued twice.
    //
    // The refusal is counted rather than silent: a duplicate enqueue is a
    // scheduler bug somewhere upstream, and a guard that only returns hides the
    // one piece of evidence it could have given. With more than one CPU the
    // interesting case is a thread that two CPUs both believe they own, so the
    // scan covers every queue rather than the target's alone.
    let holders = runq_holders(tid);
    if holders != 0 {
        invariant_hit(Invariant::DoubleEnqueue);
        let s = sched();
        if s.invariant_hits[Invariant::DoubleEnqueue as usize] <= 4 {
            let t = &threads(sg)[tid as usize];
            crate::kprintln!(
                "sched: refused to queue tid={tid} twice (present={} state={} holders=0x{holders:x} run_cpu={})",
                t.present,
                t.state.name(),
                t.run_cpu
            );
        }
        return;
    }

    let target = assign_cpu(sg, tid);
    let previous = threads(sg)[tid as usize].assigned_cpu;
    threads(sg)[tid as usize].assigned_cpu = target as u16;
    // SAFETY: lock held; the borrow ends at the end of this block.
    let s = unsafe { rq(target) };
    if s.rq_len >= s.rq.len() {
        return;
    }
    let idx = (s.rq_head + s.rq_len) % s.rq.len();
    s.rq[idx] = tid;
    s.rq_len += 1;

    // A thread that arrived from somewhere else is a migration, and the
    // counters are kept per *queue* so "how much work moved" is answerable
    // without instrumenting every caller.
    if previous != NO_CPU && previous as usize != target {
        // SAFETY: lock held; distinct slot from `s` above, whose borrow ended.
        let from = unsafe { rq(previous as usize) };
        from.migrations_out += 1;
        // SAFETY: lock held.
        let to = unsafe { rq(target) };
        to.migrations_in += 1;
    }
}

/// Take the highest-priority allowed thread CPU `for_cpu` may run out of CPU
/// `qcpu`'s runqueue, preserving FIFO order within each [`SchedClass`].
///
/// Drops any dead entries encountered while scanning and closes each hole.
///
/// Lock must be held.
fn rq_pop_for(sg: &mut SchedGuard, qcpu: usize, for_cpu: usize) -> Option<u16> {
    // SAFETY: lock held; the borrow ends with the function.
    let s = unsafe { rq(qcpu) };
    loop {
        let mut dead_at = None;
        let mut best: Option<(usize, u8)> = None;
        for i in 0..s.rq_len {
            let tid = s.rq[(s.rq_head + i) % s.rq.len()];
            if tid as usize >= MAX_THREADS {
                invariant_hit(Invariant::BadQueueSlot);
                continue;
            }
            if !budget_available(sg, tid, for_cpu) { continue; }
            let t = &threads(sg)[tid as usize];
            if !t.present || t.state == ThreadState::Terminated || t.state == ThreadState::Faulted {
                // A slot that died while queued. Dropping it is correct; counting
                // it is what makes "the queue is never stale" a checked claim.
                invariant_hit(Invariant::DeadScheduled);
                dead_at = Some(i);
                break;
            }
            if t.state == ThreadState::Runnable && thread_cpu_allowed(t, for_cpu) {
                let prio = t.sched_class as u8;
                if best.is_none_or(|(_, best_prio)| prio > best_prio) {
                    best = Some((i, prio));
                }
            }
        }
        if let Some(at) = dead_at {
            close_hole(s, at);
            continue;
        }
        let (at, _) = best?;
        let tid = s.rq[(s.rq_head + at) % s.rq.len()];
        close_hole(s, at);
        return Some(tid);
    }
}

/// Remove entry `at` from `s`'s ring, preserving the order around it.
fn close_hole(s: &mut crate::scheduler::Sched, at: usize) {
    for i in at..s.rq_len.saturating_sub(1) {
        let from = (s.rq_head + i + 1) % s.rq.len();
        let to = (s.rq_head + i) % s.rq.len();
        let v = s.rq[from];
        s.rq[to] = v;
    }
    s.rq_len -= 1;
}

/// Pick the next thread for CPU `cpu`: its own queue first, then a steal from
/// the busiest queue that has more than one runnable thread.
///
/// Stealing only from a queue with **two or more** is the whole of the
/// "balancing without excessive migration" policy: taking the last thread from a
/// busy CPU would make two CPUs trade a single thread back and forth without
/// either making more progress than before.
///
/// Lock must be held.
fn pick_for_cpu(sg: &mut SchedGuard, cpu: usize) -> Option<u16> {
    if let Some(tid) = rq_pop_for(sg, cpu, cpu) {
        return Some(tid);
    }
    if sched_cpus() <= 1 {
        return None;
    }
    let mut victim = None;
    let mut best = 1usize; // a queue must beat 1 to be worth stealing from
    for other in 0..sched_cpus() {
        if other == cpu || !cpu_schedules(other) {
            continue;
        }
        let n = rq_runnable_count(sg, other, cpu);
        if n > best {
            best = n;
            victim = Some(other);
        }
    }
    let victim = victim?;
    let tid = rq_pop_for(sg, victim, cpu)?;
    // SAFETY: lock held; the two borrows are to distinct slots and each ends
    // before the next starts.
    unsafe { rq(cpu) }.stealed = unsafe { rq(cpu) }.stealed.saturating_add(1);
    unsafe { rq(cpu) }.migrations_in = unsafe { rq(cpu) }.migrations_in.saturating_add(1);
    unsafe { rq(victim) }.migrations_out = unsafe { rq(victim) }.migrations_out.saturating_add(1);
    Some(tid)
}

/// The head of CPU `cpu`'s runqueue that would actually run, without removing
/// it.
///
/// Skips the same stale entries [`rq_pop_for`] skips, so this is exactly the
/// thread the next unpinned pick would return — and it is what lets a single
/// step name the thread it is about to advance before running it.
///
/// Lock must be held.
fn runq_peek_for(sg: &mut SchedGuard, cpu: usize) -> Option<u16> {
    // SAFETY: lock held; the borrow ends with the function.
    let s = unsafe { rq(cpu) };
    let mut best: Option<(u16, u8)> = None;
    for i in 0..s.rq_len {
        let tid = s.rq[(s.rq_head + i) % s.rq.len()];
        if tid as usize >= MAX_THREADS {
            continue;
        }
        if !budget_available(sg, tid, cpu) { continue; }
        let t = &threads(sg)[tid as usize];
        if t.present && t.state == ThreadState::Runnable && thread_cpu_allowed(t, cpu) {
            let prio = t.sched_class as u8;
            if best.is_none_or(|(_, best_prio)| prio > best_prio) {
                best = Some((tid, prio));
            }
        }
    }
    best.map(|(tid, _)| tid)
}

/// Remove exactly `tid` from whichever runqueue holds it. Returns false when it
/// was not queued.
///
/// The FIFO pop only ever takes the head, which is not enough for the
/// single-step's pin: a preempted thread is pushed to the *back* of the queue
/// by [`finish_thread`], and the step has to be able to take it straight back
/// off, from there, without disturbing the order of the threads around it.
///
/// Lock must be held.
fn runq_take(sg: &mut SchedGuard, tid: u16) -> bool {
    let holders = runq_holders(tid);
    if holders == 0 {
        return false;
    }
    let mut took = false;
    for cpu in 0..sched_cpus() {
        if holders & (1u32 << cpu) == 0 {
            continue;
        }
        // SAFETY: lock held; the borrow ends with each loop iteration.
        let s = unsafe { rq(cpu) };
        let mut at = None;
        for i in 0..s.rq_len {
            if s.rq[(s.rq_head + i) % s.rq.len()] == tid {
                at = Some(i);
                break;
            }
        }
        if let Some(at) = at {
            close_hole(s, at);
            took = true;
        }
    }
    if took {
        threads(sg)[tid as usize].assigned_cpu = NO_CPU;
    }
    took
}

/// Number of entries on the executing CPU's runqueue. Lock must be held.
fn runq_len() -> usize {
    sched().rq_len
}

/// True when `tid` is on any runqueue. Lock must be held.
fn runq_contains(tid: u16) -> bool {
    runq_holders(tid) != 0
}

/// True when `tid` appears more than once across every runqueue. Lock must be
/// held.
fn runq_contains_twice(tid: u16) -> bool {
    runq_holders(tid).count_ones() > 1
}

/// True when CPU `cpu` has anything it could run, its own queue or another's.
///
/// Lock must be held.
fn runq_has_runnable_for(sg: &mut SchedGuard, cpu: usize) -> bool {
    if runq_peek_for(sg, cpu).is_some() {
        return true;
    }
    if sched_cpus() <= 1 {
        return false;
    }
    (0..sched_cpus())
        .any(|other| other != cpu && cpu_schedules(other) && rq_runnable_count(sg, other, cpu) > 0)
}

// ── Tick accounting ────────────────────────────────────────────────────────

/// The timer tick counter of this CPU (200 µs per tick).
///
/// Per-CPU, because that is what it is: the LAPIC timer is local to the CPU
/// that armed it, so two CPUs' counters advance independently and are not
/// comparable. A deadline computed from one CPU's `tick_now` and tested
/// against another's would mean nothing, which is why every deadline in the
/// kernel is a duration added at the point of use rather than an absolute
/// instant passed between CPUs.
pub fn tick_now() -> u64 {
    percpu::current().ticks()
}

/// Bill the ticks the current thread has consumed since it was scheduled in.
///
/// Lock must be held: it is called from [`finish_thread`], which is inside the
/// scheduler's critical section.
fn bill_ticks(sg: &mut SchedGuard, tid: u16) -> u64 {
    let now = tick_now();
    let t = &mut threads(sg)[tid as usize];
    let used = now.wrapping_sub(t.start_tick);
    t.ticks = t.ticks.saturating_add(used);
    t.start_tick = now;
    used
}

// ── §3: involuntary preemption ─────────────────────────────────────────────

/// The exit code a preemption switch hands to [`arch::resume_kernel`].
///
/// Nothing reads it today — `run_thread` ignores the code its entry call
/// returns — but it makes the switch visible in a trace, and it costs nothing.
pub const PREEMPT_EXIT_CODE: u64 = 3;

/// [`ThreadState`] as the scheduler model sees it.
///
/// The two enums are deliberately distinct: `sched_model` is compiled on the
/// host with no `crate::` dependencies, so it cannot name this module's type.
/// The conversion is total and the variants are identical, which is why it is
/// a `From` rather than a fallible mapping.
impl From<ThreadState> for sched_model::ThreadState {
    fn from(s: ThreadState) -> Self {
        match s {
            ThreadState::Runnable => sched_model::ThreadState::Runnable,
            ThreadState::Running => sched_model::ThreadState::Running,
            ThreadState::Blocked => sched_model::ThreadState::Blocked,
            ThreadState::Sleeping => sched_model::ThreadState::Sleeping,
            ThreadState::Terminated => sched_model::ThreadState::Terminated,
            ThreadState::Faulted => sched_model::ThreadState::Faulted,
        }
    }
}

/// The scheduler's half of a timer delivery: decide whether to switch, and if
/// so do it.
///
/// Called from `apic_irq_dispatch` **after** the EOI, on the timer vector
/// only, with the frame the IRQ stub pushed. Either it returns normally
/// (no switch: a guard said no, or the switch was deferred) or it does not
/// return at all.
///
/// # Why the switch is not a return
///
/// Leaving the IRQ the ordinary way would `iretq` back into the thread we
/// just decided to take the CPU from. So a switch instead resumes the
/// *scheduler loop*: [`Sched::ctx`] holds the nonvolatile state the loop's
/// own entry call saved, and `arch::resume_kernel` restores it and jumps to
/// the instruction after that call — which is `run_thread` proceeding to
/// [`finish_thread`]. The interrupt stack is simply abandoned, which is sound
/// precisely because the EOI has already been written and nothing below IST1
/// belongs to this delivery.
///
/// From the scheduler's point of view a preemption is therefore
/// indistinguishable from a yield: same exit, same billing, same re-queue at
/// the back of the FIFO. The only difference is *which* frame was saved, and
/// that is what lets the thread resume mid-instruction later.
///
/// # Safety
///
/// `frame` must be the live IRQ frame, and this must be called from the timer
/// IRQ with interrupts disabled (the gate guarantees the second).
pub fn irq_preempt(frame: &crate::arch::x86_64::apic::IrqFrame) {
    let cpu = percpu::current();
    let from_user = frame.from_user();
    let in_syscall = cpu.in_syscall();
    let current = sched().current;

    let (state, start_tick, higher_class_ready, held, charge_due) = if current == IDLE_TID {
        (None, 0, false, false, false)
    } else {
        let mut sg = lock_sched();
        let (state, start_tick, cur_class, held) = {
            let t = &threads(&mut sg)[current as usize];
            // Record *before* deciding, from this one read, so the bucket totals can
            // be checked against the invariant counter rather than recomputed from a
            // second look that might see something else.
            if !t.present {
                irq_saw(IRQ_SAW_ABSENT);
            } else if t.state != ThreadState::Running {
                irq_saw(t.state as usize);
            }
            // An absent slot has no state to report, and the model treats "no
            // state" as "do not switch" — it never sees a thread it cannot name.
            // Whether that never is true is now measured, not assumed: see
            // `IRQ_SAW_ABSENT`.
            let state = t.present.then(|| t.state.into());
            (
                state,
                t.start_tick,
                t.sched_class,
                t.present && t.resident_hold_cpu as usize == this_cpu(),
            )
        };
        let higher_class_ready =
            if from_user && !in_syscall && matches!(state, Some(sched_model::ThreadState::Running))
            {
                expire_higher_class_sleepers(&mut sg, cur_class);
                let highest_ready = highest_runnable_class_for(&mut sg, this_cpu());
                sched_model::class_preempt_needed(cur_class, highest_ready)
            } else {
                false
            };
        (state, start_tick, higher_class_ready, held, cpu_charge_due(&mut sg, current))
    };
    // What it means for an interrupt to see a *stable* scheduler: the thread
    // named by `current` is either Running, or it is not a thread this CPU may
    // switch away from. Anything else — a slot that is mid-block, mid-sleep or
    // mid-exit — is a partially updated state, and the only correct response
    // is to refuse and count it, which is exactly what the model's guard
    // decides below. The counter is what makes that refusal observable.
    if let Some(state) = state {
        if !matches!(state, sched_model::ThreadState::Running) {
            invariant_hit(Invariant::IrqSawTransientState);
        }
    }

    // Test-only residency hold (see [`set_resident_hold`]): the thread whose
    // user mapping a shootdown test is about to demote must not be switched
    // off its CPU. A preemption runs `finish_thread`, which reloads the kernel
    // CR3 and so *leaves* the space — a legitimate departure that discharges
    // the shootdown obligation, but exactly what would make the revoke test
    // prove nothing. Only the timer is refused here: the shootdown IPI still
    // lands and is acked on this CPU.
    if held {
        return;
    }

    let now = tick_now();
    match sched_model::preemption_decision_with_class(
        in_syscall,
        from_user,
        current,
        state,
        start_tick,
        now,
        higher_class_ready || charge_due,
    ) {
        Ok(()) => {}
        Err(sched_model::PreemptBlock::InSyscallWindow) => {
            // The only deferral: the thread owes a switch, but the frame we
            // can see is not the frame that would be resumed. Record it and
            // let the syscall epilogue settle the debt.
            cpu.defer_preemption();
            sched().deferred_preemptions = sched().deferred_preemptions.saturating_add(1);
            return;
        }
        Err(_) => return,
    }
    let early_priority_preempt = higher_class_ready && !sched_model::slice_expired(start_tick, now);

    // What a switch with nothing to switch to costs, and the cases where
    // leaving a lone resident thread is still required:
    // 1. A remote kill (`t.kill_requested`).
    // 2. Affinity disallowed (`!cpu_allowed(t.affinity, this_cpu())`) or CPU
    //    now isolated from this thread's class (`!cpu_admits_class(...)`).
    // Otherwise only switch if there is runnable work of at least the current
    // thread's class (`switch_worthwhile`).
    let (peer_or_higher, must_leave) = {
        let mut sg = lock_sched();
        let (cur_class, must_leave) = {
            let t = &threads(&mut sg)[current as usize];
            let cur_class = t.sched_class;
            let must_leave = t.kill_requested || charge_due
                || !cpu_allowed(t.affinity, this_cpu())
                || !sched_model::cpu_admits_class(
                    t.affinity,
                    this_cpu(),
                    cur_class,
                    rt_isolated_cpus(),
                );
            (cur_class, must_leave)
        };
        let highest = highest_runnable_class_for(&mut sg, this_cpu());
        let peer_or_higher = highest.is_some_and(|c| (c as u8) >= (cur_class as u8));
        (peer_or_higher, must_leave)
    };
    if !sched_model::switch_worthwhile(peer_or_higher, must_leave) {
        return;
    }
    let demanded = percpu::current().take_reschedule();
    // Counted here, not where the request is read: this is a counter of
    // switches actually *taken on request*, so a test asserting it as
    // cross-CPU evidence cannot be satisfied by a request that was raised and
    // then refused. (Counting at the read made the negative control pass with
    // the guard still in place, which is exactly the false negative this
    // placement is here to prevent.)
    if demanded {
        sched().forced_preemptions = sched().forced_preemptions.saturating_add(1);
    }
    if early_priority_preempt {
        sched().priority_preemptions = sched().priority_preemptions.saturating_add(1);
    }

    // `as_trap_frame` is sound here: `from_user` is true, so the CPU pushed
    // all five IRET qwords, including the RSP/SS the shorter frame omits.
    let saved = frame.as_trap_frame().to_thread_frame();
    if !canonical_user(saved.rip) || !canonical_user(saved.user_rsp) {
        // Refuse to save a resume state the thread controls. Nothing has been
        // modified yet, so returning is safe: the thread just keeps the CPU
        // for another slice.
        crate::kprintln!(
            "sched: refusing to preempt tid={current} into a non-canonical frame \
             rip=0x{:x} rsp=0x{:x}",
            saved.rip,
            saved.user_rsp
        );
        return;
    }

    {
        let mut sg = lock_sched();
        let t = &mut threads(&mut sg)[current as usize];
        t.frame = saved;
        // The IRQ frame's RFLAGS are the thread's, captured by the CPU. They
        // are sanitized exactly as the syscall epilogue sanitizes them, so
        // both resume paths agree on what userspace may not set.
        t.frame.rflags &= sched_model::RFLAGS_SANITIZE_MASK;
        save_fpu_masked(&mut t.fpu);
        t.has_ctx = true;
        t.preemptions = t.preemptions.saturating_add(1);
        // The state stays `Running`: `finish_thread` is what turns that into
        // `Runnable` and pushes it to the back of the runqueue, so a
        // preemption is billed and re-queued by the same code as a yield.
        // `preemptions` is the slot's only two-writer counter, so its twin is
        // billed in this critical section rather than after it.
        sched().preemptions = sched().preemptions.saturating_add(1);
    }

    // Never returns: this unwinds the whole interrupt path and resumes the
    // scheduler loop inside `run_thread`.
    arch::resume_kernel(&sched().ctx, PREEMPT_EXIT_CODE)
}

/// True when the thread currently on this CPU still owes a deferred switch.
///
/// A deferral is recorded by the timer IRQ but can go stale before the
/// epilogue runs: the thread may have blocked, slept or exited inside the
/// very syscall that is returning, and then there is nothing to switch away
/// from. The model owns that predicate, so it is asked rather than re-derived
/// here.
///
/// This is checked *before* the request is consumed, so a stale one is
/// discharged without ever touching the thread's frame.
pub fn deferred_preemption_owed() -> bool {
    let mut sg = lock_sched();
    let tid = sched().current;
    if tid == IDLE_TID {
        return false;
    }
    // Same test `irq_preempt` makes: a slot that holds no thread has no state
    // to report, and the model reads `None` as "nothing to switch away from".
    // Asking it here rather than in the model keeps one definition of what a
    // live current thread is.
    let t = &threads(&mut sg)[tid as usize];
    if t.present && t.resident_hold_cpu as usize == this_cpu() {
        // A held thread is resident on this CPU by design (see
        // [`set_resident_hold`]): switching away here would leave the space
        // just as a direct switch would.
        return false;
    }
    let state = t.present.then(|| t.state.into());
    sched_model::deferred_switch_allowed(true, tid, state)
}

/// Arm or disarm the test-only residency hold for the thread owning `pid`.
///
/// `Some(cpu)` refuses timer preemption of that thread while it runs on `cpu`,
/// keeping its real user CR3 loaded there. `None` disarms. Returns false when
/// `pid` has no thread.
///
/// While held, the thread is never switched off that CPU by the timer —
/// neither directly (`irq_preempt`) nor through the deferred path at a syscall
/// exit ([`deferred_preemption_owed`]). That is what lets
/// `multicore_test::test_tlb_revoke_fault` make a `RevokeWrite` shootdown
/// deterministic: the target cannot disappear between the test's residency
/// sample and the shootdown's target snapshot.
///
/// It is armed immediately after the thread is spawned and before the test
/// samples residency, so no timer decision on that CPU can already be in
/// flight: a decision needs the thread to have held the CPU for a whole slice
/// (or a higher-class thread to have become ready there), which cannot have
/// happened in the microseconds since it was queued. Both the arm and every
/// decision read the flag under the scheduler lock.
///
/// This deliberately does **not** touch the IPI path. A held CPU still takes
/// the shootdown interrupt and still acknowledges it, so `Complete` remains a
/// statement about a real remote flush on a real mapping — the property the
/// test exists to prove. Blocking the *scheduler* only keeps the thread on the
/// CPU; it does not simulate, skip or short-circuit the flush.
///
/// Diagnostic only: no production path arms it, and [`alloc_tid`] clears it
/// when a slot is reused.
pub fn set_resident_hold(pid: u16, cpu: Option<usize>) -> bool {
    let mut sg = lock_sched();
    if cpu.is_some() && table(&mut sg).get(pid as usize).is_some_and(|p| p.cpu_budget.is_some()) {
        return false;
    }
    // Stage E4b: every thread of the process, not only the first found. An
    // invalid CPU is refused before any thread is touched, as before.
    let hold = match cpu {
        Some(c) if c < NO_CPU as usize => c as u16,
        Some(_) => return false,
        None => NO_CPU,
    };
    let mut found = false;
    for t in threads(&mut sg).iter_mut().skip(1) {
        if t.present && t.pid == pid {
            t.resident_hold_cpu = hold;
            found = true;
        }
    }
    found
}

/// Whether `pid`'s thread is currently held resident on `cpu`.
pub fn resident_hold(pid: u16, cpu: usize) -> bool {
    let mut sg = lock_sched();
    threads(&mut sg)
        .iter()
        .any(|t| t.present && t.pid == pid && t.resident_hold_cpu as usize == cpu)
}

/// Honour a preemption that was deferred out of the syscall window.
///
/// Called by the syscall dispatcher just before it would return to userspace,
/// once [`deferred_preemption_owed`] has confirmed the debt is still owed.
/// `ret_rax` is the value the syscall is about to return, and it has to be
/// preserved: from the thread's point of view the syscall completed normally
/// and it simply gets the CPU back later. This is the same thing
/// [`sched_yield`] does, with one difference — a yield's return value is 0,
/// whereas here it is whatever the syscall returned.
///
/// Never returns.
pub fn preempt_at_syscall_exit(frame: &syscall::SyscallFrame, ret_rax: u64) -> ! {
    let tid = sched().current;
    save_syscall_frame(tid, frame, ret_rax);
    {
        let mut sg = lock_sched();
        let t = &mut threads(&mut sg)[tid as usize];
        t.preemptions = t.preemptions.saturating_add(1);
        if !t.state.is_dead() {
            t.state = ThreadState::Runnable;
        }
        // Billed inside the guard, as in `irq_preempt`: the guard is dropped
        // before `return_to_scheduler`, which must not run holding the lock.
        sched().preemptions = sched().preemptions.saturating_add(1);
    }
    return_to_scheduler();
}

// ── Sleep / wake queues ────────────────────────────────────────────────────

/// Move every sleeper whose deadline has passed back onto a runqueue.
///
/// Lock must be held: it pushes.
///
/// A sleeper does not necessarily wake on the CPU that timed it out — its
/// deadline is in global ticks and its queue is wherever placement puts it — so
/// every wake here goes through [`place_and_notify`].
fn expire_sleepers(sg: &mut SchedGuard) {
    expire_sleepers_min(sg, None);
}

/// Wake expired sleepers whose [`SchedClass`] strictly exceeds `min_exclusive`
/// so higher-class threads preempt lower-class threads without waiting a slice.
fn expire_higher_class_sleepers(sg: &mut SchedGuard, min_exclusive: sched_model::SchedClass) {
    expire_sleepers_min(sg, Some(min_exclusive));
}

fn expire_sleepers_min(sg: &mut SchedGuard, min_exclusive: Option<sched_model::SchedClass>) {
    let now = tick_now();
    let n_cpus = sched_cpus();
    for tid in 1..MAX_THREADS {
        let expired = {
            let t = &threads(sg)[tid];
            if !t.present || t.state != ThreadState::Sleeping || t.run_cpu != NO_CPU {
                false
            } else {
                let clock_now = if (t.last_cpu as usize) < n_cpus {
                    percpu::cpu_slot(t.last_cpu as usize).ticks()
                } else {
                    now
                };
                clock_now >= t.wake_tick
                    && min_exclusive.is_none_or(|m| (t.sched_class as u8) > (m as u8))
            }
        };
        if !expired {
            continue;
        }
        {
            let t = &mut threads(sg)[tid];
            t.state = ThreadState::Runnable;
            t.wake_tick = 0;
        }
        sched().wakeups = sched().wakeups.saturating_add(1);
        place_and_notify(sg, tid as u16);
    }
}

/// Move every `Blocked` thread whose recv deadline has passed back onto a
/// runqueue, marked as timed out rather than delivered.
///
/// Lock must be held: it pushes. Called alongside [`expire_sleepers`] from
/// every site that drains the tick queue, so a deadline is bounded by the
/// same timer granularity a sleep is.
///
/// A thread here is, by definition, still `Blocked` -- if a send had already
/// reached it, `wake_object` would have moved it to `Runnable` and cleared
/// `blocked_on`, which is exactly why this function's match on `blocked_on`
/// and `wake_object`'s match on the same field, both taken under
/// `lock_sched`, can never both fire for the same thread: whichever runs
/// first clears the field the other one matches on.
fn expire_recv_deadlines(sg: &mut SchedGuard) {
    let now = tick_now();
    let n_cpus = sched_cpus();
    let now_ms = crate::syscall::clock_ms_now();
    for tid in 1..MAX_THREADS {
        let waitq_expired = {
            let t = &threads(sg)[tid];
            t.present
                && t.state == ThreadState::Blocked
                && t.run_cpu == NO_CPU
                && t.waitq_active
                && t.waitq_deadline_ms != 0
                && now_ms >= t.waitq_deadline_ms
        };
        if waitq_expired {
            {
                let t = &mut threads(sg)[tid];
                t.state = ThreadState::Runnable;
                t.waitq_active = false;
                t.waitq_deadline_ms = 0;
                t.waitq_has_result = true;
                t.waitq_result = crate::waitq_model::WAIT_TIMED_OUT;
                t.waitq_cleanup = Some((t.waitq_bucket, t.waitq_gen));
            }
            sched().wakeups = sched().wakeups.saturating_add(1);
            sched().timeouts += 1;
            place_and_notify(sg, tid as u16);
            continue;
        }
        let expired = {
            let t = &threads(sg)[tid];
            if !t.present
                || t.state != ThreadState::Blocked
                || t.run_cpu != NO_CPU
                || t.recv_deadline == 0
            {
                false
            } else {
                let clock_now = if (t.last_cpu as usize) < n_cpus {
                    percpu::cpu_slot(t.last_cpu as usize).ticks()
                } else {
                    now
                };
                clock_now >= t.recv_deadline
            }
        };
        if !expired {
            continue;
        }
        let object = threads(sg)[tid].blocked_on;
        {
            let t = &mut threads(sg)[tid];
            t.state = ThreadState::Runnable;
            t.blocked_on = 0;
            t.recv_deadline = 0;
            t.has_pending = true;
            t.pending_len = IPC_RECV_TIMED_OUT_LEN;
        }
        sched().wakeups = sched().wakeups.saturating_add(1);
        sched().timeouts += 1;
        place_and_notify(sg, tid as u16);
        // A parked receiver holds a waiter reference, taken by `sched_block_on`'s
        // conversion of its operation, and this is an exit from that park. Left
        // here, the port keeps a waiter no thread is waiting on, `settle` never
        // reclaims it, and the id never returns to the free list.
        crate::ipc::port_release_waiter(object);
    }
}

/// Cancel `tid`'s outstanding recv wait, if it has one.
///
/// Kernel-internal primitive, not a syscall: a thread that is genuinely
/// `Blocked` is not executing any code and so cannot call a syscall on
/// itself, and this codebase has no existing cross-process authorization
/// model to extend for a new public cancel-someone-else syscall (`kill`
/// itself is a privileged shell/test operation, not a userspace syscall --
/// see `kernel/src/shell.rs`'s `"kill"` command and `proc::kill`). Adding one
/// here would be new ABI surface this mission's brief asks to propose before
/// building, not silently invent. This primitive is what such a syscall
/// would eventually call; it is exercised directly, the same way `kill` is.
///
/// Uses the identical wake-timeout encoding [`expire_recv_deadlines`] does,
/// under the same lock, so it composes with a real send and a real timeout
/// exactly as they compose with each other: whichever of the three touches
/// `blocked_on` first wins, and the other two find nothing to do.
///
/// Returns `false` if `tid` was not waiting on anything (already delivered,
/// already timed out, already dead, or never blocked).
pub fn cancel_recv(tid: u16) -> bool {
    if (tid as usize) >= MAX_THREADS {
        return false;
    }
    let mut sg = lock_sched();
    let t = &mut threads(&mut sg)[tid as usize];
    if !t.present || t.state.is_dead() || t.blocked_on == 0 {
        return false;
    }
    let was_blocked = t.state == ThreadState::Blocked;
    let object = t.blocked_on;
    t.blocked_on = 0;
    t.recv_deadline = 0;
    t.has_pending = true;
    t.pending_len = IPC_RECV_TIMED_OUT_LEN;
    if was_blocked {
        t.state = ThreadState::Runnable;
    }
    sched().wakeups = sched().wakeups.saturating_add(1);
    if was_blocked {
        place_and_notify(&mut sg, tid);
        // The same exit-from-park release `expire_recv_deadlines` and the wake
        // paths do. Only a `Blocked` thread holds a waiter: the reference is
        // taken by `sched_block_on`'s pinned arm, which sets this state and the
        // wait key together, so releasing on the non-Blocked shape would give
        // back a reference some other parked thread holds.
        crate::ipc::port_release_waiter(object);
    }
    true
}

/// Put a now-runnable thread on a runqueue and get the owning CPU's attention
/// if it is not this one.
///
/// Lock must be held: it pushes.
///
/// The IPI is sent only when the target is idle. A CPU that is running a thread
/// reaches a scheduling point on its own — the timer guarantees one — and an
/// idle CPU is the only case where nothing else will ever look again: it is
/// spinning on `pause`, or in `hlt`, and only an interrupt brings it back.
///
/// That is the whole lost-wakeup story for cross-CPU wakeups, and it is why the
/// idle case is the only one that needs the interrupt.
fn place_and_notify(sg: &mut SchedGuard, tid: u16) {
    runq_push(sg, tid);
    notify_target_cpu(sg, tid);
}

/// Send a reschedule IPI when `tid` landed on another CPU that is either idle
/// or currently running a strictly lower [`SchedClass`].
fn notify_target_cpu(sg: &mut SchedGuard, tid: u16) {
    let (target, woken_class) = {
        let t = &threads(sg)[tid as usize];
        (t.assigned_cpu as usize, t.sched_class)
    };
    let me = this_cpu();
    if target == me || target >= sched_cpus() {
        return;
    }
    // SAFETY: lock held; each borrow ends before the next begins.
    let target_cur = unsafe { rq(target) }.current;
    let idle = target_cur == IDLE_TID;
    let preempt_lower = !idle
        && (target_cur as usize) < MAX_THREADS
        && threads(sg)[target_cur as usize].present
        && (woken_class as u8) > (threads(sg)[target_cur as usize].sched_class as u8);
    unsafe { rq(me) }.remote_wakeups = unsafe { rq(me) }.remote_wakeups.saturating_add(1);
    if idle || preempt_lower {
        unsafe { rq(me) }.resched_sent = unsafe { rq(me) }.resched_sent.saturating_add(1);
        crate::arch::x86_64::smp::reschedule(target);
    }
}

/// The close path's wake form, for a caller that already holds the lock.
///
/// The split exists so `port_close` can wake every waiter *and* reclaim the
/// queue in one critical section. Doing it as two locked regions left a window
/// in which a receiver that parked between them was counted by neither: the
/// wake had already walked the wait list, and the reclaim then destroyed the
/// queue out from under a thread that was about to block on it. One section
/// closes that window, and the price is that the wake is now a locked
/// primitive — which is why the `place_and_notify` IPI inside it is the only
/// thing that must not be deferred, and it is not.
pub(crate) fn wake_object_port_closed_locked(sg: &mut SchedGuard, object: u64) {
    for tid in 1..MAX_THREADS {
        let matches_now = {
            let t = &threads(sg)[tid];
            t.present && t.state == ThreadState::Blocked && t.blocked_on == object
        };
        if !matches_now {
            continue;
        }
        {
            let t = &mut threads(sg)[tid];
            // `has_pending` with `pending_len = 0`, not `recv_rejected` with
            // `has_pending = false`: `deliver_pending` returns at the first
            // check, so a verdict encoded on a thread it considers to have
            // nothing pending is never read — `save_syscall_frame` has already
            // preloaded RAX = 0 and the receiver would mistake a close for a
            // successful empty receive. This routes the wake to the `n == 0`
            // branch instead, which is the shipped close verdict.
            t.has_pending = true;
            t.pending_len = 0;
            t.recv_rejected = false;
            t.blocked_on = 0;
            t.recv_deadline = 0;
            t.wakeups = t.wakeups.saturating_add(1);
            t.state = ThreadState::Runnable;
            sched().wakeups = sched().wakeups.saturating_add(1);
        }
        place_and_notify(sg, tid as u16);
        // Give up the port's waiter reference *before* the caller reclaims.
        //
        // Underflow rather than wrap: the thread is no longer blocked, so if the
        // count were already zero the accounting was wrong before this line and
        // silently wrapping it would hide that. Saturating to zero keeps the
        // decision (reclaim or not) correct even when the count was wrong.
        crate::ipc::port_release_waiter(object);
    }
}

/// The queue-side wake form, for a caller that already holds the lock.
///
/// See [`Self::wake_object_port_closed_locked`] for why the locked form exists.
/// The waiter release is the other half of the reason: a woken thread is no
/// longer parked, so its reference must go back, or the port can never be
/// reclaimed and a receiver that has already been handed its message still
/// pins the queue for the rest of the boot.
pub(crate) fn wake_object_locked(
    sg: &mut SchedGuard,
    object: u64,
    sender: u64,
    data: &[u8],
) -> bool {
    for tid in 1..MAX_THREADS {
        let matches_now = {
            let t = &threads(sg)[tid];
            // `blocked_on` is written only when `sched_block_on` parks a thread
            // and cleared on every exit from the parked state — delivery,
            // deadline, cancellation, close, teardown. So "registered on this
            // object" and "in Blocked" are the same fact, and matching on the
            // state is what licenses the unconditional `port_release_waiter`
            // below: a thread this branch finds is a thread holding exactly one
            // waiter reference. The wider "present and not dead" match this body
            // inherited would also fire on a thread that had already left the
            // park, and that release would take the port's count below zero.
            t.present && t.state == ThreadState::Blocked && t.blocked_on == object
        };
        if !matches_now {
            continue;
        }
        // Decided before the write borrow, because the return value has to agree
        // with whichever arm ran: `true` means the message moved into this
        // thread's pending slot, `false` means it stayed on the queue for
        // `port_send` to push.
        let fits = data.len() <= threads(sg)[tid].recv_len;
        {
            let t = &mut threads(sg)[tid];
            if !fits {
                // The message does not fit the buffer this thread parked with.
                // `ipc_recv` on the *polling* path refuses such a message rather
                // than handing back a truncated one — `n` is a length either
                // way, so a caller cannot tell "the whole message" from "the
                // front of it". The blocked path has to give the same answer.
                //
                // The receiver is woken with RAX = -1, and this returns false:
                // the hand-off did *not* happen, so `port_send` queues the
                // message normally and nothing is lost. The woken thread is not
                // left parked on a buffer that can never hold what is coming.
                //
                // It is the *first* parked waiter that gets the error, not
                // necessarily the first that could fit — choosing among waiters
                // is part of the Gate 6 queue model, and every program here has
                // one thread each, so there is nothing to choose between yet.
                //
                // `has_pending` has to be set for the verdict to be seen at all:
                // `deliver_pending` returns before it ever reads `recv_rejected`
                // on a thread it considers to have nothing pending.
                t.has_pending = true;
                t.pending_len = 0;
                t.recv_rejected = true;
                t.blocked_on = 0;
                t.recv_deadline = 0;
                t.wakeups = t.wakeups.saturating_add(1);
                t.state = ThreadState::Runnable;
            } else {
                let n = data.len().min(t.pending_msg.len());
                t.pending_msg[..n].copy_from_slice(&data[..n]);
                t.pending_len = n;
                t.pending_sender = sender;
                t.has_pending = true;
                t.recv_rejected = false;
                t.blocked_on = 0;
                // A live deadline this delivery beat is now moot. Not clearing it
                // would be harmless (`sched_block_on` overwrites it on the next
                // wait, and `expire_recv_deadlines` only ever matches Blocked
                // state, which this thread is leaving), but leaving a stale
                // absolute tick value on a thread that is not waiting on anything
                // is exactly the kind of leftover state that makes the next
                // reader re-derive this same reasoning from scratch.
                t.recv_deadline = 0;
                t.wakeups = t.wakeups.saturating_add(1);
                t.state = ThreadState::Runnable;
            }
            sched().wakeups = sched().wakeups.saturating_add(1);
        }
        place_and_notify(sg, tid as u16);
        // Either arm leaves the thread unparked, so its waiter reference goes
        // back: after a delivery because the message is now the thread's, and
        // after a refusal because the receiver is collecting an error rather
        // than waiting for the queue to shrink. Releasing after the hand-off is
        // what makes "delivered, then unpinned" the order rather than the
        // reverse.
        crate::ipc::port_release_waiter(object);
        return fits;
    }
    false
}

fn blocked_threads_locked(sg: &mut SchedGuard) -> usize {
    threads(sg)
        .iter()
        .filter(|t| t.present && t.state == ThreadState::Blocked)
        .count()
}

/// Number of threads currently blocked on a wait object.
pub fn blocked_threads() -> usize {
    let mut sg = lock_sched();
    blocked_threads_locked(&mut sg)
}

// ── Current-thread bookkeeping ─────────────────────────────────────────────

/// Make `tid` the executing CPU's current thread. Lock must be held.
fn set_current(sg: &mut SchedGuard, tid: u16) {
    sched().current = tid;
    percpu::current_mut().current_thread = Some(thread_id_pack_locked(sg, tid));
}

/// Record that the executing CPU has nothing resident. Lock must be held.
fn set_current_idle() {
    sched().current = IDLE_TID;
    percpu::current_mut().current_thread = None;
}

// ── Saving the syscall frame ───────────────────────────────────────────────

/// Bits the syscall epilogue strips out of a user-supplied RFLAGS before
/// returning to Ring 3: IOPL (13:12), NT (14) and RF (16).
const RFLAGS_SANITIZE_MASK: u64 = !0x1_7000u64;

/// True for an address the syscall epilogue would accept as a Ring-3 return
/// target: bits 63:47 clear (4-level paging canonical userspace).
fn canonical_user(addr: u64) -> bool {
    addr >> 47 == 0
}

/// Save this CPU's live FPU/SSE state with interrupts masked, as
/// [`crate::arch::x86_64::fpu::save`] requires.
///
/// The mask is taken here, not assumed from `lock_sched`'s IRQ-safe guard, so
/// the contract is local to the call: a later refactor that moves a save out of
/// the scheduler critical section cannot silently drop it. The previous IF
/// state is restored, which inside the guard is already clear, so this is a
/// nested mask/restore and never re-enables interrupts while `sched.runq` is
/// held.
fn save_fpu_masked(area: &mut crate::fpu_model::FpuSaveArea) {
    let flags = crate::arch::x86_64::smp::flags_and_cli();
    crate::arch::x86_64::fpu::save(area);
    crate::arch::x86_64::smp::restore_flags(flags);
}

/// Load `base` into `IA32_FS_BASE` (MSR 0xC000_0100). `wrmsr` raises #GP on a
/// non-canonical value, so anything but a canonical user address (or 0) is
/// refused unwritten. The kernel never uses FS and never sets CR4.FSGSBASE,
/// so the base is not saved at switch-out: the saved `Thread::fs_base` is the
/// truth, and a user `mov fs` that resets the live base lasts only until the
/// next switch-in.
fn write_fs_base(base: u64) -> bool {
    const IA32_FS_BASE: u32 = 0xC000_0100;
    if !canonical_user(base) {
        return false;
    }
    // SAFETY: a canonical value in an architectural MSR the kernel itself
    // never reads through; no memory is touched.
    unsafe {
        core::arch::asm!(
            "wrmsr",
            in("ecx") IA32_FS_BASE,
            in("eax") base as u32,
            in("edx") (base >> 32) as u32,
            options(nomem, nostack, preserves_flags)
        );
    }
    true
}

/// SET_TLS (46): make `base` the FS base of the thread running on this CPU.
/// It is saved in the thread's control block, which [`run_thread`] loads at
/// every switch-in, and loaded now for the return to user mode. Refused,
/// with nothing changed, unless `base` is 0 or a canonical user address and
/// the caller is a live thread. The scheduler lock is held.
pub(crate) fn set_current_fs_base_locked(sg: &mut SchedGuard, base: u64) -> bool {
    if !canonical_user(base) {
        return false;
    }
    let Some(packed) = percpu::current().current_thread else { return false };
    let Ok(tid) = resolve_thread_locked(sg, packed) else { return false };
    threads(sg)[tid as usize].fs_base = base;
    write_fs_base(base)
}

/// Copy the live syscall frame into the current thread's [`ThreadFrame`].
///
/// `ret_rax` is the value the thread will see in RAX when it is resumed: the
/// syscall's return value. It is stored in the frame rather than passed
/// through, because the thread is not resumed by this call — the scheduler
/// resumes it, possibly much later, possibly after other threads ran.
///
/// The frame is checked exactly the way the syscall epilogue checks it: a
/// non-canonical or kernel-space resume RIP/RSP is refused and the thread is
/// terminated instead of being resumed into a state it controls.
fn save_syscall_frame(tid: u16, f: &syscall::SyscallFrame, ret_rax: u64) {
    let user_rsp = percpu::current().user_rsp;
    let (rip, rsp) = {
        let mut sg = lock_sched();
        let t = &mut threads(&mut sg)[tid as usize];
        t.frame.rax = ret_rax;
        t.frame.rcx = f.rcx;
        t.frame.r11 = f.r11;
        t.frame.rdi = f.rdi;
        t.frame.rsi = f.rsi;
        t.frame.rdx = f.rdx;
        t.frame.r10 = f.r10;
        t.frame.r8 = f.r8;
        t.frame.r9 = f.r9;
        t.frame.rbx = f.rbx;
        t.frame.rbp = f.rbp;
        t.frame.r12 = f.r12;
        t.frame.r13 = f.r13;
        t.frame.r14 = f.r14;
        t.frame.r15 = f.r15;

        // SYSCALL put the user RIP in RCX and the user RFLAGS in R11; those
        // two become the IRET frame's RIP and RFLAGS, so resuming through
        // `iretq` is equivalent to the `sysretq` epilogue this path replaces.
        t.frame.rip = f.rcx;
        t.frame.rflags = f.r11 & RFLAGS_SANITIZE_MASK;
        t.frame.user_rsp = user_rsp;
        t.frame.cs = crate::arch::x86_64::gdt::USER_CS as u64;
        t.frame.user_ss = crate::arch::x86_64::gdt::USER_DS as u64;
        save_fpu_masked(&mut t.fpu);
        t.has_ctx = true;
        (t.frame.rip, t.frame.user_rsp)
    };

    if !canonical_user(rip) || !canonical_user(rsp) {
        crate::kprintln!(
            "sched: tid={tid} refusing to save an unsafe frame rip=0x{rip:x} rsp=0x{rsp:x}"
        );
        exit_current(-1i64);
    }
}

// ── Voluntary scheduling points ────────────────────────────────────────────

/// Return to the scheduler loop. Never returns.
///
/// Called with the thread's state already updated (`Runnable`, `Blocked`,
/// `Sleeping`, `Terminated`, `Faulted`): the loop reads that state to decide
/// what to do with it.
fn return_to_scheduler() -> ! {
    // The syscall entry exchanged GS in; the epilogue that would exchange it
    // back is not going to run.
    arch::leave_syscall_window();
    // Restores the scheduler loop's nonvolatile state and jumps to the
    // instruction after the entry's `iretq`. Loads the kernel PML4 on the way,
    // so the loop never runs on a process's page tables.
    arch::resume_kernel(&sched().ctx, 0)
}

/// `SYS_YIELD`: give up the CPU and go to the back of the runqueue.
///
/// Called from the syscall dispatcher with the live syscall frame. Never
/// returns to the caller: the thread resumes later, elsewhere, through
/// [`run_thread`].
pub fn sched_yield(frame: &syscall::SyscallFrame) -> ! {
    crate::lock_src::assert_unlocked_for_sleep("sched_yield");
    let tid = sched().current;
    if tid == IDLE_TID {
        // Nothing to yield to and no frame to save: the idle thread is the
        // scheduler loop itself.
        crate::kprintln!("sched: yield from the idle thread");
        loop {
            arch::halt();
        }
    }
    save_syscall_frame(tid, frame, 0);
    {
        let mut sg = lock_sched();
        let t = &mut threads(&mut sg)[tid as usize];
        t.yields = t.yields.saturating_add(1);
        if !t.state.is_dead() {
            t.state = ThreadState::Runnable;
        }
    }
    return_to_scheduler();
}

/// `SYS_SLEEP`: park until `ticks` timer ticks have passed.
pub fn sched_sleep(ticks: u64, frame: &syscall::SyscallFrame) -> ! {
    crate::lock_src::assert_unlocked_for_sleep("sched_sleep");
    let tid = sched().current;
    let deadline = tick_now().saturating_add(ticks.max(1));
    save_syscall_frame(tid, frame, 0);
    {
        let mut sg = lock_sched();
        let t = &mut threads(&mut sg)[tid as usize];
        if !t.state.is_dead() {
            t.state = ThreadState::Sleeping;
            t.wake_tick = deadline;
        }
    }
    return_to_scheduler();
}

/// A real length is `0..=MAX_MSG_SIZE`; this is an out-of-range sentinel a
/// real delivery can never produce (`wake_object` always sets `pending_len =
/// n.min(pending_msg.len())`, so it is bounded by `MAX_MSG_SIZE`). Used to
/// mark a wakeup as "timed out or canceled, no message" without adding a
/// second pending-outcome field to every thread.
pub const IPC_RECV_TIMED_OUT_LEN: usize = usize::MAX;

/// Park the current thread on an IPC wait object until a peer sends to it.
///
/// `buf`/`len` are remembered so the message can be delivered when the thread
/// is next scheduled in (see [`deliver_pending`]).
///
/// # Ordering, which is the whole point of this function
///
/// Publishing `blocked_on` and taking the port's waiter reference happen in
/// **one** critical section, and the waiter reference is taken **first**.
///
/// The previous order was: publish `blocked_on`, drop the lock, *then*
/// register the waiter. That left a window in which this thread was invisible
/// to the registry — it was blocked, but the port did not know — and any CPU
/// taking the last handle reference in that window saw `refs == 0 &&
/// waiters == 0` and reclaimed the queue. The receiver then slept for ever on
/// a queue that no longer existed, and the id it was waiting on was handed to a
/// different port, so a later send to *that* port could wake it with a message
/// belonging to an object it never named.
///
/// Taking the reference first makes the two facts simultaneous: a thread is
/// either not yet committed to parking and the port can be reclaimed (in which
/// case the conversion below fails and the receive is refused), or it is
/// committed and the port is pinned. There is no third state, and no window.
///
/// # The queue re-check, which is the other half of it
///
/// The syscall path looked for a message, found none, and dropped the lock on
/// the way here. A send that landed inside that gap queued its message and then
/// looked for a waiter to wake and found none — `blocked_on` is published
/// below, so this thread was not yet discoverable. Parking now would sleep for
/// ever on a queue that already holds the receiver's own message. Re-checking
/// the queue in *this* critical section closes it: either the sender finds the
/// parked waiter, or this thread finds the queued message, and there is no
/// instant at which both have looked and each missed the other.
pub fn sched_block_on(
    object: u64,
    buf: u64,
    len: usize,
    deadline: u64,
    frame: &syscall::SyscallFrame,
) -> ! {
    crate::lock_src::assert_unlocked_for_sleep("sched_block_on");
    let tid = sched().current;
    save_syscall_frame(tid, frame, 0);
    {
        let mut sg = lock_sched();
        let already_dead = threads(&mut sg)[tid as usize].state.is_dead();
        if already_dead {
            // Killed between resolving authority and parking. The operation
            // reference is still recorded in `held_port` — `terminate` did not
            // take it because at that instant the thread was still runnable —
            // so give it back here rather than parking a dead thread on a queue
            // that nothing will ever wake it from.
            //
            // Without this the thread would convert its reference into a waiter
            // reference *after* being killed: a stranded waiter and a port pinned
            // for the rest of the boot.
            let held = threads(&mut sg)[tid as usize].held_port;
            threads(&mut sg)[tid as usize].held_port = 0;
            if held != 0 {
                crate::ipc::port_end_op(held);
            }
        }
        // The re-check happens before the reference conversion, because taking a
        // message here means *not* parking, and a thread that does not park must
        // not hold a waiter reference: it would pin a queue it is no longer
        // waiting on, and nothing would ever release it.
        let (front, too_large) = if already_dead {
            (None, false)
        } else {
            let front = crate::ipc::port_take_front_if_fits(object, len);
            let too_large =
                front.is_none() && crate::ipc::port_has_messages_locked(&mut sg, object);
            (front, too_large)
        };
        // Convert the caller's operation reference into a waiter reference. The
        // caller resolved this port and is now parking on it, so it must not hold
        // both, and it must not hold neither.
        let pinned = !already_dead
            && front.is_none()
            && !too_large
            && crate::ipc::port_op_becomes_waiter(object).is_ok();
        // An operation that does not become a waiter reference is given back:
        // both of the arms below that find work on the queue resume with a
        // verdict instead of a park. The refused-for-vanished-port arm
        // deliberately does not end its operation, because the conversion failed
        // there precisely when the slot held no operation at all — ending one
        // would decrement the table-wide outstanding count on behalf of a
        // reference some other port is holding.
        if front.is_some() || too_large {
            crate::ipc::port_end_op(object);
        }
        let t = &mut threads(&mut sg)[tid as usize];
        // A refusal belongs to the recv that caused it, not to the thread, so it
        // cannot ride into this block: this is a fresh recv whether or not
        // something was found on the queue.
        t.recv_rejected = false;
        t.recv_buf = buf;
        t.recv_len = len;
        if let Some(msg) = front {
            // Handed to the pending slot exactly the way `wake_object_locked`
            // does it, so `deliver_pending` stays the only place that copies
            // into user memory.
            let n = msg.data.len().min(t.pending_msg.len());
            t.pending_msg[..n].copy_from_slice(&msg.data[..n]);
            t.pending_len = n;
            t.pending_sender = msg.sender_id;
            t.has_pending = true;
            t.blocked_on = 0;
            t.recv_deadline = 0;
            t.held_port = 0;
            t.state = ThreadState::Runnable;
        } else if too_large {
            // The message at the front is bigger than this buffer. It stays on
            // the queue — refusing a receive is not a licence to discard a
            // message — and the caller collects the same error a parked receiver
            // gets when a too-large message reaches it, so "does not fit" has one
            // answer whether or not the receiver happened to be blocked.
            t.has_pending = true;
            t.pending_len = 0;
            t.recv_rejected = true;
            t.blocked_on = 0;
            t.recv_deadline = 0;
            t.held_port = 0;
            t.state = ThreadState::Runnable;
        } else if already_dead {
            // Nothing to do: the thread is dead and stays dead. It must not be
            // made runnable, or a terminated thread would come back.
        } else if pinned {
            // The operation reference is now a waiter reference, so the thread
            // no longer holds an *operation*: clear the record so a later death
            // releases the waiter rather than ending an operation that is gone.
            if t.held_port == object {
                t.held_port = 0;
            }
            t.state = ThreadState::Blocked;
            t.blocked_on = object;
            t.recv_deadline = deadline;
        } else {
            // The port was destroyed between the resolve and here. Refusing is
            // the only safe answer: parking would be a wait on a dead queue, and
            // the thread would never be woken because the wake path *is* the
            // queue. One defined error, the same `-1` a woken-by-refusal waiter
            // gets, so a caller cannot tell a vanished port from a message that
            // would not fit and need not try.
            t.has_pending = true;
            t.pending_len = 0;
            t.recv_rejected = true;
            t.blocked_on = 0;
            t.recv_deadline = 0;
            t.held_port = 0;
            t.state = ThreadState::Runnable;
        }
    }
    return_to_scheduler();
}

// ── Exit / kill ────────────────────────────────────────────────────────────

/// Recover the narrow set of locks that can be safely abandoned when a task
/// exits without unwinding its Rust frames.
///
/// The registry is scanned for this CPU only. A sole, quiescent `heap.alloc`
/// may be released; every other held rank (or console ownership) prints a
/// parseable inventory and panics. This runs before `exit_current` takes
/// `sched.runq`, because scheduler cleanup itself may allocate.
fn prepare_current_for_nonreturning_exit() {
    let cpu = KernelLock::cpu();
    if cpu == NO_CPU {
        crate::kprintln!("[LOCK:ABANDON] cpu=unresolved action=refused");
        panic!("non-returning exit cannot resolve the current CPU");
    }

    let registry = crate::sync_diag::DiagSpinLock::<u8, KernelLock>::registry();
    if registry.overflowed() {
        crate::kprintln!("[LOCK:ABANDON] cpu={cpu} lock=registry action=refused reason=overflow");
        panic!("non-returning exit with an incomplete lock registry");
    }
    let mut held = [""; MAX_TRACKED_LOCKS];
    let mut held_len = 0usize;
    registry.for_each_held_by(cpu, |name, _| {
        if held_len < held.len() {
            held[held_len] = name;
            held_len += 1;
        }
    });
    let console_held = crate::logger::console_held_here();

    match nonreturning_exit_policy(&held[..held_len], console_held) {
        NonreturningExitPolicy::Clear => {}
        NonreturningExitPolicy::ReleaseHeap => {
            // SAFETY: the policy admitted only a sole heap.alloc for this CPU;
            // the heap wrapper proves no mutation is active, and this
            // non-returning exit never resumes the abandoned guard.
            let released = unsafe { crate::mm::heap::release_abandoned_allocator(cpu) };
            match released {
                crate::sync_diag::AbandonedRelease::Released => {
                    crate::kprintln!(
                        "[LOCK:ABANDON] cpu={cpu} lock=heap.alloc rank=4 action=released"
                    );
                    return;
                }
                reason => {
                    crate::kprintln!(
                        "[LOCK:ABANDON] cpu={cpu} lock=heap.alloc rank=4 action=refused reason={reason:?}"
                    );
                    panic!("non-returning exit cannot release heap.alloc safely: {reason:?}");
                }
            }
        }
        NonreturningExitPolicy::Refuse => {
            for &name in &held[..held_len] {
                let rank = rank_of(name).map(u16::from).unwrap_or(u16::MAX);
                crate::kprintln!("[LOCK:ABANDON] cpu={cpu} lock={name} rank={rank} action=refused");
            }
            if console_held {
                crate::kprintln!("[LOCK:ABANDON] cpu={cpu} lock=console rank=5 action=refused");
            }
            panic!(
                "non-returning exit with unsafe held locks on cpu {cpu} ({held_len} registered)"
            );
        }
    }
}

/// Mark the current thread (and its process) exited and return to the
/// scheduler. Never returns.
///
/// Safe from every path that can reach it: the syscall dispatcher, the
/// rejected-return path, and the exception handler — including a fault taken
/// while the kernel dereferences user memory, which is why the previous
/// revision could not simply return an error to the dispatcher.
pub fn exit_current(code: i64) -> ! {
    prepare_current_for_nonreturning_exit();
    let tid = sched().current;
    if tid == IDLE_TID {
        crate::kprintln!("sched: exit_current from the idle thread");
        loop {
            arch::halt();
        }
    }
    let (waitq_cleanup, siblings) = {
        let mut sg = lock_sched();
        let (pid, wq) = {
            let t = &mut threads(&mut sg)[tid as usize];
            // Exit wins over a kill deposited on this thread: clearing it here,
            // in the section that makes the thread dead, is what keeps
            // `finish_thread` from counting this thread a second time.
            t.kill_requested = false;
            t.exit_code = code;
            t.state = if code < 0 {
                ThreadState::Faulted
            } else {
                ThreadState::Terminated
            };
            t.has_pending = false;
            let wq = if t.waitq_active {
                t.waitq_active = false;
                t.waitq_deadline_ms = 0;
                t.waitq_has_result = false;
                Some((t.waitq_bucket, t.waitq_gen))
            } else {
                t.waitq_has_result = false;
                t.waitq_cleanup.take()
            };
            // A thread can exit *while parked* on a port — a fault in the receive
            // path, or a kill that lands between the park and the first run. It is
            // no longer waiting on anything, so it must give the reference back
            // before the key is cleared; clearing first would lose the only record
            // of which port it was on.
            let was_blocked_on = t.blocked_on;
            t.blocked_on = 0;
            t.recv_deadline = 0;
            t.wake_tick = 0;
            // An operation reference outlives the code that took it: this thread can
            // be killed while it sits between resolving authority and finishing the
            // access (the user-buffer copy is a real window), and nothing else would
            // ever give that reference back. Without this the port is pinned for
            // the rest of the boot — a leak that no counter reports and no test
            // observes, because the counts look correct from outside.
            let was_holding = t.held_port;
            t.held_port = 0;
            if was_holding != 0 {
                crate::ipc::ipc_state().end_op(was_holding);
            }
            if was_blocked_on != 0 {
                crate::ipc::port_release_waiter(was_blocked_on);
            }
            (t.pid, wq)
        };
        // Stage E4c2: the process exits with every thread. The caller leaves
        // once; a running process takes this code (a zombie or killed one is
        // not re-stamped), and its thread group is sealed in this section so
        // no member can be added or published after it.
        let generation = {
            let p = &mut table(&mut sg)[pid as usize];
            p.live_threads = p.live_threads.saturating_sub(1);
            if p.state == S_RUNNING {
                p.exit_code = code;
                p.state = S_ZOMBIE;
            }
            p.generation
        };
        crate::thread_kernel::live::kill_process_locked(&mut sg, pid, generation);
        let siblings = end_siblings_locked(&mut sg, pid, tid, code);
        (wq, siblings)
    };
    if let Some((b, g)) = waitq_cleanup {
        crate::waitq::remove_entry(b, tid, g);
    }
    // Sibling waitq entries and reschedule IPIs, outside `sched.runq`.
    siblings.finish();
    return_to_scheduler();
}

/// Stage E4c2: siblings a process exit could not finish under the lock.
/// Their waitq entries are removed and the IPIs sent after `sched.runq` is
/// dropped (`finish`). A process holds at most 8 threads (the main thread
/// and 7 spawned), so at most 7 siblings.
struct SiblingEnd {
    waitq: [(u16, u8, u64); 7],
    len: usize,
    ipi_mask: u32,
    overflow: u16,
}

impl SiblingEnd {
    fn finish(&self) {
        for &(tid, b, g) in &self.waitq[..self.len] {
            crate::waitq::remove_entry(b, tid, g);
        }
        if self.overflow != 0 {
            crate::kprintln!("sched: exit: {} sibling waitq entries over the bound were left", self.overflow);
        }
        for cpu in 0..u32::BITS as usize {
            if self.ipi_mask & (1u32 << cpu) != 0 {
                crate::arch::x86_64::smp::reschedule(cpu);
            }
        }
    }
}

/// Stage E4c2: a thread that is not on any CPU dies where it stands, the way
/// `terminate` kills a non-resident thread: dead with `code`, its two IPC
/// references released, the kill request cleared. Returns its waitq entry,
/// which the caller removes after dropping `sched.runq`. Under `sched.runq`;
/// the caller takes it off the runqueue and counts it out of `live_threads`.
fn kill_thread_now_locked(t: &mut Thread, code: i64) -> Option<(u8, u64)> {
    t.exit_code = code;
    t.state = if code < 0 {
        ThreadState::Faulted
    } else {
        ThreadState::Terminated
    };
    t.has_pending = false;
    let wq = if t.waitq_active {
        t.waitq_active = false;
        t.waitq_deadline_ms = 0;
        t.waitq_has_result = false;
        Some((t.waitq_bucket, t.waitq_gen))
    } else {
        t.waitq_has_result = false;
        t.waitq_cleanup.take()
    };
    // Read each key before clearing it, and release under the same lock that
    // made the thread dead (see `terminate_checked`).
    let was_blocked_on = t.blocked_on;
    t.blocked_on = 0;
    t.recv_deadline = 0;
    t.wake_tick = 0;
    let was_holding = t.held_port;
    t.held_port = 0;
    if was_holding != 0 {
        crate::ipc::port_end_op(was_holding);
    }
    if was_blocked_on != 0 {
        crate::ipc::port_release_waiter(was_blocked_on);
    }
    t.kill_requested = false;
    wq
}

/// Stage E4c2: the process of the exiting thread `tid` is gone, so every
/// other live thread of `pid` goes too. One off every CPU dies here (one
/// `live_threads` decrement each, off the runqueue); one resident on another
/// CPU gets the kill deposited, applied by `finish_thread` on its own CPU.
/// Under `sched.runq`, in the exit's own section.
fn end_siblings_locked(sg: &mut SchedGuard, pid: u16, tid: u16, code: i64) -> SiblingEnd {
    let mut out = SiblingEnd { waitq: [(0, 0, 0); 7], len: 0, ipi_mask: 0, overflow: 0 };
    for s in 1..MAX_THREADS as u16 {
        if s == tid {
            continue;
        }
        let t = &mut threads(sg)[s as usize];
        if !t.present || t.pid != pid || t.state.is_dead() {
            continue;
        }
        if t.run_cpu != NO_CPU {
            t.kill_requested = true;
            t.kill_code = code;
            percpu::cpu_slot(t.run_cpu as usize).request_reschedule();
            if (t.run_cpu as u32) < u32::BITS {
                out.ipi_mask |= 1u32 << t.run_cpu;
            }
            continue;
        }
        let wq = kill_thread_now_locked(t, code);
        runq_take(sg, s);
        let p = &mut table(sg)[pid as usize];
        p.live_threads = p.live_threads.saturating_sub(1);
        release_killed_member_locked(sg, pid, s);
        if let Some((b, g)) = wq {
            if out.len < out.waitq.len() {
                out.waitq[out.len] = (s, b, g);
                out.len += 1;
            } else {
                out.overflow = out.overflow.saturating_add(1);
            }
        }
    }
    out
}

/// Stage E5b (E4c2 review N1): a sibling killed where it stands, off every
/// CPU, never reaches `finish_thread`, so its group member is unbound here,
/// in the kill's own section. The kill sealed the group first, so nothing
/// binds the slot again; the group drains and the reap frees its table slot.
/// Never inlined: a cold path of `exit_current` and `terminate_checked`.
#[inline(never)]
fn release_killed_member_locked(sg: &mut SchedGuard, pid: u16, tid: u16) {
    KILLED_IN_PLACE.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    // Stage E5b-r2 (review 1 NOTE-1, hardening): a stash, should one ever be
    // left on a thread killed where it stands, goes back with the member.
    let t = &mut threads(sg)[tid as usize];
    let (tid_generation, op) = (t.generation, t.exit_group_op.take());
    t.exit_group_id = None;
    let pid_generation = table(sg)[pid as usize].generation;
    crate::thread_kernel::live::release_killed_member_locked(sg, pid, pid_generation, tid, tid_generation, op);
}

/// Stage E4c2: free a thread-table slot. The one place a finished thread's
/// FPU state and FS base are scrubbed; `reap_checked` calls it for every
/// slot of the process and `finish_thread` for a spawned thread that died.
/// Under `sched.runq`: the caller passes the slot borrowed from its guard.
fn clear_thread_slot_locked(t: &mut Thread) {
    t.present = false;
    t.state = ThreadState::Terminated;
    t.has_ctx = false;
    t.fpu.sanitize_zero();
    t.fs_base = 0;
    t.has_pending = false;
    t.waitq_active = false;
    t.waitq_has_result = false;
    t.waitq_cleanup = None;
    t.cr3 = 0;
    t.resident_hold_cpu = NO_CPU;
}

/// Stage E4c2: no thread of `pid` is live (present, this pid, not dead).
fn all_threads_dead_locked(sg: &mut SchedGuard, pid: u16) -> bool {
    !threads(sg).iter().skip(1).any(|t| rules::is_live_thread(t.present, t.pid == pid, t.state.is_dead()))
}

/// Stage E4c1: the current thread leaves; its process stays unless it was
/// the last live thread. Stage E5b: the live thread exit (syscall 44 with
/// other members live) ends here, through `Live::leave_thread`.
///
/// Under one `sched.runq` section: a kill deposited earlier is cleared (exit
/// wins, so `finish_thread` cannot decrement a second time), the thread is
/// marked `Terminated` and gives back its IPC references, and
/// `rules::exit_thread_decision` updates `live_threads` once. Only the last
/// live thread of a running process zombifies it with `code` and seals its
/// thread group (`kill_process_locked`, exactly this pid generation) in the
/// same section; an already zombie or killed process is never re-stamped.
/// The waitq entry, if any, is removed after the lock is dropped.
pub(crate) fn exit_thread_current(code: i64) -> ! {
    prepare_current_for_nonreturning_exit();
    let tid = sched().current;
    if tid == IDLE_TID {
        crate::kprintln!("sched: exit_thread_current from the idle thread");
        loop {
            arch::halt();
        }
    }
    let (waitq_cleanup, invariant) = {
        let mut sg = lock_sched();
        let (pid, wq) = {
            let t = &mut threads(&mut sg)[tid as usize];
            t.kill_requested = false;
            t.exit_code = code;
            t.state = ThreadState::Terminated;
            t.has_pending = false;
            let wq = if t.waitq_active {
                t.waitq_active = false;
                t.waitq_deadline_ms = 0;
                t.waitq_has_result = false;
                Some((t.waitq_bucket, t.waitq_gen))
            } else {
                t.waitq_has_result = false;
                t.waitq_cleanup.take()
            };
            // As in `exit_current`: give back the port wait and the operation
            // reference before the keys are cleared.
            let was_blocked_on = t.blocked_on;
            t.blocked_on = 0;
            t.recv_deadline = 0;
            t.wake_tick = 0;
            let was_holding = t.held_port;
            t.held_port = 0;
            if was_holding != 0 {
                crate::ipc::ipc_state().end_op(was_holding);
            }
            if was_blocked_on != 0 {
                crate::ipc::port_release_waiter(was_blocked_on);
            }
            (t.pid, wq)
        };
        let p = &mut table(&mut sg)[pid as usize];
        let generation = p.generation;
        let (seal, invariant) = match rules::exit_thread_decision(p.live_threads, p.state, code) {
            rules::ProcUpdate::Last { state, code } => {
                p.live_threads = 0;
                p.exit_code = code;
                p.state = state;
                (true, false)
            }
            rules::ProcUpdate::Decrement { live_after } => {
                p.live_threads = live_after;
                (false, false)
            }
            rules::ProcUpdate::NoOp => (false, false),
            rules::ProcUpdate::Invariant => (false, true),
        };
        if seal {
            crate::thread_kernel::live::kill_process_locked(&mut sg, pid, generation);
        }
        (wq, invariant)
    };
    if invariant {
        crate::kprintln!("sched: exit_thread_current with no live thread counted (tid {tid})");
    }
    if let Some((b, g)) = waitq_cleanup {
        crate::waitq::remove_entry(b, tid, g);
    }
    return_to_scheduler();
}

/// Terminate a process that is *not* the current thread: a blocked or sleeping
/// one, or one the shell killed. Its frames stay allocated until `wait` reaps
/// it, so a killed thread can never be switched to.
/// How many `pause`s between death checks in [`wait_kill_finalized`].
const TERMINATE_WAIT_PAUSES: usize = 256;

/// Wait until a deposited remote kill has landed: `tid` is dead.
///
/// Gate 5A, roadmap item 10. A thread executing on another CPU is not ours to
/// kill directly: that CPU is running with the thread's page tables loaded, on
/// the thread's user stack, and is going to write the thread's `ThreadFrame`
/// when it next leaves. Marking the thread dead underneath it does not stop
/// any of that — it only makes the two disagree about whether the thread
/// exists.
///
/// So the killer deposits the request (see [`terminate`]) and waits here for
/// the owner to apply it. The budget is in **guest ticks**, not host-speed
/// `pause` rounds: eight full slices guarantee the owner's LAPIC timer reaches
/// a scheduling point — preemption falls due every `SLICE_TICKS` — on any host
/// speed. A pause-round budget sized the wait in real host time and could
/// expire before a single preemption under TCG at 8 vCPUs, which is how
/// `multicore.kill_remote_hog` lost its kill. The lock is released between
/// checks — holding it while waiting for another CPU to reach
/// `finish_thread` would be waiting for a CPU that is waiting for us.
///
/// Returns false only if the owning CPU never applied the kill, in which case
/// the caller reports the kill as refused rather than claiming a kill that did
/// not happen.
fn wait_kill_finalized(tid: u16, generation: u32) -> bool {
    let deadline = tick_now().saturating_add(8 * (SLICE_TICKS + 2));
    loop {
        let gone = {
            let mut sg = lock_sched();
            thread_gone_locked(&mut sg, tid, generation)
        };
        // Stage E6a: the poll is the pure `spin_wait_poll`.
        match rules::spin_wait_poll(gone, tick_now(), deadline) {
            rules::WaitPoll::Done => return true,
            rules::WaitPoll::TimedOut => {
                let owner = {
                    let mut sg = lock_sched();
                    threads(&mut sg)[tid as usize].run_cpu
                };
                crate::kprintln!(
                    "sched: tid={tid} kill not finalized within {} ticks (resident on cpu {owner:?}) — refusing to claim it",
                    8 * (SLICE_TICKS + 2),
                );
                return false;
            }
            rules::WaitPoll::Continue => {}
        }
        for _ in 0..TERMINATE_WAIT_PAUSES {
            // SAFETY: `pause` is interruptible, which is the point — a timer
            // taken here is how this CPU notices the world moved on.
            unsafe {
                core::arch::asm!("pause", options(nomem, nostack, preserves_flags));
            }
        }
    }
}

/// Wait until `tid` is not resident on any CPU, bounded in guest ticks.
///
/// `reap` waits for an already-dead thread's owning CPU to finish unwinding
/// toward `finish_thread`, which drops the residency claim at that CPU's next
/// scheduling point — at most one slice away on any host speed. The budget is
/// therefore in guest ticks, not host-speed `pause` rounds, which under TCG
/// can expire inside a single slice before the drop is ever observed.
fn wait_not_resident(tid: u16, generation: u32) -> bool {
    let deadline = tick_now().saturating_add(4 * (SLICE_TICKS + 2));
    loop {
        let gone = {
            let mut sg = lock_sched();
            let t = &threads(&mut sg)[tid as usize];
            // Stage E5b (E4c2 review S1): a slot reused by another thread
            // is not the thread this wait was for (Stage E6a: the pure
            // `thread_not_resident_decision`).
            rules::thread_not_resident_decision(t.present, t.generation, generation, t.run_cpu != NO_CPU)
        };
        match rules::spin_wait_poll(gone, tick_now(), deadline) {
            rules::WaitPoll::Done => return true,
            rules::WaitPoll::TimedOut => {
                crate::kprintln!("sched: reap: tid={tid} still resident after wait budget");
                return false;
            }
            rules::WaitPoll::Continue => {}
        }
        for _ in 0..TERMINATE_WAIT_PAUSES {
            // SAFETY: `pause` is interruptible, which is the point — a timer
            // taken here is how this CPU notices the world moved on.
            unsafe {
                core::arch::asm!("pause", options(nomem, nostack, preserves_flags));
            }
        }
    }
}

/// Wait for `pid`'s address space to have no users and no outstanding
/// shootdown, bounded in guest ticks.
///
/// This is the delayed-destruction gate from Gate 5B. Reaping a process frees
/// its page-table pages and hands its frames back to the allocator, and both
/// are only safe once no CPU can still reach them: a CPU that ran this process
/// and has not switched CR3 since is walking those very tables, and a CPU that
/// owes an acknowledgement for a shootdown on this space still holds a
/// translation for a frame that is about to be someone else's.
///
/// In practice this returns on the first check, because `wait_not_resident`
/// has already established the only condition that can make it wait. It exists
/// so that "the page tables are unreachable" is something the kernel *knows*
/// rather than something the reaper's author once reasoned about — and so that
/// the day it is not empty, the reaper says so instead of freeing anyway.
fn drain_space(pid: u16) -> bool {
    match shootdown_rt::destroy_gate(pid) {
        shootdown_rt::DestroyGate::Free => true,
        shootdown_rt::DestroyGate::NoSpace => true,
        other => {
            let deadline = tick_now().saturating_add(4 * (SLICE_TICKS + 2));
            shootdown_rt::note_destroy_wait();
            crate::kprintln!("shootdown: reap pid={pid}: waiting on {other:?}");
            while tick_now() < deadline {
                if matches!(
                    shootdown_rt::destroy_gate(pid),
                    shootdown_rt::DestroyGate::Free | shootdown_rt::DestroyGate::NoSpace
                ) {
                    return true;
                }
                for _ in 0..TERMINATE_WAIT_PAUSES {
                    // SAFETY: `pause` is interruptible: a remote CPU owes us a
                    // `leave`, and the only way it runs is if we let the timer
                    // in.
                    unsafe {
                        core::arch::asm!("pause", options(nomem, nostack, preserves_flags));
                    }
                }
            }
            false
        }
    }
}

pub fn terminate(pid: u16, code: i64) -> bool {
    terminate_checked(pid, code, None, false)
}

pub(crate) fn stop_budget_child(key: u64) -> bool {
    terminate_checked(key as u16, -9, Some(key), true)
}

pub(crate) fn stop_service(key: u64) {
    let _ = terminate_checked(key as u16, -1, Some(key), false);
}

fn terminate_checked(pid: u16, code: i64, owner: Option<u64>, local_budget: bool) -> bool {
    if pid as usize >= MAX_PROCS || pid == 0 {
        return false;
    }
    let tid = {
        let mut sg = lock_sched();
        let p = &table(&mut sg)[pid as usize];
        if owner.is_some_and(|k| k != (u64::from(pid) | (u64::from(p.generation) << 32))) {
            return false;
        }
        if !p.present {
            return false;
        }
        let tid = p.thread;
        if tid == sched().current {
            return false;
        }
        if tid as usize >= MAX_THREADS {
            return false;
        }
        // Stage E4c2: refuse before any deposit when *any* thread of the
        // process is the caller. A process cannot terminate itself through
        // here; its own thread would be killed under it.
        let current = sched().current;
        if current != IDLE_TID && (current as usize) < MAX_THREADS {
            let c = &threads(&mut sg)[current as usize];
            if c.present && c.pid == pid {
                return false;
            }
        }
        tid
    };
    // A thread resident on another CPU has to come off it first. This is what
    // makes "kill a process running on another CPU" a safe operation rather
    // than a race the killer usually wins.
    //
    // Rather than polling for the transient `run_cpu == NO_CPU` window from
    // here — a race the killer can lose, and did under TCG, where the poll
    // budget expired inside a single slice — deposit the kill on the thread
    // under the lock and let the owning CPU apply it at its next scheduling
    // point (`finish_thread`), the one moment the thread is provably off-CPU.
    // The deposit is published *before* the wait and it is persistent: the
    // owner cannot miss it, `run_thread` will not enter the thread while it
    // stands, and the resulting death is a stable state this caller can
    // observe rather than a window it has to catch.
    //
    // Residency and the non-resident kill are one critical section. Dropping
    // the guard between `run_cpu == NO_CPU` and the kill lets the victim's CPU
    // claim the thread, enter Ring 3, and then have this CPU mark it dead
    // anyway. The next yield writes `Runnable` over that dead state and
    // `finish_thread` queues it forever, because `kill_requested` was cleared
    // here. A resident thread still only gets a deposit: applying the kill
    // under it would race the CPU that is about to write its frame.
    //
    // Stage E4c2: every live thread of the process, in one section. The group
    // is sealed first; a thread off every CPU dies here (one `live_threads`
    // decision each through `rules::finish_kill_decision`, the last stamps the
    // process `S_KILLED`); a resident one gets the deposit.
    let mut waitq_cleanup = [(0u16, 0u8, 0u64); MAX_THREADS];
    let mut cleanups = 0usize;
    let mut resident = [(0u16, NO_CPU, 0u32); MAX_THREADS];
    let mut deposits = 0usize;
    let invariant = {
        let mut sg = lock_sched();
        if let Some(k) = owner {
            let p = &table(&mut sg)[pid as usize];
            if !p.present || p.reaping || p.thread != tid || p.generation != (k >> 32) as u32 {
                return false;
            }
            let t = &threads(&mut sg)[tid as usize];
            if t.pid != pid || (local_budget && (t.run_cpu != NO_CPU || t.affinity != 1 || this_cpu() != 0)) {
                return false;
            }
        }
        if all_threads_dead_locked(&mut sg, pid) {
            return false;
        }
        let generation = table(&mut sg)[pid as usize].generation;
        crate::thread_kernel::live::kill_process_locked(&mut sg, pid, generation);
        let mut invariant = false;
        for s in 1..MAX_THREADS as u16 {
            let t = &mut threads(&mut sg)[s as usize];
            if !t.present || t.pid != pid || t.state.is_dead() {
                continue;
            }
            if t.run_cpu != NO_CPU {
                t.kill_requested = true;
                t.kill_code = code;
                percpu::cpu_slot(t.run_cpu as usize).request_reschedule();
                resident[deposits] = (s, t.run_cpu, t.generation);
                deposits += 1;
                continue;
            }
            // Killing a *parked* thread is the ordinary case for a receiver: its
            // waiter and operation references are given back by
            // `kill_thread_now_locked` under this lock.
            let wq = kill_thread_now_locked(t, code);
            if let Some((b, g)) = wq {
                waitq_cleanup[cleanups] = (s, b, g);
                cleanups += 1;
            }
            // Take it off the runqueue, not merely out of consideration.
            //
            // A killed thread that stayed queued would leave a stale entry naming a
            // slot that is about to be handed to the next process — and `runq_push`
            // refuses a duplicate, so that next process would be silently refused a
            // place in the queue and would never run.
            runq_take(&mut sg, s);
            release_killed_member_locked(&mut sg, pid, s);
            let p = &mut table(&mut sg)[pid as usize];
            match rules::finish_kill_decision(true, p.live_threads, p.state, code) {
                rules::ProcUpdate::Last { state, code } => {
                    p.live_threads = 0;
                    p.exit_code = code;
                    p.state = state;
                }
                rules::ProcUpdate::Decrement { live_after } => p.live_threads = live_after,
                rules::ProcUpdate::NoOp => {}
                rules::ProcUpdate::Invariant => invariant = true,
            }
        }
        invariant
    };
    if invariant {
        crate::kprintln!("sched: terminate pid={pid}: a live thread with no live thread counted");
    }
    for &(s, b, g) in &waitq_cleanup[..cleanups] {
        crate::waitq::remove_entry(b, s, g);
    }
    // A reschedule IPI is a request, not a command: it only shortens the
    // wait. Even without it, the owner's slice expires every SLICE_TICKS,
    // which is where the kill lands.
    for &(_, cpu, _) in &resident[..deposits] {
        crate::arch::x86_64::smp::reschedule(cpu as usize);
    }
    for &(s, _, g) in &resident[..deposits] {
        if wait_kill_finalized(s, g) {
            continue;
        }
        // Withdraw the deposits that have not landed. `run_thread` refuses to
        // enter a thread carrying one, so leaving it set on a thread that is
        // still live would strand it — never runnable, never dead either.
        // Refusing the kill is the honest answer; deferring it to some later
        // scheduling point is not a promise this function can keep.
        let mut sg = lock_sched();
        if let Some(k) = owner {
            let p = &table(&mut sg)[pid as usize];
            if !p.present || p.reaping || p.thread != tid || p.generation != (k >> 32) as u32
                || threads(&mut sg)[tid as usize].pid != pid
            {
                return false;
            }
        }
        for &(r, _, g) in &resident[..deposits] {
            let t = &mut threads(&mut sg)[r as usize];
            if t.present && t.pid == pid && t.generation == g && !t.state.is_dead() {
                t.kill_requested = false;
                t.kill_code = 0;
            }
        }
        return false;
    }
    true
}

fn thread_is_dead_locked(sg: &mut SchedGuard, tid: u16) -> bool {
    if tid as usize >= MAX_THREADS {
        return true;
    }
    let t = &threads(sg)[tid as usize];
    !t.present || t.state.is_dead()
}

fn thread_is_dead(tid: u16) -> bool {
    let mut sg = lock_sched();
    thread_is_dead_locked(&mut sg, tid)
}

/// Stage E5b (E4c2 review S1): the thread that held slot `tid` at
/// `generation` is dead, or has left the slot (cleared, or reused by
/// another thread with a newer generation). Under `sched.runq`.
fn thread_gone_locked(sg: &mut SchedGuard, tid: u16, generation: u32) -> bool {
    if tid as usize >= MAX_THREADS {
        return true;
    }
    let t = &threads(sg)[tid as usize];
    rules::thread_gone_decision(t.present, t.generation, generation, t.state.is_dead())
}

// ── The scheduler loop ─────────────────────────────────────────────────────

/// How a thread left the CPU, as the scheduler loop saw it.
///
/// The distinction is only observable *because* §3 added preemption, and it is
/// the difference that decides whether a single step is over:
///
/// * [`StepOutcome::Voluntary`] — the thread reached a scheduling point of its
///   own (a yield, a block, a sleep, an exit or a fault). It is where it asked
///   to be.
/// * [`StepOutcome::Preempted`] — the kernel took the CPU mid-run. The thread
///   is *not* where it asked to be: it is Runnable again, at the back of the
///   queue, with its instruction pointer somewhere in the middle of whatever
///   it was doing.
/// * [`StepOutcome::Idle`] — no thread was runnable; the loop spun in idle.
#[derive(Clone, Copy, PartialEq, Eq)]
enum StepOutcome {
    Idle,
    Voluntary,
    Preempted,
}

impl StepOutcome {
    fn ran(self) -> bool {
        !matches!(self, StepOutcome::Idle)
    }
}

/// Run one user thread (or spin in idle). Returns whether a thread ran.
///
/// pub for the IPC lifetime tests, which drive a real blocking receive to
/// completion and need to step the scheduler from outside the scheduler.
///
/// Equivalent to [`sched_step_pick`]`(None)`: the FIFO picks the thread.
pub fn sched_step() -> bool {
    if sched().in_loop {
        return sched_step_pick(None).ran();
    }
    // A shell-context caller outside `drive_until_dead`/`sched_loop_ap`
    // enters with IF=1 and expects it back after `aios_resume_kernel` returns
    // with IF=0 (same contract as `sched_step_once` and `drive_until_dead`).
    let flags_in: u64;
    // SAFETY: `pushfq`/`pop` touch no memory the compiler does not know about.
    unsafe {
        core::arch::asm!("pushfq; pop {}", out(reg) flags_in, options(nomem, nostack));
    }
    let ran = sched_step_pick(None).ran();
    if flags_in & 0x200 != 0 {
        // SAFETY: restores the caller's own IF=1; no state is touched.
        unsafe {
            core::arch::asm!("sti", options(nomem, nostack));
        }
    }
    ran
}

/// Run one thread and classify how it left the CPU.
///
/// `pin` is the single-step's thread: when it is `Some`, *that* thread is run
/// rather than whatever the FIFO would have chosen, which is what lets
/// [`sched_step_once`] resume a thread the timer just took the CPU from
/// instead of letting its preemption reorder the schedule.
fn sched_step_pick(pin: Option<u16>) -> StepOutcome {
    // Shell-context drivers (`sched_step`, `sched_step_once`, and
    // `drive_until_dead`) may enter here with IF set. Mask before *any*
    // scheduler bookkeeping, not merely inside `lock_sched`: the lock closes the
    // queue-mutation window, but an IRQ in this prologue would still observe the
    // caller's transitional scheduler state if preemption policy ever widened.
    // Today `irq_preempt` rejects every Ring-0 delivery, so that corruption path
    // is unreachable; this makes the safety local to the scheduler rather than
    // dependent on that policy. The outer wrappers restore their caller's IF,
    // while the AP loop intentionally resumes with IF clear.
    // SAFETY: `cli` touches no memory or general-purpose register and masks local
    // IRQs until the wrapper restores its saved flags (or the AP loop deliberately
    // keeps them masked). `idle_spin` still opens its own bounded STI window.
    unsafe {
        core::arch::asm!("cli", options(nomem, nostack));
    }
    let cpu = this_cpu();
    // The pick and residency claim (`run_cpu`, `current`, `Running`) happen in
    // one critical section under `lock_sched`, so a popped thread never sits in
    // an unlocked limbo window with `run_cpu == NO_CPU` off every runqueue.
    // The lock is dropped before `run_thread` enters the thread.
    let picked = {
        let mut sg = lock_sched();
        expire_sleepers(&mut sg);
        expire_recv_deadlines(&mut sg);
        let cand = match pin {
            // `runq_take` removes the pinned thread from whichever queue holds
            // it — which, now that queues are per-CPU, is not necessarily this
            // one. It fails only if the thread is not queued, which the caller
            // has already excluded.
            Some(tid) if budget_available(&mut sg, tid, cpu) && runq_take(&mut sg, tid) => Some(tid),
            Some(_) => None,
            None => pick_for_cpu(&mut sg, cpu),
        };
        cand.and_then(|tid| claim_thread_for_cpu(&mut sg, tid, cpu))
    };
    let (tid, preemptions_before) = match picked {
        Some(pair) => pair,
        None => {
            idle_spin();
            return StepOutcome::Idle;
        }
    };
    // Only the two preemption paths bump this counter (`irq_preempt` and
    // `preempt_at_syscall_exit`), so a change across the run says the thread
    // was taken off the CPU involuntarily — and, just as importantly, that it
    // is still Runnable somewhere in the middle of its own code rather than at
    // a point it chose.
    run_thread(tid);
    let preemptions_after = {
        let mut sg = lock_sched();
        threads(&mut sg)[tid as usize].preemptions
    };
    if preemptions_after == preemptions_before {
        StepOutcome::Voluntary
    } else {
        StepOutcome::Preempted
    }
}

/// The idle thread.
///
/// It has no user context, so the scheduler loop *is* the idle thread: it
/// spins here, on the kernel stack, with interrupts on, until a woken thread
/// lands on the runqueue or one tick has passed. It uses `pause` rather than
/// `hlt` so that a stopped timer can never hang the boot; switching it to
/// `hlt` is §3 work, once the wakeup path is the scheduler's own.
///
/// The `sti`/`cli` pair is what makes "with interrupts on" true. The loop is
/// re-entered from `aios_resume_kernel`, which runs `cli` and — by design, on
/// the integration line — does not restore IF; without this the spin could
/// never observe a tick and every sleeper would time out. Only the spin runs
/// with IF set, so the scheduler's own bookkeeping stays atomic. The timer
/// handler counts the tick, rearms and EOIs; it does not switch threads, so
/// this does not make idle preemptible.
fn idle_spin() {
    let cpu = this_cpu();
    // The interrupt state we were entered with. The scheduler loop enters with
    // IF=0 (`resume_kernel`), and the exit below restores exactly that; but
    // `sched_step_once` also idles here on behalf of a shell-context caller,
    // which entered with IF=1 and must get IF=1 back — an unconditional `cli`
    // on exit would silence this CPU's LAPIC timer for everything the caller
    // does afterwards, and a tick-based deadline would then never move.
    let flags_in: u64;
    // SAFETY: `pushfq`/`pop` touch no memory the compiler does not know about.
    unsafe {
        core::arch::asm!("pushfq; pop {}", out(reg) flags_in, options(nomem, nostack));
    }
    {
        let mut sg = lock_sched();
        let t = &mut threads(&mut sg)[IDLE_TID as usize];
        t.state = ThreadState::Running;
        t.sched_count = t.sched_count.saturating_add(1);
        sched().idle_entries = sched().idle_entries.saturating_add(1);
    }
    // SAFETY: every vector above the exception block is gated and every IRQ
    // gate runs on IST1, so a delivery here lands on the interrupt stack and
    // cannot touch this one.
    unsafe {
        core::arch::asm!("sti", options(nomem, nostack));
    }
    let before = tick_now();
    let deadline = before.saturating_add(1);
    let mut rounds = 0u64;
    while rounds < IDLE_PAUSE_ROUNDS {
        let runnable = {
            let mut sg = lock_sched();
            // A cross-CPU wake that put a thread on this queue also sent a
            // reschedule IPI; draining the flag here is what makes that IPI
            // observable rather than merely fast. The queue check below is
            // what actually decides — the IPI only shortens the wait.
            if percpu::current().take_reschedule() {
                sched().remote_entries = sched().remote_entries.saturating_add(1);
            }
            expire_sleepers(&mut sg);
            expire_recv_deadlines(&mut sg);
            runq_has_runnable_for(&mut sg, cpu)
        };
        if runnable {
            break;
        }
        if tick_now() >= deadline {
            break;
        }
        for _ in 0..IDLE_PAUSES {
            // SAFETY: `pause` is interruptible, which is the point.
            unsafe {
                core::arch::asm!("pause", options(nomem, nostack, preserves_flags));
            }
        }
        rounds += 1;
    }
    let used = tick_now().wrapping_sub(before);
    // Restore the interrupt state we were entered with: `cli` only for the
    // scheduler-loop callers, which entered with IF=0 and whose remaining
    // step bookkeeping expects it to stay clear.
    if flags_in & 0x200 == 0 {
        // SAFETY: restores the IF-clear state the scheduler loop was entered
        // with, so the rest of the step stays atomic.
        unsafe {
            core::arch::asm!("cli", options(nomem, nostack));
        }
    }
    {
        let mut sg = lock_sched();
        let t = &mut threads(&mut sg)[IDLE_TID as usize];
        t.ticks = t.ticks.saturating_add(used);
        t.state = ThreadState::Runnable;
        sched().idle_ticks = sched().idle_ticks.saturating_add(used);
    }
}

/// Deliver a pending IPC message into a thread's user buffer.
///
/// Runs with the kernel PML4 (the scheduler loop's), so the target's virtual
/// buffer is not addressable until we load its CR3 — and loading CR3 means a
/// fault here would be taken on a stack the exception handler cannot unwind to
/// the scheduler. So the destination is validated *first*, twice over:
///
/// 1. `usercopy::validate_user_range` for canonicality and ownership, and
/// 2. a page-table walk under the target CR3 for `PRESENT | WRITABLE | USER`.
///
/// Only then is CR3 switched and the copy performed. The copy therefore cannot
/// fault, which is what makes it safe to do it outside the thread's context.
fn deliver_pending(tid: u16) {
    let (waitq_cleanup, waitq_has_res, waitq_res) = {
        let mut sg = lock_sched();
        let t = &mut threads(&mut sg)[tid as usize];
        (t.waitq_cleanup.take(), t.waitq_has_result, t.waitq_result)
    };
    if let Some((b, g)) = waitq_cleanup {
        crate::waitq::remove_entry(b, tid, g);
    }
    if waitq_has_res {
        let mut sg = lock_sched();
        let t = &mut threads(&mut sg)[tid as usize];
        t.waitq_has_result = false;
        t.frame.rax = waitq_res;
        return;
    }
    let (has, buf, len, cr3, raw_pending_len) = {
        let mut sg = lock_sched();
        let t = &threads(&mut sg)[tid as usize];
        (t.has_pending, t.recv_buf, t.recv_len, t.cr3, t.pending_len)
    };
    if !has {
        return;
    }
    if raw_pending_len == IPC_RECV_TIMED_OUT_LEN {
        // A timeout or cancellation, not a message: resume with the
        // dedicated sentinel and never touch the user buffer. Checked before
        // any buffer/CR3 validation, since there is no message to validate a
        // destination for.
        let mut sg = lock_sched();
        let t = &mut threads(&mut sg)[tid as usize];
        t.has_pending = false;
        t.frame.rax = crate::syscall::SYS_IPC_RECV_TIMED_OUT;
        return;
    }
    let rejected = {
        let mut sg = lock_sched();
        threads(&mut sg)[tid as usize].recv_rejected
    };
    if rejected {
        // A message too large for the buffer arrived: `wake_object` left it in
        // the queue and woke the caller to collect an error, which is what it
        // now does. Nothing was copied, so nothing was truncated.
        //
        // `has_pending` goes false here as well as in every other branch: this
        // function runs on each resume into userspace, so a left-behind true
        // would be read again on the *next* one — with `recv_rejected` now
        // cleared and `pending_len` 0 it would fall through to the zero-length
        // branch and overwrite RAX with a successful empty receive.
        let mut sg = lock_sched();
        let t = &mut threads(&mut sg)[tid as usize];
        t.has_pending = false;
        t.recv_rejected = false;
        t.frame.rax = u64::MAX;
        return;
    }
    let n = {
        let mut sg = lock_sched();
        let t = &threads(&mut sg)[tid as usize];
        t.pending_len.min(len)
    };
    if n == 0 {
        // Close-wake and zero-length rendezvous: resume with rax = 0.
        let mut sg = lock_sched();
        let t = &mut threads(&mut sg)[tid as usize];
        t.has_pending = false;
        t.last_sender = NO_SENDER;
        t.frame.rax = 0;
        return;
    }

    // Bounds and ownership only. `validate_user_range(.., Write)` checks
    // writability in the *current* address space, and right now that is the
    // sender's: delivery is the one place the buffer belongs to a process that
    // is not on the CPU. The writability question is answered below against the
    // receiver's own `cr3`, which is the only correct table to ask.
    let owned = mm::usercopy::check_user_range_ownership(buf, n).is_ok();
    let mapped = owned && range_writable_in(cr3, buf, n as u64);

    let msg = {
        let mut sg = lock_sched();
        let t = &mut threads(&mut sg)[tid as usize];
        t.has_pending = false;
        if !mapped || cr3 == 0 {
            crate::kprintln!(
                "sched: tid={tid} pending message undeliverable buf=0x{buf:x} len={n} — terminating"
            );
            t.exit_code = -1;
            t.state = ThreadState::Faulted;
            return;
        }
        let msg = t.pending_msg;
        let sender = t.pending_sender;
        (msg, sender)
    };
    // Copy outside the scheduler lock. `range_writable_in` already proved
    // every leaf is present/writable/user, so this does not fault, and it
    // must not run while `sched.runq` is held.
    if mm::usercopy::copy_out_identity(cr3, buf, &msg.0[..n]).is_err() {
        crate::kprintln!(
            "sched: tid={tid} pending identity copy failed buf=0x{buf:x} len={n} — terminating"
        );
        let mut sg = lock_sched();
        let t = &mut threads(&mut sg)[tid as usize];
        t.exit_code = -1;
        t.state = ThreadState::Faulted;
        return;
    }
    {
        let mut sg = lock_sched();
        let t = &mut threads(&mut sg)[tid as usize];
        t.last_sender = msg.1;
        t.frame.rax = n as u64;
    }
}

/// True when every page of `[addr, addr+len)` is mapped present, writable and
/// user-accessible in the address space rooted at `cr3`.
///
/// Page tables are identity-mapped in the kernel address space, so the walk
/// reads them by physical address; CR3 need not be loaded.
fn range_writable_in(cr3: u64, addr: u64, len: u64) -> bool {
    const NEEDED: u64 = mm::vmm::flags::PRESENT | mm::vmm::flags::WRITABLE | mm::vmm::flags::USER;
    if len == 0 || cr3 == 0 {
        return false;
    }
    let end = match addr.checked_add(len) {
        Some(e) => e,
        None => return false,
    };
    let mut cursor = addr & !(mm::vmm::PAGE_SIZE - 1);
    while cursor < end {
        match walk(cr3, cursor) {
            Some(attrs) if attrs & NEEDED == NEEDED => {}
            _ => return false,
        }
        cursor += mm::vmm::PAGE_SIZE;
    }
    true
}

/// Walk the 4-level page tables rooted at `cr3`; returns the leaf attributes.
///
/// Four reads, each through `mm::vmm::read_entry`, which bounds the table it
/// touches against `mem_top`. The direct references this used to build did
/// neither the bound nor the volatile read; a corrupt intermediate address now
/// ends the walk instead of being dereferenced.
fn walk(cr3: u64, vaddr: u64) -> Option<u64> {
    let e = mm::vmm::read_entry(cr3, mm::vmm::pml4_index(vaddr));
    if e & mm::vmm::flags::PRESENT == 0 {
        return None;
    }
    let e = mm::vmm::read_entry(mm::vmm::entry_addr(e), mm::vmm::pdpt_index(vaddr));
    if e & mm::vmm::flags::PRESENT == 0 {
        return None;
    }
    let e = mm::vmm::read_entry(mm::vmm::entry_addr(e), mm::vmm::pd_index(vaddr));
    if e & mm::vmm::flags::PRESENT == 0 {
        return None;
    }
    let e = mm::vmm::read_entry(mm::vmm::entry_addr(e), mm::vmm::pt_index(vaddr));
    if e & mm::vmm::flags::PRESENT == 0 {
        return None;
    }
    Some(e)
}

/// Claim a just-popped thread `tid` for `cpu` under `lock_sched()`.
///
/// Called inside the same critical section that popped `tid` from its runqueue
/// in [`sched_step_pick`], so there is no unlocked gap where a thread is off
/// every runqueue while still reporting `run_cpu == NO_CPU`.
fn claim_thread_for_cpu(sg: &mut SchedGuard, tid: u16, cpu: usize) -> Option<(u16, u64)> {
    if runq_contains(tid) {
        invariant_hit(Invariant::RunningAlsoQueued);
        runq_take(sg, tid);
    }
    if threads(sg)[tid as usize].kill_requested {
        runq_push(sg, tid);
        return None;
    }
    if thread_is_dead_locked(sg, tid) {
        invariant_hit(Invariant::DeadScheduled);
        return None;
    }
    let t = &mut threads(sg)[tid as usize];
    if t.run_cpu != NO_CPU && t.run_cpu != cpu as u16 {
        invariant_hit(Invariant::DuplicateExecution);
        t.state = ThreadState::Runnable;
        runq_push(sg, tid);
        return None;
    }
    let local_start = tick_now();
    if !begin_cpu_charge(sg, tid, cpu, local_start) {
        runq_push(sg, tid);
        return None;
    }
    let t = &mut threads(sg)[tid as usize];
    if t.run_cpu == cpu as u16 {
        // This CPU already holds it: it is being re-entered after a
        // preemption, which is the ordinary case, and not a duplicate.
        // Nothing to claim.
    } else {
        if t.last_cpu != NO_CPU && t.last_cpu != cpu as u16 {
            t.migrations = t.migrations.saturating_add(1);
        }
        t.last_cpu = cpu as u16;
        t.run_cpu = cpu as u16;
        t.cpu_mask |= 1u32 << cpu;
    }
    sched().user_entries = sched().user_entries.saturating_add(1);

    // Publishing residency and publishing the CPU's own resident register
    // in one critical section is what makes the audit's cross-check sound:
    // a scan that reads both can never catch the CPU between the two.
    set_current(sg, tid);
    let t = &mut threads(sg)[tid as usize];
    t.state = ThreadState::Running;
    t.sched_count = t.sched_count.saturating_add(1);
    t.start_tick = local_start;
    Some((tid, t.preemptions))
}

/// Enter one thread (already claimed by [`claim_thread_for_cpu`]) and run it
/// until it leaves the CPU.
fn run_thread(tid: u16) {
    // A deferral belongs to the thread that was running when its slice
    // expired. If one is still set here, that thread never reached its
    // epilogue — it blocked, slept or exited inside the syscall — and the
    // request must not be charged to this one.
    percpu::current_mut().clear_deferred_preemption();

    // Outside the lock, and deliberately so: this loads the thread's CR3, and a
    // timer taken on a process's page tables would spin on the scheduler lock
    // forever.
    deliver_pending(tid);
    // Keep the per-CPU copy of the user RSP coherent with the frame we are
    // about to resume: the syscall entry path reads it, and diagnostics print
    // it.
    let entry_state = {
        let mut sg = lock_sched();
        let t = &threads(&mut sg)[tid as usize];
        if !t.present || t.state.is_dead() || t.kill_requested {
            None
        } else {
            percpu::current_mut().user_rsp = t.frame.user_rsp;
            let fpu_ptr: *const crate::fpu_model::FpuSaveArea = &t.fpu;
            Some((
                t.cr3, t.has_ctx, t.entry, t.user_rsp, t.argc, t.argv, t.frame, t.pid, fpu_ptr,
                t.fs_base,
            ))
        }
    };
    let Some((cr3, has_ctx, entry, user_rsp, argc, argv, saved, enter_pid, fpu_ptr, fs_base)) =
        entry_state
    else {
        // The pending message was undeliverable, or a remote kill was deposited
        // while `deliver_pending` ran: finalize through `finish_thread`.
        finish_thread(tid);
        return;
    };

    // Enter, for the shootdown model's benefit, *before* the CR3 load and
    // never anywhere else: this is the one point at which a CPU starts being
    // able to hold translations for this address space. Registering it earlier
    // (at pick, say) would make CPUs that never loaded the CR3 shootdown
    // targets, and later would let a CPU hold stale entries while the model
    // insists nobody does.
    //
    // The return value says a shootdown was in flight right now. Nothing to do
    // about it here: the CR3 load about to happen drops every non-global
    // translation, and no mapping in this kernel is global. See
    // `mm::shootdown_rt` for the caveat that would change this.
    if shootdown_rt::enter_space(enter_pid) {
        crate::kprintln!(
            "shootdown: cpu{} entered pid{enter_pid} while a flush was in flight (CR3 load satisfies it)",
            this_cpu()
        );
    }

    // This thread's own FS base, on both entry paths below. Only 0 or a
    // canonical user value is ever saved, so the write cannot be refused.
    write_fs_base(fs_base);

    // Enter. Both paths save the scheduler loop's `KernelCtx` and load the
    // thread's CR3; neither returns — every way out is `resume_kernel`.
    let _code = if has_ctx {
        // SAFETY: `cr3` is this thread's own PML4, `saved` is its saved user
        // GPR frame, and `fpu_ptr` points at `threads[tid].fpu`, pinned by
        // `run_cpu == this_cpu()` until `finish_thread(tid)`.
        let fpu_state = unsafe { &*fpu_ptr };
        arch::x86_64::resume_user(&mut sched().ctx, cr3, &saved, fpu_state)
    } else {
        if ARGV_DEBUG.load(core::sync::atomic::Ordering::Relaxed) {
            crate::kprintln!(
                "argv: dispatch tid={tid} argc={argc} argv=0x{argv:x} entry=0x{entry:x} rsp=0x{user_rsp:x} cr3=0x{cr3:x}"
            );
        }
        arch::jump_user(&mut sched().ctx, cr3, user_rsp, entry, argc, argv)
    };

    crate::arch::x86_64::idt::observe_scheduler_df();
    finish_thread(tid);
}

/// A thread has come off the CPU: bill it, and put it where it belongs.
fn finish_thread(tid: u16) {
    // First, before the lock and before anything else: this CPU is out of the
    // thread's address space. `resume_kernel` has already put the kernel CR3
    // back, and that reload dropped every translation this CPU held for the
    // space — which is what discharges its shootdown obligation rather than
    // merely deferring it.
    //
    // It has to happen before `run_cpu` is cleared below, not after: the
    // "resident" window the model tracks must contain the window the
    // scheduler's `run_cpu` claims, so a reaper that sees `NO_CPU` is
    // guaranteed to see an empty active mask too.
    if (tid as usize) < MAX_THREADS {
        let pid = {
            let mut sg = lock_sched();
            threads(&mut sg)[tid as usize].pid
        };
        shootdown_rt::leave_space(pid);
    }
    let (waitq_cleanup, invariant) = {
        let mut sg = lock_sched();
        let used = bill_ticks(&mut sg, tid);
        end_cpu_charge(&mut sg, tid);
        let (wq_cleanup, kill_update, queue_state, gone) = {
            let t = &mut threads(&mut sg)[tid as usize];
            t.switches = t.switches.saturating_add(1);
            t.has_ctx = true;
            if used >= SLICE_TICKS {
                t.slice_overruns = t.slice_overruns.saturating_add(1);
            }
            // A remote kill was deposited while this thread was resident (see
            // `terminate`). This CPU owns the thread and holds the lock, so this
            // is the one race-free moment to apply the kill: the thread is
            // provably off-CPU the instant `run_cpu` drops below, no other CPU
            // can observe a half-updated state, and the dead state skips the
            // requeue below.
            //
            // Stage E4c2: `was_alive` is read before anything is applied. A
            // thread that already left (`exit_current` and
            // `exit_thread_current` clear the request and count the thread out
            // in their own section) is not touched again: exit wins, and
            // `rules::finish_kill_decision` makes it a no-op.
            let mut wq_cleanup = None;
            let mut kill_update = None;
            if t.kill_requested {
                let kill_code = t.kill_code;
                let pid = t.pid;
                let was_alive = !t.state.is_dead();
                t.kill_requested = false;
                kill_update = Some((pid, kill_code, was_alive));
            }
            if let Some((_, kill_code, true)) = kill_update {
                t.exit_code = kill_code;
                t.state = if kill_code < 0 {
                    ThreadState::Faulted
                } else {
                    ThreadState::Terminated
                };
                t.has_pending = false;
                wq_cleanup = if t.waitq_active {
                    t.waitq_active = false;
                    t.waitq_deadline_ms = 0;
                    t.waitq_has_result = false;
                    Some((t.waitq_bucket, t.waitq_gen))
                } else {
                    t.waitq_has_result = false;
                    t.waitq_cleanup.take()
                };
                // The two IPC references, discharged exactly the way the other two
                // death paths discharge them.
                //
                // `terminate` itself only releases them on the arm where the victim
                // is *not* resident; when it is, `terminate` deposits the request and
                // returns, so this block is the only place that can give the
                // references back. Reading each key before clearing it is what makes
                // the release reachable at all — after `blocked_on = 0` the port the
                // thread was on is unrecorded.
                //
                // Both states are live here. A thread mid-syscall holds an operation
                // reference, and a thread whose recv parked and whose owner then
                // yielded is `Blocked` with a waiter reference — this arm runs for a
                // thread leaving the CPU in either state, so neither can be assumed
                // absent. Dropping them strands a port no counter outside the port
                // reports, pinned for the rest of the boot.
                let was_blocked_on = t.blocked_on;
                let was_holding = t.held_port;
                t.blocked_on = 0;
                t.recv_deadline = 0;
                t.wake_tick = 0;
                t.held_port = 0;
                if was_holding != 0 {
                    crate::ipc::port_end_op(was_holding);
                }
                if was_blocked_on != 0 {
                    crate::ipc::port_release_waiter(was_blocked_on);
                }
            }
            // Release the residency claim *before* the thread becomes visible to
            // another CPU again. These two stores are a single atomic step from
            // every other CPU's point of view: as long as both are inside the same
            // critical section, a CPU that can see the thread on a runqueue cannot
            // see it as still resident, and a CPU that sees it as resident cannot
            // have found it on a queue. Inverting them — queue first, then release
            // — opens a window in which another CPU picks the thread up, finds
            // `run_cpu` set, refuses it as a duplicate, and re-queues it forever.
            t.run_cpu = NO_CPU;
            sched().switches = sched().switches.saturating_add(1);
            let queue_state = t.state;
            if matches!(queue_state, ThreadState::Running | ThreadState::Runnable) {
                t.state = ThreadState::Runnable;
            }
            // Stage E4c2: a dead thread is off its CPU for good. The group
            // exit it still holds (set by a thread-only exit) is handed back
            // here, once.
            let gone = if queue_state.is_dead() {
                Some((t.pid, t.exit_group_op.take(), t.exit_group_id.take()))
            } else {
                None
            };
            (wq_cleanup, kill_update, queue_state, gone)
        };
        let mut invariant = false;
        if let Some((pid, kill_code, was_alive)) = kill_update {
            let p = &mut table(&mut sg)[pid as usize];
            let generation = p.generation;
            let seal = match rules::finish_kill_decision(was_alive, p.live_threads, p.state, kill_code) {
                rules::ProcUpdate::Last { state, code } => {
                    p.live_threads = 0;
                    p.exit_code = code;
                    p.state = state;
                    true
                }
                rules::ProcUpdate::Decrement { live_after } => {
                    p.live_threads = live_after;
                    false
                }
                rules::ProcUpdate::NoOp => false,
                rules::ProcUpdate::Invariant => {
                    invariant = true;
                    false
                }
            };
            if seal {
                crate::thread_kernel::live::kill_process_locked(&mut sg, pid, generation);
            }
        }
        if let Some((pid, op, id)) = gone {
            if let Some(id) = id {
                // Gone or Invalid from the acknowledgement is expected for a
                // detached or sealed member (the adapter ignores both).
                crate::thread_kernel::live::finish_exited_member_locked(&mut sg, pid, op, id);
            }
            // A spawned thread's stack stays mapped, owned by no thread, until
            // a later spawn on its slot reuses it or the reap reclaims it.
            let main_tid = {
                let p = &mut table(&mut sg)[pid as usize];
                for r in p.thread_stacks.iter_mut().flatten() {
                    if r.state == rules::StackSlotState::Live && r.owner_tid == tid {
                        r.state = rules::StackSlotState::RetiredMapped;
                        r.owner_tid = 0;
                    }
                }
                if p.present { p.thread } else { 0 }
            };
            // A spawned thread's slot is freed now; the main slot keeps the exit
            // code for `join` and `ps` until the reap.
            if main_tid != 0 && main_tid != tid {
                clear_thread_slot_locked(&mut threads(&mut sg)[tid as usize]);
            }
        }
        if matches!(queue_state, ThreadState::Running | ThreadState::Runnable) {
            // A voluntary yield left it Runnable: round-robin, back of the
            // queue. Which queue is a placement decision now, not a constant.
            runq_push(&mut sg, tid);
        }
        // Cleared inside the same critical section as `run_cpu`, for the same
        // reason: a scan that reads the CPU's resident register and the
        // threads' residency claims must not be able to see a moment where the
        // CPU says "running tid" and the thread says "resident nowhere", or the
        // other way round.
        set_current_idle();
        (wq_cleanup, invariant)
    };
    if invariant {
        crate::kprintln!("sched: finish_thread tid={tid}: a kill applied with no live thread counted");
    }
    // A recycled tid cannot match this entry: its generation comes from the
    // global, monotonic waitq counter.
    if let Some((b, g)) = waitq_cleanup {
        crate::waitq::remove_entry(b, tid, g);
    }
    // Back to the kernel address space: the scheduler loop must never run on a
    // process's page tables, and `resume_kernel` already does this on the exit
    // path — this makes it true on every path.
    unsafe {
        mm::vmm::load_cr3(mm::kernel_pml4());
    }
}

/// Advance the scheduler by exactly one **voluntary** scheduling point.
///
/// Returns false when the step did nothing but idle, i.e. no thread was
/// runnable.
///
/// # What "one step" means now that preemption exists
///
/// Before §3 a thread could only leave the CPU at a point it chose, so "run
/// one step" and "let the next thread reach its next scheduling point" were
/// the same sentence. Preemption split them: a step can now also end because
/// the timer took the CPU from a thread that is still in the middle of what it
/// was doing, which is not a scheduling point at all but an artefact of when
/// the interrupt happened to land.
///
/// The step therefore keeps its older, stronger meaning: it advances **the
/// thread at the head of the runqueue to the next point that thread asked to
/// stop at**, and a preemption inside the step is resumed rather than reported.
/// Two consequences, both deliberate:
///
/// * *Preemption is invisible to the voluntary schedule.* The interleaving of
///   yields, blocks, sleeps and exits — the thing a phase-1 test observes — is
///   bit-for-bit what it was before the timer could interrupt it. A test that
///   steps a receiver and then asserts it parked on an IPC port gets the same
///   answer whether the timer fired zero times or fifty times during the step.
/// * *A step is still as long as the thread wants it to be.* A CPU hog that
///   never yields is not "one step" until it exits, exactly as before.
///
/// This is the scheduler's public single-step, used by the test battery to
/// observe a thread's state *between* steps — for example to see that a
/// receiver really parked on an IPC port before a peer sent to it. The normal
/// driver is [`join`]/[`wait`], which call [`sched_step`] in a loop and do
/// *not* pin, so real scheduling round-robins across preemptions as usual.
pub fn sched_step_once() -> bool {
    // The step runs threads, and every way a thread hands the CPU back runs
    // through `resume_kernel`, which clears IF and does not restore it. A
    // shell-context caller entered with IF=1 and is entitled to get it back —
    // the LAPIC timer has to keep ticking for everything the caller does
    // next — so the entry state is saved here and restored on every exit.
    let flags_in: u64;
    // SAFETY: `pushfq`/`pop` touch no memory the compiler does not know about.
    unsafe {
        core::arch::asm!("pushfq; pop {}", out(reg) flags_in, options(nomem, nostack));
    }
    let stepped = sched_step_once_inner();
    if flags_in & 0x200 != 0 {
        // SAFETY: restores the caller's own IF=1; no state is touched.
        unsafe {
            core::arch::asm!("sti", options(nomem, nostack));
        }
    }
    stepped
}

fn sched_step_once_inner() -> bool {
    let cpu = this_cpu();
    let head = {
        let mut sg = lock_sched();
        expire_sleepers(&mut sg);
        expire_recv_deadlines(&mut sg);
        runq_peek_for(&mut sg, cpu)
    };
    let Some(tid) = head else {
        idle_spin();
        return false;
    };
    loop {
        // A thread that died while queued is already at its final scheduling
        // point; there is nothing to advance it to.
        if thread_is_dead(tid) {
            return true;
        }
        // Anything other than Runnable means the thread has already left the
        // runqueue of its own accord (it blocked, slept, or was killed), which
        // *is* the voluntary point this step was advancing it to.
        let still_runnable = {
            let mut sg = lock_sched();
            threads(&mut sg)[tid as usize].state == ThreadState::Runnable
        };
        if !still_runnable {
            return true;
        }
        match sched_step_pick(Some(tid)) {
            // The timer took the CPU: this is not the step's end, so give the
            // thread straight back to itself. Re-ordering here — letting the
            // FIFO's next thread run instead — would let a preemption change
            // who reaches the next voluntary point first, which is the one
            // thing the single-step contract promises it cannot do.
            StepOutcome::Preempted => {
                sched().preempt_skips = sched().preempt_skips.saturating_add(1);
                continue;
            }
            StepOutcome::Voluntary => return true,
            // Only reachable if the pinned thread left the runqueue between
            // the check above and the pick. It has reached a scheduling point
            // either way, so the step is over.
            StepOutcome::Idle => return true,
        }
    }
}

/// Can the scheduler still make progress without this CPU doing anything?
///
/// True when some thread is Runnable or Running *anywhere* (on this CPU's queue,
/// on another CPU's, or mid-run on another CPU), or when a thread is parked on a
/// timer deadline that [`expire_sleepers`] or [`expire_recv_deadlines`] will
/// honour when the tick arrives.
///
/// [`drive_until_dead`] uses this to decide whether an idle step is evidence of a
/// stuck scheduler. It is not, if progress is possible elsewhere -- and that case
/// is not hypothetical: on a 2-CPU profile the child `join` is driving can run on
/// the *other* CPU, so this CPU idles for the whole of the child's life and every
/// idle is misread. `b3e838b` reports that signature on a 2-CPU run -- `wait:
/// pid=2 tid=2 did not finish, giving up` at iter=28 of 40 in
/// `interrupt.slow_write_probe`, of a child that then went on to finish. This
/// tree's own capture of the same give-up is the sleeping arm, recorded at
/// ipctest.rs:6217-6229 and asserted gone by `proc.wait_bounds_a_sleeping_child`.
///
/// Lock discipline, re-derived here rather than taken on trust: this takes
/// `lock_sched()` and reads `threads()` under it, which is [`expire_sleepers`]'s
/// body (proc.rs:2302-2320) reached one level up -- the same `tick_now()` read, the same
/// `1..MAX_THREADS` range that skips `IDLE_TID`, the same `present`/`state`/
/// `wake_tick` and `recv_deadline` fields. Those functions do *not* take the lock
/// themselves; their own docs say "Lock must be held", and it is
/// `sched_step_pick` (proc.rs:3355) that holds it across both calls, at proc.rs:3363-3365.
/// So this is an established access pattern under an established lock, not a new
/// nesting level: every [`sched_step`] in the same drive loop already takes and
/// drops `SCHED_LOCK` once per iteration, and `join` -- the only caller of
/// [`drive_until_dead`] -- holds no guard where it calls it (proc.rs:4624).
/// `SCHED_LOCK` is an `IrqDiagSpinLock`, whose `lock` masks interrupts before it
/// spins (sync_diag.rs:902), so the guard cannot be preempted by the tick
/// handler taking the same lock underneath it.
///
/// The two deadline arms compare a deadline armed against one CPU's tick counter
/// with *this* CPU's `tick_now()`, and `tick_now` is per-CPU (proc.rs:1937-1943) -- so on
/// a multicore run a sleeper armed elsewhere can be misread. That comparison is
/// `expire_sleepers`' own (proc.rs:2223), inherited rather than introduced, and
/// the answer here is only advisory: pessimistically it reproduces the pre-fix
/// give-up, optimistically it costs the extra tick bound. Neither runs unbounded.
/// Making the arms exact means a global tick base, which is a different change
/// than this one.
fn scheduler_has_pending_progress() -> bool {
    let mut sg = lock_sched();
    let now = tick_now();
    for tid in 1..MAX_THREADS {
        let t = &threads(&mut sg)[tid];
        if !t.present {
            continue;
        }
        match t.state {
            ThreadState::Runnable | ThreadState::Running => return true,
            ThreadState::Sleeping if t.wake_tick > now => return true,
            ThreadState::Blocked if t.recv_deadline > now => return true,
            ThreadState::Blocked if t.waitq_active && t.waitq_deadline_ms != 0 => return true,
            _ => {}
        }
    }
    false
}

/// Drive the scheduler until `tid` is dead. Returns false if it gave up (the
/// thread is parked and nothing else will ever wake it).
fn drive_until_dead(tid: u16, generation: u32) -> bool {
    if sched().in_loop {
        // Re-entry would mean a syscall blocked inside a scheduler call.
        crate::kprintln!("sched: BUG - nested scheduler loop");
        return false;
    }
    // Same contract as [`sched_step_once`]: every step inside the loop hands
    // the CPU back through `resume_kernel`, which clears IF for good. The
    // caller's interrupt state is restored on exit, so a shell-context driver
    // (and every tick-based deadline after it) keeps its timer.
    let flags_in: u64;
    // SAFETY: `pushfq`/`pop` touch no memory the compiler does not know about.
    unsafe {
        core::arch::asm!("pushfq; pop {}", out(reg) flags_in, options(nomem, nostack));
    }
    sched().in_loop = true;
    let mut idle_budget = IDLE_SPIN_BUDGET;
    let drive_started = tick_now();
    let done = loop {
        let gone = {
            let mut sg = lock_sched();
            thread_gone_locked(&mut sg, tid, generation)
        };
        if gone {
            break true;
        }
        if !sched_step() {
            if scheduler_has_pending_progress() {
                // Something can still run: a thread queued on another CPU, or
                // one parked on a deadline the clock will honour. Idling here is
                // waiting, not wedging, so bound it in the guest clock rather
                // than spending the livelock budget on it.
                if tick_now().wrapping_sub(drive_started) >= DRIVE_TICK_BUDGET {
                    crate::kprintln!(
                        "wait: tid={tid} still live after drive tick budget ({} ticks)",
                        DRIVE_TICK_BUDGET
                    );
                    sched().timeouts += 1;
                    break false;
                }
            } else {
                idle_budget -= 1;
                if idle_budget == 0 {
                    sched().timeouts += 1;
                    break false;
                }
            }
        }
    };
    sched().in_loop = false;
    if flags_in & 0x200 != 0 {
        // SAFETY: restores the caller's own IF=1; no state is touched.
        unsafe {
            core::arch::asm!("sti", options(nomem, nostack));
        }
    }
    done
}

// ── Spawn / run / wait ─────────────────────────────────────────────────────

/// The Gate 5A scheduler loop for an application processor.
///
/// Called by `smp::ap_enter_scheduler` after the CPU claimed its
/// `Parked -> Scheduling` transition and armed its own timer. It never
/// returns: the CPU runs its own runqueue forever, exactly like the BSP runs
/// its shell/wait-driven loop. The `in_loop` guard is per-CPU (`sched()`
/// resolves the executing CPU's slot), so an AP entering the loop does not
/// interfere with the BSP's use of `drive_until_dead`.
///
/// There is deliberately no exit and no idle budget: an AP with an empty
/// queue idles in [`idle_spin`], which observes cross-CPU reschedule requests
/// and sleeps, and picks work up again when a wakeup or a steal lands.
pub fn sched_loop_ap() -> ! {
    {
        let _g = lock_sched();
        sched().in_loop = true;
    }
    loop {
        sched_step();
    }
}

/// Load `name` from the embedded registry, allocate a PCB **and** a thread, and
/// make it runnable. Returns the new pid.
///
/// This does *not* run the program: it is queued and runs when the scheduler
/// next picks it, which is what makes two programs able to make progress at
/// the same time. `wait` (and therefore `run`) drives the scheduler until the
/// process finishes.
/// A capability to install into a freshly spawned process's own handle
/// table before it can possibly run -- see [`spawn_with_grants`].
pub struct HandleGrant {
    pub kind: crate::ipc::ObjectKind,
    pub object_id: u64,
    pub rights: crate::ipc::Rights,
}

pub fn spawn(name: &str, args: &[&str]) -> Result<u16, &'static str> {
    spawn_with_grants(name, args, &[]).map(|(pid, _handles)| pid)
}

/// Spawn a process and install `grants` into *its own* handle table before
/// its thread is ever pushed onto a runqueue -- the one instant a fresh pid
/// exists but cannot yet be dispatched to any CPU, on this or any other core.
///
/// This is the startup-grant mechanism `docs/CLAUDE_IPC_CONTRACT.md` and
/// `docs/CLAUDE_NEXT_IPC_PLAN.md` both call for: a kernel-internal caller
/// (a test harness constructing a port with `ipc::port_create()`, not a
/// syscall) needs a way to hand a *new, capability-checked name* for that
/// port to a process it is about to create, without ever exposing the raw
/// port id itself as something the child could use directly. The grant list
/// is applied while still holding the same `table()` borrow that just
/// retired the old names, keeping slot generations. Grants are installed
/// before the thread becomes runnable.
///
/// Returns the handles in the same order as `grants`. Rollback on failure: if a
/// grant cannot be applied -- a `Port` grant naming an id that no longer lives,
/// or (unreachable in practice, see the note in the body) a table that cannot
/// hold the list -- the whole spawn is aborted, every reference this function
/// took is given back, and the process is torn down as if it had never been
/// created; no half-granted process is ever left runnable. This mirrors the
/// existing rollback discipline `spawn` itself already uses for `alloc_pid` and
/// `alloc_tid` failures, extended to cover the one new failure mode this adds.
///
/// Ports are reference-counted and files are not, and that difference is what a
/// grant list may safely contain:
///
/// - `Port`: every live handle naming a port holds one reference on it -- this
///   function takes that reference when it installs the handle, and
///   [`close_handle_for`] and [`reap`] give it back -- so a port outlives its
///   creator while any holder remains, and closing one holder's handle does not
///   close it for the others. Two live processes naming one port is therefore a
///   supported state, reachable from userspace through [`grant_port_handle`]
///   (`SYS_IPC_GRANT`) as well as from two entries in this list.
/// - `File`: there is no reference count. `fileio`'s per-slot state is allocated
///   per open and freed on close, so closing any one holder's handle closes it
///   for every other holder too
///   (`kernel/src/ipctest.rs::test_file_shared_grant_close_affects_other_holder`
///   reproduces and documents this). Unlike the port case it is *not* reachable
///   from userspace: no syscall duplicates or transfers a `File` handle --
///   `transfer` exists in [`crate::ipc`] with no syscall behind it, and every
///   `SYS_FILE_OPEN`/`SYS_FILE_CREATE` takes a fresh `fileio` slot that names its
///   own object -- so a shared File is only ever constructed here, by passing
///   more than one `HandleGrant` with the same File `object_id`, which only the
///   test above does.
///
/// Before any future syscall exposes File sharing (duplicate/transfer/inherit on
/// fork), `fileio`'s per-slot state needs a real reference count -- incremented
/// wherever a grant or duplicate names an already-open slot, decremented (not
/// unconditionally closed) by `close_handle`'s File-kind arm and by `proc::reap`'s
/// cleanup loop, with the underlying `FileSystem::close` only actually invoked at
/// zero. Not built here: building it now, for an interface that does not exist
/// yet, would be speculative surface with nothing to test it against. This
/// paragraph is the surfaced policy decision the mission's Phase 4 checkpoint
/// asked for.
pub fn spawn_with_grants(
    name: &str,
    args: &[&str],
    grants: &[HandleGrant],
) -> Result<(u16, alloc::vec::Vec<crate::ipc::Handle>), &'static str> {
    spawn_with_grants_affinity(
        name,
        args,
        grants,
        None,
        sched_model::SchedClass::Normal,
        default_quotas_for_class(sched_model::SchedClass::Normal),
    )
}

/// Return the process identity established under the publication lock.
/// A later pid_pack(pid) could instead identify a replacement process.
pub(crate) fn spawn_service(
    name: &str,
    args: &[&str],
    grants: &[HandleGrant],
) -> Result<(u64, alloc::vec::Vec<crate::ipc::Handle>), &'static str> {
    let class = sched_model::SchedClass::Normal;
    spawn_profile(name, args, grants, None, class, default_quotas_for_class(class), None)
}

/// Spawn a process with startup handle grants and a specific [`SchedClass`] (`M1-2`).
pub fn spawn_with_grants_and_class(
    name: &str,
    args: &[&str],
    grants: &[HandleGrant],
    class: sched_model::SchedClass,
) -> Result<(u16, alloc::vec::Vec<crate::ipc::Handle>), &'static str> {
    spawn_with_grants_affinity(
        name,
        args,
        grants,
        None,
        class,
        default_quotas_for_class(class),
    )
}

/// Spawn a process with startup handle grants, optional explicit affinity
/// mask, and [`SchedClass`] installed atomically before runqueue publication
/// (`M1-6`).
pub fn spawn_with_grants_affinity_and_class(
    name: &str,
    args: &[&str],
    grants: &[HandleGrant],
    affinity: Option<u32>,
    class: sched_model::SchedClass,
) -> Result<(u16, alloc::vec::Vec<crate::ipc::Handle>), &'static str> {
    if let Some(mask) = affinity {
        if mask == 0 {
            return Err("empty affinity mask");
        }
    }
    spawn_with_grants_affinity(
        name,
        args,
        grants,
        affinity,
        class,
        default_quotas_for_class(class),
    )
}

/// Spawn a process with startup handle grants, optional affinity, [`SchedClass`],
/// and explicit [`ResourceQuotas`] (`M2-1`).
pub fn spawn_with_grants_quotas_and_class(
    name: &str,
    args: &[&str],
    grants: &[HandleGrant],
    affinity: Option<u32>,
    class: sched_model::SchedClass,
    quotas: ResourceQuotas,
) -> Result<(u16, alloc::vec::Vec<crate::ipc::Handle>), &'static str> {
    if let Some(mask) = affinity {
        if mask == 0 {
            return Err("empty affinity mask");
        }
    }
    spawn_with_grants_affinity(name, args, grants, affinity, class, quotas)
}

/// Spawn a process pinned to `cpu` with a specific [`SchedClass`] (`M1-2`).
pub(crate) fn spawn_pinned_with_class(
    name: &str,
    args: &[&str],
    cpu: usize,
    class: sched_model::SchedClass,
) -> Result<u16, &'static str> {
    if cpu >= crate::percpu::MAX_CPUS {
        return Err("affinity CPU is out of range");
    }
    if !cpu_schedules(cpu) {
        return Err("affinity CPU is not scheduling");
    }
    spawn_with_grants_affinity(
        name,
        args,
        &[],
        Some(1u32 << cpu),
        class,
        default_quotas_for_class(class),
    )
    .map(|(pid, _)| pid)
}

/// Spawn a process with an explicit affinity mask and [`SchedClass`] (`M1-2`).
pub(crate) fn spawn_with_affinity_and_class(
    name: &str,
    args: &[&str],
    affinity: u32,
    class: sched_model::SchedClass,
) -> Result<u16, &'static str> {
    if affinity == 0 {
        return Err("empty affinity mask");
    }
    spawn_with_grants_affinity(
        name,
        args,
        &[],
        Some(affinity),
        class,
        default_quotas_for_class(class),
    )
    .map(|(pid, _)| pid)
}

/// Spawn a process whose affinity is installed before its thread is published
/// to any runqueue. Tests use this when the CPU on which the first instruction
/// runs is part of the assertion.
pub(crate) fn spawn_pinned(name: &str, args: &[&str], cpu: usize) -> Result<u16, &'static str> {
    if cpu >= crate::percpu::MAX_CPUS {
        return Err("affinity CPU is out of range");
    }
    if !cpu_schedules(cpu) {
        return Err("affinity CPU is not scheduling");
    }
    spawn_with_grants_affinity(
        name,
        args,
        &[],
        Some(1u32 << cpu),
        sched_model::SchedClass::Normal,
        default_quotas_for_class(sched_model::SchedClass::Normal),
    )
    .map(|(pid, _)| pid)
}

fn spawn_with_grants_affinity(
    name: &str,
    args: &[&str],
    grants: &[HandleGrant],
    affinity: Option<u32>,
    class: sched_model::SchedClass,
    quotas: ResourceQuotas,
) -> Result<(u16, alloc::vec::Vec<crate::ipc::Handle>), &'static str> {
    spawn_profile(name, args, grants, affinity, class, quotas, None)
        .map(|(key, handles)| (key as u16, handles))
}

/// Publish a fresh, CPU-zero test worker with its supervisor's ledger
/// already attached. Failed setup leaves the reservation with the caller.
pub(crate) fn spawn_capped_worker(
    ledger: &mut Option<sched_model::cpu_budget::Budget>,
) -> Result<u16, &'static str> {
    if this_cpu() != 0 || !ledger.as_ref().is_some_and(|b| b.idle() && b.pinned() && b.mask() == 1) {
        return Err("invalid worker reservation");
    }
    let class = sched_model::SchedClass::Normal;
    spawn_profile("schedtask", &["budget-capped"], &[], Some(1), class,
        default_quotas_for_class(class), Some(ledger)).map(|(key, _)| key as u16)
}

/// A supervisor may move a pinned ledger, never clone or clear its credit.
/// A dead thread can still be returning through finish_thread on a peer.
pub(crate) fn take_finished_budget(key: u64) -> Option<sched_model::cpu_budget::Budget> {
    let mut sg = lock_sched();
    let pid = resolve_pid_locked(&mut sg, key).ok()?;
    if pid == 0 || pid_pack_locked(&mut sg, pid) != key {
        return None;
    }
    if threads(&mut sg).iter().skip(1).any(|t| t.present && t.pid == pid
        && (!t.state.is_dead() || t.run_cpu != NO_CPU)) {
        return None;
    }
    let p = &mut table(&mut sg)[pid as usize];
    if p.reaping || !matches!(p.state, S_ZOMBIE | S_KILLED)
        || !p.cpu_budget.as_ref().is_some_and(|b| b.pinned() && b.idle())
    {
        return None;
    }
    p.cpu_budget.take()
}

pub(crate) struct BudgetSample {
    pub state: ThreadState,
    pub exit: i64,
    pub yields: u64,
    pub wake: u64,
    pub stopped: u64,
    pub capped: bool,
    pub usage: Option<sched_model::cpu_budget::Usage>,
}

/// Sample at a scheduler boundary. Only CPU zero may drive this cohort.
pub(crate) fn budget_sample(key: u64) -> Option<BudgetSample> {
    let mut sg = lock_sched();
    let pid = resolve_pid_locked(&mut sg, key).ok()?;
    if pid == 0 || this_cpu() != 0 || pid_pack_locked(&mut sg, pid) != key {
        return None;
    }
    let p = &table(&mut sg)[pid as usize];
    if p.reaping { return None; }
    let main_tid = p.thread;
    let usage = p.cpu_budget.as_ref().map(|b| b.usage());
    let capped = p.cpu_budget.as_ref().is_some_and(|b| !b.eligible(0, budget_clock()));
    // Stage E4b: the live main thread, else the first live thread, that is
    // off-CPU with affinity exactly CPU 0; a finished single thread as before.
    let views = thread_views(&mut sg, pid);
    let tid = rules::select_budget_sample_tid(main_tid, &views)? as usize;
    let t = threads(&mut sg).get(tid)?;
    if !t.present || t.pid != pid || t.run_cpu != NO_CPU || t.affinity != 1 {
        return None;
    }
    Some(BudgetSample { state: t.state, exit: t.exit_code, yields: t.yields,
        wake: t.wake_tick, stopped: t.start_tick, capped, usage })
}

/// Stage E4c1: reset one thread-table slot to a fresh, blocked thread of
/// `pid` (the slot's generation advances). The one place a new thread's
/// FPU state and FS base are reset; `spawn_profile` calls it today, and the
/// child spawn of a later stage calls it before it sets the entry state.
/// Under `sched.runq`: the caller passes the slot borrowed from its guard.
fn init_thread_slot_locked(t: &mut Thread, tid: u16, pid: u16, name: &str, cr3: u64, entry: u64) {
    t.present = true;
    t.tid = tid;
    t.pid = pid;
    t.generation += 1; // alloc_tid retires exhausted slots
    t.name = fresh_name(name);
    t.state = ThreadState::Blocked;
    t.exit_code = 0;
    t.frame = ThreadFrame::empty();
    t.fpu.init_clean();
    t.fs_base = 0;
    t.has_ctx = false;
    t.cr3 = cr3;
    t.entry = entry;
    t.user_rsp = 0;
    t.argc = 0;
    t.argv = 0;
    t.sched_count = 0;
    t.switches = 0;
    t.yields = 0;
    t.ticks = 0;
    t.start_tick = 0;
    t.slice_overruns = 0;
    t.preemptions = 0;
    t.wake_tick = 0;
    t.blocked_on = 0;
    t.wakeups = 0;
    t.has_pending = false;
    t.pending_len = 0;
    t.recv_buf = 0;
    t.recv_len = 0;
    t.held_port = 0;
    t.waitq_active = false;
    t.waitq_gen = 0;
    t.waitq_bucket = 0;
    t.waitq_deadline_ms = 0;
    t.waitq_has_result = false;
    t.waitq_result = 0;
    t.waitq_cleanup = None;
    t.affinity = AFFINITY_ALL;
    t.assigned_cpu = NO_CPU;
    t.run_cpu = NO_CPU;
    t.last_cpu = NO_CPU;
    t.cpu_mask = 0;
    t.migrations = 0;
    t.sched_class = sched_model::SchedClass::Normal;
    t.kill_requested = false;
    t.kill_code = 0;
    t.exit_group_op = None;
    t.exit_group_id = None;
}

fn spawn_profile(
    name: &str,
    args: &[&str],
    grants: &[HandleGrant],
    affinity: Option<u32>,
    class: sched_model::SchedClass,
    quotas: ResourceQuotas,
    ledger: Option<&mut Option<sched_model::cpu_budget::Budget>>,
) -> Result<(u64, alloc::vec::Vec<crate::ipc::Handle>), &'static str> {
    let quotas = clamp_quotas(quotas);
    // Checked before anything is allocated, not after: a fresh process's
    // handle table always starts with at least `quotas.max_handles` free slots,
    // so a grant list within that bound can never fail to apply later in this
    // function.
    if grants.len() > crate::ipc::MAX_HANDLES || grants.len() > quotas.max_handles as usize {
        return Err("more startup grants than a fresh handle table can hold");
    }
    let blob = embedded::find(name).ok_or("unknown program")?;
    // Reserve before creating an image or taking any shared-memory references.
    // Every subsequent push corresponds to one memory grant, so it cannot grow.
    let memory_grants = grants
        .iter()
        .filter(|g| g.kind == crate::ipc::ObjectKind::Memory)
        .count();
    let mut shm_refs_taken = spawn_refs::reserve(memory_grants, |refs, count| {
        refs.try_reserve_exact(count).map_err(|_| ())
    })?;
    // All three ledgers are bounded by the number of startup grants. Reserve
    // before loading or publishing a process and before taking references.
    let (mut granted, mut refs_taken, mut files) =
        spawn_refs::reserve_grant_buffers(grants.len(), |v, count| {
            v.try_reserve_exact(count).map_err(|_| ())
        })?;
    // Final handle values are not known yet. Reserve every argument buffer now,
    // including enough decimal space for substitutions, before taking resources.
    let (mut owned_args, mut arg_refs) = spawn_args::reserve(
        args,
        grants.len(),
        |v, count| v.try_reserve_exact(count).map_err(|_| ()),
        |v, count| v.try_reserve_exact(count).map_err(|_| ()),
        |s, bytes| s.try_reserve_exact(bytes).map_err(|_| ()),
    )?;
    let exports: [elf::Export; 1] = [("aios_syscall", syscall::syscall_address())];
    let mut image = elf::load(blob, &exports)?;

    // Interrupt delivery must work while this process is the current one, so
    // hand its address space the APIC MMIO windows before anything runs.
    // The fixture storage device's MMIO windows need the identical
    // treatment for the identical reason (see `map_interrupt_mmio`'s doc
    // comment and `fileio::STORAGE_MMIO`): a file syscall runs on whichever
    // process is current, not in a dedicated kernel address space.
    if let Some(aspace) = image.address_space.as_ref() {
        map_interrupt_mmio(aspace);
        map_storage_mmio(aspace);
    }

    let (run_base, run_pages) = image.stack_run();
    let guard_pages = run_pages.saturating_sub(image.stack_pages());
    let usable_phys = run_base.saturating_add(guard_pages.saturating_mul(4096));
    let reap_runs = match reap_storage::prepare_runs(
        &image.regions,
        (image.stack_base(), usable_phys, image.stack_pages()),
        |vaddr, phys, pages| shootdown_rt::ReclaimRun { vaddr, pages, phys },
        |v, count| v.try_reserve_exact(count).map_err(|_| ()),
    ) {
        Ok(runs) => runs,
        Err(e) => {
            image.release();
            return Err(e);
        }
    };

    // Claim the slots under the guard, then drop it before `image.release`.
    // That release frees frames through the PMM lock (rank 2), which is
    // outside `sched.runq` (rank 3).
    let reserved = {
        let mut sg = lock_sched();
        match alloc_pid(&mut sg) {
            Err(e) => Err(e),
            Ok(pid) => match alloc_tid(&mut sg) {
                Err(e) => {
                    release_pid(&mut sg, pid);
                    Err(e)
                }
                Ok(tid) => {
                    table(&mut sg)[pid as usize].thread = tid;
                    threads(&mut sg)[tid as usize].pid = pid;
                    Ok((pid, tid))
                }
            },
        }
    };
    let (pid, tid) = match reserved {
        Ok(pair) => pair,
        Err(e) => {
            image.release();
            return Err(e);
        }
    };

    // The shootdown slot is keyed by pid, so it is taken the moment the pid is
    // — before the address space is published to the table, and therefore
    // before any CPU can be dispatched into it.
    shootdown_rt::register_space(pid);

    let cr3 = image
        .address_space
        .as_ref()
        .map(|aspace| aspace.pml4_phys())
        .unwrap_or_else(mm::kernel_pml4);
    // Accessors, not fields: `Image` owns a guarded `UserStack`, so the usable
    // range and the whole run are computed rather than stored.
    let stack_base = image.stack_base();
    let stack_pages = image.stack_pages();
    let stack_phys = image.stack_phys();
    let entry = image.entry;

    for (idx, g) in grants.iter().enumerate() {
        if g.kind == crate::ipc::ObjectKind::Memory {
            if let Err(why) = crate::mm::shared_channel::add_handle_ref(g.object_id) {
                crate::kprintln!(
                    "spawn: startup grant refused: grant {idx} names {:?} object {:#x}, which shm rejects ({why})",
                    g.kind, g.object_id
                );
                for id in shm_refs_taken {
                    let _ = crate::mm::shared_channel::release_handle_ref(id);
                }
                image.release();
                // The pid is still reserved, so no other spawn can reuse this
                // lifecycle slot until its shootdown registration is gone.
                shootdown_rt::destroy_space(pid);
                {
                    let mut sg = lock_sched();
                    release_tid(&mut sg, tid);
                    release_pid(&mut sg, pid);
                }
                return Err(
                    "startup grant could not be applied (table full, or an object that no longer exists)",
                );
            }
            shm_refs_taken.push(g.object_id);
        }
    }

    let published_owner;
    let granted_res: Result<alloc::vec::Vec<crate::ipc::Handle>, alloc::vec::Vec<u64>> = {
        // One critical section for the process record, its handle table, and the
        // port references those handles name. `ipc_state()`'s documented
        // precondition is that the caller already holds the scheduler lock, and
        // that is not the only reason the lock is taken here: `p.present` is set
        // true at the top of this block, so without it a concurrent
        // `handles_naming_port` or `reap` on another CPU would be writing this
        // same slot through its own `&mut`. The grant ledgers were reserved
        // before loading, so their pushes do not allocate under this lock.
        let mut sg = lock_sched();
        init_thread_slot_locked(&mut threads(&mut sg)[tid as usize], tid, pid, name, cr3, entry);
        let procs = table(&mut sg);
        let p = &mut procs[pid as usize];
        p.present = true;
        p.retained = false;
        p.entry = image.entry;
        // Read the stack geometry before `regions` is moved out: the usable
        // range (what the process may touch) and the whole run (what must be
        // freed) are different questions with different answers.
        p.stack_base = image.stack_base();
        p.stack_pages = image.stack_pages();
        let (run_base, run_pages) = image.stack_run();
        p.stack_run_base = run_base;
        p.stack_run_pages = run_pages;
        p.regions = image.regions;
        p.reap_runs = reap_runs;
        p.name = fresh_name(name);
        p.state = S_RUNNING;
        // Monotonic per slot: a pid captured before this slot's previous
        // occupant was reaped can never match again.
        p.generation += 1; // alloc_pid retires exhausted slots
        published_owner = u64::from(pid) | (u64::from(p.generation) << 32);
        p.cpu_budget = None;
        p.caps = syscall::CAP_CONSOLE_WRITE
            | syscall::CAP_CONSOLE_READ
            | syscall::CAP_IPC
            | syscall::CAP_FILE;
        p.exit_code = 0;
        p.thread = tid;
        p.live_threads = 1;
        p.thread_stacks = NO_THREAD_STACKS;
        let published = image
            .address_space
            .as_ref()
            .map(|a| a.pml4_phys())
            .unwrap_or(0);
        p.address_space = image.address_space.take();
        publish_pml4(pid, published);
        p.aspace_pins = 0;
        p.aspace_sealed = false;
        p.reaping = false;
        p.handles.retire_entries();
        // Every per-process resource is stamped here, and the port counter
        // belongs with them: pids are recycled, and a count that survived into
        // the next occupant's slot would hand it a smaller allowance for no
        // reason at all. The quota test caught this - the flood reported 31
        // because the program that ran just before it, in the same recycled
        // slot, had already created one port.
        p.ports = 0;
        p.quotas = quotas;
        p.shm_frames = shm_model::ShmFrameUsage::EMPTY;
        p.shm_regions_created = 0;
        p.open_files = 0;
        // The port ledger is only needed for rollback; on success the
        // references belong to the installed handles.
        let mut grant_failed = false;
        for (idx, g) in grants.iter().enumerate() {
            if g.kind == crate::ipc::ObjectKind::File {
                let usage = proc_usage(p);
                if shm_model::check_open_file_quota(p.quotas, usage).is_err() {
                    crate::kprintln!(
                        "spawn: startup grant refused: open-file quota exceeded at grant {idx}"
                    );
                    grant_failed = true;
                    break;
                }
            }
            let h = match p
                .handles
                .allocate_with_object(g.kind, g.object_id, g.rights)
            {
                Some(h) => h,
                None => {
                    // The two arms of `grant_failed` are different defects with
                    // one shared caller-facing message, and the message cannot
                    // say which it hit. Naming the arm, the grant index and the
                    // object on the console is what makes a refusal attributable
                    // without changing the `&'static str` contract every caller
                    // already compiles against.
                    crate::kprintln!(
                        "spawn: startup grant refused: slot table full at grant {idx} (kind={:?}, object={:#x}, {} slots requested)",
                        g.kind,
                        g.object_id,
                        grants.len()
                    );
                    grant_failed = true;
                    break;
                }
            };
            if g.kind == crate::ipc::ObjectKind::File {
                p.open_files = p.open_files.saturating_add(1);
            }
            if g.kind == crate::ipc::ObjectKind::Port {
                // A handle that names a port *is* one of that port's references:
                // that is the invariant `close_handle_for` and `reap` unwind
                // against. Installing the handle without counting it would leave
                // the queue reachable through a live handle while its count says
                // nothing holds it, so the first unrelated release on that port
                // would reclaim it out from under the child. A `Port` grant is
                // also the only one that can fail: `File` objects have no
                // registry count to take, and `add_ref` refuses an id that no
                // longer names a live port.
                if let Err(why) = crate::ipc::ipc_state().add_ref(g.object_id) {
                    crate::kprintln!(
                        "spawn: startup grant refused: grant {idx} names {:?} object {:#x}, which the registry rejects ({why})",
                        g.kind, g.object_id
                    );
                    grant_failed = true;
                    break;
                }
                refs_taken.push(g.object_id);
            }
            granted.push(h);
        }
        if grant_failed {
            for port in refs_taken {
                crate::ipc::ipc_state().release_ref(port);
            }
            for object_id in p.handles.entries_naming_object_kind(crate::ipc::ObjectKind::File) {
                files.push(object_id);
            }
            p.handles.retire_entries();
            p.open_files = 0;
            // Keep the PML4 published: reap_user_memory classifies mappings
            // through pml4_of and clears it only after reclamation completes.
            p.state = S_ZOMBIE;
            let t = &mut threads(&mut sg)[tid as usize];
            t.state = ThreadState::Terminated;
            t.exit_code = -1;
            // Keep the slots reserved. The production reap path below owns
            // the image regions, stack, address space, and shootdown slot now.
            Err(files)
        } else {
            Ok(granted)
        }
    };
    let granted = match granted_res {
        Ok(g) => g,
        Err(files) => {
            for id in shm_refs_taken {
                let _ = crate::mm::shared_channel::release_handle_ref(id);
            }
            for object_id in files {
                if !crate::fileio::close(object_id) {
                    crate::kprintln!(
                        "spawn: startup grant rollback file object_id={object_id} close failed"
                    );
                }
            }
            // The process record already owns the loaded image at this point.
            // Reap it through the production teardown so regions, stack, page
            // tables, and the shootdown registration are all released. A
            // retention refusal has no caller-visible retry handle here, so
            // fail loudly instead of silently stranding reserved slots.
            if reap(pid).is_none() {
                panic!("spawn: startup grant rollback could not reap pid={pid}");
            }
            return Err(
                "startup grant could not be applied (table full, or a port that no longer exists)",
            );
        }
    };

    // Substitute any `$N` argument with the Nth granted handle's decimal
    // value, now that grants have actually been applied and their real
    // packed Handle values are known. This is what lets a spawned process
    // receive, via argv, the same capability-checked name for an object
    // that this call just installed into its own table -- without ever
    // needing the caller to predict a handle's numeric value in advance
    // (fragile: it would depend on HandleTable's internal slot-assignment
    // order staying exactly what it is today) or exposing the underlying
    // raw port id as something the child could use directly instead.
    spawn_args::fill(args, &granted, &mut owned_args, &mut arg_refs);

    // Build argv inside the process's own stack *before* it is ever entered,
    // while the kernel is still on its own CR3: once the process is running the
    // stack is only reachable through its page table, and switching to a
    // process page table outside of a syscall window would unmap the kernel
    // that is doing the switching. `build_argv` therefore writes the frames by
    // physical address and returns virtual addresses for Ring 3.
    let (argc, argv_ptr, rsp_init) =
        build_argv((stack_base, stack_pages), stack_phys, name, &arg_refs);

    {
        let mut sg = lock_sched();
        let p = &table(&mut sg)[pid as usize];
        if !p.present || p.reaping || p.thread != tid || p.generation != (published_owner >> 32) as u32 {
            return Err("process retired during publication");
        }
        let queued = {
            let t = &mut threads(&mut sg)[tid as usize];
            // A kill that landed after the process was published wins. Do not
            // resurrect the thread onto a runqueue.
            if t.present && t.pid == pid && t.state == ThreadState::Blocked && !t.kill_requested
                && (ledger.is_none() || t.resident_hold_cpu == NO_CPU)
            {
                if let Some(mask) = affinity {
                    t.affinity = mask;
                }
                t.sched_class = class;
                t.user_rsp = rsp_init;
                t.argc = argc;
                t.argv = argv_ptr;
                t.state = ThreadState::Runnable;
                true
            } else {
                false
            }
        };
        if queued {
            if let Some(owner) = ledger {
                table(&mut sg)[pid as usize].cpu_budget = owner.take();
            }
            runq_push(&mut sg, tid);
            notify_target_cpu(&mut sg, tid);
        }
    }
    crate::kprintln!(
        "sched: spawn pid={pid} tid={tid} name={name} entry=0x{entry:x} cr3=0x{cr3:x} rsp=0x{rsp_init:x}"
    );
    Ok((published_owner, granted))
}

/// Map the local APIC and I/O APIC MMIO windows into a process address space
/// as supervisor-only, non-executable pages.
///
/// Why this is needed: the kernel does **not** reload CR3 on a syscall or an
/// interrupt, so an IRQ taken while a process is current — from Ring 3, or
/// inside the syscall window — runs with *that process's* page tables.
/// `AddressSpace::new_user` only mirrors the identity range `0..mem_top`, and
/// the APIC windows sit above it (0xFEE0_0000 and 0xFEC0_0000), so without
/// this the EOI write in the timer handler would fault instead of
/// acknowledging the interrupt, and the handler would be re-entered forever.
///
/// The pages are mapped without the USER bit, so Ring 3 gains nothing: a load,
/// store or execution from that range still faults.
fn map_interrupt_mmio(aspace: &AddressSpace) {
    let windows = [
        crate::arch::x86_64::apic::lapic_base(),
        crate::arch::x86_64::ioapic::ioapic_base(),
    ];
    for base in windows {
        if base == 0 {
            continue;
        }
        // Register 1.30: `map_kernel_shared` answers with
        // `Result<(), VmError>`, and this per-spawn path is the only place
        // that verdict can surface. The consequence is loud -- the next timer
        // interrupt taken under this address space faults on an unmapped
        // LAPIC -- so the line exists to name the cause the fault will not,
        // and the window it failed for.
        if let Err(e) = aspace.map_kernel_shared(
            base,
            base,
            2,
            crate::mm::vmm::flags::PRESENT
                | crate::mm::vmm::flags::WRITABLE
                | crate::mm::vmm::flags::NXE,
        ) {
            crate::kprintln!("proc: interrupt mmio 0x{:x} not mapped: {:?}", base, e);
        }
    }
}

/// Map the fixture storage device's PCI capability regions (MMIO) into a
/// process address space, for the identical reason `map_interrupt_mmio`
/// exists: the kernel does not reload CR3 on a syscall, so a file syscall
/// runs with the calling process's own page table, which -- like the APIC
/// windows -- does not otherwise include a PCI BAR sitting above
/// `0..mem_top`. A no-op (nothing recorded yet, or no fixture device on this
/// machine) is a normal, expected case.
fn map_storage_mmio(aspace: &AddressSpace) {
    for window in crate::fileio::mmio_windows().into_iter().flatten() {
        let (base, len) = window;
        if base == 0 || len == 0 {
            continue;
        }
        let pages = (len as u64 + 4095) / 4096;
        // Register 1.30: same reason as `map_interrupt_mmio`. A refusal here
        // means a file syscall that touches the fixture device's BAR faults
        // instead of completing, which the storage battery would report as a
        // boot failure with no hint that the mapping is what was refused.
        if let Err(e) = aspace.map_kernel_shared(
            base,
            base,
            pages,
            crate::mm::vmm::flags::PRESENT
                | crate::mm::vmm::flags::WRITABLE
                | crate::mm::vmm::flags::NXE,
        ) {
            crate::kprintln!("proc: storage mmio 0x{:x} not mapped: {:?}", base, e);
        }
    }
}

/// Restrict `pid`'s thread to the CPUs in `mask` (bit `i` = cpu_id `i`).
///
/// Gate 5A's kernel-level affinity entry point, and its controlled-migration
/// primitive. The mask is a constraint on *future placements*, so it is
/// always safe to write under the lock, whatever the thread is doing:
///
/// * a queued thread (`run_cpu == NO_CPU`) is taken off its queue and
///   re-placed immediately, so `assign_cpu` honours the new mask at once;
/// * a thread mid-run on some CPU finishes its current slice where it is —
///   yanking it would race the CPU executing it — but its `finish_thread`
///   re-places it per the new mask at its next scheduling point, which the
///   LAPIC timer guarantees arrives. The reschedule IPI asks the owner to
///   reach that point promptly.
///
/// This is why a migration never waits: the wait loop this function once had
/// advanced only when the *calling* CPU's own scheduler gave it time, and a
/// short-lived target regularly completed its entire run — and exited —
/// before a single scheduling point was observed.
///
/// `mask == 0` is refused: a thread no CPU may run can only starve.
pub fn set_affinity(pid: u16, mask: u32) -> bool {
    if pid as usize >= MAX_PROCS || pid == 0 || mask == 0 {
        return false;
    }
    let owners = {
        let mut sg = lock_sched();
        let main_tid = {
            let p = &table(&mut sg)[pid as usize];
            if !p.present {
                return false;
            }
            if p.cpu_budget.as_ref().is_some_and(|b| mask & !b.mask() != 0
                || mask & ordinary_cpus(rt_isolated_cpus()) == 0
                || (b.pinned() && mask != b.mask()))
            {
                return false;
            }
            p.thread
        };
        if main_tid == 0 || main_tid as usize >= MAX_THREADS {
            return false;
        }
        // Stage E4b: every live thread of the process takes the mask, each
        // re-placed exactly as the single thread was. CPUs that hold one of
        // them are collected, without allocating, for the nudge below.
        let mut updated = false;
        // Every CPU index fits the u32 nudge mask (Stage E4b review).
        const _: () = assert!(percpu::MAX_CPUS <= u32::BITS as usize);
        let mut owners = 0u32;
        for tid in 1..MAX_THREADS as u16 {
            let was_resident = {
                let t = &mut threads(&mut sg)[tid as usize];
                if !t.present || t.pid != pid || t.state.is_dead() {
                    continue;
                }
                let was_resident = t.run_cpu;
                t.affinity = mask;
                was_resident
            };
            updated = true;
            if was_resident == NO_CPU && runq_take(&mut sg, tid) {
                runq_push(&mut sg, tid);
            }
            if was_resident != NO_CPU {
                percpu::cpu_slot(was_resident as usize).request_reschedule();
                if (was_resident as u32) < u32::BITS {
                    owners |= 1u32 << was_resident;
                }
            }
        }
        if !updated {
            return false;
        }
        owners
    };
    for cpu in 0..u32::BITS {
        if owners & (1u32 << cpu) != 0 {
            // Nudge the owning CPU toward its next scheduling point, where
            // `finish_thread` re-places the thread under the new mask.
            crate::arch::x86_64::smp::reschedule(cpu as usize);
        }
    }
    true
}

/// Drive the scheduler until `pid`'s thread is dead, and return its exit code
/// *without* releasing its resources.
///
/// `join` then `wait` is the usual pair: `join` lets the caller read the
/// thread's statistics while the slot is still populated, `wait` releases the
/// frames, the address space and the slots afterwards.
pub fn join(pid: u16) -> Option<i64> {
    if pid as usize >= MAX_PROCS || pid == 0 {
        return None;
    }
    let tid = {
        let mut sg = lock_sched();
        let p = &table(&mut sg)[pid as usize];
        if !p.present {
            return None;
        }
        let tid = p.thread;
        if tid == 0 || tid as usize >= MAX_THREADS {
            return None;
        }
        tid
    };
    // Stage E4c2: every thread of the process, not only the main one.
    if !drive_until_all_dead(pid) {
        crate::kprintln!("wait: pid={pid} tid={tid} did not finish, giving up");
        return None;
    }
    let mut sg = lock_sched();
    Some(process_exit_code_locked(&mut sg, pid, tid))
}

/// Stage E4c2: drive the scheduler until no thread of `pid` is live, one
/// live thread at a time (each wait is `drive_until_dead`'s, with its
/// budgets). False if a wait gave up. Bounded: a process holds at most 8
/// threads, and the loop gives up after `2 * MAX_THREADS` rounds. Stage
/// E6a: the target is chosen by the pure `next_live_thread_target`.
fn drive_until_all_dead(pid: u16) -> bool {
    for _ in 0..2 * MAX_THREADS {
        let next = {
            let mut sg = lock_sched();
            let mut slots = [(rules::ThreadView::default(), 0u32); MAX_THREADS];
            for (s, slot) in slots.iter_mut().enumerate().skip(1) {
                let t = &threads(&mut sg)[s];
                let view = rules::ThreadView { present: t.present, pid_matches: t.pid == pid, dead: t.state.is_dead(),
                                               ..rules::ThreadView::default() };
                *slot = (view, t.generation);
            }
            rules::next_live_thread_target(&slots)
        };
        let Some((s, generation)) = next else { return true };
        if !drive_until_dead(s, generation) {
            return false;
        }
    }
    false
}

/// Stage E4c2: the exit code `join` and the reap report. A process that
/// never spawned reports its main thread's code, as before; one that did
/// reports the process code, which the last thread to leave set (the same
/// rule as the `ps` row).
fn process_exit_code_locked(sg: &mut SchedGuard, pid: u16, tid: u16) -> i64 {
    let p = &table(sg)[pid as usize];
    if p.thread_stacks.iter().any(Option::is_some) {
        p.exit_code
    } else {
        threads(sg)[tid as usize].exit_code
    }
}

/// Reap a terminated process, releasing its frames and its thread slot.
/// Returns the exit code, driving the scheduler first if it is still alive.
pub fn wait(pid: u16) -> Option<i64> {
    let code = join(pid)?;
    reap(pid).or(Some(code))
}

struct ReapClaim {
    pid: u16,
    generation: u32,
}

impl Drop for ReapClaim {
    fn drop(&mut self) {
        let mut sg = lock_sched();
        let p = &mut table(&mut sg)[self.pid as usize];
        if p.generation == self.generation {
            p.reaping = false;
        }
    }
}

/// Release a dead process's frames, address space, handles and thread slot.
/// `pub` so the host source guards can check that process exit releases port
/// references by name. That check is otherwise unreachable, and dropping the
/// handle table without releasing the counts is a silent port leak.
pub fn reap(pid: u16) -> Option<i64> {
    reap_checked(pid, None)
}

pub(crate) fn reap_budget_child(key: u64) -> Option<i64> {
    reap_checked(key as u16, Some(key))
}

pub(crate) fn reap_service(key: u64) {
    let _ = reap_checked(key as u16, Some(key));
}

pub(crate) fn service_status(key: u64) -> crate::svcmgr_model::ServiceStatus {
    use crate::svcmgr_model::ServiceStatus::*;
    let pid = key as u16;
    let generation = (key >> 32) as u32;
    if pid == 0 || pid as usize >= MAX_PROCS || generation == 0 || key & 0xffff_0000 != 0 {
        return Pending;
    }
    let mut sg = lock_sched();
    let p = &table(&mut sg)[pid as usize];
    if p.generation != generation {
        // alloc_pid only reuses a slot after all teardown barriers drain.
        return if p.generation > generation { Retired } else { Pending };
    }
    if p.reaping || p.retained {
        return Pending;
    }
    if !p.present {
        return Retired;
    }
    // Stage E4b: the thread half over every thread of the process; with one
    // thread this is the single-thread rule unchanged.
    let main_tid = p.thread;
    let views = thread_views(&mut sg, pid);
    match rules::service_status_decision(main_tid, &views) {
        rules::ServiceDecision::Pending => Pending,
        rules::ServiceDecision::Alive => Alive,
        rules::ServiceDecision::Dead => Dead,
    }
}

fn reap_checked(pid: u16, owner: Option<u64>) -> Option<i64> {
    if pid == 0 || pid as usize >= MAX_PROCS {
        return None;
    }
    let (tid, generation) = {
        let mut sg = lock_sched();
        let (tid, generation) = {
            let p = &table(&mut sg)[pid as usize];
            if owner.is_some_and(|k| k != (u64::from(pid) | (u64::from(p.generation) << 32))) {
                return None;
            }
            if !p.present || p.reaping {
                return None;
            }
            (p.thread, p.generation)
        };
        // Stage E4c2: every thread of the process is dead, not only the main.
        if tid as usize >= MAX_THREADS || !thread_is_dead_locked(&mut sg, tid) || !all_threads_dead_locked(&mut sg, pid) {
            return None;
        }
        table(&mut sg)[pid as usize].reaping = true;
        (tid, generation)
    };
    let _claim = ReapClaim { pid, generation };
    // A remote CPU that faulted this thread may still be unwinding toward
    // `finish_thread`. The lock is not held: `finish_thread` needs it.
    // Stage E4c2: the main thread, then every other slot of the process.
    // Stage E5b: each slot with the generation read under the lock.
    let main_generation = {
        let mut sg = lock_sched();
        threads(&mut sg)[tid as usize].generation
    };
    if !wait_not_resident(tid, main_generation) {
        return None;
    }
    for s in 1..MAX_THREADS as u16 {
        let other = {
            let mut sg = lock_sched();
            let t = &threads(&mut sg)[s as usize];
            (s != tid && t.present && t.pid == pid).then_some(t.generation)
        };
        if let Some(g) = other {
            if !wait_not_resident(s, g) {
                return None;
            }
        }
    }

    // Close any file this process' handle table still names, before
    // anything else. Unlike ports (see `close_handle`'s note on the open
    // close/duplicate policy question), a File object's lifecycle is
    // defined fresh here: proactive reap-time cleanup, not lazy reclaim on
    // pid-slot reuse, is required so the fixed `MAX_OPEN_FILES` pool cannot
    // be exhausted by processes that die without closing what they opened.
    let open_files = {
        let mut sg = lock_sched();
        let p = &table(&mut sg)[pid as usize];
        reap_storage::snapshot_ids::<{ crate::ipc::MAX_HANDLES }>(
            p.handles.entries_naming_object_kind(crate::ipc::ObjectKind::File),
        )
    };
    for object_id in open_files.iter() {
        if !crate::fileio::close(object_id) {
            crate::kprintln!(
                "proc::reap: file object_id={object_id} flush failed at reap-time close"
            );
        }
    }

    shootdown_rt::retire_space(pid);
    if !drain_space(pid) {
        shootdown_rt::note_destroy_refused();
        crate::kprintln!(
            "shootdown: reap pid={pid} REFUSED: space still in use, frames and page tables retained"
        );
        return None;
    }

    // Close new SHM authorization and drain callers that already resolved this
    // PML4. Until pins reach zero, a delayed map/unmap could still walk tables
    // the reaper is about to free or the allocator could recycle.
    if !seal_aspace(pid, generation) {
        return None;
    }
    if !wait_for_aspace_pins(pid, generation) {
        reopen_aspace(pid, generation);
        shootdown_rt::note_destroy_refused();
        crate::kprintln!(
            "shootdown: reap pid={pid} REFUSED: address-space pins still active; page tables retained"
        );
        return None;
    }

    // Resolve retained global SHM unmaps before any private page, page-table
    // frame, or SHM handle reference is released. `forget_cr3` is deliberately
    // not a teardown shortcut: an incomplete unmap keeps its mapping reference
    // until a later global shootdown completes.
    let cr3 = {
        let mut sg = lock_sched();
        let p = &table(&mut sg)[pid as usize];
        p.address_space.as_ref().map(|space| space.pml4_phys())
    };
    if let Some(cr3) = cr3 {
        if let Err(e) = crate::mm::shared_channel::prepare_cr3_for_destroy(cr3) {
            reopen_aspace(pid, generation);
            shootdown_rt::note_destroy_refused();
            crate::kprintln!(
                "shootdown: reap pid={pid} RETAINED: {e}; SHM frames and page tables kept"
            );
            return None;
        }
    }

    // Move the prebuilt runs out under the scheduler lock. Every refused
    // teardown restores this exact allocation for retry; reclaim still runs
    // outside sched.runq and before frame reuse, in image-then-stack order.
    let (code, runs, stack_run_base, guard_pages, stacks) = {
        let mut sg = lock_sched();
        if !table(&mut sg)[pid as usize].present {
            return None;
        }
        let code = process_exit_code_locked(&mut sg, pid, tid);
        let p = &mut table(&mut sg)[pid as usize];
        let runs = core::mem::take(&mut p.reap_runs);
        let guard_pages = p.stack_run_pages.saturating_sub(p.stack_pages);
        (code, runs, p.stack_run_base, guard_pages, p.thread_stacks)
    };
    let runs = reap_storage::TakenRuns::new(runs, |runs| {
        let mut sg = lock_sched();
        let p = &mut table(&mut sg)[pid as usize];
        if p.present && p.generation == generation {
            p.reap_runs = runs;
        }
    });
    if let Err(e) = shootdown_rt::reap_user_memory(pid, runs.as_slice()) {
        reopen_aspace(pid, generation);
        shootdown_rt::note_destroy_refused();
        crate::kprintln!("shootdown: reap pid={pid} RETAINED: {e}; frames and page tables kept");
        return None;
    }
    if guard_pages > 0 && !mm::with(|fa| fa.free(stack_run_base, guard_pages)) {
        // Keep the record and stop here. The lines below zero
        // `stack_run_base`/`stack_run_pages`, which is the only thing a later
        // retry would free from - so dropping this refusal did not just leak
        // the guard run, it destroyed the evidence and made the leak
        // permanent. Retrying is the same path the two neighbours above take.
        reopen_aspace(pid, generation);
        shootdown_rt::note_destroy_refused();
        crate::kprintln!(
            "shootdown: reap pid={pid} RETAINED: guard free refused at 0x{stack_run_base:x} \
             ({guard_pages} pages); stack record kept"
        );
        return None;
    }
    // Stage E4c2: spawned-thread stacks. A mapped record (retired, or still
    // marked live by a thread that died off its CPU) is unmapped and its
    // usable frames reclaimed through `unmap_reclaim`, then its guard frame
    // is freed, all before the final flush. Each record is dropped as soon
    // as its frames are back, so a refused reap retries only what is left.
    for (i, rec) in stacks.iter().enumerate() {
        let Some(r) = rec else { continue };
        if r.state == rules::StackSlotState::RetiredUnmappedPendingFlush {
            continue;
        }
        let (lo, _) = crate::thread_model::usable_range(r.slot_tid, r.stack_pages);
        let guard = r.run_pages.saturating_sub(r.stack_pages);
        let usable_phys = r.run_base.saturating_add(guard.saturating_mul(4096));
        if let Err(e) = shootdown_rt::unmap_reclaim(pid, lo, r.stack_pages, usable_phys) {
            reopen_aspace(pid, generation);
            shootdown_rt::note_destroy_refused();
            crate::kprintln!("shootdown: reap pid={pid} RETAINED: {e}; thread stack {i} kept");
            return None;
        }
        if guard > 0 && !mm::with(|fa| fa.free(r.run_base, guard)) {
            reopen_aspace(pid, generation);
            shootdown_rt::note_destroy_refused();
            crate::kprintln!("shootdown: reap pid={pid} RETAINED: thread stack {i} guard free refused");
            return None;
        }
        drop_stack_record(pid, generation, i);
    }
    if let Err(e) = shootdown_rt::flush_before_destroy(pid) {
        reopen_aspace(pid, generation);
        shootdown_rt::note_destroy_refused();
        crate::kprintln!("shootdown: reap pid={pid} RETAINED: {e}; page tables kept");
        return None;
    }
    // Stage E4c2: frames already unmapped whose shootdown did not complete
    // are freed only now, after the full flush.
    for (i, rec) in stacks.iter().enumerate() {
        let Some(r) = rec else { continue };
        if r.state != rules::StackSlotState::RetiredUnmappedPendingFlush {
            continue;
        }
        if r.run_pages > 0 && !mm::with(|fa| fa.free(r.run_base, r.run_pages)) {
            reopen_aspace(pid, generation);
            shootdown_rt::note_destroy_refused();
            crate::kprintln!("shootdown: reap pid={pid} RETAINED: thread stack {i} pending frames free refused");
            return None;
        }
        drop_stack_record(pid, generation, i);
    }

    // Take the address space under the scheduler lock so `pml4_of` cannot
    // observe a half-moved `Option`. Destroy it only after the guard drops:
    // `destroy` calls the allocator and the vmm.
    let aspace = {
        let mut sg = lock_sched();
        let p = &mut table(&mut sg)[pid as usize];
        if !p.present {
            return None;
        }
        p.stack_run_base = 0;
        p.stack_run_pages = 0;
        publish_pml4(pid, 0);
        let aspace = p.address_space.take();
        p.regions.clear();
        aspace
    };
    if let Some(aspace) = aspace {
        aspace.destroy();
    }
    shootdown_rt::destroy_space(pid);

    let held_shm = {
        let mut sg = lock_sched();
        let held = reap_storage::snapshot_ids::<{ crate::ipc::MAX_HANDLES }>(
            table(&mut sg)[pid as usize].handles
                .entries_naming_object_kind(crate::ipc::ObjectKind::Port),
        );
        let held_shm = reap_storage::snapshot_ids::<{ crate::ipc::MAX_HANDLES }>(
            table(&mut sg)[pid as usize].handles
                .entries_naming_object_kind(crate::ipc::ObjectKind::Memory),
        );
        table(&mut sg)[pid as usize].handles.retire_entries();
        for object_id in held.iter() {
            crate::ipc::ipc_state().release_ref(object_id);
        }
        {
            let p = &mut table(&mut sg)[pid as usize];
            // `M2-1` MUST 2: a granted region outlives this process and pins
            // frames this pid was charged for. Freeing the charge here would
            // let the next creator get a fresh budget on top of frames that are
            // still out of the pool — the reap half of the create → grant →
            // reap loop. Reserve the slot (`retained`, `thread ==
            // PID_RESERVED`) but keep it non-present, so every liveness path
            // already sees a dead process; `release_shm_charge` clears the
            // reservation when the last such region retires, under the
            // generation check.
            let outstanding = p.shm_frames.pages;
            // Stage E4c2: no thread and no stack record is left.
            p.thread_stacks = NO_THREAD_STACKS;
            p.live_threads = 0;
            p.retained = outstanding != 0;
            p.cpu_budget = None;
            p.present = false;
            p.state = S_EMPTY;
            p.thread = if outstanding != 0 { PID_RESERVED } else { 0 };
            p.regions.clear();
            p.aspace_pins = 0;
            p.aspace_sealed = false;
            // ReapClaim keeps the slot reserved through SHM releases and commit.
            if outstanding == 0 {
                p.shm_frames = shm_model::ShmFrameUsage::EMPTY;
            }
            p.shm_regions_created = 0;
            p.open_files = 0;
        }
        // Stage E4c2: the process's thread group is sealed and its table slot
        // freed once drained; then every remaining thread slot is cleared.
        if !crate::thread_kernel::live::release_process_locked(&mut sg, pid, generation) {
            crate::kprintln!("proc::reap: pid={pid} thread group not drained; slot kept");
        }
        for (s, t) in threads(&mut sg).iter_mut().enumerate().skip(1) {
            if t.present && t.pid == pid || s == tid as usize {
                clear_thread_slot_locked(t);
            }
        }
        held_shm
    };
    // Release SHM handle references outside `sched.runq`: `shm.reg` is rank 0,
    // strictly outer to `sched` (rank 3). `prepare_cr3_for_destroy` above has
    // already completed every SHM unmap; `forget_cr3` in `destroy` is therefore
    // only a final assertion-by-cleanup, never the first teardown action.
    for region_id in held_shm.iter() {
        let _ = crate::mm::shared_channel::release_handle_ref(region_id);
    }
    runs.commit();
    Some(code)
}

/// Stage E4c2: a reclaimed spawned-thread stack leaves the process record,
/// if the reap still owns this generation.
fn drop_stack_record(pid: u16, generation: u32, i: usize) {
    let mut sg = lock_sched();
    let p = &mut table(&mut sg)[pid as usize];
    if p.present && p.generation == generation {
        p.thread_stacks[i] = None;
    }
}

/// Stage E5a: stack-record invariant breaches seen by the spawn path (a
/// `Live` record at a slot the group holds free, or a hand-back that found
/// its slot taken). Counted only; never expected to move.
static THREAD_STACK_INVARIANTS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Stage E5a: the spawned-stack index of group slot `slot_tid`, if any.
fn stack_index(slot_tid: u16) -> Option<usize> {
    let i = (slot_tid as usize).checked_sub(rules::CHILD_SLOT_MIN as usize)?;
    (slot_tid <= rules::CHILD_SLOT_MAX).then_some(i)
}

/// Stage E5a, under G1 of a spawn (`sched.runq`): the retired record at
/// `slot_tid` leaves the process for that spawn, which reuses or reclaims it
/// and hands back what is left under G2 (`put_retired_stack_locked`). Only a
/// retired record is taken: a `Live` one at a slot the group holds free is
/// counted, left untouched, and refuses the spawn (A-SHOULD-2).
pub(crate) fn take_retired_stack_locked(sg: &mut SchedGuard, pid: u16, slot_tid: u16)
    -> crate::thread_kernel::TakeRetired {
    use crate::thread_kernel::TakeRetired;
    let Some(i) = stack_index(slot_tid) else { return TakeRetired::Empty };
    let p = &mut table(sg)[pid as usize];
    if !p.present {
        return TakeRetired::Empty;
    }
    match p.thread_stacks[i] {
        None => TakeRetired::Empty,
        Some(r) if r.state == rules::StackSlotState::Live => {
            THREAD_STACK_INVARIANTS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            TakeRetired::LiveInvariant
        }
        Some(r) => {
            p.thread_stacks[i] = None;
            TakeRetired::Record(r)
        }
    }
}

/// Stage E5a, under G2 of a spawn (`sched.runq`), while the reservation
/// still owns `slot_tid`: a retired record goes back to the process, to be
/// reused by the next spawn on the slot or reclaimed by the reap. `false`
/// (counted, never expected): no such process or the slot already holds a
/// record, which is left as it is. Stage E5b-r2: only a `fresh` run (frames
/// this spawn allocated) is charged to the retained-stack quota.
pub(crate) fn put_retired_stack_locked(sg: &mut SchedGuard, pid: u16, slot_tid: u16, record: rules::ThreadStackRecord,
                                       fresh: bool) -> bool {
    let p = &mut table(sg)[pid as usize];
    let free = stack_index(slot_tid).filter(|&i| p.present && p.thread_stacks[i].is_none()
        && record.state != rules::StackSlotState::Live && record.slot_tid == slot_tid);
    let Some(i) = free else {
        THREAD_STACK_INVARIANTS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        return false;
    };
    // Stage E5b (E5a review 1 SHOULD-2): the retired runs a process keeps
    // are charged to a quota. Over it the hand-back is refused, and the
    // glue reclaims the run after G2 (`release_orphan_stack`). Stage E5b-r2
    // (E5b review 1 SHOULD-1): only a fresh run is charged. A run the
    // process already held (reused, or kept after a refused reclaim, or
    // waiting for its flush) always goes back: refusing it would only retry
    // the reclaim that just failed and strand its frames as an orphan.
    if fresh {
        let retained = p.thread_stacks.iter().flatten()
            .filter(|r| r.state != rules::StackSlotState::Live)
            .fold(0u64, |n, r| n.saturating_add(r.run_pages));
        if retained.saturating_add(record.run_pages) > RETAINED_STACK_FRAMES_MAX {
            RETAINED_STACK_REFUSALS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            return false;
        }
    }
    p.thread_stacks[i] = Some(record);
    true
}

/// Stage E6a (NOTE-B), under G1 of a spawn (`sched.runq`) that will need a
/// fresh run of `need_frames`: retired records of the process's other slots
/// leave it until the fresh run fits the retained-stack quota, so a spawn
/// refused after Phase 1.5 can hand its run back instead of orphaning it.
/// Clean records (`RetiredMapped`, no owner) go first, then the ones a
/// failed unmap or a pending flush left. The spawn reclaims them in Phase
/// 1.5 before it allocates and hands back under G2 any it could not
/// reclaim; meanwhile the group refuses the process's other spawns
/// (`Table::set_evicting`). Returns the mask of the stack indexes taken.
pub(crate) fn take_evict_stacks_locked(sg: &mut SchedGuard, pid: u16, slot_tid: u16, need_frames: u64,
                                       out: &mut crate::thread_kernel::EvictBatch) -> u8 {
    let Some(own) = stack_index(slot_tid) else { return 0 };
    let p = &mut table(sg)[pid as usize];
    if !p.present {
        return 0;
    }
    let mut retained = p.thread_stacks.iter().flatten()
        .filter(|r| r.state != rules::StackSlotState::Live)
        .fold(0u64, |n, r| n.saturating_add(r.run_pages));
    let (mut mask, mut n) = (0u8, 0usize);
    for clean in [true, false] {
        for j in 0..p.thread_stacks.len() {
            if retained.saturating_add(need_frames) <= RETAINED_STACK_FRAMES_MAX || n == out.len() {
                return mask;
            }
            let Some(r) = p.thread_stacks[j] else { continue };
            let reusable = r.state == rules::StackSlotState::RetiredMapped && r.owner_tid == 0;
            if j == own || r.state == rules::StackSlotState::Live || reusable != clean {
                continue;
            }
            p.thread_stacks[j] = None;
            out[n] = Some(r);
            n += 1;
            mask |= 1u8 << j;
            THREAD_STACK_EVICTS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            retained = retained.saturating_sub(r.run_pages);
        }
    }
    mask
}

/// Stage E5b: frames of retired thread stacks one process may keep between
/// spawns (four full runs of 1 guard + 255 usable pages). Live stacks are
/// not charged; a thread that exits leaves its stack retired regardless,
/// bounded by the 7 child slots.
const RETAINED_STACK_FRAMES_MAX: u64 = 1024;

/// Stage E5b: spawn hand-backs refused by the retained-stack quota.
static RETAINED_STACK_REFUSALS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Stage E5b: committed children that could not be bound (F5). Counted
/// only; never expected to move.
static THREAD_BIND_INVARIANTS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Stage E5b (F5): a committed child could not be bound to its kernel thread.
pub(crate) fn note_thread_bind_invariant(pid: u16) {
    let _ = pid;
    THREAD_BIND_INVARIANTS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
}

/// Stage E5b: the spawned-stack counters, readable: stack-record invariant
/// breaches, bind invariants, quota refusals and orphaned frames.
pub fn thread_stack_counts() -> (u64, u64, u64, u64) {
    use core::sync::atomic::Ordering::Relaxed;
    (THREAD_STACK_INVARIANTS.load(Relaxed), THREAD_BIND_INVARIANTS.load(Relaxed),
     RETAINED_STACK_REFUSALS.load(Relaxed), mm::stack::orphaned_stack_frames())
}

/// Stage E6b: spawns that reused a retired stack of the same size (Branch A
/// of the spawn's stack step). Counted only, for the guest battery.
static THREAD_STACK_REUSES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Stage E6b: retired stack records a spawn took from the process's other
/// slots to fit the retained-stack quota. Counted only, for the guest battery.
static THREAD_STACK_EVICTS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Stage E6b: a spawn reused a retired stack (the glue's Branch A).
pub(crate) fn note_thread_stack_reused() {
    THREAD_STACK_REUSES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
}

/// Stage E6b: threads killed where they stand, off every CPU (the path of
/// `terminate_checked` and `end_siblings_locked` that releases the member
/// in the kill's own section). A resident thread takes the deposit instead
/// and is not counted here. Counted only, for the guest battery.
static KILLED_IN_PLACE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Stage E6b: the in-place kill counter.
pub fn killed_in_place() -> u64 {
    KILLED_IN_PLACE.load(core::sync::atomic::Ordering::Relaxed)
}

/// Stage E6b: the reuse and eviction counters, readable.
pub fn thread_stack_reuses_and_evicts() -> (u64, u64) {
    use core::sync::atomic::Ordering::Relaxed;
    (THREAD_STACK_REUSES.load(Relaxed), THREAD_STACK_EVICTS.load(Relaxed))
}

/// Stage E5b, under G2 of a spawn (`sched.runq`): may the process take a
/// child now (F3)? Same generation, present, running, not reaping and its
/// address space not sealed; the control word checked; the child's first
/// frame valid; its CPUs,
/// from the live process policy (`group_cpu_policy_locked`: the budget mask,
/// the isolated RT CPUs and the ordinary CPUs as they are now) and the
/// group's `ordinary_mask`, not empty; a thread slot free. Returns that
/// slot, the generation the child will have in it and the mask. Nothing is
/// claimed: `spawn_user_thread_locked` takes the slot in the same G2.
/// Never inlined, like the spawn itself.
#[inline(never)]
pub(crate) fn g2_process_ready_locked(sg: &mut SchedGuard, pid: u16, pid_generation: u32, caller_tid: u16,
                                      start: crate::thread_group::Start, control_ok: bool) -> Option<(u16, u32, u32)> {
    if !control_ok || pid == 0 || pid as usize >= MAX_PROCS {
        return None;
    }
    rules::initial_thread_frame(start.entry, start.sp, start.arg)?;
    {
        let p = &table(sg)[pid as usize];
        if !p.present || p.reaping || p.aspace_sealed || p.state != S_RUNNING || p.generation != pid_generation {
            return None;
        }
    }
    if pml4_of(pid).is_none() {
        return None;
    }
    let live = group_cpu_policy_locked(sg, pid, caller_tid)?;
    let mask = live.affinity & !live.rt_isolated & live.limit_mask & start.ordinary_mask;
    if mask == 0 {
        return None;
    }
    let slots = threads(sg);
    let (tid, slot) = slots.iter().enumerate().skip(1).find(|(_, t)| !t.present && t.generation != u32::MAX)?;
    Some((tid as u16, slot.generation + 1, mask))
}

/// Stage E5b, under G2 of a spawn (`sched.runq`), after the commit and the
/// bind: the child becomes a runnable thread of `pid`. Its slot is claimed
/// (`alloc_tid`, the slot `g2_process_ready_locked` found), initialized
/// (`init_thread_slot_locked`) and given the first frame
/// `rules::initial_thread_frame` builds, entered through the saved-frame
/// resume (`has_ctx = true`); its FS base is the spawn's TLS, its CPUs
/// `mask`. The stack record becomes `Live`, owned by the child, the process
/// counts one more live thread, and the child is queued. `false` (an
/// invariant, counted): the slot found is not the one claimed, or the frame,
/// the record index or the address space is gone; nothing is left claimed
/// or installed. Never inlined: its frame (the first frame is built here)
/// stays off the glue's.
#[inline(never)]
pub(crate) fn spawn_user_thread_locked(sg: &mut SchedGuard, pid: u16, tid: u16, record: rules::ThreadStackRecord,
                                       start: crate::thread_group::Start, mask: u32) -> bool {
    let first = rules::initial_thread_frame(start.entry, start.sp, start.arg);
    // Stage E5b-r2 (review 1 NOTE-3): the child's record index must be
    // empty (G1 took the record; the reservation owns the slot until now).
    let index = stack_index(record.slot_tid).filter(|&i| table(sg)[pid as usize].thread_stacks[i].is_none());
    let cr3 = pml4_of(pid);
    let claimed = alloc_tid(sg);
    let (Ok(claimed), Some(first), Some(i), Some(cr3)) = (claimed, first, index, cr3) else {
        THREAD_STACK_INVARIANTS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        if let Ok(claimed) = claimed {
            release_tid(sg, claimed);
        }
        return false;
    };
    if claimed != tid {
        THREAD_STACK_INVARIANTS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        release_tid(sg, claimed);
        return false;
    }
    let name = table(sg)[pid as usize].name;
    {
        let t = &mut threads(sg)[claimed as usize];
        init_thread_slot_locked(t, claimed, pid, "", cr3, start.entry);
        t.name = name;
        t.frame = ThreadFrame::from_initial(first);
        t.has_ctx = true;
        t.fs_base = start.tls;
        t.affinity = mask;
        t.state = ThreadState::Runnable;
    }
    let p = &mut table(sg)[pid as usize];
    p.thread_stacks[i] = Some(rules::ThreadStackRecord {
        state: rules::StackSlotState::Live,
        owner_tid: claimed,
        ..record
    });
    p.live_threads = p.live_threads.saturating_add(1);
    place_and_notify(sg, claimed);
    true
}

/// Stage E5b, under G1 of a thread exit (`sched.runq`): the exiting thread
/// keeps its exit operation and group member until it is off its CPU;
/// `finish_thread` hands both back once.
pub(crate) fn stash_thread_exit_locked(sg: &mut SchedGuard, tid: u16, op: Option<crate::thread_group::Op>,
                                       id: crate::thread_group::Id) {
    if tid == IDLE_TID || tid as usize >= MAX_THREADS {
        return;
    }
    let t = &mut threads(sg)[tid as usize];
    t.exit_group_op = op;
    t.exit_group_id = Some(id);
}

/// Spawn, run to completion, and reap `name`. Returns the exit code.
pub fn run(name: &str, args: &[&str]) -> Result<i64, &'static str> {
    let pid = spawn(name, args)?;
    wait(pid).ok_or("failed to reap process")
}

/// Assemble `argv` inside the process stack's top page:
///
/// ```text
/// stack_top ─┬─ (argv strings, packed downward)
///            │
///            ├─ [argv[argc] = 0]
///            │  [argv array ...]  ← argv_ptr = block
/// rsp_init = stack_top - ARGV_ENTER - RSP_MARGIN (grows downward)
/// ```
///
/// Two addresses for one layout. This runs on the *kernel's* CR3, before the
/// process has ever been entered, so the stack's virtual range is not
/// reachable: it is mapped in the process page table only, and loading that
/// table here would leave the kernel fetching its own text and data through a
/// mapping that does not contain them. The frames themselves are ordinary RAM
/// and the identity map covers all of it, so the same bytes are written at the
/// frames' physical addresses and only the *values* handed to Ring 3 —
/// `argv_ptr` and `rsp_init` — are the virtual ones.
fn build_argv(stack_va: (u64, u64), stack_pa: u64, name: &str, args: &[&str]) -> (u64, u64, u64) {
    let (stack_base, stack_pages) = stack_va;
    let top_va = stack_base + stack_pages * 4096;
    let top_pa = stack_pa + stack_pages * 4096;
    // Everything below is placed as an offset beneath the top, and the run is
    // one contiguous allocation, so the same offset beneath the physical top
    // is the address the kernel can actually store to from here.
    let to_pa = |va: u64| -> u64 { top_pa - (top_va - va) };

    let block = top_va - ARGV_ENTER;
    let argc = 1 + args.len() as u64;
    let arr = block;
    let mut str_ptr = top_va;

    let mut put = |s: &str| -> u64 {
        let bytes = s.as_bytes();
        let array_end = block + (argc + 1) * 8;
        let available = str_ptr.saturating_sub(array_end + 1) as usize;
        let n = bytes.len().min(available);
        let at = str_ptr - n as u64 - 1;
        unsafe {
            let dst = to_pa(at) as *mut u8;
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, n);
            *((to_pa(at) + n as u64) as *mut u8) = 0;
        }
        str_ptr = at;
        at
    };

    let argv0 = put(name);
    let arr_pa = to_pa(arr);
    unsafe {
        *(arr_pa as *mut u64) = argv0;
        for (i, a) in args.iter().enumerate() {
            *((arr_pa + (i as u64 + 1) * 8) as *mut u64) = put(a);
        }
        *((arr_pa + argc * 8) as *mut u64) = 0;
    }
    if ARGV_DEBUG.load(core::sync::atomic::Ordering::Relaxed) {
        // Read back what actually landed in the frames and checksum it: if
        // this sum matches what the user later parses, the corruption was not
        // at build time.
        let mut sum = 0u32;
        let mut at = str_ptr;
        while at < top_va {
            let b = unsafe { *((to_pa(at)) as *const u8) };
            sum = sum.wrapping_add(b as u32);
            at += 1;
        }
        let argv2_ptr = if args.len() >= 2 {
            unsafe { *((arr_pa + 2 * 8) as *const u64) }
        } else {
            0
        };
        crate::kprintln!(
            "argv: build name={name:?} args={args:?} argc={argc} arr_va=0x{arr:x} strings=0x{str_ptr:x}..0x{top_va:x} sum=0x{sum:08x} argv2_ptr=0x{argv2_ptr:x}"
        );
    }
    (argc, arr, top_va - ARGV_ENTER - RSP_MARGIN)
}

// ── `ps` / diagnostics ─────────────────────────────────────────────────────

/// `ps`: table of known processes with their thread state.
pub fn ps() {
    crate::kprintln!("  PID TID NAME             STATE      EXIT  TICKS  SCHED  YIELD");
    let mut sg = lock_sched();
    for idx in 0..MAX_PROCS {
        let row = {
            let p = &table(&mut sg)[idx];
            if !p.present {
                None
            } else {
                Some((p.pid, p.thread, p.name, p.exit_code, p.thread_stacks.iter().any(Option::is_some)))
            }
        };
        let Some((pid, main_tid, name, exit_code, spawned)) = row else {
            continue;
        };
        // Stage E4b: the live main thread, else the lowest live thread, else
        // the main slot (a single thread prints exactly what it printed). A
        // process that spawned threads and has none live shows its own exit
        // code: the last thread's, not the main thread's.
        let views = thread_views(&mut sg, pid);
        let (tid, state, ticks, sched_count, yields, code) = match rules::select_ps_row_with_exit(main_tid, exit_code, spawned, &views) {
            rules::PsRow::Thread(tid) => {
                let t = &threads(&mut sg)[tid as usize];
                (tid, t.state, t.ticks, t.sched_count, t.yields, t.exit_code)
            }
            rules::PsRow::LastExit { tid, code } => {
                let t = &threads(&mut sg)[tid as usize];
                (tid, t.state, t.ticks, t.sched_count, t.yields, code)
            }
            rules::PsRow::Exited { code } => (main_tid, ThreadState::Terminated, 0, 0, 0, code),
        };
        let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
        // SAFETY: names are ASCII command / registry bytes, same as `Proc::name_str`.
        let name_str = unsafe { core::str::from_utf8_unchecked(&name[..end]) };
        crate::kprintln!(
            "{:>4} {:>3}  {:<16} {:10} {:5} {:6} {:6} {:6}",
            pid,
            tid,
            name_str,
            state.name(),
            code,
            ticks,
            sched_count,
            yields
        );
    }
    let (idle_tid, idle_state, idle_ticks, idle_sched) = {
        let idle = &threads(&mut sg)[IDLE_TID as usize];
        (idle.tid, idle.state, idle.ticks, idle.sched_count)
    };
    crate::kprintln!(
        "idle: tid={} state={} ticks={} scheduled={}",
        idle_tid,
        idle_state.name(),
        idle_ticks,
        idle_sched
    );
    drop(sg);
    // Stage E5b: the spawned-stack counters, shown only once one moved.
    let (invariants, bind, quota, orphaned) = thread_stack_counts();
    if invariants | bind | quota | orphaned != 0 {
        crate::kprintln!(
            "thread stacks: invariants={invariants} bind_invariants={bind} quota_refused={quota} orphaned_frames={orphaned}"
        );
    }
}

/// A snapshot of one thread, for the test battery and the shell.
#[derive(Clone, Copy)]
pub struct ThreadStats {
    pub tid: u16,
    pub pid: u16,
    pub state: ThreadState,
    pub ticks: u64,
    pub sched_count: u64,
    pub switches: u64,
    pub yields: u64,
    pub wakeups: u64,
    pub slice_overruns: u64,
    /// Times the kernel took the CPU from this thread (§3).
    pub preemptions: u64,
    /// The CPU currently executing this thread ([`NO_CPU`] when none is).
    pub run_cpu: u16,
    /// The CPU that ran this thread most recently ([`NO_CPU`] when never
    /// run). Migration is visible as `last_cpu` changing between runs.
    pub last_cpu: u16,
    /// Distinct CPUs this thread has ever run on (bitmask).
    pub cpu_mask: u32,
    /// Times the thread changed CPUs between two runs.
    pub migrations: u64,
    pub exit_code: i64,
}

impl ThreadStats {
    pub fn name(&self) -> &'static str {
        self.state.name()
    }
}

/// Per-thread statistics, or `None` for a free slot.
pub fn thread_stats(tid: u16) -> Option<ThreadStats> {
    let mut sg = lock_sched();
    if tid as usize >= MAX_THREADS {
        return None;
    }
    let t = &threads(&mut sg)[tid as usize];
    if !t.present {
        return None;
    }
    Some(ThreadStats {
        tid: t.tid,
        pid: t.pid,
        state: t.state,
        ticks: t.ticks,
        sched_count: t.sched_count,
        switches: t.switches,
        yields: t.yields,
        wakeups: t.wakeups,
        slice_overruns: t.slice_overruns,
        preemptions: t.preemptions,
        run_cpu: t.run_cpu,
        last_cpu: t.last_cpu,
        cpu_mask: t.cpu_mask,
        migrations: t.migrations,
        exit_code: t.exit_code,
    })
}

/// The wait object this thread is blocked or registered-wait on, if any.
///
/// Lane C C1 hook
pub fn thread_blocked_on(tid: u16) -> Option<u64> {
    let mut sg = lock_sched();
    if tid as usize >= MAX_THREADS {
        return None;
    }
    let t = &threads(&mut sg)[tid as usize];
    if !t.present || t.blocked_on == 0 {
        return None;
    }
    Some(t.blocked_on)
}

/// How many threads on the machine are currently runnable — `Running` or
/// `Runnable`, whether resident on a CPU or sitting on a runqueue.
///
/// This is the number `multicore.kill_lone_remote_hog` uses to assert that its
/// kill target really is the only runnable thread, which is the precondition
/// under which a remote reschedule request is the only thing that can take a
/// CPU off it. A test that assumes "nothing else is queued" without checking
/// will silently stop testing that case the moment a neighbouring test leaks a
/// thread — which is precisely what the negative control did.
///
/// Lock is taken for the scan, so the count is a consistent point-in-time
/// view rather than a sum that can tear against a concurrent switch.
pub fn runnable_thread_count() -> usize {
    let mut sg = lock_sched();
    (1..MAX_THREADS)
        .filter(|&tid| {
            let t = &threads(&mut sg)[tid];
            t.present && matches!(t.state, ThreadState::Running | ThreadState::Runnable)
        })
        .count()
}

/// The thread id belonging to `pid`, if any.
pub fn thread_of(pid: u16) -> Option<u16> {
    let mut sg = lock_sched();
    if pid as usize >= MAX_PROCS {
        return None;
    }
    let p = &table(&mut sg)[pid as usize];
    if !p.present || p.thread == 0 {
        return None;
    }
    // Stage E4b: the live main thread, else the lowest live thread, else the
    // main slot (a single-threaded zombie reports it, as before).
    let main_tid = p.thread;
    let views = thread_views(&mut sg, pid);
    rules::select_primary_tid(main_tid, &views)
}

/// Stage E4b: what the `thread_proc` reader rules need to know about every
/// thread slot, for `pid`, read under the scheduler guard. Index = tid.
fn thread_views(sg: &mut SchedGuard, pid: u16) -> [rules::ThreadView; MAX_THREADS] {
    let mut views = [rules::ThreadView::default(); MAX_THREADS];
    for (v, t) in views.iter_mut().zip(threads(sg).iter()) {
        *v = rules::ThreadView {
            present: t.present,
            pid_matches: t.pid == pid,
            dead: t.state.is_dead(),
            resident: t.run_cpu != NO_CPU,
            kill_requested: t.kill_requested,
            affinity: t.affinity,
        };
    }
    views
}

/// Scheduler-wide counters.
#[derive(Clone, Copy)]
pub struct SchedStats {
    pub switches: u64,
    pub wakeups: u64,
    pub timeouts: u64,
    /// Involuntary switches (§3): timers that took the CPU.
    pub preemptions: u64,
    /// Slices that expired inside the syscall window and were deferred.
    pub deferred_preemptions: u64,
    /// Preemptions absorbed by the single-step contract (see
    /// [`sched_step_once`]).
    pub preempt_skips: u64,
    pub queued: usize,
    pub blocked: usize,
    pub idle_ticks: u64,
    pub idle_scheduled: u64,
}

/// A snapshot of the scheduler's counters.
///
/// Taken under the scheduler lock, because the fields are not this CPU's
/// private property: a lock-holder on another CPU reaches this slot through
/// `rq(cpu)` when it enqueues or steals here (`runq_push`/`close_hole` write
/// `rq_len` for any target CPU), and this CPU's own timer IRQ writes the
/// counters while the lock is free.  `lock_sched()` masks interrupts, so the one
/// guard excludes both -- and it is what lets the `queued` field be filled from
/// `runq_len`, whose contract is "Lock must be held".
pub fn sched_stats() -> SchedStats {
    let mut sg = lock_sched();
    let s = sched();
    let (idle_ticks, idle_scheduled) = {
        let idle = &threads(&mut sg)[IDLE_TID as usize];
        (idle.ticks, idle.sched_count)
    };
    SchedStats {
        switches: s.switches,
        wakeups: s.wakeups,
        timeouts: s.timeouts,
        preemptions: s.preemptions,
        deferred_preemptions: s.deferred_preemptions,
        preempt_skips: s.preempt_skips,
        queued: runq_len(),
        blocked: blocked_threads_locked(&mut sg),
        idle_ticks,
        idle_scheduled,
    }
}

/// Number of live threads (idle included) and free thread slots.
pub fn thread_counts() -> (usize, usize) {
    let mut sg = lock_sched();
    let live = threads(&mut sg).iter().filter(|t| t.present).count();
    (live, MAX_THREADS - live)
}

/// Everything a churn test has to show unchanged, in one snapshot.
///
/// Kept together because the claim is a conjunction: "no frame, stack,
/// page-table, process or handle count grows across churn" is only checkable
/// if one call sees all five at the same instant.
#[derive(Clone, Copy)]
pub struct ResourceCounts {
    /// Frames owned by somebody, kernel included.
    pub frames: u64,
    /// User-stack frames held by live processes (guard pages included).
    pub stack_pages: u64,
    /// Page-table frames reachable from the kernel's and every live process's
    /// address space.
    pub page_table_pages: u64,
    /// Live processes.
    pub procs: usize,
    /// Live threads (the idle thread included).
    pub threads: usize,
    /// Open capability handles across all live processes.
    pub handles: usize,
}

impl ResourceCounts {
    /// One line of `name=value` pairs, for an evidence line.
    pub fn delta(self, other: ResourceCounts) -> CountDelta {
        CountDelta {
            frames: other.frames as i64 - self.frames as i64,
            stack_pages: other.stack_pages as i64 - self.stack_pages as i64,
            page_table_pages: other.page_table_pages as i64 - self.page_table_pages as i64,
            procs: other.procs as i64 - self.procs as i64,
            threads: other.threads as i64 - self.threads as i64,
            handles: other.handles as i64 - self.handles as i64,
        }
    }
}

/// The pairwise difference between two [`ResourceCounts`] snapshots.
#[derive(Clone, Copy)]
pub struct CountDelta {
    pub frames: i64,
    pub stack_pages: i64,
    pub page_table_pages: i64,
    pub procs: i64,
    pub threads: i64,
    pub handles: i64,
}

impl CountDelta {
    /// True when nothing grew. Shrinking is allowed: it is what a reap looks
    /// like. Growth is the leak.
    pub fn no_growth(self) -> bool {
        self.frames <= 0
            && self.stack_pages <= 0
            && self.page_table_pages <= 0
            && self.procs <= 0
            && self.threads <= 0
            && self.handles <= 0
    }
}

/// Snapshot every count a leak could show up in.
pub fn resource_counts() -> ResourceCounts {
    let mut page_table_pages = page_table_pages_of(mm::kernel_pml4());
    let mut stack_pages = 0u64;
    let mut handles = 0usize;
    // Snapshot the per-process numbers under the scheduler lock, then walk the
    // address spaces outside it.
    //
    // The scan was previously unguarded while `reap` tears a process down. Two
    // CPUs could therefore have this loop reading `p.address_space` at the moment
    // the other took it and began destroying its page tables — a reader walking
    // frames that are being freed underneath it. At eight CPUs, with the IPC
    // battery sampling this once per scenario, that produced a reproducible #GP
    // in the kernel. `reap` is process cleanup, which this lane owns, so the
    // reader is what has to be correct here: the cheap scan is synchronized, and
    // the expensive walk runs over already-snapshotted frame numbers.
    let mut aspaces: Vec<u64> = Vec::new();
    {
        let mut sg = lock_sched();
        let procs = table(&mut sg);
        for p in procs.iter() {
            if !p.present {
                continue;
            }
            // Stage E4b: the main run plus every spawned-stack record.
            stack_pages = stack_pages.saturating_add(rules::total_stack_run_pages(p.stack_run_pages, &p.thread_stacks));
            handles += p.handles.count();
            if let Some(aspace) = p.address_space.as_ref() {
                aspaces.push(aspace.pml4_phys());
            }
        }
    }
    for pml4 in aspaces {
        page_table_pages = page_table_pages.saturating_add(page_table_pages_of(pml4));
    }
    ResourceCounts {
        frames: crate::mm::with(|fa| crate::mm::FrameAllocator::allocated_pages(fa)),
        stack_pages,
        page_table_pages,
        procs: proc_counts().0,
        threads: thread_counts().0,
        handles,
    }
}

/// Count the page-table frames reachable from `cr3`.
///
/// Walks the tree rather than trusting a counter, because the question a churn
/// test asks is whether the *tables* came back, and a counter kept beside the
/// allocator would answer a different question (how many frames were handed
/// out) while agreeing with a leak that had already unlinked itself.
///
/// The walk only descends into present entries and stops at a huge page, so it
/// costs one read per present entry plus one per table — a few thousand reads
/// for a full kernel mirror, not the 134M a flat four-level scan would be.
fn page_table_pages_of(cr3: u64) -> u64 {
    const PRESENT: u64 = mm::vmm::flags::PRESENT;
    const HUGE: u64 = mm::vmm::flags::HUGE;
    if cr3 == 0 {
        return 0;
    }
    let mut pages = 1u64; // the PML4 itself
    for i in 0..512usize {
        let e = mm::vmm::read_entry(cr3, i);
        if e & PRESENT == 0 {
            continue;
        }
        pages += 1; // the PDPT
        let pdpt_phys = mm::vmm::entry_addr(e);
        for j in 0..512usize {
            let e = mm::vmm::read_entry(pdpt_phys, j);
            if e & PRESENT == 0 || e & HUGE != 0 {
                continue;
            }
            pages += 1; // the PD
            let pd_phys = mm::vmm::entry_addr(e);
            for k in 0..512usize {
                let e = mm::vmm::read_entry(pd_phys, k);
                if e & PRESENT == 0 || e & HUGE != 0 {
                    continue;
                }
                pages += 1; // the PT
            }
        }
    }
    pages
}

/// Number of live processes and free process slots.
pub fn proc_counts() -> (usize, usize) {
    let mut sg = lock_sched();
    let procs = table(&mut sg);
    let live = procs.iter().filter(|p| p.present).count();
    // A retained slot is dead but its pid cannot be handed out yet (`M2-1`
    // MUST 2), so it is not a free slot either.
    let used = procs.iter().filter(|p| p.present || p.retained).count();
    (live, MAX_PROCS - used)
}

/// Threads left holding an undelivered IPC message.
///
/// A thread is counted when it is **not runnable and not dead**, yet still has
/// `has_pending` set. That combination is the fingerprint of a wake that
/// arrived for a thread already being torn down: `deliver_pending` will treat it
/// as undeliverable and terminate the thread (`proc.rs:2573-2579`), so the
/// message is lost and a thread dies for no reason its author could see.
///
/// It is a diagnostic rather than a fix. A non-zero count means a lifecycle
/// bug upstream; it is deliberately a count and not a bool so repeated runs can
/// show whether it is intermittent.
pub fn stranded_pending_messages() -> u32 {
    let mut sg = lock_sched();
    let mut n = 0u32;
    for t in threads(&mut sg).iter() {
        if !t.present || !t.has_pending {
            continue;
        }
        if t.state.is_dead() || matches!(t.state, ThreadState::Blocked | ThreadState::Sleeping) {
            n = n.saturating_add(1);
        }
    }
    n
}

// ── `kill` and handles ─────────────────────────────────────────────────────

/// `kill`: terminate a process. A process that is not the current thread is
/// terminated where it stands (blocked, sleeping or queued); its frames stay
/// until `wait` reaps it.
pub fn kill(pid: u16) -> bool {
    if pid as usize >= MAX_PROCS || pid == 0 {
        return false;
    }
    {
        let mut sg = lock_sched();
        if !table(&mut sg)[pid as usize].present {
            return false;
        }
    }
    if terminate(pid, -1) {
        true
    } else {
        // Already dead: keep the old marking so `kill` on a zombie still
        // reports success. Stage E4c2: only when nothing of the process is
        // alive (`rules::kill_fallback_decision`). A kill of the caller's own
        // process, or one refused while a thread still lives, stamps nothing
        // and reports false.
        let mut sg = lock_sched();
        let any_non_dead = !all_threads_dead_locked(&mut sg, pid);
        let p = &mut table(&mut sg)[pid as usize];
        if !rules::kill_fallback_decision(p.live_threads, any_non_dead) {
            return false;
        }
        p.state = S_KILLED;
        p.exit_code = -1;
        true
    }
}

/// Caps for a pid, if present.
pub fn caps_of(pid: u16) -> Option<u64> {
    let mut sg = lock_sched();
    if pid as usize >= MAX_PROCS {
        return None;
    }
    let procs = table(&mut sg);
    let p = &procs[pid as usize];
    if p.present {
        Some(p.caps)
    } else {
        None
    }
}

// ── IPC authorization: the boundary between a caller and a port ─────────────

/// The rights a caller needs to *send* to a port.
///
/// Distinct from [`crate::ipc::Rights::READ`], which is the right to take
/// messages *out*. A port created with both is send-and-receive; a handle
/// granted one without the other is a one-way pipe in that direction.
pub const RIGHT_SEND: crate::ipc::Rights = crate::ipc::Rights::WRITE;
/// The rights a caller needs to *receive* from a port.
pub const RIGHT_RECV: crate::ipc::Rights = crate::ipc::Rights::READ;

/// Every right an owning process holds over a port it created.
pub const RIGHT_OWNER: crate::ipc::Rights =
    crate::ipc::Rights::READ.union(crate::ipc::Rights::WRITE);

/// Spawn `name` pre-granted exactly `rights` over `port`.
///
/// The caller-side half of the kernel-created-port helper. Every legitimate
/// kernel-created-port test needs the same three steps: make a port, spawn a
/// child, hand that child a handle. Writing them separately is how a test ends
/// up asserting an IPC behaviour while quietly depending on the raw-id
/// addressing it is supposed to be testing the absence of — so the grant is
/// made unavoidable and explicit at the spawn site.
///
/// The child's `argv` is deliberately **unchanged**: it still carries the
/// kernel-side port id, and the child resolves that id to its own handle at the
/// point of use. That keeps every existing `schedtask` argument shape working,
/// so the only thing this patch changes about the programs is *which value they
/// pass to send/recv*, not how they are invoked.
pub fn spawn_with_port(
    name: &str,
    args: &[&str],
    port: u64,
    rights: crate::ipc::Rights,
) -> Result<u16, &'static str> {
    let pid = spawn(name, args)?;
    let installed = {
        // `spawn` has returned, so nothing holds the lock; take it for the
        // handle-and-reference pair so a concurrent `port_close` cannot destroy
        // the queue between installing the handle and counting it.
        let mut sg = lock_sched();
        let procs = table(&mut sg);
        let p = &mut procs[pid as usize];
        let usage = proc_usage(p);
        match shm_model::check_handle_quota(p.quotas, usage) {
            Ok(()) => match p.handles.allocate_with_object(
                crate::ipc::ObjectKind::Port,
                port,
                rights.union(crate::ipc::Rights::GRANT),
            ) {
                Some(_) => crate::ipc::ipc_state().add_ref(port).is_ok(),
                None => false,
            },
            Err(_) => false,
        }
    };
    match installed {
        true => Ok(pid),
        false => {
            // The child is already spawned and cannot reach the port; do not
            // leave it running and doomed.
            let _ = terminate(pid, -1);
            let _ = reap(pid);
            Err("handle table full")
        }
    }
}

/// The handle `pid` holds over `port`, if any.
///
/// The inverse of what a grant installs, and what lets a program be handed a
/// kernel-created port *id* without being handed authority it never received:
/// the id is a name, and this is the lookup that turns it into a handle the
/// caller is actually entitled to use. A process with no grant finds nothing,
/// which is the refusal it should get.
pub fn lookup_port_handle(pid: u16, port: u64) -> Option<crate::ipc::Handle> {
    let mut sg = lock_sched();
    if pid as usize >= MAX_PROCS || pid == 0 {
        return None;
    }
    let procs = table(&mut sg);
    let p = &procs[pid as usize];
    if !p.present {
        return None;
    }
    p.handles
        .find_naming_kind(port, crate::ipc::ObjectKind::Port)
}

/// Create a port and hand `pid` an owning handle to it.
///
/// The caller gets every right over the new port — receive, send, and the right
/// to grant onward — because it created the object and is its owner. Sharing
/// is then something a process does deliberately with [`grant_port_handle`],
/// not something that happens implicitly because a number leaked.
pub fn create_port_handle(pid: u16) -> Result<crate::ipc::Handle, &'static str> {
    if pid as usize >= MAX_PROCS || pid == 0 {
        return Err("invalid pid");
    }
    // One critical section for "create the queue and install the handle that
    // references it".
    //
    // Doing these separately would leave a window in which the queue exists with
    // zero references: another CPU taking the last reference of *some other*
    // port cannot reclaim this one (ids differ), but the window is still a window
    // in which a `port_close` from a kernel path could destroy the queue between
    // the create and the handle, and the handle would then name a dead port.
    // The lock also means the `add_ref` below cannot race a reclaim.
    let mut sg = lock_sched();
    let port = crate::ipc::ipc_state().create(16)?;
    let owner_rights = RIGHT_OWNER.union(crate::ipc::Rights::GRANT);
    let procs = table(&mut sg);
    let p = &mut procs[pid as usize];
    if !p.present {
        // Nothing can name it, so reclaim it immediately rather than stranding it.
        crate::ipc::ipc_state().force_reclaim(port).ok();
        return Err("no such process");
    }
    let usage = proc_usage(p);
    if let Err(e) = shm_model::check_handle_quota(p.quotas, usage) {
        crate::ipc::ipc_state().force_reclaim(port).ok();
        return Err(e.as_str());
    }
    match p
        .handles
        .allocate_with_object(crate::ipc::ObjectKind::Port, port, owner_rights)
    {
        Some(h) => {
            // The creator is the port's first holder. Without this the queue
            // would have zero references the moment it was created and the first
            // handle release would reclaim it from under its own owner.
            crate::ipc::ipc_state().add_ref(port)?;
            Ok(h)
        }
        None => {
            // Do not strand the port we just made: a caller that cannot be told
            // about it must not be left owning one nobody can name.
            //
            // `force_reclaim` directly, **not** `crate::ipc::port_close`. This
            // function holds the scheduler lock, and `port_close` takes it —
            // through `wake_object_port_closed` — on a spinlock that explicitly
            // does not support nesting. The old call was an unconditional
            // self-deadlock on the `handle table full` path, reachable by
            // creating `MAX_HANDLES + 1` ports from one process. Nothing is
            // parked on a port that was created microseconds ago and never
            // named, so the wake `port_close` would perform has no work to do
            // and skipping it changes no observable behaviour.
            crate::ipc::ipc_state().force_reclaim(port).ok();
            Err("handle table full")
        }
    }
}

/// Create a port and install an owning handle for `pid` in *that* process's
/// table, returning the port id.
///
/// The lifecycle tests need this because they operate on behalf of a process
/// they spawned, and `create_port_handle` takes its target from the current
/// pid — which in `selftest` is 0 (kernel context). Everything else about it is
/// identical to `create_port_handle`: one critical section, one reference.
pub fn create_port_handle_for(pid: u16, port: u64) -> Result<crate::ipc::Handle, &'static str> {
    if pid as usize >= MAX_PROCS || pid == 0 {
        return Err("invalid pid");
    }
    if port == 0 {
        return Err("invalid port");
    }
    let mut sg = lock_sched();
    let procs = table(&mut sg);
    let p = &mut procs[pid as usize];
    if !p.present {
        return Err("no such process");
    }
    shm_model::check_handle_quota(p.quotas, proc_usage(p)).map_err(|e| e.as_str())?;
    let owner_rights = RIGHT_OWNER.union(crate::ipc::Rights::GRANT);
    let handle = p
        .handles
        .allocate_with_object(crate::ipc::ObjectKind::Port, port, owner_rights)
        .ok_or("handle table full")?;
    crate::ipc::ipc_state().add_ref(port)?;
    Ok(handle)
}

/// How many live handles name `port_id`, across every live process.
///
/// Exists so revocation can be *asserted* rather than assumed: a test that
/// closes a handle and then counts is checking that the count really moved,
/// not inferring it from the absence of an error.
pub fn handles_naming_port(port_id: u64) -> usize {
    let mut sg = lock_sched();
    let procs = table(&mut sg);
    (1..MAX_PROCS)
        .filter(|&pid| procs[pid].present)
        .map(|pid| procs[pid].handles.count_naming(port_id))
        .sum()
}

/// A per-process dump of open handles, for lifetime diagnostics.
///
/// Test-facing on purpose: "a handle leaked" is invisible from the port's own
/// counters once its references have been released, so the only place the owner
/// can be named is the process table. Without this, a handle leak in the guest
/// can only be reported as a count.
pub fn live_handle_report() -> alloc::string::String {
    let mut sg = lock_sched();
    let procs = table(&mut sg);
    let mut out = alloc::string::String::from("[");
    let mut first_entry = true;
    for pid in 1..MAX_PROCS {
        if !procs[pid].present {
            continue;
        }
        let n = procs[pid].handles.count();
        if n == 0 {
            continue;
        }
        if !first_entry {
            out.push(' ');
        }
        first_entry = false;
        out.push_str("pid");
        out.push_str(alloc::format!("{pid}={n}").as_str());
    }
    out.push(']');
    out
}

/// Resolve a caller-supplied handle to the port it names, if the caller holds
/// `required` over it.
///
/// **This is the authorization boundary.** `SYS_IPC_SEND` and `SYS_IPC_RECV`
/// must reach a port only through here, and must never accept a raw port id.
/// A raw id is a global, sequential, enumerable number with no owner attached;
/// passing one to `port_send`/`port_recv` is the B2 defect exactly.
///
/// The check is the handle table's own: the generation makes a stale value
/// distinguishable from a live one, and the rights word is what a grant was
/// reduced to. Both already existed in [`crate::ipc::HandleTable`] and were
/// simply unreachable from Ring 3.
///
/// Returns the port id so the caller can then use the existing queue layer,
/// which is deliberately left free of authorization concerns: it is reached
/// only from here and from kernel-internal sites.
///
/// **Prefer [`resolve_port_op`].** This function takes the reference and then
/// hands back only a number, so nothing in the type system connects the two, and
/// the pairing has to be re-derived by every caller. [`PortOp`] makes the
/// reference a value with a destructor, which is what makes the early-return
/// paths safe by default rather than by review.
///
/// Retained as the un-guarded primitive for kernel-internal callers that manage
/// the reference themselves, and because the source guards name it.
pub fn resolve_port(
    pid: u16,
    handle: crate::ipc::Handle,
    required: crate::ipc::Rights,
) -> Result<u64, &'static str> {
    let mut sg = lock_sched();
    let object_id = resolve_port_locked(&mut sg, pid, handle, required)?;
    // One critical section for "check authority, then pin what was authorized".
    //
    // The pin is the point. Returning a bare port id made resolve-and-use two
    // steps with the lock released in between, and in that gap another CPU could
    // take the last handle, reclaim the queue and hand the id to a *different*
    // port. The caller would then apply rights it had checked against the first
    // object to the second one's queue — the authorization boundary answering a
    // question about an object nobody asked about. `begin_op` makes the queue
    // unreachable for as long as the caller is between here and the release.
    crate::ipc::ipc_state().begin_op(object_id)?;
    Ok(object_id)
}

/// Resolve a handle and return a guard that owns the operation reference.
///
/// This is the API the syscall gate uses. The returned [`PortOp`] releases the
/// reference when it drops, so *every* exit from the enclosing scope — the happy
/// path, an error return, a `?`, a panic — gives the reference back without the
/// caller having to remember. That is the whole point: the previous pairing was
/// checked by reading, and reading does not survive the next early return.
///
/// The reference is also recorded in the calling thread's `held_port`, so that a
/// thread killed on another CPU mid-operation has its reference reclaimed by
/// `exit_current`/`terminate` rather than leaking.
///
/// # Locking
///
/// The guard's destructor takes the scheduler lock. It must therefore never be
/// dropped while that lock is already held — the lock is not reentrant. Every
/// use is in the syscall dispatcher, which does not hold it across the guard's
/// lifetime; that is the invariant to preserve when adding a new caller.
pub fn resolve_port_op(
    pid: u16,
    handle: crate::ipc::Handle,
    required: crate::ipc::Rights,
) -> Result<PortOp, &'static str> {
    if pid as usize >= MAX_PROCS || pid == 0 {
        return Err("invalid pid");
    }
    let mut sg = lock_sched();
    let object_id = resolve_port_locked(&mut sg, pid, handle, required)?;
    crate::ipc::ipc_state().begin_op(object_id)?;
    // Record it against the calling thread *before* returning, so there is no
    // instant in which the reference exists but nobody knows who owns it.
    {
        let tid = sched().current;
        if tid as usize >= MAX_THREADS {
            // No thread slot to record against, so the reference would be
            // unreleasable if this thread died. Refuse rather than leak.
            crate::ipc::ipc_state().end_op(object_id);
            return Err("no thread");
        }
        let t = &mut threads(&mut sg)[tid as usize];
        if t.held_port != 0 {
            // Two outstanding references on one thread would make `held_port`
            // ambiguous, and a release could then free the wrong one.
            crate::ipc::ipc_state().end_op(object_id);
            return Err("operation already in flight");
        }
        t.held_port = object_id;
    }
    Ok(PortOp { port: object_id })
}

/// The rights-and-liveness half of a resolve, under the lock.
///
/// Split out so [`resolve_port`] and [`resolve_port_op`] cannot drift into
/// checking different things — the authorization boundary is one rule, and two
/// copies of it would be two answers.
fn resolve_port_locked(
    sg: &mut SchedGuard,
    pid: u16,
    handle: crate::ipc::Handle,
    required: crate::ipc::Rights,
) -> Result<u64, &'static str> {
    if pid as usize >= MAX_PROCS || pid == 0 {
        return Err("invalid pid");
    }
    let object_id = {
        let procs = table(sg);
        let p = &mut procs[pid as usize];
        if !p.present {
            return Err("no such process");
        }
        let entry = p.handles.get(handle, required)?;
        if entry.kind != crate::ipc::ObjectKind::Port {
            return Err("handle does not name a port");
        }
        entry.object_id
    };
    // A handle can be live while the port behind it is gone (`port_close`).
    // Resolve and liveness are separate facts and both are required: `begin_op`
    // is what enforces the second one, since it fails on a port that no longer
    // exists.
    Ok(object_id)
}

// ── test-only IPC operation gate ─────────────────────────────────────────────
//
// A rendezvous that lets a *real* process on a *real* CPU hold an IPC operation
// reference open while the kernel, on another CPU, tries to reclaim or reuse the
// port. It exists because the cross-CPU reclamation properties could otherwise
// only be tested on the host, against the extracted table — never in the guest,
// where the participants, the scheduler and the lock are the real ones.
//
// **Diagnostic only.** Nothing on the production path reads these; the syscall
// arm that reaches them is `SYS_IPC_GATE`, which no shipped program calls. The
// production cost of this block is one `static mut` the size of a `bool`.
//
// The reference itself is *not* simulated: entering takes a genuine operation
// reference through the genuine [`resolve_port_op`], so the state under test is
// exactly the state a thread is in between resolving authority and finishing the
// access — which is also the state a remote `terminate` can catch it in.

/// Set once a gated process should give its operation reference back.
///
/// Lock-guarded rather than atomic, because every reader and writer already runs
/// under the scheduler lock and adding an atomic here would suggest the gate is
/// safe to use concurrently when it is a test fixture.
static mut GATE_RELEASE_REQUESTED: bool = false;

/// Ask every gated process to release its operation reference.
pub fn gate_request_release() {
    let _g = lock_sched();
    unsafe { GATE_RELEASE_REQUESTED = true };
}

/// Clear the request, so a later test starts from a known state.
pub fn gate_reset() {
    let _g = lock_sched();
    unsafe { GATE_RELEASE_REQUESTED = false };
}

/// True once [`gate_request_release`] has been called.
pub fn gate_release_requested() -> bool {
    let _g = lock_sched();
    unsafe { GATE_RELEASE_REQUESTED }
}

/// Take the operation reference for a gated process and keep it past the syscall.
///
/// Returns `Err` if the handle is not a port the caller may send on, in which
/// case nothing is held. On success the reference is deliberately *not* paired
/// with a drop: the thread is now in the mid-operation state the tests want to
/// observe, and it is released by [`gate_release_held`] or by the thread's death.
pub fn gate_enter(pid: u16, handle: crate::ipc::Handle) -> Result<(), &'static str> {
    // Check *before* taking the reference.
    //
    // Checking after would be self-defeating: `resolve_port_op` records the
    // reference it takes in `held_port`, so a post-hoc check always sees its own
    // reference, refuses, and gives it straight back — which looks, from the
    // outside, exactly like a port that failed to protect itself.
    {
        let mut sg = lock_sched();
        let tid = sched().current;
        if (tid as usize) < MAX_THREADS && threads(&mut sg)[tid as usize].held_port != 0 {
            return Err("gate already held");
        }
    }
    let op = resolve_port_op(pid, handle, RIGHT_SEND)?;
    // The operation reference is now held by this thread and recorded in
    // `held_port`, so `exit_current`/`terminate` can reclaim it. Forget the
    // guard rather than dropping it: dropping would end the operation, which is
    // the opposite of what the gate is for.
    let _ = op.port();
    core::mem::forget(op);
    Ok(())
}

/// Give back a gated process's operation reference.
pub fn gate_release_held() -> Result<(), &'static str> {
    let port = {
        let mut sg = lock_sched();
        let tid = sched().current;
        if tid as usize >= MAX_THREADS {
            return Err("no thread");
        }
        let p = threads(&mut sg)[tid as usize].held_port;
        if p == 0 {
            return Err("nothing held");
        }
        p
    };
    release_held_op(port);
    Ok(())
}

/// An owned IPC operation reference.
///
/// Dropping it releases the port's `ops` count. Holding one is the statement
/// "this thread is authorized to touch this port and has not finished", which
/// is exactly the fact that must survive a lock release, a user-memory copy, or
/// a termination on another CPU.
pub struct PortOp {
    port: u64,
}

impl PortOp {
    /// The port this reference protects.
    pub fn port(&self) -> u64 {
        self.port
    }

    /// Give the reference up without releasing it.
    ///
    /// For the one legitimate case: a receive that decided to park, where the
    /// reference becomes a *waiter* reference rather than going away. The caller
    /// becomes responsible for the waiter reference instead, which the wake paths
    /// release. Named so the transfer is visible at the call site — a bare
    /// `mem::forget` would be indistinguishable from a leak.
    pub fn into_waiter(self) -> u64 {
        let port = self.port;
        // The thread's `held_port` is deliberately **not** cleared here. Until
        // `sched_block_on` actually converts the reference, this thread still
        // holds an operation reference, and that is what `exit_current` and
        // `terminate` must be able to reclaim if the thread is killed in the
        // gap. Clearing early would leave the reference held by nobody for the
        // duration of the conversion.
        core::mem::forget(self);
        port
    }
}

impl Drop for PortOp {
    fn drop(&mut self) {
        release_held_op(self.port);
    }
}

/// Release the calling thread's operation reference on `port`.
///
/// Clears `held_port` only if it names `port`, so a stale destructor cannot
/// release a reference a *later* operation took.
fn release_held_op(port: u64) {
    let mut sg = lock_sched();
    crate::ipc::ipc_state().end_op(port);
    clear_held_op(&mut sg, port);
}

/// Forget `port` as the calling thread's held operation, without releasing it.
///
/// Callers hold the scheduler lock.
fn clear_held_op(sg: &mut SchedGuard, port: u64) {
    let tid = sched().current;
    if tid as usize >= MAX_THREADS {
        return;
    }
    let t = &mut threads(sg)[tid as usize];
    if t.held_port == port {
        t.held_port = 0;
    }
}

/// Give back the reference [`resolve_port`] took.
///
/// Every successful `resolve_port` from a syscall **must** be paired with
/// exactly one of this, [`crate::ipc::port_end_op`], or — for a receive that
/// decided to park — the conversion inside [`sched_block_on`]. A missing pair
/// pins the port for the rest of the boot; an extra one drives `ops` negative,
/// which saturates at zero rather than wrapping, so the failure mode is a leak
/// and not a premature reclaim.
pub fn end_port_op(port_id: u64) {
    let _g = lock_sched();
    crate::ipc::ipc_state().end_op(port_id);
}

/// Publish `handle` into `target`'s handle table, reduced to `mask`.
///
/// This is the only way one process comes to hold rights over another's port,
/// and it is deliberately *not* a general capability system: the object is
/// already named by a handle the caller holds, so there is nothing to mint and
/// no new framework to keep consistent with anything.
///
/// Reduction is enforced here and not merely requested: the granted rights are
/// `caller_rights & mask`, so a process can only ever give away authority it
/// holds itself. Asking for more than it has is not an error that grants
/// nothing — it is an error, because a caller that believes it delegated
/// something it never had has a bug worth surfacing rather than silently
/// truncating.
pub fn grant_port_handle(
    from_pid: u16,
    handle: crate::ipc::Handle,
    to_pid: u16,
    mask: crate::ipc::Rights,
) -> Result<crate::ipc::Handle, &'static str> {
    if from_pid as usize >= MAX_PROCS || from_pid == 0 {
        return Err("invalid pid");
    }
    if to_pid as usize >= MAX_PROCS || to_pid == 0 {
        return Err("invalid pid");
    }
    if from_pid == to_pid {
        return Err("cannot grant to self");
    }
    let (kind, object_id, reduced) = {
        let mut sg = lock_sched();
        let procs = table(&mut sg);
        let src = &mut procs[from_pid as usize];
        if !src.present {
            return Err("no such process");
        }
        // `GRANT` is the right to delegate. Without it a process may use an
        // object but not share it, which is the whole point of the distinction.
        let (kind, object_id, reduced) = {
            let entry = src.handles.get(handle, crate::ipc::Rights::GRANT)?;
            if entry.kind != crate::ipc::ObjectKind::Port
                && entry.kind != crate::ipc::ObjectKind::Memory
            {
                return Err("handle does not name a port or shared memory region");
            }
            let object_id = entry.object_id;
            let reduced = entry.rights & mask;
            if reduced.is_empty() {
                return Err("no transferable rights");
            }
            if reduced != mask {
                return Err("cannot grant rights the caller does not hold");
            }
            (entry.kind, object_id, reduced)
        };
        let dst = &mut procs[to_pid as usize];
        if !dst.present {
            return Err("no such process");
        }
        if kind == crate::ipc::ObjectKind::Port {
            shm_model::check_handle_quota(dst.quotas, proc_usage(dst)).map_err(|e| e.as_str())?;
            // A handle minted in the *target's* table, so the target's
            // generation sequence applies to it: a later allocation in that
            // slot cannot produce a value this one collides with.
            let h = dst
                .handles
                .allocate_with_object(crate::ipc::ObjectKind::Port, object_id, reduced)
                .ok_or("handle table full")?;
            // The handle now exists, so the port has a new holder. Taken *after*
            // the allocation succeeds, so a failure never leaves a count with no
            // handle behind it -- which would strand the port for ever.
            crate::ipc::ipc_state().add_ref(object_id)?;
            return Ok(h);
        }
        (kind, object_id, reduced)
    };

    // `ObjectKind::Memory`: acquire `shm.reg` (rank 0) BEFORE `sched.runq`
    // (rank 3). If the subsequent allocation fails, release the ref outside
    // `sched.runq`.
    crate::mm::shared_channel::add_handle_ref(object_id)?;
    let alloc_res = {
        let mut sg = lock_sched();
        let procs = table(&mut sg);
        let ok_src = {
            let src = &mut procs[from_pid as usize];
            src.present
                && src
                    .handles
                    .get(handle, crate::ipc::Rights::GRANT)
                    .map(|e| {
                        e.kind == kind && e.object_id == object_id && e.rights.contains(reduced)
                    })
                    .unwrap_or(false)
        };
        if !ok_src {
            Err("source handle no longer valid")
        } else {
            let dst = &mut procs[to_pid as usize];
            if !dst.present {
                Err("no such process")
            } else if let Err(e) = shm_model::check_handle_quota(dst.quotas, proc_usage(dst)) {
                Err(e.as_str())
            } else {
                dst.handles
                    .allocate_with_object(crate::ipc::ObjectKind::Memory, object_id, reduced)
                    .ok_or("handle table full")
            }
        }
    };
    if alloc_res.is_err() {
        let _ = crate::mm::shared_channel::release_handle_ref(object_id);
    }
    alloc_res
}

/// Close a handle in the current process's handle table.
pub fn close_handle(handle: crate::ipc::Handle) -> Result<(), &'static str> {
    close_handle_for(current_pid_checked(), handle)
}

/// Close `handle` in a named process's table.
///
/// `close_handle` cannot be used from kernel context — the shell, which runs
/// with no current process, would address pid 0's table and find nothing — and
/// the authorization tests need to revoke on behalf of a process they spawned.
/// Naming the pid makes the caller state whose authority it is spending, which
/// is the point of a revocation API.
pub fn close_handle_for(pid: u16, handle: crate::ipc::Handle) -> Result<(), &'static str> {
    if pid as usize >= MAX_PROCS || pid == 0 {
        return Err("invalid pid");
    }
    enum CloseAction {
        Done,
        File(u64),
        Memory {
            region_id: u64,
            unmap_pin: Option<AspacePin>,
            handle: crate::ipc::Handle,
        },
    }
    // The run-queue guard is scoped to the table mutation and the Port arm, not
    // to the whole function: the File arm's flush and Memory arm's shm unmap/ref
    // release have to happen after `sched.runq` drops (`fs`/`shm` are rank 0,
    // `sched.runq` rank 3).
    let action = {
        let mut sg = lock_sched();
        let procs = table(&mut sg);
        let p = &mut procs[pid as usize];
        if !p.present {
            return Err("no such process");
        }
        // Read what the handle names *before* retiring it: after `close` the slot is
        // free and no longer says which object it referred to. This is also what
        // makes a stale close a no-op on the refcount -- `close` refuses a stale
        // handle, so a value from a previous occupant cannot release the reference
        // of whatever now lives in that slot.
        let (kind, object_id) = {
            let entry = p.handles.get(handle, crate::ipc::Rights::empty())?;
            match entry.kind {
                crate::ipc::ObjectKind::Port
                | crate::ipc::ObjectKind::File
                | crate::ipc::ObjectKind::Memory => {}
                _ => return Err("handle names an object with no close path"),
            }
            (entry.kind, entry.object_id)
        };
        if kind == crate::ipc::ObjectKind::Memory {
            // Keep the capability live until the unmap succeeds. A retained
            // shootdown must leave the caller a handle it can retry with.
            let still_held = p
                .handles
                .entries_naming_object_kind(crate::ipc::ObjectKind::Memory)
                .filter(|&id| id == object_id)
                .count()
                > 1;
            let unmap_pin = if still_held {
                None
            } else {
                Some(pin_aspace_locked(&mut sg, pid).ok_or("address space is being torn down")?)
            };
            CloseAction::Memory {
                region_id: object_id,
                unmap_pin,
                handle,
            }
        } else {
            p.handles.close(handle)?;
            match kind {
                crate::ipc::ObjectKind::Port => {
                    // Release *after* the slot is retired, so no other CPU can observe a live
                    // handle whose port has already been reclaimed.
                    crate::ipc::ipc_state().release_ref(object_id);
                    CloseAction::Done
                }
                crate::ipc::ObjectKind::File => {
                    p.open_files = p.open_files.saturating_sub(1);
                    CloseAction::File(object_id)
                }
                _ => CloseAction::Done,
            }
        }
    };
    match action {
        CloseAction::Done => Ok(()),
        CloseAction::File(file_object) => {
            if !crate::fileio::close(file_object) {
                return Err("file close: flush failed (handle already retired)");
            }
            Ok(())
        }
        CloseAction::Memory {
            region_id,
            unmap_pin,
            handle,
        } => {
            if let Some(pin) = &unmap_pin {
                // `unmap_cr3` cancels waiters after the last PTE clear while its
                // record is still claimed, so neither a retained shootdown nor a
                // concurrent commit can strand waiters or cancel a reused range.
                // SAFETY: the authorization pin keeps this root live through
                // unmap, waiter cancellation, and handle retirement.
                let unmap = unsafe {
                    crate::mm::shared_channel::unmap_region_for_cr3(region_id, pin.pml4())
                };
                match unmap {
                    Err(e)
                        if matches!(
                            e,
                            "shared: tlb shootdown incomplete, frames retained"
                                | "shared: unmap refused, frames retained"
                                | "shared: map publication in progress"
                                | "shared: unmap already in progress"
                                | "shared: unmap claim lost"
                                | "shared: address space teardown in progress"
                                | "shared: address space operation table full"
                        ) =>
                    {
                        return Err(e);
                    }
                    Err(_) => {}
                    Ok(_) => {}
                }
            }
            let owner_pages = crate::mm::shared_channel::owner_and_pages(region_id);
            {
                let mut sg = lock_sched();
                let p = &mut table(&mut sg)[pid as usize];
                if !p.present {
                    return Err("no such process");
                }
                p.handles.close(handle)?;
                if let Some((owner_pid, _region_pages)) = owner_pages {
                    if owner_pid == pid {
                        let any_left = p
                            .handles
                            .entries_naming_object_kind(crate::ipc::ObjectKind::Memory)
                            .any(|id| id == region_id);
                        if !any_left {
                            // Only the *region* count is a handle-lifetime
                            // allowance. The page charge is not given back
                            // here (`MUST 2`): a grantee's handle keeps the
                            // frames pinned, so the creator stays charged
                            // until the region retires. Crediting it on close
                            // was the loop that let create→grant→close run
                            // past `max_shm_pages` indefinitely.
                            p.shm_regions_created = p.shm_regions_created.saturating_sub(1);
                        }
                    }
                }
            }
            let _ = crate::mm::shared_channel::release_handle_ref(region_id);
            Ok(())
        }
    }
}

/// Credit `pages` back to the process charged for a retired shared-memory
/// region (`M2-1` MUST 2).
///
/// The charge names the pid **and** the generation that took it, so a region
/// that outlives its creator cannot hand its pages to whoever inherits the
/// slot. A creator that exits while a grantee still pins its frames leaves a
/// *retained* slot: not `present`, but still reserving the pid, the generation
/// and this charge (`thread == PID_RESERVED`). When the last such region
/// retires this function credits the pages and frees the reservation. Nothing
/// is transferred to the grantee: a grant does not charge the receiver, and
/// inventing a charge there would bill one process for memory it did not create
/// while letting the dead creator's budget become free again.
pub fn release_shm_charge(charge: crate::mm::shared_channel::ShmCharge, pages: u64) {
    if charge.pid == 0 || charge.pid as usize >= MAX_PROCS {
        return;
    }
    let mut sg = lock_sched();
    let p = &mut table(&mut sg)[charge.pid as usize];
    // A retained slot is deliberately not `present`; it is still the same
    // pid+generation, and it is the one that owns this charge.
    let owner = p.generation == charge.generation && (p.present || p.retained);
    if owner {
        p.shm_frames.release(pages, charge.pinned);
        // A reaped slot is reserved only to hold this charge. When the last
        // charged region retires the pid is truly free: clear the reservation
        // here, not at reap, or the next create would see a fresh budget while
        // these frames were still pinned. The generation is left untouched so
        // the next spawn bumps it and stale identities stay stale.
        if p.retained && p.shm_frames.pages == 0 {
            p.present = false;
            p.retained = false;
            p.state = S_EMPTY;
            p.thread = 0;
            p.shm_regions_created = 0;
            p.open_files = 0;
        }
    }
}

/// Create a shared memory region (`SYS_SHM_CREATE`) and install a handle in
/// the current process (`Rights::READ | Rights::WRITE | Rights::GRANT`).
pub fn create_shm_handle(pages: u64, flags: u64) -> Result<crate::ipc::Handle, &'static str> {
    shm_model::validate_create(pages, flags)?;
    let pid = current_pid_checked();
    if pid == 0 || pid as usize >= MAX_PROCS {
        return Err("invalid pid");
    }
    let free_pmm = crate::mm::free_pages();
    let headroom = shm_model::SHM_PMM_HEADROOM_PAGES;
    // The charge is minted here, inside the same critical section as the quota
    // check and the counters it reserves, so the pid/generation that owns the
    // pages cannot change between deciding and charging. `check_shm_create_quota`'s
    // headroom argument is a cheap early-out only; the allocator re-checks it
    // under `pmm.frames` (`SHOULD 1`), so a stale sample can refuse but cannot
    // admit an over-budget create.
    let charge = {
        let mut sg = lock_sched();
        let p = &mut table(&mut sg)[pid as usize];
        if !p.present {
            return Err("no such process");
        }
        let usage = proc_usage(p);
        p.shm_frames
            .reserve(p.quotas, usage, pages, flags, free_pmm, headroom)
            .map_err(|e| e.as_str())?;
        // Both page charges and the region count are reserved under this lock;
        // another creator cannot reuse the allowance before frames are backed.
        // Grants/close/reap retain the charges until the frames really retire.
        p.shm_regions_created = p.shm_regions_created.saturating_add(1);
        crate::mm::shared_channel::ShmCharge {
            pid,
            generation: p.generation,
            pinned: flags & shm_model::SHM_PINNED != 0,
        }
    };

    let region_id = match crate::mm::shared_channel::create_with_owner_and_charge(
        pages,
        flags,
        headroom,
        pid,
        Some(charge),
    ) {
        Ok(id) => id,
        Err(e) => {
            // The create path credited the pages charge on every failure that
            // actually returned the frames (except a refused frame return,
            // which leaves the charge with the still-allocated frames); only
            // the region count is this function's to give back.
            let mut sg = lock_sched();
            let p = &mut table(&mut sg)[pid as usize];
            if p.present {
                p.shm_regions_created = p.shm_regions_created.saturating_sub(1);
            }
            return Err(e);
        }
    };
    let handle = {
        let mut sg = lock_sched();
        let p = &mut table(&mut sg)[pid as usize];
        if !p.present {
            None
        } else if shm_model::check_handle_quota(p.quotas, proc_usage(p)).is_err() {
            None
        } else {
            p.handles.allocate_with_object(
                crate::ipc::ObjectKind::Memory,
                region_id,
                crate::ipc::Rights::READ | crate::ipc::Rights::WRITE | crate::ipc::Rights::GRANT,
            )
        }
    };
    match handle {
        Some(h) => Ok(h),
        None => {
            {
                let mut sg = lock_sched();
                let p = &mut table(&mut sg)[pid as usize];
                if p.present {
                    p.shm_regions_created = p.shm_regions_created.saturating_sub(1);
                }
            }
            // Releasing the only reference retires the region, and retirement
            // gives the pages charge back.
            let _ = crate::mm::shared_channel::release_handle_ref(region_id);
            Err("handle table full")
        }
    }
}

/// Map a shared memory handle (`SYS_SHM_MAP`) into the current process.
pub fn map_shm_handle(
    handle: crate::ipc::Handle,
    vaddr_hint: u64,
    prot_bits: u64,
) -> Result<u64, &'static str> {
    let prot = crate::mm::shm_model::parse_prot(prot_bits).ok_or("invalid shm prot")?;
    let (region_id, pin) = {
        let mut sg = lock_sched();
        // `current_pid_checked` takes this same lock. Calling it here deadlocks
        // the first valid `SYS_SHM_MAP` (the rejected prot values return earlier).
        let pid = current_pid_locked(&mut sg);
        if pid == 0 || pid as usize >= MAX_PROCS {
            return Err("invalid pid");
        }
        let region_id = {
            let p = &table(&mut sg)[pid as usize];
            if !p.present {
                return Err("no such process");
            }
            let entry = p.handles.get(handle, crate::ipc::Rights::empty())?;
            // The table validates identity; apply the SHM rights mask before
            // using the object or pinning its address space.
            if !crate::mm::shm_model::rights_allow_prot(entry.rights.bits(), prot) {
                return Err("insufficient rights");
            }
            if entry.kind != crate::ipc::ObjectKind::Memory {
                return Err("wrong object kind");
            }
            entry.object_id
        };
        let pin = pin_aspace_locked(&mut sg, pid).ok_or("address space is being torn down")?;
        (region_id, pin)
    };
    let hint = if vaddr_hint == 0 {
        None
    } else {
        Some(vaddr_hint)
    };
    // SAFETY: the authorization pin keeps this exact root live through every
    // PTE write and the mapping-record publication commit.
    unsafe { crate::mm::shared_channel::map_into_cr3_with_prot(region_id, pin.pml4(), hint, prot) }
}

/// Return the kernel-authoritative byte size of a Memory handle (`SYS_SHM_INFO`).
pub fn shm_info(handle: crate::ipc::Handle) -> Result<u64, &'static str> {
    let region_id = {
        let mut sg = lock_sched();
        let pid = current_pid_locked(&mut sg);
        if pid == 0 || pid as usize >= MAX_PROCS {
            return Err("invalid pid");
        }
        let p = &table(&mut sg)[pid as usize];
        if !p.present {
            return Err("no such process");
        }
        let entry = p.handles.get(handle, crate::ipc::Rights::READ)?;
        if entry.kind != crate::ipc::ObjectKind::Memory {
            return Err("wrong object kind");
        }
        entry.object_id
    };
    let pages =
        crate::mm::shared_channel::page_count(region_id).ok_or("shared: region not found")?;
    pages
        .checked_mul(crate::mm::PAGE_SIZE)
        .ok_or("shared: region size overflow")
}

/// Unmap a shared memory handle (`SYS_SHM_UNMAP`) from the current process.
pub fn unmap_shm_handle(handle: crate::ipc::Handle) -> Result<(), &'static str> {
    unmap_shm_handle_for(current_pid_checked(), handle)
}

/// Unmap a shared memory `handle` from `pid`'s address space, cancelling any
/// waiters parked on pages of that mapping.
pub fn unmap_shm_handle_for(pid: u16, handle: crate::ipc::Handle) -> Result<(), &'static str> {
    let (region_id, pin) = {
        let mut sg = lock_sched();
        if pid == 0 || pid as usize >= MAX_PROCS {
            return Err("invalid pid");
        }
        let region_id = {
            let p = &table(&mut sg)[pid as usize];
            if !p.present {
                return Err("no such process");
            }
            let entry = p.handles.get(handle, crate::ipc::Rights::empty())?;
            if entry.kind != crate::ipc::ObjectKind::Memory {
                return Err("wrong object kind");
            }
            entry.object_id
        };
        let pin = pin_aspace_locked(&mut sg, pid).ok_or("address space is being torn down")?;
        (region_id, pin)
    };
    // The shared unmap cancels waiters after the last PTE clear and before it
    // marks the record retained or commits its removal; this pin covers that
    // whole sequence.
    // SAFETY: the authorization pin keeps this exact root live through PTE
    // removal, shootdown, waiter cancellation, and record commit.
    unsafe { crate::mm::shared_channel::unmap_region_for_cr3(region_id, pin.pml4())? };
    Ok(())
}

static WAITQ_NEXT_GEN: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);

/// Prepare to park the current thread in `waitq`: validates and saves its
/// syscall return context before acquiring `waitq.*`.
pub fn prepare_waitq_park(frame: &crate::syscall::SyscallFrame) -> Option<(u16, u64)> {
    let tid = sched().current;
    if tid == IDLE_TID || (tid as usize) >= MAX_THREADS {
        return None;
    }
    save_syscall_frame(tid, frame, 0);
    let gen = WAITQ_NEXT_GEN.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    Some((tid, gen))
}

/// Transition `tid` into `ThreadState::Blocked` under `sched.runq` while the
/// caller holds `waitq.<bucket_idx>` (`waitq` rank 1 -> `sched` rank 3).
pub fn commit_waitq_park(tid: u16, bucket_idx: u8, gen: u64, deadline_ms: u64) -> bool {
    if (tid as usize) >= MAX_THREADS {
        return false;
    }
    let mut sg = lock_sched();
    let t = &mut threads(&mut sg)[tid as usize];
    if !t.present || t.state.is_dead() || t.kill_requested {
        return false;
    }
    t.state = ThreadState::Blocked;
    t.blocked_on = 0;
    t.recv_deadline = 0;
    t.waitq_active = true;
    t.waitq_gen = gen;
    t.waitq_bucket = bucket_idx;
    t.waitq_deadline_ms = deadline_ms;
    t.waitq_has_result = false;
    t.waitq_cleanup = None;
    true
}

/// Complete a waitq sleep for `(tid, gen)` if it is still the active waiter.
/// Returns `Some(Some(cpu))` if an idle remote CPU should receive a reschedule
/// IPI after the caller drops `waitq.*`, `Some(None)` if woken without needing
/// a remote IPI, or `None` if already completed/timed out/killed.
pub fn resolve_waitq_wake(tid: u16, gen: u64, reason: u64) -> Option<Option<usize>> {
    if (tid as usize) >= MAX_THREADS {
        return None;
    }
    let mut sg = lock_sched();
    {
        let t = &mut threads(&mut sg)[tid as usize];
        if !t.present
            || t.state.is_dead()
            || t.state != ThreadState::Blocked
            || !t.waitq_active
            || t.waitq_gen != gen
        {
            return None;
        }
        t.waitq_active = false;
        t.waitq_deadline_ms = 0;
        t.waitq_has_result = true;
        t.waitq_result = reason;
        t.waitq_cleanup = None;
        t.state = ThreadState::Runnable;
        t.wakeups = t.wakeups.saturating_add(1);
        sched().wakeups = sched().wakeups.saturating_add(1);
    }
    runq_push(&mut sg, tid);
    let target = threads(&mut sg)[tid as usize].assigned_cpu as usize;
    let me = this_cpu();
    if target == me || target >= sched_cpus() {
        return Some(None);
    }
    let idle = unsafe { rq(target) }.current == IDLE_TID;
    unsafe { rq(me) }.remote_wakeups = unsafe { rq(me) }.remote_wakeups.saturating_add(1);
    if idle {
        unsafe { rq(me) }.resched_sent = unsafe { rq(me) }.resched_sent.saturating_add(1);
        Some(Some(target))
    } else {
        Some(None)
    }
}

/// Issue at most one reschedule IPI per bit set in `cpu_mask` after dropping locks.
pub fn send_waitq_ipis(cpu_mask: u64) {
    let n = sched_cpus().min(64);
    for cpu in 0..n {
        if (cpu_mask & (1u64 << cpu)) != 0 {
            crate::arch::x86_64::smp::reschedule(cpu);
        }
    }
}

/// Yield control back to the kernel scheduler loop (no locks may be held).
pub fn return_to_scheduler_pub() -> ! {
    return_to_scheduler()
}

/// Allocate a handle in the *current* process's table naming `object_id`,
/// with `rights`. Used by `SYS_IPC_CREATE`.
pub fn allocate_handle(
    kind: crate::ipc::ObjectKind,
    object_id: u64,
    rights: crate::ipc::Rights,
) -> Option<crate::ipc::Handle> {
    let pid = current_pid_checked();
    if pid as usize >= MAX_PROCS {
        return None;
    }
    let mut sg = lock_sched();
    let procs = table(&mut sg);
    let p = &mut procs[pid as usize];
    if !p.present {
        return None;
    }
    if shm_model::check_handle_quota(p.quotas, proc_usage(p)).is_err() {
        return None;
    }
    p.handles.allocate_with_object(kind, object_id, rights)
}

/// Resolve `handle` in `pid`'s table, requiring `rights`, returning the
/// underlying `object_id`. General over the target process so both a
/// syscall (always the current process) and a kernel-internal test
/// (checking a spawned child's own table from the parent's context) can use
/// it.
pub fn resolve_handle_for(
    pid: u16,
    handle: crate::ipc::Handle,
    kind: crate::ipc::ObjectKind,
    rights: crate::ipc::Rights,
) -> Result<u64, &'static str> {
    let mut sg = lock_sched();
    if pid as usize >= MAX_PROCS {
        return Err("invalid pid");
    }
    let procs = table(&mut sg);
    let entry = procs[pid as usize].handles.get(handle, rights)?;
    // HandleTable::get checks generation and rights but not kind -- by
    // design, since it is a generic accessor other object kinds (Process,
    // Memory) will eventually share. A caller resolving specifically for
    // IPC must check kind itself, or a Process/Memory handle -- valid,
    // correctly rights-checked, just not a port -- would silently work
    // wherever a port id is expected. This is exactly the "wrong object
    // kind" case CLAUDE_NEXT_IPC_PLAN.md's Checkpoint 2 lists, and
    // `ipctest.capability_wrong_kind_rejected` fails without it.
    if entry.kind != kind {
        return Err("wrong object kind");
    }
    Ok(entry.object_id)
}

/// Retire every handle name `pid` holds for `object_id` in that process's own
/// handle table. Used by the revoke-race battery: a revoke landing while the
/// owning process's recv is in flight must kill the names for every operation
/// that comes after it without disturbing the already-committed wait -- the
/// wait registration and the handle table live in different subsystems and
/// share no lock, so the test holds both invariants against the interleaving.
/// Fails if `pid` is out of range, the slot is not a live process, or the
/// table has no name for `object_id`.
pub fn revoke_handle_for(pid: u16, object_id: u64) -> Result<(), &'static str> {
    let mut sg = lock_sched();
    if pid as usize >= MAX_PROCS {
        return Err("invalid pid");
    }
    let procs = table(&mut sg);
    let p = &mut procs[pid as usize];
    if !p.present {
        return Err("no such pid");
    }
    p.handles.revoke(object_id)
}

/// [`resolve_handle_for`] against the *current* process. Used by the file
/// syscalls: a syscall always resolves against its own caller's table, never
/// one named by the caller (that would just be the raw-port-id vulnerability
/// again, with an extra step). The IPC arms use [`resolve_port_op`] instead,
/// because a port access also has to pin the queue for its duration.
pub fn resolve_handle(
    handle: crate::ipc::Handle,
    kind: crate::ipc::ObjectKind,
    rights: crate::ipc::Rights,
) -> Result<u64, &'static str> {
    resolve_handle_for(current_pid_checked(), handle, kind, rights)
}

/// Number of open handles in the current process's handle table.
pub fn handle_count() -> usize {
    let pid = current_pid_checked();
    if pid as usize >= MAX_PROCS {
        return 0;
    }
    let mut sg = lock_sched();
    let procs = table(&mut sg);
    procs[pid as usize].handles.count()
}

// ── Slot allocation ────────────────────────────────────────────────────────

/// Free pid slot claimed by [`alloc_pid`] and not yet published.
/// `present` stays false, so terminate / reap / `pml4_of` ignore it.
const PID_RESERVED: u16 = u16::MAX;

fn alloc_pid(sg: &mut SchedGuard) -> Result<u16, &'static str> {
    let procs = table(sg);
    for slot in procs.iter_mut().skip(1) {
        if !slot.present && !slot.reaping && slot.thread != PID_RESERVED && slot.generation != u32::MAX {
            slot.thread = PID_RESERVED;
            return Ok(slot.pid);
        }
    }
    Err("process table full")
}

fn release_pid(sg: &mut SchedGuard, pid: u16) {
    if (pid as usize) >= MAX_PROCS {
        return;
    }
    let p = &mut table(sg)[pid as usize];
    p.cpu_budget = None;
    p.present = false;
    p.state = S_EMPTY;
    p.thread = 0;
    publish_pml4(pid, 0);
}

fn alloc_tid(sg: &mut SchedGuard) -> Result<u16, &'static str> {
    let slots = threads(sg);
    for (tid, slot) in slots.iter_mut().enumerate().skip(1) {
        if !slot.present && slot.generation != u32::MAX {
            // Reserved, not runnable and not dead: a second alloc skips it,
            // and reap/thread_is_dead will not tear down an in-progress spawn.
            slot.present = true;
            slot.tid = tid as u16;
            slot.state = ThreadState::Blocked;
            slot.kill_requested = false;
            slot.kill_code = 0;
            slot.resident_hold_cpu = NO_CPU;
            slot.run_cpu = NO_CPU;
            slot.blocked_on = 0;
            slot.held_port = 0;
            slot.waitq_active = false;
            slot.has_pending = false;
            // A recycled slot can still carry the previous occupant's deadline.
            // `expire_recv_deadlines` matches `Blocked` plus a nonzero
            // `recv_deadline` and would queue this thread before spawn
            // finishes filling it in.
            slot.recv_deadline = 0;
            slot.wake_tick = 0;
            slot.pending_len = 0;
            slot.recv_rejected = false;
            slot.waitq_deadline_ms = 0;
            slot.waitq_cleanup = None;
            return Ok(tid as u16);
        }
    }
    Err("thread table full")
}

fn release_tid(sg: &mut SchedGuard, tid: u16) {
    if tid as usize >= MAX_THREADS || tid == IDLE_TID {
        return;
    }
    let t = &mut threads(sg)[tid as usize];
    t.present = false;
    t.state = ThreadState::Terminated;
    t.kill_requested = false;
    t.run_cpu = NO_CPU;
    t.blocked_on = 0;
    t.held_port = 0;
    t.waitq_active = false;
    t.has_pending = false;
    t.resident_hold_cpu = NO_CPU;
}

fn fresh_name(name: &str) -> [u8; 16] {
    let mut nb = [0u8; 16];
    let bytes = name.as_bytes();
    let n = bytes.len().min(15);
    nb[..n].copy_from_slice(&bytes[..n]);
    nb
}
