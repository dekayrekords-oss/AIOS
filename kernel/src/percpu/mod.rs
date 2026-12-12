//! Per-CPU data structures (`CpuLocal`).
//!
//! Each logical CPU has its own [`CpuLocal`] (fixed array, indexed by
//! `cpu_id`). [`current()`] resolves the executing CPU's slot by reading the
//! local APIC id (via CPUID leaf 1, EBX bits 31:24) and mapping it to a
//! `cpu_id` through a small apic-id lookup table built during SMP bring-up.
//!
//! `CpuLocal` is the integration contract consumed by the Syscall/Ring-3
//! track. Its public fields (`cpu_id`, `apic_id`, `current_thread`,
//! `kernel_rsp`, `user_rsp`, `syscall_rstack`) must keep their exact names
//! and types. Private fields (stacks, per-CPU GDT/TSS pointers, tick
//! counters) are internal.
//!
//! NOTE: the current kernel does not use FS/GS base for percpu access (swapgs
//! is owned by the syscall track). `current()` therefore reads the apic id and
//! indexes the array instead of using GS.

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};

/// Maximum number of logical CPUs we support (fixed array).
pub const MAX_CPUS: usize = 16;

/// Thread id of the per-CPU idle task.
///
/// This mirrors `crate::proc::IDLE_TID`: the scheduler's global thread table
/// reserves slot 0 as the idle thread and represents "idle" as
/// `current_thread == None` with `Sched::current == IDLE_TID`. Per-CPU idle
/// tasks do not exist yet (no per-CPU runqueue), so every CPU records slot 0;
/// the field exists so Stage 5 has one place to move to a real per-CPU id.
pub const IDLE_TASK: u16 = 0;

/// Bring-up state of one CPU, recorded in [`CpuLocal::state`].
///
/// The transition `Starting -> Online` is claimed with a compare-exchange, so
/// it can only happen once per CPU no matter how many times the AP entry point
/// runs. `Parked` is set after the CPU reaches its HLT loop.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum CpuState {
    /// No `CpuLocal` has been filled in for this slot yet.
    Offline = 0,
    /// The BSP has allocated this slot's stacks/GDT/TSS; the CPU has not run.
    Starting = 1,
    /// The CPU has executed its entry point and claimed the slot.
    Online = 2,
    /// The CPU has finished initializing and is parked (Stage 3 terminal state).
    Parked = 3,
    /// The CPU has left its park loop and is running its own scheduler loop
    /// (Gate 5A). It is still "online" for every purpose that asks; the
    /// distinction matters only for reporting, because a scheduling CPU takes
    /// timer interrupts and a parked one deliberately does not.
    Scheduling = 4,
}

impl CpuState {
    /// Human-readable name, for boot reporting.
    pub fn name(self) -> &'static str {
        match self {
            CpuState::Offline => "offline",
            CpuState::Starting => "starting",
            CpuState::Online => "online",
            CpuState::Parked => "parked",
            CpuState::Scheduling => "scheduling",
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            1 => CpuState::Starting,
            2 => CpuState::Online,
            3 => CpuState::Parked,
            4 => CpuState::Scheduling,
            _ => CpuState::Offline,
        }
    }
}

/// Per-CPU state. The public fields are the shared contract with other tracks.
pub struct CpuLocal {
    pub cpu_id: usize,
    pub apic_id: u32,
    /// Placeholder for the current thread id on this CPU; the process/thread
    /// model is not built yet, so this is currently always `None`.
    pub current_thread: Option<u64>,
    /// Kernel stack top used as `rsp0` (TSS) for this CPU.
    pub kernel_rsp: u64,
    /// Saved user stack pointer (restored before SYSRETQ).
    pub user_rsp: u64,
    /// Dedicated syscall kernel stack top. Used by `syscall_entry` to switch
    /// away from the TSS.rsp0 stack, so a deep user call chain or nested
    /// syscall cannot overflow into kernel data.
    pub syscall_rstack: u64,

