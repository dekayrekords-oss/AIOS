//! Kernel logger: routes the `log` crate to the COM1 serial console.
//!
//! A line is formatted into a stack buffer, then the finished bytes are written
//! under the console lock. The lock is one owner at a time. The owner is this
//! CPU's `CpuLocal` address (the GS base the syscall path already programs),
//! not `this_cpu_id()`. A poisoned id used to alias every unresolved CPU onto
//! one shared owner, and those CPUs then all skipped the lock and wrote the
//! UART together. User `write` used to skip the lock as well, so a user line
//! and a `kprintln!` spliced inside a token. Both paths now emit under the
//! same lock. User bytes accumulate per thread until newline, so two programs
//! on one CPU do not glue their syscalls into one line. The wait is bounded:
//! an RT CPU that cannot take the lock drops that line, and a panic steals
//! it, so neither spins forever.

use core::cell::UnsafeCell;
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};

use log::{Level, LevelFilter, Log, Metadata, Record};

use crate::percpu;

#[path = "logger_terminal.rs"]
mod terminal;

/// Spins spent waiting for the console before an RT caller drops the line.
///
/// Same order as the UART transmitter bound (`serial::TX_SPINS`). A holder
/// only pumps an already-formatted line, so a live owner finishes well inside
/// this. A waiter that is itself panicking steals the lock instead of dropping
/// the panic text.
const CONSOLE_LOCK_SPINS: u32 = 100_000;

/// How far a nested call may sit below the early-boot owner's stack pointer.
///
/// Used only before GS is programmed, when the BSP is the only CPU. After
/// `set_kernel_gs_base` the owner token is the `CpuLocal` address and this
/// window is not consulted.
const EARLY_RSP_WINDOW: u64 = 128 * 1024;

/// Bytes of one user line assembled across `write` syscalls of one thread.
const USER_LINE_CAP: usize = 256;

/// One partial per thread slot. Matches [`crate::proc::MAX_THREADS`].
const USER_PARTIALS: usize = 32;

const _: () = assert!(USER_PARTIALS == crate::proc::MAX_THREADS);

/// Bytes of one kernel line, including the trailing newline.
const KERNEL_LINE_CAP: usize = 1024;

/// Bytes of the guest splice witness. Armed only by the console test.
const WITNESS_CAP: usize = 64 * 1024;

/// `0` means the console is free. Otherwise the owner's token.
static CONSOLE_OWNER: AtomicU64 = AtomicU64::new(0);

/// Lines dropped because the bounded wait expired and this CPU was not panicking.
static CONSOLE_DROPS: AtomicU64 = AtomicU64::new(0);

static WITNESS_ON: AtomicBool = AtomicBool::new(false);
static WITNESS_LEN: AtomicUsize = AtomicUsize::new(0);
static WITNESS_OVERFLOW: AtomicBool = AtomicBool::new(false);
static WITNESS: [AtomicU8; WITNESS_CAP] = [const { AtomicU8::new(0) }; WITNESS_CAP];

static SIBLING_SEQ: AtomicU64 = AtomicU64::new(0);

struct UserLine {
    /// Packed thread id (`tid | generation << 32`) that owns the bytes.
    /// A recycled slot does not keep the previous thread's partial.
    owner: UnsafeCell<u64>,
    len: UnsafeCell<usize>,
    data: UnsafeCell<[u8; USER_LINE_CAP]>,
}

// SAFETY: a slot is written only by the thread whose packed id matches
// `owner`, and only while that thread's CPU has interrupts off. A thread runs
// on one CPU at a time, so two CPUs do not write the same slot.
unsafe impl Sync for UserLine {}

static USER_LINES: [UserLine; USER_PARTIALS] = [const {
    UserLine {
        owner: UnsafeCell::new(0),
        len: UnsafeCell::new(0),
        data: UnsafeCell::new([0; USER_LINE_CAP]),
    }
}; USER_PARTIALS];

struct ConsoleGuard {
    /// `Some(token)` on the acquisition that must release. `None` on a
    /// re-entrant pass-through or a dropped wait.
    release: Option<u64>,
    flags: u64,
    /// The wait expired and this CPU must not touch the UART.
    silent: bool,
}

fn rdmsr(msr: u32) -> u64 {
    let lo: u32;
    let hi: u32;
    unsafe {
        core::arch::asm!(
            "rdmsr",
            in("ecx") msr,
            out("eax") lo,
            out("edx") hi,
            options(nomem, nostack),
        );
    }
    ((hi as u64) << 32) | (lo as u64)
}

