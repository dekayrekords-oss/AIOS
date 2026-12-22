//! Pure, host-testable Ring-3 FPU/SSE/AVX policy and save-area invariants.
//!
//! No `crate::` dependencies and no allocator, so `xtask/src/fpu_model_tests.rs`
//! compiles this exact module on the host and tests CPUID capability gating,
//! `CR4`/`XCR0` policy selection, legacy `FXSAVE` fallback, bounds checks, and
//! save-area sanitization before `FXRSTOR`/`XRSTOR`.

/// Fixed 64-byte-aligned save-area capacity per thread (bytes).
///
/// Covers legacy `FXSAVE` (512 bytes), the 64-byte `XSAVE` header (512..576),
/// and `YMM0..YMM15` upper halves (576..832) with slack. Larger `XSAVE`
/// component sets (e.g., AVX-512) are kept disabled in `XCR0` so hardware can
/// never write past `SAVE_AREA_BYTES`.
pub const SAVE_AREA_BYTES: usize = 1024;

/// Legacy FXSAVE footprint in bytes.
pub const FXSAVE_BYTES: usize = 512;

/// Byte offset of `FCW` (x87 control word) in FXSAVE/XSAVE area.
pub const FCW_OFFSET: usize = 0;

/// Byte offset of `MXCSR` in FXSAVE/XSAVE area.
pub const MXCSR_OFFSET: usize = 24;

/// Byte offset of `MXCSR_MASK` in FXSAVE/XSAVE area.
pub const MXCSR_MASK_OFFSET: usize = 28;

/// Byte offset of `XSTATE_BV` inside the standard 64-byte XSAVE header.
pub const XSTATE_BV_OFFSET: usize = 512;

/// Byte offset of `XCOMP_BV` inside the standard 64-byte XSAVE header.
pub const XCOMP_BV_OFFSET: usize = 520;

/// Exclusive end of the 64-byte XSAVE header.
pub const XSAVE_HEADER_END: usize = 576;

/// Default masked x87 FPU control word (`FNINIT` state: 64-bit prec, all masked).
pub const FCW_DEFAULT: u16 = 0x037F;

/// Default masked SSE control/status register (round-to-nearest, all masked).
pub const MXCSR_DEFAULT: u32 = 0x1F80;

/// Intel architectural fallback `MXCSR_MASK` when hardware reports `0`.
pub const MXCSR_FALLBACK_MASK: u32 = 0xFFBF;

/// `CR0.MP` (bit 1): monitor coprocessor.
pub const CR0_MP: u64 = 1 << 1;
/// `CR0.EM` (bit 2): emulate x87 (must be clear for native x87/SSE/AVX).
pub const CR0_EM: u64 = 1 << 2;
/// `CR0.TS` (bit 3): task switched (cleared on eager save/restore).
pub const CR0_TS: u64 = 1 << 3;
/// `CR0.NE` (bit 5): native internal x87 numeric exceptions.
pub const CR0_NE: u64 = 1 << 5;

/// `CR4.OSFXSR` (bit 9): enables `FXSAVE`/`FXRSTOR` and SSE execution.
pub const CR4_OSFXSR: u64 = 1 << 9;
/// `CR4.OSXMMEXCPT` (bit 10): enables unmasked `#XF` SIMD exception delivery.
pub const CR4_OSXMMEXCPT: u64 = 1 << 10;
/// `CR4.OSXSAVE` (bit 18): enables `XGETBV`/`XSETBV` and `XSAVE`/`XRSTOR`.
pub const CR4_OSXSAVE: u64 = 1 << 18;

/// `CR4` FPU/SIMD bits checked for strict BSP/AP parity.
pub const CR4_FPU_PARITY_MASK: u64 = CR4_OSFXSR | CR4_OSXMMEXCPT | CR4_OSXSAVE;

/// `XCR0` bit 0: x87 state.
pub const XCR0_X87: u64 = 1 << 0;
/// `XCR0` bit 1: SSE 128-bit `XMM0..15` state.
pub const XCR0_SSE: u64 = 1 << 1;
/// `XCR0` bit 2: AVX upper-128-bit `YMM0..15` state.
pub const XCR0_AVX: u64 = 1 << 2;

/// Maximum `XCR0` bitmask this kernel authorizes (`x87 | SSE | AVX`).
pub const XCR0_ALLOWED_MASK: u64 = XCR0_X87 | XCR0_SSE | XCR0_AVX;

