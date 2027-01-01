#![no_std]
#![no_main]

//! Stage E6b guest program: sibling threads of one real user process.
//!
//! `kernel/src/thread_guest_test.rs` starts this program once per case with
//! `argv = [name, mode, nonce]` (plus the BSP APIC id for `tls_smp`). The
//! nonce is drawn by the kernel at run time. A spawned child reads it from
//! the shared area and computes its witness from three values: the nonce,
//! the id `THREAD_SELF` gives it, and the stack pointer it was entered with.
//! The parent recomputes the witness from the control record the kernel
//! wrote for that child (its id and stack top) and exits with the mode's
//! code only when they match. Every line a thread prints is built in a
//! buffer and written with one `write` call.
//!
//! Exit codes: `0x6E61..=0x6E68` pass, one per mode. `0x6EF0 | check`
//! is a failed check in the parent (the whole process exits). A child that
//! fails a check exits its thread with `0x6EF0 | check`, and the parent
//! then fails when it reads that code.
//!
//! ABI note, transient refusals: every fault of syscalls 43-46 returns
//! `u64::MAX`. A spawn can be refused for a while and then accepted: the
//! control word of a child that has exited stays bound until its thread is
//! off its CPU (the kernel `Busy`), and a spawn that is reclaiming evicted
//! stacks refuses the process's other spawns (the kernel `Unavailable`).
//! Both map to the same `u64::MAX`, so `spawn_retry` retries a bounded
//! number of times (64, with a yield each time and a one-tick sleep every
//! 8th) and counts the retries.

use core::arch::{asm, global_asm};
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use userlib::{clock_ms, exit, sleep_ticks, syscall, syscall4, wait_word, write, yield_, STDOUT_FD, WAIT_DIFFERED, WAIT_WOKEN};

const THREAD_SPAWN: u64 = 43;
const THREAD_EXIT: u64 = 44;
const THREAD_SELF: u64 = 45;
const SET_TLS: u64 = 46;
const REFUSED: u64 = u64::MAX;
const FLAG_DETACHED: u64 = 1;
const PACKET_BYTES: u64 = 56;
const CONTROL_EXITED: u32 = 1;

const EXIT_BASIC: i64 = 0x6E61;
const EXIT_DETACHED: i64 = 0x6E62;
const EXIT_MAIN_FIRST: i64 = 0x6E63;
const EXIT_CHURN: i64 = 0x6E64;
const EXIT_TLS_SMP: i64 = 0x6E65;
const EXIT_HOSTILE: i64 = 0x6E67;
const EXIT_EVICT: i64 = 0x6E68;
/// `sleep_kill` never exits by itself: the kernel terminates it.
const EXIT_SLEEP_KILL_UNEXPECTED: i64 = 0x6E06;
const CHILD_CODE: i64 = 0x2A6E;
const FAIL_BASE: i64 = 0x6EF0;
/// The check id for a line the console would not take whole. No parent
/// assertion uses 15. In a child it also ends the case: the child does not
/// return `CHILD_CODE`, so the parent's join checks fail if the process lives.
const CHECK_LINE: i64 = 15;
const MAIN_LEAVES_DETACHED: i64 = 0x6E12;
const MAIN_LEAVES_FIRST: i64 = 0x6E13;

const PARENT_TLS: u64 = 0x5041_5245_4e54_0001;
const CHILD_TLS: u64 = 0x4348_494c_4400_0000;
const CHILD_TLS2: u64 = 0x4348_494c_4432_0000;
const ARG_TAG: u64 = 0x4536_0000;
const HOSTILE_ARG: u64 = 0x686f_7374;
const SLOTS: usize = 8;
const BIG_STACK_BYTES: u64 = 255 * 4096;

const MODE_BASIC: u64 = 1;
const MODE_DETACHED: u64 = 2;
const MODE_MAIN_FIRST: u64 = 3;
const MODE_CHURN: u64 = 4;
const MODE_TLS_SMP: u64 = 5;
const MODE_SLEEP_KILL: u64 = 6;
const MODE_HOSTILE: u64 = 7;
const MODE_EVICT: u64 = 8;

/// The kernel's control record (`thread_model::CONTROL_*`).
#[repr(C, align(32))]
struct Control {
    state: AtomicU32,
    _pad: AtomicU32,
    code: AtomicU64,
    tid: AtomicU64,
    stack_top: AtomicU64,
}

