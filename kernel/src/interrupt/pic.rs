//! Legacy 8259 Programmable Interrupt Controller (PIC) — early-boot fallback.
//!
//! Modern interrupt delivery uses the APIC cluster. This module provides a
//! working `InterruptController` for the PIC so the kernel can boot even if
//! ACPI parsing fails or APIC discovery is incomplete.

use core::arch::asm;

use super::InterruptController;

const PIC1_COMMAND: u16 = 0x20;
const PIC1_DATA: u16 = 0x21;
const PIC2_COMMAND: u16 = 0xA0;
const PIC2_DATA: u16 = 0xA1;

/// ICW1 needs *both* the "ICW1 present" bit (0x10) and the "ICW4 will
// follow" bit (0x01). Dropping 0x10 makes the controller read the write as
// an OCW instead, so ICW2 never lands and the vector offset stays at its
// reset value — which is exactly the kind of mistake that only shows up once
// something actually delivers through the PIC.
const ICW1_ICW4: u8 = 0x11;
const ICW1_INTERVAL_4: u8 = 0x04;
const ICW4_8086: u8 = 0x01;

/// The 8259 PIC pair, mapped to vectors 32–47 (IRQ_BASE).
pub struct Pic8259 {
    irq_mask: u16,
}

/// Take interrupt delivery away from the legacy 8259 PIC.
///
/// Runs *after* the local APIC is enabled and the IDT is loaded, which is the
/// only safe order: masking the PIC before the APIC exists leaves the machine
/// with no interrupt source at all, and masking before the IDT is live risks a
/// delivery through a stale vector.
///
/// The sequence is the standard one:
/// 1. ICW1..ICW4 — remap the pair to vectors 32..47, which nothing in the
///    kernel claims (see `smp::VECTOR_MAP`, all of which sits at 0x2F/0x40+),
///    so a stray unmasked line cannot land on a live vector;
/// 2. OCW1 — mask every line on both controllers.
///
/// Serial is polled, so nothing depends on a PIC interrupt.
pub fn disable() {
    // SAFETY: the 8259 ports are architecturally fixed on a PC/AT machine, and
    // this runs once on the BSP with interrupts still masked.
    unsafe {
        // ICW1: edge-triggered, cascade, ICW4 needed.
        out_u8(PIC1_COMMAND, ICW1_ICW4 | ICW1_INTERVAL_4);
        io_wait();
        out_u8(PIC2_COMMAND, ICW1_ICW4 | ICW1_INTERVAL_4);
        io_wait();

        // ICW2: vector offsets (32 and 40).
        out_u8(PIC1_DATA, Pic8259::IRQ_BASE);
        io_wait();
        out_u8(PIC2_DATA, Pic8259::IRQ_BASE + 8);
        io_wait();

        // ICW3: master IR2 -> slave; slave identity 2.
        out_u8(PIC1_DATA, 0x04);
        io_wait();
        out_u8(PIC2_DATA, 0x02);
        io_wait();

        // ICW4: 8086 mode, no automatic EOI.
        out_u8(PIC1_DATA, ICW4_8086);
        io_wait();
        out_u8(PIC2_DATA, ICW4_8086);
        io_wait();

        // OCW1: mask every line on both controllers.
        out_u8(PIC1_DATA, 0xFF);
        io_wait();
        out_u8(PIC2_DATA, 0xFF);
        io_wait();

        // Drain anything the controller latched before the mask took effect.
        out_u8(PIC1_COMMAND, OCW2_EOI);
        io_wait();
        out_u8(PIC2_COMMAND, OCW2_EOI);
        io_wait();
    }
}

/// Masked state of the two OCW1 registers, for diagnostics.
pub fn mask_state() -> (u8, u8) {
    // SAFETY: reading the 8259 data ports returns the current IMR.
    unsafe { (in_u8(PIC1_DATA), in_u8(PIC2_DATA)) }
}

/// End-of-interrupt command for OCW2.
const OCW2_EOI: u8 = 0x20;

/// A short delay between 8259 accesses (the controller needs recovery time).
fn io_wait() {
    // SAFETY: a read of the (always-present) port 0x80 delay register.
    unsafe {
        asm!("in al, 0x80", out("al") _, options(nomem, nostack, preserves_flags));
    }
}

/// Read a byte from an I/O port.
unsafe fn in_u8(port: u16) -> u8 {
    let v: u8;
    core::arch::asm!("in al, dx", out("al") v, in("dx") port, options(nomem, nostack, preserves_flags));
    v
}

/// Write a byte to an I/O port.
unsafe fn out_u8(port: u16, val: u8) {
    core::arch::asm!(
        "out dx, al",
        in("dx") port,
        in("al") val,
        options(nomem, nostack, preserves_flags)
    );
}

impl Pic8259 {
    pub const IRQ_BASE: u8 = 32;

    pub const fn new() -> Self {
        Pic8259 { irq_mask: 0xFFFF }
    }

    #[inline]
    unsafe fn out_u8(port: u16, val: u8) {
        core::arch::asm!(
            "out dx, al",
            in("dx") port,
            in("al") val,
            options(nomem, nostack, preserves_flags)
        );
    }
}

impl InterruptController for Pic8259 {
    fn initialize(&mut self) -> Result<(), &'static str> {
        unsafe {
            // ICW1: edge-triggered, cascade, ICW4 needed.
            Self::out_u8(PIC1_COMMAND, ICW1_ICW4 | ICW1_INTERVAL_4);
            Self::out_u8(PIC2_COMMAND, ICW1_ICW4 | ICW1_INTERVAL_4);

            // ICW2: vector offsets.
            Self::out_u8(PIC1_DATA, Self::IRQ_BASE);
            Self::out_u8(PIC2_DATA, Self::IRQ_BASE + 8);

            // ICW3: master IR2 → slave, slave IRn identity = 0.
            Self::out_u8(PIC1_DATA, 0x04);
            Self::out_u8(PIC2_DATA, 0x02);

            // ICW4: 8086 mode.
            Self::out_u8(PIC1_DATA, ICW4_8086);
            Self::out_u8(PIC2_DATA, ICW4_8086);
        }
        self.irq_mask = 0xFFFF;
        self.disable_all();
        Ok(())
    }

    fn enable_irq(&mut self, irq: u8) {
        self.irq_mask &= !(1u16 << irq);
        self.apply_mask();
    }

    fn disable_irq(&mut self, irq: u8) {
        self.irq_mask |= 1u16 << irq;
        self.apply_mask();
    }

    fn eoi(&mut self, vector: u8) {
        let _ = vector;
        unsafe {
            Self::out_u8(PIC1_COMMAND, 0x20); // EOI to master
            if vector >= Self::IRQ_BASE + 8 {
                Self::out_u8(PIC2_COMMAND, 0x20); // EOI to slave
            }
        }
    }
}

impl Pic8259 {
    fn disable_all(&mut self) {
        self.apply_mask();
    }

    fn apply_mask(&mut self) {
        unsafe {
            Self::out_u8(PIC1_DATA, self.irq_mask as u8);
            Self::out_u8(PIC2_DATA, (self.irq_mask >> 8) as u8);
        }
    }
}

impl Default for Pic8259 {
    fn default() -> Self {
        Self::new()
    }
}