/// User-visible `SYS_CPU_FEATURES` bit 0: SSE2 present & preserved.
pub const CPU_FEAT_SSE2: u64 = 1 << 0;
/// User-visible `SYS_CPU_FEATURES` bit 1: SSSE3 present.
pub const CPU_FEAT_SSSE3: u64 = 1 << 1;
/// User-visible `SYS_CPU_FEATURES` bit 2: SSE4.1 present.
pub const CPU_FEAT_SSE4_1: u64 = 1 << 2;
/// User-visible `SYS_CPU_FEATURES` bit 3: AVX present & preserved in `XCR0`.
pub const CPU_FEAT_AVX: u64 = 1 << 3;
/// User-visible `SYS_CPU_FEATURES` bit 4: AVX2 present & preserved in `XCR0`.
pub const CPU_FEAT_AVX2: u64 = 1 << 4;
/// User-visible `SYS_CPU_FEATURES` bit 5: F16C present & preserved in `XCR0`.
pub const CPU_FEAT_F16C: u64 = 1 << 5;
/// User-visible `SYS_CPU_FEATURES` bit 6: kernel uses `XSAVE`/`XRSTOR`.
pub const CPU_FEAT_XSAVE: u64 = 1 << 6;
/// User-visible `SYS_CPU_FEATURES` bit 7: `XCR0.AVX` active and context-switched.
pub const CPU_FEAT_AVX_SAVED: u64 = 1 << 7;

/// User feature bits safely preserved by legacy `FXSAVE`/`FXRSTOR` (x87 + XMM).
pub const FXSAVE_USER_FEATURES_MASK: u64 = CPU_FEAT_SSE2 | CPU_FEAT_SSSE3 | CPU_FEAT_SSE4_1;

/// Raw CPUID leaf values needed to derive the kernel SIMD policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpuidSimdRaw {
    pub max_leaf: u32,
    pub ecx1: u32,
    pub edx1: u32,
    pub ebx7: u32,
    pub xcr0_supported_lo: u32,
    pub xsave_enabled_bytes: u32,
}

/// Resolved kernel FPU/SIMD policy enforced identically across BSP and APs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SimdPolicy {
    pub cr4_bits: u64,
    pub use_xsave: bool,
    pub xcr0_mask: u64,
    pub user_features: u64,
}

impl SimdPolicy {
    /// Downgrade an XSAVE policy to legacy `FXSAVE`, clearing `CR4.OSXSAVE`,
    /// `XCR0`, and every XSAVE/AVX user feature bit while preserving baseline
    /// FXSAVE-covered SSE features (`SSE2`, `SSSE3`, `SSE4.1`).
    pub const fn downgrade_to_fxsave(self) -> Self {
        Self {
            cr4_bits: CR4_OSFXSR | CR4_OSXMMEXCPT,
            use_xsave: false,
            xcr0_mask: 0,
            user_features: self.user_features & FXSAVE_USER_FEATURES_MASK,
        }
    }
}

/// True when `CPUID(1).EDX` advertises baseline `FXSR`, `SSE`, and `SSE2`.
pub const fn has_baseline_sse2(edx1: u32) -> bool {
    const BASELINE_EDX: u32 = (1 << 24) | (1 << 25) | (1 << 26);
    (edx1 & BASELINE_EDX) == BASELINE_EDX
}

/// Reconcile a candidate [`SimdPolicy`] against validated XSAVE AVX component
/// geometry (`CPUID(0xD,2)`). Returns `(resolved_policy, downgraded)`, where
/// `downgraded` is `true` only when an active XSAVE policy fell back to FXSAVE.
pub const fn apply_xsave_layout_policy(
    policy: SimdPolicy,
    layout_ok: bool,
) -> (SimdPolicy, bool) {
    if policy.use_xsave && !layout_ok {
        (policy.downgrade_to_fxsave(), true)
    } else {
        (policy, false)
    }
}

/// Compute tentative `XCR0` component mask before probing `CPUID(0xD,0).EBX`.
pub const fn tentative_xcr0_mask(ecx1: u32, xcr0_supported_lo: u32) -> u64 {
    let hw_xsave = (ecx1 & (1 << 26)) != 0;
    let hw_avx = (ecx1 & (1 << 28)) != 0;
    if !hw_xsave || (xcr0_supported_lo as u64 & (XCR0_X87 | XCR0_SSE)) != (XCR0_X87 | XCR0_SSE) {
        return 0;
    }
    let mut mask = XCR0_X87 | XCR0_SSE;
    if hw_avx && (xcr0_supported_lo as u64 & XCR0_AVX) != 0 {
        mask |= XCR0_AVX;
    }
    mask
}