impl Control {
    const fn new() -> Self {
        Self {
            state: AtomicU32::new(0),
            _pad: AtomicU32::new(0),
            code: AtomicU64::new(0),
            tid: AtomicU64::new(0),
            stack_top: AtomicU64::new(0),
        }
    }
}

#[repr(C, align(64))]
struct Tls {
    words: [AtomicU64; 8],
}

impl Tls {
    const fn new() -> Self {
        Self { words: [const { AtomicU64::new(0) }; 8] }
    }
}

/// Everything threads share: one writable, non-executable page of `.bss`,
/// outside the thread-stack window.
#[repr(C, align(4096))]
struct Area {
    packet: [AtomicU64; 7],
    nonce: AtomicU64,
    mode: AtomicU64,
    bsp_apic: AtomicU64,
    retries: AtomicU64,
    apic_mask: AtomicU64,
    main_leaving: AtomicU32,
    release: AtomicU32,
    hostile_ran: AtomicU32,
    saw_ap: AtomicU32,
    parent_tls: Tls,
    tls: [Tls; SLOTS],
    tls2: [Tls; SLOTS],
    control: [Control; SLOTS],
    started: [AtomicU32; SLOTS],
    fail: [AtomicU32; SLOTS],
    rsp: [AtomicU64; SLOTS],
    witness: [AtomicU64; SLOTS],
}

static AREA: Area = Area {
    packet: [const { AtomicU64::new(0) }; 7],
    nonce: AtomicU64::new(0),
    mode: AtomicU64::new(0),
    bsp_apic: AtomicU64::new(0),
    retries: AtomicU64::new(0),
    apic_mask: AtomicU64::new(0),
    main_leaving: AtomicU32::new(0),
    release: AtomicU32::new(0),
    hostile_ran: AtomicU32::new(0),
    saw_ap: AtomicU32::new(0),
    parent_tls: Tls::new(),
    tls: [const { Tls::new() }; SLOTS],
    tls2: [const { Tls::new() }; SLOTS],
    control: [const { Control::new() }; SLOTS],
    started: [const { AtomicU32::new(0) }; SLOTS],
    fail: [const { AtomicU32::new(0) }; SLOTS],
    rsp: [const { AtomicU64::new(0) }; SLOTS],
    witness: [const { AtomicU64::new(0) }; SLOTS],
};

// The child entry. The kernel enters a spawned thread with rdi = arg, rsp =
// the slot's stack top (16-byte aligned, no return address) and every other
// general-purpose register zero. This ORs the other 14 into rsi, passes the
// entry rsp in rdx, calls the Rust entry (rsp % 16 == 8 inside it, as after
// any call) and ends the thread with its return value. It never returns.
global_asm!(
    r#"
    .pushsection .text.thread_smoke_child_start,"ax",@progbits
    .globl thread_smoke_child_start
    .type thread_smoke_child_start,@function
    .p2align 5
thread_smoke_child_start:
    or rsi, rax
    or rsi, rbx
    or rsi, rcx
    or rsi, rdx
    or rsi, rbp
    or rsi, r8
    or rsi, r9
    or rsi, r10
    or rsi, r11
    or rsi, r12
    or rsi, r13
    or rsi, r14
    or rsi, r15
    mov rdx, rsp
    call {child}
    mov rdi, rax
    mov eax, 44
    xor esi, esi
    xor edx, edx
    xor r10d, r10d
    xor r8d, r8d
    mov r9, rsp
    syscall
2:
    pause
    jmp 2b
    .size thread_smoke_child_start, .-thread_smoke_child_start
    .popsection
    "#,
    child = sym thread_smoke_child,
);

extern "C" {
    fn thread_smoke_child_start();
}

fn entry() -> u64 {
    thread_smoke_child_start as *const () as usize as u64
}

/// The longest line the console takes, newline included. The kernel refuses
/// a longer `write` whole (`CONSOLE_MAX`) and cuts its per-thread line there
/// (`USER_LINE_CAP`); both are 256.
const LINE_MAX: usize = 256;

/// A line written with one `write` call, so threads on two CPUs never
/// interleave inside it.
struct Line {
    buf: [u8; LINE_MAX],
    len: usize,
    over: bool,
}

