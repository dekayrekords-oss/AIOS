//! Host unit tests for `kernel/src/fpu_model.rs`.
//!
//! Pulls in the exact `core`-only `fpu_model.rs` the kernel compiles and
//! exhaustively tests CPUID capability policy, legacy `FXSAVE` fallback,
//! oversized `XSAVE` rejection, BSP/AP CR0/CR4/XCR0 parity, `MXCSR` masking,
//! and `XSTATE_BV`/`XCOMP_BV` sanitization.

#[path = "../../kernel/src/fpu_model.rs"]
mod fpu_model;

use fpu_model::{
    apply_cr4_policy, apply_xsave_layout_policy, compute_simd_policy, cpu_fpu_parity_ok,
    effective_mxcsr_mask, has_baseline_sse2, normalize_cr0, CpuidSimdRaw, FpuSaveArea, SimdPolicy,
    CPU_FEAT_AVX, CPU_FEAT_AVX2, CPU_FEAT_AVX_SAVED, CPU_FEAT_F16C, CPU_FEAT_SSE2, CPU_FEAT_SSE4_1,
    CPU_FEAT_SSSE3, CPU_FEAT_XSAVE, CR0_EM, CR0_MP, CR0_NE, CR0_TS, CR4_OSFXSR, CR4_OSXMMEXCPT,
    CR4_OSXSAVE, FCW_DEFAULT, FXSAVE_BYTES, MXCSR_DEFAULT, MXCSR_FALLBACK_MASK, MXCSR_MASK_OFFSET,
    SAVE_AREA_BYTES, XCOMP_BV_OFFSET, XCR0_AVX, XCR0_SSE, XCR0_X87, XSTATE_BV_OFFSET,
};

#[test]
fn rejects_cpu_without_baseline_sse2() {
    let raw = CpuidSimdRaw {
        max_leaf: 1,
        ecx1: 0,
        edx1: (1 << 24) | (1 << 25), // FXSR + SSE, missing SSE2
        ebx7: 0,
        xcr0_supported_lo: 0,
        xsave_enabled_bytes: 0,
    };
    assert!(compute_simd_policy(raw).is_err());
}

#[test]
fn legacy_pre_avx_uses_fxsave_and_clears_osxsave() {
    let raw = CpuidSimdRaw {
        max_leaf: 1,
        ecx1: (1 << 9) | (1 << 19), // SSSE3 + SSE4.1, no XSAVE/AVX
        edx1: (1 << 24) | (1 << 25) | (1 << 26),
        ebx7: 0,
        xcr0_supported_lo: 0,
        xsave_enabled_bytes: 0,
    };
    let policy = compute_simd_policy(raw).expect("SSE2 fallback should succeed");
    assert_eq!(policy.cr4_bits, CR4_OSFXSR | CR4_OSXMMEXCPT);
    assert!(!policy.use_xsave);
    assert_eq!(policy.xcr0_mask, 0);
    assert_eq!(
        policy.user_features,
        CPU_FEAT_SSE2 | CPU_FEAT_SSSE3 | CPU_FEAT_SSE4_1
    );
    assert_eq!(
        apply_cr4_policy(CR4_OSXSAVE | 0x20, policy.cr4_bits),
        0x20 | CR4_OSFXSR | CR4_OSXMMEXCPT
    );
}