fn current_rsp() -> u64 {
    let rsp: u64;
    unsafe {
        core::arch::asm!("mov {}, rsp", out(reg) rsp, options(nomem, nostack));
    }
    rsp
}

/// This CPU's `CpuLocal` address, from whichever GS MSR currently holds it.
///
/// Syscall entry `swapgs` puts it in `IA32_GS_BASE`. IRQ and normal kernel
/// code leave it in `IA32_KERNEL_GS_BASE`. Either one is unique per CPU once
/// bring-up has programmed it. `None` before that, which is BSP-only.
fn gs_token() -> Option<u64> {
    const IA32_GS_BASE: u32 = 0xC000_0101;
    const IA32_KERNEL_GS_BASE: u32 = 0xC000_0102;
    let gs = rdmsr(IA32_GS_BASE);
    if percpu::cpulocal_index(gs).is_some() {
        return Some(gs);
    }
    let kgs = rdmsr(IA32_KERNEL_GS_BASE);
    if percpu::cpulocal_index(kgs).is_some() {
        return Some(kgs);
    }
    None
}

/// Token stored in [`CONSOLE_OWNER`] for the CPU running this call.
fn owner_token() -> u64 {
    if let Some(gs) = gs_token() {
        return gs;
    }
    let rsp = current_rsp();
    if rsp != 0 {
        rsp
    } else {
        1
    }
}

fn early_rsp_owner(owner: u64, rsp: u64) -> bool {
    if percpu::cpulocal_index(owner).is_some() {
        return false;
    }
    rsp <= owner && owner.wrapping_sub(rsp) < EARLY_RSP_WINDOW
}

/// Whether this CPU already holds the console.
///
/// True only for the owner. Two CPUs that cannot resolve an APIC id do not
/// compare equal here: the token is the GS base, and the early-boot fallback
/// is this CPU's own stack.
pub(crate) fn console_held_here() -> bool {
    let owner = CONSOLE_OWNER.load(Ordering::Acquire);
    if owner == 0 {
        return false;
    }
    if let Some(gs) = gs_token() {
        return owner == gs;
    }
    early_rsp_owner(owner, current_rsp())
}

/// Lines this boot dropped because the console wait expired.
pub(crate) fn console_drops() -> u64 {
    CONSOLE_DROPS.load(Ordering::Relaxed)
}

fn lock_console(admission: terminal::Admission) -> ConsoleGuard {
    if console_held_here() {
        return ConsoleGuard {
            release: None,
            flags: 0,
            silent: false,
        };
    }
    let flags = crate::arch::x86_64::smp::flags_and_cli();
    let token = owner_token();
    let mut spins = 0u32;
    loop {
        if console_held_here() {
            // Interrupts are already off from the outer hold. Leave them off;
            // that guard restores them.
            return ConsoleGuard {
                release: None,
                flags: 0,
                silent: false,
            };
        }
        match CONSOLE_OWNER.compare_exchange_weak(
            0,
            token,
            Ordering::AcqRel,
            Ordering::Relaxed,
        ) {
            Ok(_) => {
                return ConsoleGuard {
                    release: Some(token),
                    flags,
                    silent: false,
                };
            }
            Err(_) => {
                spins = spins.saturating_add(1);
                if spins >= CONSOLE_LOCK_SPINS {
                    if terminal::claim_after_timeout(admission, &CONSOLE_OWNER, token) {
                        return ConsoleGuard {
                            release: Some(token),
                            flags,
                            silent: false,
                        };
                    }
                    crate::arch::x86_64::smp::restore_flags(flags);
                    CONSOLE_DROPS.fetch_add(1, Ordering::Relaxed);
                    return ConsoleGuard {
                        release: None,
                        flags: 0,
                        silent: true,
                    };
                }
                core::hint::spin_loop();
            }
        }
    }
}

impl Drop for ConsoleGuard {
    fn drop(&mut self) {
        if let Some(token) = self.release.take() {
            let _ = CONSOLE_OWNER.compare_exchange(
                token,
                0,
                Ordering::Release,
                Ordering::Relaxed,
            );
            crate::arch::x86_64::smp::restore_flags(self.flags);
        }
    }
}

