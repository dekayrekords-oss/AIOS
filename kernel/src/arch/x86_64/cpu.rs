//! CPUID primitive for x86_64.
//!
//! Only CPUID access lives here. Vendor/brand/feature interpretation happens
//! in the generic `crate::cpu` module.
//!
//! The `core::arch::x86_64::{__cpuid, __cpuid_count}` compiler intrinsics are
//! used rather than a hand-written `asm!` block: on this target LLVM reserves
//! `rbx` (PIC base register), and the intrinsics sidestep that limitation
//! while still being `no_std`-compatible.

use core::arch::x86_64::{__cpuid, __cpuid_count, CpuidResult};

/// Raw result of one `cpuid` invocation.
#[derive(Copy, Clone, Debug)]
pub struct CpuRegs {
    pub eax: u32,
    pub ebx: u32,
    pub ecx: u32,
    pub edx: u32,
}

impl CpuRegs {
    #[inline]
    pub const fn new(eax: u32, ebx: u32, ecx: u32, edx: u32) -> Self {
        Self { eax, ebx, ecx, edx }
    }
}

/// Execute `cpuid` for the given leaf and sub-leaf (ecx selector).
#[inline]
pub fn cpuid(leaf: u32, sub_leaf: u32) -> CpuRegs {
    let r: CpuidResult = if sub_leaf == 0 {
        __cpuid(leaf)
    } else {
        __cpuid_count(leaf, sub_leaf)
    };
    CpuRegs::new(r.eax, r.ebx, r.ecx, r.edx)
}

/// Maximum basic `cpuid` leaf supported by the CPU.
#[inline]
pub fn max_basic_leaf() -> u32 {
    cpuid(0x0000_0000, 0).eax
}

/// Maximum extended `cpuid` leaf (`0x80000000*`) supported by the CPU.
#[inline]
pub fn max_extended_leaf() -> u32 {
    cpuid(0x8000_0000, 0).eax
}