impl Line {
    fn new() -> Self {
        Self { buf: [0; LINE_MAX], len: 0, over: false }
    }
    fn put(&mut self, b: u8) {
        if self.len < self.buf.len() {
            self.buf[self.len] = b;
            self.len += 1;
        } else {
            self.over = true;
        }
    }
    fn s(&mut self, text: &str) -> &mut Self {
        for &b in text.as_bytes() {
            self.put(b);
        }
        self
    }
    fn hex(&mut self, v: u64) -> &mut Self {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        self.s("0x");
        let mut started = false;
        for shift in (0..16).rev() {
            let d = ((v >> (shift * 4)) & 0xF) as usize;
            if d != 0 || started || shift == 0 {
                started = true;
                self.put(HEX[d]);
            }
        }
        self
    }
    fn kv(&mut self, key: &str, v: u64) -> &mut Self {
        self.s(" ").s(key).s("=").hex(v)
    }
    /// A line that did not fit, or that the console did not take whole, fails
    /// the program: the verifier needs every line, so none may vanish quietly.
    fn emit(&mut self) {
        self.s("\n");
        if self.over || write(STDOUT_FD, &self.buf[..self.len]) != self.len as i64 {
            fail(CHECK_LINE);
        }
    }
}

/// The witness a child computes, and the parent and the CI verifier
/// recompute from the printed fields: nonce, id and entry rsp.
fn mix(nonce: u64, id: u64, rsp: u64) -> u64 {
    let x = nonce ^ id.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ rsp.rotate_left(29);
    x.rotate_left(17) ^ 0x7468_7264_7769_746e
}

fn fs0() -> u64 {
    let v: u64;
    // SAFETY: reads the first word of this thread's TLS block through FS.
    // Every thread here installs a base that points at a `Tls` in `AREA`.
    unsafe {
        asm!("mov {}, qword ptr fs:[0]", out(reg) v, options(nostack, readonly, preserves_flags));
    }
    v
}

fn thread_self() -> u64 {
    syscall(THREAD_SELF, 0, 0, 0)
}

fn set_tls(base: u64) -> u64 {
    syscall(SET_TLS, base, 0, 0)
}

fn thread_exit(code: i64) -> ! {
    syscall(THREAD_EXIT, code as u64, 0, 0);
    loop {
        core::hint::spin_loop();
    }
}

fn fail(check: i64) -> ! {
    exit(FAIL_BASE | check)
}

fn tid_of(id: u64) -> u64 {
    id & 0xffff_ffff
}

fn control_addr(k: usize) -> u64 {
    &AREA.control[k] as *const Control as u64
}

fn tls_addr(k: usize) -> u64 {
    &AREA.tls[k] as *const Tls as u64
}

fn tls2_addr(k: usize) -> u64 {
    &AREA.tls2[k] as *const Tls as u64
}

fn mode_name(mode: u64) -> &'static str {
    match mode {
        MODE_BASIC => "basic",
        MODE_DETACHED => "detached",
        MODE_MAIN_FIRST => "main_first",
        MODE_CHURN => "churn",
        MODE_TLS_SMP => "tls_smp",
        MODE_SLEEP_KILL => "sleep_kill",
        MODE_HOSTILE => "hostile",
        MODE_EVICT => "evict",
        _ => "unknown",
    }
}

/// One spawn call. The packet lives in `AREA`, never on a stack.
fn spawn_raw(entry: u64, arg: u64, stack_bytes: u64, flags: u64, control: u64, tls: u64, version: u64, r10: u64) -> u64 {
    let header = version | (PACKET_BYTES << 16);
    let words = [header, entry, arg, stack_bytes, flags, control, tls];
    for (slot, value) in AREA.packet.iter().zip(words) {
        slot.store(value, Ordering::Relaxed);
    }
    let at = AREA.packet.as_ptr() as u64;
    if r10 == 0 {
        syscall(THREAD_SPAWN, at, PACKET_BYTES, 0)
    } else {
        syscall4(THREAD_SPAWN, at, PACKET_BYTES, 0, r10)
    }
}

/// Reset child slot `k` and give it its two TLS blocks.
fn prep(k: usize) {
    AREA.started[k].store(0, Ordering::Relaxed);
    AREA.fail[k].store(0, Ordering::Relaxed);
    AREA.rsp[k].store(0, Ordering::Relaxed);
    AREA.witness[k].store(0, Ordering::Relaxed);
    AREA.tls[k].words[0].store(CHILD_TLS | k as u64, Ordering::Relaxed);
    AREA.tls2[k].words[0].store(CHILD_TLS2 | k as u64, Ordering::Release);
}

