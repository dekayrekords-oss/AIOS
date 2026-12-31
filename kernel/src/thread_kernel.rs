//! Kernel glue for syscalls 43-46. `dispatch_syscall` routes all four here
//! through `live::thread_syscall` (Stage D).
//!
//! `run` is the whole sequence, written once against the `Kernel` trait so
//! host tests drive the same code with a model that checks the lock order.
//! `live` implements the trait over `proc` and `mm` in the kernel build.
//!
//! - G0, a short scheduler guard: the caller's identity, from the scheduler.
//! - No guard and no pin: the register pre-gate and at most one
//!   `copy_from_user`. Stage E1: the copy comes before the pin, so a copy
//!   that faults and never returns cannot leave the address space pinned.
//! - No guard: the address-space pin, only for a call that walks. Taking it
//!   takes the scheduler lock itself.
//! - G1: identity again, the CPU policy (Stage E2), the group, the page walk
//!   under the pin, `trap`; for an accepted set-TLS, the FS base is installed
//!   before G1 ends. A thread exit that leaves other members live holds its
//!   group slot with an operation from before `trap`.
//! - G2, only for a spawn: commit `NoFrame`, which rolls back. This stage
//!   allocates nothing.
//! - With no guard held the pin is dropped (its drop takes the lock), and
//!   only then may a process exit leave the syscall.
//! - Stage E2: a thread exit that left other members live is refused
//!   safely: in its own G2 the operation is released and the group sealed.
//! - Stage E4a: with no CPU policy a thread exit (44), thread-self (45) or
//!   set-TLS (46) opens the group without a budget, as before Stage E2; a
//!   spawn (43) is refused (Unavailable), group or not.
#![cfg(thread_words)]

use crate::sched_model::cpu_budget::Limit;
use crate::syscall::SyscallFrame;
use crate::thread_adapter::{
    fetch, gate, Caller, Fetch, Leaf, ProcessService, Route, Scratch, Table, UserCopy, Walk,
};
use crate::thread_group::entry::Fault;
use crate::thread_group::{Allocation, Error, Group, SET_TLS, THREAD_EXIT, THREAD_SELF, THREAD_SPAWN};
use crate::thread_model as policy;
use crate::thread_proc::{call_group_policy, GroupCpuPolicy};

const PAGE_BYTES: usize = policy::PAGE_SIZE as usize;

// Page-table entry bits the walk reads (Intel SDM Vol. 3A, 4.5).
const PRESENT: u64 = 1;
const WRITABLE: u64 = 1 << 1;
const USER: u64 = 1 << 2;
const LARGE: u64 = 1 << 7;
const NO_EXECUTE: u64 = 1 << 63;
const ADDRESS: u64 = 0x000f_ffff_ffff_f000;

/// What a user-mode access to `page` gets through the 4-level tables at
/// `pml4`. `read(table, index)` is one entry of the table at physical
/// `table`, 0 when it cannot be read. Every level must be present, or `None`.
/// The access is the whole path's, not the leaf's: `user` and `writable` hold
/// only if U/S and R/W are set at every level (PML4, PDPT, PD, PT), and
/// `executable` only if no level sets NX. A PS bit ends the walk at the PDPT
/// (1 GiB) or PD (2 MiB); at the PML4 it is reserved and refused.
pub fn walk_user_page(pml4: u64, page: u64, read: impl Fn(u64, usize) -> u64) -> Option<Leaf> {
    let mut table = pml4;
    let (mut user, mut writable, mut executable) = (true, true, true);
    for level in 0..4u32 {
        let shift = 39 - 9 * level;
        let entry = read(table, ((page >> shift) & 0x1ff) as usize);
        if entry & PRESENT == 0 {
            return None;
        }
        user &= entry & USER != 0;
        writable &= entry & WRITABLE != 0;
        executable &= entry & NO_EXECUTE == 0;
        let large = level < 3 && entry & LARGE != 0;
        if large && level == 0 {
            return None;
        }
        if large || level == 3 {
            let span = 1u64 << shift;
            let frame = (entry & ADDRESS & !(span - 1)) | (page & (span - 1) & !(PAGE_BYTES as u64 - 1));
            return Some(Leaf { frame, user, writable, executable });
        }
        table = entry & ADDRESS;
    }
    None
}

