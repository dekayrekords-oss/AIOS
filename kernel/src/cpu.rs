//! CPU discovery -> human-readable CPU section of the hardware manifest.
//!
//! The raw `cpuid` instruction is architecture-specific
//! (`arch/x86_64/cpu.rs`); everything here (vendor, brand, feature
//! interpretation) is generic CPU-detection logic.

use core::fmt::Write;

use log::info;

use crate::arch::x86_64::cpu::{cpuid, max_basic_leaf, max_extended_leaf};
use crate::arch::x86_64::serial::SerialWriter;

/// Structured CPU information collected at boot.
pub struct CpuInfo {
    pub vendor: [u8; 12],
    pub brand: [u8; 48],
    pub family: u32,
    pub model: u32,
    pub stepping: u32,
    pub physical_bits: u32,
}

fn u32s_to_bytes(regs: &[u32]) -> [u8; 48] {
    let mut out = [0u8; 48];
    for (i, &r) in regs.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&r.to_le_bytes());
    }
    out
}

fn max_of_bytes(b: &[u8]) -> usize {
    b.iter().take_while(|&&c| c != 0).count()
}

fn as_str(b: &[u8]) -> &str {
    let len = max_of_bytes(b);
    // SAFETY: bytes were produced by CPUID and stripped at the first NUL.
    unsafe { core::str::from_utf8_unchecked(&b[..len]) }
}

/// Detect CPU geometry via CPUID.
pub fn detect() -> CpuInfo {
    let ml = max_basic_leaf();
    let vendor_regs = cpuid(0x0000_0000, 0);
    let mut vendor = [0u8; 12];
    vendor[0..4].copy_from_slice(&vendor_regs.ebx.to_le_bytes());
    vendor[4..8].copy_from_slice(&vendor_regs.edx.to_le_bytes());
    vendor[8..12].copy_from_slice(&vendor_regs.ecx.to_le_bytes());

    let ext_leaf = 0x8000_0000u32;
    let ext_max = max_extended_leaf();
    let mut brand = [0u8; 48];
    if ext_max >= ext_leaf + 4 {
        let b1 = cpuid(ext_leaf + 2, 0);
        let b2 = cpuid(ext_leaf + 3, 0);
        let b3 = cpuid(ext_leaf + 4, 0);
        brand = u32s_to_bytes(&[
            b1.eax, b1.ebx, b1.ecx, b1.edx, b2.eax, b2.ebx, b2.ecx, b2.edx, b3.eax, b3.ebx, b3.ecx,
            b3.edx,
        ]);
    }

    let mut family: u32 = 0;
    let mut model: u32 = 0;
    let mut stepping: u32 = 0;
    let mut physical_bits: u32 = 36;

    if ml >= 1 {
        let p = cpuid(0x0000_0001, 0);
        family = (p.eax >> 8) & 0x0F;
        model = (p.eax >> 4) & 0x0F;
        stepping = p.eax & 0x0F;
        if family == 0x0F {
            family += (p.eax >> 20) & 0xFF;
        }
        if family == 0x06 || family == 0x0F {
            model += (p.eax >> 12) & 0xF0;
        }
        if ext_max >= 0x8000_0008 {
            let e = cpuid(0x8000_0008, 0);
            physical_bits = e.eax & 0xFF;
        }
    }

    CpuInfo {
        vendor,
        brand,
        family,
        model,
        stepping,
        physical_bits,
    }
}

fn feature_enabled(regs: u32, bit: u32) -> bool {
    regs & (1 << bit) != 0
}

/// Print the CPU section of the manifest.
pub fn report() {
    let c = detect();
    info!("CPU:");
    info!("  Vendor: {}", as_str(&c.vendor));
    info!("  Brand:  {}", as_str(&c.brand));
    info!(
        "  Family: {} Model: {} Stepping: {}",
        c.family, c.model, c.stepping
    );
    info!("  Physical address bits: {}", c.physical_bits);

    let ml = max_basic_leaf();
    let l1 = cpuid(0x0000_0001, 0);
    let mut out = SerialWriter;
    let _ = write!(out, "  Features:");
    if feature_enabled(l1.edx, 0) {
        let _ = write!(out, " fpu");
    }
    if feature_enabled(l1.edx, 23) {
        let _ = write!(out, " mmx");
    }
    if feature_enabled(l1.edx, 25) {
        let _ = write!(out, " sse");
    }
    if feature_enabled(l1.edx, 26) {
        let _ = write!(out, " sse2");
    }
    if feature_enabled(l1.ecx, 0) {
        let _ = write!(out, " sse3");
    }
    if feature_enabled(l1.ecx, 9) {
        let _ = write!(out, " ssse3");
    }
    if feature_enabled(l1.ecx, 13) {
        let _ = write!(out, " cx16");
    }
    if feature_enabled(l1.ecx, 19) {
        let _ = write!(out, " sse4.1");
    }
    if feature_enabled(l1.ecx, 20) {
        let _ = write!(out, " sse4.2");
    }
    if feature_enabled(l1.ecx, 1) {
        let _ = write!(out, " pclmulqdq");
    }
    if feature_enabled(l1.ecx, 25) {
        let _ = write!(out, " aes");
    }
    if feature_enabled(l1.ecx, 28) {
        let _ = write!(out, " avx");
    }
    if feature_enabled(l1.ecx, 30) {
        let _ = write!(out, " rdrand");
    }
    if ml >= 7 {
        let l7 = cpuid(0x0000_0007, 0);
        if feature_enabled(l7.ebx, 5) {
            let _ = write!(out, " avx2");
        }
        if feature_enabled(l7.ebx, 16) {
            let _ = write!(out, " avx512f");
        }
        if feature_enabled(l7.ebx, 18) {
            let _ = write!(out, " rdseed");
        }
    }
    crate::arch::x86_64::serial::write_str("\r\n");
}
