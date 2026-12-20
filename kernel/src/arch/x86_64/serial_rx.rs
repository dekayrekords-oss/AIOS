//! 16550 UART receive status filtering shared by the kernel driver and host tests.

/// Data Ready: at least one character sits at the head of the receive buffer/FIFO.
pub const LSR_DR: u8 = 0x01;

/// Parity, Framing, or Break Interrupt error on the character at the FIFO head.
pub const LSR_RX_LINE_ERR: u8 = 0x04 | 0x08 | 0x10;

/// Absent-UART / floating-bus sentinel on unclaimed `0x3F8..0x3FD` x86 port reads.
///
/// An unclaimed port read returns `0xFF`, matching the all-ones absent-device
/// check used across `i8042`, `ioapic`, and `boot_policy`. Even if a device ever
/// reported `0xFF`, `LSR_RX_LINE_ERR` would also be set so no valid byte exists;
/// treating `0xFF` as floating avoids touching `0x3F8` (`RBR`) when COM1 is absent.
pub const LSR_FLOATING: u8 = 0xFF;

/// Poll one received byte from a 16550 register pair (`LSR`, `RBR`).
///
/// - A floating bus (`LSR == 0xFF`) or an idle receiver (`LSR & LSR_DR == 0`)
///   returns `None` without touching `RBR`.
/// - A present UART reporting `LSR_DR` together with a parity, framing, or
///   break flag reads `RBR` once to pop the bad entry from the hardware FIFO
///   and returns `None` so line noise cannot fill the shell buffer or starve
///   idle desktop service.
pub fn poll_byte(
    mut read_lsr: impl FnMut() -> u8,
    mut read_rbr: impl FnMut() -> u8,
) -> Option<u8> {
    let lsr = read_lsr();
    if lsr == LSR_FLOATING || lsr & LSR_DR == 0 {
        return None;
    }
    let byte = read_rbr();
    if lsr & LSR_RX_LINE_ERR != 0 {
        return None;
    }
    Some(byte)
}
