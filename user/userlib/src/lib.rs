//! User-side of the AIOS syscall ABI v2 (SYSCALL/SYSRET model).
//!
//! User programs are position-dependent ET_EXEC images. Syscalls are issued
//! via the `syscall` instruction (x86_64 syscall ABI: rax=n, rdi/rsi/rdx/r10/r8/r9=args).
//! The kernel sets IA32_LSTAR to the kernel's `syscall_entry` stub address.

#![no_std]

use core::arch::asm;

/// Syscall operation numbers (AIOS ABI v2). Must match the kernel.
pub const SYS_EXIT: u64 = 0;
pub const SYS_WRITE: u64 = 1;
pub const SYS_READ: u64 = 2;
pub const SYS_YIELD: u64 = 3;
pub const SYS_GETPID: u64 = 4;
pub const SYS_TESTSEC: u64 = 5;
pub const SYS_IPC_CREATE: u64 = 6;
pub const SYS_IPC_SEND: u64 = 7;
pub const SYS_IPC_RECV: u64 = 8;
pub const SYS_HANDLE_CLOSE: u64 = 9;
pub const SYS_SLEEP: u64 = 10;
/// Read this thread's scheduling counters (see the kernel's `SYS_SCHED_INFO`).
pub const SYS_SCHED_INFO: u64 = 11;
/// See `kernel::syscall::SYS_FILE_OPEN`.
pub const SYS_FILE_OPEN: u64 = 12;
/// See `kernel::syscall::SYS_FILE_READ`.
pub const SYS_FILE_READ: u64 = 13;
/// See `kernel::syscall::SYS_FILE_CREATE`.
pub const SYS_FILE_CREATE: u64 = 14;
/// See `kernel::syscall::SYS_FILE_WRITE`.
pub const SYS_FILE_WRITE: u64 = 15;
/// See `kernel::syscall::SYS_IPC_LAST_SENDER`.
pub const SYS_IPC_LAST_SENDER: u64 = 16;
/// See `kernel::syscall::SYS_CLOCK_MS`.
pub const SYS_CLOCK_MS: u64 = 17;
/// Mirrors `kernel::syscall::SYS_IPC_RECV_TIMED_OUT`. `SYS_IPC_RECV`'s resume
/// value when a deadline or cancellation ended the wait rather than a
/// delivered message -- distinct from a real length and from the generic
/// failure code `u64::MAX`.
pub const IPC_RECV_TIMED_OUT: u64 = u64::MAX - 1;
/// Publish one of my port handles into another process's table, reduced.
///
/// Numbered 18 here rather than the 12 this carried on its own branch: the
/// integration tree already assigned 12..17 to the file and clock syscalls, so
/// the branch's "every existing syscall number keeps its meaning" holds only
/// against its own base.
pub const SYS_IPC_GRANT: u64 = 18;
/// Resolve a kernel-announced port id to my own handle for it.
pub const SYS_IPC_LOOKUP: u64 = 19;
/// **Test-only.** Hold an IPC operation reference across a syscall boundary.
///
/// Used by the IPC lifetime tests so a real process on a real CPU can hold a
/// port mid-operation while another CPU tries to reclaim it. No shipped program
/// calls it; see the kernel's `SYS_IPC_GATE` documentation.
pub const SYS_IPC_GATE: u64 = 20;
/// Final bus syscall numbers (see `docs/GEMINI_BUS_LEDGER.md` §3). 30..=34.
pub const SYS_SHM_CREATE: u64 = 30;
pub const SYS_SHM_MAP: u64 = 31;
pub const SYS_SHM_UNMAP: u64 = 32;
pub const SYS_WAIT: u64 = 33;
pub const SYS_WAKE: u64 = 34;
pub const SYS_SHM_INFO: u64 = 35;
pub const SYS_PID_LIVE: u64 = 36;
/// Test-only, armed by the kernel's allocator `#PF` recovery guest test.
pub const SYS_TEST_HEAP_PF: u64 = 37;
/// Monotonic nanoseconds since boot (see `kernel::syscall::SYS_CLOCK_NS`).
pub const SYS_CLOCK_NS: u64 = 38;
/// Active CPU SIMD/XSAVE capabilities preserved across kernel switches.
pub const SYS_CPU_FEATURES: u64 = 39;

