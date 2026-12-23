//! Pure COM1 presence probe and absent-port TX policy.
//!
//! Port I/O lives in `serial.rs`; this module holds the decisions so host tests
//! can exercise them with a fake port.

/// Scratch register offset from COM1 base (UART 16550 SCR).
pub const SCR_OFFSET: u16 = 7;

/// Line Status Register offset from COM1 base.
pub const LSR_OFFSET: u16 = 5;

/// Floating/unclaimed-bus sentinel seen on x86 port reads.
pub const LSR_FLOATING: u8 = 0xFF;

/// Transmitter Holding Register Empty.
pub const LSR_THRE: u8 = 0x20;

/// Port has not been probed yet (early boot before serial::init).
/// TX must keep the legacy B74 behavior: try the port.
pub const PORT_UNPROBED: u8 = 0;
/// Probe detected a present 16550-like UART.
pub const PORT_PRESENT: u8 = 1;
/// Probe detected an absent/floating UART.
pub const PORT_ABSENT: u8 = 2;

/// Only an explicitly-absent port skips port I/O.
#[inline]
pub fn port_absent(state: u8) -> bool {
    state == PORT_ABSENT
}

/// Probe whether a 16550-like UART is present at the given port accessors.
///
/// A floating bus reads back `0xFF` (and stays `0xFF`). A present 16550
/// exposes a software scratch register (SCR) that round-trips arbitrary bytes.
/// QEMU's 16550 implements SCR, so this does not false-positive there.
pub fn probe_present(
    mut read: impl FnMut(u16) -> u8,
    mut write: impl FnMut(u16, u8),
    base: u16,
) -> bool {
    let lsr = read(base + LSR_OFFSET);
    if lsr == LSR_FLOATING {
        return false;
    }
    let scr = base + SCR_OFFSET;
    let saved = read(scr);
    for pattern in [0x5Au8, 0xA5u8] {
        write(scr, pattern);
        if read(scr) != pattern {
            write(scr, saved);
            return false;
        }
    }
    write(scr, saved);
    true
}

/// Whether an absent-port loss is the first in a stuck run (opens a new episode).
/// `was_stuck` is the previous value returned by an atomic swap(true).
#[inline]
pub fn absent_loss_opens_episode(was_stuck: bool) -> bool {
    !was_stuck
}

/// Whether LSR indicates transmitter ready, preserving B74 behavior when
/// unprobed and rejecting floating 0xFF only for a probed-present/known state.
#[inline]
pub fn lsr_tx_ready(lsr: u8, state: u8) -> bool {
    match state {
        PORT_ABSENT => false,
        PORT_PRESENT => lsr != LSR_FLOATING && (lsr & LSR_THRE) != 0,
        _ => (lsr & LSR_THRE) != 0, // UNPROBED: exact B74 behavior
    }
}
