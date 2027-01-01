//! COM1 (UART 16550) serial console driver.
//!
//! All kernel log output goes here in the boot phase. QEMU forwards COM1 to
//! stdio (`-serial stdio`), which is what CI and the milestone capture.
//!
//! The transmitter wait is bounded, and a byte it refuses is counted and
//! reported rather than silently lost. This is the one path every other refusal
//! print needs, so an unbounded wait here turns a wedged port into a machine
//! that cannot say what happened -- and it is a wait usually spent holding the
//! console lock, which every other CPU's next line is queued behind.

use core::arch::asm;
use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, AtomicU8, Ordering};

#[path = "serial_rx.rs"]
mod serial_rx;

#[path = "serial_probe.rs"]
mod serial_probe;

const COM1: u16 = 0x3F8;

const THR: u16 = COM1; // Transmitter Holding Register
const IER: u16 = COM1 + 1; // Interrupt Enable Register
const FCR: u16 = COM1 + 2; // FIFO Control Register
const LCR: u16 = COM1 + 3; // Line Control Register
const MCR: u16 = COM1 + 4; // Modem Control Register
const LSR: u16 = COM1 + 5; // Line Status Register

/// Spin bound for the transmitter to come round, in status reads.
///
/// Not a clock: there is no dependable one on this path, which runs before the
/// scheduler and from the panic handler. One `in` is on the order of a
/// microsecond on real hardware, so 100 000 of them are about a tenth of a
/// second -- some hundred character times at 115200 baud, which is why a port
/// that is merely slow rather than stuck is never refused for it. On this host
/// the bound expires in tens of milliseconds, inside the harness's inactivity
/// clock rather than burning it. `storage::backend::RESET_SPINS` and
/// `sync_diag::SPIN_TIMEOUT_ITERATIONS` bound the tree's other busy waits the
/// same way.
const TX_SPINS: u32 = 100_000;

/// `TX_LSR_INJECT`'s disarmed value. LSR is 8 bits wide, so no status read can
/// be confused with this; that is why the arm is one `u16` and not a flag with
/// a value that could disagree with it.
const LSR_NOT_INJECTING: u16 = 0xFFFF;

/// A byte has been refused and the port has not been seen empty since.
static TX_STUCK: AtomicBool = AtomicBool::new(false);

/// COM1 presence: UNPROBED (pre-init, keep B74 behavior) / PRESENT / ABSENT.
static SERIAL_PORT: AtomicU8 = AtomicU8::new(serial_probe::PORT_UNPROBED);

/// Characters refused since this boot. Monotonic.
static TX_CHARS: AtomicU64 = AtomicU64::new(0);

/// Contiguous runs of refused characters, i.e. how many times the wait expired.
static TX_EPISODES: AtomicU64 = AtomicU64::new(0);

/// The status register as it read at the most recent refusal.
static TX_LAST_LSR: AtomicU8 = AtomicU8::new(0);

/// A refusal has happened and no notice has been written since.
static TX_NOTICE: AtomicBool = AtomicBool::new(false);

/// The notice is being written right now. The notice is text like any other and
/// goes back through `write_byte`, so a port that refuses *it* would arm the
/// very notice that is armed; this is what stops the two feeding each other.
static TX_NOTICE_WRITING: AtomicBool = AtomicBool::new(false);

/// Whether the console sits at column 0. Maintained by `write_byte`, because
/// nothing above this driver knows where a line begins.
static TX_AT_LINE_START: AtomicBool = AtomicBool::new(true);

/// The substitute status register while `inject_tx_stuck` is armed.
static TX_LSR_INJECT: AtomicU16 = AtomicU16::new(LSR_NOT_INJECTING);

#[inline]
fn out_u8(port: u16, val: u8) {
    unsafe {
        asm!(
            "out dx, al",
            in("dx") port,
            in("al") val,
            options(nomem, nostack, preserves_flags)
        );
    }
}

#[inline]
fn in_u8(port: u16) -> u8 {
    let v: u8;
    unsafe {
        asm!(
            "in al, dx",
            out("al") v,
            in("dx") port,
            options(nomem, nostack, preserves_flags)
        );
    }
    v
}

/// Initialize COM1 to 115200 baud, 8 data bits, no parity, 1 stop bit.
///
/// Probes for an absent/floating COM1 first (scratch-register round-trip and
/// 0xFF LSR sentinel). If absent, records state and leaves the port untouched so
/// TX paths count lost bytes instead of treating 0xFF as THR-empty.
pub fn init() {
    let present = serial_probe::probe_present(|p| in_u8(p), |p, v| out_u8(p, v), COM1);
    if !present {
        SERIAL_PORT.store(serial_probe::PORT_ABSENT, Ordering::Relaxed);
        TX_LAST_LSR.store(serial_probe::LSR_FLOATING, Ordering::Relaxed);
        return;
    }
    out_u8(IER, 0x00); // No interrupts.
    out_u8(LCR, 0x80); // Enable divisor latch (DLAB).
    out_u8(THR, 0x01); // Divisor low: 115200 baud.
    out_u8(IER, 0x00); // Divisor high: 0.
    out_u8(LCR, 0x03); // 8N1.
    out_u8(FCR, 0xC7); // Enable + clear FIFO, 14-byte threshold.
    out_u8(MCR, 0x0B); // IRQs enabled, RTS/DSR set.
    SERIAL_PORT.store(serial_probe::PORT_PRESENT, Ordering::Relaxed);
}