/// `cpu_features()` capability bits (must match `kernel::fpu_model`).
pub const CPU_FEAT_SSE2: u64 = 1 << 0;
pub const CPU_FEAT_SSSE3: u64 = 1 << 1;
pub const CPU_FEAT_SSE4_1: u64 = 1 << 2;
pub const CPU_FEAT_AVX: u64 = 1 << 3;
pub const CPU_FEAT_AVX2: u64 = 1 << 4;
pub const CPU_FEAT_F16C: u64 = 1 << 5;
pub const CPU_FEAT_XSAVE: u64 = 1 << 6;
pub const CPU_FEAT_AVX_SAVED: u64 = 1 << 7;

/// See `kernel::syscall::SYS_FILE_STAT`.
pub const SYS_FILE_STAT: u64 = 40;
/// See `kernel::syscall::SYS_FILE_SEEK`.
pub const SYS_FILE_SEEK: u64 = 41;
pub const SYS_SET_BUDGET: u64 = 42;

/// Cursor anchor for [`file_seek`], matching the VFS/kernel seek contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeekFrom {
    Start(u64),
    Current(i64),
    End(i64),
}

/// Trigger the armed allocator-lock `#PF` probe. Normal callers get `u64::MAX`.
pub fn heap_pf_probe(va: u64) -> u64 {
    syscall(SYS_TEST_HEAP_PF, va, 0, 0)
}

pub const WAIT_WOKEN: u64 = 0;
pub const WAIT_DIFFERED: u64 = 1;
pub const WAIT_TIMED_OUT: u64 = 2;
pub const WAIT_CANCELLED: u64 = 3;
pub const WAIT_ERR: u64 = u64::MAX;

pub const SHM_PROT_READ: u64 = 1 << 0;
pub const SHM_PROT_RW: u64 = (1 << 0) | (1 << 1);

pub const SHM_RIGHT_READ: u64 = 1 << 0;
pub const SHM_RIGHT_WRITE: u64 = 1 << 1;
pub const SHM_RIGHT_GRANT: u64 = 1 << 3;

/// Hold an operation reference on `handle` until released or killed.
///
/// Returns false if the handle was refused.
pub fn ipc_gate_enter(handle: u64) -> bool {
    syscall(SYS_IPC_GATE, handle, 0, 0) != u64::MAX
}

/// Release this thread's held operation reference.
pub fn ipc_gate_exit() -> bool {
    syscall(SYS_IPC_GATE, 0, 1, 0) != u64::MAX
}

/// True once the kernel has asked this thread to release its reference.
pub fn ipc_gate_release_requested() -> bool {
    syscall(SYS_IPC_GATE, 0, 2, 0) == 1
}

/// Fields of the [`syscall`](SYS_SCHED_INFO) return value.
pub const SCHED_INFO_PREEMPT_SHIFT: u32 = 0;
pub const SCHED_INFO_SWITCH_SHIFT: u32 = 16;
pub const SCHED_INFO_TICK_SHIFT: u32 = 32;
pub const SCHED_INFO_SCHED_SHIFT: u32 = 48;
pub const SCHED_INFO_FIELD_MASK: u64 = 0xFFFF;

pub const STDIN_FD: u64 = 0;
pub const STDOUT_FD: u64 = 1;
pub const STDERR_FD: u64 = 2;

