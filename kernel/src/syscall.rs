//! Syscall ABI v1 dispatch + capability gates (Phase 2).
//!
//! ABI v1 is the "direct-call" model: the kernel exports one entry,
//! `aios_syscall`, which the ELF loader binds into every user image at load
//! time (see docs/decisions/ADR-0005.md). There is no hardware privilege ring
//! yet (interrupts and paging arrive in Phase 3); the security boundary for
//! this milestone is the *capability gate* below plus per-process
//! bookkeeping in `crate::proc`. Operations are denied with `!0` (as `-1`)
//! and every denial is recorded in the audit ring surfaced by the `audit`
//! shell verb.

use crate::arch;
use crate::lock_src::KernelLock;
use crate::proc;
use crate::sync_diag::DiagSpinLock;

/// Syscall numbers (ABI v1). Must match `userlib`.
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
/// Read this thread's scheduling counters.
///
/// Returns a packed `preemptions | switches << 16 | ticks << 32 |
/// sched_count << 48`, so a Ring-3 probe can tell *from userspace* whether it
/// has actually been preempted instead of guessing from elapsed time. That is
/// the difference between "the probe ran for a while and hopes a slice
/// expired" and a test that says how many times the kernel took the CPU.
///
/// Read-only and side-effect free: it cannot block, so it is safe to call
/// from the middle of a register-sentinel window.
pub const SYS_SCHED_INFO: u64 = 11;
/// Open a file for reading against the persistent read-only mount. `a0` is a
/// user pointer to the path bytes, `a1` its length (capped, see the handler).
/// Returns a capability-checked `Handle` of `ObjectKind::File`, or
/// `u64::MAX`. See `docs/USERFILE_READONLY_DESIGN.md`.
pub const SYS_FILE_OPEN: u64 = 12;
/// Read up to `a2` bytes (capped, see the handler) from the file named by
/// the `Handle` in `a0` into the user buffer at `a1`. `0` is EOF, `u64::MAX`
/// is an error. Closed via the existing `SYS_HANDLE_CLOSE`, not a new call.
pub const SYS_FILE_READ: u64 = 13;
/// Create (or open-and-append, per `OpenFlags::CREATE` -- never silently
/// truncates) a file for writing against the persistent mount. `a0`/`a1`
/// are the path pointer/length, same convention as `SYS_FILE_OPEN`.
/// Returns a `Handle` of `ObjectKind::File` with `Rights::WRITE` only
/// (not readable through this same handle -- reopen with `SYS_FILE_OPEN`
/// to read it back). Refused if the underlying mount is read-only. See
/// `docs/PERSISTENT_WRITE_DESIGN.md`.
pub const SYS_FILE_CREATE: u64 = 14;
/// Write up to `a2` bytes (capped, see the handler) from the user buffer
/// at `a1` to the file named by the `Handle` in `a0`, at its current
/// cursor. Requires a `Rights::WRITE` handle (from `SYS_FILE_CREATE`, not
/// `SYS_FILE_OPEN`). No separate flush syscall -- `SYS_HANDLE_CLOSE`
/// flushes (see `docs/PERSISTENT_WRITE_DESIGN.md`).
pub const SYS_FILE_WRITE: u64 = 15;
/// Identity of the sender of the message this process most recently received
/// via `SYS_IPC_RECV`, as recorded by the kernel: pid in the low 16 bits and
/// the sender's process generation in the high 32, so a recycled pid never
/// aliases an earlier holder; `u64::MAX` if it has received
/// none (or its last wake was a close/timeout). Requires `CAP_IPC`. This is
/// how a service authenticates a request without trusting the payload.
pub const SYS_IPC_LAST_SENDER: u64 = 16;
/// Monotonic milliseconds since boot from the calibrated TSC (0 before
/// calibration). Read-only, no capability needed. Native services use it to
/// enforce absolute deadlines; it is the clock the decision contract names.
pub const SYS_CLOCK_MS: u64 = 17;
/// `SYS_IPC_RECV` resume value when the wait ended by deadline or
/// cancellation rather than a delivered message. Distinct from a real length
/// (`0..=MAX_MSG_SIZE`) and from the generic failure code `u64::MAX`, so a
/// caller can tell "nothing arrived in time" apart from "the call itself was
/// rejected" apart from "a zero-length close-wake happened".
pub const SYS_IPC_RECV_TIMED_OUT: u64 = u64::MAX - 1;

/// Shift of each field inside a [`SYS_SCHED_INFO`] return value.
pub const SCHED_INFO_PREEMPT_SHIFT: u32 = 0;
pub const SCHED_INFO_SWITCH_SHIFT: u32 = 16;
pub const SCHED_INFO_TICK_SHIFT: u32 = 32;
pub const SCHED_INFO_SCHED_SHIFT: u32 = 48;
pub const SCHED_INFO_FIELD_MASK: u64 = 0xFFFF;

/// Publish one of the caller's port handles into another process's handle
/// table, reduced to a rights mask.
///
/// Args: `a0` = handle, `a1` = target pid, `a2` = rights bits. Returns the new
/// handle **in the target's table**, or `u64::MAX`.
///
/// Numbered 18..20 here rather than the 12..14 this lane carried on its own
/// branch: the integration tree had already assigned 12..17 to the file and
/// clock syscalls, so "every existing syscall number keeps its meaning" is true
/// of that branch alone and not of this merge. What `CREATE` returns and what
/// `SEND`/`RECV` accept is an opaque **handle** rather than a raw port id — that
/// is the one semantic change, and it is the fix: a raw id is globally
/// meaningful, a handle is not.
pub const SYS_IPC_GRANT: u64 = 18;

