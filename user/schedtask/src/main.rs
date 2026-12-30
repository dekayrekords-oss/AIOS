#![no_std]
#![no_main]

//! Agent 1 §2 phase-1 scheduler exercise program.
//!
//! One binary, several modes, because every mode is a *behaviour* the
//! scheduler has to handle rather than a separate program the loader has to
//! know about:
//!
//! | mode    | argv                              | what it exercises          |
//! |---------|-----------------------------------|----------------------------|
//! | `yield` | `N [every] [tag]`                 | voluntary round-robin      |
//! | `hog`   | `N [tag]`                         | a task that never yields   |
//! | `hogp`  | `TARGET [round_budget] [tag]`     | never yields until it has  |
//! |         |                                   | really been preempted N    |
//! |         |                                   | times (counter-driven)     |
//! | `sleep` | `TICKS [tag]`                     | the sleep queue            |
//! | `copy`  | `N LEN [tag]`                     | N round trips across the   |
//! |         |                                   | user-memory boundary       |
//! | `send`  | `PORT MSG`                        | the IPC wake path          |
//! | `recv`  | `PORT EXPECT`                     | blocking IPC receive       |
//! | `state` | `N [tag]`                         | user state across a switch |
//! | `portflood` | `N [tag]`                     | the port-creation quota    |
//! | `probe` | `TARGET [spin] [rounds]`          | registers + flags across a |
//! |         |                                   | preemption (see below)     |
//!
//! # The `probe` mode
//!
//! Everything else here asks "did the scheduler do the right thing". `probe`
//! asks the harder question: *did the CPU state survive it*. It spins with a
//! distinct sentinel in all fifteen general-purpose registers and a
//! deliberately awkward RFLAGS, waits until the kernel has actually taken the
//! CPU from it a requested number of times, and only then checks the
//! registers, the Direction Flag and the three flag bits Ring 3 must not be
//! able to widen itself with.
//!
//! Two details make it a proof rather than a hope:
//!
//! * it waits on the kernel's own preemption counter (`SYS_SCHED_INFO`) rather
//!   than on elapsed time, so "it ran for a while" is never mistaken for "it
//!   was preempted";
//! * it sets DF for the whole of the sentinel window and tries to raise
//!   IOPL/NT/RF with `popfq` before spinning, so an interrupt that lands in
//!   the window is taken with the most state the CPU allows Ring 3 to hold.
//!
//! Exit codes: 0 = the mode completed and every check held, 1 = a kernel
//! return value was wrong, 2..5 = a user-state check failed (`state` mode),
//! 6..9 = a `probe` mode check failed, 2 = unknown mode.

use userlib::{
    clock_ms, exit, file_create, file_open, file_read, file_seek, file_stat, file_write, getpid,
    handle_close, ipc_last_sender, ipc_recv, ipc_recv_deadline, ipc_send, out, out_dec, out_hex,
    shm_map, shm_unmap, sleep_ticks, syscall, yield_, RecvOutcome, SeekFrom, SHM_PROT_RW,
    SYS_FILE_READ, SYS_FILE_WRITE,
};

const STRESS_MSG_BYTES: usize = 8;

/// `probe_spin` result: everything held.
const PROBE_OK: u64 = 0;
/// A general-purpose register lost its sentinel.
const PROBE_GPR: u64 = 1;
/// The Direction Flag did not survive.
const PROBE_DF: u64 = 2;
/// A privileged flag bit (IOPL / NT / RF) came back set.
const PROBE_PRIV_FLAGS: u64 = 3;
/// The preemption target was not reached in the round budget.
const PROBE_TIMEOUT: u64 = 4;
/// Ring 3 managed to raise its own IOPL.
const PROBE_IOPL_ESCAPE: u64 = 5;
/// A syscall's return value was lost across a preemption at the syscall exit.
const PROBE_RETVAL: u64 = 6;
/// A segment selector changed, or was not a Ring 3 selector to begin with.
const PROBE_SEGMENTS: u64 = 7;

/// Where in the results array `probe_spin` puts each number.
const OUT_DETAIL: usize = 0;
const OUT_FLAGS_BEFORE: usize = 1;
const OUT_FLAGS_AFTER: usize = 2;
const OUT_ROUNDS: usize = 3;
const OUT_LEN: usize = 4;

extern "C" {
    /// See the `global_asm!` at the bottom of this file:
    /// `(target, max_rounds, spin_iters, expected_pid, out) -> code`.
    ///
    /// `out` is the caller's `[u64; OUT_LEN]`, filled in on every path, even
    /// the successful one. It is a caller-provided buffer rather than a static
    /// because this image's data and bss are mapped without the write bit (the
    /// loader maps text and data together and lets "executable" win), so a
    /// `static mut` here faults on first touch.
    fn probe_spin(
        target: u64,
        max_rounds: u64,
        spin_iters: u64,
        expected_pid: u64,
        out: *mut u64,
    ) -> u64;
}

/// `SYS_GETPID`, called from inside `probe_spin`.
///
/// A pid is a value the caller knows in advance, which is what makes it usable
/// as a canary: if a preemption lands at the syscall exit, the return value in
/// RAX is the one thing a switch could lose, and the probe can tell.
#[no_mangle]
pub extern "C" fn probe_getpid() -> u64 {
    getpid() as u64
}

/// This thread's preemption count, called from inside `probe_spin`.
#[no_mangle]
pub extern "C" fn probe_preemptions() -> u64 {
    userlib::preemptions()
}

/// The executor's one operation target: a fixed 32-byte record. Fixed size is
/// what makes the operation exactly reversible: create-existing overwrites
/// from byte 0 and never shrinks, so a same-length rewrite replaces it fully.
const CFG_PATH: &[u8] = b"/wdata/AGENT.CFG";
const JRN_PATH: &[u8] = b"/wdata/AGENT.JRN";

fn read_cfg() -> [u8; 32] {
    let mut v = [b' '; 32];
    if let Some(h) = file_open(CFG_PATH) {
        let mut tmp = [0u8; 32];
        if let Some(32) = file_read(h, &mut tmp) {
            v = tmp;
        }
        let _ = handle_close(h);
    }
    v
}

/// Write the record and require the flush (close) to be confirmed.
fn write_cfg(v: &[u8; 32]) -> bool {
    match file_create(CFG_PATH) {
        Some(h) => {
            let wrote = file_write(h, v) == Some(32);
            handle_close(h) && wrote
        }
        None => false,
    }
}

/// The journal record's fixed length: 32 bytes of previous value, a 4-byte
/// little-endian digest of the new value, and a 1-byte state, padded to 40.
const JRN_LEN: usize = 40;

/// What a journal write actually achieved.
///
/// This is a distinct type rather than a `bool` because the failure modes lead
/// to different recovery consequences and the console should name the one that
/// happened. It exists at all because the previous version of `journal_write`
/// discarded both the `file_write` and the `handle_close` result, so a record
/// that never reached the medium was indistinguishable from one that did --
/// and `broker_recover` then reported a clean recovery over it.
///
/// ## What each outcome means for durability
///
/// `Durable` is the only outcome a caller may build a durability claim on, and
/// it now means what it says: `handle_close` returns `true` only when the
/// filesystem's flush reached the **device** and the device acknowledged a
/// completed flush. Before this milestone nothing in the tree could establish
/// that, so `Durable` meant "the sector writes were device-acknowledged".
///
/// `FlushUnconfirmed` is the honest answer both when the flush failed *and*
/// when the device has no flush at all. The two are collapsed here because
/// `SYS_HANDLE_CLOSE` returns a single bit (`userlib::handle_close` is a
/// `bool`); the distinction exists one layer down
/// (`aios_fatfs` returns `VfsError::Unsupported` for the second,
/// `kernel::fileio::CloseOutcome` keeps them apart, and `filecmd` renders
/// them differently). It does not need to exist here: **both mean "do not
/// treat this record as reliable"**, which is the only decision this caller
/// makes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum JournalOutcome {
    /// All 40 bytes were accepted and the device confirmed a completed flush.
    Durable,
    /// `file_create` refused: nothing was written and nothing is pending.
    NoFile,
    /// Fewer than 40 bytes were accepted. A partial record is worse than none:
    /// recovery would read a truncated previous value and restore garbage.
    ShortWrite,
    /// The bytes were accepted but the flush was not confirmed, so they may not
    /// have reached stable media -- or the device cannot flush at all.
    FlushUnconfirmed,
}

impl JournalOutcome {
    /// Whether the record may be relied on for recovery.
    fn is_durable(self) -> bool {
        matches!(self, JournalOutcome::Durable)
    }

    /// A word for the console. Never the empty string: a failure must always
    /// be nameable in the log that a reader will actually see.
    fn label(self) -> &'static str {
        match self {
            JournalOutcome::Durable => "durable",
            JournalOutcome::NoFile => "create-refused",
            JournalOutcome::ShortWrite => "short-write",
            JournalOutcome::FlushUnconfirmed => "flush-unconfirmed",
        }
    }
}

/// Named protocol boundaries an interruption can be staged at.
///
/// These are **logical states**, not timings. Each is a point in the commit
/// protocol where the medium can hold a materially different set of facts, so
/// interrupting at one tests a *state* rather than a moment -- which is the
/// only kind of interruption experiment that is reproducible.
///
/// ## What a stop here does and does not model
///
/// A stop truncates **this process'** device-visible request stream at the
/// boundary: nothing further is issued by it, so the device sees exactly the
/// requests already sent and no others. It does **not** model power loss: the
/// device's own volatile cache is untouched, QEMU's host-side cache is
/// untouched, and no evidence gathered this way says anything about a real power
/// cut.
///
/// It also does not, on its own, keep the boundary's barrier unissued -- an
/// orderly stop lets the kernel's reap-time close flush the abandoned handle,
/// which is why there are two regimes ([`Stops`], [`boundary_mark`]). Read the
/// regime table there before treating any boundary as "the barrier did not
/// happen".
///
/// The discriminants are part of the contract: `STOP_AT=<n>` / `HANG_AT=<n>`
/// name a boundary by number, so boundaries are only ever appended, never
/// renumbered.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Boundary {
    /// Do not stop: run the protocol to completion.
    None = 0,
    /// **(a)** The pending record's 40 bytes were issued; no barrier has
    /// confirmed them, so the record may or may not be on the medium.
    ///
    /// The uncertainty is only reachable under the abrupt regime: an orderly
    /// stop flushes the record at reap time, which collapses this state onto
    /// (b)'s medium by a different route.
    PrepareIssued = 1,
    /// **(b)** The pending record is durable; the mutation has not been issued.
    PrepareConfirmed = 2,
    /// **(c)** The mutation is complete; the finalize's barrier has confirmed
    /// nothing. The medium holds either the pending record or the finalize.
    MutateConfirmed = 3,
    /// **(d)** Both barriers confirmed: the operation is complete.
    Complete = 4,
    /// **(e)** Recovery staged its restore and its finalize; its barrier has
    /// confirmed neither.
    RecoveryIssued = 5,
}

impl Boundary {
    /// Parse `STOP_AT`. An unrecognised value means "do not stop" rather than
    /// an error: the argument is an experiment selector, and a typo must not
    /// turn an interruption experiment into a failure of the protocol.
    fn from_arg(v: u64) -> Self {
        match v {
            1 => Boundary::PrepareIssued,
            2 => Boundary::PrepareConfirmed,
            3 => Boundary::MutateConfirmed,
            4 => Boundary::Complete,
            5 => Boundary::RecoveryIssued,
            _ => Boundary::None,
        }
    }

    /// The contract name, as it appears in the serial marker.
    fn name(self) -> &'static str {
        match self {
            Boundary::None => "none",
            Boundary::PrepareIssued => "prepare-issued",
            Boundary::PrepareConfirmed => "prepare-confirmed",
            Boundary::MutateConfirmed => "mutate-confirmed",
            Boundary::Complete => "complete",
            Boundary::RecoveryIssued => "recovery-issued",
        }
    }
}

/// The two interruption regimes, as selected on the command line.
///
/// They are **not** two spellings of one experiment. They differ in whether the
/// kernel gets a chance to close the handles the interrupted process left open,
/// and that difference decides whether the barrier the boundary is *defined* to
/// be missing is issued anyway. See [`boundary_mark`].
#[derive(Clone, Copy)]
struct Stops {
    /// `STOP_AT`: the process exits at this boundary, the parent reaps it.
    orderly: Boundary,
    /// `HANG_AT`: the process never returns at this boundary; the host must
    /// terminate the machine.
    abrupt: Boundary,
}

/// Emit a boundary marker, and stop here if this is a selected boundary.
///
/// The marker is printed **before** any stop, and is printed for boundaries that
/// are merely passed through as well. That ordering is deliberate: a host that
/// watches the serial log learns which logical states were *reached* even when
/// the run stops earlier than expected, so a missing marker is evidence about
/// progress rather than an ambiguous absence.
///
/// # Why a stop must be terminal
///
/// This function does not return a flag for the caller to act on. Both stops end
/// the process here. That is not a style choice: every call site has a failure
/// path below it -- `broker`'s `Status::Failed` reply, `broker_recover`'s
/// `return 1` -- and an interruption that fell through into one of those would
/// be reported as a *protocol failure*, which is a different and false claim.
/// Exit code `4` sits outside the protocol's `0..=3`, so a host can tell "the
/// experiment stopped here" apart from "the protocol failed".
///
/// # What each regime does and does not establish
///
/// The two regimes leave the medium in genuinely different states, because
/// `exit` makes the process a zombie and `proc::reap` closes every `File` handle
/// the dead process still names -- and for a file handle that close *is* a
/// flush (`kernel/src/fileio.rs::close` -> `aios_fatfs::FatFilesystem::close` ->
/// `self.vol.flush()`, with the result logged at `kernel/src/proc.rs` and
/// discarded). So:
///
/// | regime | how it stops | is the omitted barrier issued anyway? |
/// |---|---|---|
/// | orderly (`STOP_AT`) | `exit(4)`; the parent reaps | **yes**, by teardown, and nobody sees the result |
/// | abrupt (`HANG_AT`) | never returns; the host kills the VM | **no** -- the thread is never dead, so `reap` never runs |
///
/// Two consequences follow, and both are load-bearing for the contract:
///
/// * An orderly stop is **weaker than it looks**. At boundaries (a) and (e) the
///   record the protocol had not yet confirmed usually ends up durable after
///   all, because teardown flushed it. The medium then matches the *next*
///   boundary's, and the uncertainty the boundary names was never exercised.
///   Only the abrupt regime leaves that uncertainty in place.
/// * Even the abrupt regime is not a power cut. It truncates this process'
///   device-visible request stream at the boundary and nothing else: the
///   device's own volatile cache and QEMU's host-side cache are untouched, so
///   nothing here is evidence about physical power loss. The three classes --
///   model, transport, and real power loss -- stay separate.
///
/// `docs/WORKBUDDY_DEVICE_INTERRUPTION_CONTRACT_20260926.md` is the contract
/// these comments implement.
fn boundary_mark(here: Boundary, stops: Stops) {
    if here == Boundary::None {
        return;
    }
    out("journal.boundary: ");
    out(here.name());
    out("\n");
    if here == stops.orderly {
        out("journal.boundary: STOP ");
        out(here.name());
        out("\n");
        exit(4);
    }
    if here == stops.abrupt {
        out("journal.boundary: HANG ");
        out(here.name());
        out("\n");
        // The handle opened by `journal_write` is deliberately still open, and
        // stays open: this process never dies, so `proc::reap` never closes it
        // and the omitted barrier is never issued from teardown either. Yielding
        // rather than spinning keeps the guest quiet so the host's kill is the
        // only thing that ends the run; which of the two is used is not part of
        // the contract, because either way this process issues nothing further.
        loop {
            yield_();
        }
    }
}

/// Write-ahead journal: previous record, new digest, state (1 = pending).
///
/// Returns what actually happened rather than nothing. Every caller must
/// consume it: the whole point of a write-ahead record is that a mutation is
/// only safe if the record is known to be on the medium.
///
/// ## The barrier this call *is*
///
/// `journal_write` is where both of the protocol's durability barriers live,
/// because it is the only thing that writes a record and then closes it:
///
/// - the **prepare** call (`state = 1`) carries **BARRIER 1**: nothing may
///   mutate the configuration until this returns `Durable`, so that any
///   mutation which lands can still be rolled back;
/// - the **finalize** call (`state = 0`) carries **BARRIER 2**: the
///   acknowledgement may not go out until this returns `Durable`, so a later
///   boot cannot roll back a mutation the caller was told had succeeded.
///
/// ## The in-place hazard, stated correctly
///
/// Both records are 40 bytes at offset 0 of the **same** sector, so the
/// finalize overwrites the prepare rather than adding a second record. A
/// failed BARRIER 2 therefore does **not** imply "the pending record is still
/// there" -- the finalize bytes may already have landed, leaving a tombstone
/// where the pending record was. Both reachable media are safe, but they are
/// safe for one reason only: this function returns `FlushUnconfirmed`, the
/// caller withholds the acknowledgement, and so neither outcome contradicts
/// anything the caller was told. (Modelled and enumerated in
/// `tools/cache-model/src/journal.rs`,
/// `a_failed_finalize_barrier_does_not_guarantee_the_pending_record_survives`.)
///
/// The 40-byte layout and the `0`/`1` state values are unchanged, so an image
/// written by the old code is read correctly by this one and vice versa.
///
/// ## Where an interruption can be staged
///
/// `issued_at` names the boundary this record's own barrier guards, and `stops`
/// says which regime, if any, acts on it. `handle_close` below *is* the flush,
/// so a stop placed immediately before it is exactly "the bytes were issued and
/// nothing has confirmed them" -- the state in which the record may or may not
/// be on the medium. The handle is left open on purpose, and under the abrupt
/// regime it stays open, because the process never dies to have it closed.
///
/// A stop here returns nothing: it does not come back. `boundary_mark` says why,
/// and which of the two regimes actually leaves the barrier unissued.
fn journal_write(
    old: &[u8; 32],
    new_digest: u32,
    state: u8,
    issued_at: Boundary,
    stops: Stops,
) -> JournalOutcome {
    let mut j = [0u8; JRN_LEN];
    j[..32].copy_from_slice(old);
    j[32..36].copy_from_slice(&new_digest.to_le_bytes());
    j[36] = state;
    let handle = match file_create(JRN_PATH) {
        Some(h) => h,
        None => return JournalOutcome::NoFile,
    };
    // Loop rather than assume one call accepts the whole record: `write_cfg`
    // and `write_until_full` both loop for the same reason, and a short write
    // here would leave a truncated record that recovery would misread.
    let mut total = 0usize;
    while total < JRN_LEN {
        match file_write(handle, &j[total..]) {
            Some(0) => break, // no progress; stop instead of spinning
            Some(n) => total += n,
            None => break,
        }
    }
    boundary_mark(issued_at, stops);
    let flushed = handle_close(handle);
    if total != JRN_LEN {
        return JournalOutcome::ShortWrite;
    }
    if !flushed {
        return JournalOutcome::FlushUnconfirmed;
    }
    JournalOutcome::Durable
}