/// One table slot per process slot.
pub const SLOTS: usize = 32;
pub type Threads = Table<ProcessService, SLOTS>;

// S1 (Stage E1): ceilings on the types the syscall path holds. `Scratch` is
// a local of `run`; a `Group` is built on the stack when a process first
// opens its slot; `Threads` is the static table and never on the stack.
pub const SCRATCH_BYTES: usize = 8192;
pub const GROUP_MAX_BYTES: usize = 5120;
pub const THREADS_MAX_BYTES: usize = 196_608;
const _: () = assert!(core::mem::size_of::<Scratch>() == SCRATCH_BYTES);
const _: () = assert!(SCRATCH_BYTES == 2 * PAGE_BYTES);
const _: () = assert!(core::mem::size_of::<Group<ProcessService>>() <= GROUP_MAX_BYTES);
const _: () = assert!(core::mem::size_of::<Threads>() <= THREADS_MAX_BYTES);

/// What the glue takes from the kernel.
pub trait Kernel {
    /// Proof that the scheduler lock is held; dropping it releases the lock.
    type Guard;
    /// A counted borrow of the caller's address space. Its drop takes the
    /// scheduler lock, so it is dropped only with no guard held.
    type Pin;
    fn lock(&mut self) -> Self::Guard;
    fn threads(guard: &mut Self::Guard) -> &mut Threads;
    fn identity(guard: &mut Self::Guard) -> Option<Caller>;
    fn pin(&mut self, pid: u16) -> Option<Self::Pin>;
    /// The one user copy. Never called with a guard held.
    fn copy(&mut self, address: u64, out: &mut [u8]) -> bool;
    /// Read-only walk of the pinned tables. Called only under G1.
    fn leaf(&self, pin: &Self::Pin, page: u64) -> Option<Leaf>;
    /// Make `base` the calling thread's FS base, saved for its next
    /// switch-in. Under G1 only. `false`: refused, nothing changed.
    fn install_tls(guard: &mut Self::Guard, base: u64) -> bool;
    /// Stage E2 (OQ2): the CPU policy for the caller's group, read from its
    /// process under G1. `None` when the process has none; since Stage E4a a
    /// thread exit, thread-self or set-TLS then still opens the budget-less
    /// group (`NO_BUDGET_GROUP`) and only a spawn is refused.
    fn cpu_policy(guard: &mut Self::Guard, who: Caller) -> Option<GroupCpuPolicy>;
    /// Leave the syscall window and exit the process. No guard, no pin.
    fn exit(&mut self, code: i64) -> !;
}

/// Outcome of one call, after every guard and the pin are released.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Done {
    Return(u64),
    Refused(Fault),
    Exit(i64),
}

/// The group a process opens, from its CPU policy: a full-share budget
/// (period 1, quota 1) on the policy's mask. No policy: no CPU.
pub fn make_group(policy: Option<GroupCpuPolicy>) -> Result<Group<ProcessService>, Error> {
    let p = policy.ok_or(Error::NoCpu)?;
    let limit = Limit::new(1, 1, u64::from(p.limit_mask), p.eligible).ok_or(Error::NoCpu)?;
    Group::new(ProcessService::new(), limit, p.affinity, p.rt_isolated, p.now)
}

struct Copier<'a, K: Kernel>(&'a mut K);

impl<K: Kernel> UserCopy for Copier<'_, K> {
    fn copy(&mut self, address: u64, out: &mut [u8]) -> bool {
        self.0.copy(address, out)
    }
}

struct Pinned<'a, K: Kernel> {
    kernel: &'a K,
    pin: Option<&'a K::Pin>,
}

impl<K: Kernel> Walk for Pinned<'_, K> {
    fn leaf(&self, page: u64) -> Option<Leaf> {
        let pin = self.pin?;
        self.kernel.leaf(pin, page)
    }
}