/// Resolve a kernel-side port id to the calling process's own handle for it.
///
/// Arg: `a0` = port id. Returns the caller's handle, or `u64::MAX` if it holds
/// no grant over that port.
///
/// This exists so a program can be *named* a port id without thereby being
/// *given* the port. Kernel-created ports are announced by id (the argv shapes
/// of the shipped test programs are unchanged by this patch); what the program
/// may actually do with that id is a separate question this syscall answers,
/// and the answer is "whatever was explicitly granted".
pub const SYS_IPC_LOOKUP: u64 = 19;

/// **Test-only.** Hold or release an IPC operation reference across a syscall
/// boundary, so a lifetime test can observe a port that is mid-operation while
/// another CPU tries to reclaim it.
///
/// Not part of the user-facing contract and not reachable from any shipped
/// program. It exists because the cross-CPU reclamation properties can otherwise
/// only be tested on the host, against a model of the scheduler, and never in
/// the guest where the participants and the lock are real. The reference it
/// takes is a genuine one, through the genuine resolver.
///
/// `a0` is the caller's handle, `a1` the mode:
///
/// * `0` — enter: resolve the handle and hold an operation reference until the
///   thread releases it or dies.
/// * `1` — exit: release the reference this thread holds.
/// * `2` — status: 1 once the kernel has asked the holder to release, else 0.
pub const SYS_IPC_GATE: u64 = 20;
/// Final bus syscall numbers (see `docs/GEMINI_BUS_LEDGER.md` §3).
/// 21..=29 stay unused: 21..=25 were the provisional assignments, and 26..=29
/// are reserved for other unmerged work that the survey found no committed
/// number for. Nothing on any local or remote branch uses 30..=36.
/// Create a shared memory region (`pages`, `flags = 0`) -> handle.
pub const SYS_SHM_CREATE: u64 = 30;
/// Map a shared memory handle (`handle`, `vaddr_hint`, `prot`) -> vaddr.
pub const SYS_SHM_MAP: u64 = 31;
/// Unmap a shared memory handle (`handle`) -> 0.
pub const SYS_SHM_UNMAP: u64 = 32;
/// Wait on a 32-bit word (`addr`, `expected`, `deadline_ms`) -> reason.
pub const SYS_WAIT: u64 = 33;
/// Wake up to `count` waiters on a writable 32-bit word (`addr`, `count`) -> woken.
pub const SYS_WAKE: u64 = 34;
/// Return a Memory handle's kernel-authoritative region size in bytes.
pub const SYS_SHM_INFO: u64 = 35;
/// Test whether a generation-packed process identity is still live.
pub const SYS_PID_LIVE: u64 = 36;

/// **Test-only, disarmed by default.** Fault at the exact armed user VA while
/// holding `heap.alloc`, proving non-returning `#PF` recovery releases the
/// abandoned allocator guard before scheduler cleanup can allocate.
pub const SYS_TEST_HEAP_PF: u64 = 37;

/// Monotonic nanoseconds since boot from the calibrated TSC (0 before
/// calibration), guarded by a global monotonic floor so small cross-CPU TSC
/// skew can never produce negative time deltas. Read-only, no capability
/// needed.
pub const SYS_CLOCK_NS: u64 = 38;

/// Read-only CPU SIMD/XSAVE capabilities active and preserved across kernel
/// preemptions/syscalls (`fpu_model::CPU_FEAT_*`). No capability needed.
pub const SYS_CPU_FEATURES: u64 = 39;
/// Return the byte length of the file named by a read-capable `Handle` in
/// `a0`, or `u64::MAX` on error. Requires `CAP_FILE`.
pub const SYS_FILE_STAT: u64 = 40;
/// Move a read-capable file handle's cursor. `a0` = handle, `a1` = offset
/// (unsigned for `Start`, two's-complement signed for `Current`/`End`), `a2` =
/// whence (`0` start, `1` current, `2` end). Returns the new absolute offset or
/// `u64::MAX`. Requires `CAP_FILE`.
pub const SYS_FILE_SEEK: u64 = 41;
/// Restrict an ordinary process to an aggregate allowance in scheduler ticks.
pub const SYS_SET_BUDGET: u64 = 42;

/// Capability bits (mirrors `userlib`; v1 semantics in SECURITY_MODEL.md).
pub const CAP_CONSOLE_WRITE: u64 = 1 << 0;
pub const CAP_CONSOLE_READ: u64 = 1 << 1;
pub const CAP_IPC: u64 = 1 << 2;
pub const CAP_FILE: u64 = 1 << 3;

/// Register frame pushed by the SYSCALL entry assembly (syscall_entry).
///
/// `syscall_entry` pushes in the order r15, r14, r13, r12, rbp, rbx, r9, r8,
/// r10, rdx, rsi, rdi, r11, rcx, rax. The stack grows downwards, so the last
/// push lands at the lowest address: `rax` at offset 0 and `r15` at offset
/// 112. The assertions below pin that contract — if the struct or the push
/// order changes without the other, the build fails instead of the kernel
/// silently reading the wrong slot.
#[repr(C)]
pub struct SyscallFrame {
    pub rax: u64, // syscall number
    pub rcx: u64, // saved RIP
    pub r11: u64, // saved RFLAGS
    pub rdi: u64, // a0
    pub rsi: u64, // a1
    pub rdx: u64, // a2
    pub r10: u64, // a3
    pub r8: u64,  // a4
    pub r9: u64,  // a5
    pub rbx: u64,
    pub rbp: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
}

