//! Kernel glue for syscalls 43-46. `dispatch_syscall` routes all four here
//! through `live::thread_syscall` (Stage D).
//!
//! `run` is the whole sequence, written once against the `Kernel` trait so
//! host tests drive the same code with a model that checks the lock order.
//! `live` implements the trait over `proc` and `mm` in the kernel build.
//!
//! - G0, a short scheduler guard: the caller's identity, from the scheduler.
//! - No guard: the register pre-gate, then the address-space pin, then at
//!   most one `copy_from_user`, which takes the scheduler lock itself.
//! - G1: identity again, the group, the page walk under the pin, `trap`.
//! - G2, only for a spawn: commit `NoFrame`, which rolls back. This stage
//!   allocates nothing.
//! - With no guard held the pin is dropped (its drop takes the lock), and
//!   only then may a process exit leave the syscall.
#![cfg(thread_words)]

use crate::syscall::SyscallFrame;
use crate::thread_adapter::{
    fetch, gate, Caller, Fetch, Leaf, ProcessService, Route, Scratch, Table, UserCopy, Walk,
};
use crate::thread_group::entry::Fault;
use crate::thread_group::{Allocation, Error, Group, SET_TLS};
use crate::thread_model as policy;

const PAGE_BYTES: usize = policy::PAGE_SIZE as usize;

/// One table slot per process slot.
pub const SLOTS: usize = 32;
pub type Threads = Table<ProcessService, SLOTS>;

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
    fn group() -> Result<Group<ProcessService>, Error>;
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

    // No guard: pin only for a call that walks, then at most one user copy.
    let walks = gate(frame).is_some() || frame.rax == SET_TLS;
    let pin = if walks { k.pin(who.pid) } else { None };
    let mut scratch: Scratch = [[0; PAGE_BYTES]; 2];
    let fetched = if pin.is_some() {
        fetch(frame, &mut Copier(&mut *k), &mut scratch)
    } else {
        Fetch::Refused
    };

    // G1: the same caller, its group, the walk under the pin, trap.
    let mut g1 = k.lock();
    let step = if K::identity(&mut g1) == Some(who) {
        let walk = Pinned { kernel: &*k, pin: pin.as_ref() };
        let table = K::threads(&mut g1);
        let result = match table.open(who, K::group) {
            Ok(_) => table.trap(who, frame, fetched, &scratch, &walk),
            Err(fault) => Err(fault),
        };
        match result {
            Ok(_) => Ok(table.settle(who.pid, frame, result)),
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
    use crate::sched_model::cpu_budget::Limit;
    use crate::syscall::SyscallFrame;
    use crate::thread_adapter::{ProcessService, Table};
    use crate::thread_group::{Error, Group};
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
            let found = crate::mm::vmm::walk(pin.pml4(), page)?;
            let attrs = found.attrs();
            Some(Leaf {
                frame: found.phys & !(crate::mm::PAGE_SIZE - 1),
                user: attrs.user(),
                writable: attrs.writable(),
                executable: attrs.executable(),
            })
        }
        fn group() -> Result<Group<ProcessService>, Error> {
            // OQ2 is open. Placeholder: a full-share limit on every CPU, no
            // reserved CPU, so the group adds no second budget. Every spawn
            // commits NoFrame and rolls back, so the budget is never charged.
            let limit = Limit::new(1, 1, 0, u32::MAX).ok_or(Error::NoCpu)?;
            Group::new(ProcessService::new(), limit, u32::MAX, 0, 0)
        }
        fn exit(&mut self, code: i64) -> ! {
            crate::arch::leave_syscall_window();
            proc::exit_current(code)
        }
    }

    /// The syscall 43-46 arm of `dispatch_syscall`.
    pub fn thread_syscall(frame: &SyscallFrame) -> u64 {
        call(&mut Live, frame)
    }
}