/// Spawn child `k`, retrying the transient refusals (see the module note).
fn spawn_retry(k: usize, stack_bytes: u64, flags: u64, control: u64) -> Option<u64> {
    for attempt in 0..64u32 {
        let id = spawn_raw(entry(), ARG_TAG | k as u64, stack_bytes, flags, control, tls_addr(k), 1, 0);
        if id != REFUSED {
            return Some(id);
        }
        AREA.retries.fetch_add(1, Ordering::Relaxed);
        let _ = yield_();
        if attempt % 8 == 7 {
            sleep_ticks(1);
        }
    }
    None
}

/// Join child `k` through its control word. Returns the first `SYS_WAIT`
/// result (`u64::MAX` when the child had already exited and no wait ran).
fn join(k: usize, budget_ms: u64) -> Option<u64> {
    let c = &AREA.control[k];
    let deadline = clock_ms().saturating_add(budget_ms);
    let mut first = u64::MAX;
    loop {
        if c.state.load(Ordering::Acquire) == CONTROL_EXITED {
            return Some(first);
        }
        let rc = wait_word(&c.state as *const AtomicU32 as u64, 0, deadline);
        if first == u64::MAX {
            first = rc;
        }
        if rc != WAIT_WOKEN && rc != WAIT_DIFFERED {
            return if c.state.load(Ordering::Acquire) == CONTROL_EXITED { Some(first) } else { None };
        }
    }
}

/// Wait, yielding, until `flag` is 1.
fn await_flag(flag: &AtomicU32, budget_ms: u64) -> bool {
    let deadline = clock_ms().saturating_add(budget_ms);
    loop {
        if flag.load(Ordering::Acquire) == 1 {
            return true;
        }
        if clock_ms() > deadline {
            return false;
        }
        let _ = yield_();
    }
}

/// The checks on an exited joinable child `k` whose spawn returned `id`:
/// the kernel's record (exited, code, id, stack top) and the child's own
/// witness over the same id and stack top.
fn verify_exited(k: usize, id: u64, code: i64) -> bool {
    let c = &AREA.control[k];
    let top = c.stack_top.load(Ordering::Relaxed);
    c.state.load(Ordering::Acquire) == CONTROL_EXITED
        && c.code.load(Ordering::Relaxed) == code as u64
        && c.tid.load(Ordering::Relaxed) == id
        && AREA.fail[k].load(Ordering::Relaxed) == 0
        && AREA.rsp[k].load(Ordering::Relaxed) == top
        && AREA.witness[k].load(Ordering::Acquire) == mix(AREA.nonce.load(Ordering::Relaxed), id, top)
}

/// The checks on a child `k` that is still running (it set `started`).
fn verify_started(k: usize, id: u64) -> bool {
    let rsp = AREA.rsp[k].load(Ordering::Relaxed);
    AREA.fail[k].load(Ordering::Relaxed) == 0
        && rsp != 0
        && AREA.witness[k].load(Ordering::Acquire) == mix(AREA.nonce.load(Ordering::Relaxed), id, rsp)
}

fn install_parent_tls() -> u64 {
    AREA.parent_tls.words[0].store(PARENT_TLS, Ordering::Release);
    if set_tls(&AREA.parent_tls as *const Tls as u64) != 0 {
        fail(1);
    }
    if fs0() != PARENT_TLS {
        fail(2);
    }
    let me = thread_self();
    if me == REFUSED || tid_of(me) != 1 {
        fail(3);
    }
    me
}

fn user_line(mode: u64) -> Line {
    let mut line = Line::new();
    line.s("STAGEE6_USER mode=").s(mode_name(mode));
    line.kv("nonce", AREA.nonce.load(Ordering::Relaxed));
    line
}

// ---- The child side -------------------------------------------------------

/// What every child proves first. Returns its id, or the failed check.
fn child_common(k: usize, gprs_or: u64, entry_rsp: u64) -> Result<u64, u32> {
    if gprs_or != 0 {
        return Err(1);
    }
    if entry_rsp % 16 != 0 {
        return Err(2);
    }
    AREA.rsp[k].store(entry_rsp, Ordering::Relaxed);
    if fs0() != CHILD_TLS | k as u64 {
        return Err(3);
    }
    let me = thread_self();
    if me == REFUSED || !(2..=8).contains(&tid_of(me)) {
        return Err(4);
    }
    if set_tls(tls2_addr(k)) != 0 {
        return Err(5);
    }
    if fs0() != CHILD_TLS2 | k as u64 {
        return Err(6);
    }
    let nonce = AREA.nonce.load(Ordering::Relaxed);
    let witness = mix(nonce, me, entry_rsp);
    AREA.witness[k].store(witness, Ordering::Release);
    let mut line = Line::new();
    line.s("STAGEE6_CHILD mode=").s(mode_name(AREA.mode.load(Ordering::Relaxed)));
    line.kv("nonce", nonce).kv("slot", k as u64).kv("tid", me).kv("rsp", entry_rsp).kv("witness", witness);
    line.emit();
    Ok(me)
}

