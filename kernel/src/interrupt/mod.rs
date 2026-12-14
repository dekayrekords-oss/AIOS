//! x86_64 interrupt module wiring.
//!
//! Interrupt delivery is owned by the APIC cluster; the legacy 8259 PIC is only
//! an early-boot fallback that `pic::disable` takes over from. The submodules
//! hold the PIC takeover, the vector/IRQ probe helpers and their tests.

pub mod irqtest;
pub mod pic;
pub mod schedtest;
pub mod vector;
