//! Hardware x86_64 FPU/SSE/AVX initialization, save/restore, and BSP/AP parity.
//!
//! Keeps kernel binaries free of vector instructions while hardware-enforcing
//! per-thread FPU/XMM/YMM isolation across `irq_preempt`, voluntary blocking
//! syscalls, and `preempt_at_syscall_exit`.

// Normal syscall and non-preempting IRQ returns do not restore user vector
// state. Fail the build rather than silently letting compiler-generated SSE/AVX
// overwrite a live Ring-3 context.
#[cfg(any(
    target_feature = "sse",
    target_feature = "sse2",
    target_feature = "sse3",
    target_feature = "ssse3",
    target_feature = "sse4.1",
    target_feature = "sse4.2",
    target_feature = "avx",
    target_feature = "avx2"
))]
compile_error!(
    "aios-kernel must remain scalar: SSE/AVX codegen would corrupt live Ring-3 FPU state"
);

use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};

use crate::fpu_model::{
    apply_cr4_policy, apply_xsave_layout_policy, compute_simd_policy, cpu_fpu_parity_ok,
    effective_mxcsr_mask, has_baseline_sse2, normalize_cr0, tentative_xcr0_mask, CpuidSimdRaw,
    FpuSaveArea, SimdPolicy, CR4_OSFXSR, CR4_OSXMMEXCPT, CR4_OSXSAVE, MXCSR_DEFAULT,
    MXCSR_FALLBACK_MASK, MXCSR_MASK_OFFSET, SAVE_AREA_BYTES, XCR0_AVX, XCR0_X87,
};

use super::cpu::{cpuid, max_basic_leaf};

static INITIALIZED: AtomicBool = AtomicBool::new(false);
static USE_XSAVE: AtomicBool = AtomicBool::new(false);
static ACTIVE_CR4_FPU: AtomicU64 = AtomicU64::new(0);
static ACTIVE_XCR0: AtomicU64 = AtomicU64::new(0);
static USER_FEATURES: AtomicU64 = AtomicU64::new(0);
static MXCSR_MASK: AtomicU32 = AtomicU32::new(MXCSR_FALLBACK_MASK);

// Exact BSP probe signature used to reject heterogeneous FPU/SIMD APs before
// publishing CR4.OSXSAVE. Every field is immutable after `init_bsp` returns.
const USED_CPUID1_ECX: u32 = (1 << 9) | (1 << 19) | (1 << 26) | (1 << 28) | (1 << 29);
const USED_CPUID1_EDX: u32 = (1 << 24) | (1 << 25) | (1 << 26);
const USED_CPUID7_EBX: u32 = 1 << 5;
static BSP_MAX_LEAF: AtomicU32 = AtomicU32::new(0);
static BSP_CPUID1_ECX: AtomicU32 = AtomicU32::new(0);
static BSP_CPUID1_EDX: AtomicU32 = AtomicU32::new(0);
static BSP_CPUID7_EBX: AtomicU32 = AtomicU32::new(0);
static BSP_XSAVE_SUPPORTED: AtomicU32 = AtomicU32::new(0);
static BSP_AVX_SIZE: AtomicU32 = AtomicU32::new(0);
static BSP_AVX_OFFSET: AtomicU32 = AtomicU32::new(0);
static BSP_XSAVE_BYTES: AtomicU32 = AtomicU32::new(0);
static BSP_XSAVE_FOOTPRINT: AtomicU32 = AtomicU32::new(0);

// Terminal AP probe states. A timeout cancels only a still-pending probe; a
// delayed AP cannot publish success after cancellation and can never reach
// online bookkeeping.
const AP_PROBE_PENDING: u8 = 0;
const AP_PROBE_COMPATIBLE: u8 = 1;
const AP_PROBE_INCOMPATIBLE: u8 = 2;
const AP_PROBE_CANCELLED: u8 = 3;
static AP_PROBE_RESULT: [AtomicU8; crate::percpu::MAX_CPUS] =
    [const { AtomicU8::new(AP_PROBE_PENDING) }; crate::percpu::MAX_CPUS];

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ApProbeState {
    Pending,
    Compatible,
    Incompatible,
    Cancelled,
}

#[derive(Clone, Copy)]
struct SimdProbe {
    max_leaf: u32,
    cpuid1_ecx: u32,
    cpuid1_edx: u32,
    cpuid7_ebx: u32,
    xsave_supported: u32,
    avx_size: u32,
    avx_offset: u32,
    xsave_footprint: u32,
    layout_ok: bool,
    mxcsr_mask: u32,
}