/// Validate raw CPUID leaves and derive the safe kernel & Ring-3 SIMD policy.
///
/// Fails closed if baseline `FXSR` + `SSE2` are absent, and falls back cleanly
/// to legacy `FXSAVE` (`AVX` masked off in `user_features`) if `XSAVE` is
/// absent or hardware reports a save-area size exceeding `SAVE_AREA_BYTES`.
pub const fn compute_simd_policy(raw: CpuidSimdRaw) -> Result<SimdPolicy, &'static str> {
    if !has_baseline_sse2(raw.edx1) {
        return Err("cpu lacks baseline FXSR/SSE/SSE2 required for x86_64");
    }

    let mut features = CPU_FEAT_SSE2;
    if (raw.ecx1 & (1 << 9)) != 0 {
        features |= CPU_FEAT_SSSE3;
    }
    if (raw.ecx1 & (1 << 19)) != 0 {
        features |= CPU_FEAT_SSE4_1;
    }

    let tentative_xcr0 = tentative_xcr0_mask(raw.ecx1, raw.xcr0_supported_lo);
    let xsave_fits = raw.max_leaf >= 0xD
        && tentative_xcr0 != 0
        && raw.xsave_enabled_bytes >= FXSAVE_BYTES as u32
        && (raw.xsave_enabled_bytes as usize) <= SAVE_AREA_BYTES;

    if xsave_fits {
        features |= CPU_FEAT_XSAVE;
        let avx_active = (tentative_xcr0 & XCR0_AVX) != 0;
        if avx_active {
            features |= CPU_FEAT_AVX | CPU_FEAT_AVX_SAVED;
            if (raw.ecx1 & (1 << 29)) != 0 {
                features |= CPU_FEAT_F16C;
            }
            if raw.max_leaf >= 7 && (raw.ebx7 & (1 << 5)) != 0 {
                features |= CPU_FEAT_AVX2;
            }
        }
        Ok(SimdPolicy {
            cr4_bits: CR4_OSFXSR | CR4_OSXMMEXCPT | CR4_OSXSAVE,
            use_xsave: true,
            xcr0_mask: tentative_xcr0,
            user_features: features,
        })
    } else {
        Ok(SimdPolicy {
            cr4_bits: CR4_OSFXSR | CR4_OSXMMEXCPT,
            use_xsave: false,
            xcr0_mask: 0,
            user_features: features,
        })
    }
}

/// Normalize `CR0` for native x87/SSE/AVX execution (`MP=1, NE=1, EM=0, TS=0`).
pub const fn normalize_cr0(cr0: u64) -> u64 {
    (cr0 | CR0_MP | CR0_NE) & !(CR0_EM | CR0_TS)
}

/// True when `CR0` has valid x87/SSE control bits (`MP=1, NE=1, EM=0, TS=0`).
pub const fn cr0_fpu_ok(cr0: u64) -> bool {
    (cr0 & (CR0_MP | CR0_NE)) == (CR0_MP | CR0_NE) && (cr0 & (CR0_EM | CR0_TS)) == 0
}

/// Normalize `CR4` to match `policy.cr4_bits` (clearing `OSXSAVE` on fallback).
pub const fn apply_cr4_policy(cr4: u64, required_fpu_bits: u64) -> u64 {
    (cr4 & !CR4_FPU_PARITY_MASK) | (required_fpu_bits & CR4_FPU_PARITY_MASK)
}

/// True when BSP and AP agree on the active `CR4` FPU/SIMD bits and `XCR0`.
pub const fn cpu_fpu_parity_ok(cr0: u64, cr4: u64, xcr0: u64, policy: SimdPolicy) -> bool {
    cr0_fpu_ok(cr0)
        && (cr4 & CR4_FPU_PARITY_MASK) == (policy.cr4_bits & CR4_FPU_PARITY_MASK)
        && (!policy.use_xsave || xcr0 == policy.xcr0_mask)
}

/// Sanitize a raw hardware `MXCSR_MASK` read from `FXSAVE[28..32]`.
pub const fn effective_mxcsr_mask(hw_mask: u32) -> u32 {
    if hw_mask == 0 {
        MXCSR_FALLBACK_MASK
    } else {
        hw_mask
    }
}

/// Fixed 64-byte-aligned kernel save area for one thread's FPU/SSE/AVX state.
///
/// Lives strictly inside kernel memory (`Thread` in `proc.rs`), never in
/// user-writable memory.
#[repr(C, align(64))]
#[derive(Clone, Copy)]
pub struct FpuSaveArea {
    pub bytes: [u8; SAVE_AREA_BYTES],
}

const _: () = {
    assert!(core::mem::size_of::<FpuSaveArea>() == SAVE_AREA_BYTES);
    assert!(core::mem::align_of::<FpuSaveArea>() == 64);
};

impl FpuSaveArea {
    /// All-zero storage for static table defaults.
    pub const fn zeroed() -> Self {
        Self {
            bytes: [0u8; SAVE_AREA_BYTES],
        }
    }