/// One 43-46 call. Registers never name the caller, a frame, an owner or a
/// pin; r9 is not read.
pub fn run<K: Kernel>(k: &mut K, frame: &SyscallFrame) -> Done {
    // G0: the caller, from the scheduler.
    let who = {
        let mut g0 = k.lock();
        K::identity(&mut g0)
    };
    let Some(who) = who else { return Done::Refused(Fault::Stale) };

    // No guard and no pin: at most one user copy, after the pre-gate. A copy
    // that faults and never returns holds nothing that must be given back.
    let mut scratch: Scratch = [[0; PAGE_BYTES]; 2];
    let copied = fetch(frame, &mut Copier(&mut *k), &mut scratch);

    // No guard: pin only for a call that walks. Without the pin the copy is
    // not used: trap sees a refused fetch and no page is walked.
    let walks = gate(frame).is_some() || frame.rax == SET_TLS;
    let pin = if walks { k.pin(who.pid) } else { None };
    let fetched = if pin.is_some() { copied } else { Fetch::Refused };

    // G1: the same caller, its group, the walk under the pin, trap.
    let mut g1 = k.lock();
    let mut exit_op = None;
    let step = if K::identity(&mut g1) == Some(who) {
        // The policy is read before the table is borrowed from the guard.
        let policy = K::cpu_policy(&mut g1, who);
        let policy = call_group_policy(policy, matches!(frame.rax, THREAD_EXIT | THREAD_SELF | SET_TLS));
        let walk = Pinned { kernel: &*k, pin: pin.as_ref() };
        let table = K::threads(&mut g1);
        let result = match table.open(who, || make_group(policy)) {
            // A spawn never runs without a process CPU policy, group or not.
            Ok(_) if policy.is_none() && frame.rax == THREAD_SPAWN => Err(Fault::Unavailable),
            Ok(_) => {
                exit_op = table.retain_exit(who, frame);
                let result = table.trap(who, frame, fetched, &scratch, &walk);
                // A refused exit, or one that sealed the group, keeps nothing.
                if result.is_err() || table.is_sealed(who.pid) {
                    if let Some(op) = exit_op.take() {
                        table.release_exit_op(who.pid, op);
                    }
                }
                result
            }
            Err(fault) => Err(fault),
        };
        match result {
            Ok(_) => {
                let route = table.settle(who.pid, frame, result);
                // An accepted set-TLS installs the base it recorded, or fails.
                if frame.rax == SET_TLS && matches!(route, Route::Return(_)) {
                    if policy::tls_base_valid(frame.rdi) && K::install_tls(&mut g1, frame.rdi) {
                        Ok(route)
                    } else {
                        Err(Fault::Invalid)
                    }
                } else {
                    Ok(route)
                }
            }
            Err(fault) => Err(fault),
        }
    } else {
        Err(Fault::Stale)
    };
    drop(g1);

    let route = match step {
        Ok(route) => route,
        Err(fault) => {
            drop(pin);
            return Done::Refused(fault);
        }
    };
    match route {
        Route::Return(value) => {
            drop(pin);
            Done::Return(value)
        }
        Route::Commit(reservation) => {
            // G2. No frame is allocated in this stage: the reviewed rollback.
            let mut g2 = k.lock();
            let rolled = K::threads(&mut g2).commit(who.pid, reservation, Allocation::NoFrame);
            drop(g2);
            drop(pin);
            match rolled {
                Ok(start) => Done::Return(start.id.raw()),
                Err(fault) => Done::Refused(fault),
            }
        }
        Route::ProcessExit(code) => {
            drop(pin);
            Done::Exit(code)
        }
        Route::ThreadExit(_) => {
            // Stage E2 until E5b: no thread may leave alone yet. Refused
            // safely in its own G2: the held operation is released and the
            // group sealed, as an unsealed exit was before. Never reached
            // while every spawn rolls back.
            let mut g2 = k.lock();
            let table = K::threads(&mut g2);
            if let Some(op) = exit_op {
                table.release_exit_op(who.pid, op);
            }
            table.kill_process(who.pid, who.pid_generation);
            drop(g2);
            drop(pin);
            Done::Refused(Fault::Stale)
        }
        Route::Refuse => {
            drop(pin);
            Done::Refused(Fault::Stale)
        }
    }
}

/// `run`, then the value for rax. A sealed thread exit leaves the process.
pub fn call<K: Kernel>(k: &mut K, frame: &SyscallFrame) -> u64 {
    match run(k, frame) {
        Done::Return(value) => value,
        Done::Refused(fault) => fault.legacy(),
        Done::Exit(code) => k.exit(code),
    }
}