/// Compute the active standard-XSAVE footprint from AVX component geometry.
/// x87/SSE are fixed in the 512-byte legacy region and the XSAVE header ends at
/// byte 576, so only CPUID(0xD,2) describes variable extended-state geometry.
fn xsave_footprint(xcr0: u64, avx: super::cpu::CpuRegs) -> u32 {
    let mut end = 576u32; // legacy region + XSAVE header
    if xcr0 & XCR0_AVX != 0 {
        end = end.max(avx.ebx.saturating_add(avx.eax));
    }
    end
}

/// Reject malformed AVX geometry before an AP is allowed to enable XSAVE.
/// AVX is the first extended component, after the 576-byte prefix, and must fit
/// the fixed save area. SSE geometry is architectural and needs no CPUID query.
fn xsave_layout_ok(xcr0: u64, avx: super::cpu::CpuRegs) -> bool {
    if xcr0 & XCR0_AVX != 0
        && (avx.eax == 0
            || avx.ebx < 576
            || avx.ebx.saturating_add(avx.eax) > SAVE_AREA_BYTES as u32)
    {
        return false;
    }
    true
}

/// Current terminal state of one AP's pre-OSXSAVE compatibility probe.
pub fn ap_probe_state(cpu: usize) -> ApProbeState {
    if cpu >= crate::percpu::MAX_CPUS {
        return ApProbeState::Cancelled;
    }
    match AP_PROBE_RESULT[cpu].load(Ordering::Acquire) {
        AP_PROBE_COMPATIBLE => ApProbeState::Compatible,
        AP_PROBE_INCOMPATIBLE => ApProbeState::Incompatible,
        AP_PROBE_CANCELLED => ApProbeState::Cancelled,
        _ => ApProbeState::Pending,
    }
}

/// Cancel a timed-out probe only if it is still pending. Returns the winning
/// terminal state so the BSP can accept a just-completed compatible probe or
/// stop for an already-published mismatch/cancellation.
pub fn cancel_ap_probe(cpu: usize) -> ApProbeState {
    if cpu >= crate::percpu::MAX_CPUS {
        return ApProbeState::Cancelled;
    }
    match AP_PROBE_RESULT[cpu].compare_exchange(
        AP_PROBE_PENDING,
        AP_PROBE_CANCELLED,
        Ordering::AcqRel,
        Ordering::Acquire,
    ) {
        Ok(_) => ApProbeState::Cancelled,
        Err(AP_PROBE_COMPATIBLE) => ApProbeState::Compatible,
        Err(AP_PROBE_INCOMPATIBLE) => ApProbeState::Incompatible,
        Err(_) => ApProbeState::Cancelled,
    }
}

/// Publish a probe result unless the BSP already cancelled this AP.
fn finish_ap_probe(cpu: usize, compatible: bool) -> bool {
    let desired = if compatible {
        AP_PROBE_COMPATIBLE
    } else {
        AP_PROBE_INCOMPATIBLE
    };
    AP_PROBE_RESULT[cpu]
        .compare_exchange(
            AP_PROBE_PENDING,
            desired,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_ok()
}

/// Return the first incompatible field, or `None` for an exact homogeneous
/// FPU/SIMD match. Kept scalar and side-effect free so the host source-guard
/// suite can model the mismatch path with injected CPUID values.
fn probe_mismatch(bsp: &SimdProbe, ap: &SimdProbe) -> Option<&'static str> {
    if bsp.max_leaf != ap.max_leaf {
        return Some("CPUID max leaf");
    }
    if bsp.cpuid1_ecx != ap.cpuid1_ecx || bsp.cpuid1_edx != ap.cpuid1_edx {
        return Some("CPUID feature bits");
    }
    if bsp.cpuid7_ebx != ap.cpuid7_ebx {
        return Some("CPUID AVX2 feature");
    }
    if bsp.xsave_supported != ap.xsave_supported {
        return Some("XSAVE XCR0 support");
    }
    if !bsp.layout_ok || !ap.layout_ok {
        return Some("XSAVE component layout");
    }
    if bsp.avx_size != ap.avx_size || bsp.avx_offset != ap.avx_offset {
        return Some("XSAVE component layout");
    }
    if bsp.xsave_footprint != ap.xsave_footprint || bsp.xsave_footprint > SAVE_AREA_BYTES as u32 {
        return Some("XSAVE footprint");
    }
    if bsp.mxcsr_mask != ap.mxcsr_mask {
        return Some("MXCSR mask");
    }
    None
}