#[test]
fn avx2_xsave_cpu_enables_ymm_and_all_features() {
    let raw = CpuidSimdRaw {
        max_leaf: 0xD,
        ecx1: (1 << 9) | (1 << 19) | (1 << 26) | (1 << 28) | (1 << 29), // +XSAVE +AVX +F16C
        edx1: (1 << 24) | (1 << 25) | (1 << 26),
        ebx7: 1 << 5, // AVX2
        xcr0_supported_lo: (XCR0_X87 | XCR0_SSE | XCR0_AVX) as u32,
        xsave_enabled_bytes: 832,
    };
    let policy = compute_simd_policy(raw).expect("AVX2 policy should succeed");
    assert!(policy.use_xsave);
    assert_eq!(policy.xcr0_mask, XCR0_X87 | XCR0_SSE | XCR0_AVX);
    assert_eq!(policy.cr4_bits, CR4_OSFXSR | CR4_OSXMMEXCPT | CR4_OSXSAVE);
    assert_eq!(
        policy.user_features,
        CPU_FEAT_SSE2
            | CPU_FEAT_SSSE3
            | CPU_FEAT_SSE4_1
            | CPU_FEAT_XSAVE
            | CPU_FEAT_AVX
            | CPU_FEAT_AVX_SAVED
            | CPU_FEAT_F16C
            | CPU_FEAT_AVX2
    );
}

#[test]
fn oversized_xsave_falls_back_to_fxsave_and_hides_avx() {
    let raw = CpuidSimdRaw {
        max_leaf: 0xD,
        ecx1: (1 << 26) | (1 << 28) | (1 << 29),
        edx1: (1 << 24) | (1 << 25) | (1 << 26),
        ebx7: 1 << 5,
        xcr0_supported_lo: (XCR0_X87 | XCR0_SSE | XCR0_AVX) as u32,
        xsave_enabled_bytes: (SAVE_AREA_BYTES + 64) as u32,
    };
    let policy = compute_simd_policy(raw).expect("must fail safe to FXSAVE");
    assert!(!policy.use_xsave);
    assert_eq!(policy.xcr0_mask, 0);
    assert_eq!(policy.cr4_bits, CR4_OSFXSR | CR4_OSXMMEXCPT);
    assert_eq!(policy.user_features, CPU_FEAT_SSE2);
}

#[test]
fn xsave_below_fxsave_min_falls_back_cleanly() {
    let raw = CpuidSimdRaw {
        max_leaf: 0xD,
        ecx1: (1 << 26) | (1 << 28),
        edx1: (1 << 24) | (1 << 25) | (1 << 26),
        ebx7: 0,
        xcr0_supported_lo: 0x7,
        xsave_enabled_bytes: (FXSAVE_BYTES - 1) as u32,
    };
    let policy = compute_simd_policy(raw).unwrap();
    assert!(!policy.use_xsave);
}

#[test]
fn bsp_ap_parity_checks_cr0_cr4_and_xcr0() {
    let policy = SimdPolicy {
        cr4_bits: CR4_OSFXSR | CR4_OSXMMEXCPT | CR4_OSXSAVE,
        use_xsave: true,
        xcr0_mask: XCR0_X87 | XCR0_SSE | XCR0_AVX,
        user_features: CPU_FEAT_SSE2 | CPU_FEAT_XSAVE | CPU_FEAT_AVX | CPU_FEAT_AVX_SAVED,
    };
    let cr0 = normalize_cr0(0x8001_0000 | CR0_EM | CR0_TS);
    assert_eq!(cr0 & (CR0_EM | CR0_TS), 0);
    assert_eq!(cr0 & (CR0_MP | CR0_NE), CR0_MP | CR0_NE);

    let cr4 = 0x20 | policy.cr4_bits; // PAE + FPU bits
    assert!(cpu_fpu_parity_ok(cr0, cr4, 0x7, policy));
    assert!(!cpu_fpu_parity_ok(cr0 | CR0_TS, cr4, 0x7, policy));
    assert!(!cpu_fpu_parity_ok(cr0, cr4 & !CR4_OSXSAVE, 0x7, policy));
    assert!(!cpu_fpu_parity_ok(cr0, cr4, 0x3, policy));
}