/// Parse `argv[index]` as decimal (`default` when absent or malformed).
fn arg_u64(argv: *const *const u8, index: isize, default: u64) -> u64 {
    if argv.is_null() {
        return default;
    }
    // SAFETY: the kernel builds a NUL-terminated argv array inside the
    // process stack before entering the image.
    let p = unsafe { *argv.offset(index) };
    if p.is_null() {
        return default;
    }
    let mut v = 0u64;
    let mut i = 0usize;
    loop {
        // SAFETY: argv strings are NUL-terminated; the loop stops at the NUL.
        let b = unsafe { *p.add(i) };
        if b == 0 {
            break;
        }
        if !b.is_ascii_digit() {
            return default;
        }
        v = v.saturating_mul(10).saturating_add((b - b'0') as u64);
        i += 1;
        if i > 19 {
            break;
        }
    }
    v
}

/// `argv[index]` as a string (`""` when absent).
fn arg_str(argv: *const *const u8, index: isize) -> &'static str {
    if argv.is_null() {
        return "";
    }
    // SAFETY: the kernel builds a NUL-terminated argv array inside the
    // process stack; the strings are inside the image's own stack region and
    // outlive this program.
    let p = unsafe { *argv.offset(index) };
    if p.is_null() {
        return "";
    }
    let mut len = 0usize;
    // SAFETY: argv strings are NUL-terminated; the loop stops at the NUL.
    while unsafe { *p.add(len) } != 0 {
        len += 1;
    }
    // SAFETY: `p` is non-null, NUL-terminated and lives in this process.
    unsafe { core::str::from_utf8_unchecked(core::slice::from_raw_parts(p, len)) }
}

/// The current stack pointer, to prove it survives a context switch.
fn read_rsp() -> u64 {
    let v: u64;
    // SAFETY: `lea` of RSP has no memory effect and changes no register but
    // the named output.
    unsafe { core::arch::asm!("lea {}, [rsp]", out(reg) v, options(nomem, nostack)) };
    v
}

const STREAM_CHUNK: usize = 64 * 1024;

fn stream_byte(i: usize) -> u8 {
    (i.wrapping_mul(31).wrapping_add(i >> 8).wrapping_add(0x5a) & 0xff) as u8
}

fn crc32_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    for (i, slot) in table.iter_mut().enumerate() {
        let mut c = i as u32;
        for _ in 0..8 {
            let mask = 0u32.wrapping_sub(c & 1);
            c = (c >> 1) ^ (0xedb8_8320 & mask);
        }
        *slot = c;
    }
    table
}

fn crc32_update(table: &[u32; 256], mut crc: u32, bytes: &[u8]) -> u32 {
    for &byte in bytes {
        crc = (crc >> 8) ^ table[((crc ^ u32::from(byte)) & 0xff) as usize];
    }
    crc
}

/// `file_stream PATH LEN CRC32 TAG` -- M2-3's Ring-3 proof: stat a multi-MiB
/// fixture, reject bad buffers/offsets, seek to a nonzero page and verify its
/// bytes, then stream the whole file in 64 KiB syscall chunks and check CRC-32.
fn run_file_stream(argv: *const *const u8) -> isize {
    let path = arg_str(argv, 2).as_bytes();
    let expect_len = arg_u64(argv, 3, 0) as usize;
    let expect_crc = arg_u64(argv, 4, 0) as u32;
    let tag = arg_str(argv, 5);
    let handle = match file_open(path) {
        Some(h) => h,
        None => {
            out(tag);
            out(": file_stream open failed\n");
            return 1;
        }
    };

    if file_stat(handle) != Some(expect_len as u64) {
        out(tag);
        out(": file_stream stat mismatch\n");
        handle_close(handle);
        return 1;
    }

    // Raw syscalls let the guest pass pointers no safe Rust slice can express.
    // Both must be refused before the file cursor moves.
    let bad_null = syscall(SYS_FILE_READ, handle, 0x1000, 16) == u64::MAX;
    let bad_kernel = syscall(SYS_FILE_READ, handle, 0xffff_8000_0000_0000, 16) == u64::MAX;
    let bad_whence = syscall(userlib::SYS_FILE_SEEK, handle, 0, 3) == u64::MAX;
    if !bad_null || !bad_kernel || !bad_whence {
        out(tag);
        out(": file_stream bad range/anchor accepted\n");
        handle_close(handle);
        return 1;
    }

    if file_seek(handle, SeekFrom::Start(4096)) != Some(4096) {
        out(tag);
        out(": file_stream seek(4096) failed\n");
        handle_close(handle);
        return 1;
    }
    let mut sample = [0u8; 8192];
    if file_read(handle, &mut sample) != Some(sample.len()) {
        out(tag);
        out(": file_stream seek sample read failed\n");
        handle_close(handle);
        return 1;
    }
    let sample_ok = sample
        .iter()
        .enumerate()
        .all(|(i, byte)| *byte == stream_byte(4096 + i));
    let invalid_relative =
        file_seek(handle, SeekFrom::Current(-(4096 + sample.len() as i64 + 1))).is_none();
    let invalid_start = file_seek(handle, SeekFrom::Start(u64::MAX)).is_none();
    let cursor_unchanged =
        file_seek(handle, SeekFrom::Current(0)) == Some(4096 + sample.len() as u64);
    if !sample_ok || !invalid_relative || !invalid_start || !cursor_unchanged {
        out(tag);
        out(": file_stream seek/bounds checks failed\n");
        handle_close(handle);
        return 1;
    }

    let past_eof = expect_len as u64 + 4096;
    if file_seek(handle, SeekFrom::Start(past_eof)) != Some(past_eof) {
        out(tag);
        out(": file_stream past-EOF seek failed\n");
        handle_close(handle);
        return 1;
    }
    let mut eof = [0u8; 1];
    if file_read(handle, &mut eof) != Some(0) || file_seek(handle, SeekFrom::Start(0)) != Some(0) {
        out(tag);
        out(": file_stream EOF/rewind failed\n");
        handle_close(handle);
        return 1;
    }

    let table = crc32_table();
    let mut crc = u32::MAX;
    let mut buf = [0u8; STREAM_CHUNK];
    let mut total = 0usize;
    let mut reads = 0u64;
    let mut max_read = 0usize;
    while total < expect_len {
        let want = core::cmp::min(STREAM_CHUNK, expect_len - total);
        match file_read(handle, &mut buf[..want]) {
            Some(0) => {
                out(tag);
                out(": file_stream early EOF at ");
                out_dec(total as u64);
                out("\n");
                handle_close(handle);
                return 1;
            }
            Some(n) if n <= want => {
                crc = crc32_update(&table, crc, &buf[..n]);
                total += n;
                reads += 1;
                max_read = max_read.max(n);
                if total / (1024 * 1024) != (total - n) / (1024 * 1024) {
                    out(tag);
                    out(": file_stream progress bytes=");
                    out_dec(total as u64);
                    out("\n");
                }
            }
            Some(_) | None => {
                out(tag);
                out(": file_stream read failed\n");
                handle_close(handle);
                return 1;
            }
        }
    }
    let eof_again = file_read(handle, &mut eof) == Some(0);
    let closed = handle_close(handle);
    let got_crc = !crc;
    let ok = total == expect_len
        && got_crc == expect_crc
        && eof_again
        && closed
        && max_read == STREAM_CHUNK;

    out(tag);
    if ok {
        out(": file_stream ok len=");
        out_dec(total as u64);
        out(" reads=");
        out_dec(reads);
        out(" max_read=");
        out_dec(max_read as u64);
        out(" crc32=");
        out_hex(got_crc as u64);
        out("\n");
        0
    } else {
        out(": file_stream MISMATCH len=");
        out_dec(total as u64);
        out(" reads=");
        out_dec(reads);
        out(" max_read=");
        out_dec(max_read as u64);
        out(" crc32=");
        out_hex(got_crc as u64);
        out(" expected=");
        out_hex(expect_crc as u64);
        out(" eof_again=");
        out_dec(eof_again as u64);
        out(" closed=");
        out_dec(closed as u64);
        out("\n");
        1
    }
}