/// Raw syscall entry using the `syscall` instruction.
/// Uses x86_64 syscall ABI: rax=n, rdi/rsi/rdx/r10/r8/r9 = args.
/// Note: the `syscall` instruction uses r10 instead of rcx for the 2nd arg
/// (because `syscall` saves rcx as the return address), so we manually set r10.
/// We pass the current RSP in r9 so the kernel can restore it on SYSRETQ
/// (SYSRETQ does not restore RSP itself, so the kernel must load it).
#[inline(always)]
pub fn syscall(n: u64, a0: u64, a1: u64, a2: u64) -> u64 {
    let ret: u64;
    let user_rsp: u64;
    unsafe {
        asm!("lea {}, [rsp]", out(reg) user_rsp, options(nomem, nostack));
        asm!(
            "syscall",
            inlateout("rax") n => ret,
            in("rdi") a0,
            in("rsi") a1,
            in("rdx") a2,
            in("r10") 0u64,
            in("r8") 0u64,
            in("r9") user_rsp,
            out("rcx") _,
            out("r11") _,
        );
    }
    ret
}

/// Four-argument form. `syscall` above always passes 0 for `a3`; this exists
/// so a new caller (currently only [`ipc_recv_deadline`]) can use the fourth
/// argument slot the syscall ABI already carries (`r10`) without changing
/// what any existing 3-argument caller sends.
pub fn syscall4(n: u64, a0: u64, a1: u64, a2: u64, a3: u64) -> u64 {
    let ret: u64;
    let user_rsp: u64;
    unsafe {
        asm!("lea {}, [rsp]", out(reg) user_rsp, options(nomem, nostack));
        asm!(
            "syscall",
            inlateout("rax") n => ret,
            in("rdi") a0,
            in("rsi") a1,
            in("rdx") a2,
            in("r10") a3,
            in("r8") 0u64,
            in("r9") user_rsp,
            out("rcx") _,
            out("r11") _,
        );
    }
    ret
}

/// Write `data` to `fd` (1 = serial stdout, 2 = serial stderr). Returns the
/// number of bytes accepted, or !0 when the capability gate refuses the op.
pub fn write(fd: u64, data: &[u8]) -> i64 {
    syscall(SYS_WRITE, fd, data.as_ptr() as u64, data.len() as u64) as i64
}

/// Print a UTF-8 string to the serial console.
pub fn out(s: &str) {
    let _ = write(STDOUT_FD, s.as_bytes());
}

/// Print an integer as lowercase hex ("0x…") with no allocation.
pub fn out_hex(v: u64) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut buf = [0u8; 18];
    buf[0] = b'0';
    buf[1] = b'x';
    let mut i = 2;
    if v == 0 {
        buf[i] = b'0';
        i += 1;
    } else {
        let mut digits = [0u8; 16];
        let mut dcount = 0usize;
        let mut n = v;
        while n > 0 {
            digits[dcount] = HEX[(n & 0xF) as usize];
            n >>= 4;
            dcount += 1;
        }
        while dcount > 0 {
            dcount -= 1;
            buf[i] = digits[dcount];
            i += 1;
        }
    }
    let _ = write(STDOUT_FD, &buf[..i]);
}

/// Print an integer in decimal with no allocation.
pub fn out_dec(v: u64) {
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    let mut n = v;
    if n == 0 {
        i -= 1;
        buf[i] = b'0';
    } else {
        while n > 0 {
            i -= 1;
            buf[i] = b'0' + (n % 10) as u8;
            n /= 10;
        }
    }
    let _ = write(STDOUT_FD, &buf[i..]);
}

/// Read up to `len` bytes from `fd` (0 = serial stdin). Returns bytes read.
pub fn read(fd: u64, buf: &mut [u8]) -> i64 {
    syscall(SYS_READ, fd, buf.as_mut_ptr() as u64, buf.len() as u64) as i64
}