const _: () = {
    assert!(core::mem::size_of::<SyscallFrame>() == 15 * 8);
    assert!(core::mem::align_of::<SyscallFrame>() == 8);
    // Offsets the entry assembly depends on (see `syscall_entry`).
    assert!(core::mem::offset_of!(SyscallFrame, rax) == 0);
    assert!(core::mem::offset_of!(SyscallFrame, rcx) == 8);
    assert!(core::mem::offset_of!(SyscallFrame, r11) == 16);
    assert!(core::mem::offset_of!(SyscallFrame, rdi) == 24);
    assert!(core::mem::offset_of!(SyscallFrame, rsi) == 32);
    assert!(core::mem::offset_of!(SyscallFrame, rdx) == 40);
    assert!(core::mem::offset_of!(SyscallFrame, r10) == 48);
    assert!(core::mem::offset_of!(SyscallFrame, r8) == 56);
    assert!(core::mem::offset_of!(SyscallFrame, r9) == 64);
    assert!(core::mem::offset_of!(SyscallFrame, rbx) == 72);
    assert!(core::mem::offset_of!(SyscallFrame, rbp) == 80);
    assert!(core::mem::offset_of!(SyscallFrame, r12) == 88);
    assert!(core::mem::offset_of!(SyscallFrame, r13) == 96);
    assert!(core::mem::offset_of!(SyscallFrame, r14) == 104);
    assert!(core::mem::offset_of!(SyscallFrame, r15) == 112);
};

/// Dispatch a syscall from the SYSCALL entry assembly.
/// The frame contains: rax=n, rdi=a0, rsi=a1, rdx=a2, r10=a3, r8=a4, r9=a5.
///
/// This is a wrapper, and the wrapper exists for one reason: the timer may
/// have decided, while this syscall was running, that the caller's slice is
/// over. It cannot act on that inside the window — the resume state there is
/// this frame, on the syscall stack, not the IRQ frame on IST1 — so it
/// records the request and this is where it is settled, at the one point
/// where both the return value and the frame to save are in hand.
///
/// See `docs/interrupt-context-contract.md` §7.
#[no_mangle]
pub extern "C" fn aios_syscall_dispatch(frame: &SyscallFrame) -> u64 {
    let ret = dispatch_syscall(frame);

    // Consumed before it is tested: a deferral is discharged by being seen,
    // whether or not it ends in a switch. The thread may have slept, blocked
    // or exited inside the syscall that just returned, and then the debt is
    // stale rather than merely delayed.
    if crate::percpu::current().take_deferred_preemption() && proc::deferred_preemption_owed() {
        // Never returns: the caller resumes later, with `ret` in RAX, exactly
        // as it would have if the timer had not fired.
        proc::preempt_at_syscall_exit(frame, ret);
    }
    ret
}

/// Pack this thread's scheduling counters for [`SYS_SCHED_INFO`].
///
/// Saturating at 16 bits per field: the value is a diagnostic, and a wrapped
/// counter would read as "never preempted", which is the one answer that would
/// make a probe report success without having been preempted at all.
fn sched_info_value() -> u64 {
    let tid = proc::current_tid();
    match proc::thread_stats(tid) {
        Some(s) => {
            let f = |v: u64| v.min(SCHED_INFO_FIELD_MASK);
            (f(s.preemptions) << SCHED_INFO_PREEMPT_SHIFT)
                | (f(s.switches) << SCHED_INFO_SWITCH_SHIFT)
                | (f(s.ticks) << SCHED_INFO_TICK_SHIFT)
                | (f(s.sched_count) << SCHED_INFO_SCHED_SHIFT)
        }
        // The idle thread has no user-visible caller, and a caller that does
        // not exist cannot be told anything true.
        None => 0,
    }
}