    // ---- private fields (internal) ----
    /// Physical/virtual address of this CPU's own GDT (+ embedded TSS).
    gdt_base: u64,
    /// Physical/virtual address of this CPU's TSS (== gdt_base + offset).
    tss_base: u64,
    /// Bottom of this CPU's dedicated kernel stack region.
    stack_bottom: u64,
    /// 1 while this CPU is inside the SYSCALL window, i.e. between the entry
    /// `swapgs` and the matching exit `swapgs`.
    ///
    /// Written directly by `syscall_entry` (GS-relative store) and read by the
    /// paths that leave the window without running the epilogue: `SYS_EXIT`,
    /// the rejected-return path, and exceptions taken while the kernel
    /// dereferences user memory. Without it, those paths return to kernel
    /// context with GS still exchanged in, and the next SYSCALL exchanges it
    /// *out* — loading the user GS base and faulting on the first
    /// GS-relative store.
    ///
    /// Non-zero means "GS is currently the kernel CpuLocal".
    ///
    /// `pub(crate)` because `syscall_entry` needs its offset for a
    /// GS-relative store, which `offset_of!` cannot compute on a private
    /// field from another module.
    pub(crate) in_syscall: u64,
    // ---- SMP bring-up state (Stage 3: APs are initialized then parked) ----
    /// Bring-up state, as a [`CpuState`] discriminant.
    state: AtomicU8,
    /// Number of times this CPU's entry point has run. The bring-up sequence
    /// only ever runs it once; anything above 1 is a bring-up bug and is
    /// reported at boot.
    init_count: AtomicU64,
    /// Number of times this CPU entered its park loop. 1 means "parked once
    /// and never left"; the park loop is not re-entered because it never
    /// returns.
    park_count: AtomicU64,
    /// HLT iterations executed by the park loop. Evidence that the CPU is
    /// actually asleep in its own loop rather than spinning on work.
    park_iterations: AtomicU64,
    /// apic_id -> cpu_id resolution failures seen on this CPU. A CPU that
    /// cannot resolve its own apic id falls back to slot 0, which would let
    /// two CPUs share one `CpuLocal`; the counter makes that observable
    /// instead of silent.
    misrouted_lookups: AtomicU64,
    /// Top of this CPU's IST1 stack (the stack every IRQ gate switches to).
    ist1_top: u64,
    /// Top of this CPU's IST2 stack: the stack all 32 exception gates use.
    ist2_top: u64,
    /// `IA32_KERNEL_GS_BASE` programmed for this CPU: the address of its own
    /// `CpuLocal`. Recorded so uniqueness can be reported rather than assumed.
    gs_base: u64,
    /// GDTR base read back from this CPU after it loaded its GDT.
    ///
    /// The GDT a CPU was *given* and the GDT it is *using* are only the same
    /// thing if it actually ran `lgdt`; this is the observed value.
    gdtr_base: u64,
    /// Task register selector read back from this CPU (`0x28` once its TSS is
    /// loaded, 0 before).
    tr_sel: u16,
    /// `RSP` sampled inside this CPU's bring-up entry point.
    ///
    /// The evidence that the CPU really started on its own stack: it must fall
    /// inside this CPU's kernel stack range and outside every other CPU's.
    entry_rsp: u64,
    /// CR0 observed after this CPU enabled write-protect during bring-up.
    entry_cr0: u64,
    /// CR4 observed after this CPU configured FPU/SIMD bits during bring-up.
    entry_cr4: u64,
    /// XCR0 observed after this CPU configured XSAVE state during bring-up.
    entry_xcr0: u64,
    /// Thread slot running when this CPU has nothing to do (see [`IDLE_TASK`]).
    idle_task: u16,
    /// Local APIC timer period this CPU was last programmed with, in TSC
    /// ticks. 0 means "never programmed" — which is the Stage 3 state for
    /// every AP: parked CPUs must not take timer interrupts.
    timer_period_tsc: AtomicU64,
    /// Whether this CPU's local APIC timer is running.
    timer_running: AtomicBool,
    /// Local APIC timer tick counter, updated by the timer interrupt handler.
    pub(crate) tick_count: core::sync::atomic::AtomicU64,
    /// Set by the timer IRQ when a slice expired inside the syscall window.
    ///
    /// §3 (involuntary preemption) may not switch inside that window: the
    /// resume state there is the *syscall* frame on `syscall_rstack`, not the
    /// IRQ frame on IST1, and the two live on different stacks. So the request
    /// is recorded here instead, and the syscall epilogue honours it once the
    /// frame the kernel would resume is the one the dispatcher holds.
    ///
    /// It is per-CPU because the IRQ and the syscall it interrupts are on the
    /// same CPU, and it is atomic because the writer is an interrupt handler,
    /// which can preempt the reader's control flow at any instruction.
    pending_preempt: core::sync::atomic::AtomicBool,
    /// Set by the cross-CPU IPI handler when another CPU wants this one to
    /// re-evaluate its runqueue (Gate 5A). See [`Self::request_reschedule`].
    need_resched: core::sync::atomic::AtomicBool,
    /// Set by the BSP when this CPU should leave its park loop and start
    /// scheduling (Gate 5A). See [`Self::request_start_scheduling`].
    start_scheduling: core::sync::atomic::AtomicBool,
    /// Number of reschedule requests this CPU has consumed. Reported so
    /// "CPU N was asked but never answered" is distinguishable from "CPU N was
    /// never asked".
    resched_taken: AtomicU64,
}