fn cpuid_apic() -> u64 {
    // SAFETY: CPUID leaf 1 is unprivileged and available on every x86-64 CPU.
    #[allow(unused_unsafe)]
    let r = unsafe { core::arch::x86_64::__cpuid(1) };
    u64::from(r.ebx >> 24)
}

#[no_mangle]
extern "C" fn thread_smoke_child(arg: u64, gprs_or: u64, entry_rsp: u64) -> i64 {
    if arg == HOSTILE_ARG {
        // A refused spawn ran after all.
        AREA.hostile_ran.store(1, Ordering::Release);
        return FAIL_BASE | 15;
    }
    if arg & !0xF != ARG_TAG {
        return FAIL_BASE | 14;
    }
    let k = (arg & 0xF) as usize;
    if k == 0 || k >= SLOTS {
        return FAIL_BASE | 14;
    }
    if let Err(check) = child_common(k, gprs_or, entry_rsp) {
        AREA.fail[k].store(check, Ordering::Release);
        return FAIL_BASE | check as i64;
    }
    match AREA.mode.load(Ordering::Relaxed) {
        MODE_BASIC => {
            if k == 2 {
                // Long enough that the parent is parked in SYS_WAIT first.
                sleep_ticks(1000);
            }
            CHILD_CODE
        }
        MODE_DETACHED | MODE_MAIN_FIRST => {
            AREA.started[k].store(1, Ordering::Release);
            if !await_flag(&AREA.main_leaving, 20_000) {
                return FAIL_BASE | 7;
            }
            // Let the main thread's exit complete before this one leaves,
            // so this thread is the last one and its code is the process's.
            sleep_ticks(500);
            if AREA.mode.load(Ordering::Relaxed) == MODE_DETACHED {
                EXIT_DETACHED
            } else {
                EXIT_MAIN_FIRST
            }
        }
        // The hostile case's one real child, spawned after the four refusals.
        MODE_CHURN | MODE_HOSTILE => CHILD_CODE,
        MODE_TLS_SMP => {
            let bsp = AREA.bsp_apic.load(Ordering::Relaxed);
            let deadline = clock_ms().saturating_add(3000);
            let mut rounds = 0u32;
            loop {
                let apic = cpuid_apic();
                if fs0() != CHILD_TLS2 | k as u64 {
                    AREA.fail[k].store(8, Ordering::Release);
                    return FAIL_BASE | 8;
                }
                if apic != bsp {
                    AREA.saw_ap.store(1, Ordering::Release);
                }
                if apic < 64 {
                    AREA.apic_mask.fetch_or(1u64 << apic, Ordering::AcqRel);
                }
                rounds += 1;
                let _ = yield_();
                if rounds >= 16 && (AREA.saw_ap.load(Ordering::Acquire) != 0 || clock_ms() > deadline) {
                    break;
                }
            }
            // Stay present until the parent releases both siblings, so the
            // kernel battery reads each one's dispatch record before exit.
            AREA.started[k].store(1, Ordering::Release);
            if !await_flag(&AREA.release, 30_000) {
                return FAIL_BASE | 9;
            }
            CHILD_CODE
        }
        MODE_SLEEP_KILL => {
            AREA.started[k].store(1, Ordering::Release);
            loop {
                sleep_ticks(50_000);
            }
        }
        MODE_EVICT => {
            AREA.started[k].store(1, Ordering::Release);
            if !await_flag(&AREA.release, 20_000) {
                return FAIL_BASE | 9;
            }
            CHILD_CODE
        }
        _ => FAIL_BASE | 14,
    }
}

// ---- The parent side ------------------------------------------------------