#[test]
fn save_area_sanitization_prevents_gpf_and_cross_thread_leaks() {
    let mut area = FpuSaveArea::clean();
    assert!(area.validate_for_restore(0x7, MXCSR_FALLBACK_MASK, true));
    assert_eq!(
        u16::from_le_bytes([area.bytes[0], area.bytes[1]]),
        FCW_DEFAULT
    );
    assert_eq!(area.mxcsr(), MXCSR_DEFAULT);

    // The hardware-reported mask is adjacent to MXCSR but must not be
    // overwritten when sanitizing the control/status register itself.
    assert_eq!(MXCSR_MASK_OFFSET, 28, "architectural FXSAVE mask offset");
    let reported_mask = 0x0000_FFFFu32.to_le_bytes();
    area.bytes[MXCSR_MASK_OFFSET..MXCSR_MASK_OFFSET + 4].copy_from_slice(&reported_mask);

    // Simulate adversarial / stale bits after a save: reserved MXCSR bits,
    // unknown XSTATE_BV bits (AVX-512), non-zero XCOMP_BV compacted bit.
    area.bytes[24..28].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    area.bytes[XSTATE_BV_OFFSET..XSTATE_BV_OFFSET + 8].copy_from_slice(&0xFFu64.to_le_bytes());
    area.bytes[XCOMP_BV_OFFSET..XCOMP_BV_OFFSET + 8].copy_from_slice(&(1u64 << 63).to_le_bytes());
    assert!(!area.validate_for_restore(0x7, MXCSR_FALLBACK_MASK, true));

    area.sanitize_after_save(0x7, 0, true);
    assert_eq!(area.mxcsr(), MXCSR_FALLBACK_MASK);
    assert_eq!(
        &area.bytes[MXCSR_MASK_OFFSET..MXCSR_MASK_OFFSET + 4],
        &reported_mask,
        "sanitization preserves the hardware mask field"
    );
    assert_eq!(area.xstate_bv(), 0x7);
    assert_eq!(area.xcomp_bv(), 0);
    assert!(area.validate_for_restore(0x7, effective_mxcsr_mask(0), true));

    // Reap wipe leaves zero residual bytes and re-init sets clean defaults.
    area.sanitize_zero();
    assert!(area.bytes.iter().all(|&b| b == 0));
    area.init_clean();
    assert_eq!(area.mxcsr(), MXCSR_DEFAULT);
    assert!(area.validate_for_restore(0x7, MXCSR_FALLBACK_MASK, true));
}

#[test]
fn nonzero_hardware_mask_restricts_mxcsr() {
    for use_xsave in [false, true] {
        let mut area = FpuSaveArea::clean();
        // The supplied policy mask is restrictive and differs from both the
        // fallback and the saved metadata. Only some permitted bits are set.
        let hardware_mask = 0x0000_0F80;
        area.bytes[fpu_model::MXCSR_OFFSET..fpu_model::MXCSR_OFFSET + 4]
            .copy_from_slice(&0x0000_B5A5u32.to_le_bytes());
        area.bytes[MXCSR_MASK_OFFSET..MXCSR_MASK_OFFSET + 4]
            .copy_from_slice(&0x0000_FFFFu32.to_le_bytes());
        assert!(!area.validate_for_restore(0x7, hardware_mask, use_xsave));

        area.sanitize_after_save(0x7, hardware_mask, use_xsave);

        assert_eq!(area.mxcsr(), 0x0000_0580);
        assert_eq!(area.mxcsr() & !hardware_mask, 0);
        assert!(area.validate_for_restore(0x7, hardware_mask, use_xsave));
    }
}