impl CpuLocal {
    /// Fresh, zeroed per-CPU slot (all internal pointers set later at init).
    pub(crate) const fn new() -> Self {
        CpuLocal {
            cpu_id: usize::MAX,
            apic_id: 0,
            current_thread: None,
            kernel_rsp: 0,
            user_rsp: 0,
            syscall_rstack: 0,
            gdt_base: 0,
            tss_base: 0,
            stack_bottom: 0,
            in_syscall: 0,
            state: AtomicU8::new(CpuState::Offline as u8),
            init_count: AtomicU64::new(0),
            park_count: AtomicU64::new(0),
            park_iterations: AtomicU64::new(0),
            misrouted_lookups: AtomicU64::new(0),
            ist1_top: 0,
            ist2_top: 0,
            gs_base: 0,
            gdtr_base: 0,
            tr_sel: 0,
            entry_rsp: 0,
            entry_cr0: 0,
            entry_cr4: 0,
            entry_xcr0: 0,
            idle_task: IDLE_TASK,
            timer_period_tsc: AtomicU64::new(0),
            timer_running: AtomicBool::new(false),
            tick_count: AtomicU64::new(0),
            pending_preempt: AtomicBool::new(false),
            need_resched: AtomicBool::new(false),
            start_scheduling: AtomicBool::new(false),
            resched_taken: AtomicU64::new(0),
        }
    }

    /// This CPU's tick counter (incremented by the local APIC timer IRQ).
    #[inline]
    pub fn ticks(&self) -> u64 {
        self.tick_count.load(Ordering::Relaxed)
    }

    // ── bring-up state ────────────────────────────────────────────────────

    /// Record that this CPU's bring-up entry point ran.
    ///
    /// Returns the 1-based count. Exactly-once is asserted by the caller: a
    /// value above 1 means the same CPU ran its initialization twice, which
    /// would silently double-install per-CPU state.
    #[inline]
    pub(crate) fn count_init(&self) -> u64 {
        self.init_count
            .fetch_add(1, Ordering::SeqCst)
            .wrapping_add(1)
    }

    /// Number of times this CPU's bring-up entry point has run.
    #[inline]
    pub fn init_count(&self) -> u64 {
        self.init_count.load(Ordering::SeqCst)
    }

    /// Move a fresh slot to `Starting`, after the BSP has allocated its
    /// stacks/GDT/TSS but before it has run.
    pub(crate) fn mark_starting(&self) {
        self.state.store(CpuState::Starting as u8, Ordering::SeqCst);
    }