/// The dispatcher proper: one arm per syscall.
/// The syscall gate. Public so the host-side source guards can pin the shape of
/// the authorization check by name — see
/// `the_ipc_syscall_gate_resolves_a_handle_before_touching_a_port`.
pub fn dispatch_syscall(frame: &SyscallFrame) -> u64 {
    let op = frame.rax;
    let a0 = frame.rdi;
    let a1 = frame.rsi;
    let a2 = frame.rdx;
    let a3 = frame.r10;
    let _a4 = frame.r8;
    let _a5 = frame.r9;

    match op {
        SYS_EXIT => {
            let code = a0 as i64;
            // exit_current abandons the syscall epilogue, so restore GS before
            // returning to kernel context.
            crate::arch::leave_syscall_window();
            proc::exit_current(code);
        }
        SYS_WRITE => {
            if !proc::current_has_cap(CAP_CONSOLE_WRITE) {
                deny(op, "console.write");
                return u64::MAX;
            }
            console_write(a0, a1, a2 as usize)
        }
        SYS_READ => {
            if !proc::current_has_cap(CAP_CONSOLE_READ) {
                deny(op, "console.read");
                return u64::MAX;
            }
            console_read(a0, a1, a2 as usize)
        }
        // Voluntary scheduling point: round-robin to the next runnable
        // thread. Never returns when there is something to switch to — the
        // thread resumes later with RAX = 0.
        SYS_YIELD => {
            proc::sched_yield(frame);
        }
        SYS_GETPID => proc::current_pid() as u64,
        SYS_SCHED_INFO => sched_info_value(),
        SYS_FILE_OPEN => {
            if !proc::current_has_cap(CAP_FILE) {
                deny(op, "file.open");
                return u64::MAX;
            }
            // The quota is a *reservation*, not a question: `file_quota_allows`
            // used to answer `true` unconditionally, so the per-process ceiling
            // was never enforced and one `BestEffort` loop could take every one
            // of the global `fileio::MAX_OPEN_FILES` slots. Reserving before
            // `fileio` is what makes the check and the count one step, and every
            // failure below rolls the reservation back.
            let pid = proc::current_pid();
            if let Err(why) = proc::try_reserve_open_file(pid) {
                crate::kprintln!("[pid {pid}] file: refused open at the process quota ({why})");
                deny(op, "file.open (process quota)");
                return u64::MAX;
            }
            let (path_ptr, path_len) = (a0, a1 as usize);
            // Matches the existing SYS_WRITE/SYS_READ scratch-buffer
            // convention: a fixed kernel buffer, bound-checked before any
            // copy, so an oversized length is rejected rather than
            // truncated or overflowed.
            const MAX_PATH: usize = 255;
            let acquired = (|| {
                if path_len == 0 || path_len > MAX_PATH {
                    return None;
                }
                let mut kbuf = [0u8; MAX_PATH];
                if crate::mm::usercopy::copy_from_user(&mut kbuf[..path_len], path_ptr, path_len)
                    .is_err()
                {
                    crate::kprintln!("syscall: EFAULT on file_open path=0x{:x}", path_ptr);
                    return None;
                }
                match crate::fileio::open_for_read(&kbuf[..path_len]) {
                    Ok(slot) => {
                        match proc::allocate_handle(
                            crate::ipc::ObjectKind::File,
                            slot,
                            crate::ipc::Rights::READ,
                        ) {
                            Some(handle) => Some(handle),
                            None => {
                                // Nothing names the open file: close it rather
                                // than leaking the slot, mirroring SYS_IPC_CREATE's
                                // own handle-table-full fallback.
                                crate::fileio::close(slot);
                                None
                            }
                        }
                    }
                    Err(_) => None,
                }
            })();
            match acquired {
                Some(handle) => handle,
                None => {
                    proc::release_open_file(pid);
                    u64::MAX
                }
            }
        }
        SYS_FILE_READ => {
            if !proc::current_has_cap(CAP_FILE) {
                deny(op, "file.read");
                return u64::MAX;
            }
            let slot = match proc::resolve_handle(
                a0,
                crate::ipc::ObjectKind::File,
                crate::ipc::Rights::READ,
            ) {
                Ok(slot) => slot,
                Err(_) => return u64::MAX,
            };
            let (buf_ptr, len) = (a1, a2 as usize);
            let capped = crate::file_stream::capped_read_len(len);
            if capped == 0 {
                return 0;
            }
            // Authorize the whole destination before advancing the file cursor.
            // The actual copies still probe each page, but an invalid range can
            // no longer consume file data before returning EFAULT.
            if crate::mm::usercopy::validate_user_range(
                buf_ptr,
                capped,
                crate::mm::usercopy::UserAccess::Write,
            )
            .is_err()
            {
                crate::kprintln!("syscall: EFAULT on file_read buf=0x{:x}", buf_ptr);
                return u64::MAX;
            }

            // Service the 64 KiB syscall bound through a 4 KiB bounce buffer.
            // This keeps large arrays off the syscall stack while still avoiding
            // one Ring-3 transition per 4 KiB for large model files.
            let mut kbuf = [0u8; crate::file_stream::FILE_READ_BOUNCE];
            let mut total = 0usize;
            while total < capped {
                let want = crate::file_stream::bounce_len(capped - total);
                match crate::fileio::read(slot, &mut kbuf[..want]) {
                    Ok(0) => break,
                    Ok(n) if n > 0 && n <= want => {
                        let dst = buf_ptr + total as u64;
                        if crate::mm::usercopy::copy_to_user(dst, &kbuf[..n]).is_err() {
                            crate::kprintln!("syscall: EFAULT on file_read buf=0x{:x}", dst);
                            return u64::MAX;
                        }
                        total += n;
                        if n < want {
                            break;
                        }
                    }
                    Ok(_) => return u64::MAX,
                    Err(_) => return u64::MAX,
                }
            }
            total as u64
        }
        SYS_FILE_STAT => {
            if !proc::current_has_cap(CAP_FILE) {
                deny(op, "file.stat");
                return u64::MAX;
            }
            let slot = match proc::resolve_handle(
                a0,
                crate::ipc::ObjectKind::File,
                crate::ipc::Rights::READ,
            ) {
                Ok(slot) => slot,
                Err(_) => return u64::MAX,
            };
            match crate::fileio::stat(slot) {
                Ok(stat) if stat.file_type == aios_vfs::FileType::File => stat.len,
                _ => u64::MAX,
            }
        }
        SYS_FILE_SEEK => {
            if !proc::current_has_cap(CAP_FILE) {
                deny(op, "file.seek");
                return u64::MAX;
            }
            let slot = match proc::resolve_handle(
                a0,
                crate::ipc::ObjectKind::File,
                crate::ipc::Rights::READ,
            ) {
                Ok(slot) => slot,
                Err(_) => return u64::MAX,
            };
            let Some(anchor) = crate::file_stream::decode_seek(a1, a2) else {
                return u64::MAX;
            };
            let pos = match anchor {
                crate::file_stream::SeekAnchor::Start(offset) => aios_vfs::SeekFrom::Start(offset),
                crate::file_stream::SeekAnchor::Current(delta) => {
                    aios_vfs::SeekFrom::Current(delta)
                }
                crate::file_stream::SeekAnchor::End(delta) => aios_vfs::SeekFrom::End(delta),
            };
            match crate::fileio::seek(slot, pos) {
                Ok(offset) => offset,
                Err(_) => u64::MAX,
            }
        }
        SYS_FILE_CREATE => {
            if !proc::current_has_cap(CAP_FILE) {
                deny(op, "file.create");
                return u64::MAX;
            }
            // Same reservation contract as `SYS_FILE_OPEN`: the count and the
            // ceiling are decided in one locked step, and a create that fails
            // afterwards gives the slot back.
            let pid = proc::current_pid();
            if let Err(why) = proc::try_reserve_open_file(pid) {
                crate::kprintln!("[pid {pid}] file: refused create at the process quota ({why})");
                deny(op, "file.create (process quota)");
                return u64::MAX;
            }
            let (path_ptr, path_len) = (a0, a1 as usize);
            const MAX_PATH: usize = 255;
            let acquired = (|| {
                if path_len == 0 || path_len > MAX_PATH {
                    return None;
                }
                let mut kbuf = [0u8; MAX_PATH];
                if crate::mm::usercopy::copy_from_user(&mut kbuf[..path_len], path_ptr, path_len)
                    .is_err()
                {
                    crate::kprintln!("syscall: EFAULT on file_create path=0x{:x}", path_ptr);
                    return None;
                }
                match crate::fileio::create_for_write(&kbuf[..path_len]) {
                    Ok(slot) => {
                        match proc::allocate_handle(
                            crate::ipc::ObjectKind::File,
                            slot,
                            crate::ipc::Rights::WRITE,
                        ) {
                            Some(handle) => Some(handle),
                            None => {
                                crate::fileio::close(slot);
                                None
                            }
                        }
                    }
                    Err(_) => None,
                }
            })();
            match acquired {
                Some(handle) => handle,
                None => {
                    proc::release_open_file(pid);
                    u64::MAX
                }
            }
        }
        SYS_FILE_WRITE => {
            if !proc::current_has_cap(CAP_FILE) {
                deny(op, "file.write");
                return u64::MAX;
            }
            let slot = match proc::resolve_handle(
                a0,
                crate::ipc::ObjectKind::File,
                crate::ipc::Rights::WRITE,
            ) {
                Ok(slot) => slot,
                Err(_) => return u64::MAX,
            };
            let (buf_ptr, len) = (a1, a2 as usize);
            const MAX_WRITE: usize = 4096;
            let capped = core::cmp::min(len, MAX_WRITE);
            if capped == 0 {
                return 0;
            }
            let mut kbuf = [0u8; MAX_WRITE];
            if crate::mm::usercopy::copy_from_user(&mut kbuf[..capped], buf_ptr, capped).is_err() {
                crate::kprintln!("syscall: EFAULT on file_write buf=0x{:x}", buf_ptr);
                return u64::MAX;
            }
            match crate::fileio::write(slot, &kbuf[..capped]) {
                Ok(n) => n as u64,
                Err(_) => u64::MAX,
            }
        }
        SYS_TESTSEC => {
            deny(op, "sys.testsec");
            u64::MAX
        }
        // Park the caller for `a0` timer ticks. It is removed from the
        // runqueue and billed no CPU time until the deadline passes.
        SYS_SLEEP => {
            proc::sched_sleep(a0, frame);
        }
        SYS_IPC_CREATE => {
            if !proc::current_has_cap(CAP_IPC) {
                deny(op, "ipc.create");
                return u64::MAX;
            }
            let pid = proc::current_pid();
            // A port is a kernel object a process can ask for with no operand
            // and no limit. Each one costs ~736 bytes of the 1 MiB kernel heap
            // and nothing ever reclaims one, so an unbounded create turns a loop
            // into a kernel-wide allocation failure. Refused *before*
            // `port_create`, so a denial neither allocates nor counts.
            if !proc::port_quota_allows(pid) {
                crate::kprintln!(
                    "[pid {pid}] ipc: refused port creation at the quota ({} ports)",
                    proc::port_count_of(pid)
                );
                deny(op, "ipc.create (port quota)");
                return u64::MAX;
            }
            // The caller gets a *handle*, not the port id. Returning the raw id
            // is what made the object globally addressable: ids are sequential
            // and enumerable, so knowing one number was all the authority an
            // attacker needed. The handle is opaque, carries a generation, and
            // is meaningless in any table but this process's — and it is the
            // only thing send/recv accept from here on.
            //
            // The queue and the handle that names it are installed in one
            // critical section, so there is no window in which the port exists
            // with zero references. That same section reclaims the port when the
            // handle table is full, which is why the refusal arm here must not
            // call `port_close`: this path holds the scheduler lock and
            // `port_close` takes it again on a non-reentrant spinlock.
            match proc::create_port_handle(pid) {
                Ok(handle) => {
                    // Billed only once a handle names the port. The count the
                    // gate above compares is ports *created* by this process
                    // slot, not ports held: closing a handle reclaims the port
                    // but never refunds the allowance, so the bound is on how
                    // many creations one program can ask for, which is what a
                    // hostile loop needs bounded.
                    proc::note_port_created(pid);
                    crate::kprintln!("[pid {pid}] ipc: created port handle {handle}");
                    handle
                }
                Err(e) => {
                    crate::kprintln!("[pid {pid}] ipc: create refused: {e}");
                    u64::MAX
                }
            }
        }
        SYS_IPC_SEND => {
            if !proc::current_has_cap(CAP_IPC) {
                deny(op, "ipc.send");
                return u64::MAX;
            }
            // **Authorization happens before the buffer is even read.** A caller
            // with no right to touch this port must not be able to observe
            // anything about it — not the queue's length, not whether its own
            // buffer was acceptable, not how long it took. Resolving first also
            // means a refused send leaves the port exactly as it was.
            //
            // A stale, forged, wrong-kind, or someone-else's port id cannot get
            // past `resolve_port_op`: `a0` is a Handle resolved against the
            // caller's own table.
            let pid = proc::current_pid();
            // The guard owns the operation reference for the rest of this arm, so
            // every `return` below gives it back without being asked to. That is
            // the whole reason this is a guard and not a pair of calls: the three
            // early returns here were each a chance to forget, and forgetting
            // pins a port for the rest of the boot.
            let op = match proc::resolve_port_op(pid, a0, proc::RIGHT_SEND) {
                Ok(op) => op,
                Err(e) => {
                    crate::kprintln!("[pid {pid}] ipc: send refused: {e}");
                    deny(op, "ipc.send (authorization)");
                    return u64::MAX;
                }
            };
            let port = op.port();
            let buf = a1 as usize;
            let len = a2 as usize;
            if len == 0 || len > crate::ipc::MAX_MSG_SIZE {
                return u64::MAX;
            }
            let mut kbuf = [0u8; crate::ipc::MAX_MSG_SIZE];
            if crate::mm::usercopy::copy_from_user(&mut kbuf, buf as u64, len).is_err() {
                return u64::MAX;
            }
            // The result is read before the guard drops. Releasing first could
            // reclaim the queue, and the id would then name an object that no
            // longer exists.
            let outcome = match crate::ipc::port_send(port, pid, &kbuf[..len]) {
                Ok(id) => id as u64,
                Err(e) => {
                    crate::kprintln!("ipc send error: {e}");
                    u64::MAX
                }
            };
            drop(op);
            outcome
        }
        SYS_IPC_RECV => {
            if !proc::current_has_cap(CAP_IPC) {
                deny(op, "ipc.recv");
                return u64::MAX;
            }
            // Same ordering as send: authorize first, so a refused receive is
            // observably a refusal and cannot be mistaken for "the queue was
            // empty" — which would otherwise look like a legitimate blocking
            // receive and, worse, park the caller.
            let pid = proc::current_pid();
            // As in the send arm: the guard owns the reference, so none of the
            // early returns below can leak one.
            let guard = match proc::resolve_port_op(pid, a0, proc::RIGHT_RECV) {
                Ok(op) => op,
                Err(e) => {
                    crate::kprintln!("[pid {pid}] ipc: recv refused: {e}");
                    deny(op, "ipc.recv (authorization)");
                    return u64::MAX;
                }
            };
            let port = guard.port();
            let buf = a1 as usize;
            let max_len = a2 as usize;
            // a3: ticks to wait before giving up, relative to now; 0 means no
            // deadline (block until a message, close, or cancellation),
            // matching SYS_SLEEP's own relative-tick convention.
            let deadline = if a3 == 0 {
                0
            } else {
                proc::tick_now().saturating_add(a3)
            };
            if max_len == 0 || max_len > crate::ipc::MAX_MSG_SIZE {
                return u64::MAX;
            }
            // Validate the destination *before* deciding to block: a caller
            // that hands us a buffer it does not own must be rejected here,
            // not parked forever holding a pointer we can never write to.
            if crate::mm::usercopy::validate_user_range(
                buf as u64,
                max_len,
                crate::mm::usercopy::UserAccess::Write,
            )
            .is_err()
            {
                return u64::MAX;
            }
            if let Some(msg) = crate::ipc::port_recv(port) {
                let len = msg.data.len();
                if len > max_len {
                    return u64::MAX;
                }
                if crate::mm::usercopy::copy_to_user(buf as u64, &msg.data).is_err() {
                    return u64::MAX;
                }
                proc::set_last_sender(msg.sender_id);
                len as u64
            } else {
                // An empty queue is the whole reason to park; the guard still
                // holds an operation reference, so the port cannot be reclaimed
                // underneath us between the pop and the park.
                //
                // Park; the sender/close/timeout/cancel path wakes us and
                // `deliver_pending` fills `buf` as we resume, returning to
                // userspace with RAX = length (0 on close,
                // `IPC_RECV_TIMED_OUT` on deadline/cancellation).
                //
                // The reference is not dropped here, it is *handed on*: this
                // receive is becoming a waiter, so the operation reference
                // must become a waiter reference rather than going away.
                // `into_waiter` says so at the call site rather than by
                // omission, and it is the only way to reach `sched_block_on`
                // without the guard's destructor also firing -- which would
                // release a reference the thread no longer owns. The
                // conversion itself happens inside `sched_block_on`, in the
                // same critical section that publishes `blocked_on`.
                //
                // The wait key is the *port id*, not the handle: sender and
                // receiver hold different handles for the same object, so
                // keying on the handle would never rendezvous them.
                //
                // `sched_block_on` never returns.
                let port = guard.into_waiter();
                proc::sched_block_on(port, buf as u64, max_len, deadline, frame);
            }
        }
        SYS_CLOCK_MS => clock_ms_now(),
        SYS_SET_BUDGET => {
            // R9 carries the saved user stack. R8 is unused by this call.
            if frame.r8 == 0 && proc::set_budget(a0, a1, a2, a3).is_ok() {
                0
            } else {
                u64::MAX
            }
        }
        SYS_CLOCK_NS => clock_ns_now(),
        SYS_IPC_LAST_SENDER => {
            if !proc::current_has_cap(CAP_IPC) {
                deny(op, "ipc.last_sender");
                return u64::MAX;
            }
            // Packed identity (pid | generation << 32); NO_SENDER == u64::MAX.
            proc::last_sender()
        }
        // Publish one of my port handles into another process's table, reduced
        // to `a2`.
        //
        // The only sanctioned way one process acquires rights over another's
        // port — and the reason `sched_ipc_wake` (where the kernel creates the
        // port and two unrelated processes use it) must grant explicitly
        // rather than simply name a number.
        SYS_IPC_GRANT => {
            if !proc::current_has_cap(CAP_IPC) {
                deny(op, "ipc.grant");
                return u64::MAX;
            }
            let pid = proc::current_pid();
            // A plain u16 pid remains the convenience form. A generation-packed
            // identity (as returned by SYS_IPC_LAST_SENDER) must be resolved as a
            // whole so a recycled pid cannot inherit the original sender's grant.
            let target = if a1 <= u16::MAX as u64 {
                a1 as u16
            } else {
                match proc::resolve_pid(a1) {
                    Ok(target) => target,
                    Err(e) => {
                        crate::kprintln!("[pid {pid}] ipc: grant refused: {e}");
                        return u64::MAX;
                    }
                }
            };
            let mask = crate::ipc::Rights::from_bits(a2 as u16);
            match proc::grant_port_handle(pid, a0, target, mask) {
                Ok(h) => h,
                Err(e) => {
                    crate::kprintln!("[pid {pid}] ipc: grant refused: {e}");
                    u64::MAX
                }
            }
        }
        SYS_IPC_LOOKUP => {
            if !proc::current_has_cap(CAP_IPC) {
                deny(op, "ipc.lookup");
                return u64::MAX;
            }
            let pid = proc::current_pid();
            match proc::lookup_port_handle(pid, a0) {
                Some(h) => h,
                None => {
                    crate::kprintln!("[pid {pid}] ipc: holds no handle over port {}", a0);
                    u64::MAX
                }
            }
        }
        SYS_IPC_GATE => {
            // Test-only; see the constant's documentation. Gated on the
            // capability check like every other IPC arm, so a process without
            // CAP_IPC cannot reach it.
            if !proc::current_has_cap(CAP_IPC) {
                deny(op, "ipc.gate");
                return u64::MAX;
            }
            let pid = proc::current_pid();
            match a1 {
                0 => match proc::gate_enter(pid, a0) {
                    Ok(()) => 0,
                    Err(e) => {
                        crate::kprintln!("[pid {pid}] ipc: gate enter refused: {e}");
                        u64::MAX
                    }
                },
                1 => match proc::gate_release_held() {
                    Ok(()) => 0,
                    Err(e) => {
                        crate::kprintln!("[pid {pid}] ipc: gate release refused: {e}");
                        u64::MAX
                    }
                },
                2 => {
                    if proc::gate_release_requested() {
                        1
                    } else {
                        0
                    }
                }
                _ => u64::MAX,
            }
        }
        SYS_HANDLE_CLOSE => {
            let handle = a0;
            let pid = proc::current_pid();
            match proc::close_handle(handle) {
                Ok(_) => 0,
                Err(e) => {
                    crate::kprintln!("[pid {pid}] handle close error: {e}");
                    u64::MAX
                }
            }
        }
        SYS_SHM_CREATE => {
            if !proc::current_has_cap(CAP_IPC) {
                deny(op, "shm.create");
                return u64::MAX;
            }
            let pid = proc::current_pid();
            match proc::create_shm_handle(a0, a1) {
                Ok(h) => h,
                Err(e) => {
                    crate::kprintln!("[pid {pid}] shm create refused: {e}");
                    u64::MAX
                }
            }
        }
        SYS_SHM_MAP => {
            let pid = proc::current_pid();
            match proc::map_shm_handle(a0, a1, a2) {
                Ok(vaddr) => vaddr,
                Err(e) => {
                    crate::kprintln!("[pid {pid}] shm map refused: {e}");
                    u64::MAX
                }
            }
        }
        SYS_SHM_UNMAP => {
            let pid = proc::current_pid();
            match proc::unmap_shm_handle(a0) {
                Ok(()) => 0,
                Err(e) => {
                    crate::kprintln!("[pid {pid}] shm unmap refused: {e}");
                    u64::MAX
                }
            }
        }
        SYS_WAIT => crate::waitq::wait_word(frame, a0, a1 as u32, a2),
        SYS_WAKE => crate::waitq::wake_word(a0, a1),
        SYS_SHM_INFO => {
            let pid = proc::current_pid();
            match proc::shm_info(a0) {
                Ok(bytes) => bytes,
                Err(e) => {
                    crate::kprintln!("[pid {pid}] shm info refused: {e}");
                    u64::MAX
                }
            }
        }
        SYS_PID_LIVE => match proc::pid_live(a0) {
            Ok(true) => 1,
            Ok(false) => 0,
            Err(e) => {
                crate::kprintln!("pid live refused: {e}");
                u64::MAX
            }
        },
        SYS_TEST_HEAP_PF => {
            let pid = proc::current_pid();
            let identity = proc::pid_pack(pid);
            if a0 != crate::mm::heap::HEAP_PF_TEST_VA
                || !crate::mm::heap::take_heap_pf_test(identity, a0)
            {
                return u64::MAX;
            }
            // SAFETY: the one-shot arm bound this exact PID/generation/VA, and
            // the guest test proved the VA unmapped before arming it.
            unsafe { crate::mm::heap::test_fault_under_allocator(a0) as u64 }
        }
        SYS_CPU_FEATURES => crate::arch::x86_64::fpu::user_features(),
        // Thread syscalls 43-46 (spawn, exit, self, set TLS). The whole saved
        // frame goes to the kernel glue, which names the caller from the
        // scheduler and leaves every register check to `trap`; this arm reads
        // no local above and never r9. Every refusal returns u64::MAX.
        crate::thread_group::THREAD_SPAWN
        | crate::thread_group::THREAD_EXIT
        | crate::thread_group::THREAD_SELF
        | crate::thread_group::SET_TLS => crate::thread_kernel::live::thread_syscall(frame),
        other => {
            deny(other, "unknown op");
            u64::MAX
        }
    }
}