/// Read the line status register, or the value [`inject_tx_stuck`] substituted.
fn read_lsr() -> u8 {
    let injected = TX_LSR_INJECT.load(Ordering::Relaxed);
    if injected != LSR_NOT_INJECTING {
        return injected as u8;
    }
    in_u8(LSR)
}

fn transmitter_empty() -> bool {
    serial_probe::lsr_tx_ready(read_lsr(), SERIAL_PORT.load(Ordering::Relaxed))
}

/// Wait, bounded, for the port to take another byte.
///
/// Once a byte has been refused the wait shortens to a single check: a port that
/// has just refused a character is not going to answer the next one either, and
/// a line here is eighty characters. The full bound per byte would turn one
/// wedged port into a stall on every line, each spent with the console lock held
/// and the other CPUs' output queued behind it. The full bound returns as soon
/// as the port reports empty again.
fn transmitter_ready() -> bool {
    let stuck = TX_STUCK.load(Ordering::Relaxed);
    let limit = if stuck { 1 } else { TX_SPINS };
    let mut spins: u32 = 0;
    while !transmitter_empty() {
        spins += 1;
        if spins >= limit {
            return false;
        }
        core::hint::spin_loop();
    }
    if stuck {
        TX_STUCK.store(false, Ordering::Relaxed);
    }
    true
}

/// Count a refused byte, opening an episode if this is the first of a run.
fn record_refusal() {
    if !TX_STUCK.swap(true, Ordering::Relaxed) {
        TX_EPISODES.fetch_add(1, Ordering::Relaxed);
    }
    TX_LAST_LSR.store(read_lsr(), Ordering::Relaxed);
    TX_CHARS.fetch_add(1, Ordering::Relaxed);
    TX_NOTICE.store(true, Ordering::Relaxed);
}

/// Fatal-path UART output, independent of the console and logger.
/// Poll the real LSR at most TX_SPINS times; never update notices, injection
/// state, shared counters, or splice witnesses. The caller can stop its message
/// on a timeout. This best-effort path deliberately does not serialize with
/// other CPUs.
pub fn write_byte_raw_bounded(byte: u8) -> bool {
    let state = SERIAL_PORT.load(Ordering::Relaxed);
    if serial_probe::port_absent(state) {
        return false;
    }
    for _ in 0..TX_SPINS {
        let lsr = in_u8(LSR);
        if serial_probe::lsr_tx_ready(lsr, state) {
            out_u8(THR, byte);
            return true;
        }
        core::hint::spin_loop();
    }
    false
}

fn record_absent_loss() {
    if serial_probe::absent_loss_opens_episode(TX_STUCK.swap(true, Ordering::Relaxed)) {
        TX_EPISODES.fetch_add(1, Ordering::Relaxed);
    }
    TX_LAST_LSR.store(serial_probe::LSR_FLOATING, Ordering::Relaxed);
    TX_CHARS.fetch_add(1, Ordering::Relaxed);
    // No notice: there is no present port to report on, and arming notice would
    // recurse through kprintln -> write_byte while absent.
}

/// Send one byte, or refuse it.
///
/// A refused byte is not handed to the port: a holding register that never
/// emptied will not empty because a byte was written to it, and counting such a
/// byte as sent would report output that never happened. What happens instead is
/// `TX_SPINS` status reads -- one, if a refusal is already under way -- and then
/// the tallies move and a notice is owed. An absent/floating COM1 is treated as
/// not ready: the byte is counted as lost and no port I/O is performed.
pub fn write_byte(byte: u8) {
    if serial_probe::port_absent(SERIAL_PORT.load(Ordering::Relaxed)) {
        record_absent_loss();
        return;
    }
    if !transmitter_ready() {
        record_refusal();
        return;
    }
    write_notice_if_owed();
    out_u8(THR, byte);
    TX_AT_LINE_START.store(byte == b'\n', Ordering::Relaxed);
    // The byte that left. The splice witness is a no-op unless a test armed it,
    // and this runs only while the caller holds the console.
    crate::logger::witness_push(byte);
}