fn line_slot() -> usize {
    gs_token()
        .and_then(percpu::cpulocal_index)
        .unwrap_or(0)
}

struct FixedFmt<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl fmt::Write for FixedFmt<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let src = s.as_bytes();
        let room = self.buf.len().saturating_sub(self.len);
        let n = src.len().min(room);
        self.buf[self.len..self.len + n].copy_from_slice(&src[..n]);
        self.len += n;
        Ok(())
    }
}

/// Format `args` and a trailing newline into `buf`. The newline is always
/// present, so a line that does not fit still ends.
fn format_line(buf: &mut [u8], prefix: &str, args: fmt::Arguments<'_>) -> usize {
    let limit = buf.len().saturating_sub(1);
    let n = {
        let mut w = FixedFmt {
            buf: &mut buf[..limit],
            len: 0,
        };
        let _ = w.write_str(prefix);
        let _ = fmt::write(&mut w, args);
        w.len
    };
    buf[n] = b'\n';
    n + 1
}

/// Write `bytes` while this CPU holds the console. A silent guard writes nothing.
pub(crate) fn emit_bytes(bytes: &[u8]) {
    let guard = lock_console(terminal::Admission::Ordinary);
    if guard.silent {
        return;
    }
    crate::arch::x86_64::serial::pump(bytes);
}

/// Acquire the normal console lock (bounded ordinary admission) and invoke
/// `build` only if the lock was acquired. When bounded acquisition times out
/// (`guard.silent`), returns `false` without calling `build` or touching the
/// UART so callers leave any one-shot latch pending for a later drain.
pub(crate) fn emit_locked_with<const N: usize>(
    build: impl FnOnce(&mut [u8; N]) -> usize,
) -> bool {
    let guard = lock_console(terminal::Admission::Ordinary);
    if guard.silent {
        return false;
    }
    let mut buf = [0u8; N];
    let len = build(&mut buf).min(N);
    if len > 0 {
        crate::arch::x86_64::serial::pump(&buf[..len]);
    }
    drop(guard);
    true
}

/// Try once, without waiting, stealing, or bypassing `CONSOLE_OWNER`, to
/// acquire the console lock and pump bytes built under that lock.
///
/// Returns `true` only if the lock was acquired (`build` ran under the lock
/// and any non-empty slice it wrote was pumped before releasing the lock).
/// Returns `false` immediately without invoking `build` or touching the UART
/// when another CPU holds the console.
pub(crate) fn try_emit_locked_with<const N: usize>(
    owner: u64,
    build: impl FnOnce(&mut [u8; N]) -> usize,
) -> bool {
    if owner == 0 {
        return false;
    }
    let flags = crate::arch::x86_64::smp::flags_and_cli();
    if CONSOLE_OWNER
        .compare_exchange(0, owner, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        crate::arch::x86_64::smp::restore_flags(flags);
        return false;
    }
    let guard = ConsoleGuard {
        release: Some(owner),
        flags,
        silent: false,
    };
    let mut buf = [0u8; N];
    let len = build(&mut buf).min(N);
    if len > 0 {
        crate::arch::x86_64::serial::pump(&buf[..len]);
    }
    drop(guard);
    true
}

/// Record one byte that actually left for the UART. The console test reads
/// this back. No-op unless the test has armed the witness, and the caller
/// already holds the console, so the bytes stay in UART order.
pub(crate) fn witness_push(byte: u8) {
    if !WITNESS_ON.load(Ordering::Relaxed) {
        return;
    }
    let i = WITNESS_LEN.fetch_add(1, Ordering::Relaxed);
    if i >= WITNESS_CAP {
        WITNESS_OVERFLOW.store(true, Ordering::Relaxed);
        return;
    }
    WITNESS[i].store(byte, Ordering::Relaxed);
}

/// Start recording UART bytes for [`multicore.console_line_atomic`](crate::multicore_test).
pub(crate) fn witness_arm() {
    WITNESS_LEN.store(0, Ordering::Relaxed);
    WITNESS_OVERFLOW.store(false, Ordering::Relaxed);
    SIBLING_SEQ.store(0, Ordering::Relaxed);
    WITNESS_ON.store(true, Ordering::Release);
}

pub(crate) fn witness_disarm() {
    WITNESS_ON.store(false, Ordering::Release);
}

pub(crate) fn witness_overflow() -> bool {
    WITNESS_OVERFLOW.load(Ordering::Relaxed)
}