/// Monotonic milliseconds since boot from the calibrated TSC (0 before it is
/// calibrated). The value `SYS_CLOCK_MS` returns.
pub fn clock_ms_now() -> u64 {
    let hz = crate::arch::x86_64::apic::tsc_hz();
    if hz == 0 {
        0
    } else {
        crate::arch::x86_64::apic::rdtsc() / (hz / 1000).max(1)
    }
}

/// Global monotonic nanosecond floor for [`clock_ns_now`], ensuring small
/// cross-CPU TSC skew can never produce negative time deltas.
static CLOCK_NS_FLOOR: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Monotonic nanoseconds since boot from the calibrated TSC (0 before it is
/// calibrated). The value `SYS_CLOCK_NS` returns.
pub fn clock_ns_now() -> u64 {
    let hz = crate::arch::x86_64::apic::tsc_hz();
    if hz == 0 {
        0
    } else {
        let raw = ((crate::arch::x86_64::apic::rdtsc() as u128 * 1_000_000_000u128)
            / (hz.max(1) as u128)) as u64;
        CLOCK_NS_FLOOR
            .fetch_max(raw, core::sync::atomic::Ordering::Relaxed)
            .max(raw)
    }
}

const AUDIT_ENTRIES: usize = 32;

/// Newest-last ring of capability denials.
struct AuditRing {
    op: [u32; AUDIT_ENTRIES],
    pid: [u16; AUDIT_ENTRIES],
    filled: usize,
    head: usize, // next slot to write
}

impl AuditRing {
    const fn new() -> Self {
        AuditRing {
            op: [0; AUDIT_ENTRIES],
            pid: [0; AUDIT_ENTRIES],
            filled: 0,
            head: 0,
        }
    }

    fn record(&mut self, op: u32, pid: u16) {
        self.op[self.head] = op;
        self.pid[self.head] = pid;
        self.head = (self.head + 1) % AUDIT_ENTRIES;
        if self.filled < AUDIT_ENTRIES {
            self.filled += 1;
        }
    }
}

/// Capability-denial ring. First production [`DiagSpinLock`]: class `audit`,
/// rank 0, task context only. The shootdown IPI handler must not take this
/// lock (B0 §8.3).
static AUDIT: DiagSpinLock<AuditRing, KernelLock> =
    DiagSpinLock::new_named("audit.ring", AuditRing::new());

/// Address of the syscall entry as it is bound into user images.
/// Returns the address of the `syscall_entry` assembly stub.
pub fn syscall_address() -> u64 {
    extern "C" {
        fn syscall_entry();
    }
    syscall_entry as *const () as usize as u64
}

/// Reject a syscall return into an unsafe user frame.
///
/// Called from `syscall_entry` when the saved user `RIP` or `RSP` is not a
/// canonical userspace address. Resuming such a frame through `SYSRETQ` (or an
/// `IRETQ` fallback) would fault in kernel mode, so the process is terminated
/// instead of being resumed into a state it controls.
///
/// `rejected_rip` arrives in RCX, which is argument 1 under the Microsoft x64
/// ABI used by the UEFI target. Never returns.
#[no_mangle]
pub extern "C" fn aios_syscall_reject_return(rejected_rip: u64) -> ! {
    crate::kprintln!(
        "syscall: rejecting unsafe return to RIP=0x{rejected_rip:x} - killing process"
    );
    // The entry exchanged GS in and this path abandons the epilogue.
    crate::arch::leave_syscall_window();
    proc::exit_current(-1i64);
}

/// The largest console transfer ABI v1 accepts in one call.
const CONSOLE_MAX: usize = 256;

/// `write(2)` for both entry paths.
///
/// Shared deliberately. There used to be two copies of this body — one in the
/// SYSCALL dispatcher, one in the direct-call entry — and that is exactly how a
/// boundary check ends up enforced on one path and not the other.
///
/// The descriptor is checked *before* anything is copied. ABI v1 has no
/// `open`, so the console streams are the whole descriptor table; previously any
/// other number fell through the `match` and the syscall still returned `len`,
/// telling the caller that n bytes had been written when the kernel had dropped
/// them on the floor. A rejected argument has to fail the way every other
/// rejected argument does, because the return value is the only thing a caller
/// can observe.
fn console_write(fd: u64, buf: u64, len: usize) -> u64 {
    if !matches!(fd, 1 | 2) {
        return u64::MAX;
    }
    if len == 0 {
        return 0;
    }
    let mut kbuf = [0u8; CONSOLE_MAX];
    if len > kbuf.len() {
        return u64::MAX;
    }
    if crate::mm::usercopy::copy_from_user(&mut kbuf, buf, len).is_err() {
        crate::kprintln!("syscall: EFAULT on write buf=0x{buf:x}");
        return u64::MAX;
    }
    // Raw bytes, not a UTF-8 `String`. The console assembles them into a line
    // on this CPU and emits that line under the console lock, so another CPU
    // cannot splice a kernel line into the middle of this write. Invalid
    // sequences stay as the bytes the caller sent; the port is output only,
    // and the fd gate above already ran.
    crate::logger::commit_user_bytes(&kbuf[..len]);
    len as u64
}

/// `read(2)` for both entry paths.
///
/// A descriptor other than 0 used to return `0`, which is indistinguishable from
/// a real end-of-file: a caller reading something that does not exist learned
/// that the stream had ended. It now reports the error like any other rejected
/// argument.
fn console_read(fd: u64, buf: u64, len: usize) -> u64 {
    if fd != 0 {
        return u64::MAX;
    }
    if len == 0 {
        return 0;
    }
    if len > CONSOLE_MAX {
        return u64::MAX;
    }
    let mut kbuf = [0u8; CONSOLE_MAX];
    let mut got = 0usize;
    while got < len {
        let b = loop {
            match arch::serial_read_byte() {
                Some(b) => break b,
                None => continue,
            }
        };
        kbuf[got] = b;
        got += 1;
    }
    if crate::mm::usercopy::copy_to_user(buf, &kbuf[..got]).is_err() {
        crate::kprintln!("syscall: EFAULT on read buf=0x{buf:x}");
        return u64::MAX;
    }
    got as u64
}

fn deny(op: u64, why: &str) {
    let pid = proc::current_pid();
    {
        AUDIT.lock().record(op as u32, pid);
    }
    crate::kprintln!("syscall {why} denied for pid {pid} (op {op})");
}

/// Print the recorded capability-denial ring (oldest first).
pub fn audit_status() {
    let mut buf = [(0u16, 0u32); AUDIT_ENTRIES];
    let (n, acquisitions) = {
        let ring = AUDIT.lock();
        let n = ring.filled;
        let first = (ring.head + AUDIT_ENTRIES - n) % AUDIT_ENTRIES;
        for i in 0..n {
            let idx = (first + i) % AUDIT_ENTRIES;
            buf[i] = (ring.pid[idx], ring.op[idx]);
        }
        (n, AUDIT.diag().stats().acquisitions)
    };
    if n == 0 {
        crate::kprintln!("audit: no capability denials recorded");
        return;
    }
    crate::kprintln!("audit: {n} denial(s), oldest first; lock acquisitions={acquisitions}");
    for i in 0..n {
        let (pid, op) = buf[i];
        crate::kprintln!("  pid {pid} denied op {op}");
    }
}

/// Number of capability denials recorded so far (for `uitest` assertions).
pub fn denial_count() -> usize {
    AUDIT.lock().filled
}