fn run_basic() -> i64 {
    let me = install_parent_tls();
    // 1a: spawn, join, check the record and the witness.
    prep(1);
    let Some(c1) = spawn_retry(1, 0, 0, control_addr(1)) else { fail(4) };
    if join(1, 20_000).is_none() {
        fail(5);
    }
    if !verify_exited(1, c1, CHILD_CODE) {
        fail(6);
    }
    if fs0() != PARENT_TLS || thread_self() != me {
        fail(7);
    }
    // 1b: the child sleeps, so the parent parks in SYS_WAIT and the exit's
    // wake of the control word is what ends the wait.
    prep(2);
    let Some(c2) = spawn_retry(2, 0, 0, control_addr(2)) else { fail(8) };
    let Some(wait2) = join(2, 20_000) else { fail(9) };
    if wait2 != WAIT_WOKEN {
        fail(10);
    }
    if !verify_exited(2, c2, CHILD_CODE) {
        fail(11);
    }
    if me == c1 || me == c2 || c1 == c2 || fs0() != PARENT_TLS {
        fail(12);
    }
    let mut line = user_line(MODE_BASIC);
    line.kv("parent", me).kv("child1", c1).kv("child2", c2);
    line.kv("rsp1", AREA.rsp[1].load(Ordering::Relaxed)).kv("rsp2", AREA.rsp[2].load(Ordering::Relaxed));
    line.kv("witness1", AREA.witness[1].load(Ordering::Relaxed)).kv("witness2", AREA.witness[2].load(Ordering::Relaxed));
    line.kv("wait2", wait2);
    line.s(" tls_intact=1 self_distinct=1");
    line.emit();
    EXIT_BASIC
}

/// `detached` and `main_first`: the main thread leaves first with a
/// thread exit, and the child's code becomes the process's.
fn run_main_leaves(mode: u64) -> i64 {
    let detached = mode == MODE_DETACHED;
    prep(1);
    let (flags, control) = if detached { (FLAG_DETACHED, 0) } else { (0, control_addr(1)) };
    let Some(c1) = spawn_retry(1, 0, flags, control) else { fail(4) };
    if !await_flag(&AREA.started[1], 20_000) {
        fail(5);
    }
    if !verify_started(1, c1) {
        fail(6);
    }
    let mut line = user_line(mode);
    line.kv("child1", c1).kv("rsp1", AREA.rsp[1].load(Ordering::Relaxed));
    line.kv("witness1", AREA.witness[1].load(Ordering::Relaxed));
    line.s(" main_leaves=1");
    line.emit();
    AREA.main_leaving.store(1, Ordering::Release);
    thread_exit(if detached { MAIN_LEAVES_DETACHED } else { MAIN_LEAVES_FIRST })
}

fn run_churn() -> i64 {
    let mut ids = [0u64; 4];
    for cycle in 0..ids.len() {
        prep(1);
        let Some(id) = spawn_retry(1, 0, 0, control_addr(1)) else { fail(4) };
        if join(1, 20_000).is_none() {
            fail(5);
        }
        if !verify_exited(1, id, CHILD_CODE) {
            fail(6);
        }
        if cycle > 0 && (id >> 32) <= (ids[cycle - 1] >> 32) {
            fail(7);
        }
        ids[cycle] = id;
    }
    let mut line = user_line(MODE_CHURN);
    line.s(" cycles=4");
    line.kv("retries", AREA.retries.load(Ordering::Relaxed));
    line.kv("id1", ids[0]).kv("id2", ids[1]).kv("id3", ids[2]).kv("id4", ids[3]);
    line.kv("witness4", AREA.witness[1].load(Ordering::Relaxed)).kv("rsp4", AREA.rsp[1].load(Ordering::Relaxed));
    line.emit();
    EXIT_CHURN
}