pub(crate) fn witness_len() -> usize {
    WITNESS_LEN.load(Ordering::Relaxed).min(WITNESS_CAP)
}

pub(crate) fn witness_at(index: usize) -> u8 {
    WITNESS[index].load(Ordering::Relaxed)
}

fn find_subslice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

fn push_bytes(buf: &mut [u8], n: &mut usize, src: &[u8]) {
    let room = buf.len().saturating_sub(*n);
    let c = src.len().min(room);
    buf[*n..*n + c].copy_from_slice(&src[..c]);
    *n += c;
}

fn push_u64(buf: &mut [u8], n: &mut usize, mut value: u64) {
    let mut tmp = [0u8; 20];
    let mut i = tmp.len();
    if value == 0 {
        i -= 1;
        tmp[i] = b'0';
    } else {
        while value > 0 && i > 0 {
            i -= 1;
            tmp[i] = b'0' + (value % 10) as u8;
            value /= 10;
        }
    }
    push_bytes(buf, n, &tmp[i..]);
}

/// While the splice test is recording, a flushed user line that carries the
/// tag also emits one kernel line from this CPU. That is the kernel print the
/// test races against the other CPUs' user lines.
fn maybe_sibling(slot: usize, line: &[u8]) {
    if !WITNESS_ON.load(Ordering::Relaxed) {
        return;
    }
    let Some(at) = find_subslice(line, b"SPLICEC") else {
        return;
    };
    let rest = &line[at + 7..];
    if rest.len() < 2 || !rest[1].is_ascii_uppercase() {
        return;
    }
    let mark = rest[1];
    let seq = SIBLING_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut buf = [0u8; 64];
    let mut n = 0usize;
    push_bytes(&mut buf, &mut n, b"splice: K cpu=");
    push_u64(&mut buf, &mut n, slot as u64);
    push_bytes(&mut buf, &mut n, b" mark=");
    push_bytes(&mut buf, &mut n, &[mark]);
    push_bytes(&mut buf, &mut n, b" seq=");
    push_u64(&mut buf, &mut n, seq);
    push_bytes(&mut buf, &mut n, b"\n");
    emit_bytes(&buf[..n]);
}

/// Packed id of the thread running on this CPU, if it names a partial slot.
///
/// `CpuLocal::current_thread` is `tid` in the low 16 bits and the slot
/// generation in the high 32. The scheduler writes it when it switches to
/// the thread. Two programs on one CPU have different ids, so each keeps
/// its own partial line.
fn current_packed_tid() -> Option<u64> {
    let packed = crate::percpu::current().current_thread?;
    let tid = (packed & 0xffff) as usize;
    if tid < USER_LINES.len() {
        Some(packed)
    } else {
        None
    }
}

/// Assemble user `write` bytes for this thread and emit each finished line
/// under the console lock.
///
/// A line split across several syscalls (the `m1: ai_inferences=` report is
/// three) stays in this thread's buffer until the newline, then moves as one
/// locked write. Another thread, on this CPU or another, cannot land in the
/// middle of it. A recycled thread slot finishes the previous partial as its
/// own line before accepting new bytes.
pub(crate) fn commit_user_bytes(bytes: &[u8]) {
    let mut rest = bytes;
    while !rest.is_empty() {
        let flags = crate::arch::x86_64::smp::flags_and_cli();
        let slot = line_slot();
        let Some(packed) = current_packed_tid() else {
            crate::arch::x86_64::smp::restore_flags(flags);
            // No thread identity. One locked emit of what this call brought,
            // not mixed into some other thread's partial.
            emit_bytes(rest);
            return;
        };
        let tid = (packed & 0xffff) as usize;
        let mut ready = [0u8; USER_LINE_CAP];
        let mut ready_len = 0usize;
        let mut stale = [0u8; USER_LINE_CAP + 1];
        let mut stale_len = 0usize;
        let mut took = 0usize;
        // SAFETY: interrupts are off and this thread is the only one that
        // runs with `packed` as its id. The copies finish before IF is restored.
        unsafe {
            let partial = &USER_LINES[tid];
            let owner = &mut *partial.owner.get();
            let len = &mut *partial.len.get();
            let data = &mut *partial.data.get();
            if *owner != packed {
                if *len > 0 {
                    stale[..*len].copy_from_slice(&data[..*len]);
                    stale_len = *len;
                    if stale[stale_len - 1] != b'\n' {
                        stale[stale_len] = b'\n';
                        stale_len += 1;
                    }
                }
                *owner = packed;
                *len = 0;
            }
            while took < rest.len() && *len < USER_LINE_CAP {
                let byte = rest[took];
                data[*len] = byte;
                *len += 1;
                took += 1;
                if byte == b'\n' || *len == USER_LINE_CAP {
                    ready[..*len].copy_from_slice(&data[..*len]);
                    ready_len = *len;
                    *len = 0;
                    break;
                }
            }
        }
        crate::arch::x86_64::smp::restore_flags(flags);
        if stale_len > 0 {
            emit_bytes(&stale[..stale_len]);
        }
        if ready_len > 0 {
            maybe_sibling(slot, &ready[..ready_len]);
            emit_bytes(&ready[..ready_len]);
        }
        if took == 0 {
            break;
        }
        rest = &rest[took..];
    }
}