    /// Canonical initial clean state (`FCW=0x037F`, `MXCSR=0x1F80`, zero regs).
    pub const fn clean() -> Self {
        let mut s = Self::zeroed();
        let fcw = FCW_DEFAULT.to_le_bytes();
        s.bytes[FCW_OFFSET] = fcw[0];
        s.bytes[FCW_OFFSET + 1] = fcw[1];
        let mxcsr = MXCSR_DEFAULT.to_le_bytes();
        s.bytes[MXCSR_OFFSET] = mxcsr[0];
        s.bytes[MXCSR_OFFSET + 1] = mxcsr[1];
        s.bytes[MXCSR_OFFSET + 2] = mxcsr[2];
        s.bytes[MXCSR_OFFSET + 3] = mxcsr[3];
        s
    }

    /// Reset to canonical clean state before starting a newly spawned thread.
    pub fn init_clean(&mut self) {
        self.bytes.fill(0);
        self.bytes[FCW_OFFSET..FCW_OFFSET + 2].copy_from_slice(&FCW_DEFAULT.to_le_bytes());
        self.bytes[MXCSR_OFFSET..MXCSR_OFFSET + 4].copy_from_slice(&MXCSR_DEFAULT.to_le_bytes());
    }

    /// Wipe all saved vector/FP bytes on thread exit/reap to avoid lingering
    /// user data in reclaimed slots.
    pub fn sanitize_zero(&mut self) {
        self.bytes.fill(0);
    }

    /// Read `MXCSR` field.
    pub fn mxcsr(&self) -> u32 {
        u32::from_le_bytes([
            self.bytes[MXCSR_OFFSET],
            self.bytes[MXCSR_OFFSET + 1],
            self.bytes[MXCSR_OFFSET + 2],
            self.bytes[MXCSR_OFFSET + 3],
        ])
    }

    /// Read `XSTATE_BV` header field.
    pub fn xstate_bv(&self) -> u64 {
        u64::from_le_bytes([
            self.bytes[XSTATE_BV_OFFSET],
            self.bytes[XSTATE_BV_OFFSET + 1],
            self.bytes[XSTATE_BV_OFFSET + 2],
            self.bytes[XSTATE_BV_OFFSET + 3],
            self.bytes[XSTATE_BV_OFFSET + 4],
            self.bytes[XSTATE_BV_OFFSET + 5],
            self.bytes[XSTATE_BV_OFFSET + 6],
            self.bytes[XSTATE_BV_OFFSET + 7],
        ])
    }

    /// Read `XCOMP_BV` header field.
    #[cfg(test)]
    pub fn xcomp_bv(&self) -> u64 {
        u64::from_le_bytes([
            self.bytes[XCOMP_BV_OFFSET],
            self.bytes[XCOMP_BV_OFFSET + 1],
            self.bytes[XCOMP_BV_OFFSET + 2],
            self.bytes[XCOMP_BV_OFFSET + 3],
            self.bytes[XCOMP_BV_OFFSET + 4],
            self.bytes[XCOMP_BV_OFFSET + 5],
            self.bytes[XCOMP_BV_OFFSET + 6],
            self.bytes[XCOMP_BV_OFFSET + 7],
        ])
    }

    /// Enforce safe `FXRSTOR`/`XRSTOR` invariants immediately after saving:
    /// clamps `MXCSR` against hardware `mxcsr_mask` and constrains standard
    /// XSAVE header fields (`XCOMP_BV == 0`, `XSTATE_BV <= active_xcr0`,
    /// reserved bytes 528..576 zero) so CPL-0 restore can never `#GP(0)`.
    pub fn sanitize_after_save(&mut self, active_xcr0: u64, mxcsr_mask: u32, use_xsave: bool) {
        let masked_mxcsr = self.mxcsr() & effective_mxcsr_mask(mxcsr_mask);
        self.bytes[MXCSR_OFFSET..MXCSR_OFFSET + 4].copy_from_slice(&masked_mxcsr.to_le_bytes());

        if use_xsave {
            let safe_bv = self.xstate_bv() & (active_xcr0 & XCR0_ALLOWED_MASK);
            self.bytes[XSTATE_BV_OFFSET..XSTATE_BV_OFFSET + 8]
                .copy_from_slice(&safe_bv.to_le_bytes());
            self.bytes[XCOMP_BV_OFFSET..XSAVE_HEADER_END].fill(0);
        }
    }

    /// Read-only invariant check verified before `FXRSTOR64`/`XRSTOR64`.
    pub fn validate_for_restore(&self, active_xcr0: u64, mxcsr_mask: u32, use_xsave: bool) -> bool {
        let ptr = self.bytes.as_ptr() as usize;
        if ptr & 63 != 0 {
            return false;
        }
        if (self.mxcsr() & !effective_mxcsr_mask(mxcsr_mask)) != 0 {
            return false;
        }
        if use_xsave {
            if (self.xstate_bv() & !(active_xcr0 & XCR0_ALLOWED_MASK)) != 0 {
                return false;
            }
            if !self.bytes[XCOMP_BV_OFFSET..XSAVE_HEADER_END]
                .iter()
                .all(|&b| b == 0)
            {
                return false;
            }
        }
        true
    }
}