/// Create an IPC port and return its owning handle, or `None` on error.
///
/// Handles are process-local. A launcher that needs to announce the port's
/// kernel object id to another process must obtain that id separately; the
/// receiving process resolves it with [`ipc_lookup`] only after a real grant.
pub fn ipc_create_port() -> Option<u64> {
    let handle = syscall(SYS_IPC_CREATE, 0, 0, 0);
    if handle == u64::MAX {
        None
    } else {
        Some(handle)
    }
}

/// Resolve a kernel-announced port id to this process's own handle for it.
///
/// Returns `None` when this process holds no grant over that port, which is the
/// ordinary answer for a port belonging to somebody else — and the reason a
/// program can be *named* a port id without thereby being given the port.
pub fn ipc_lookup(port: u64) -> Option<u64> {
    let h = syscall(SYS_IPC_LOOKUP, port, 0, 0);
    if h == u64::MAX {
        None
    } else {
        Some(h)
    }
}

/// Publish one of my port handles into `target`'s table, reduced to `rights`.
///
/// `rights` is a bitmask: bit 0 = receive, bit 1 = send, bit 3 = grant onward.
/// Reduction is enforced by the kernel — you cannot hand over a right you do
/// not yourself hold.
pub fn ipc_grant(handle: u64, target: u64, rights: u64) -> Option<u64> {
    let h = syscall(SYS_IPC_GRANT, handle, target, rights);
    if h == u64::MAX {
        None
    } else {
        Some(h)
    }
}

/// Rights bitmask meaning "may receive from this port".
pub const IPC_RIGHT_RECV: u64 = 1 << 0;
/// Rights bitmask meaning "may send to this port".
pub const IPC_RIGHT_SEND: u64 = 1 << 1;
/// Rights bitmask meaning "may pass this port on to another process".
pub const IPC_RIGHT_GRANT: u64 = 1 << 3;

/// Send a message to a port. Returns message id or u64::MAX on error.
pub fn ipc_send(port: u64, data: &[u8]) -> Option<u64> {
    let id = syscall(SYS_IPC_SEND, port, data.as_ptr() as u64, data.len() as u64);
    if id == u64::MAX {
        None
    } else {
        Some(id)
    }
}

/// Receive a message from a port. Returns bytes read (0 = empty queue).
pub fn ipc_recv(port: u64, buf: &mut [u8]) -> Option<usize> {
    let n = syscall(
        SYS_IPC_RECV,
        port,
        buf.as_mut_ptr() as u64,
        buf.len() as u64,
    );
    if n == u64::MAX {
        None
    } else {
        Some(n as usize)
    }
}

/// Outcome of [`ipc_recv_deadline`]. A dedicated enum, not an overloaded
/// `Option<usize>`, specifically so a caller can never mistake "the wait
/// timed out" for "a zero-length message arrived" or "the syscall was
/// rejected" -- three outcomes this syscall can now produce, three distinct
/// variants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecvOutcome {
    /// A message arrived; `usize` is its length, already copied into the
    /// caller's buffer.
    Message(usize),
    /// The deadline passed, or the wait was canceled, before any message
    /// arrived.
    TimedOut,
    /// The syscall itself was rejected (bad port, bad buffer, no
    /// capability) -- this is a rejection, not a completed wait.
    Failed,
}

/// [`ipc_recv`] with a bound on how long to wait.
///
/// `deadline_ticks` is relative to now, matching `sleep_ticks`'s own
/// convention; 0 means no deadline (identical to `ipc_recv`, blocks until a
/// message, a close, or an external cancellation). Uses [`syscall4`] to reach
/// the fourth argument slot `ipc_recv`'s 3-argument [`syscall`] never sets, so
/// this is additive: it does not change what `ipc_recv` sends or how it is
/// interpreted for any existing caller.
///
/// A raw return value equal to [`IPC_RECV_TIMED_OUT`] is handled before it
/// could ever be mistaken for a length: naively passing that value through as
/// a slice length (`usize::MAX - 1`) would panic the caller on the very next
/// `buf[..n]`, which is exactly the failure mode a first draft of this
/// function needs to be checked for, not merely assumed safe.
pub fn ipc_recv_deadline(port: u64, buf: &mut [u8], deadline_ticks: u64) -> RecvOutcome {
    let n = syscall4(
        SYS_IPC_RECV,
        port,
        buf.as_mut_ptr() as u64,
        buf.len() as u64,
        deadline_ticks,
    );
    if n == IPC_RECV_TIMED_OUT {
        RecvOutcome::TimedOut
    } else if n == u64::MAX {
        RecvOutcome::Failed
    } else {
        RecvOutcome::Message(n as usize)
    }
}