fn run_tls_smp() -> i64 {
    install_parent_tls();
    prep(1);
    prep(2);
    let Some(c1) = spawn_retry(1, 0, 0, control_addr(1)) else { fail(4) };
    let Some(c2) = spawn_retry(2, 0, 0, control_addr(2)) else { fail(5) };
    let deadline = clock_ms().saturating_add(30_000);
    loop {
        if fs0() != PARENT_TLS {
            fail(6);
        }
        let held = AREA.started[1].load(Ordering::Acquire) == 1 && AREA.started[2].load(Ordering::Acquire) == 1;
        if held {
            break;
        }
        if clock_ms() > deadline {
            fail(7);
        }
        let _ = yield_();
    }
    // Both siblings are done and held present; give the kernel battery's
    // scans time to read their dispatch records, then release them.
    sleep_ticks(250);
    AREA.release.store(1, Ordering::Release);
    loop {
        if fs0() != PARENT_TLS {
            fail(6);
        }
        let done = AREA.control[1].state.load(Ordering::Acquire) == CONTROL_EXITED
            && AREA.control[2].state.load(Ordering::Acquire) == CONTROL_EXITED;
        if done {
            break;
        }
        if clock_ms() > deadline {
            fail(7);
        }
        let _ = yield_();
    }
    if join(1, 1000).is_none() || join(2, 1000).is_none() {
        fail(8);
    }
    if !verify_exited(1, c1, CHILD_CODE) || !verify_exited(2, c2, CHILD_CODE) {
        fail(9);
    }
    if AREA.saw_ap.load(Ordering::Acquire) != 1 {
        fail(10);
    }
    let mut line = user_line(MODE_TLS_SMP);
    line.kv("bsp_apic", AREA.bsp_apic.load(Ordering::Relaxed));
    line.s(" saw_ap=1");
    line.kv("child_apic_mask", AREA.apic_mask.load(Ordering::Relaxed));
    line.kv("child1", c1).kv("child2", c2);
    line.kv("rsp1", AREA.rsp[1].load(Ordering::Relaxed)).kv("rsp2", AREA.rsp[2].load(Ordering::Relaxed));
    line.kv("witness1", AREA.witness[1].load(Ordering::Relaxed)).kv("witness2", AREA.witness[2].load(Ordering::Relaxed));
    line.s(" tls_isolated=1 joined=2");
    line.emit();
    EXIT_TLS_SMP
}

fn run_sleep_kill() -> i64 {
    prep(1);
    prep(2);
    let Some(c1) = spawn_retry(1, 0, 0, control_addr(1)) else { fail(4) };
    let Some(c2) = spawn_retry(2, 0, 0, control_addr(2)) else { fail(5) };
    if !await_flag(&AREA.started[1], 20_000) || !await_flag(&AREA.started[2], 20_000) {
        fail(6);
    }
    if !verify_started(1, c1) || !verify_started(2, c2) {
        fail(7);
    }
    let mut line = user_line(MODE_SLEEP_KILL);
    line.kv("child1", c1).kv("child2", c2);
    line.kv("rsp1", AREA.rsp[1].load(Ordering::Relaxed)).kv("rsp2", AREA.rsp[2].load(Ordering::Relaxed));
    line.kv("witness1", AREA.witness[1].load(Ordering::Relaxed)).kv("witness2", AREA.witness[2].load(Ordering::Relaxed));
    line.s(" armed=1");
    line.emit();
    // Every thread now sleeps until the kernel terminates the process.
    for _ in 0..8 {
        sleep_ticks(50_000);
    }
    EXIT_SLEEP_KILL_UNEXPECTED
}

fn run_hostile() -> i64 {
    prep(1);
    let text = entry() & !31;
    // 1: the control word on an executable page.
    let r1 = spawn_raw(entry(), HOSTILE_ARG, 0, 0, text, tls_addr(1), 1, 0);
    // 2: a TLS base on an unmapped page.
    let r2 = spawn_raw(entry(), HOSTILE_ARG, 0, 0, control_addr(1), 0x1_0000, 1, 0);
    // 3: a reserved register (r10) not zero.
    let r3 = spawn_raw(entry(), HOSTILE_ARG, 0, 0, control_addr(1), tls_addr(1), 1, 1);
    // 4: a packet that is not version 1.
    let r4 = spawn_raw(entry(), HOSTILE_ARG, 0, 0, control_addr(1), tls_addr(1), 2, 0);
    for (i, r) in [r1, r2, r3, r4].into_iter().enumerate() {
        if r != REFUSED {
            fail(1 + i as i64);
        }
    }
    sleep_ticks(15);
    if AREA.hostile_ran.load(Ordering::Acquire) != 0 {
        fail(5);
    }
    // The group still works after the refusals.
    let Some(c1) = spawn_retry(1, 0, 0, control_addr(1)) else { fail(6) };
    if join(1, 20_000).is_none() {
        fail(7);
    }
    if !verify_exited(1, c1, CHILD_CODE) {
        fail(8);
    }
    let mut line = user_line(MODE_HOSTILE);
    line.s(" refused=4 canary_zero=1");
    line.kv("child1", c1).kv("rsp1", AREA.rsp[1].load(Ordering::Relaxed));
    line.kv("witness1", AREA.witness[1].load(Ordering::Relaxed));
    line.emit();
    EXIT_HOSTILE
}

