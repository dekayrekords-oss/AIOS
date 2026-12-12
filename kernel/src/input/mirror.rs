//! Bounded copy of shell command output for the framebuffer console.
//!
//! `kprintln` holds the console lock and then calls [`write_fmt`]. That is the
//! only producer. The shell thread is the only consumer. The ring is therefore
//! single-producer single-consumer: indices are atomics, and a full ring drops
//! the newest byte, sets a truncated flag, and returns. It does not allocate,
//! take the framebuffer lock, or print.

use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};

const CAP: usize = 4096;

static ARMED: AtomicBool = AtomicBool::new(false);
static TRUNC: AtomicBool = AtomicBool::new(false);
static WRITE: AtomicUsize = AtomicUsize::new(0);
static READ: AtomicUsize = AtomicUsize::new(0);
static BUF: [AtomicU8; CAP] = [const { AtomicU8::new(0) }; CAP];

pub fn arm() {
    WRITE.store(0, Ordering::Relaxed);
    READ.store(0, Ordering::Relaxed);
    TRUNC.store(false, Ordering::Relaxed);
    ARMED.store(true, Ordering::Release);
}

pub fn pending() -> bool {
    READ.load(Ordering::Relaxed) != WRITE.load(Ordering::Acquire) || TRUNC.load(Ordering::Acquire)
}

pub fn write_fmt(args: fmt::Arguments<'_>) {
    if !ARMED.load(Ordering::Acquire) {
        return;
    }
    let _ = fmt::write(&mut Writer, args);
    push(b'\n');
}

/// Push an already-formatted line, including its newline.
///
/// `kprintln!` calls this while it holds the console, with the same bytes it
/// just sent to the UART (a `\n`, not the `\r\n` the port expands).
pub fn write_bytes(bytes: &[u8]) {
    if !ARMED.load(Ordering::Acquire) {
        return;
    }
    for &byte in bytes {
        if byte != b'\r' {
            push(byte);
        }
    }
}

pub fn pop() -> Option<u8> {
    let read = READ.load(Ordering::Relaxed);
    let write = WRITE.load(Ordering::Acquire);
    if read == write {
        return None;
    }
    let byte = BUF[read].load(Ordering::Relaxed);
    READ.store((read + 1) % CAP, Ordering::Release);
    Some(byte)
}

pub fn take_truncated() -> bool {
    // AcqRel: observe a producer's Release store of `true`, and publish the
    // clear. A later full-ring store of `true` that lands after this swap
    // stays set for the next take.
    TRUNC.swap(false, Ordering::AcqRel)
}

fn push(byte: u8) {
    let write = WRITE.load(Ordering::Relaxed);
    let read = READ.load(Ordering::Acquire);
    let next = (write + 1) % CAP;
    if next == read {
        // The full ring does not store `WRITE`, so this flag is the only
        // publication. Relaxed would let another CPU miss the truncation.
        TRUNC.store(true, Ordering::Release);
        return;
    }
    BUF[write].store(byte, Ordering::Relaxed);
    WRITE.store(next, Ordering::Release);
}

struct Writer;

impl fmt::Write for Writer {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for byte in s.bytes() {
            push(byte);
        }
        Ok(())
    }
}