/// This thread's scheduling counters, packed 16 bits per field.
///
/// `preemptions` is the one a preemption probe waits on: it counts the times
/// the kernel took the CPU from this thread, so a probe can spin until it has
/// really been interrupted instead of hoping a slice expired.
#[inline(always)]
pub fn sched_info() -> u64 {
    syscall(SYS_SCHED_INFO, 0, 0, 0)
}

/// Pid of the sender of the message this process most recently received,
/// recorded by the kernel. `None` if none / last wake was not a message.
pub fn ipc_last_sender() -> Option<u64> {
    match syscall(SYS_IPC_LAST_SENDER, 0, 0, 0) {
        u64::MAX => None,
        pid => Some(pid),
    }
}

/// Whether a generation-packed process identity is still live.
pub fn pid_live(packed: u64) -> Option<bool> {
    match syscall(SYS_PID_LIVE, packed, 0, 0) {
        u64::MAX => None,
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

/// Monotonic milliseconds since boot (0 before the kernel calibrates its TSC).
pub fn clock_ms() -> u64 {
    syscall(SYS_CLOCK_MS, 0, 0, 0)
}

/// Apply a group cap. Zero selector means self. A nonzero selector is a
/// packed generation handle in this process. Durations use scheduler ticks.
pub fn set_budget(period: u64, quota: u64, cpus: u64, selector: u64) -> bool {
    syscall4(SYS_SET_BUDGET, period, quota, cpus, selector) == 0
}

/// Monotonic nanoseconds since boot (0 before the kernel calibrates its TSC).
pub fn clock_ns() -> u64 {
    syscall(SYS_CLOCK_NS, 0, 0, 0)
}

/// Read the time-stamp counter.
///
/// RDTSC is unprivileged and has no memory side effects. §5 of
/// `ROBOTICS_BUS_SPEC.md` wants bus time to come from `rdtsc` plus a mapped
/// frequency page; until that page exists, pair this with [`tsc_hz`].
#[inline(always)]
pub fn rdtsc() -> u64 {
    let lo: u32;
    let hi: u32;
    unsafe {
        asm!("rdtsc", out("eax") lo, out("edx") hi, options(nomem, nostack));
    }
    ((hi as u64) << 32) | lo as u64
}

/// TSC ticks per second, measured against [`clock_ms`] over `window_ms`
/// milliseconds by busy-spinning.
///
/// Returns 0 when the kernel has not calibrated its own TSC yet (`clock_ms`
/// reads 0), so a caller can say so rather than divide by zero. The window is
/// quantised by the 1 ms clock, so 250 ms is accurate to about 0.4%.
pub fn tsc_hz(window_ms: u64) -> u64 {
    let start_ms = clock_ms();
    if start_ms == 0 || window_ms == 0 {
        return 0;
    }
    let t0 = rdtsc();
    let mut now = start_ms;
    while now.saturating_sub(start_ms) < window_ms {
        core::hint::spin_loop();
        now = clock_ms();
    }
    let t1 = rdtsc();
    (t1.wrapping_sub(t0)) / now.saturating_sub(start_ms) * 1_000
}

/// Times the kernel has taken the CPU from this thread.
#[inline(always)]
pub fn preemptions() -> u64 {
    (sched_info() >> SCHED_INFO_PREEMPT_SHIFT) & SCHED_INFO_FIELD_MASK
}

/// Close a handle. Returns true on success.
pub fn handle_close(handle: u64) -> bool {
    syscall(SYS_HANDLE_CLOSE, handle, 0, 0) == 0
}

/// Create a zeroed shared-memory region of `pages` 4 KiB pages (`flags` must be 0).
pub fn shm_create(pages: u64, flags: u64) -> Option<u64> {
    let h = syscall(SYS_SHM_CREATE, pages, flags, 0);
    if h == u64::MAX {
        None
    } else {
        Some(h)
    }
}

/// Map a shared-memory `handle` into the caller's address space (`prot` = 1 RO, 3 RW).
pub fn shm_map(handle: u64, vaddr_hint: u64, prot: u64) -> Option<u64> {
    let va = syscall(SYS_SHM_MAP, handle, vaddr_hint, prot);
    if va == u64::MAX {
        None
    } else {
        Some(va)
    }
}

/// Unmap the shared-memory region named by `handle` from the caller's address space.
pub fn shm_unmap(handle: u64) -> bool {
    syscall(SYS_SHM_UNMAP, handle, 0, 0) == 0
}

/// Return the kernel-authoritative byte size of a shared-memory handle.
pub fn shm_info(handle: u64) -> Option<u64> {
    let bytes = syscall(SYS_SHM_INFO, handle, 0, 0);
    if bytes == u64::MAX {
        None
    } else {
        Some(bytes)
    }
}

/// Wait on the 32-bit word at `addr` while it equals `expected`, up to `deadline_ms`
/// (`0` = no deadline). Returns `WAIT_*`.
pub fn wait_word(addr: u64, expected: u32, deadline_ms: u64) -> u64 {
    syscall(SYS_WAIT, addr, expected as u64, deadline_ms)
}

/// Wake up to `count` waiters parked on the writable 32-bit word at `addr`.
/// Returns woken count or `u64::MAX` (`WAIT_ERR`) on error.
pub fn wake_word(addr: u64, count: u64) -> u64 {
    syscall(SYS_WAKE, addr, count, 0)
}

/// Open `path` (a UTF-8 byte slice, e.g. `b"/data/README.TXT"`) for reading.
/// Returns a `Handle`, or `None` if the path is invalid/too long/not found,
/// the caller lacks `CAP_FILE`, or the system-wide open-file quota is full.
pub fn file_open(path: &[u8]) -> Option<u64> {
    let h = syscall(SYS_FILE_OPEN, path.as_ptr() as u64, path.len() as u64, 0);
    if h == u64::MAX {
        None
    } else {
        Some(h)
    }
}

/// Read up to `buf.len()` bytes (capped at 64 KiB per call by the kernel) from
/// `handle` into `buf`. Returns `Some(0)` at EOF, `Some(n)` for a successful
/// (possibly short) read, or `None` on error (bad/forged/stale/wrong-kind
/// handle, or a bad `buf` pointer).
pub fn file_read(handle: u64, buf: &mut [u8]) -> Option<usize> {
    let n = syscall(
        SYS_FILE_READ,
        handle,
        buf.as_mut_ptr() as u64,
        buf.len() as u64,
    );
    if n == u64::MAX {
        None
    } else {
        Some(n as usize)
    }
}

/// Return the byte length of the file named by a read-capable `handle`.
pub fn file_stat(handle: u64) -> Option<u64> {
    let n = syscall(SYS_FILE_STAT, handle, 0, 0);
    if n == u64::MAX {
        None
    } else {
        Some(n)
    }
}

/// Move a read-capable file handle's cursor and return its new absolute byte
/// offset. Invalid anchors/displacements return `None` and leave it unchanged.
pub fn file_seek(handle: u64, pos: SeekFrom) -> Option<u64> {
    let (offset, whence) = match pos {
        SeekFrom::Start(offset) => (offset, 0),
        SeekFrom::Current(delta) => (delta as u64, 1),
        SeekFrom::End(delta) => (delta as u64, 2),
    };
    let n = syscall(SYS_FILE_SEEK, handle, offset, whence);
    if n == u64::MAX {
        None
    } else {
        Some(n)
    }
}

/// Create (or open-and-append) `path` for writing. Returns a `Handle`
/// usable only with `file_write` (not `file_read` -- reopen with
/// `file_open` to read it back), or `None` on error (invalid path, no
/// writable mount, or the open-file quota is full).
pub fn file_create(path: &[u8]) -> Option<u64> {
    let h = syscall(SYS_FILE_CREATE, path.as_ptr() as u64, path.len() as u64, 0);
    if h == u64::MAX {
        None
    } else {
        Some(h)
    }
}

/// Write up to `buf.len()` bytes (capped at 4096 per call by the kernel)
/// from `buf` to `handle`, at its current cursor. Returns `Some(n)` for a
/// successful (possibly short) write, or `None` on error (bad/forged/
/// stale/wrong-kind/wrong-rights handle, a bad `buf` pointer, or a real
/// device/medium fault such as disk-full).
pub fn file_write(handle: u64, buf: &[u8]) -> Option<usize> {
    let n = syscall(
        SYS_FILE_WRITE,
        handle,
        buf.as_ptr() as u64,
        buf.len() as u64,
    );
    if n == u64::MAX {
        None
    } else {
        Some(n as usize)
    }
}

/// Yield the CPU: give up the rest of this thread's turn and go to the back of
/// the runqueue. Returns once the scheduler has run every other runnable
/// thread and come back around.
///
/// Returns 0. Any other value means the scheduler did not come back through
/// the normal yield path, which is a bug the caller can assert on.
pub fn yield_() -> u64 {
    syscall(SYS_YIELD, 0, 0, 0)
}

/// Sleep for approximately `ticks` timer ticks (one tick is 200 µs).
///
/// The thread leaves the runqueue for the whole sleep and is billed no CPU
/// time while it is away; the scheduler wakes it once the deadline passes.
pub fn sleep_ticks(ticks: u64) {
    let _ = syscall(SYS_SLEEP, ticks, 0, 0);
}

pub fn getpid() -> u64 {
    syscall(SYS_GETPID, 0, 0, 0)
}

/// Active SIMD/XSAVE capabilities safely usable from Ring 3.
pub fn cpu_features() -> u64 {
    syscall(SYS_CPU_FEATURES, 0, 0, 0)
}

/// Terminate the process with `code`.
pub fn exit(code: i64) -> ! {
    syscall(SYS_EXIT, code as u64, 0, 0);
    // The kernel should have stopped us; spin as a dead man's switch.
    loop {
        core::hint::spin_loop();
    }
}

/// Call the never-approved capability (always denied by the kernel gate).
/// Returns the kernel's denial answer to the caller so tests can assert.
pub fn test_security_denial() -> i64 {
    syscall(SYS_TESTSEC, 0xdead, 0, 0) as i64
}

/// Process entry: the kernel calls `_start(argc, argv)` after relocation and
/// memory setup; we forward to each binary's `prog_main` and translate its
/// result into a syscall exit.
#[no_mangle]
pub extern "C" fn _start(argc: isize, argv: *const *const u8) -> isize {
    let rc = unsafe { externs::prog_main(argc, argv) };
    exit(rc as i64)
}

mod externs {
    extern "C" {
        pub fn prog_main(_argc: isize, _argv: *const *const u8) -> isize;
    }
}

/// Unreachable unless a bug reached the loader's entry trampoline.
#[doc(hidden)]
#[no_mangle]
pub extern "C" fn __aios_abort() -> ! {
    exit(1)
}

/// Panic handler: tell the world, then die.
#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    out("USER PANIC\n");
    let _ = info;
    exit(1)
}