static CLEAN_AREA: FpuSaveArea = FpuSaveArea::clean();

#[inline]
unsafe fn read_cr0() -> u64 {
    let v: u64;
    unsafe { asm!("mov {}, cr0", out(reg) v, options(nomem, nostack)) };
    v
}

#[inline]
unsafe fn write_cr0(v: u64) {
    unsafe { asm!("mov cr0, {}", in(reg) v, options(nomem, nostack)) };
}

#[inline]
unsafe fn read_cr4() -> u64 {
    let v: u64;
    unsafe { asm!("mov {}, cr4", out(reg) v, options(nomem, nostack)) };
    v
}

#[inline]
unsafe fn write_cr4(v: u64) {
    unsafe { asm!("mov cr4, {}", in(reg) v, options(nomem, nostack)) };
}

#[inline]
unsafe fn read_xcr0() -> u64 {
    let lo: u32;
    let hi: u32;
    unsafe {
        asm!(
            "xgetbv",
            in("ecx") 0u32,
            out("eax") lo,
            out("edx") hi,
            options(nomem, nostack)
        );
    }
    ((hi as u64) << 32) | (lo as u64)
}

#[inline]
unsafe fn write_xcr0(val: u64) {
    let lo = val as u32;
    let hi = (val >> 32) as u32;
    unsafe {
        asm!(
            "xsetbv",
            in("ecx") 0u32,
            in("eax") lo,
            in("edx") hi,
            options(nomem, nostack)
        );
    }
}

#[inline]
unsafe fn load_mxcsr(val: u32) {
    unsafe {
        asm!("ldmxcsr [{}]", in(reg) &val, options(nostack));
    }
}

fn active_policy() -> SimdPolicy {
    SimdPolicy {
        cr4_bits: ACTIVE_CR4_FPU.load(Ordering::Acquire),
        use_xsave: USE_XSAVE.load(Ordering::Acquire),
        xcr0_mask: ACTIVE_XCR0.load(Ordering::Acquire),
        user_features: USER_FEATURES.load(Ordering::Acquire),
    }
}

/// Probe hardware `MXCSR_MASK` via a one-shot `FXSAVE64` after `FNINIT`.
unsafe fn probe_mxcsr_mask() -> u32 {
    let mut tmp = FpuSaveArea::zeroed();
    let ptr = tmp.bytes.as_mut_ptr();
    unsafe {
        asm!("fninit", options(nomem, nostack));
        asm!("fxsave64 [{}]", in(reg) ptr, options(nostack));
    }
    let raw = u32::from_le_bytes([
        tmp.bytes[MXCSR_MASK_OFFSET],
        tmp.bytes[MXCSR_MASK_OFFSET + 1],
        tmp.bytes[MXCSR_MASK_OFFSET + 2],
        tmp.bytes[MXCSR_MASK_OFFSET + 3],
    ]);
    effective_mxcsr_mask(raw)
}