/// Six concurrent children with 255-page stacks leave six retired runs of
/// 256 frames (1536, over the 1024-frame quota) when they exit. The next
/// spawn asks for 16 pages, so it cannot reuse one and must evict others
/// before it allocates.
fn run_evict() -> i64 {
    let mut ids = [0u64; SLOTS];
    for (k, id) in ids.iter_mut().enumerate().take(7).skip(1) {
        prep(k);
        let Some(got) = spawn_retry(k, BIG_STACK_BYTES, 0, control_addr(k)) else { fail(1) };
        *id = got;
    }
    for k in 1..7 {
        if !await_flag(&AREA.started[k], 20_000) {
            fail(2);
        }
    }
    AREA.release.store(1, Ordering::Release);
    for (k, &id) in ids.iter().enumerate().take(7).skip(1) {
        if join(k, 20_000).is_none() || !verify_exited(k, id, CHILD_CODE) {
            fail(3);
        }
    }
    // Let every exited child get off its CPU, so its stack is retired.
    sleep_ticks(500);
    prep(7);
    let Some(small) = spawn_retry(7, 0, 0, control_addr(7)) else { fail(4) };
    if join(7, 20_000).is_none() || !verify_exited(7, small, CHILD_CODE) {
        fail(5);
    }
    let mut line = user_line(MODE_EVICT);
    line.s(" big=6 big_pages=255 small_pages=16");
    line.kv("retries", AREA.retries.load(Ordering::Relaxed));
    line.kv("child7", small).kv("rsp7", AREA.rsp[7].load(Ordering::Relaxed));
    line.kv("witness7", AREA.witness[7].load(Ordering::Relaxed));
    line.emit();
    EXIT_EVICT
}

// ---- Entry ----------------------------------------------------------------

/// `argv[i]` as bytes (at most 64), or empty.
fn arg(argc: isize, argv: *const *const u8, i: isize) -> &'static [u8] {
    if i >= argc || argv.is_null() {
        return &[];
    }
    // SAFETY: the kernel builds `argc` NUL-terminated strings and a
    // terminating null pointer in this process's stack before entry.
    unsafe {
        let p = *argv.offset(i);
        if p.is_null() {
            return &[];
        }
        let mut n = 0usize;
        while n < 64 && *p.add(n) != 0 {
            n += 1;
        }
        core::slice::from_raw_parts(p, n)
    }
}

fn parse_hex(s: &[u8]) -> Option<u64> {
    let s = s.strip_prefix(b"0x").unwrap_or(s);
    if s.is_empty() || s.len() > 16 {
        return None;
    }
    let mut v = 0u64;
    for &c in s {
        let d = match c {
            b'0'..=b'9' => c - b'0',
            b'a'..=b'f' => c - b'a' + 10,
            _ => return None,
        };
        v = (v << 4) | u64::from(d);
    }
    Some(v)
}

fn parse_dec(s: &[u8]) -> Option<u64> {
    if s.is_empty() || s.len() > 19 {
        return None;
    }
    let mut v = 0u64;
    for &c in s {
        if !c.is_ascii_digit() {
            return None;
        }
        v = v * 10 + u64::from(c - b'0');
    }
    Some(v)
}

#[no_mangle]
pub extern "C" fn prog_main(argc: isize, argv: *const *const u8) -> isize {
    let mode = match arg(argc, argv, 1) {
        b"basic" => MODE_BASIC,
        b"detached" => MODE_DETACHED,
        b"main_first" => MODE_MAIN_FIRST,
        b"churn" => MODE_CHURN,
        b"tls_smp" => MODE_TLS_SMP,
        b"sleep_kill" => MODE_SLEEP_KILL,
        b"hostile" => MODE_HOSTILE,
        b"evict" => MODE_EVICT,
        _ => fail(13),
    };
    let Some(nonce) = parse_hex(arg(argc, argv, 2)) else { fail(13) };
    AREA.nonce.store(nonce, Ordering::Relaxed);
    AREA.mode.store(mode, Ordering::Relaxed);
    if mode == MODE_TLS_SMP {
        let Some(bsp) = parse_dec(arg(argc, argv, 3)) else { fail(13) };
        AREA.bsp_apic.store(bsp, Ordering::Relaxed);
    }
    core::sync::atomic::fence(Ordering::SeqCst);
    let code = match mode {
        MODE_BASIC => run_basic(),
        MODE_DETACHED | MODE_MAIN_FIRST => run_main_leaves(mode),
        MODE_CHURN => run_churn(),
        MODE_TLS_SMP => run_tls_smp(),
        MODE_SLEEP_KILL => run_sleep_kill(),
        MODE_HOSTILE => run_hostile(),
        _ => run_evict(),
    };
    code as isize
}