    /// Move this CPU from `Starting` to `Online`.
    ///
    /// A compare-exchange, so the transition is claimed by exactly one caller:
    /// if a stray second SIPI re-runs the AP entry point, the second claim
    /// fails and is reported instead of silently re-initializing the CPU.
    pub(crate) fn claim_online(&self) -> bool {
        self.state
            .compare_exchange(
                CpuState::Starting as u8,
                CpuState::Online as u8,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
    }

    /// Move this CPU from `Online` to `Parked` (Stage 3's terminal state).
    pub(crate) fn mark_parked(&self) {
        self.state.store(CpuState::Parked as u8, Ordering::SeqCst);
    }

    /// Move this CPU from `Parked` to `Scheduling` (Gate 5A): it has left the
    /// park loop and now runs its own scheduler loop.
    ///
    /// A compare-exchange rather than a store, so the transition can be claimed
    /// exactly once. Two entries into the scheduler loop on one CPU would give
    /// that CPU two `Sched::ctx` owners, and the second `resume_kernel` would
    /// return into a stack frame the first had already abandoned.
    pub(crate) fn claim_scheduling(&self) -> bool {
        self.state
            .compare_exchange(
                CpuState::Parked as u8,
                CpuState::Scheduling as u8,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
    }

    /// Whether this CPU is running a scheduler loop.
    #[inline]
    pub fn is_scheduling(&self) -> bool {
        self.state() == CpuState::Scheduling
    }

    /// Return this CPU to `Starting` after a failed launch, so the slot can be
    /// retried and is never reported as online.
    pub(crate) fn mark_launch_failed(&self) {
        self.state.store(CpuState::Starting as u8, Ordering::SeqCst);
    }

    /// This CPU's bring-up state.
    #[inline]
    pub fn state(&self) -> CpuState {
        CpuState::from_u8(self.state.load(Ordering::SeqCst))
    }

    /// Record entry into the park loop and return the 1-based count.
    #[inline]
    pub(crate) fn count_park(&self) -> u64 {
        self.park_count
            .fetch_add(1, Ordering::SeqCst)
            .wrapping_add(1)
    }

    /// Number of HLT iterations this CPU's park loop has executed.
    #[inline]
    pub fn park_iterations(&self) -> u64 {
        self.park_iterations.load(Ordering::Relaxed)
    }

    /// Bump the park-loop iteration counter (relaxed: it is a progress
    /// indicator on one CPU, not a synchronization primitive).
    #[inline]
    pub(crate) fn count_park_iteration(&self) {
        self.park_iterations.fetch_add(1, Ordering::Relaxed);
    }

    /// Record that this CPU could not resolve its own apic id and fell back to
    /// another `CpuLocal` slot.
    #[inline]
    pub(crate) fn count_misrouted_lookup(&self) {
        self.misrouted_lookups.fetch_add(1, Ordering::Relaxed);
    }

    /// Apic-id resolution failures seen on this CPU.
    #[inline]
    pub fn misrouted_lookups(&self) -> u64 {
        self.misrouted_lookups.load(Ordering::Relaxed)
    }

    /// Whether this CPU reached the online state (whether or not it is parked).
    #[inline]
    pub fn is_online(&self) -> bool {
        matches!(
            self.state(),
            CpuState::Online | CpuState::Parked | CpuState::Scheduling
        )
    }

    // ── cross-CPU reschedule requests (Gate 5A) ───────────────────────────

    /// Record that another CPU wants this one to re-evaluate its runqueue.
    ///
    /// Written by the IPI handler on the *target*, read and cleared by that
    /// target's scheduler. It is atomic because the write lands in interrupt
    /// context and the reader's control flow can be interrupted at any
    /// instruction.
    ///
    /// The flag is the actual request; the IPI is only what gets the target's
    /// attention when it is in `hlt` or spinning in idle. A CPU that is running
    /// a thread sees it at its next scheduling point.
    #[inline]
    pub(crate) fn request_reschedule(&self) {
        self.need_resched.store(true, Ordering::SeqCst);
    }

    /// Take the pending reschedule request, if one is set.
    #[inline]
    pub(crate) fn take_reschedule(&self) -> bool {
        let had = self.need_resched.swap(false, Ordering::SeqCst);
        if had {
            self.resched_taken.fetch_add(1, Ordering::Relaxed);
        }
        had
    }

    /// Number of reschedule requests this CPU has consumed since boot.
    #[inline]
    pub fn reschedules_taken(&self) -> u64 {
        self.resched_taken.load(Ordering::Relaxed)
    }

    /// Whether a reschedule is pending (reporting only: it does not consume).
    #[inline]
    pub fn reschedule_pending(&self) -> bool {
        self.need_resched.load(Ordering::SeqCst)
    }

    /// Raise the request from the local CPU without an IPI (a wakeup that
    /// happened to target the CPU that caused it).
    #[inline]
    pub(crate) fn request_reschedule_local(&self) {
        self.need_resched.store(true, Ordering::SeqCst);
    }

    // ── Gate 5A: leave the park loop and start scheduling ──────────────────

    /// Ask this CPU to leave its park loop and enter its scheduler loop.
    ///
    /// Written by the BSP (via [`percpu::cpu_slot`], the flag is atomic), read
    /// and cleared by the parked CPU itself after its next `hlt` returns. The
    /// IPI is what wakes the CPU so the flag is actually observed; the flag is
    /// the request, exactly like [`Self::need_resched`].
    #[inline]
    pub(crate) fn request_start_scheduling(&self) {
        self.start_scheduling.store(true, Ordering::SeqCst);
    }

    /// Take the start-scheduling request, if one is pending.
    #[inline]
    pub(crate) fn take_start_scheduling(&self) -> bool {
        self.start_scheduling.swap(false, Ordering::SeqCst)
    }

    // ── per-CPU timer state (Stage 4/5: preemption) ───────────────────────

    /// Record the local APIC timer configuration for this CPU.
    ///
    /// `period_tsc == 0` with `running == false` is the parked state: the CPU
    /// is configured for preemption but takes no timer interrupt until Stage 5
    /// arms it.
    pub(crate) fn set_timer_state(&mut self, period_tsc: u64, running: bool) {
        self.timer_period_tsc.store(period_tsc, Ordering::SeqCst);
        self.timer_running.store(running, Ordering::SeqCst);
    }

    /// The TSC period this CPU's timer was last programmed with (0 = never).
    #[inline]
    pub fn timer_period_tsc(&self) -> u64 {
        self.timer_period_tsc.load(Ordering::SeqCst)
    }

    /// Whether this CPU's timer is currently running.
    #[inline]
    pub fn timer_running(&self) -> bool {
        self.timer_running.load(Ordering::SeqCst)
    }

    // ── per-CPU stack / segment reporting ─────────────────────────────────

    /// Top of this CPU's IST1 stack (the stack every IRQ gate switches to).
    #[inline]
    pub fn ist1_top(&self) -> u64 {
        self.ist1_top
    }

    /// Top of this CPU's IST2 stack: the stack all 32 exception gates use.
    #[inline]
    pub fn ist2_top(&self) -> u64 {
        self.ist2_top
    }

    /// `IA32_KERNEL_GS_BASE` programmed for this CPU.
    #[inline]
    pub fn gs_base(&self) -> u64 {
        self.gs_base
    }

    /// Thread slot this CPU runs when it has nothing else to do.
    #[inline]
    pub fn idle_task(&self) -> u16 {
        self.idle_task
    }

    pub(crate) fn set_stack(&mut self, bottom: u64, top: u64) {
        self.stack_bottom = bottom;
        self.kernel_rsp = top;
    }

    pub(crate) fn set_gdt(&mut self, gdt_base: u64, tss_base: u64) {
        self.gdt_base = gdt_base;
        self.tss_base = tss_base;
    }

    /// Record the IST stack tops this CPU's TSS was programmed with.
    pub(crate) fn set_ist(&mut self, ist1_top: u64, ist2_top: u64) {
        self.ist1_top = ist1_top;
        self.ist2_top = ist2_top;
    }

    /// Record the `IA32_KERNEL_GS_BASE` value this CPU was given.
    pub(crate) fn set_gs_base(&mut self, gs_base: u64) {
        self.gs_base = gs_base;
    }

    /// Record the segmentation state this CPU observed inside its own
    /// bring-up: `RSP`, the task register and the GDTR base.
    ///
    /// These are *read back* rather than recorded from what the BSP wrote,
    /// because the question they answer is "which TSS and whose stack is this
    /// CPU actually executing through" — which only the CPU itself can say.
    pub(crate) fn set_entry_context(&mut self, entry_rsp: u64, tr_sel: u16, gdtr_base: u64) {
        self.entry_rsp = entry_rsp;
        self.tr_sel = tr_sel;
        self.gdtr_base = gdtr_base;
    }

    /// Record the CR0 value this CPU observed after enabling write-protect.
    pub(crate) fn set_entry_cr0(&mut self, cr0: u64) {
        self.entry_cr0 = cr0;
    }

    /// CR0 observed after this CPU enabled write-protect during bring-up.
    #[inline]
    pub fn entry_cr0(&self) -> u64 {
        self.entry_cr0
    }

    /// Record the CR4 value this CPU observed after configuring FPU/SIMD.
    pub(crate) fn set_entry_cr4(&mut self, cr4: u64) {
        self.entry_cr4 = cr4;
    }

    /// CR4 observed during bring-up.
    #[inline]
    pub fn entry_cr4(&self) -> u64 {
        self.entry_cr4
    }

    /// Record the XCR0 value this CPU observed during bring-up (0 when FXSAVE-only).
    pub(crate) fn set_entry_xcr0(&mut self, xcr0: u64) {
        self.entry_xcr0 = xcr0;
    }

    /// XCR0 observed during bring-up (0 when FXSAVE-only).
    #[inline]
    pub fn entry_xcr0(&self) -> u64 {
        self.entry_xcr0
    }

    /// GDTR base this CPU observed (see [`Self::set_entry_context`]).
    #[inline]
    pub fn gdtr_base(&self) -> u64 {
        self.gdtr_base
    }

    /// Task register selector this CPU observed.
    #[inline]
    pub fn tr_sel(&self) -> u16 {
        self.tr_sel
    }

    /// `RSP` sampled in this CPU's bring-up entry point.
    #[inline]
    pub fn entry_rsp(&self) -> u64 {
        self.entry_rsp
    }

    /// Set the dedicated syscall kernel stack top.
    pub(crate) fn set_syscall_rstack(&mut self, top: u64) {
        self.syscall_rstack = top;
    }

    pub(crate) fn gdt_base(&self) -> u64 {
        self.gdt_base
    }
    pub(crate) fn tss_base(&self) -> u64 {
        self.tss_base
    }
    pub(crate) fn stack_bottom(&self) -> u64 {
        self.stack_bottom
    }

    /// True while this CPU is between the syscall entry `swapgs` and the
    /// matching exit `swapgs` (see the field docs on [`CpuLocal::in_syscall`]).
    #[inline]
    pub fn in_syscall(&self) -> bool {
        self.in_syscall != 0
    }

    /// Record whether this CPU is inside the syscall window.
    ///
    /// The window is entered by `syscall_entry` and exited by the epilogue or
    /// by [`crate::arch::leave_syscall_window`].
    pub(crate) fn set_in_syscall(&mut self, inside: bool) {
        self.in_syscall = if inside { 1 } else { 0 };
    }

    /// Record that a slice expired inside the syscall window, so the switch
    /// has to wait for the epilogue. Called from the timer IRQ.
    #[inline]
    pub(crate) fn defer_preemption(&self) {
        self.pending_preempt
            .store(true, core::sync::atomic::Ordering::SeqCst);
    }

    /// Take the deferred-preemption request, if one is pending.
    ///
    /// Takes rather than reads, because the request is a one-shot: once the
    /// epilogue has seen it the debt is discharged, whether or not it ends up
    /// switching. The thread may have blocked or exited inside the very
    /// syscall that is returning, and then there is nothing to defer to.
    #[inline]
    pub(crate) fn take_deferred_preemption(&self) -> bool {
        self.pending_preempt
            .swap(false, core::sync::atomic::Ordering::SeqCst)
    }

    /// Drop a deferred-preemption request without honouring it.
    ///
    /// Called when a thread is scheduled in, so a request left behind by an
    /// earlier thread — one that blocked or exited before its epilogue ran —
    /// can never be charged to a different thread.
    #[inline]
    pub(crate) fn clear_deferred_preemption(&self) {
        self.pending_preempt
            .store(false, core::sync::atomic::Ordering::SeqCst);
    }
}

/// A synchronizable slot holding one [`CpuLocal`].
struct Slot(UnsafeCell<CpuLocal>);
// SAFETY: each slot is normally accessed only by its own CPU (plus the BSP
// reading tick counters, which are atomic).
unsafe impl Sync for Slot {}

static CPUS: [Slot; MAX_CPUS] = {
    const INIT: Slot = Slot(UnsafeCell::new(CpuLocal::new()));
    [INIT; MAX_CPUS]
};

/// `cpu_slot` hands out the `CpuLocal` inside a [`Slot`]. The console token
/// is that address, and [`cpulocal_index`] divides by `size_of::<Slot>()`.
/// A single-field slot with the same size as `CpuLocal` has the field at
/// offset 0, so the GS base is the slot base.
const _: () = assert!(core::mem::size_of::<Slot>() == core::mem::size_of::<CpuLocal>());

/// Slot index if `addr` is the base of one [`CpuLocal`] in [`CPUS`].
///
/// GS is programmed to that address. The console lock uses it as the owner
/// token so two CPUs never compare equal just because `this_cpu_id` failed.
pub fn cpulocal_index(addr: u64) -> Option<usize> {
    let base = CPUS.as_ptr() as u64;
    let stride = core::mem::size_of::<Slot>() as u64;
    let span = stride.saturating_mul(MAX_CPUS as u64);
    if stride == 0 || addr < base || addr >= base.saturating_add(span) {
        return None;
    }
    let off = addr - base;
    if off % stride != 0 {
        return None;
    }
    Some((off / stride) as usize)
}

/// Return a raw pointer to the BSP's (slot 0) CpuLocal, for GS-base setup.
pub fn bsp_cpulocal() -> *const CpuLocal {
    // SAFETY: CPUS[0] is initialized at compile time and its CpuLocal field is
    // stable for the kernel lifetime.
    unsafe { &*CPUS[0].0.get() }
}

/// apic id -> cpu_id mapping table, filled during SMP bring-up.
/// `count` is the number of valid entries.
static APIC_IDS: [core::sync::atomic::AtomicU32; MAX_CPUS] = {
    const A: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(u32::MAX);
    [A; MAX_CPUS]
};
static APIC_COUNT: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Record the apic ids of all online CPUs (fill order defines cpu_id).
pub fn set_apic_ids(apic_ids: &[u32]) {
    for (i, &id) in apic_ids.iter().take(MAX_CPUS).enumerate() {
        APIC_IDS[i].store(id, core::sync::atomic::Ordering::SeqCst);
    }
    APIC_COUNT.store(
        apic_ids.len().min(MAX_CPUS),
        core::sync::atomic::Ordering::SeqCst,
    );
}

/// Read the running CPU's local APIC id via CPUID leaf 1, EBX bits 31:24.
#[inline]
fn read_apic_id() -> u32 {
    let r = crate::arch::x86_64::cpu::cpuid(0x0000_0001, 0);
    r.ebx >> 24
}

/// Map an apic id to a cpu_id, returning `Some(cpu_id)`.
fn apic_to_cpu(apic_id: u32) -> Option<usize> {
    let count = APIC_COUNT.load(core::sync::atomic::Ordering::SeqCst);
    for i in 0..count {
        if APIC_IDS[i].load(core::sync::atomic::Ordering::SeqCst) == apic_id {
            return Some(i);
        }
    }
    None
}

/// Index `cpu_id` the array bounds (never out of range).
fn slot_index(cpu_id: usize) -> usize {
    if cpu_id < MAX_CPUS {
        cpu_id
    } else {
        0
    }
}

/// Lookups that could not be attributed to a CPU *after* the apic-id table was
/// registered.
///
/// Pre-registration misses are not counted: see [`this_cpu_index`]. This is the
/// number `smp::this_cpu_id` consults, because it is the one that actually
/// means "slot resolution cannot be trusted".
static UNRESOLVED_LOOKUPS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Lookups that could not be attributed to a CPU once the table existed.
pub fn unresolved_lookups() -> u64 {
    UNRESOLVED_LOOKUPS.load(core::sync::atomic::Ordering::SeqCst)
}

/// Resolve this CPU's slot, recording a miss.
///
/// The `unwrap_or(0)` fallback is what lets two CPUs share one `CpuLocal` if
/// the apic-id table is wrong, so every miss is counted on the slot that is
/// handed out. `CpuLocal::misrouted_lookups` is reported at boot.
///
/// A miss is only *counted* once the apic-id table has entries. Before
/// `[SMP] step 2` runs, `APIC_COUNT` is 0 and `apic_to_cpu` fails for
/// everybody — including the BSP, hundreds of times over the seconds of early
/// boot. Those are not misroutes: slot 0 is the correct answer while only the
/// BSP is running. Counting them used to brand slot 0 — the BSP's own slot —
/// permanently untrustworthy, because the fallback attributes a miss to the
/// slot it hands out rather than to the CPU that missed. Measured on a 2-CPU
/// machine: `misrouted=186` on cpu0, `0` on cpu1, with every one of the 186
/// occurring before registration.
fn this_cpu_index() -> usize {
    let apic_id = read_apic_id();
    match apic_to_cpu(apic_id) {
        Some(cpu_id) => slot_index(cpu_id),
        None => {
            let idx = slot_index(0);
            if APIC_COUNT.load(core::sync::atomic::Ordering::SeqCst) != 0 {
                UNRESOLVED_LOOKUPS.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
                // SAFETY: shared counter only.
                unsafe { (*CPUS[idx].0.get()).count_misrouted_lookup() };
            }
            idx
        }
    }
}

/// Slot index of the CPU executing this call.
///
/// Same resolution as [`current`]: slot 0 before the MADT table exists, and
/// the matching slot after it does. Interrupt handlers can call it.
pub fn current_index() -> usize {
    this_cpu_index()
}

/// Immutable reference to the current CPU's [`CpuLocal`].
pub fn current() -> &'static CpuLocal {
    // SAFETY: the slot is stable for the kernel lifetime; we only hand out
    // shared reads here.
    unsafe { &*CPUS[this_cpu_index()].0.get() }
}

/// Mutable reference to the current CPU's [`CpuLocal`] (used during bring-up).
pub fn current_mut() -> &'static mut CpuLocal {
    // SAFETY: single writer per CPU during init.
    unsafe { &mut *CPUS[this_cpu_index()].0.get() }
}