/// Initialize BSP FPU/SSE/XSAVE control registers, probe CPUID policy, and
/// record CPU 0's read-back `CR0`/`CR4`/`XCR0` before SMP AP bring-up.
pub fn init_bsp() {
    let max_leaf = max_basic_leaf();
    let l1 = cpuid(0x0000_0001, 0);
    if !has_baseline_sse2(l1.edx) {
        crate::halt_post_exit(b"[BOOT] ERROR: x86_64 baseline SSE2 required; halting\n");
    }
    let ebx7 = if max_leaf >= 7 {
        cpuid(0x0000_0007, 0).ebx
    } else {
        0
    };

    // Enable baseline SSE and tentative OSXSAVE first so XCR0/XGETBV/CPUID(0xD)
    // can report the active save-area byte size safely.
    let tentative_os_xsave = (l1.ecx & (1 << 26)) != 0 && max_leaf >= 0xD;
    unsafe {
        let cr0 = normalize_cr0(read_cr0());
        write_cr0(cr0);

        let mut cr4 = read_cr4() | CR4_OSFXSR | CR4_OSXMMEXCPT;
        if tentative_os_xsave {
            cr4 |= CR4_OSXSAVE;
        }
        write_cr4(cr4);
    }

    let (xcr0_supported_lo, xsave_enabled_bytes) = if (l1.ecx & (1 << 26)) != 0 && max_leaf >= 0xD {
        let d0 = cpuid(0x0000_000D, 0);
        let tent = tentative_xcr0_mask(l1.ecx, d0.eax);
        if tent != 0 {
            unsafe { write_xcr0(tent) };
            let after = cpuid(0x0000_000D, 0);
            (d0.eax, after.ebx)
        } else {
            (d0.eax, 0)
        }
    } else {
        (0, 0)
    };
    let d2 = if max_leaf >= 0xD {
        cpuid(0x0000_000D, 2)
    } else {
        super::cpu::CpuRegs::new(0, 0, 0, 0)
    };

    let Ok(policy) = compute_simd_policy(CpuidSimdRaw {
        max_leaf,
        ecx1: l1.ecx,
        edx1: l1.edx,
        ebx7,
        xcr0_supported_lo,
        xsave_enabled_bytes,
    }) else {
        crate::halt_post_exit(b"[BOOT] ERROR: x86_64 baseline SSE2 required; halting\n");
    };
    let (policy, xsave_downgraded) =
        apply_xsave_layout_policy(policy, xsave_layout_ok(policy.xcr0_mask, d2));
    if xsave_downgraded {
        crate::kprintln!(
            "[FPU] bsp: invalid XSAVE AVX component geometry (size={} offset={}); downgrading to FXSAVE",
            d2.eax,
            d2.ebx
        );
    }
    let active_footprint = if policy.use_xsave {
        xsave_footprint(policy.xcr0_mask, d2)
    } else {
        0
    };

    // Reconcile hardware CR4 / XCR0 strictly with the validated policy. On the
    // tentative-XSAVE fallback, normalize XCR0 while OSXSAVE is still set so
    // the hardware does not retain AVX after the fallback clears OSXSAVE.
    unsafe {
        let final_cr4 = apply_cr4_policy(read_cr4(), policy.cr4_bits);
        if policy.use_xsave {
            write_xcr0(policy.xcr0_mask);
        } else if tentative_os_xsave {
            write_xcr0(XCR0_X87);
        }
        write_cr4(final_cr4);
    }

    let mxcsr_mask = unsafe { probe_mxcsr_mask() };
    unsafe {
        asm!("fninit", options(nomem, nostack));
        load_mxcsr(MXCSR_DEFAULT);
    }

    USE_XSAVE.store(policy.use_xsave, Ordering::Release);
    ACTIVE_CR4_FPU.store(policy.cr4_bits, Ordering::Release);
    ACTIVE_XCR0.store(policy.xcr0_mask, Ordering::Release);
    USER_FEATURES.store(policy.user_features, Ordering::Release);
    MXCSR_MASK.store(mxcsr_mask, Ordering::Release);
    BSP_MAX_LEAF.store(max_leaf, Ordering::Release);
    BSP_CPUID1_ECX.store(l1.ecx & USED_CPUID1_ECX, Ordering::Release);
    BSP_CPUID1_EDX.store(l1.edx & USED_CPUID1_EDX, Ordering::Release);
    BSP_CPUID7_EBX.store(ebx7 & USED_CPUID7_EBX, Ordering::Release);
    BSP_XSAVE_SUPPORTED.store(xcr0_supported_lo, Ordering::Release);
    BSP_AVX_SIZE.store(d2.eax, Ordering::Release);
    BSP_AVX_OFFSET.store(d2.ebx, Ordering::Release);
    BSP_XSAVE_BYTES.store(xsave_enabled_bytes, Ordering::Release);
    BSP_XSAVE_FOOTPRINT.store(active_footprint, Ordering::Release);
    INITIALIZED.store(true, Ordering::Release);

    record_cpu_slot(0);
    let policy = active_policy();

    crate::kprintln!(
        "[FPU] bsp: mode={} cr4_fpu=0x{:x} xcr0=0x{:x} mxcsr_mask=0x{:x} user_features=0x{:x} xsave_bytes={}",
        if policy.use_xsave { "XSAVE" } else { "FXSAVE" },
        policy.cr4_bits,
        policy.xcr0_mask,
        mxcsr_mask,
        policy.user_features,
        xsave_enabled_bytes
    );
}

/// Read back live hardware `CR0`/`CR4`/`XCR0` on the calling CPU into `cpu`'s
/// `CpuLocal` slot.
pub fn record_cpu_slot(cpu: usize) {
    let (obs_cr0, obs_cr4, obs_xcr0) = unsafe {
        let cr4 = read_cr4();
        (
            read_cr0(),
            cr4,
            if cr4 & CR4_OSXSAVE != 0 {
                read_xcr0()
            } else {
                XCR0_X87
            },
        )
    };
    let cl = crate::percpu::cpu_slot_mut(cpu);
    cl.set_entry_cr0(obs_cr0);
    cl.set_entry_cr4(obs_cr4);
    cl.set_entry_xcr0(obs_xcr0);
}