#[cfg(target_os = "uefi")]
pub(crate) mod live {
    use super::{call, Caller, Kernel, Leaf, Threads, SLOTS};
    use crate::proc::{self, AspacePin, SchedGuard};
    use crate::syscall::SyscallFrame;
    use crate::thread_adapter::Table;
    use crate::thread_group::{Id, Op};
    use crate::thread_proc::GroupCpuPolicy;
    use core::cell::UnsafeCell;

    const _: () = assert!(SLOTS == proc::MAX_PROCS);

    struct Cells(UnsafeCell<Threads>);
    // SAFETY: reached only through `Live::threads`, which needs the
    // scheduler guard and returns a borrow that cannot outlive it.
    unsafe impl Sync for Cells {}
    static THREADS: Cells = Cells(UnsafeCell::new(Table::new()));

    pub(crate) struct Live;

    impl Kernel for Live {
        type Guard = SchedGuard;
        type Pin = AspacePin;
        fn lock(&mut self) -> SchedGuard {
            proc::lock_sched_pub()
        }
        fn threads(_: &mut SchedGuard) -> &mut Threads {
            // SAFETY: the guard is `sched.runq`; see `Cells`.
            unsafe { &mut *THREADS.0.get() }
        }
        fn identity(guard: &mut SchedGuard) -> Option<Caller> {
            let (pid, pid_generation, tid, tid_generation) = proc::current_identity_locked(guard)?;
            Some(Caller { pid, pid_generation, tid, tid_generation })
        }
        fn pin(&mut self, pid: u16) -> Option<AspacePin> {
            proc::pin_aspace(pid)
        }
        fn copy(&mut self, address: u64, out: &mut [u8]) -> bool {
            let len = out.len();
            crate::mm::usercopy::copy_from_user(out, address, len).is_ok()
        }
        fn leaf(&self, pin: &AspacePin, page: u64) -> Option<Leaf> {
            super::walk_user_page(pin.pml4(), page, crate::mm::vmm::read_entry)
        }
        fn install_tls(guard: &mut SchedGuard, base: u64) -> bool {
            proc::set_current_fs_base_locked(guard, base)
        }
        fn cpu_policy(guard: &mut SchedGuard, who: Caller) -> Option<GroupCpuPolicy> {
            proc::group_cpu_policy_locked(guard, who.pid, who.tid)
        }
        fn exit(&mut self, code: i64) -> ! {
            crate::arch::leave_syscall_window();
            proc::exit_current(code)
        }
    }

    /// The syscall 43-46 arm of `dispatch_syscall`. Never inlined, so the
    /// Stage E1 stack check finds it as the root of the 43-46 call graph.
    #[inline(never)]
    pub fn thread_syscall(frame: &SyscallFrame) -> u64 {
        call(&mut Live, frame)
    }

    // Stage E4c1: the group table as `proc` sees it, under the scheduler
    // guard `proc` already holds. Nothing calls these yet: the thread exit
    // uses the first from Stage E4c1 (unreachable until E5b), the teardown
    // rewrites of Stage E4c2 use all three.

    /// Seal the group of exactly this process generation (`proc` passes
    /// the pid and `p.generation`). `false`: the table holds no such group.
    #[allow(dead_code)]
    pub(crate) fn kill_process_locked(guard: &mut SchedGuard, pid: u16, generation: u32) -> bool {
        Live::threads(guard).kill_process(pid, generation)
    }

    /// An exited member is off its CPU: release its operation, drop its
    /// published control word (Gone or Invalid is expected for a detached or
    /// sealed member) and unbind its kernel thread.
    #[allow(dead_code)]
    pub(crate) fn finish_exited_member_locked(guard: &mut SchedGuard, pid: u16, op: Option<Op>, id: Id) -> bool {
        Live::threads(guard).finish_exited_member(pid, op, id)
    }

    /// The process is reaped: seal its group and free the table slot once
    /// drained. `true` when no slot holds this (pid, generation) any more.
    #[allow(dead_code)]
    pub(crate) fn release_process_locked(guard: &mut SchedGuard, pid: u16, generation: u32) -> bool {
        Live::threads(guard).release(pid, generation)
    }
}