/// Mutable reference to CPU `cpu_id`'s slot (BSP-side set-up of APs).
pub fn cpu_slot_mut(cpu_id: usize) -> &'static mut CpuLocal {
    // SAFETY: called single-threaded by the BSP during bring-up.
    unsafe { &mut *CPUS[slot_index(cpu_id)].0.get() }
}

/// Shared reference to CPU `cpu_id`'s slot.
pub fn cpu_slot(cpu_id: usize) -> &'static CpuLocal {
    // SAFETY: shared reads only.
    unsafe { &*CPUS[slot_index(cpu_id)].0.get() }
}

/// Return a slice of the apic ids (for printing).
pub fn apic_ids() -> alloc::vec::Vec<u32> {
    let count = APIC_COUNT.load(Ordering::SeqCst);
    (0..count)
        .map(|i| APIC_IDS[i].load(Ordering::SeqCst))
        .collect()
}

// ── CPU-set queries (Stage 4/5 need these to iterate CPUs) ────────────────
//
// `online_mask` and `for_each_online` have no caller yet: Stage 3 parks every
// AP, so nothing needs to iterate the online set. They are part of the
// per-CPU contract Stage 4 (synchronization) and Stage 5 (multicore
// scheduling) consume, and the `allow` keeps that honest rather than hiding a
// finding.
#[allow(dead_code)]
pub fn online_mask() -> u32 {
    let mut mask = 0u32;
    for i in 0..configured_cpus().min(32) {
        if cpu_slot(i).is_online() {
            mask |= 1 << i;
        }
    }
    mask
}