/// Probe an AP against the BSP's exact FPU/SIMD signature before enabling
/// OSXSAVE. Returns false after one clear log line when the AP is incompatible;
/// the caller keeps it parked and the BSP continues with the remaining CPUs.
pub fn init_ap(cpu: usize) -> bool {
    assert!(
        INITIALIZED.load(Ordering::Acquire),
        "fpu::init_bsp must precede fpu::init_ap"
    );

    let max_leaf = max_basic_leaf();
    let l1 = cpuid(0x0000_0001, 0);
    let ebx7 = if max_leaf >= 7 {
        cpuid(0x0000_0007, 0).ebx
    } else {
        0
    };
    let has_xsave = (l1.ecx & (1 << 26)) != 0 && max_leaf >= 0xD;
    let (d0, d2) = if has_xsave {
        (cpuid(0x0000_000D, 0), cpuid(0x0000_000D, 2))
    } else {
        (
            super::cpu::CpuRegs::new(0, 0, 0, 0),
            super::cpu::CpuRegs::new(0, 0, 0, 0),
        )
    };

    // The trampoline deliberately does not publish OSXSAVE. Normalize only the
    // baseline x87/SSE bits before probing MXCSR and XSAVE CPUID data.
    unsafe {
        write_cr0(normalize_cr0(read_cr0()));
        write_cr4(apply_cr4_policy(read_cr4(), CR4_OSFXSR | CR4_OSXMMEXCPT));
    }
    let mxcsr_mask = unsafe { probe_mxcsr_mask() };
    let policy = active_policy();
    let ap_footprint = if policy.use_xsave {
        xsave_footprint(policy.xcr0_mask, d2)
    } else {
        0
    };
    let ap = SimdProbe {
        max_leaf,
        cpuid1_ecx: l1.ecx & USED_CPUID1_ECX,
        cpuid1_edx: l1.edx & USED_CPUID1_EDX,
        cpuid7_ebx: ebx7 & USED_CPUID7_EBX,
        xsave_supported: if has_xsave { d0.eax } else { 0 },
        avx_size: d2.eax,
        avx_offset: d2.ebx,
        xsave_footprint: ap_footprint,
        layout_ok: xsave_layout_ok(policy.xcr0_mask, d2),
        mxcsr_mask,
    };
    let bsp = SimdProbe {
        max_leaf: BSP_MAX_LEAF.load(Ordering::Acquire),
        cpuid1_ecx: BSP_CPUID1_ECX.load(Ordering::Acquire),
        cpuid1_edx: BSP_CPUID1_EDX.load(Ordering::Acquire),
        cpuid7_ebx: BSP_CPUID7_EBX.load(Ordering::Acquire),
        xsave_supported: BSP_XSAVE_SUPPORTED.load(Ordering::Acquire),
        avx_size: BSP_AVX_SIZE.load(Ordering::Acquire),
        avx_offset: BSP_AVX_OFFSET.load(Ordering::Acquire),
        xsave_footprint: BSP_XSAVE_FOOTPRINT.load(Ordering::Acquire),
        layout_ok: true, // init_bsp validated XSAVE geometry or downgraded to FXSAVE before publication
        mxcsr_mask: MXCSR_MASK.load(Ordering::Acquire),
    };
    if let Some(reason) = probe_mismatch(&bsp, &ap) {
        if !finish_ap_probe(cpu, false) {
            return false;
        }
        crate::kprintln!("[FPU] cpu{cpu}: incompatible SIMD policy ({reason}); keeping AP offline");
        return false;
    }

    unsafe {
        write_cr4(apply_cr4_policy(read_cr4(), policy.cr4_bits));
        if policy.use_xsave {
            write_xcr0(policy.xcr0_mask);
        }
        asm!("fninit", options(nomem, nostack));
        load_mxcsr(MXCSR_DEFAULT);
    }

    // CPUID component layout matched before OSXSAVE was enabled; confirm the
    // active total size as a second fail-closed check before the AP can run.
    if policy.use_xsave && cpuid(0x0000_000D, 0).ebx != BSP_XSAVE_BYTES.load(Ordering::Acquire) {
        if !finish_ap_probe(cpu, false) {
            return false;
        }
        crate::kprintln!(
            "[FPU] cpu{cpu}: incompatible SIMD policy (active XSAVE size); keeping AP offline"
        );
        return false;
    }

    record_cpu_slot(cpu);
    if !finish_ap_probe(cpu, true) {
        return false;
    }
    true
}

