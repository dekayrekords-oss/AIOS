//! x86_64 interrupt controller abstraction.
//!
//! Provides a trait-based abstraction over the interrupt controller so the
//! kernel can target either the legacy 8259 PIC or the modern APIC cluster.
//! PIC remains the early-boot fallback; APIC takes over after ACPI parsing.

/// Operations a hardware interrupt controller must provide.
pub trait InterruptController {
    fn enable_irq(&mut self, irq: u8);
    fn disable_irq(&mut self, irq: u8);
    fn eoi(&mut self, vector: u8);
    fn initialize(&mut self) -> Result<(), &'static str>;
}

pub mod irqtest;
pub mod pic;
pub mod schedtest;
pub mod vector;

pub use pic::Pic8259;