#[test]
fn invalid_xsave_layout_downgrades_to_fxsave_and_strips_avx_features() {
    let raw = CpuidSimdRaw {
        max_leaf: 0xD,
        ecx1: (1 << 9) | (1 << 19) | (1 << 26) | (1 << 28) | (1 << 29),
        edx1: (1 << 24) | (1 << 25) | (1 << 26),
        ebx7: 1 << 5,
        xcr0_supported_lo: (XCR0_X87 | XCR0_SSE | XCR0_AVX) as u32,
        xsave_enabled_bytes: 832,
    };
    let candidate = compute_simd_policy(raw).expect("AVX2 policy should succeed");
    assert!(candidate.use_xsave);

    // Valid geometry leaves the XSAVE policy untouched and reports no downgrade.
    assert_eq!(apply_xsave_layout_policy(candidate, true), (candidate, false));

    // Bad XSAVE AVX component geometry downgrades cleanly to legacy FXSAVE.
    let (resolved, downgraded) = apply_xsave_layout_policy(candidate, false);
    assert!(downgraded);
    assert!(!resolved.use_xsave);
    assert_eq!(resolved.xcr0_mask, 0);
    assert_eq!(resolved.cr4_bits, CR4_OSFXSR | CR4_OSXMMEXCPT);
    assert_eq!(
        resolved.user_features,
        CPU_FEAT_SSE2 | CPU_FEAT_SSSE3 | CPU_FEAT_SSE4_1
    );
    assert_eq!(
        resolved.user_features
            & (CPU_FEAT_XSAVE | CPU_FEAT_AVX | CPU_FEAT_AVX_SAVED | CPU_FEAT_F16C | CPU_FEAT_AVX2),
        0
    );
    assert_eq!(
        apply_cr4_policy(0x20 | candidate.cr4_bits, resolved.cr4_bits),
        0x20 | CR4_OSFXSR | CR4_OSXMMEXCPT
    );
}

#[test]
fn downgraded_fxsave_policy_preserves_bsp_ap_parity_and_save_area_invariants() {
    let raw = CpuidSimdRaw {
        max_leaf: 0xD,
        ecx1: (1 << 9) | (1 << 26) | (1 << 28),
        edx1: (1 << 24) | (1 << 25) | (1 << 26),
        ebx7: 0,
        xcr0_supported_lo: (XCR0_X87 | XCR0_SSE | XCR0_AVX) as u32,
        xsave_enabled_bytes: 832,
    };
    let candidate = compute_simd_policy(raw).unwrap();
    let (policy, downgraded) = apply_xsave_layout_policy(candidate, false);
    assert!(downgraded);

    let cr0 = normalize_cr0(0x8001_0000 | CR0_EM | CR0_TS);
    let cr4 = apply_cr4_policy(0x20 | CR4_OSXSAVE, policy.cr4_bits);
    // Both BSP and AP record XCR0_X87 once CR4.OSXSAVE is cleared.
    assert!(cpu_fpu_parity_ok(cr0, cr4, XCR0_X87, policy));
    assert!(!cpu_fpu_parity_ok(cr0, cr4 | CR4_OSXSAVE, XCR0_X87, policy));

    let mut area = FpuSaveArea::clean();
    assert!(area.validate_for_restore(policy.xcr0_mask, MXCSR_FALLBACK_MASK, policy.use_xsave));
    area.sanitize_after_save(policy.xcr0_mask, MXCSR_FALLBACK_MASK, policy.use_xsave);
    assert!(area.validate_for_restore(policy.xcr0_mask, MXCSR_FALLBACK_MASK, policy.use_xsave));
}

#[test]
fn apply_xsave_layout_policy_is_noop_when_already_fxsave() {
    let raw = CpuidSimdRaw {
        max_leaf: 1,
        ecx1: (1 << 9) | (1 << 19),
        edx1: (1 << 24) | (1 << 25) | (1 << 26),
        ebx7: 0,
        xcr0_supported_lo: 0,
        xsave_enabled_bytes: 0,
    };
    let legacy = compute_simd_policy(raw).unwrap();
    assert!(!legacy.use_xsave);
    assert_eq!(apply_xsave_layout_policy(legacy, false), (legacy, false));
    assert_eq!(apply_xsave_layout_policy(legacy, true), (legacy, false));

    for bits in 0..8u32 {
        let edx1 = ((bits & 1) << 24) | (((bits >> 1) & 1) << 25) | (((bits >> 2) & 1) << 26);
        assert_eq!(has_baseline_sse2(edx1), bits == 7);
    }
}