#[no_mangle]
pub extern "C" fn prog_main(argc: isize, argv: *const *const u8) -> isize {
    if argc < 2 {
        out("schedtask: usage: schedtask MODE [args...]\n");
        return 2;
    }
    match arg_str(argv, 1) {
        "budget-self" => {
            // Invalid high mask bits must fail before narrowing. Restarting
            // the same reservation must never mint a fresh allowance.
            if userlib::set_budget(4, 1, (1u64 << 32) | 1, 0)
                || userlib::set_budget(4, 1, 1, 1 << 16)
                || !userlib::set_budget(4, 1, 1, 0)
                || userlib::set_budget(4, 2, 1, 0)
                || userlib::set_budget(5, 1, 1, 0)
            {
                return 1;
            }
            for _ in 0..3 {
                if !userlib::set_budget(4, 1, 1, 0) || yield_() != 0 {
                    return 2;
                }
            }
            0
        }
        "budget-capped" => {
            for _ in 0..4096 {
                if userlib::set_budget(4, 1, 1, 0)
                    || userlib::set_budget(4, 4, 1, 0) || yield_() != 0
                {
                    return 1;
                }
            }
            2
        }
        "budget-normal" => {
            for _ in 0..262_144 {
                if yield_() != 0 { return 1; }
            }
            2
        }
        "budget-rt" => {
            if userlib::set_budget(4, 1, 1, 0) { return 1; }
            for _ in 0..8 { sleep_ticks(3); }
            0
        }
        // ── yield: voluntary round-robin ───────────────────────────────────
        // Prints a marker every `every` yields so the serial log shows the two
        // tasks interleaving rather than one finishing before the other starts.
        "yield" => {
            let n = arg_u64(argv, 2, 100);
            let every = arg_u64(argv, 3, 0);
            let tag = arg_str(argv, 4);
            for i in 0..n {
                if every > 0 && i % every == 0 {
                    out(tag);
                    out(" i=");
                    out_dec(i);
                    out(" pid=");
                    out_dec(getpid());
                    out("\n");
                }
                if yield_() != 0 {
                    out(tag);
                    out(": yield returned a non-zero value\n");
                    return 1;
                }
            }
            out(tag);
            out(": done n=");
            out_dec(n);
            out("\n");
            0
        }

        // ── write: the user-copy window ───────────────────────────────────
        // Writes a 256-byte buffer to a file descriptor the kernel validates
        // and copies but never emits (fd 3, not the console), so the run
        // spends its time in `copy_from_user` instead of producing a megabyte
        // of serial output. That makes it the workload a preemption has to
        // survive *inside* a user copy: the kernel is holding a buffer it read
        // from a page table that is not its own.
        // ── heap_pf: armed kernel allocator-lock fault probe ────────────────
        // The kernel arms this exact process/VA. The intended syscall never
        // returns: CPL0 #PF recovery abandons the allocator guard and exits the
        // process with -1. A return means the probe was disarmed or the VA was
        // unexpectedly mapped, so report failure instead of pretending success.
        "heap_pf" => {
            let va = arg_u64(argv, 2, 0x0000_7000_0000_0000);
            // The kernel arms this process/VA only after the child is parked on
            // a granted gate port. A queued "go" then releases the fault after
            // the probe is guaranteed live; without this barrier an AP could
            // run the syscall before the test finishes arming it.
            let gate = arg_u64(argv, 3, 0);
            if gate != 0 {
                let mut msg = [0u8; 8];
                match ipc_recv(gate, &mut msg) {
                    Some(2) if &msg[..2] == b"go" => {}
                    _ => {
                        out("heap_pf: gate recv failed\n");
                        return 1;
                    }
                }
            }
            let ret = userlib::heap_pf_probe(va);
            out("heap_pf: probe returned 0x");
            out_hex(ret);
            out("\n");
            1
        }

        // ── copy: N LEN TAG ───────────────────────────────────────────────
        //
        // N trips of LEN bytes across the user boundary in each direction, with
        // nothing written to the console. The phase that drives this is
        // measuring *where inside a copy a time slice can expire*, which needs
        // the copy to be the expensive part and the serial log to stay
        // readable.
        //
        // This used to be write(3, ..). That reached the copy at all only
        // because the kernel accepted any descriptor, copied the bytes in, and
        // then returned the length it was asked for having thrown them away.
        // An unknown descriptor is a rejected argument now, so the loop does
        // what a real program does to move bytes into a kernel buffer: send
        // them to a port it owns. The queue is 16 deep, so every send is
        // drained on the same iteration - which also turns the round trip into
        // a byte-for-byte check rather than a one-way copy.
        "copy" => {
            let n = arg_u64(argv, 2, 1000);
            let len = arg_u64(argv, 3, 256).min(256).max(1) as usize;
            let tag = arg_str(argv, 4);
            let port = match userlib::ipc_create_port() {
                Some(p) => p,
                None => {
                    out(tag);
                    out(": no port\n");
                    return 2;
                }
            };
            let mut buf = [0x5Au8; 256];
            let mut back = [0u8; 256];
            for i in 0..n {
                buf[0] = (i & 0xFF) as u8;
                if userlib::ipc_send(port, &buf[..len]).is_none() {
                    out(tag);
                    out(": send failed at i=");
                    out_dec(i);
                    out("\n");
                    return 1;
                }
                match userlib::ipc_recv(port, &mut back[..len]) {
                    Some(k) if k == len && back[..len] == buf[..len] => {}
                    other => {
                        out(tag);
                        out(": short or wrong round trip at i=");
                        out_dec(i);
                        out(" got ");
                        out_dec(match other {
                            Some(k) => k as u64,
                            None => 0xFFFF,
                        });
                        out("\n");
                        return 1;
                    }
                }
            }
            out(tag);
            out(": copy ok n=");
            out_dec(n);
            out(" len=");
            out_dec(len as u64);
            out("\n");
            0
        }

        // ── hog: CPU-bound, never yields, never calls the kernel ────────────
        // The point is that it cannot be preempted in phase 1: it holds the CPU
        // until it exits. What the test around it asserts is that the timer and
        // the kernel stay alive while it does.
        "hog" => {
            let n = arg_u64(argv, 2, 1_000_000);
            let mut acc = 0u64;
            for i in 0..n {
                acc = acc.wrapping_add(i).wrapping_mul(6_364_136_223_846_793_005);
            }
            core::hint::black_box(acc);
            0
        }

        // ── hogp: hog until preempted TARGET times ──────────────────────────
        // The iteration-sized `hog` bakes a host-speed assumption into the
        // workload: the same N that spans 20 slices on one TCG host finishes
        // in 4 on a faster one, so a test that says "run the hog for many
        // slices" cannot size it in iterations. This mode sizes the run by
        // the quantity under test instead: it never yields, and exits only
        // once the kernel's own preemption counter (SYS_SCHED_INFO) says it
        // has really been descheduled `target` times. A scheduler that never
        // preempts makes the mode return 3 (inconclusive) when the round
        // budget expires rather than hanging the suite.
        "hogp" => {
            let target = arg_u64(argv, 2, 8);
            let round_budget = arg_u64(argv, 3, 4_000_000);
            let tag = arg_str(argv, 4);
            let mut acc = 0u64;
            let mut rounds = 0u64;
            loop {
                // ~1e6 iterations of pure arithmetic per round: one slice is
                // 50 ticks, and on the reference host a round costs ~0.2 of
                // them, so the counter is polled several times per slice and
                // the exit lands within one round of the target being met.
                for i in 0..1_000_000u64 {
                    acc = acc.wrapping_add(i).wrapping_mul(6_364_136_223_846_793_005);
                }
                rounds += 1;
                if userlib::preemptions() >= target {
                    break;
                }
                if rounds >= round_budget {
                    out(tag);
                    out(": hogp INCONCLUSIVE - only ");
                    out_dec(userlib::preemptions());
                    out(" of ");
                    out_dec(target);
                    out(" preemptions in ");
                    out_dec(rounds);
                    out(" rounds\n");
                    return 3;
                }
            }
            core::hint::black_box(acc);
            0
        }

        // ── sleep: the sleep queue ─────────────────────────────────────────
        "sleep" => {
            let ticks = arg_u64(argv, 2, 100);
            let tag = arg_str(argv, 3);
            out(tag);
            out(": sleeping ticks=");
            out_dec(ticks);
            out(" pid=");
            out_dec(getpid());
            out("\n");
            sleep_ticks(ticks);
            out(tag);
            out(": woke pid=");
            out_dec(getpid());
            out("\n");
            0
        }

        // ── probe: registers and flags across a preemption ────────────────
        "probe" => run_probe(argv),

        // ── fpu_entry / fpu_probe / fpu_noise: Ring-3 SSE/AVX/x87 isolation ─
        "fpu_entry" => run_fpu_entry(argv),
        "fpu_probe" => run_fpu_probe(argv),
        "fpu_noise" => run_fpu_noise(argv),

        // ── send / recv: the IPC block + wake path ─────────────────────────
        "send" => {
            let port = arg_u64(argv, 2, 0);
            let msg = arg_str(argv, 3);
            let tag = arg_str(argv, 4);
            // The argv carries a kernel-announced *port id*. What this process
            // may do with it is a separate question, so resolve it to a handle
            // first: a process with no grant gets `None` here and the mode
            // reports a refusal, rather than sending because it knew a number.
            let handle = match userlib::ipc_lookup(port) {
                Some(h) => h,
                None => {
                    out(tag);
                    out(": REFUSED - holds no handle over port ");
                    out_dec(port);
                    out("\n");
                    // `return`, not a match value: this arm has to end the mode,
                    // and `2` as an expression would just be discarded by the
                    // `match ipc_send(..)` that follows.
                    return 2;
                }
            };
            match ipc_send(handle, msg.as_bytes()) {
                Some(_id) => {
                    out(tag);
                    out(": sent pid=");
                    out_dec(getpid());
                    out("\n");
                    0
                }
                None => {
                    out(tag);
                    out(": send FAILED\n");
                    1
                }
            }
        }
        "recv" => {
            let port = arg_u64(argv, 2, 0);
            let want = arg_str(argv, 3);
            let tag = arg_str(argv, 4);
            // Same rule as `send`: the id is a name, the handle is the
            // authority. Refusing here is what makes "a stranger drained my
            // port" unrepresentable rather than merely discouraged.
            let handle = match userlib::ipc_lookup(port) {
                Some(h) => h,
                None => {
                    out(tag);
                    out(": REFUSED - holds no handle over port ");
                    out_dec(port);
                    out("\n");
                    return 2;
                }
            };
            let mut buf = [0u8; 64];
            out(tag);
            out(": receiving pid=");
            out_dec(getpid());
            out("\n");
            match ipc_recv(handle, &mut buf) {
                // `n == 0` means the syscall returned without a message: the
                // queue was empty and nothing parked us, which is not what this
                // mode asks for.
                Some(n) if n > 0 => {
                    if &buf[..n] == want.as_bytes() {
                        out(tag);
                        out(": got n=");
                        out_dec(n as u64);
                        out("\n");
                        0
                    } else {
                        out(tag);
                        out(": MISMATCH n=");
                        out_dec(n as u64);
                        out("\n");
                        1
                    }
                }
                other => {
                    out(tag);
                    out(": recv failed (");
                    out_dec(match other {
                        Some(_) => 0,
                        None => 1,
                    });
                    out(")\n");
                    1
                }
            }
        }

        // `recv_deadline PORT WANT|"timeout" TAG TICKS` -- exercises
        // ipc_recv_deadline end to end through the real syscall path.
        //
        // If WANT is the literal string "timeout", this call expects the
        // wait to expire: exit 0 on RecvOutcome::TimedOut, 1 on anything
        // else (a message arriving would mean the test's timing assumption
        // was wrong, which must fail loudly, not be treated as success).
        // Otherwise it expects a real message equal to WANT before the
        // deadline: exit 0 on a matching RecvOutcome::Message, 1 on a
        // mismatch, a failure, or an unexpected timeout.
        // `ipc_probe_send VALUE EXPECT TAG` -- CLAUDE_NEXT_IPC_PLAN.md Checkpoint
        // 2's adversarial coverage. VALUE is whatever the caller wants tried
        // as a0 to SYS_IPC_SEND: a raw port id, a forged/guessed handle, a
        // handle for the wrong rights, a stale (closed) handle, or a handle
        // for the wrong object kind. EXPECT is "reject" or "accept" -- exit 0
        // when the observed outcome matches what the test asked for, exit 1
        // otherwise. This lets one kernel-side test author both a positive
        // and a negative case with the same primitive, and makes an
        // unexpected *acceptance* of a bad value fail exactly as loudly as
        // an unexpected rejection of a good one.
        // `ipc_close_then_probe VALUE TAG` -- closes VALUE (a real handle this
        // process holds) via SYS_HANDLE_CLOSE, then immediately tries
        // ipc_send on the same, now-stale value. Always expects rejection:
        // a closed handle's generation no longer matches, so this is a
        // one-purpose probe, not a general accept/reject mode like the
        // others.
        // `close_handle VALUE TAG` -- closes VALUE via SYS_HANDLE_CLOSE and
        // exits 0 if the close succeeded, 1 otherwise. Used where a test
        // needs a real close syscall from a specific process (the one that
        // holds the handle), distinct from a kernel-internal
        // ipc::port_close call.
        // `shm_unmap_once HANDLE` maps a granted region and unmaps it once.
        // Exit 0 means the unmap was refused because another caller already
        // committed the mapping removal; exit 1 means this caller won.
        "shm_unmap_once" => {
            let handle = arg_u64(argv, 2, 0);
            if shm_map(handle, 0, SHM_PROT_RW).is_none() {
                return 2;
            }
            if shm_unmap(handle) {
                1
            } else {
                0
            }
        }
        "close_handle" => {
            let value = arg_u64(argv, 2, 0);
            let tag = arg_str(argv, 3);
            let closed = handle_close(value);
            out(tag);
            out(if closed {
                ": closed ok\n"
            } else {
                ": close failed\n"
            });
            if closed {
                0
            } else {
                1
            }
        }

        "ipc_close_then_probe" => {
            let value = arg_u64(argv, 2, 0);
            let tag = arg_str(argv, 3);
            let closed = handle_close(value);
            let accepted = ipc_send(value, b"probe").is_some();
            out(tag);
            out(": closed=");
            out_dec(closed as u64);
            out(if accepted {
                " stale handle still accepted\n"
            } else {
                " stale handle correctly rejected\n"
            });
            if closed && !accepted {
                0
            } else {
                1
            }
        }

        "ipc_probe_send" => {
            let value = arg_u64(argv, 2, 0);
            let expect_reject = arg_str(argv, 3) == "reject";
            let tag = arg_str(argv, 4);
            let accepted = ipc_send(value, b"probe").is_some();
            out(tag);
            out(": ipc_probe_send value=");
            out_hex(value);
            out(if accepted {
                " accepted\n"
            } else {
                " rejected\n"
            });
            if accepted == expect_reject {
                1
            } else {
                0
            }
        }

        // `ipc_probe_recv VALUE EXPECT TAG` -- same shape, for SYS_IPC_RECV.
        // Uses a zero deadline (a3=0, block-forever semantics preserved) via
        // plain ipc_recv, but a bad handle/kind/rights is rejected
        // synchronously before any blocking decision is made, so this never
        // actually parks on a bad value.
        "ipc_probe_recv" => {
            let value = arg_u64(argv, 2, 0);
            let expect_reject = arg_str(argv, 3) == "reject";
            let tag = arg_str(argv, 4);
            let mut buf = [0u8; 64];
            let accepted = ipc_recv(value, &mut buf).is_some();
            out(tag);
            out(": ipc_probe_recv value=");
            out_hex(value);
            out(if accepted {
                " accepted\n"
            } else {
                " rejected\n"
            });
            if accepted == expect_reject {
                1
            } else {
                0
            }
        }

        // Native decision service (SIMULATED backend). See
        // docs/NATIVE_DECISION_SERVICE_CONTRACT.md. The sender comes from the
        // kernel (`ipc_last_sender`), never from the payload.
        //   decision_svc REQ_H RPL_H EPOCH MAX_REQUESTS ALLOW0..ALLOW3 [SHM_H]
        "decision_svc" => {
            use aios_decision_contracts::native::{Backend, ServiceCore};
            let req_h = arg_u64(argv, 2, 0);
            let rpl_h = arg_u64(argv, 3, 0);
            let epoch = arg_u64(argv, 4, 1) as u16;
            let max = arg_u64(argv, 5, 0);
            // ALLOW0 == 65535: open mode (authenticated by holding the request-port capability).
            let mut core = if arg_u64(argv, 6, 0) == 65535 {
                ServiceCore::open(epoch, Backend::Simulated)
            } else {
                ServiceCore::new(epoch, Backend::Simulated)
            };
            for i in 6..10 {
                let pid = arg_u64(argv, i, 0);
                if pid != 0 && pid != 65535 {
                    core.allow(pid);
                }
            }
            // A supervisor fixture may grant one shared-memory handle after the
            // protocol arguments. Keep it mapped for the service lifetime so
            // reap has to revoke the real mapping, not just close a handle.
            let shm_h = arg_u64(argv, 10, 0);
            if shm_h != 0 && shm_map(shm_h, 0, SHM_PROT_RW).is_none() {
                out("decision_svc: shared mapping failed\n");
                return 3;
            }
            out("decision_svc: up epoch=");
            out_dec(u64::from(epoch));
            out(" backend=SIMULATED\n");
            let mut handled = 0u64;
            while handled < max {
                let mut buf = [0u8; 256];
                let n = match ipc_recv(req_h, &mut buf) {
                    Some(n) => n,
                    None => break,
                };
                // 0xFFFF is never an allowed pid: no recorded sender is refused.
                let sender = ipc_last_sender().unwrap_or(u64::MAX);
                let reply = core.handle(sender, &buf[..n], clock_ms()).encode();
                if ipc_send(rpl_h, &reply).is_none() {
                    out("decision_svc: reply send failed\n");
                }
                handled += 1;
            }
            let (served, rejected) = core.counters();
            out("decision_svc: done served=");
            out_dec(u64::from(served));
            out(" rejected=");
            out_dec(u64::from(rejected));
            out("\n");
            0
        }
        //   decision_client REQ_H RPL_H SCRIPT EXPECT [EPOCH_EXPECTED] [WAIT_TICKS]
        // EXPECT: advice | status | refused:<code> | timeout | rejected (client-side validation refused the reply)
        "decision_client" => {
            use aios_decision_contracts::native::{
                options_digest, Kind, Outcome, Pending, Request, REPLY_LEN,
            };
            let req_h = arg_u64(argv, 2, 0);
            let rpl_h = arg_u64(argv, 3, 0);
            let script = arg_str(argv, 4);
            let expect = arg_str(argv, 5);
            let epoch_expected = arg_u64(argv, 6, 0) as u16;
            let wait_ticks = arg_u64(argv, 7, 1_000_000);
            let opts: [u8; 4] = [1, 2, 3, 4];
            let now = clock_ms();
            let mut id = [0u8; 16];
            id[..8].copy_from_slice(&now.to_le_bytes());
            id[8..16].copy_from_slice(&getpid().to_le_bytes());
            let mut req = Request {
                kind: if script == "status" || script == "flood" {
                    Kind::Status
                } else {
                    Kind::Decide
                },
                request_id: id,
                deadline_ms: now + 5000,
                option_count: opts.len() as u8,
                options_digest: options_digest(&opts),
                epoch_expected,
            };
            if script == "expired" {
                req.deadline_ms = now.saturating_sub(1).max(1);
            }
            if script == "badopts" {
                req.option_count = 17;
            }
            // One exchange: send `wire`, wait for a reply, validate it against `req`.
            let exchange = |wire: &[u8], req: &Request| -> (&'static str, u8) {
                if ipc_send(req_h, wire).is_none() {
                    return ("sendfail", 0);
                }
                let mut rbuf = [0u8; 256];
                match ipc_recv_deadline(rpl_h, &mut rbuf, wait_ticks) {
                    RecvOutcome::TimedOut => ("timeout", 0),
                    RecvOutcome::Failed => ("recvfail", 0),
                    RecvOutcome::Message(n) => {
                        if script == "malformed" {
                            // The service could not correlate: check the raw error frame.
                            if n == REPLY_LEN && rbuf[2] == 3 {
                                return ("refused", rbuf[3]);
                            }
                            return ("badframe", 0);
                        }
                        let mut pending = Pending::arm(*req);
                        match pending.accept(&rbuf[..n], clock_ms()) {
                            Ok(Outcome::Advice(a)) => {
                                if a.grants_execution() {
                                    ("grants", 0)
                                } else {
                                    ("advice", a.selected.unwrap_or(255))
                                }
                            }
                            Ok(Outcome::Status(sb)) => ("status", sb.backend as u8),
                            Ok(Outcome::Refused(c)) => ("refused", c as u8),
                            Err(_) => ("rejected", 0),
                        }
                    }
                }
            };
            let (label, detail) = match script {
                "malformed" => exchange(&[1, 2, 3, 4, 5], &req),
                "replay" => {
                    let w = req.encode();
                    let first = exchange(&w, &req);
                    if first.0 != "advice" {
                        first
                    } else {
                        exchange(&w, &req)
                    }
                }
                "flood" => {
                    let mut last = ("none", 0u8);
                    for i in 0..11u8 {
                        let mut r = req;
                        r.request_id[15] = i;
                        r.request_id[14] = 0xF0;
                        last = exchange(&r.encode(), &r);
                    }
                    last
                }
                _ => exchange(&req.encode(), &req),
            };
            out("decision_client: script=");
            out(script);
            out(" outcome=");
            out(label);
            out(" detail=");
            out_dec(u64::from(detail));
            out("\n");
            let ok = match expect {
                "advice" => label == "advice",
                "status" => label == "status" && detail == 1,
                "timeout" => label == "timeout",
                "rejected" => label == "rejected",
                e if e.starts_with("refused:") => {
                    label == "refused"
                        && u64::from(detail)
                            == e[8..]
                                .bytes()
                                .fold(0u64, |a, b| a * 10 + u64::from(b - b'0'))
                }
                _ => false,
            };
            if ok {
                0
            } else {
                1
            }
        }
        // Broker-authorized execution of ONE reversible operation: set the
        // 32-byte record /wdata/AGENT.CFG. Advice is recorded, never consulted.
        //   broker EXEC_H RPL_H APPR_H APPROVER_PID PRINCIPAL_PID MAX_OPS CRASH PRE_DRAIN STOP_AT HANG_AT
        // CRASH=1: exit after the write but before the journal is finalized.
        // PRE_DRAIN: admin frames applied before authorize (the rest are applied
        // at the pre-mutation recheck, modelling a revoke that lands in between).
        // STOP_AT: orderly stop -- exit at a named protocol [`Boundary`].
        // HANG_AT: abrupt stop -- never return at a named protocol [`Boundary`],
        // so the host has to end the machine; this is the only regime that
        // leaves the boundary's barrier genuinely unissued (`boundary_mark`).
        // `CRASH=1` is kept exactly as it was: it stops at the same boundary as
        // `STOP_AT=3`, but with its historical exit code 3 rather than the
        // interruption code 4, because a documented evidence log and the journal
        // fault matrix both cite its message and `ipctest`'s crash scenario
        // asserts the code. Every boundary passed through prints its marker, so
        // a run's progress is readable even when it stops earlier than the
        // selected boundary.
        "broker" => {
            use aios_decision_contracts::exec::{
                value_digest, Admin, Broker, Deny, ExecRequest, Op, Receipt, Status, VALUE_LEN,
            };
            let exec_h = arg_u64(argv, 2, 0);
            let rpl_h = arg_u64(argv, 3, 0);
            let appr_h = arg_u64(argv, 4, 0);
            let approver = arg_u64(argv, 5, 0);
            let principal = arg_u64(argv, 6, 0);
            let max_ops = arg_u64(argv, 7, 1);
            let crash = arg_u64(argv, 8, 0) == 1;
            let pre_drain = arg_u64(argv, 9, 100);
            // Two independent selectors, one per regime. `CRASH` is deliberately
            // *not* folded into them: it is the legacy (c) stop and keeps its
            // historical exit code 3, where the named selectors use the
            // interruption code 4. Callers that pass neither get no stops.
            let stops = Stops {
                orderly: Boundary::from_arg(arg_u64(argv, 10, 0)),
                abrupt: Boundary::from_arg(arg_u64(argv, 11, 0)),
            };
            let mut broker = Broker::new(approver);
            if principal != 0 {
                broker.add_principal(principal);
            }
            out("broker: up\n");
            let drain = |b: &mut Broker, limit: u64| {
                let mut applied = 0u64;
                while applied < limit {
                    let mut ab = [0u8; 64];
                    match ipc_recv_deadline(appr_h, &mut ab, 1) {
                        RecvOutcome::Message(n) => {
                            let sender = ipc_last_sender().unwrap_or(u64::MAX);
                            if let Some(a) = Admin::decode(&ab[..n]) {
                                b.apply_admin(sender, a);
                            }
                            applied += 1;
                        }
                        _ => break,
                    }
                }
            };
            let mut ops = 0u64;
            while ops < max_ops {
                let mut buf = [0u8; 256];
                let n = match ipc_recv(exec_h, &mut buf) {
                    Some(n) => n,
                    None => break,
                };
                let sender = ipc_last_sender().unwrap_or(u64::MAX);
                ops += 1;
                let reply = |r: Receipt| {
                    let _ = ipc_send(rpl_h, &r.encode());
                };
                let req = match ExecRequest::decode(&buf[..n]) {
                    Ok(r) => r,
                    Err(d) => {
                        reply(Receipt::denied([0; 16], d));
                        continue;
                    }
                };
                drain(&mut broker, pre_drain);
                let plan = match broker.authorize(sender, &req, clock_ms()) {
                    Ok(p) => p,
                    Err(d) => {
                        reply(Receipt::denied(req.request_id, d));
                        continue;
                    }
                };
                // The window between authorization and mutation: apply any
                // administrative frames that arrived, then re-check.
                drain(&mut broker, 100);
                if !broker.still_authorized(sender) {
                    reply(Receipt::denied(req.request_id, Deny::Revoked));
                    continue;
                }
                let old = read_cfg();
                match plan.op {
                    Op::Set => {
                        // J1 / BARRIER 1: no mutation without a durable pending
                        // record. The journal is what makes this operation
                        // reversible; mutating without one produces a state no
                        // recovery can undo, because a later boot would see a
                        // committed-looking configuration and no record
                        // explaining it. This is the capacity-pressure case --
                        // when the volume cannot accept the 40-byte record, the
                        // write used to fail silently and the operation was
                        // reported as committed anyway.
                        //
                        // `is_durable` now requires a real device flush
                        // completion, so on a device without a flush this
                        // refuses -- correctly, and with the mutation never
                        // issued.
                        let prep = journal_write(
                            &old,
                            value_digest(&plan.value),
                            1,
                            Boundary::PrepareIssued,
                            stops,
                        );
                        if !prep.is_durable() {
                            out("broker: journal prepare failed: ");
                            out(prep.label());
                            out("; refusing the mutation\n");
                            reply(Receipt {
                                status: Status::Failed,
                                ..Receipt::denied(req.request_id, Deny::BadOp)
                            });
                            continue;
                        }
                        // (b) The pending record is durable and the mutation has
                        // not been issued: the one state in which a stop leaves
                        // a rollback that is certain to apply. Both regimes leave
                        // the same medium here, because the record's barrier has
                        // already run and nothing is left open for teardown to
                        // close.
                        boundary_mark(Boundary::PrepareConfirmed, stops);
                        if !write_cfg(&plan.value) {
                            // The mutation never landed, so the pending record
                            // must be unmarked or a later recovery would
                            // "restore" a value that is already current. Report
                            // the abort even if the unmark itself failed: the
                            // operation did not succeed either way, and saying
                            // so is what matters.
                            let cleared = journal_write(&old, 0, 0, Boundary::None, stops);
                            out("broker: mutation failed; journal clear=");
                            out(cleared.label());
                            out("\n");
                            reply(Receipt {
                                status: Status::Failed,
                                ..Receipt::denied(req.request_id, Deny::BadOp)
                            });
                            continue;
                        }
                        // (c) The mutation is complete and the finalize has
                        // confirmed nothing. The medium holds either the pending
                        // record or the finalize, and which one is not knowable
                        // from here. The marker prints either way; only the
                        // exit code distinguishes the legacy selector from the
                        // named ones.
                        boundary_mark(Boundary::MutateConfirmed, stops);
                        if crash {
                            // Kept verbatim: the journal fault matrix and a
                            // preserved evidence log both cite this line, and
                            // `ipctest`'s crash scenario asserts code 3.
                            out("broker: CRASH after write, journal pending\n");
                            return 3;
                        }
                        let back = read_cfg();
                        let vd = value_digest(&back);
                        let verified = back == plan.value;
                        let rid = broker.record(old);
                        // J2 / BARRIER 2: success may be reported only once the
                        // journal is finalized *durably*. Reporting Done with
                        // the record still pending would leave a later recovery
                        // re-applying a restore that no longer applies -- and a
                        // finalize whose flush failed may not have landed at
                        // all, in which case the pending record is exactly what
                        // recovery will find. Withholding the acknowledgement is
                        // what makes both of those media consistent with what
                        // the caller was told.
                        let fin = journal_write(&old, 0, 0, Boundary::None, stops);
                        if !fin.is_durable() {
                            out("broker: journal finalize failed: ");
                            out(fin.label());
                            out("; reporting not-committed\n");
                        }
                        // (d) Both barriers confirmed. A stop here is the only
                        // one where the operation is genuinely complete, so a
                        // later boot must leave the new value alone -- under
                        // either regime, because there is no barrier left for a
                        // teardown flush to supply.
                        boundary_mark(Boundary::Complete, stops);
                        reply(Receipt {
                            status: if verified && fin.is_durable() {
                                Status::Done
                            } else {
                                Status::Failed
                            },
                            reason: 0,
                            request_id: req.request_id,
                            receipt_id: rid,
                            old_digest: value_digest(&old),
                            new_digest: value_digest(&plan.value),
                            verified_digest: vd,
                        });
                    }
                    Op::Rollback => {
                        let prev = match broker.previous_for(req.receipt_id) {
                            Some(p) => p,
                            None => {
                                reply(Receipt::denied(req.request_id, Deny::NoReceipt));
                                continue;
                            }
                        };
                        let ok = write_cfg(&prev) && read_cfg() == prev;
                        broker.clear_receipt();
                        reply(Receipt {
                            status: if ok {
                                Status::RolledBack
                            } else {
                                Status::Failed
                            },
                            reason: 0,
                            request_id: req.request_id,
                            receipt_id: req.receipt_id,
                            old_digest: value_digest(&old),
                            new_digest: value_digest(&prev),
                            verified_digest: value_digest(&read_cfg()),
                        });
                    }
                }
            }
            let _ = VALUE_LEN;
            out("broker: done\n");
            0
        }
        // Restore the previous record if a journal is still pending.
        //
        // Exit codes: 0 = a healthy state (no record, or a finalized record);
        // 1 = the journal could not be read, is empty, is truncated, carries an
        // invalid state, or recovery could not complete; 4 = the run stopped at
        // a named interruption boundary (`STOP_AT`/`HANG_AT`), which is not a
        // protocol outcome at all. A caller must not read a non-zero exit as
        // "nothing to do".
        //
        // The previous version collapsed every one of those into "clean" by
        // way of `file_read(...).unwrap_or(0)` and an `n == 40 && state == 1`
        // test, so a truncated or unreadable journal reported a healthy volume.
        "broker_recover" => {
            // STOP_AT/HANG_AT name a protocol boundary to stop at, exactly as in
            // `broker`, in the two regimes. Only `RecoveryIssued` (5) is
            // meaningful here; any other value means "run recovery to
            // completion".
            let recover_stops = Stops {
                orderly: Boundary::from_arg(arg_u64(argv, 2, 0)),
                abrupt: Boundary::from_arg(arg_u64(argv, 3, 0)),
            };
            let mut j = [0u8; JRN_LEN];
            // `file_open` collapses "absent" and "unopenable" into one `None`
            // (userlib `file_open`), and userspace has no directory-listing
            // syscall, so those two cannot be told apart from here. The absent
            // case is the only one we may call clean, and the message says
            // "no journal record" rather than claiming we proved absence.
            let n = match file_open(JRN_PATH) {
                Some(h) => {
                    let r = file_read(h, &mut j);
                    let _ = handle_close(h);
                    match r {
                        Some(n) => n,
                        // A read error is not "zero bytes". Saying clean here
                        // was defect D4.
                        None => {
                            out("broker_recover: error: journal could not be read\n");
                            return 1;
                        }
                    }
                }
                None => {
                    out("broker_recover: clean (no journal record)\n");
                    return 0;
                }
            };
            if n == 0 {
                out("broker_recover: error: journal is empty, expected 40 bytes\n");
                return 1;
            }
            if n < JRN_LEN {
                out("broker_recover: error: journal truncated (");
                out_dec(n as u64);
                out(" of 40 bytes); not treating this as clean\n");
                return 1;
            }
            match j[36] {
                // A finalized record: the operation completed, nothing to undo.
                0 => {
                    out("broker_recover: clean (journal finalized)\n");
                    0
                }
                1 => {
                    let mut old = [0u8; 32];
                    old.copy_from_slice(&j[..32]);
                    let restored = write_cfg(&old) && read_cfg() == old;
                    if !restored {
                        // J3: do NOT clear the pending record. It is the only
                        // thing that makes a retry possible, and erasing it
                        // before the restore succeeded would discard the
                        // evidence needed to try again.
                        out("broker_recover: error: restore failed; journal left pending for retry\n");
                        return 1;
                    }
                    // J2/J3: the restore is only complete once the record is
                    // finalized, and the finalize result must be checked. The
                    // old code reported `ok` from the restore alone, so a
                    // failed finalize still read as a success.
                    //
                    // `RecoveryIssued` is boundary (e): the restore is durable
                    // (its barrier lives inside `write_cfg`, which is not
                    // separately interruptible from here) and the finalize has
                    // been issued but confirmed nothing. The medium may hold
                    // either record, so a retry has to be correct for both --
                    // which is what makes this the boundary where recovery's
                    // own idempotence is the thing under test. An *orderly* stop
                    // here does not actually leave that uncertainty: teardown
                    // flushes the finalize, so the medium becomes "finalized"
                    // and only the abrupt regime tests the retry's premise.
                    let fin = journal_write(&old, 0, 0, Boundary::RecoveryIssued, recover_stops);
                    if !fin.is_durable() {
                        out("broker_recover: error: restored but finalize failed: ");
                        out(fin.label());
                        out("; journal left pending for retry\n");
                        return 1;
                    }
                    out("broker_recover: restored=1 ok=1\n");
                    0
                }
                other => {
                    out("broker_recover: error: journal state invalid (");
                    out_dec(u64::from(other));
                    out("); not treating this as clean\n");
                    1
                }
            }
        }
        //   exec_client EXEC_H RPL_H ID_TAG VALUE_CHAR SCRIPT EXPECT [ADVICE_SCORE]
        // SCRIPT: set | set_then_rollback | raw_admin. EXPECT: done | rolledback | denied:<n> | timeout
        "exec_client" => {
            use aios_decision_contracts::exec::{ExecRequest, Op, Receipt, Status, NO_ADVICE};
            let exec_h = arg_u64(argv, 2, 0);
            let rpl_h = arg_u64(argv, 3, 0);
            let tag = arg_str(argv, 4).as_bytes();
            let vch = arg_str(argv, 5).as_bytes().first().copied().unwrap_or(b'x');
            let script = arg_str(argv, 6);
            let expect = arg_str(argv, 7);
            let score = arg_u64(argv, 8, 0) as u32;
            let mk = |suffix: u8, op: Op, receipt_id: u64| {
                let mut id = [0u8; 16];
                let l = tag.len().min(14);
                id[..l].copy_from_slice(&tag[..l]);
                id[l] = suffix;
                ExecRequest {
                    op,
                    request_id: id,
                    deadline_ms: clock_ms() + 5000,
                    value: [vch; 32],
                    advice_slot: if score > 0 { 0 } else { NO_ADVICE },
                    advice_score_millionths: score,
                    receipt_id,
                }
            };
            let call = |req: &ExecRequest| -> Option<Receipt> {
                ipc_send(exec_h, &req.encode())?;
                let mut rb = [0u8; 256];
                match ipc_recv_deadline(rpl_h, &mut rb, 400) {
                    RecvOutcome::Message(n) => Receipt::decode(&rb[..n]),
                    _ => None,
                }
            };
            let result = match script {
                "set_then_rollback" => match call(&mk(b'S', Op::Set, 0)) {
                    Some(r) if r.status == Status::Done => {
                        call(&mk(b'R', Op::Rollback, r.receipt_id))
                    }
                    other => other,
                },
                _ => call(&mk(b'S', Op::Set, 0)),
            };
            let (label, detail) = match result {
                None => ("timeout", 0u8),
                Some(r) => match r.status {
                    Status::Done => ("done", 0),
                    Status::RolledBack => ("rolledback", 0),
                    Status::Denied => ("denied", r.reason),
                    Status::Failed => ("failed", r.reason),
                },
            };
            out("exec_client: outcome=");
            out(label);
            out(" detail=");
            out_dec(u64::from(detail));
            out("\n");
            let ok = match expect {
                "done" => label == "done",
                "rolledback" => label == "rolledback",
                "timeout" => label == "timeout",
                // `Status::Failed` needs its own arm. It did not have one until
                // 2026-09-24: every unrecognised expectation fell through to
                // `_ => false`, so a caller that asked for "failed" got exit 1
                // *because the operation was refused*, i.e. the harness read a
                // correct refusal as a failed assertion. Nothing exercised it
                // before the journal capacity case, which is the one test whose
                // whole point is that the broker reports `Failed`.
                "failed" => label == "failed",
                e if e.starts_with("failed:") => {
                    label == "failed"
                        && u64::from(detail)
                            == e[7..]
                                .bytes()
                                .fold(0u64, |a, b| a * 10 + u64::from(b - b'0'))
                }
                e if e.starts_with("denied:") => {
                    label == "denied"
                        && u64::from(detail)
                            == e[7..]
                                .bytes()
                                .fold(0u64, |a, b| a * 10 + u64::from(b - b'0'))
                }
                _ => false,
            };
            if ok {
                0
            } else {
                1
            }
        }
        // A real Ring-3 approver: holds the approval port's WRITE handle and
        // sends one Approve frame. The kernel stamps its pid as the sender.
        //   approver APPR_H ID_TAG VALUE_CHAR
        "approver" => {
            use aios_decision_contracts::exec::{value_digest, Admin};
            let appr_h = arg_u64(argv, 2, 0);
            let tag = arg_str(argv, 3).as_bytes();
            let vch = arg_str(argv, 4).as_bytes().first().copied().unwrap_or(b'x');
            let mut id = [0u8; 16];
            let l = tag.len().min(14);
            id[..l].copy_from_slice(&tag[..l]);
            id[l] = b'S';
            let frame = Admin::Approve {
                request_id: id,
                value_digest: value_digest(&[vch; 32]),
                expires_ms: clock_ms() + 60_000,
            }
            .encode();
            out("approver: sending approval pid=");
            out_dec(getpid());
            out("\n");
            if ipc_send(appr_h, &frame).is_some() {
                0
            } else {
                1
            }
        }
        "recv_deadline" => {
            let port = arg_u64(argv, 2, 0);
            let want = arg_str(argv, 3);
            let tag = arg_str(argv, 4);
            let ticks = arg_u64(argv, 5, 0);
            let mut buf = [0u8; 64];
            out(tag);
            out(": receiving pid=");
            out_dec(getpid());
            out(" ticks=");
            out_dec(ticks);
            out("\n");
            let expect_timeout = want == "timeout";
            match ipc_recv_deadline(port, &mut buf, ticks) {
                RecvOutcome::TimedOut => {
                    out(tag);
                    out(": TIMED_OUT\n");
                    if expect_timeout {
                        0
                    } else {
                        1
                    }
                }
                RecvOutcome::Message(n) => {
                    out(tag);
                    out(": got n=");
                    out_dec(n as u64);
                    out("\n");
                    if expect_timeout {
                        // A message beat the deadline the test relied on
                        // never arriving. The test's own timing assumption
                        // is wrong -- report it as a distinct failure mode
                        // rather than silently treating it as a pass.
                        1
                    } else if &buf[..n] == want.as_bytes() {
                        0
                    } else {
                        1
                    }
                }
                RecvOutcome::Failed => {
                    out(tag);
                    out(": FAILED\n");
                    1
                }
            }
        }

        // `ipc_stress_send PORT COUNT TAG` -- Checkpoint 4 multicore stress,
        // sender half. Sends COUNT messages, each an 8-byte little-endian
        // sequence number 0..COUNT. `port_send` never blocks in this
        // design (a full queue is an immediate error, per
        // docs/CLAUDE_IPC_CONTRACT.md's Checkpoint 1 finding), so a full
        // queue is handled by yielding and retrying -- the only flow
        // control this ABI offers a sender today.
        "ipc_stress_send" => {
            let port = arg_u64(argv, 2, 0);
            let count = arg_u64(argv, 3, 0);
            let tag = arg_str(argv, 4);
            out(tag);
            out(": sending pid=");
            out_dec(getpid());
            out(" count=");
            out_dec(count);
            out("\n");
            let mut retries: u64 = 0;
            let mut i: u64 = 0;
            while i < count {
                let buf = i.to_le_bytes();
                match ipc_send(port, &buf) {
                    Some(_) => {
                        i += 1;
                    }
                    None => {
                        retries += 1;
                        // yield_() only cedes to another runnable thread on
                        // *this* CPU. Pinned alone on its own CPU (this
                        // mode's whole purpose under the stress test), that
                        // makes it an immediate busy-retry, not real
                        // backoff -- a spinning vCPU under TCG can starve a
                        // genuinely cross-CPU receiver of host scheduling
                        // time, which is exactly what caused this test to
                        // stall in a tight "queue full" loop on a 4-CPU
                        // profile (confirmed via the serial log: a long run
                        // of nothing but that message, no interleaved
                        // receiver activity). sleep_ticks parks this thread
                        // off the runqueue until the next timer tick,
                        // ceding real wall-clock time regardless of what
                        // else is or isn't runnable on this CPU.
                        sleep_ticks(1);
                    }
                }
            }
            out(tag);
            out(": sent all, retries=");
            out_dec(retries);
            out("\n");
            0
        }

        // `ipc_stress_recv PORT COUNT TAG` -- Checkpoint 4 multicore stress,
        // receiver half. Receives COUNT messages and requires them to be the
        // exact sequence 0, 1, 2, ..., COUNT-1, in that order -- verifying
        // both content and delivery order under sustained load, not just
        // that COUNT messages eventually arrived.
        "ipc_stress_recv" => {
            let port = arg_u64(argv, 2, 0);
            let count = arg_u64(argv, 3, 0);
            let tag = arg_str(argv, 4);
            out(tag);
            out(": receiving pid=");
            out_dec(getpid());
            out(" count=");
            out_dec(count);
            out("\n");
            let mut buf = [0u8; STRESS_MSG_BYTES];
            let mut i: u64 = 0;
            let mut result = 0u64;
            while i < count {
                match ipc_recv(port, &mut buf) {
                    Some(n) if n == STRESS_MSG_BYTES => {
                        let got = u64::from_le_bytes(buf);
                        if got != i {
                            out(tag);
                            out(": ORDER MISMATCH expected=");
                            out_dec(i);
                            out(" got=");
                            out_dec(got);
                            out("\n");
                            result = 1;
                            break;
                        }
                        i += 1;
                    }
                    Some(n) => {
                        out(tag);
                        out(": BAD LENGTH n=");
                        out_dec(n as u64);
                        out("\n");
                        result = 1;
                        break;
                    }
                    None => {
                        yield_();
                    }
                }
            }
            if result == 0 {
                out(tag);
                out(": received all in order, n=");
                out_dec(i);
                out("\n");
            }
            result as isize
        }

        // ── portflood: the bound on creating kernel objects from Ring 3 ────
        //
        // `SYS_IPC_CREATE` takes no operand and, before the quota, had no
        // limit: each port costs about 736 bytes of the kernel's 1 MiB heap and
        // nothing reclaims one, so a loop was an unprivileged way to reach an
        // allocation failure in unrelated kernel code.
        //
        // The exit code *is* the measurement: how many ports this process was
        // allowed before the kernel refused. The kernel asserts it equals the
        // quota, so the test reports a number rather than a vibe. The sentinel
        // means the loop was never refused — the defect, still present.
        "portflood" => {
            let want = arg_u64(argv, 2, 10_000);
            let tag = arg_str(argv, 3);
            let mut created = 0u64;
            while created < want {
                if userlib::ipc_create_port().is_none() {
                    break;
                }
                created += 1;
            }
            out(tag);
            out(": created=");
            out_dec(created);
            if created == want {
                out(" UNBOUNDED\n");
                return 0xFFFF;
            }
            out("\n");
            created as isize
        }

        // ── gate: hold an IPC operation reference across syscalls ───────────
        // Test-only. Takes a real operation reference through the real
        // resolver and then keeps it, so the kernel — on another CPU — can
        // observe a port that is genuinely mid-operation and try to reclaim it.
        //
        // The wait for a release is a bounded spin that yields, not a sleep:
        // the process must stay runnable so it keeps polling, and the loop is
        // bounded so a kernel that never answers fails the test instead of
        // hanging the guest.
        "gate" => {
            let port = arg_u64(argv, 2, 0);
            let tag = arg_str(argv, 3);
            // Wait for authority rather than assuming it.
            //
            // The process is spawned and made runnable *before* its handle is
            // installed, so a program that looked the handle up once could lose
            // that race and exit before ever reaching the gate — making the
            // kernel test report "no reference was ever held" for a reason that
            // has nothing to do with port lifetime. A bounded retry/yield is the
            // honest response: it is what a real client does when it is handed
            // an endpoint it has not been granted yet.
            let mut handle = None;
            let mut look_spins = 0u64;
            while handle.is_none() {
                handle = userlib::ipc_lookup(port);
                if handle.is_none() {
                    if look_spins >= 20_000_000 {
                        out(tag);
                        out(": TIMEOUT waiting for a handle over port ");
                        out_dec(port);
                        out("\n");
                        return 2;
                    }
                    look_spins += 1;
                    yield_();
                }
            }
            let handle = handle.unwrap();
            if !userlib::ipc_gate_enter(handle) {
                out(tag);
                out(": gate enter refused\n");
                return 3;
            }
            out(tag);
            out(": holding pid=");
            out_dec(getpid());
            out("\n");
            // Bounded wait for the kernel's release request.
            //
            // The bound is generous on purpose. This thread runs on an AP whose
            // scheduler is independent of the one driving the test, so it can
            // cycle through this loop far faster than the test's own bounded spin
            // advances. A tight bound here would time out *before* the test ever
            // looked, and the failure would look like "the reference was never
            // held" rather than "the bound was too tight".
            let mut spins = 0u64;
            while !userlib::ipc_gate_release_requested() {
                if spins >= 20_000_000 {
                    out(tag);
                    out(": TIMEOUT waiting for release\n");
                    return 4;
                }
                spins += 1;
                yield_();
            }
            if userlib::ipc_gate_exit() {
                out(tag);
                out(": released\n");
                0
            } else {
                out(tag);
                out(": release refused\n");
                5
            }
        }

        // ── state: user-visible state across a context switch ───────────────
        // Every check is one the kernel has to get right when it moves a
        // thread off the CPU and back on: the syscall's return value, a value
        // the compiler keeps in a register or a callee-saved slot across the
        // switch, the pid the kernel reports, and the stack pointer.
        "state" => {
            let n = arg_u64(argv, 2, 50);
            let tag = arg_str(argv, 3);
            let pid = getpid();
            let start: u64 = 0x1234_5678_9abc_def0;
            let mut local: u64 = start;
            let rsp_before = read_rsp();
            for i in 0..n {
                if local != start.wrapping_add(i) {
                    return 2;
                }
                if yield_() != 0 {
                    out(tag);
                    out(": yield returned a non-zero value\n");
                    return 1;
                }
                // Checked both sides of the switch: the value has to survive
                // the deschedule *and* the resume.
                if local != start.wrapping_add(i) {
                    out(tag);
                    out(": a local was lost across a switch\n");
                    return 2;
                }
                if getpid() != pid {
                    out(tag);
                    out(": pid changed across a switch\n");
                    return 3;
                }
                local = local.wrapping_add(1);
            }
            if read_rsp() != rsp_before {
                out(tag);
                out(": rsp moved across a switch\n");
                return 4;
            }
            if local != 0x1234_5678_9abc_def0u64.wrapping_add(n) {
                out(tag);
                out(": a local was lost across a switch\n");
                return 5;
            }
            out(tag);
            out(": state ok n=");
            out_dec(n);
            out("\n");
            0
        }

        // M2-3: stat/seek/64 KiB chunked reads over a multi-MiB RO file.
        "file_stream" => run_file_stream(argv),

        // `read_file PATH EXPECT_TEXT TAG` -- opens PATH read-only, reads it
        // to EOF in real 64-byte chunks (multiple SYS_FILE_READ calls, not
        // one big read, so the chunked-read path is what is actually
        // exercised), and requires the accumulated bytes to equal
        // EXPECT_TEXT exactly. Closes the handle before returning either way.
        "read_file" => {
            let path = arg_str(argv, 2).as_bytes();
            let expect = arg_str(argv, 3).as_bytes();
            let tag = arg_str(argv, 4);
            let handle = match file_open(path) {
                Some(h) => h,
                None => {
                    out(tag);
                    out(": open failed\n");
                    return 1;
                }
            };
            let mut got = [0u8; 512];
            let mut total = 0usize;
            loop {
                let mut chunk = [0u8; 64];
                match file_read(handle, &mut chunk) {
                    Some(0) => break,
                    Some(n) => {
                        if total + n > got.len() {
                            out(tag);
                            out(": file larger than test buffer\n");
                            handle_close(handle);
                            return 1;
                        }
                        got[total..total + n].copy_from_slice(&chunk[..n]);
                        total += n;
                    }
                    None => {
                        out(tag);
                        out(": read failed\n");
                        handle_close(handle);
                        return 1;
                    }
                }
            }
            let closed = handle_close(handle);
            out(tag);
            if &got[..total] == expect && closed {
                out(": read_file ok len=");
                out_dec(total as u64);
                out("\n");
                0
            } else {
                out(": read_file MISMATCH len=");
                out_dec(total as u64);
                out(" closed=");
                out_dec(closed as u64);
                out("\n");
                1
            }
        }

        // `write_file PATH CONTENT TAG` -- creates (or opens-and-appends)
        // PATH for writing, writes CONTENT in real chunked SYS_FILE_WRITE
        // calls (not one big write), closes (which flushes -- see
        // docs/PERSISTENT_WRITE_DESIGN.md), and reports the byte count
        // actually written. Does not verify by reading back; pair with
        // `read_file`/`read_pattern_file` in a *separate* process (a real
        // reopen, not the same handle) for that.
        "write_file" => {
            let path = arg_str(argv, 2).as_bytes();
            let content = arg_str(argv, 3).as_bytes();
            let tag = arg_str(argv, 4);
            let handle = match file_create(path) {
                Some(h) => h,
                None => {
                    out(tag);
                    out(": create failed\n");
                    return 1;
                }
            };
            let mut total = 0usize;
            while total < content.len() {
                let chunk = &content[total..core::cmp::min(total + 64, content.len())];
                match file_write(handle, chunk) {
                    Some(0) if !chunk.is_empty() => {
                        out(tag);
                        out(": write returned 0 with data remaining\n");
                        handle_close(handle);
                        return 1;
                    }
                    Some(n) => total += n,
                    None => {
                        out(tag);
                        out(": write failed at total=");
                        out_dec(total as u64);
                        out("\n");
                        handle_close(handle);
                        return 1;
                    }
                }
            }
            let closed = handle_close(handle);
            out(tag);
            if total == content.len() && closed {
                out(": write_file ok len=");
                out_dec(total as u64);
                out("\n");
                0
            } else {
                out(": write_file MISMATCH len=");
                out_dec(total as u64);
                out(" closed=");
                out_dec(closed as u64);
                out("\n");
                1
            }
        }

        // `write_pattern_file PATH LEN TAG` -- creates PATH and writes LEN
        // bytes of the `byte[i] == i & 0xff` pattern, in real chunked
        // SYS_FILE_WRITE calls, without ever holding the whole content in
        // one buffer bigger than a single write chunk. Pairs with the
        // existing `read_pattern_file` mode for verification -- the same
        // pattern convention, so the read side needs no changes.
        "write_pattern_file" => {
            let path = arg_str(argv, 2).as_bytes();
            let len = arg_u64(argv, 3, 0) as usize;
            let tag = arg_str(argv, 4);
            let handle = match file_create(path) {
                Some(h) => h,
                None => {
                    out(tag);
                    out(": create failed\n");
                    return 1;
                }
            };
            let mut total = 0usize;
            while total < len {
                let mut chunk = [0u8; 64];
                let n = core::cmp::min(64, len - total);
                for (i, b) in chunk[..n].iter_mut().enumerate() {
                    *b = ((total + i) & 0xff) as u8;
                }
                match file_write(handle, &chunk[..n]) {
                    Some(0) => {
                        out(tag);
                        out(": write returned 0 with data remaining\n");
                        handle_close(handle);
                        return 1;
                    }
                    Some(written) => total += written,
                    None => {
                        out(tag);
                        out(": write failed at total=");
                        out_dec(total as u64);
                        out("\n");
                        handle_close(handle);
                        return 1;
                    }
                }
            }
            let closed = handle_close(handle);
            out(tag);
            if total == len && closed {
                out(": write_pattern_file ok len=");
                out_dec(total as u64);
                out("\n");
                0
            } else {
                out(": write_pattern_file MISMATCH len=");
                out_dec(total as u64);
                out(" closed=");
                out_dec(closed as u64);
                out("\n");
                1
            }
        }

        // `create_write_probe VALUE EXPECT TAG` -- same shape as
        // `file_probe`, for SYS_FILE_WRITE: VALUE is whatever the caller
        // wants tried as a0 (a read-only handle from file_open, a raw
        // guess, another process's handle, ...). EXPECT is "reject" or
        // "accept".
        "create_write_probe" => {
            let value = arg_u64(argv, 2, 0);
            let expect_reject = arg_str(argv, 3) == "reject";
            let tag = arg_str(argv, 4);
            let accepted = file_write(value, b"x").is_some();
            out(tag);
            out(": create_write_probe value=");
            out_hex(value);
            out(if accepted {
                " accepted\n"
            } else {
                " rejected\n"
            });
            if accepted == expect_reject {
                1
            } else {
                0
            }
        }

        // `create_probe PATH TAG` -- SYS_FILE_CREATE on PATH must fail
        // (used against a read-only mount, mirroring the existing
        // fsprobe boot-time proof that raw writes are refused there).
        "create_probe" => {
            let path = arg_str(argv, 2).as_bytes();
            let tag = arg_str(argv, 3);
            let created = file_create(path).is_some();
            out(tag);
            out(if created {
                ": create on read-only mount ACCEPTED\n"
            } else {
                ": create on read-only mount correctly refused\n"
            });
            if created {
                1
            } else {
                0
            }
        }

        // `write_bad_ptr VALUE TAG` -- calls SYS_FILE_WRITE directly (not
        // through the safe `file_write` wrapper) with a plausible-looking
        // but unmapped user pointer, on a real, valid, rights-correct
        // WRITE handle (VALUE). Must be rejected (u64::MAX) via the
        // existing EFAULT path, not accepted or a crash.
        "write_bad_ptr" => {
            let handle = arg_u64(argv, 2, 0);
            let tag = arg_str(argv, 3);
            let bad_ptr = 0xdead_0000u64;
            let result = syscall(SYS_FILE_WRITE, handle, bad_ptr, 8);
            out(tag);
            out(if result == u64::MAX {
                ": bad write pointer correctly rejected\n"
            } else {
                ": bad write pointer ACCEPTED\n"
            });
            if result == u64::MAX {
                0
            } else {
                1
            }
        }

        // `write_oversized PATH TAG` -- creates PATH and issues one
        // SYS_FILE_WRITE request for more than the kernel's 4096-byte
        // per-call cap. Must succeed with a short count (4096), the same
        // "may return fewer bytes than requested" contract SYS_FILE_READ
        // already has -- not an error, not silently accepting the whole
        // buffer.
        //
        // The short count is *certified on the medium*, not just returned:
        // the file is reopened through a real, separate SYS_FILE_OPEN and
        // must hold exactly 4096 bytes of the requested 0x5A byte with a
        // clean EOF at 4096. A call that reported 4096 while declaring a
        // different size on disk, or that leaked a partial tail past the
        // count it returned, is the exact bug this test exists to catch --
        // and it is invisible to a return-value-only check.
        "write_oversized" => {
            let path = arg_str(argv, 2).as_bytes();
            let tag = arg_str(argv, 3);
            let handle = match file_create(path) {
                Some(h) => h,
                None => {
                    out(tag);
                    out(": create failed\n");
                    return 1;
                }
            };
            let big = [0x5Au8; 8000];
            let n = file_write(handle, &big);
            let closed = handle_close(handle);
            let mut total = 0usize;
            let mut readback_ok = false;
            if n == Some(4096) && closed {
                if let Some(rh) = file_open(path) {
                    let mut buf = [0u8; 8000];
                    let mut failed = false;
                    loop {
                        match file_read(rh, &mut buf[total..]) {
                            Some(0) => break,
                            Some(k) => total += k,
                            None => {
                                failed = true;
                                break;
                            }
                        }
                    }
                    handle_close(rh);
                    readback_ok =
                        !failed && total == 4096 && buf[..4096].iter().all(|&b| b == 0x5A);
                }
            }
            out(tag);
            out(": write_oversized n=");
            out_dec(n.unwrap_or(usize::MAX) as u64);
            out(" readback=");
            out_dec(total as u64);
            out(" readback_ok=");
            out_dec(readback_ok as u64);
            out("\n");
            if n == Some(4096) && closed && readback_ok {
                0
            } else {
                1
            }
        }

        // The disk-full contract belongs to `write_until_full`, below: its
        // codes 0..5 are enumerated once, against its own exit expression.
        // Reaching its chunk cap without a real write failing is inconclusive,
        // not a pass, per docs/PERSISTENT_WRITE_DESIGN.md's honesty requirement
        // around disk-full behavior.
        // `write_slowly PATH COUNT TAG` -- writes COUNT 512-byte chunks of
        // a known, index-derived pattern, one every few timer ticks,
        // printing "iter=N" progress after each real, flushed-to-the-VFS-
        // layer chunk. Exists purely to give the filesystem-resilience
        // interrupted-write experiment a real, externally observable,
        // multi-second window to kill QEMU inside -- `write_until_full`'s
        // whole loop completes too fast (a handful of iterations against
        // a 64 KiB volume) to interrupt reliably from outside the guest.
        "write_slowly" => {
            let path = arg_str(argv, 2).as_bytes();
            let count = arg_u64(argv, 3, 0) as usize;
            let tag = arg_str(argv, 4);
            let handle = match file_create(path) {
                Some(h) => h,
                None => {
                    out(tag);
                    out(": create failed\n");
                    return 1;
                }
            };
            for i in 0..count {
                let mut chunk = [0u8; 512];
                for (j, b) in chunk.iter_mut().enumerate() {
                    *b = ((i * 512 + j) & 0xff) as u8;
                }
                match file_write(handle, &chunk) {
                    Some(512) => {}
                    _ => {
                        out(tag);
                        out(": write_slowly failed at iter=");
                        out_dec(i as u64);
                        out("\n");
                        handle_close(handle);
                        return 1;
                    }
                }
                out(tag);
                out(": write_slowly iter=");
                out_dec(i as u64);
                out("\n");
                sleep_ticks(40);
            }
            let closed = handle_close(handle);
            out(tag);
            out(if closed {
                ": write_slowly done and closed (flushed)\n"
            } else {
                ": write_slowly done but close FAILED\n"
            });
            if closed {
                0
            } else {
                1
            }
        }

        // `write_slowly_ex PATH COUNT SLEEP_TICKS TAG` -- same shape as
        // `write_slowly` (same deterministic `byte[k] == k & 0xff`
        // pattern, same create/write-loop/close structure), but with a
        // caller-chosen per-chunk sleep instead of the fixed 40 ticks.
        // Exists so the C6 Phase 2 interruption-evidence fixture
        // (kernel/src/ipctest.rs's `interrupt.evidence_slow_write`) can
        // use a real, multi-second external-kill window with only a
        // handful of 512-byte chunks -- fitting the tiny (~64 KiB)
        // writable fixture volume -- rather than needing hundreds of
        // chunks at write_slowly's fixed rate, which does not fit that
        // volume at all. `write_slowly` itself is left untouched: it is
        // relied on by name/argument-count in `interrupt.slow_write_probe`
        // and `test_recovery_inspect_after_clean_write`'s expected byte
        // count, and this mode is deliberately additive, not a
        // replacement.
        "write_slowly_ex" => {
            let path = arg_str(argv, 2).as_bytes();
            let count = arg_u64(argv, 3, 0) as usize;
            let sleep_ticks_per_iter = arg_u64(argv, 4, 40);
            let tag = arg_str(argv, 5);
            let handle = match file_create(path) {
                Some(h) => h,
                None => {
                    out(tag);
                    out(": create failed\n");
                    return 1;
                }
            };
            for i in 0..count {
                let mut chunk = [0u8; 512];
                for (j, b) in chunk.iter_mut().enumerate() {
                    *b = ((i * 512 + j) & 0xff) as u8;
                }
                match file_write(handle, &chunk) {
                    Some(512) => {}
                    _ => {
                        out(tag);
                        out(": write_slowly_ex failed at iter=");
                        out_dec(i as u64);
                        out("\n");
                        handle_close(handle);
                        return 1;
                    }
                }
                out(tag);
                out(": write_slowly_ex iter=");
                out_dec(i as u64);
                out("\n");
                sleep_ticks(sleep_ticks_per_iter);
            }
            let closed = handle_close(handle);
            out(tag);
            out(if closed {
                ": write_slowly_ex done and closed (flushed)\n"
            } else {
                ": write_slowly_ex done but close FAILED\n"
            });
            if closed {
                0
            } else {
                1
            }
        }

        // `recovery_inspect PATH EXPECTED_LEN TAG` -- the guest-side
        // recovery inspector for interrupted-write evidence (filesystem-
        // resilience milestone, C6 Phase 2). Opens PATH for reading if
        // present and checks its content against the same deterministic,
        // offset-identifiable pattern `write_slowly` writes:
        // `byte[k] == (k & 0xff)` for every absolute file offset k. This
        // lets a partial write be told apart from a corrupt one just from
        // the bytes actually recovered, with no separate side-channel of
        // "what was supposed to be there".
        //
        // Five, and only five, outcomes are reported. This block is the
        // contract; `classify_interruption` in xtask/src/interrupted_write.rs
        // is the host-side reader of the same volume and has to agree with it.
        //   MISSING  -- the file does not exist at all (open failed).
        //   COMPLETE -- length == EXPECTED_LEN and every byte matches the
        //               pattern: the write finished and was flushed before
        //               the interruption, or there was no interruption.
        //   PARTIAL  -- length < EXPECTED_LEN, but every byte actually
        //               present matches the pattern for its offset: a
        //               write in progress was cut short, and only whole,
        //               correctly-placed prefix data survived.
        //   CAPPED   -- the observed length cannot be placed on either side of
        //               EXPECTED_LEN: the entry is *longer* than it, or the
        //               bounded read stopped before reaching it. Neither
        //               PARTIAL nor COMPLETE is admissible for such a volume,
        //               so this probe refuses to guess.
        //   CORRUPT  -- some byte's value does not match the pattern
        //               expected for its offset (wherever that first
        //               happens), or the read itself errored partway
        //               through (a truncated/invalid cluster chain). Either
        //               way this is reported and the read loop stops
        //               immediately -- it never claims a length or content
        //               beyond the point corruption was first observed.
        //
        // The read bound is `RECOVERY_INSPECT_CAP` as a ceiling and tighter
        // below it: for an EXPECTED_LEN under the ceiling the loop stops at
        // EXPECTED_LEN + 512, so a corrupt or cyclic cluster chain cannot hang
        // this probe. That derivation is why CAPPED needs its own length test:
        // while the guard was only `total >= cap && total < expected_len`, no
        // caller asking for less than the ceiling could ever reach CAPPED (the
        // bound sits above EXPECTED_LEN by construction), so an entry longer
        // than EXPECTED_LEN fell through to PARTIAL -- the one verdict this
        // file defines as *shorter* than EXPECTED_LEN. The handle is closed on
        // every exit path (including both CAPPED paths and the open-failure
        // path), and the tag line always states whether close succeeded, so a
        // caller can confirm resource cleanup happened either way.
        "recovery_inspect" => {
            const RECOVERY_INSPECT_CAP: usize = 512 * 1024;
            let path = arg_str(argv, 2).as_bytes();
            let expected_len = arg_u64(argv, 3, 0) as usize;
            let tag = arg_str(argv, 4);

            let handle = match file_open(path) {
                Some(h) => h,
                None => {
                    out(tag);
                    out(": recovery_inspect outcome=MISSING\n");
                    return 2;
                }
            };

            let cap = if expected_len < RECOVERY_INSPECT_CAP {
                expected_len + 512
            } else {
                RECOVERY_INSPECT_CAP
            }
            .min(RECOVERY_INSPECT_CAP);

            let mut total = 0usize;
            let mut corrupt_at: Option<usize> = None;
            let mut read_err = false;
            let mut buf = [0u8; 512];
            while total < cap {
                let want = core::cmp::min(buf.len(), cap - total);
                match file_read(handle, &mut buf[..want]) {
                    Some(0) => break,
                    Some(n) => {
                        for (j, b) in buf[..n].iter().enumerate() {
                            let offset = total + j;
                            let expected_byte = (offset & 0xff) as u8;
                            if *b != expected_byte && corrupt_at.is_none() {
                                corrupt_at = Some(offset);
                            }
                        }
                        total += n;
                        if corrupt_at.is_some() {
                            break;
                        }
                    }
                    None => {
                        read_err = true;
                        break;
                    }
                }
            }

            let closed = handle_close(handle);
            out(tag);
            out(": recovery_inspect closed=");
            out_dec(closed as u64);
            out(" total=");
            out_dec(total as u64);
            out(" expected=");
            out_dec(expected_len as u64);

            let code = if read_err {
                out(" outcome=CORRUPT reason=read_error\n");
                3
            } else if let Some(off) = corrupt_at {
                out(" outcome=CORRUPT reason=pattern_mismatch at=");
                out_dec(off as u64);
                out("\n");
                3
            } else if total > expected_len {
                // More survived than this call was told to expect, so the
                // volume is not describing this write: it carries a longer
                // fixture than EXPECTED_LEN (a reused image from a different
                // iteration count, for instance). Not PARTIAL -- that verdict
                // means *shorter*.
                out(" outcome=CAPPED reason=longer_than_expected\n");
                4
            } else if total >= cap && total < expected_len {
                // Hit the read bound before reaching EXPECTED_LEN or EOF --
                // refuse to guess which of PARTIAL/COMPLETE this is and report
                // it as its own, explicit outcome instead. Reachable only when
                // EXPECTED_LEN is at or above the ceiling.
                out(" outcome=CAPPED reason=read_bound_reached\n");
                4
            } else if total == expected_len {
                out(" outcome=COMPLETE\n");
                0
            } else {
                out(" outcome=PARTIAL\n");
                1
            };
            code
        }

        // `write_until_full PATH TAG [CHUNK]` -- fill the volume until a write
        // really fails, then certify the fill on the medium by streaming the
        // whole file back through a separate open. Only exit 0 proves
        // exhaustion; every other code says why the run does not, and the
        // contract is stated once, against the exit expression below.
        //
        // CHUNK (default 4096) is the granularity that matters to the caller.
        // `FatVol::grow_to` allocates `div_ceil(need_bytes, bytes_per_cluster)`
        // clusters, so a 4096-byte write on this fixture's 1024-byte clusters
        // stops at a 4-cluster boundary: the volume is left with up to 3 free
        // clusters, which is ample for a 40-byte journal record. A caller that
        // needs the volume genuinely exhausted -- the journal capacity case --
        // must pass a chunk that divides the cluster size, so the fill ends on
        // a cluster boundary and the last failing write consumes zero clusters
        // instead of leaving a partial one behind.
        "write_until_full" => {
            let path = arg_str(argv, 2).as_bytes();
            let tag = arg_str(argv, 3);
            let chunk_size = match arg_u64(argv, 4, 4096) {
                0 => 4096,
                n => n as usize,
            };
            let handle = match file_create(path) {
                Some(h) => h,
                None => {
                    out(tag);
                    out(": create failed\n");
                    // Its own code, because `1` says the opposite thing. `1`
                    // means "the cap was reached with no write failing", i.e.
                    // the volume is *larger* than the fixture, and folding a
                    // refused create into it made an exhausted volume report
                    // that it was too big.
                    //
                    // What `5` does **not** claim is that the volume is full.
                    // From userspace the create's error kind is not visible,
                    // so "the create was refused" is all this process can say:
                    // the volume may have no free cluster, or the medium may
                    // have failed. The caller holds the free-cluster
                    // measurement that separates the two and must do the
                    // classifying -- `write.disk_full` and
                    // `write_until_full_refused_reopen_is_uncertified` both do.
                    return 5;
                }
            };
            // A byte budget rather than a call count, so the cap means the same
            // thing at every chunk size and stays comfortably above the
            // fixture's capacity -- otherwise "cap reached" would silently
            // become the common outcome for small chunks.
            const BYTE_CAP: usize = 6 * 1024 * 1024;
            const MAX_CHUNK: usize = 4096;
            let chunk_size = chunk_size.min(MAX_CHUNK);
            let cap = (BYTE_CAP / chunk_size).max(16) as u32;
            let chunk = [0x7Eu8; MAX_CHUNK];
            let mut hit_failure = false;
            let mut iterations = 0u32;
            let mut written = 0usize;
            while iterations < cap {
                match file_write(handle, &chunk[..chunk_size]) {
                    Some(n) if n > 0 => {
                        iterations += 1;
                        written += n;
                    }
                    _ => {
                        hit_failure = true;
                        break;
                    }
                }
            }
            // Evidence that the volume was genuinely exhausted, not that the
            // very first write failed for an unrelated reason. The R13 defect
            // (directory entries past the first sector were unwritable) made
            // the 17th root-directory entry's first write fail immediately,
            // so this command used to exit 0 with ZERO bytes written and the
            // caller's "disk full" assertion passed for the wrong reason. A
            // real capacity limit is only proven if at least one write
            // succeeded before the failure.
            let progress = iterations > 0;
            // Close the write handle before the read-back so the read open is
            // the only handle on the path (avoids any same-process
            // double-open semantics) and the medium is flushed.
            let closed = handle_close(handle);

            // Certify the outcome on the medium, not just in these counters.
            // Reopen through a separate SYS_FILE_OPEN and stream the whole
            // file back: it must hold exactly the bytes the calls accepted,
            // all of them the 0x7E pattern, with a clean EOF. Two ways a
            // counter-only check passes vacuously are exactly what this
            // rejects: a run that never wrote anything at all (iterations =
            // 0, which is what an already-full volume produces -- the test
            // must not read that as "the disk filled up"), and a call that
            // declared one length while leaving a different extent on the
            // medium.
            let mut total = 0usize;
            let mut readback_attempted = false;
            let mut readback_ok = false;
            let mut read_close_confirmed = false;
            if closed {
                if let Some(rh) = file_open(path) {
                    let mut buf = [0u8; MAX_CHUNK];
                    let mut failed = false;
                    let mut bad_byte = false;
                    loop {
                        match file_read(rh, &mut buf) {
                            Some(0) => break,
                            Some(k) => {
                                if buf[..k].iter().any(|&b| b != 0x7E) {
                                    bad_byte = true;
                                }
                                total += k;
                            }
                            None => {
                                failed = true;
                                break;
                            }
                        }
                    }
                    // `rh` only ever read, so an unconfirmed close here cannot
                    // mean bytes failed to reach the device -- but it is a fact
                    // worth seeing, so it is reported rather than discarded.
                    read_close_confirmed = handle_close(rh);
                    readback_attempted = true;
                    readback_ok = !failed && !bad_byte && total == written;
                }
            }
            out(tag);
            out(": write_until_full iterations=");
            out_dec(iterations as u64);
            out(" chunk=");
            out_dec(chunk_size as u64);
            out(" written=");
            out_dec(written as u64);
            out(" readback=");
            out_dec(total as u64);
            out(" readback_ok=");
            out_dec(readback_ok as u64);
            out(" tried_readback=");
            out_dec(readback_attempted as u64);
            out(" read_close_ok=");
            out_dec(read_close_confirmed as u64);
            out(if hit_failure {
                if progress {
                    " (real failure hit after progress)\n"
                } else {
                    " (FIRST-WRITE FAILURE -- no progress, not genuine exhaustion)\n"
                }
            } else {
                " (cap reached, no failure observed -- inconclusive)\n"
            });
            // Exit codes, widest-reason-last so each is exclusive:
            //   0  wrote at least once, a write then failed, and the whole file
            //      streamed back the same length and pattern. The only pass.
            //   1  the chunk cap was reached with no write failing: this volume
            //      is larger than the fixture, so no capacity limit was shown.
            //   2  the very first write failed with zero progress -- an
            //      unusable path, not a full volume.
            //   3  the fill could not be certified on the medium: the write
            //      handle's flush went unconfirmed, or the reopen was refused.
            //      Deliberately not called corruption; this API cannot tell "the
            //      flush never ran" apart from "the bytes are wrong".
            //   4  the reopen ran and disagreed: length or content on the medium
            //      does not match what the writes accepted.
            //   5  the probe's own create was refused, so no write was ever
            //      attempted. Deliberately not 1: "the cap was reached with no
            //      write failing" claims the volume is *larger* than the
            //      fixture, which is the opposite of what a refused create
            //      suggests. Whether the volume is full or the medium failed
            //      is not decided here -- this process cannot see the error
            //      kind -- and the caller's free-cluster measurement is what
            //      decides it.
            if !hit_failure {
                1
            } else if !progress {
                2
            } else if !readback_attempted {
                out(tag);
                out(": the fill could not be certified -- no read-back was compared\n");
                3 // uncertified: NOT corruption, and deliberately not called that
            } else if !readback_ok {
                out(tag);
                out(": data read-back after fill did NOT match the written pattern\n");
                4 // the reopen ran, and the medium disagrees with the writes
            } else {
                0 // genuine exhaustion after real writes, certified on the medium
            }
        }

        // `write_when_go PATH SEED CHUNKS SIG_PORT GO_PORT TAG` -- a
        // concurrent-writer half. Creates PATH, announces "ready" on
        // SIG_PORT, then *blocks* on GO_PORT until the message "go" arrives;
        // only then does it write CHUNKS chunks of 1024 bytes, where the byte
        // at file offset `o` is `((SEED + o) & 0xff)`, yielding between
        // chunks, and closes (which flushes). The pattern is derived from the
        // offset and the seed alone, so the kernel-side test recomputes it
        // independently instead of trusting this process's own report.
        //
        // The blocking recv before any write is the barrier: the caller can
        // observe this process parked with a *zero-byte* file and release
        // several writers only once all of them are parked, so their write
        // phases really do overlap in separate processes. Exit 0 requires the
        // barrier to have been honoured, every byte accepted, and the close
        // to have succeeded.
        //
        // The announcement and the release travel on *separate* ports, and
        // that separation is what makes the barrier sound rather than merely
        // probable: `ipc_send` rendezvous-delivers to a waiting receiver but
        // otherwise queues the message, and `ipc_recv` drains that same queue
        // unconditionally -- so one port used in both directions lets this
        // process pop its *own* "ready" (observably: "barrier released with
        // the wrong message") whenever the caller is not parked in
        // `port_recv` at that instant. Nothing but "go" can ever arrive on
        // GO_PORT, so that interleaving does not exist.
        "write_when_go" => {
            let path = arg_str(argv, 2).as_bytes();
            let seed = arg_u64(argv, 3, 0) as usize;
            let chunks = arg_u64(argv, 4, 0) as usize;
            let sig_port = arg_u64(argv, 5, 0);
            let go_port = arg_u64(argv, 6, 0);
            let tag = arg_str(argv, 7);
            let handle = match file_create(path) {
                Some(h) => h,
                None => {
                    out(tag);
                    out(": create failed\n");
                    return 1;
                }
            };
            if ipc_send(sig_port, b"ready").is_none() {
                out(tag);
                out(": ready send failed\n");
                handle_close(handle);
                return 1;
            }
            let mut msg = [0u8; 64];
            let n = match ipc_recv(go_port, &mut msg) {
                Some(n) if n > 0 => n,
                _ => {
                    out(tag);
                    out(": barrier recv failed\n");
                    handle_close(handle);
                    return 1;
                }
            };
            if &msg[..n] != b"go" {
                out(tag);
                out(": barrier released with the wrong message\n");
                handle_close(handle);
                return 1;
            }
            let mut off = 0usize;
            let mut chunk = [0u8; 1024];
            for _ in 0..chunks {
                for (i, b) in chunk.iter_mut().enumerate() {
                    *b = ((seed + off + i) & 0xff) as u8;
                }
                let mut written = 0usize;
                while written < chunk.len() {
                    match file_write(handle, &chunk[written..]) {
                        Some(0) => {
                            out(tag);
                            out(": write returned 0 with data remaining at off=");
                            out_dec(off as u64);
                            out("\n");
                            handle_close(handle);
                            return 1;
                        }
                        Some(k) => written += k,
                        None => {
                            out(tag);
                            out(": write failed at off=");
                            out_dec(off as u64);
                            out("\n");
                            handle_close(handle);
                            return 1;
                        }
                    }
                }
                off += chunk.len();
                yield_();
            }
            let closed = handle_close(handle);
            out(tag);
            out(": write_when_go bytes=");
            out_dec(off as u64);
            out(" chunks=");
            out_dec(chunks as u64);
            out(if closed {
                " closed\n"
            } else {
                " close FAILED\n"
            });
            if closed {
                0
            } else {
                1
            }
        }

        // `hold_open PATH PORT TAG` -- the process-death-mid-write half.
        // Creates PATH, writes exactly 512 bytes of the fixture pattern
        // `byte[i] == i & 0xff`, announces "armed" on PORT -- so the signal is
        // proof that a real SYS_FILE_WRITE has already returned on a real
        // handle -- and then parks forever. It never closes, so nothing here
        // flushes: whatever the medium holds after the caller kills this
        // process is exactly what the kill-classification test inspects.
        "hold_open" => {
            let path = arg_str(argv, 2).as_bytes();
            let port = arg_u64(argv, 3, 0);
            let tag = arg_str(argv, 4);
            let handle = match file_create(path) {
                Some(h) => h,
                None => {
                    out(tag);
                    out(": create failed\n");
                    return 1;
                }
            };
            let mut chunk = [0u8; 512];
            for (i, b) in chunk.iter_mut().enumerate() {
                *b = (i & 0xff) as u8;
            }
            let mut written = 0usize;
            while written < chunk.len() {
                match file_write(handle, &chunk[written..]) {
                    Some(0) => {
                        out(tag);
                        out(": write returned 0 with data remaining\n");
                        handle_close(handle);
                        return 1;
                    }
                    Some(k) => written += k,
                    None => {
                        out(tag);
                        out(": write failed at written=");
                        out_dec(written as u64);
                        out("\n");
                        handle_close(handle);
                        return 1;
                    }
                }
            }
            if ipc_send(port, b"armed").is_none() {
                out(tag);
                out(": armed send failed\n");
                handle_close(handle);
                return 1;
            }
            out(tag);
            out(": hold_open armed bytes=");
            out_dec(written as u64);
            out(" pid=");
            out_dec(getpid());
            out("\n");
            loop {
                sleep_ticks(100_000);
            }
        }

        // `read_pattern_file PATH EXPECT_LEN TAG` -- same shape as `read_file`
        // but for the fixture's multi-cluster files, whose content is the
        // `byte[i] == i & 0xff` pattern rather than fixed text (see
        // `xtask/src/fatfs_fixture.rs`). Verifies the exact length, the
        // pattern, and that two reads past EOF both return 0 (not an error,
        // and not a resumed short read) -- the EOF contract this checkpoint
        // is required to prove, not just imply.
        // `independent_offsets_probe PATH TAG` -- opens PATH twice (two
        // separate SYS_FILE_OPEN calls, two separate capability Handles)
        // and interleaves reads between them, proving each keeps its own
        // cursor: handle A reads bytes [0,8), handle B (opened after A but
        // before A reads anything) also starts at byte 0 and reads [0,4),
        // then A reads its next chunk [8,16) -- A's position must reflect
        // only A's own prior reads, not B's. PATH's content must be the
        // `byte[i] == i & 0xff` pattern (see read_pattern_file) so exact
        // byte values are checkable without needing separate fixed text.
        "independent_offsets_probe" => {
            let path = arg_str(argv, 2).as_bytes();
            let tag = arg_str(argv, 3);
            let ha = match file_open(path) {
                Some(h) => h,
                None => {
                    out(tag);
                    out(": open A failed\n");
                    return 1;
                }
            };
            let mut buf_a1 = [0u8; 8];
            if file_read(ha, &mut buf_a1) != Some(8) {
                out(tag);
                out(": A first read failed\n");
                return 1;
            }
            let hb = match file_open(path) {
                Some(h) => h,
                None => {
                    out(tag);
                    out(": open B failed\n");
                    handle_close(ha);
                    return 1;
                }
            };
            let mut buf_b1 = [0u8; 4];
            if file_read(hb, &mut buf_b1) != Some(4) {
                out(tag);
                out(": B first read failed\n");
                handle_close(ha);
                handle_close(hb);
                return 1;
            }
            let mut buf_a2 = [0u8; 8];
            if file_read(ha, &mut buf_a2) != Some(8) {
                out(tag);
                out(": A second read failed\n");
                handle_close(ha);
                handle_close(hb);
                return 1;
            }
            let closed = handle_close(ha) && handle_close(hb);

            let a_ok = buf_a1
                .iter()
                .enumerate()
                .all(|(i, b)| *b == (i & 0xff) as u8)
                && buf_a2
                    .iter()
                    .enumerate()
                    .all(|(i, b)| *b == ((8 + i) & 0xff) as u8);
            let b_ok = buf_b1
                .iter()
                .enumerate()
                .all(|(i, b)| *b == (i & 0xff) as u8);

            out(tag);
            if a_ok && b_ok && closed {
                out(": independent_offsets_probe ok -- A's cursor unaffected by B's reads\n");
                0
            } else {
                out(": independent_offsets_probe MISMATCH -- a_ok=");
                out_dec(a_ok as u64);
                out(" b_ok=");
                out_dec(b_ok as u64);
                out("\n");
                1
            }
        }

        "read_pattern_file" => {
            let path = arg_str(argv, 2).as_bytes();
            let expect_len = arg_u64(argv, 3, 0) as usize;
            let tag = arg_str(argv, 4);
            let handle = match file_open(path) {
                Some(h) => h,
                None => {
                    out(tag);
                    out(": open failed\n");
                    return 1;
                }
            };
            let mut total = 0usize;
            let mut pattern_ok = true;
            loop {
                let mut chunk = [0u8; 256];
                match file_read(handle, &mut chunk) {
                    Some(0) => break,
                    Some(n) => {
                        for (i, b) in chunk[..n].iter().enumerate() {
                            if *b != ((total + i) & 0xff) as u8 {
                                pattern_ok = false;
                            }
                        }
                        total += n;
                    }
                    None => {
                        out(tag);
                        out(": read failed\n");
                        handle_close(handle);
                        return 1;
                    }
                }
            }
            // EOF must stay EOF, not flip to an error or resume data, on a
            // second read past the end.
            let mut probe = [0u8; 16];
            let eof_again = file_read(handle, &mut probe) == Some(0);
            let closed = handle_close(handle);
            out(tag);
            if total == expect_len && pattern_ok && eof_again && closed {
                out(": read_pattern_file ok len=");
                out_dec(total as u64);
                out("\n");
                0
            } else {
                out(": read_pattern_file MISMATCH len=");
                out_dec(total as u64);
                out(" pattern_ok=");
                out_dec(pattern_ok as u64);
                out(" eof_again=");
                out_dec(eof_again as u64);
                out(" closed=");
                out_dec(closed as u64);
                out("\n");
                1
            }
        }

        // `open_missing PATH TAG` -- SYS_FILE_OPEN on a path that does not
        // exist must fail, not silently succeed on some other file.
        "open_missing" => {
            let path = arg_str(argv, 2).as_bytes();
            let tag = arg_str(argv, 3);
            let opened = file_open(path).is_some();
            out(tag);
            out(if opened {
                ": nonexistent path ACCEPTED\n"
            } else {
                ": nonexistent path correctly rejected\n"
            });
            if opened {
                1
            } else {
                0
            }
        }

        // `file_probe VALUE EXPECT TAG` -- same shape as `ipc_probe_send`,
        // for SYS_FILE_READ: VALUE is whatever the caller wants tried as a0
        // (a raw guess, another process's real file handle, a stale closed
        // handle, or -- reusing this same primitive from the IPC side -- a
        // live IPC port handle, to prove the object-kind check rejects a
        // handle of the wrong kind in both directions). EXPECT is "reject"
        // or "accept".
        "file_probe" => {
            let value = arg_u64(argv, 2, 0);
            let expect_reject = arg_str(argv, 3) == "reject";
            let tag = arg_str(argv, 4);
            let mut buf = [0u8; 16];
            let accepted = file_read(value, &mut buf).is_some();
            out(tag);
            out(": file_probe value=");
            out_hex(value);
            out(if accepted {
                " accepted\n"
            } else {
                " rejected\n"
            });
            if accepted == expect_reject {
                1
            } else {
                0
            }
        }

        // `file_close_then_probe VALUE TAG` -- closes VALUE (a real file
        // handle this process holds) via SYS_HANDLE_CLOSE, then immediately
        // `file_double_close PATH TAG` -- opens PATH, closes the resulting
        // handle once (expected to succeed), then calls SYS_HANDLE_CLOSE on
        // the exact same numeric value again. C6/reliability checkpoint
        // (2026-09-15): file.stale_handle_rejected only ever closes a File
        // handle once and then probes a *read*; nothing exercised a second
        // *close* call on the same handle. The first close already retires
        // the handle-table slot (kernel/src/proc.rs close_handle), so a
        // second close must fail cleanly (the packed generation no longer
        // matches), not silently "succeed" again or double-release
        // whatever the slot now names (which could be a completely
        // different, freshly reused File after the first close's slot was
        // handed to someone else).
        "file_double_close" => {
            let path = arg_str(argv, 2).as_bytes();
            let tag = arg_str(argv, 3);
            let handle = match file_open(path) {
                Some(h) => h,
                None => {
                    out(tag);
                    out(": open failed
");
                    return 1;
                }
            };
            let first = handle_close(handle);
            let second = handle_close(handle);
            out(tag);
            out(": first=");
            out_dec(first as u64);
            out(" second=");
            out_dec(second as u64);
            out(if first && !second {
                " double-close correctly rejected
"
            } else {
                " double-close hazard
"
            });
            if first && !second {
                0
            } else {
                1
            }
        }

        // tries file_read on the same, now-stale value. Always expects
        // rejection.
        "file_close_then_probe" => {
            let value = arg_u64(argv, 2, 0);
            let tag = arg_str(argv, 3);
            let closed = handle_close(value);
            let mut buf = [0u8; 16];
            let accepted = file_read(value, &mut buf).is_some();
            out(tag);
            out(": closed=");
            out_dec(closed as u64);
            out(if accepted {
                " stale handle still accepted\n"
            } else {
                " stale handle correctly rejected\n"
            });
            if closed && !accepted {
                0
            } else {
                1
            }
        }

        // `file_open_loop COUNT PATH TAG` -- opens PATH up to COUNT times
        // without closing any of them, stopping at the first failure (or at
        // COUNT if every open succeeded), then closes every handle it did
        // get before returning. Proves real quota exhaustion when COUNT
        // exceeds the kernel's fixed `MAX_OPEN_FILES` pool -- and, by
        // closing everything it opened, that repeating the whole loop does
        // not leave the pool any smaller than it started (checked by the
        // caller comparing `fileio::open_count()` before and after).
        "file_open_loop" => {
            let count = arg_u64(argv, 2, 0);
            let path = arg_str(argv, 3).as_bytes();
            let tag = arg_str(argv, 4);
            let mut handles = [0u64; 64];
            let mut opened = 0usize;
            for _ in 0..count {
                match file_open(path) {
                    Some(h) => {
                        handles[opened] = h;
                        opened += 1;
                    }
                    None => break,
                }
            }
            let hit_limit = (opened as u64) < count;
            for h in &handles[..opened] {
                handle_close(*h);
            }
            out(tag);
            out(": file_open_loop opened=");
            out_dec(opened as u64);
            out(" requested=");
            out_dec(count);
            out(if hit_limit {
                " (limit hit)\n"
            } else {
                " (no limit hit)\n"
            });
            if hit_limit {
                0
            } else {
                1
            }
        }

        // `file_open_and_hang PATH TAG` -- opens PATH and never closes it,
        // then parks forever. Used by a kernel-side test that kills this
        // process from outside while the file is still open, to prove
        // `proc::reap` reclaims the file-table slot a dead process leaves
        // behind.
        "file_open_and_hang" => {
            let path = arg_str(argv, 2).as_bytes();
            let tag = arg_str(argv, 3);
            match file_open(path) {
                Some(_h) => {
                    out(tag);
                    out(": file_open_and_hang opened, parking\n");
                }
                None => {
                    out(tag);
                    out(": file_open_and_hang open failed\n");
                    return 1;
                }
            }
            loop {
                sleep_ticks(1_000_000);
            }
        }

        _ => {
            out("schedtask: unknown mode\n");
            2
        }
    }
}

/// Run the register/flag probe and report every number it produced.
///
/// `argv`: `probe TARGET [spin_iters] [max_rounds] [tag]`.
fn run_probe(argv: *const *const u8) -> isize {
    let target = arg_u64(argv, 2, 3);
    let spin = arg_u64(argv, 3, 400_000);
    let rounds = arg_u64(argv, 4, 4_096);
    let tag = arg_str(argv, 5);
    let pid = getpid() as u64;

    let mut results = [0u64; OUT_LEN];
    // SAFETY: `probe_spin` is self-contained: it builds its own stack frame,
    // restores every callee-saved register it overwrites, is bounded by
    // `max_rounds`, and returns a code instead of faulting. `out` is this
    // frame's own array and is written by that routine, read here after it
    // returns.
    let code = unsafe { probe_spin(target, rounds, spin, pid, results.as_mut_ptr()) };
    let detail = results[OUT_DETAIL];
    let before = results[OUT_FLAGS_BEFORE];
    let after = results[OUT_FLAGS_AFTER];
    let used = results[OUT_ROUNDS];

    out(tag);
    out(": probe target=");
    out_dec(target);
    out(" rounds=");
    out_dec(used);
    out("/");
    out_dec(rounds);
    out(" spin=");
    out_dec(spin);
    out("\n");
    out(tag);
    out(": probe rflags before=");
    out_hex(before);
    out(" after=");
    out_hex(after);
    out(" detail=");
    out_hex(detail);
    out("\n");

    match code {
        PROBE_OK => {
            out(tag);
            out(": probe ok - 15 GPRs, DF preserved, IOPL/NT/RF clear\n");
            0
        }
        PROBE_GPR => {
            out(tag);
            out(": probe FAILED - register index ");
            out_dec(detail);
            out(" lost its sentinel\n");
            6
        }
        PROBE_DF => {
            out(tag);
            out(": probe FAILED - the Direction Flag did not survive (rflags=");
            out_hex(detail);
            out(")\n");
            6
        }
        PROBE_PRIV_FLAGS => {
            out(tag);
            out(": probe FAILED - a privileged flag came back set (rflags=");
            out_hex(detail);
            out(")\n");
            7
        }
        PROBE_TIMEOUT => {
            out(tag);
            out(": probe INCONCLUSIVE - only ");
            out_dec(detail);
            out(" of ");
            out_dec(target);
            out(" preemptions in ");
            out_dec(used);
            out(" rounds\n");
            8
        }
        PROBE_IOPL_ESCAPE => {
            out(tag);
            out(": probe FAILED - Ring 3 raised its own IOPL (rflags=");
            out_hex(detail);
            out(")\n");
            9
        }
        PROBE_SEGMENTS => {
            out(tag);
            out(": probe FAILED - a segment selector changed (selector=");
            out_hex(detail);
            out(")\n");
            7
        }
        PROBE_RETVAL => {
            out(tag);
            out(": probe FAILED - a syscall return value was lost (rax=");
            out_hex(detail);
            out(")\n");
            9
        }
        other => {
            out(tag);
            out(": probe FAILED - unknown code ");
            out_dec(other);
            out("\n");
            9
        }
    }
}

// ── The register/flag probe ────────────────────────────────────────────────
//
// `(target, max_rounds, spin_iters, expected_pid) -> code`
//
// One round:
//
//   1. try to raise IOPL / NT / RF with `popfq` and record what stuck;
//   2. set DF;
//   3. load a distinct sentinel into every one of the fifteen GPRs;
//   4. spin — this is the window a preemption lands in, with DF set and the
//      sentinels live;
//   5. verify all fifteen, then read RFLAGS back and check the flag policy;
//   6. call the kernel twice: once for a value the caller can predict (the
//      pid, so a lost syscall return is detectable) and once for the
//      preemption counter that decides whether the round budget is spent.
//
// The whole point is step 4. A timer interrupt taken there has to save and
// restore all fifteen registers, the Direction Flag, and whatever the flag
// policy says Ring 3 may not set; anything less shows up as a non-zero code.
core::arch::global_asm!(
    r#"
    .text
    .global probe_spin
    .align 16

probe_spin:
    # SysV ABI (this image is x86_64-unknown-none): rdi = target,
    # rsi = max_rounds, rdx = spin_iters, rcx = expected pid, r8 = results.
    push rbp
    push rbx
    push r12
    push r13
    push r14
    push r15
    push rdi
    push rsi
    sub rsp, 512

    mov [rsp + 0], rdi                  # target
    mov [rsp + 8], rsi                  # max_rounds
    mov [rsp + 16], rdx                 # spin_iters
    mov [rsp + 24], rcx                 # expected pid
    mov [rsp + 216], r8                 # results pointer
    mov qword ptr [rsp + 32], 0         # rounds done
    mov qword ptr [rsp + 232], 0        # preemptions observed so far

    # The segment state this thread was entered with. CS/DS/ES/SS are readable
    # in 64-bit mode (a segment register moves zero-extended into a GPR), so
    # "the selectors are what they were, and they are Ring 3 selectors" is a
    # checkable claim across a switch rather than an assumption.
    mov rax, cs
    mov [rsp + 240], rax
    mov rax, ds
    mov [rsp + 248], rax
    mov rax, es
    mov [rsp + 256], rax
    mov rax, ss
    mov [rsp + 264], rax
    mov rax, [rsp + 240]
    and rax, 3
    cmp rax, 3                          # CS.RPL must be 3
    jne 12f
    mov rax, [rsp + 264]
    and rax, 3
    cmp rax, 3                          # SS.RPL must be 3
    jne 12f

    # Golden table at [rsp + 64 .. rsp + 184], one sentinel per GPR, in the
    # order the checks below name them.
    mov rax, 0xA5A5000000000001
    mov [rsp + 64 + 0], rax
    mov rax, 0xA5A5000000000002
    mov [rsp + 64 + 8], rax
    mov rax, 0xA5A5000000000003
    mov [rsp + 64 + 16], rax
    mov rax, 0xA5A5000000000004
    mov [rsp + 64 + 24], rax
    mov rax, 0xA5A5000000000005
    mov [rsp + 64 + 32], rax
    mov rax, 0xA5A5000000000006
    mov [rsp + 64 + 40], rax
    mov rax, 0xA5A5000000000007
    mov [rsp + 64 + 48], rax
    mov rax, 0xA5A5000000000008
    mov [rsp + 64 + 56], rax
    mov rax, 0xA5A5000000000009
    mov [rsp + 64 + 64], rax
    mov rax, 0xA5A500000000000A
    mov [rsp + 64 + 72], rax
    mov rax, 0xA5A500000000000B
    mov [rsp + 64 + 80], rax
    mov rax, 0xA5A500000000000C
    mov [rsp + 64 + 88], rax
    mov rax, 0xA5A500000000000D
    mov [rsp + 64 + 96], rax
    mov rax, 0xA5A500000000000E
    mov [rsp + 64 + 104], rax
    mov rax, 0xA5A500000000000F
    mov [rsp + 64 + 112], rax

1:
    # ── segment state ─────────────────────────────────────────────────────
    # Checked here, at the top of a round, because that is the one point that
    # is unambiguously on the far side of whatever the kernel did last: either
    # we have just been resumed from a switch, or we are about to set the
    # sentinels and open a new window.
    mov rax, cs
    cmp rax, [rsp + 240]
    jne 12f
    mov rax, ds
    cmp rax, [rsp + 248]
    jne 12f
    mov rax, es
    cmp rax, [rsp + 256]
    jne 12f
    mov rax, ss
    cmp rax, [rsp + 264]
    jne 12f

    # ── Did the kernel take the CPU since the last window? ────────────────
    #
    # This is the only place the flag policy can be checked honestly. NT is
    # settable from Ring 3 with `popfq`, so a window that no interrupt landed
    # in legitimately ends with NT still set — nothing has had a chance to
    # clear it. But a *resume* hands back exactly what the kernel allows: if
    # the preemption counter moved, we were switched out and back, and the
    # RFLAGS we are holding now came from a return path rather than from us.
    call probe_preemptions
    and rax, 0xFFFF                     # the preemptions field
    mov r9, rax
    mov r10, [rsp + 232]
    cmp r9, r10
    jbe 4f                              # nothing new: no resume to check
    mov [rsp + 232], r9
    pushfq
    pop rax
    mov [rsp + 56], rax                 # the restored RFLAGS, for the record
    test rax, 0x7000                    # IOPL or NT must not come back
    jnz 7f
    test rax, 0x10000                   # RF must not come back
    jnz 7f
    cmp r9, [rsp + 0]
    jae 3f                              # target reached, and the flags with it
4:
    # Round budget, so a host on which the timer never lands in the window
    # reports "inconclusive" instead of spinning forever.
    mov rax, [rsp + 32]
    inc rax
    mov [rsp + 32], rax
    cmp rax, [rsp + 8]
    jae 8f

    # ── 1. try to widen our own privilege ──────────────────────────────────
    # DF = 1 << 10 (0x400) is set separately below; what is OR'd in here are
    # the three bits a Ring-3 context must not be able to widen itself with:
    # IOPL = 3 << 12 (0x3000), NT = 1 << 14 (0x4000), RF = 1 << 16 (0x10000).
    # Whatever `popfq` lets through is recorded, so the "before" value says
    # what Ring 3 could set at all.
    pushfq
    pop rax
    or rax, 0x3000
    or rax, 0x4000
    or rax, 0x10000
    push rax
    popfq
    pushfq
    pop rax
    mov [rsp + 48], rax
    test rax, 0x3000                    # IOPL must not move at CPL 3
    jnz 9f                              # PROBE_IOPL_ESCAPE

    # ── 2. the Direction Flag is set for the whole window ──────────────────
    std

    # ── 3. sentinels ──────────────────────────────────────────────────────
    mov rax, [rsp + 64 + 0]
    mov rbx, [rsp + 64 + 8]
    mov rcx, [rsp + 64 + 16]
    mov rdx, [rsp + 64 + 24]
    mov rsi, [rsp + 64 + 32]
    mov rdi, [rsp + 64 + 40]
    mov r8,  [rsp + 64 + 48]
    mov r9,  [rsp + 64 + 56]
    mov r10, [rsp + 64 + 64]
    mov r11, [rsp + 64 + 72]
    mov r12, [rsp + 64 + 80]
    mov r13, [rsp + 64 + 88]
    mov r14, [rsp + 64 + 96]
    mov r15, [rsp + 64 + 104]
    mov rbp, [rsp + 64 + 112]

    # ── 4. the window a preemption lands in ───────────────────────────────
    #
    # The counter is a memory slot, not a register: every one of the fifteen
    # GPRs is holding a sentinel by now, and spending one on the loop count
    # would make this round's own check report a corruption it caused.
    mov rax, [rsp + 16]
    mov [rsp + 224], rax
    # RAX was just spent setting the counter up; it is a sentinel register
    # like every other one here, so it is reloaded before the window opens.
    mov rax, [rsp + 64 + 0]
2:  dec qword ptr [rsp + 224]
    jnz 2b

    # ── 5a. every register, with DF still set ─────────────────────────────
    mov qword ptr [rsp + 40], 1
    cmp rax, [rsp + 64 + 0]
    jne 11f
    mov qword ptr [rsp + 40], 2
    cmp rbx, [rsp + 64 + 8]
    jne 11f
    mov qword ptr [rsp + 40], 3
    cmp rcx, [rsp + 64 + 16]
    jne 11f
    mov qword ptr [rsp + 40], 4
    cmp rdx, [rsp + 64 + 24]
    jne 11f
    mov qword ptr [rsp + 40], 5
    cmp rsi, [rsp + 64 + 32]
    jne 11f
    mov qword ptr [rsp + 40], 6
    cmp rdi, [rsp + 64 + 40]
    jne 11f
    mov qword ptr [rsp + 40], 7
    cmp r8, [rsp + 64 + 48]
    jne 11f
    mov qword ptr [rsp + 40], 8
    cmp r9, [rsp + 64 + 56]
    jne 11f
    mov qword ptr [rsp + 40], 9
    cmp r10, [rsp + 64 + 64]
    jne 11f
    mov qword ptr [rsp + 40], 10
    cmp r11, [rsp + 64 + 72]
    jne 11f
    mov qword ptr [rsp + 40], 11
    cmp r12, [rsp + 64 + 80]
    jne 11f
    mov qword ptr [rsp + 40], 12
    cmp r13, [rsp + 64 + 88]
    jne 11f
    mov qword ptr [rsp + 40], 13
    cmp r14, [rsp + 64 + 96]
    jne 11f
    mov qword ptr [rsp + 40], 14
    cmp r15, [rsp + 64 + 104]
    jne 11f
    mov qword ptr [rsp + 40], 15
    cmp rbp, [rsp + 64 + 112]
    jne 11f
    mov qword ptr [rsp + 40], 0

    # ── 5b. the Direction Flag, which is ordinary user state ──────────────
    pushfq
    pop rax
    mov [rsp + 56], rax
    test rax, 0x400                     # DF: ours, and it must survive
    jz 6f
    cld

    # ── 6a. a predictable syscall return value ────────────────────────────
    # A preemption deferred out of the syscall window is honoured at the
    # syscall exit, and the one thing that exit carries is RAX.
    call probe_getpid
    cmp rax, [rsp + 24]
    jne 5f

    # ── 6b. the callee-saved set, across the two calls ────────────────────
    mov qword ptr [rsp + 40], 2
    cmp rbx, [rsp + 64 + 8]
    jne 11f
    mov qword ptr [rsp + 40], 11
    cmp r12, [rsp + 64 + 80]
    jne 11f
    mov qword ptr [rsp + 40], 12
    cmp r13, [rsp + 64 + 88]
    jne 11f
    mov qword ptr [rsp + 40], 13
    cmp r14, [rsp + 64 + 96]
    jne 11f
    mov qword ptr [rsp + 40], 14
    cmp r15, [rsp + 64 + 104]
    jne 11f
    mov qword ptr [rsp + 40], 15
    cmp rbp, [rsp + 64 + 112]
    jne 11f
    mov qword ptr [rsp + 40], 0
    jmp 1b

3:
    mov qword ptr [rsp + 40], 0         # PROBE_OK, no detail
    xor eax, eax
    jmp 10f
5:
    mov [rsp + 40], rax                 # detail = the RAX we got back
    mov eax, 6                          # PROBE_RETVAL
    jmp 10f
6:
    mov rcx, [rsp + 56]
    mov [rsp + 40], rcx                 # detail = the RFLAGS we read
    mov eax, 2                          # PROBE_DF
    jmp 10f
7:
    mov rcx, [rsp + 56]
    mov [rsp + 40], rcx                 # detail = the restored RFLAGS
    mov eax, 3                          # PROBE_PRIV_FLAGS
    jmp 10f
8:
    call probe_preemptions
    and rax, 0xFFFF
    mov [rsp + 40], rax                 # detail = how far it got
    mov eax, 4                          # PROBE_TIMEOUT
    jmp 10f
9:
    mov rcx, [rsp + 48]
    mov [rsp + 40], rcx                 # detail = the RFLAGS that let IOPL move
    mov eax, 5                          # PROBE_IOPL_ESCAPE
    jmp 10f
11:
    mov eax, 1                          # PROBE_GPR, detail already = index
    jmp 10f
12:
    mov [rsp + 40], rax                 # detail = the selector we read
    mov eax, 7                          # PROBE_SEGMENTS
    jmp 10f
10:
    # Publish the diagnostics the caller prints. Every path funnels through
    # here, so a failure always arrives with the numbers that explain it. They
    # go into the caller's array rather than into statics: this image's data
    # and bss are mapped without the write bit (text and data share a page and
    # the loader lets "executable" win), so a store to a static faults.
    mov r8, [rsp + 216]
    mov rcx, [rsp + 40]
    mov [r8 + 0], rcx                   # detail
    mov rcx, [rsp + 48]
    mov [r8 + 8], rcx                   # rflags before the window
    mov rcx, [rsp + 56]
    mov [r8 + 16], rcx                  # rflags after (or as restored)
    mov rcx, [rsp + 32]
    mov [r8 + 24], rcx                  # rounds
    add rsp, 512
    pop rsi
    pop rdi
    pop r15
    pop r14
    pop r13
    pop r12
    pop rbx
    pop rbp
    ret
"#
);

extern "C" {
    fn fpu_snapshot_entry(out_xmm: *mut u64, out_ymm: *mut u64, out_ctrl: *mut u64, use_avx: u64);
    fn fpu_probe_spin(
        target: u64,
        max_rounds: u64,
        spin_iters: u64,
        salt: u64,
        use_avx: u64,
        out: *mut u64,
    ) -> u64;
    fn fpu_noise_loop(rounds: u64, yield_every: u64, salt: u64, use_avx: u64);
}

const FPU_OUT_DETAIL: usize = 0;
const FPU_OUT_ROUNDS: usize = 1;
const FPU_OUT_PREEMPTS: usize = 2;
const FPU_OUT_MXCSR: usize = 3;
const FPU_OUT_LEN: usize = 4;

fn run_fpu_entry(argv: *const *const u8) -> isize {
    let poison = arg_u64(argv, 2, 0xDEAD_BEEF_CAFE_0000);
    let feats = userlib::cpu_features();
    let use_avx = (feats & userlib::CPU_FEAT_AVX_SAVED) != 0;
    let mut xmm = [0u64; 32];
    let mut ymm = [0u64; 64];
    let mut ctrl = [0u64; 2]; // [0]=fcw, [1]=mxcsr

    unsafe {
        fpu_snapshot_entry(
            xmm.as_mut_ptr(),
            ymm.as_mut_ptr(),
            ctrl.as_mut_ptr(),
            use_avx as u64,
        );
    }

    let fcw = (ctrl[0] & 0xFFFF) as u16;
    let mxcsr = (ctrl[1] & 0xFFFF_FFFF) as u32;
    let mut leaked = false;
    for w in xmm.iter().copied() {
        if w != 0 && (w & 0xFFFF_FFFF_FFFF_0000) == (poison & 0xFFFF_FFFF_FFFF_0000) {
            leaked = true;
        }
    }
    if use_avx {
        for w in ymm.iter().copied() {
            if w != 0 && (w & 0xFFFF_FFFF_FFFF_0000) == (poison & 0xFFFF_FFFF_FFFF_0000) {
                leaked = true;
            }
        }
    }

    out("fpu_entry: feats=");
    out_hex(feats);
    out(" fcw=");
    out_hex(fcw as u64);
    out(" mxcsr=");
    out_hex(mxcsr as u64);
    out(" leaked=");
    out_dec(leaked as u64);
    out("\n");

    if fcw == 0x037F && mxcsr == 0x1F80 && !leaked {
        0
    } else {
        6
    }
}

fn run_fpu_probe(argv: *const *const u8) -> isize {
    let target = arg_u64(argv, 2, 4);
    let rounds = arg_u64(argv, 3, 4_096);
    let spin = arg_u64(argv, 4, 200_000);
    let salt = arg_u64(argv, 5, 0x1357_9BDF_2468_ACE0);
    let tag = arg_str(argv, 6);

    let feats = userlib::cpu_features();
    let use_avx = (feats & userlib::CPU_FEAT_AVX_SAVED) != 0;
    let mut results = [0u64; FPU_OUT_LEN];

    let code = unsafe {
        fpu_probe_spin(
            target,
            rounds,
            spin,
            salt,
            use_avx as u64,
            results.as_mut_ptr(),
        )
    };

    out(tag);
    out(": fpu_probe code=");
    out_dec(code);
    out(" detail=");
    out_hex(results[FPU_OUT_DETAIL]);
    out(" rounds=");
    out_dec(results[FPU_OUT_ROUNDS]);
    out(" preempts=");
    out_dec(results[FPU_OUT_PREEMPTS]);
    out(" mxcsr=");
    out_hex(results[FPU_OUT_MXCSR]);
    out(" avx=");
    out_dec(use_avx as u64);
    out("\n");

    if code == 0 {
        0
    } else {
        (code + 10) as isize
    }
}

fn run_fpu_noise(argv: *const *const u8) -> isize {
    let rounds = arg_u64(argv, 2, 200_000);
    let yield_every = arg_u64(argv, 3, 64);
    let salt = arg_u64(argv, 4, 0xDEAD_BEEF_CAFE_0000);
    let feats = userlib::cpu_features();
    let use_avx = (feats & userlib::CPU_FEAT_AVX_SAVED) != 0;
    unsafe {
        fpu_noise_loop(rounds, yield_every, salt, use_avx as u64);
    }
    0
}

core::arch::global_asm!(
    r#"
    .text
    .global fpu_snapshot_entry
    .align 16
fpu_snapshot_entry:
    # SysV ABI: rdi = out_xmm (256B), rsi = out_ymm (512B), rdx = out_ctrl (16B), rcx = use_avx
    sub rsp, 24
    fnstcw word ptr [rsp]
    movzx rax, word ptr [rsp]
    mov [rdx + 0], rax
    stmxcsr dword ptr [rsp + 8]
    mov eax, dword ptr [rsp + 8]
    mov [rdx + 8], rax
    add rsp, 24

    test rcx, rcx
    jnz 1f
    movdqu [rdi + 0*16], xmm0
    movdqu [rdi + 1*16], xmm1
    movdqu [rdi + 2*16], xmm2
    movdqu [rdi + 3*16], xmm3
    movdqu [rdi + 4*16], xmm4
    movdqu [rdi + 5*16], xmm5
    movdqu [rdi + 6*16], xmm6
    movdqu [rdi + 7*16], xmm7
    movdqu [rdi + 8*16], xmm8
    movdqu [rdi + 9*16], xmm9
    movdqu [rdi + 10*16], xmm10
    movdqu [rdi + 11*16], xmm11
    movdqu [rdi + 12*16], xmm12
    movdqu [rdi + 13*16], xmm13
    movdqu [rdi + 14*16], xmm14
    movdqu [rdi + 15*16], xmm15
    ret
1:
    vmovdqu [rsi + 0*32], ymm0
    vmovdqu [rsi + 1*32], ymm1
    vmovdqu [rsi + 2*32], ymm2
    vmovdqu [rsi + 3*32], ymm3
    vmovdqu [rsi + 4*32], ymm4
    vmovdqu [rsi + 5*32], ymm5
    vmovdqu [rsi + 6*32], ymm6
    vmovdqu [rsi + 7*32], ymm7
    vmovdqu [rsi + 8*32], ymm8
    vmovdqu [rsi + 9*32], ymm9
    vmovdqu [rsi + 10*32], ymm10
    vmovdqu [rsi + 11*32], ymm11
    vmovdqu [rsi + 12*32], ymm12
    vmovdqu [rsi + 13*32], ymm13
    vmovdqu [rsi + 14*32], ymm14
    vmovdqu [rsi + 15*32], ymm15
    vzeroupper
    ret

    .global fpu_probe_spin
    .align 16
fpu_probe_spin:
    # rdi=target, rsi=max_rounds, rdx=spin_iters, rcx=salt, r8=use_avx, r9=out
    push rbp
    mov rbp, rsp
    push rbx
    push r12
    push r13
    push r14
    push r15

    # Allocate 1280 bytes aligned to 64 on stack:
    #   [r15 + 0..512):   expected ymm0..15 (or xmm0..15 in 16-byte slots if !avx)
    #   [r15 + 512..1024): observed ymm0..15
    #   [r15 + 1024]: f64 pi constant
    #   [r15 + 1032]: f64 observed st0
    #   [r15 + 1040]: u32 custom_mxcsr (0x7F80)
    #   [r15 + 1044]: u32 observed mxcsr
    #   [r15 + 1048]: u32 default_mxcsr (0x1F80)
    sub rsp, 1280
    and rsp, -64
    mov r15, rsp

    mov r12, rdi        # target preemptions
    mov r13, rsi        # max rounds
    mov r14, rdx        # spin_iters
    # Push immutable metadata onto rbp frame or r15 + 1056..
    mov [r15 + 1056], rcx   # salt
    mov [r15 + 1064], r8    # use_avx
    mov [r15 + 1072], r9    # out ptr
    mov qword ptr [r15 + 1080], 0   # round counter

    mov rax, 0x400921FB54442D18
    mov [r15 + 1024], rax
    mov dword ptr [r15 + 1040], 0x7F80
    mov dword ptr [r15 + 1048], 0x1F80

    # Fill 512 bytes of distinct expected vector data in [r15 + 0..512)
    xor rbx, rbx
    mov r11, 0x9E3779B97F4A7C15
.Lfpu_fill:
    mov rax, [r15 + 1056]
    mov rdx, rbx
    shl rdx, 12
    xor rax, rdx
    add rax, r11
    mov [r15 + rbx*8], rax
    inc rbx
    cmp rbx, 64
    jb .Lfpu_fill

    # Set x87 ST0 and non-default MXCSR
    fninit
    fld qword ptr [r15 + 1024]
    ldmxcsr dword ptr [r15 + 1040]

    # Load sentinels into all 16 vector registers
    cmp qword ptr [r15 + 1064], 0
    jne .Lfpu_load_avx
    movdqu xmm0,  [r15 + 0*16]
    movdqu xmm1,  [r15 + 1*16]
    movdqu xmm2,  [r15 + 2*16]
    movdqu xmm3,  [r15 + 3*16]
    movdqu xmm4,  [r15 + 4*16]
    movdqu xmm5,  [r15 + 5*16]
    movdqu xmm6,  [r15 + 6*16]
    movdqu xmm7,  [r15 + 7*16]
    movdqu xmm8,  [r15 + 8*16]
    movdqu xmm9,  [r15 + 9*16]
    movdqu xmm10, [r15 + 10*16]
    movdqu xmm11, [r15 + 11*16]
    movdqu xmm12, [r15 + 12*16]
    movdqu xmm13, [r15 + 13*16]
    movdqu xmm14, [r15 + 14*16]
    movdqu xmm15, [r15 + 15*16]
    jmp .Lfpu_loop

.Lfpu_load_avx:
    vmovdqu ymm0,  [r15 + 0*32]
    vmovdqu ymm1,  [r15 + 1*32]
    vmovdqu ymm2,  [r15 + 2*32]
    vmovdqu ymm3,  [r15 + 3*32]
    vmovdqu ymm4,  [r15 + 4*32]
    vmovdqu ymm5,  [r15 + 5*32]
    vmovdqu ymm6,  [r15 + 6*32]
    vmovdqu ymm7,  [r15 + 7*32]
    vmovdqu ymm8,  [r15 + 8*32]
    vmovdqu ymm9,  [r15 + 9*32]
    vmovdqu ymm10, [r15 + 10*32]
    vmovdqu ymm11, [r15 + 11*32]
    vmovdqu ymm12, [r15 + 12*32]
    vmovdqu ymm13, [r15 + 13*32]
    vmovdqu ymm14, [r15 + 14*32]
    vmovdqu ymm15, [r15 + 15*32]

.Lfpu_loop:
    mov rax, [r15 + 1080]
    cmp rax, r13
    jae .Lfpu_timeout
    inc qword ptr [r15 + 1080]

    # Spin window with all 16 vector regs + ST0 + MXCSR=0x7F80 live (IRQ preemption lands here)
    mov rbx, r14
.Lfpu_spin:
    dec rbx
    jnz .Lfpu_spin

    # Voluntary SYS_YIELD (3): exercises save_syscall_frame -> resume_user FPU save/restore
    mov rax, 3
    xor rdi, rdi
    xor rsi, rsi
    xor rdx, rdx
    xor r10, r10
    xor r8, r8
    lea r9, [rsp]
    syscall

    # Direct SYS_CPU_FEATURES (39): exercises normal sysretq + deferred syscall preemption
    mov rax, 39
    xor rdi, rdi
    xor rsi, rsi
    xor rdx, rdx
    xor r10, r10
    xor r8, r8
    lea r9, [rsp]
    syscall

    # Direct SYS_SCHED_INFO (11): read live preemption counter into rbx (masked 16 bits)
    mov rax, 11
    xor rdi, rdi
    xor rsi, rsi
    xor rdx, rdx
    xor r10, r10
    xor r8, r8
    lea r9, [rsp]
    syscall
    and rax, 0xFFFF
    mov [r15 + 1088], rax   # latest preempt count

    # Snapshot MXCSR + ST0 + all 16 vector registers without clobbering before check
    stmxcsr dword ptr [r15 + 1044]
    fst qword ptr [r15 + 1032]
    cmp qword ptr [r15 + 1064], 0
    jne .Lfpu_save_avx
    movdqu [r15 + 512 + 0*16], xmm0
    movdqu [r15 + 512 + 1*16], xmm1
    movdqu [r15 + 512 + 2*16], xmm2
    movdqu [r15 + 512 + 3*16], xmm3
    movdqu [r15 + 512 + 4*16], xmm4
    movdqu [r15 + 512 + 5*16], xmm5
    movdqu [r15 + 512 + 6*16], xmm6
    movdqu [r15 + 512 + 7*16], xmm7
    movdqu [r15 + 512 + 8*16], xmm8
    movdqu [r15 + 512 + 9*16], xmm9
    movdqu [r15 + 512 + 10*16], xmm10
    movdqu [r15 + 512 + 11*16], xmm11
    movdqu [r15 + 512 + 12*16], xmm12
    movdqu [r15 + 512 + 13*16], xmm13
    movdqu [r15 + 512 + 14*16], xmm14
    movdqu [r15 + 512 + 15*16], xmm15
    mov rcx, 32             # compare 32 qwords (256B)
    jmp .Lfpu_check

.Lfpu_save_avx:
    vmovdqu [r15 + 512 + 0*32], ymm0
    vmovdqu [r15 + 512 + 1*32], ymm1
    vmovdqu [r15 + 512 + 2*32], ymm2
    vmovdqu [r15 + 512 + 3*32], ymm3
    vmovdqu [r15 + 512 + 4*32], ymm4
    vmovdqu [r15 + 512 + 5*32], ymm5
    vmovdqu [r15 + 512 + 6*32], ymm6
    vmovdqu [r15 + 512 + 7*32], ymm7
    vmovdqu [r15 + 512 + 8*32], ymm8
    vmovdqu [r15 + 512 + 9*32], ymm9
    vmovdqu [r15 + 512 + 10*32], ymm10
    vmovdqu [r15 + 512 + 11*32], ymm11
    vmovdqu [r15 + 512 + 12*32], ymm12
    vmovdqu [r15 + 512 + 13*32], ymm13
    vmovdqu [r15 + 512 + 14*32], ymm14
    vmovdqu [r15 + 512 + 15*32], ymm15
    mov rcx, 64             # compare 64 qwords (512B)

.Lfpu_check:
    # Check MXCSR
    mov eax, dword ptr [r15 + 1044]
    cmp eax, dword ptr [r15 + 1040]
    jne .Lfpu_bad_mxcsr

    # Check ST0
    mov rax, [r15 + 1032]
    cmp rax, [r15 + 1024]
    jne .Lfpu_bad_x87

    # Check vector registers qword-by-qword
    xor rbx, rbx
.Lfpu_cmp:
    mov rax, [r15 + rbx*8]
    mov rdx, [r15 + 512 + rbx*8]
    cmp rax, rdx
    jne .Lfpu_bad_vec
    inc rbx
    cmp rbx, rcx
    jb .Lfpu_cmp

    # Did we reach target preemptions?
    mov rax, [r15 + 1088]
    cmp rax, r12
    jb .Lfpu_loop

    xor rax, rax            # code 0 = PASS
    xor rdx, rdx            # detail = 0
    jmp .Lfpu_done

.Lfpu_bad_vec:
    mov rax, 1              # code 1 = vector mismatch
    mov rdx, rbx            # detail = qword index
    jmp .Lfpu_done

.Lfpu_bad_mxcsr:
    mov rax, 2              # code 2 = mxcsr mismatch
    mov edx, dword ptr [r15 + 1044]
    jmp .Lfpu_done

.Lfpu_bad_x87:
    mov rax, 3              # code 3 = x87 st0 mismatch
    mov rdx, [r15 + 1032]
    jmp .Lfpu_done

.Lfpu_timeout:
    mov rax, 4              # code 4 = preemption target not reached
    mov rdx, [r15 + 1088]

.Lfpu_done:
    mov r9, [r15 + 1072]
    mov [r9 + 0], rdx       # FPU_OUT_DETAIL
    mov rcx, [r15 + 1080]
    mov [r9 + 8], rcx       # FPU_OUT_ROUNDS
    mov rcx, [r15 + 1088]
    mov [r9 + 16], rcx      # FPU_OUT_PREEMPTS
    mov ecx, dword ptr [r15 + 1044]
    mov [r9 + 24], rcx      # FPU_OUT_MXCSR

    cmp qword ptr [r15 + 1064], 0
    je 2f
    vzeroupper
2:
    ldmxcsr dword ptr [r15 + 1048]
    fninit
    lea rsp, [rbp - 40]
    pop r15
    pop r14
    pop r13
    pop r12
    pop rbx
    pop rbp
    ret

    .global fpu_noise_loop
    .align 16
fpu_noise_loop:
    # rdi=rounds, rsi=yield_every, rdx=salt, rcx=use_avx
    push rbp
    mov rbp, rsp
    push rbx
    push r12
    push r13
    push r14
    push r15

    sub rsp, 640
    and rsp, -64
    mov r15, rsp

    mov r12, rdi        # rounds
    mov r13, rsi        # yield_every
    mov r14, rcx        # use_avx

    # Distinct MXCSR (0x3F80 = round down) + x87 poison + 512B vector poison
    mov dword ptr [r15 + 512], 0x3F80
    mov dword ptr [r15 + 516], 0x1F80
    mov rax, 0xC090000000000000
    mov [r15 + 520], rax
    xor rbx, rbx
.Lnoise_fill:
    mov rax, rdx
    add rax, rbx
    mov [r15 + rbx*8], rax
    inc rbx
    cmp rbx, 64
    jb .Lnoise_fill

    ldmxcsr dword ptr [r15 + 512]
    fninit
    fld qword ptr [r15 + 520]

    xor rbx, rbx
.Lnoise_step:
    cmp rbx, r12
    jae .Lnoise_exit
    inc rbx

    test r14, r14
    jnz .Lnoise_avx
    movdqu xmm0,  [r15 + 0*16]
    movdqu xmm1,  [r15 + 1*16]
    movdqu xmm2,  [r15 + 2*16]
    movdqu xmm3,  [r15 + 3*16]
    movdqu xmm4,  [r15 + 4*16]
    movdqu xmm5,  [r15 + 5*16]
    movdqu xmm6,  [r15 + 6*16]
    movdqu xmm7,  [r15 + 7*16]
    movdqu xmm8,  [r15 + 8*16]
    movdqu xmm9,  [r15 + 9*16]
    movdqu xmm10, [r15 + 10*16]
    movdqu xmm11, [r15 + 11*16]
    movdqu xmm12, [r15 + 12*16]
    movdqu xmm13, [r15 + 13*16]
    movdqu xmm14, [r15 + 14*16]
    movdqu xmm15, [r15 + 15*16]
    jmp .Lnoise_maybe_yield

.Lnoise_avx:
    vmovdqu ymm0,  [r15 + 0*32]
    vmovdqu ymm1,  [r15 + 1*32]
    vmovdqu ymm2,  [r15 + 2*32]
    vmovdqu ymm3,  [r15 + 3*32]
    vmovdqu ymm4,  [r15 + 4*32]
    vmovdqu ymm5,  [r15 + 5*32]
    vmovdqu ymm6,  [r15 + 6*32]
    vmovdqu ymm7,  [r15 + 7*32]
    vmovdqu ymm8,  [r15 + 8*32]
    vmovdqu ymm9,  [r15 + 9*32]
    vmovdqu ymm10, [r15 + 10*32]
    vmovdqu ymm11, [r15 + 11*32]
    vmovdqu ymm12, [r15 + 12*32]
    vmovdqu ymm13, [r15 + 13*32]
    vmovdqu ymm14, [r15 + 14*32]
    vmovdqu ymm15, [r15 + 15*32]

.Lnoise_maybe_yield:
    test r13, r13
    jz .Lnoise_step
    mov rax, rbx
    xor rdx, rdx
    div r13
    test rdx, rdx
    jnz .Lnoise_step
    mov rax, 3              # SYS_YIELD
    xor rdi, rdi
    xor rsi, rsi
    xor rdx, rdx
    xor r10, r10
    xor r8, r8
    lea r9, [rsp]
    syscall
    jmp .Lnoise_step

.Lnoise_exit:
    test r14, r14
    jz 3f
    vzeroupper
3:
    ldmxcsr dword ptr [r15 + 516]
    fninit
    lea rsp, [rbp - 40]
    pop r15
    pop r14
    pop r13
    pop r12
    pop rbx
    pop rbp
    ret
"#
);