/// Invoke `f` with every CPU that reached the online state.
#[allow(dead_code)]
pub fn for_each_online<F: FnMut(&CpuLocal)>(mut f: F) {
    for i in 0..configured_cpus() {
        let cl = cpu_slot(i);
        if cl.is_online() {
            f(cl);
        }
    }
}

/// Number of CPU slots the MADT reported (`set_apic_ids` argument length).
///
/// This is the *configured* count, not the number that came up — use
/// [`online_count`] / [`online_mask`] for that.
pub fn configured_cpus() -> usize {
    APIC_COUNT.load(Ordering::SeqCst)
}

/// Number of CPUs that reached [`CpuState::Online`] or [`CpuState::Parked`].
pub fn online_count() -> usize {
    (0..configured_cpus())
        .filter(|&i| cpu_slot(i).is_online())
        .count()
}

/// Invoke `f` with every configured CPU's `CpuLocal`.
///
/// Part of the Stage 4/5 per-CPU contract, like [`online_mask`]; see the note
/// above that group.
#[allow(dead_code)]
pub fn for_each_cpu<F: FnMut(&CpuLocal)>(mut f: F) {
    for i in 0..configured_cpus() {
        f(cpu_slot(i));
    }
}

/// Bump the current CPU's local APIC timer tick counter (called from IRQ).
pub fn on_timer_tick() {
    crate::mm::shootdown_rt::handshake_from_handler();
    let apic_id = read_apic_id();
    match apic_to_cpu(apic_id) {
        Some(cpu_id) => {
            // SAFETY: the atomic inside the slot can be touched from any CPU
            // safely.
            unsafe {
                (*CPUS[slot_index(cpu_id)].0.get())
                    .tick_count
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
        // An unrecognised apic id used to fall back to slot 0 silently, which
        // charged another CPU's ticks to the BSP. Count it instead so a
        // routing bug is visible in the boot report rather than hidden in a
        // counter that merely looks slightly wrong.
        None => cpu_slot(0).count_misrouted_lookup(),
    }
}