pub struct KernelLogger;

fn level_prefix(level: Level) -> &'static str {
    match level {
        Level::Error => "[ERROR] ",
        Level::Warn => "[WARN]  ",
        _ => "",
    }
}

impl Log for KernelLogger {
    fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let mut raw = [0u8; KERNEL_LINE_CAP];
        let n = format_line(&mut raw, level_prefix(record.level()), *record.args());
        emit_bytes(&raw[..n]);
    }

    fn flush(&self) {}
}

pub fn init() {
    static LOGGER: KernelLogger = KernelLogger;
    // Register 1.8's verdict at this site: correctly ignored. The `log` facade
    // refuses only when a logger is already installed, and this is the kernel's
    // only `set_logger` call; `set_max_level` on the next line is what actually
    // makes the facade deliver anything.
    let _ = log::set_logger(&LOGGER);
    log::set_max_level(LevelFilter::Trace);
    emit_bytes(b"[kernel] serial console ready\n");
}

/// Emit one fatal diagnostic with bounded takeover permission for this call.
/// Other callers do not inherit this permission, during or after the output.
pub(crate) fn emit_fatal(args: fmt::Arguments<'_>) {
    print_with_admission(args, terminal::Admission::Fatal);
}

/// Emit the pre-rendered panic line (and a newline) with the same bounded
/// takeover permission as `emit_fatal`, for this call only. Nothing here
/// formats: the serial bytes go out through `serial::pump_fatal`, which leaves
/// an owed transmit-refusal notice owed instead of formatting it.
pub(crate) fn emit_fatal_bytes(line: &[u8]) {
    let guard = lock_console(terminal::Admission::Fatal);
    if !guard.silent {
        crate::arch::x86_64::serial::pump_fatal(line);
        crate::arch::x86_64::serial::pump_fatal(b"\n");
        crate::input::mirror::write_bytes(line);
        crate::input::mirror::write_bytes(b"\n");
    }
}

/// One pre-rendered line (and a newline) with ordinary admission, to serial
/// and the input mirror: the bytes `kprintln!` would write for the same text,
/// without `core::fmt` (Stage E6a-2 r3, the `[LOCK:*]` diagnostics).
pub(crate) fn emit_line_bytes(line: &[u8]) {
    let guard = lock_console(terminal::Admission::Ordinary);
    if !guard.silent {
        crate::arch::x86_64::serial::pump(line);
        crate::arch::x86_64::serial::pump(b"\n");
        crate::input::mirror::write_bytes(line);
        crate::input::mirror::write_bytes(b"\n");
    }
}

/// Direct ordinary formatting helper used by `kprintln!`.
#[doc(hidden)]
pub fn _print(args: fmt::Arguments<'_>) {
    print_with_admission(args, terminal::Admission::Ordinary);
}

fn print_with_admission(args: fmt::Arguments<'_>, admission: terminal::Admission) {
    let mut raw = [0u8; KERNEL_LINE_CAP];
    let n = format_line(&mut raw, "", args);
    let guard = lock_console(admission);
    if !guard.silent {
        crate::arch::x86_64::serial::pump(&raw[..n]);
        // Copy for the framebuffer console. Unarmed until the shell starts.
        // Kept inside the console hold so the ring stays single-producer.
        crate::input::mirror::write_bytes(&raw[..n]);
    }
}

#[macro_export]
macro_rules! kprintln {
    ($($arg:tt)*) => {
        $crate::logger::_print(format_args!($($arg)*))
    };
}