/// Write the owed refusal line, at the one place writing it cannot do further
/// damage.
///
/// Two conditions hold it back. The caller must hold the console lock: one
/// serial port has N CPUs, and a line begun without that lock can be interleaved
/// into another CPU's `[TEST:*]` marker, which the harness then parses as no
/// outcome at all. And the port must be at column 0, because a refusal happens
/// *inside* a line: writing the notice there would splice it into the middle of
/// the very text being reported. So it lands at the start of the next locked
/// print, on a line of its own, after the output it describes.
#[inline(never)]
#[cold]
fn write_notice_if_owed() {
    if !TX_NOTICE.load(Ordering::Relaxed)
        || !TX_AT_LINE_START.load(Ordering::Relaxed)
        || !crate::logger::console_held_here()
    {
        return;
    }
    if TX_NOTICE_WRITING
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    TX_NOTICE.store(false, Ordering::Relaxed);
    // Stage E6a-2 r3: the same line `kprintln!` wrote, built without core::fmt
    // and sent the way the console holder's bytes go (no second notice), so no
    // serial write can reach formatting.
    let mut line = crate::panic_line::PanicLine::<96>::new();
    line.push(b"serial: tx refused lsr=0x");
    line.push_hex2(TX_LAST_LSR.load(Ordering::Relaxed));
    line.push(b" chars=");
    line.push_decimal(TX_CHARS.load(Ordering::Relaxed));
    line.push(b" episodes=");
    line.push_decimal(TX_EPISODES.load(Ordering::Relaxed));
    line.push(b" dropped");
    line.seal();
    pump_fatal(line.as_bytes());
    pump_fatal(b"\n");
    crate::input::mirror::write_bytes(line.as_bytes());
    crate::input::mirror::write_bytes(b"\n");
    TX_NOTICE_WRITING.store(false, Ordering::Release);
}

/// Non-blocking read of a received byte.
pub fn read_byte() -> Option<u8> {
    if serial_probe::port_absent(SERIAL_PORT.load(Ordering::Relaxed)) {
        return None;
    }
    serial_rx::poll_byte(read_lsr, || in_u8(COM1))
}

/// Characters the transmitter refused since this boot.
pub fn tx_refused_chars() -> u64 {
    TX_CHARS.load(Ordering::Relaxed)
}

/// Runs of refused characters, i.e. how many times the bounded wait expired.
pub fn tx_refusal_episodes() -> u64 {
    TX_EPISODES.load(Ordering::Relaxed)
}

/// The status register as it read at the most recent refusal. Zero until one
/// has happened, which is also what a healthy boot reports.
pub fn tx_last_refusal_lsr() -> u8 {
    TX_LAST_LSR.load(Ordering::Relaxed)
}

/// Whether a refusal notice is still owed, i.e. has not yet reached a line start
/// it could be written from.
pub fn tx_notice_owed() -> bool {
    TX_NOTICE.load(Ordering::Relaxed)
}

/// Answer every status read with 0x00 -- holding register full, no data waiting
/// -- until told to stop, so the refusal path can be taken on purpose.
///
/// Nothing in the kernel proper arms this; `serial.tx_refusals_injectable` does,
/// around a line of its own and for the length of that line. The reason is the
/// one every other `inject_*` seam in this tree has: a counter that has only
/// ever been read as zero proves the read works and nothing about the path that
/// reports the refusal. The substitution happens at the register, so everything
/// downstream -- the bounded wait, the one-check short-circuit, the tallies, the
/// notice and its placement rules -- is production code taking real decisions.
pub fn inject_tx_stuck(on: bool) {
    TX_LSR_INJECT.store(if on { 0 } else { LSR_NOT_INJECTING }, Ordering::Relaxed);
}

/// Push already-formatted bytes out the UART. The caller holds the console.
/// A `\n` becomes `\r\n` so the harness still sees a DOS line ending.
pub(crate) fn pump(bytes: &[u8]) {
    for &byte in bytes {
        match byte {
            b'\n' => {
                write_byte(b'\r');
                write_byte(b'\n');
            }
            _ => write_byte(byte),
        }
    }
}

/// `pump` for the panic line and the refusal notice itself: the port rules
/// and tallies of `write_byte`, but no owed refusal notice is written from
/// here (the panic path leaves it owed). Called only while the console is held.
pub(crate) fn pump_fatal(bytes: &[u8]) {
    for &byte in bytes {
        if byte == b'\n' {
            write_byte_fatal(b'\r');
        }
        write_byte_fatal(byte);
    }
}

fn write_byte_fatal(byte: u8) {
    if serial_probe::port_absent(SERIAL_PORT.load(Ordering::Relaxed)) {
        record_absent_loss();
        return;
    }
    if !transmitter_ready() {
        record_refusal();
        return;
    }
    out_u8(THR, byte);
    TX_AT_LINE_START.store(byte == b'\n', Ordering::Relaxed);
    crate::logger::witness_push(byte);
}

pub fn write_str(s: &str) {
    // One lock around the whole string. Callers that already built a line
    // (the logger) pump directly so the lock is not taken twice.
    crate::logger::emit_bytes(s.as_bytes());
}

/// `fmt::Write` adapter over the serial port.
pub struct SerialWriter;

impl fmt::Write for SerialWriter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        crate::arch::x86_64::serial::write_str(s);
        Ok(())
    }
}