/// Save live hardware FPU/SSE/AVX state into `area` and sanitize immediately so
/// stored thread state can never trigger `#GP(0)` on restore.
///
/// Caller must guarantee `IF=0` (interrupts masked) so this CPU's live vector
/// state cannot change mid-save.
#[inline(never)]
pub fn save(area: &mut FpuSaveArea) {
    let ptr = area.bytes.as_mut_ptr();
    assert_eq!(
        (ptr as usize) & 63,
        0,
        "FpuSaveArea must be 64-byte aligned"
    );
    let use_xsave = USE_XSAVE.load(Ordering::Relaxed);
    let xcr0 = ACTIVE_XCR0.load(Ordering::Relaxed);
    let mxcsr_mask = MXCSR_MASK.load(Ordering::Relaxed);

    if use_xsave {
        let mask_lo = xcr0 as u32;
        unsafe {
            asm!(
                "xsave64 [{}]",
                in(reg) ptr,
                in("eax") mask_lo,
                in("edx") 0u32,
                options(nostack)
            );
        }
    } else {
        unsafe {
            asm!("fxsave64 [{}]", in(reg) ptr, options(nostack));
        }
    }
    area.sanitize_after_save(xcr0, mxcsr_mask, use_xsave);
}

/// Restore sanitized `area` into hardware FPU/SSE/AVX registers.
///
/// Caller must ensure `IF=0` and that this runs immediately before entering
/// Ring 3 without intervening vector instructions.
#[inline(never)]
pub fn restore(area: &FpuSaveArea) {
    let use_xsave = USE_XSAVE.load(Ordering::Relaxed);
    let xcr0 = ACTIVE_XCR0.load(Ordering::Relaxed);
    let mxcsr_mask = MXCSR_MASK.load(Ordering::Relaxed);
    assert!(
        area.validate_for_restore(xcr0, mxcsr_mask, use_xsave),
        "refusing unsafe FpuSaveArea restore"
    );
    let ptr = area.bytes.as_ptr();
    if use_xsave {
        let mask_lo = xcr0 as u32;
        unsafe {
            asm!(
                "xrstor64 [{}]",
                in(reg) ptr,
                in("eax") mask_lo,
                in("edx") 0u32,
                options(nostack)
            );
        }
    } else {
        unsafe {
            asm!("fxrstor64 [{}]", in(reg) ptr, options(nostack));
        }
    }
}

/// Restore clean zeroed FPU/SSE/AVX state before first entry into a new Ring-3
/// thread so no registers leak from prior threads on this CPU.
#[inline(never)]
pub fn restore_clean() {
    restore(&CLEAN_AREA);
}

/// User-visible feature bitmask returned by `SYS_CPU_FEATURES`.
pub fn user_features() -> u64 {
    USER_FEATURES.load(Ordering::Acquire)
}

/// Required FPU/SIMD `CR4` bits published to SMP bring-up checks.
pub fn required_cr4_fpu_bits() -> u64 {
    ACTIVE_CR4_FPU.load(Ordering::Acquire)
}

/// Active `XCR0` component mask (0 when `FXSAVE`-only).
pub fn active_xcr0() -> u64 {
    ACTIVE_XCR0.load(Ordering::Acquire)
}

/// Whether `XSAVE`/`XRSTOR` is active across CPUs.
pub fn use_xsave() -> bool {
    USE_XSAVE.load(Ordering::Acquire)
}

/// Verify every online CPU recorded identical normalized `CR0`/`CR4`/`XCR0`.
pub fn bsp_ap_parity_ok(total_cpus: usize) -> bool {
    if !INITIALIZED.load(Ordering::Acquire) {
        return false;
    }
    let policy = active_policy();
    for cpu in 0..total_cpus {
        let cl = crate::percpu::cpu_slot(cpu);
        if cpu != 0 && !cl.is_online() {
            continue;
        }
        if !cpu_fpu_parity_ok(cl.entry_cr0(), cl.entry_cr4(), cl.entry_xcr0(), policy) {
            return false;
        }
        if !policy.use_xsave && cl.entry_xcr0() != XCR0_X87 {
            return false;
        }
    }
    true
}
