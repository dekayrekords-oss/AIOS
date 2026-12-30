//! Local APIC driver.
//!
//! Implements local APIC MMIO helpers, enable via IA32_APIC_BASE, EOI, and the
//! local APIC timer (LVT). Also owns the shared interrupt-entry assembly
//! (`apic_irq_common`) and the Rust IRQ dispatcher that acks the LAPIC and
//! bills per-CPU tick counters.
//!
//! # Timer mode
//!
//! TSC-deadline mode is preferred when CPUID.1:ECX[24] says the CPU supports
//! it; otherwise the timer runs in periodic mode off the APIC bus clock. Both
//! modes need a frequency, which is measured once at boot against the 8254
//! PIT (a genuine 1.193182 MHz reference); see [`timer_calibrate`].
//!
//! # Register preservation
//!
//! `apic_irq_common` saves **all** 15 general-purpose registers before calling
//! into Rust and restores them afterwards, so an interrupt is invisible to the
//! interrupted code whether it was taken at CPL 0 or CPL 3. The vector is
//! passed on the stack by the per-vector stub precisely so that no register —
//! RCX included — has to be overwritten before it is saved.
//!
//! # GS balance
//!
//! The IRQ path never executes `swapgs` and never performs a `gs:`-relative
//! access; per-CPU state is reached through `percpu::current()`, which indexes
//! the `CpuLocal` array by the local APIC id from CPUID. An IRQ taken inside
//! the syscall window therefore leaves `CpuLocal::in_syscall` and the two GS
//! base MSRs exactly as it found them, and an IRQ taken from Ring 3 (where GS
//! is the *user* GS base) cannot leak kernel per-CPU state.
//!
//! # Context-save contract
//!
//! The full interrupted state is [`IrqTrapFrame`]: the 15 GPRs, the vector
//! slot, and the five-qword hardware frame. `docs/interrupt-context-contract.md`
//! is the prose half of the contract (what a scheduler must copy to switch,
//! and how the `IRETQ` epilogue of the exception-return path should consume
//! the same frame); the `const _` assertions below are the machine-checked
//! half. They cover both this struct and `proc::ThreadFrame`, which is the
//! scheduler's copy of the same state in the shape `resume_user` pops.

use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};

use crate::arch::x86_64::idt;
use crate::percpu;

#[path = "apic_handoff.rs"]
mod apic_handoff;

/// MSR index for IA32_APIC_BASE.
const IA32_APIC_BASE_MSR: u32 = 0x0000_001B;
/// MSR index for IA32_TSC_DEADLINE (write an absolute TSC value).
const IA32_TSC_DEADLINE_MSR: u32 = 0x0000_06E0;

/// Local APIC register offsets.
pub const LAPIC_ID: u32 = 0x20;
pub const LAPIC_VER: u32 = 0x30;
pub const LAPIC_TPR: u32 = 0x80;
pub const LAPIC_EOI: u32 = 0xB0;
pub const LAPIC_SPURIOUS: u32 = 0xF0;
pub const LAPIC_LVT_TIMER: u32 = 0x320;
pub const LAPIC_LVT_PCINT: u32 = 0x340;
pub const LAPIC_LVT_LINT0: u32 = 0x350;
pub const LAPIC_LVT_LINT1: u32 = 0x360;
pub const LAPIC_TIMER_INITCNT: u32 = 0x380;
/// Current-count register: counts down from INITCNT, read-only.
pub const LAPIC_TIMER_CURCNT: u32 = 0x390;
pub const LAPIC_TIMER_DIV: u32 = 0x3E0;

/// LAPIC SVR: software-enable bit.
const SVR_ENABLE: u32 = 0x100;

/// Spurious vector we program (0x2F).
///
/// The spurious vector must be gated in the IDT (otherwise an occasional
/// spurious delivery would hit an absent entry and raise a #GP). It is gated
/// on the shared IRQ path, whose dispatcher counts it and returns **without**
/// an EOI — see [`apic_irq_dispatch`].
pub const SPURIOUS_VECTOR: u8 = 0x2F;

/// LAPIC LVT timer fields.
const LVT_MASKED: u32 = 1 << 16;
const LVT_PERIODIC: u32 = 1 << 17;
/// LVT timer mode 01: TSC-deadline (IA32_TSC_DEADLINE arms the timer).
const LVT_TSC_DEADLINE: u32 = 1 << 18;

/// LAPIC timer vector we use (0x40).
pub const LAPIC_TIMER_VECTOR: u8 = 0x40;

/// Divide-configuration register value meaning "divide the bus clock by 1".
///
/// The register is *not* an index: 0 selects ÷2, and ÷1 is encoded as
/// 0b1011 (bit 3 plus bits 1:0).
const TIMER_DIV_BY_1: u32 = 0b1011;

/// 8254 PIT ports and its fixed input frequency (1.193182 MHz).
const PIT_CHANNEL0: u16 = 0x40;
const PIT_COMMAND: u16 = 0x43;
const PIT_HZ: u64 = 1_193_182;

/// Global local APIC base (MMIO), set once at init.
static LAPIC_BASE: AtomicU64 = AtomicU64::new(0);

/// Measured APIC bus frequency in Hz (0 = not measured).
static BUS_HZ: AtomicU64 = AtomicU64::new(0);
/// Measured TSC frequency in Hz (0 = not measured).
static TSC_HZ: AtomicU64 = AtomicU64::new(0);
/// True once [`timer_calibrate`] has run.
static CALIBRATED: AtomicBool = AtomicBool::new(false);
/// Per-CPU LAPIC timer mode (see [`TimerMode`]).
///
/// TSC-deadline mode is one-shot. The IRQ handler rearms only when *this*
/// CPU's slot says so. A single shared mode is wrong: each AP's park path
/// calls [`timer_stop`], and that store used to clear the BSP's mode. The
/// BSP's LVT stayed in deadline mode, the deadline MSR stayed 0 after the
/// one pending tick, and no later tick was armed. KVM advertises
/// TSC-deadline; TCG's default CPU does not, so only KVM went silent.
static TIMER_MODE: [AtomicU8; crate::percpu::MAX_CPUS] =
    [const { AtomicU8::new(TimerMode::Off as u8) }; crate::percpu::MAX_CPUS];

/// This CPU's mode slot. [`crate::percpu::current_index`] is always in range.
fn timer_mode_slot() -> &'static AtomicU8 {
    &TIMER_MODE[crate::percpu::current_index()]
}
/// TSC ticks between two timer IRQs when running in TSC-deadline mode.
static TIMER_PERIOD_TSC: AtomicU64 = AtomicU64::new(0);
/// Polls `pit_wait` used before the OUT pin asserted (the cap, if it never did).
static PIT_POLLS: AtomicU32 = AtomicU32::new(0);

/// How the local APIC timer is currently driven.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum TimerMode {
    /// Not started (or stopped).
    Off = 0,
    /// Periodic mode: the LAPIC reloads INITCNT itself.
    Periodic = 1,
    /// TSC-deadline mode: the handler re-arms IA32_TSC_DEADLINE each tick.
    TscDeadline = 2,
}

// ── MMIO helpers ────────────────────────────────────────────────────────────

/// Map an 8-byte LAPIC MMIO register read/write offset to a physical address
/// guard (offset must be within 0xFFC).
fn lapic_addr(offset: u32) -> u64 {
    // Check this CPU even for diagnostic/IRQ accesses that bypass enable().
    require_xapic(rdmsr(IA32_APIC_BASE_MSR));
    LAPIC_BASE.load(Ordering::SeqCst) + (offset & 0xFFC) as u64
}

/// Raw 8-byte MMIO read at `addr`.
unsafe fn mmio_read_u32(addr: u64) -> u32 {
    core::ptr::read_volatile(addr as *const u32)
}

/// Raw 8-byte MMIO write at `addr`.
unsafe fn mmio_write_u32(addr: u64, val: u32) {
    core::ptr::write_volatile(addr as *mut u32, val);
}

/// Read a LAPIC register.
pub fn lapic_read(offset: u32) -> u32 {
    // SAFETY: the LAPIC base is identity mapped and valid.
    unsafe { mmio_read_u32(lapic_addr(offset)) }
}

/// Write a LAPIC register.
pub fn lapic_write(offset: u32, val: u32) {
    // SAFETY: the LAPIC base is identity mapped and valid.
    unsafe { mmio_write_u32(lapic_addr(offset), val) }
}

/// The local APIC base address (from MADT).
pub fn lapic_base() -> u64 {
    LAPIC_BASE.load(Ordering::SeqCst)
}

/// Set the local APIC base (called at init with the MADT-provided value).
pub fn set_lapic_base(addr: u64) {
    LAPIC_BASE.store(addr & 0xFFFF_FFFF_FFFF_F000, Ordering::SeqCst);
}

// ── MSR + CPUID helpers ─────────────────────────────────────────────────────

/// Read a 64-bit MSR.
fn rdmsr(msr: u32) -> u64 {
    let lo: u32;
    let hi: u32;
    // SAFETY: RDMSR on the architectural MSRs we use is valid at CPL 0.
    unsafe {
        asm!(
            "rdmsr",
            in("ecx") msr,
            out("eax") lo,
            out("edx") hi,
            options(nomem, nostack),
        );
    }
    ((hi as u64) << 32) | (lo as u64)
}

/// Write a 64-bit MSR.
fn wrmsr(msr: u32, val: u64) {
    // SAFETY: WRMSR to the architectural MSRs we use with well-formed values.
    unsafe {
        asm!(
            "wrmsr",
            in("ecx") msr,
            in("eax") val as u32,
            in("edx") (val >> 32) as u32,
            options(nomem, nostack),
        );
    }
}

/// Read the time-stamp counter.
pub fn rdtsc() -> u64 {
    let lo: u32;
    let hi: u32;
    // SAFETY: RDTSC is unprivileged and has no memory side effects.
    unsafe {
        asm!("rdtsc", out("eax") lo, out("edx") hi, options(nomem, nostack));
    }
    ((hi as u64) << 32) | (lo as u64)
}

/// True when CPUID.1:ECX[24] reports TSC-deadline support.
pub fn tsc_deadline_supported() -> bool {
    crate::arch::x86_64::cpu::cpuid(0x0000_0001, 0).ecx & (1 << 24) != 0
}

// ── Port I/O (PIT only) ─────────────────────────────────────────────────────

/// Write a byte to an I/O port.
unsafe fn out8(port: u16, val: u8) {
    asm!("out dx, al", in("dx") port, in("al") val, options(nomem, nostack, preserves_flags));
}

/// Read a byte from an I/O port.
unsafe fn in8(port: u16) -> u8 {
    let v: u8;
    asm!("in al, dx", out("al") v, in("dx") port, options(nomem, nostack, preserves_flags));
    v
}

/// Wait for a real terminal count, refusing timeout and invalid readback.
fn pit_wait(ticks: u16) -> Result<(), super::boot_policy::Refusal> {
    // SAFETY: the PC/AT PIT ports; the shared bounded policy refuses an
    // absent or incompatible device instead of accepting its floating bus.
    unsafe {
        out8(PIT_COMMAND, 0x30);
        out8(PIT_CHANNEL0, (ticks & 0xFF) as u8);
        out8(PIT_CHANNEL0, (ticks >> 8) as u8);
        let (polls, result) = super::boot_policy::wait_for_pit(|| {
            // Read-back: latch channel 0 status only.
            out8(PIT_COMMAND, 0xE2);
            in8(PIT_CHANNEL0)
        }, 200_000);
        PIT_POLLS.store(polls, Ordering::Relaxed);
        result
    }
}

// ── Calibration ─────────────────────────────────────────────────────────────

/// PIT counts for a 5 ms measurement window (5 ms × 1.193182 MHz)
/// (A25-168: the window must stay long enough that PIT terminal-count
/// polling latency is a small fraction of it — measured on QEMU/smp4 a
/// 2 ms window shifted the calibrated bus_hz by up to +0.67% vs the 10 ms
/// window, over the 0.5% accuracy budget RT deadlines depend on; at 5 ms
/// the shift is ~half that. The old 10 ms window was ~4.5% of SMP bring-up
/// time, 5 ms is half of that).
const CAL_WINDOW_TICKS: u16 = 5_966;
/// Initial count loaded for the calibration run (≈4.29 s of a 1 GHz bus clock).
const CAL_LAPIC_START: u32 = 0xFFFF_FF00;

// Private simulation build only. Compare each actual pair, including the
// ratio the timer will use. Cross-products of two u64 values fit in u128.
fn lab_choose_clock(samples: [(u64, u64); 3]) -> Option<usize> {
    let close = |a: u128, b: u128| a.abs_diff(b) <= a.min(b) / 200;
    for (i, &(bus, tsc)) in samples.iter().enumerate() {
        if !(1_000..=100_000_000_000).contains(&bus)
            || !(1_000_000..=100_000_000_000).contains(&tsc)
        {
            return None;
        }
        for &(other_bus, other_tsc) in &samples[..i] {
            if !close(bus.into(), other_bus.into())
                || !close(tsc.into(), other_tsc.into())
                || !close(bus as u128 * other_tsc as u128, other_bus as u128 * tsc as u128)
            {
                return None;
            }
        }
    }
    let mut order = [0usize, 1, 2];
    order.sort_unstable_by_key(|&i| (samples[i].1, i));
    Some(order[1])
}

// Delay only the next port access. Only a real PIT status can finish
// the window, and each status read still spends one of 200,000 probes.
fn lab_poll_gap(reference_hz: u64, mut read: impl FnMut() -> u64) -> bool {
    let ticks = (reference_hz / 1_000_000).clamp(1, 100_000);
    let first = read();
    let mut previous = first;
    for _ in 0..128 {
        let now = read();
        if now < previous {
            return false;
        }
        if now - first >= ticks {
            return true;
        }
        previous = now;
    }
    // The fixed iteration limit only allows another status read.
    // Reject an entirely stopped reference counter.
    previous > first
}

// Each I/O operation can include emulator service time. Enclose the
// reload in the two reads around the final byte, and the terminal count
// between the last confirmed low latch and the first high latch.
// The midpoint minimizes the worst error inside this measured interval.
fn lab_span(start: u64, end: u64, edges: [u64; 4]) -> Option<u64> {
    let [pre, post, low, high] = edges;
    if !(0 < start && start <= pre && pre < post && post < low && low < high && high <= end) {
        return None;
    }
    let shortest = low - post;
    let longest = high - pre;
    // Refuse an uncertain correction beyond the paired-clock guard.
    if end - start - shortest > shortest / 200 {
        return None;
    }
    Some(shortest + (longest - shortest) / 2)
}

// Only used for the opt-in simulator. No change to normal RDTSC reads.
fn lab_stamp() -> u64 {
    let lo: u32;
    let hi: u32;
    // SAFETY: the same x86_64 counter with serialization at the I/O edges.
    unsafe {
        asm!("lfence", "rdtsc", "lfence", out("eax") lo, out("edx") hi,
             options(nostack, preserves_flags));
    }
    ((hi as u64) << 32) | u64::from(lo)
}

// Observe the SAME running mode-0 counter through identical transactions
// early and late in each masked lab window. The count latch does not
// reprogram the PIT. The existing status loop still owns termination.
#[derive(Default)]
struct LabPhase {
    n: usize,
    last: u64,
    previous: u16,
    sums: [[u64; 3]; 2],
}

impl LabPhase {
    fn observe(
        &mut self,
        hz: u64,
        post: u64,
        stamp: u64,
        latch: impl FnOnce() -> (u64, u64, u16),
    ) -> bool {
        if stamp < post || stamp < self.last || self.n > 128 {
            return false;
        }
        if self.n == 128 {
            return true;
        }
        let which = self.n / 64;
        let us = 2_000 + 32_000 * which + 47 * (self.n % 64);
        // Nominal frequency only chooses a sample instant. The estimate
        // below uses observed counts and stamps, never a requested rate.
        if (stamp - post) as u128 * 1_000_000 < hz as u128 * us as u128 {
            return true;
        }
        let (before, after, left) = latch();
        if before < stamp || after <= before || !(1..=47_727).contains(&left)
            || (self.n != 0 && left > self.previous)
        {
            return false;
        }
        let values = [before - post, after - post, u64::from(left)];
        let mut next = self.sums[which];
        for (dst, src) in next.iter_mut().zip(values) {
            let Some(v) = dst.checked_add(src) else { return false; };
            *dst = v;
        }
        self.sums[which] = next;
        self.n += 1;
        self.last = after;
        self.previous = left;
        true
    }

    fn fit(&self, edges: [u64; 4]) -> Option<[u64; 6]> {
        let [pre, post, low, high] = edges;
        if self.n != 128 || !(pre < post && post <= self.last && self.last <= low && low < high) {
            return None;
        }
        let [[a, b, c], [d, e, f]] = self.sums;
        if !(a < b && b < d && d < e && c <= 64 * 47_727 && f >= 64)
            || e as u128 > 64 * (self.last - post) as u128
        {
            return None;
        }
        let delta = c.checked_sub(f)?;
        if !(64 * 30_000..=64 * 45_000).contains(&delta) {
            return None;
        }
        // Each elapsed count differs from its integer difference by
        // strictly less than one tick. Sum all 64 pairs, including the
        // widest ones, then intersect with the actual terminal edge.
        let short = (d - b) as u128;
        let long = (e - a) as u128;
        let ticks = u128::from(delta);
        let bottom = (short * 47_727 / (ticks + 64)).max(u128::from(low - post));
        let top = ((long * 47_727 + ticks - 65) / (ticks - 64)).min(u128::from(high - pre));
        if bottom == 0 || bottom > top || top - bottom > bottom / 200 {
            return None;
        }
        // Constrained nearest estimate inside the measured intersection.
        let fit = ((short + long) * 47_727 + ticks) / (2 * ticks);
        let cycles = fit.clamp(bottom, top);
        Some([d - b, e - a, delta, bottom as u64, top as u64, cycles as u64])
    }
}

fn lab_count_latch() -> (u64, u64, u16) {
    // SAFETY: same masked simulator-only channel 0, low/high access
    // format. Consume both bytes before the next status operation.
    unsafe {
        let before = lab_stamp();
        out8(PIT_COMMAND, 0x00);
        let after = lab_stamp();
        let lo = in8(PIT_CHANNEL0);
        let hi = in8(PIT_CHANNEL0);
        (before, after, u16::from_le_bytes([lo, hi]))
    }
}

fn lab_pit_wait(
    ticks: u16,
    reference_hz: u64,
    mut observe: impl FnMut(u64, u64) -> bool,
) -> Result<[u64; 4], super::boot_policy::Refusal> {
    // SAFETY: same masked BSP PIT transaction as pit_wait, in the
    // explicitly selected CI image. Never synthesize a terminal count.
    unsafe {
        out8(PIT_COMMAND, 0x30);
        out8(PIT_CHANNEL0, (ticks & 0xFF) as u8);
        let pre = lab_stamp();
        out8(PIT_CHANNEL0, (ticks >> 8) as u8);
        let post = lab_stamp();
        let mut previous = post;
        let mut low = 0;
        let mut high = 0;
        let mut bad_clock = false;
        let (polls, result) = super::boot_policy::wait_for_pit(|| {
            if !lab_poll_gap(reference_hz, rdtsc) {
                bad_clock = true;
                return 0;
            }
            let edge = lab_stamp();
            out8(PIT_COMMAND, 0xE2);
            let latched = lab_stamp();
            let status = in8(PIT_CHANNEL0);
            bad_clock |= edge < previous || latched <= edge;
            previous = latched;
            match status {
                0x30 => {
                    low = edge;
                    if !bad_clock && !observe(post, latched) {
                        bad_clock = true;
                    }
                }
                0xb0 => high = latched,
                _ => {}
            }
            status
        }, 200_000);
        PIT_POLLS.store(polls, Ordering::Relaxed);
        result?;
        if bad_clock {
            Err(super::boot_policy::Refusal::BadCalibration)
        } else {
            Ok([pre, post, low, high])
        }
    }
}

fn lab_calibrate(prior: (u64, u64)) -> Result<(u64, u64), super::boot_policy::Refusal> {
    const WINDOW: u16 = 47_727;
    let bad = super::boot_policy::Refusal::BadCalibration;
    let mut samples = [(0, 0); 3];
    let mut counts = [(0u32, 0u64, 0u32); 3];
    let mut outer = [(0, 0); 3];
    let mut bounds = [[0u64; 5]; 3];
    let mut centers = [(0u64, 0u64); 3];
    let mut fitted = [[0u64; 6]; 3];
    for (i, pair) in samples.iter_mut().enumerate() {
        let mut phase = LabPhase::default();
        lapic_write(LAPIC_LVT_TIMER, LVT_MASKED);
        lapic_write(LAPIC_TIMER_DIV, TIMER_DIV_BY_1);
        lapic_write(LAPIC_TIMER_INITCNT, CAL_LAPIC_START);
        let start = rdtsc();
        let ok = lab_pit_wait(WINDOW, prior.1, |post, stamp| {
            phase.observe(prior.1, post, stamp, lab_count_latch)
        });
        let end = rdtsc();
        let remaining = lapic_read(LAPIC_TIMER_CURCNT);
        lapic_write(LAPIC_LVT_TIMER, LVT_MASKED);
        if ok.is_err() {
            crate::kprintln!("[SERVO] refused i={} ticks={} polls={}", i, WINDOW,
                PIT_POLLS.load(Ordering::Relaxed));
        }
        outer[i] = super::boot_policy::calibration_frequencies(
            ok.map(|_| ()), CAL_LAPIC_START, remaining, start, end, PIT_HZ, WINDOW,
        ).map_err(|err| lab_reject(
            if ok.is_err() { "window-io" } else { "window-frequency" }, i, phase.n, err,
        ))?;
        let fail = |stage| lab_reject(stage, i, phase.n, bad);
        if remaining == 0 {
            return Err(fail("window-expired"));
        }
        let edges = ok?;
        let mid = lab_span(start, end, edges).ok_or_else(|| fail("span"))?;
        centers[i] = (outer[i].0, mid.checked_mul(PIT_HZ).ok_or_else(|| fail("center-rate"))? / u64::from(WINDOW));
        fitted[i] = phase.fit(edges).ok_or_else(|| fail("phase"))?;
        let cycles = fitted[i][5];
        *pair = (outer[i].0, cycles.checked_mul(PIT_HZ).ok_or_else(|| fail("phase-rate"))? / u64::from(WINDOW));
        let [pre, post, low, high] = edges.map(|x| x - start);
        bounds[i] = [end - start, pre, post, low, high];
        counts[i] = (CAL_LAPIC_START - remaining, cycles, PIT_POLLS.load(Ordering::Relaxed));
    }
    // All three triplets are mandatory. Never discard a sample as an outlier.
    let raw_index = lab_choose_clock(outer).ok_or_else(|| lab_reject("raw-agreement", 3, 384, bad))?;
    let mid_index = lab_choose_clock(centers).ok_or_else(|| lab_reject("center-agreement", 3, 384, bad))?;
    for (i, &[a, b, delta, lo, hi, clocks]) in fitted.iter().enumerate() {
        crate::kprintln!("[SERVO] phase i={} n=64 short={} long={} ticks={} lo={} hi={} cycles={}",
            i, a, b, delta, lo, hi, clocks);
    }
    crate::kprintln!("[SERVO] edge_median i={} hz={}", mid_index, centers[mid_index].1);
    for (i, &(bus, hz)) in outer.iter().enumerate() {
        let [span, pre, post, low, high] = bounds[i];
        crate::kprintln!("[SERVO] edges i={} total={} pre={} post={} low={} high={} bus={} hz={}",
            i, span, pre, post, low, high, bus, hz);
    }
    crate::kprintln!("[SERVO] raw_median i={} hz={}", raw_index, outer[raw_index].1);
    for (i, &(bus, tsc)) in samples.iter().enumerate() {
        let (elapsed, cycles, polls) = counts[i];
        crate::kprintln!("[SERVO] ref i={} ticks={} elapsed={} cycles={} bus={} tsc={} polls={}",
            i, WINDOW, elapsed, cycles, bus, tsc, polls);
    }
    let index = lab_choose_clock(samples).ok_or_else(|| lab_reject("phase-agreement", 3, 384, bad))?;
    let (bus, tsc) = samples[index];
    crate::kprintln!("[SERVO] median i={} bus={} tsc={} prior_bus={} prior_tsc={}",
        index, bus, tsc, prior.0, prior.1);
    lab_program_rate(bus, tsc)
}

/// Measure the APIC bus clock and the TSC against the PIT.
///
/// Both measurements share one 5 ms PIT window: the LAPIC timer free-runs
/// (masked, so no IRQ is delivered) for the duration, and we read the TSC
/// either side. Returns usable `(bus_hz, tsc_hz)` or an explicit refusal;
/// a failed measurement never publishes a calibrated zero clock.
///
/// Called once by the BSP during bring-up with interrupts disabled.
pub fn timer_calibrate() -> Result<(u64, u64), super::boot_policy::Refusal> {
    BUS_HZ.store(0, Ordering::SeqCst);
    TSC_HZ.store(0, Ordering::SeqCst);
    CALIBRATED.store(false, Ordering::SeqCst);
    if !is_initialized() {
        return Err(lab_reject("init", 0, 0, super::boot_policy::Refusal::BadCalibration));
    }
    // Mask the LVT: the counter still runs, but nothing is delivered.
    lapic_write(LAPIC_LVT_TIMER, LVT_MASKED);
    lapic_write(LAPIC_TIMER_DIV, TIMER_DIV_BY_1);
    lapic_write(LAPIC_TIMER_INITCNT, CAL_LAPIC_START);

    let tsc0 = rdtsc();
    let ok = pit_wait(CAL_WINDOW_TICKS);
    let tsc1 = rdtsc();
    let remaining = lapic_read(LAPIC_TIMER_CURCNT);

    // Park the timer again; `timer_start` programs the real mode.
    lapic_write(LAPIC_LVT_TIMER, LVT_MASKED);

    if option_env!("AIOS_B146_SIM_PIT").is_some() && ok.is_err() {
        crate::kprintln!("[SERVO] refused initial ticks={} polls={}", CAL_WINDOW_TICKS,
            PIT_POLLS.load(Ordering::Relaxed));
    }
    let (bus_hz, tsc_hz) = super::boot_policy::calibration_frequencies(
        ok, CAL_LAPIC_START, remaining, tsc0, tsc1, PIT_HZ, CAL_WINDOW_TICKS,
    ).map_err(|err| lab_reject(
        if ok.is_err() { "reference-io" } else { "reference-frequency" }, 0, 0, err,
    ))?;

    // Keep the original validated reference as the sole ordinary boot path.
    let (bus_hz, tsc_hz) = match option_env!("AIOS_B146_SIM_PIT") {
        None => (bus_hz, tsc_hz),
        Some("paced-40ms-v2") if remaining != 0 => lab_calibrate((bus_hz, tsc_hz))?,
        Some("paced-40ms-v2") => return Err(lab_reject(
            "reference-expired", 0, 0, super::boot_policy::Refusal::BadCalibration,
        )),
        _ => return Err(lab_reject("profile", 0, 0, super::boot_policy::Refusal::BadCalibration)),
    };
    BUS_HZ.store(bus_hz, Ordering::SeqCst);
    TSC_HZ.store(tsc_hz, Ordering::SeqCst);
    CALIBRATED.store(true, Ordering::SeqCst);
    Ok((bus_hz, tsc_hz))
}

// Only emit on refusal in the explicitly instrumented simulator. For the
// agreement checks i=3 denotes the whole triplet. Never alter the reason.
fn lab_reject(
    stage: &'static str, i: usize, captured: usize, reason: super::boot_policy::Refusal,
) -> super::boot_policy::Refusal {
    if option_env!("AIOS_B146_SIM_PIT").is_some() {
        crate::kprintln!("[SERVO] calibration_failure stage={} i={} captured={}", stage, i, captured);
    }
    reason
}

// In the long software lab only, QEMU keeps the third masked mode-0 PIT
// counter running modulo 65536 after terminal count. Use only fresh latches.
// No scheduler or command timestamp is available during this calibration.
fn lab_extended_rate(
    prior: u64,
    mut stamp: impl FnMut() -> u64,
    mut latch: impl FnMut() -> (u64, u64, u16),
) -> Option<(u64, u64, u64, u64)> {
    if !(100_000_000..=10_000_000_000).contains(&prior) {
        return None;
    }
    let mut lower = 0u64;
    let mut upper = u64::MAX;
    let mut ticks = 0u64;
    let mut anchors = [(0u64, 0u64, 0u64); 16];
    let mut last = (0u64, 0u64, 0u16);
    for i in 0..=256usize {
        let mut observed = last.1;
        if i > 0 {
            let target = observed.checked_add(prior * 32 / 1000)?;
            // A stopped clock, rollback, long preemption or potential double
            // wrap is fatal. Never skip an interval or retry a bad latch.
            for _ in 0..8_000_000 {
                let now = stamp();
                if now < observed {
                    return None;
                }
                observed = now;
                if observed >= target {
                    break;
                }
            }
            if observed < target {
                return None;
            }
        }
        let (pre, post, count) = latch();
        if pre == 0 || pre < observed || post <= pre || post - pre > prior / 1000 {
            return None;
        }
        if i > 0 {
            if post - last.0 > prior * 48 / 1000 {
                return None;
            }
            let step = u64::from(last.2.wrapping_sub(count));
            if step <= 1 {
                return None;
            }
            let scale = u128::from(PIT_HZ);
            let reference = u128::from(prior);
            let shortest = u128::from(pre - last.1) * scale;
            let longest = u128::from(post - last.0) * scale;
            if shortest * 200 > u128::from(step + 1) * reference * 201
                || longest * 200 < u128::from(step - 1) * reference * 199
            {
                return None;
            }
            ticks += step;
            // One tick of quantization on a difference of two floors.
            // Require every adjacent interval and every origin constraint.
            let adjacent = (last.0, last.1, ticks - step);
            for &(a, b, t) in anchors[..i.min(16)].iter().chain(core::iter::once(&adjacent)) {
                let d = ticks - t;
                let lo = u128::from(pre - b) * scale / u128::from(d + 1);
                let hi = (u128::from(post - a) * scale + u128::from(d - 2)) / u128::from(d - 1);
                lower = lower.max(u64::try_from(lo).ok()?);
                upper = upper.min(u64::try_from(hi).ok()?);
                if lower > upper {
                    return None;
                }
            }
        }
        if i < anchors.len() {
            anchors[i] = (pre, post, ticks);
        }
        last = (pre, post, count);
        crate::kprintln!("[RATE] i={} pre={} post={} count={}", i, pre, post, count);
    }
    if ticks < 8 * PIT_HZ || ticks > 11 * PIT_HZ
        || u128::from(upper - lower) * 2_000_000 > u128::from(lower)
        || lower * 200 < prior * 199 || upper * 200 > prior * 201
    {
        return None;
    }
    Some((ticks, lower, upper, lower + (upper - lower) / 2))
}

fn lab_program_rate(bus: u64, prior: u64) -> Result<(u64, u64), super::boot_policy::Refusal> {
    let fail = |stage| lab_reject(stage, 3, 384, super::boot_policy::Refusal::BadCalibration);
    match option_env!("MEOW_OS_M1_LAB_PROFILE") {
        None | Some("uninterrupted-60-v1") => Ok((bus, prior)),
        Some("uninterrupted-300-v1" | "uninterrupted-600-v1" | "uninterrupted-1800-v1") => {
            let (ticks, lo, hi, hz) = lab_extended_rate(prior, lab_stamp, lab_count_latch)
                .ok_or_else(|| fail("long-counter"))?;
            crate::kprintln!("[RATE] ticks={} prior={} lo={} hi={} hz={}", ticks, prior, lo, hi, hz);
            Ok((bus, hz))
        }
        _ => Err(fail("long-profile")),
    }
}

/// The measured APIC bus frequency (0 before [`timer_calibrate`]).
pub fn bus_hz() -> u64 {
    BUS_HZ.load(Ordering::SeqCst)
}

/// The measured TSC frequency (0 before [`timer_calibrate`]).
pub fn tsc_hz() -> u64 {
    TSC_HZ.load(Ordering::SeqCst)
}

// ── Timer control ───────────────────────────────────────────────────────────

/// Program and start this CPU's local APIC timer for `period_us`, preferring
/// TSC-deadline mode when CPUID reports it.
///
/// Returns the mode actually selected. Falls back to periodic mode when
/// TSC-deadline is unavailable or the calibration did not produce a usable
/// TSC frequency, and to a fixed conservative count when the APIC bus
/// frequency is also unknown.
pub fn timer_start(vector: u8, period_us: u64) -> TimerMode {
    if !is_initialized() {
        return TimerMode::Off;
    }

    let tsc_hz = TSC_HZ.load(Ordering::SeqCst);
    let bus_hz = BUS_HZ.load(Ordering::SeqCst);

    let mode = if tsc_deadline_supported() && tsc_hz >= 1_000_000 {
        // Absolute deadline arithmetic: the handler re-arms from this period.
        let period_tsc = tsc_hz.saturating_mul(period_us) / 1_000_000;
        if period_tsc == 0 {
            TimerMode::Periodic
        } else {
            TIMER_PERIOD_TSC.store(period_tsc, Ordering::SeqCst);
            // Mask → select the mode → arm. The SDM requires the LVT to be
            // masked across the mode switch.
            lapic_write(LAPIC_LVT_TIMER, LVT_MASKED | vector as u32);
            lapic_write(LAPIC_LVT_TIMER, LVT_TSC_DEADLINE | vector as u32);
            wrmsr(IA32_TSC_DEADLINE_MSR, rdtsc().wrapping_add(period_tsc));
            TimerMode::TscDeadline
        }
    } else {
        TimerMode::Periodic
    };

    if mode == TimerMode::TscDeadline {
        timer_mode_slot().store(mode as u8, Ordering::SeqCst);
        return mode;
    }

    // Periodic mode: initial count for `period_us` of bus clock.
    let count = if bus_hz >= 1_000 {
        (bus_hz.saturating_mul(period_us) / 1_000_000).clamp(1, 0xFFFF_FFFF)
    } else {
        // No usable measurement: keep the historical fixed count.
        0x400_000
    };
    lapic_write(LAPIC_LVT_TIMER, LVT_MASKED | vector as u32);
    lapic_write(LAPIC_TIMER_DIV, TIMER_DIV_BY_1);
    lapic_write(LAPIC_TIMER_INITCNT, count as u32);
    lapic_write(LAPIC_LVT_TIMER, LVT_PERIODIC | vector as u32);
    timer_mode_slot().store(TimerMode::Periodic as u8, Ordering::SeqCst);
    TimerMode::Periodic
}

/// Arm the next TSC deadline. Called by the timer IRQ handler when running in
/// TSC-deadline mode; a no-op in the other modes.
pub fn timer_rearm() {
    if timer_mode() != TimerMode::TscDeadline {
        return;
    }
    let period = TIMER_PERIOD_TSC.load(Ordering::SeqCst);
    if period == 0 {
        return;
    }
    wrmsr(IA32_TSC_DEADLINE_MSR, rdtsc().wrapping_add(period));
}

/// Mask this CPU's local APIC timer and mark only this CPU off.
///
/// Does not change any other CPU's mode. The park path runs this on each
/// AP; those APICs were never armed, and the BSP must keep rearming.
pub fn timer_stop() {
    lapic_write(LAPIC_LVT_TIMER, LVT_MASKED);
    timer_mode_slot().store(TimerMode::Off as u8, Ordering::SeqCst);
}

/// The mode this CPU's local APIC timer is currently running in.
pub fn timer_mode() -> TimerMode {
    match timer_mode_slot().load(Ordering::SeqCst) {
        1 => TimerMode::Periodic,
        2 => TimerMode::TscDeadline,
        _ => TimerMode::Off,
    }
}

/// Human-readable name of the active timer mode.
pub fn timer_mode_name() -> &'static str {
    match timer_mode() {
        TimerMode::Off => "off",
        TimerMode::Periodic => "periodic",
        TimerMode::TscDeadline => "tsc-deadline",
    }
}

/// TSC ticks between two timer IRQs in TSC-deadline mode (0 otherwise).
pub fn timer_period_tsc() -> u64 {
    TIMER_PERIOD_TSC.load(Ordering::SeqCst)
}

/// One sample of how the local APIC timer is armed, for a boot diagnosis.
///
/// Reads only. The numbers are printed on the `smp` acceptance line so a
/// remote-gate run records them in the harness report.
pub struct TimerArm {
    pub bus_hz: u64,
    pub tsc_hz: u64,
    pub period_tsc: u64,
    pub lvt: u32,
    pub current: u32,
    pub tpr: u32,
    pub deadline: u64,
    pub tsc_now: u64,
    pub apic_base_msr: u64,
    pub mmio: u64,
    /// 1 when vector 0x40 is in-service, else 0.
    pub isr: u32,
    /// 1 when vector 0x40 is pending in the IRR, else 0.
    pub irr: u32,
    pub pit_polls: u32,
}

/// Read the timer's arming state. Safe to call once the LAPIC MMIO base is set.
pub fn timer_arm_snapshot() -> TimerArm {
    let vector = LAPIC_TIMER_VECTOR;
    // Admit this CPU explicitly before the raw IA32_APIC_BASE value enters the
    // snapshot. Do not rely on another field's `lapic_read` having run first.
    let apic_base_msr = rdmsr(IA32_APIC_BASE_MSR);
    require_xapic(apic_base_msr);
    TimerArm {
        bus_hz: bus_hz(),
        tsc_hz: tsc_hz(),
        period_tsc: timer_period_tsc(),
        lvt: lapic_read(LAPIC_LVT_TIMER),
        current: lapic_read(LAPIC_TIMER_CURCNT),
        tpr: lapic_read(LAPIC_TPR),
        deadline: rdmsr(IA32_TSC_DEADLINE_MSR),
        tsc_now: rdtsc(),
        apic_base_msr,
        mmio: lapic_base(),
        isr: lapic_vector_bit(0x100, vector),
        irr: lapic_vector_bit(0x200, vector),
        pit_polls: PIT_POLLS.load(Ordering::Relaxed),
    }
}

/// Bit `vector` of an LAPIC bitfield whose 32-bit registers start at `base`
/// and are spaced 16 bytes apart (ISR at 0x100, IRR at 0x200).
fn lapic_vector_bit(base: u32, vector: u8) -> u32 {
    let reg = base + (u32::from(vector) / 32) * 0x10;
    let bit = vector % 32;
    (lapic_read(reg) >> bit) & 1
}

// ── LAPIC enable / EOI / spurious ───────────────────────────────────────────

/// Refuse unsupported handoff without logging locks or any LAPIC access.
///
/// Public for callers that publish an xAPIC-only result (the SMP acceptance
/// banner) to check the same MSR readback before emitting it, not to validate
/// arbitrary software-generated MSR words.
pub fn require_xapic(apic_base: u64) {
    if let Err(message) = apic_handoff::xapic_handoff(apic_base) {
        unsafe { asm!("cli", options(nomem, nostack)); }
        for &byte in message {
            if !super::serial::write_byte_raw_bounded(byte) {
                break;
            }
        }
        crate::graphics::paint_fatal_refusal_bytes(message);
        loop {
            unsafe { asm!("hlt", options(nomem, nostack)); }
        }
    }
}

/// Enable the local APIC: set the global-enable bit in IA32_APIC_BASE.
pub fn enable() {
    let base = rdmsr(IA32_APIC_BASE_MSR);
    require_xapic(base);
    // Admission above leaves EXTD clear. Preserve the entire readback (BSP,
    // base address and other bits); set only global enable, without relocation.
    let new_val = apic_handoff::xapic_enable_value(base);
    wrmsr(IA32_APIC_BASE_MSR, new_val);
}

/// Mask the LVT entries that could otherwise deliver a vector the kernel has
/// not gated.
///
/// After reset the local APIC programs LINT0 as *ExtINT*, unmasked: in that
/// mode it accepts the vector the legacy 8259 supplies, so an unmasked PIC line
/// reaches the CPU on a vector this kernel knows nothing about even though the
/// APIC "owns" delivery. Masking LINT0 (and the performance-counter LVT, whose
/// reset state is not defined to be masked) makes the gated vectors the only
/// possible sources.
///
/// LINT1 is left alone: it is the NMI pin, and masking it would hide real
/// hardware errors.
pub fn mask_legacy_lvts() {
    for offset in [LAPIC_LVT_LINT0, LAPIC_LVT_PCINT] {
        lapic_write(offset, lapic_read(offset) | LVT_MASKED);
    }
}

/// Program the SVR to enable the local APIC with our spurious vector.
pub fn enable_spurious() {
    let svr = lapic_read(LAPIC_SPURIOUS);
    lapic_write(LAPIC_SPURIOUS, svr | SVR_ENABLE | SPURIOUS_VECTOR as u32);
}

/// Send an End-Of-Interrupt and account for it.
///
/// Every delivered, non-spurious IRQ must reach this exactly once — no more,
/// no less. Spurious deliveries are not acknowledged (see
/// [`apic_irq_dispatch`]); a spurious EOI would end a real in-service
/// interrupt.
pub fn eoi() {
    lapic_write(LAPIC_EOI, 0);
    IRQ_EOI.fetch_add(1, Ordering::SeqCst);
}

/// The current CPU's LAPIC id (from the MMIO LAPIC ID register).
pub fn read_id() -> u32 {
    lapic_read(LAPIC_ID) >> 24
}

/// The local APIC version register (bits 0..7 are the version).
pub fn read_version() -> u32 {
    lapic_read(LAPIC_VER)
}

/// True once `set_lapic_base` has been called.
///
/// `LAPIC_BASE` defaults to 0, and dereferencing that would read unmapped
/// memory. Exception diagnostics run on a path that cannot afford a second
/// fault, so they check this first and report `apic=0x0` instead of faulting.
pub fn is_initialized() -> bool {
    LAPIC_BASE.load(Ordering::SeqCst) != 0
}

// ── IRQ accounting ──────────────────────────────────────────────────────────

/// Every IRQ the dispatcher has been entered for, spurious ones included.
static IRQ_DELIVERED: AtomicU64 = AtomicU64::new(0);
/// Every EOI written to the LAPIC.
static IRQ_EOI: AtomicU64 = AtomicU64::new(0);
/// Deliveries on the spurious vector (counted, not acknowledged).
static IRQ_SPURIOUS: AtomicU64 = AtomicU64::new(0);
/// Deliveries taken from Ring 3.
static IRQ_FROM_RING3: AtomicU64 = AtomicU64::new(0);
/// Deliveries taken from Ring 0.
static IRQ_FROM_RING0: AtomicU64 = AtomicU64::new(0);
/// Deliveries taken from Ring 0 while the syscall window was open.
static IRQ_IN_SYSCALL: AtomicU64 = AtomicU64::new(0);
/// Ring-3 deliveries whose RFLAGS were sanitized before the return to Ring 3.
static IRQ_FLAGS_SANITIZED: AtomicU64 = AtomicU64::new(0);
/// Deepest IST1 frame observed, in bytes below the IST1 top. One delivery
/// costs [`IST_FRAME_BYTES`]; anything deeper means a delivery was taken
/// while another was still on the stack, i.e. the interrupts nested.
static IRQ_MAX_FRAME_DEPTH: AtomicU64 = AtomicU64::new(0);
/// Deliveries that were taken on top of another delivery's frame.
static IRQ_NESTED: AtomicU64 = AtomicU64::new(0);
/// Deliveries on a vector with no registered handler.
static IRQ_UNHANDLED: AtomicU64 = AtomicU64::new(0);

/// A consistent snapshot of the IRQ accounting counters.
///
/// Read with interrupts off: the three EOI-related counters are updated at
/// different points in the dispatcher, so a torn read taken while the timer is
/// running would report a false imbalance.
#[derive(Clone, Copy, Debug)]
pub struct IrqStats {
    pub delivered: u64,
    pub eoi: u64,
    pub spurious: u64,
    pub from_ring3: u64,
    pub from_ring0: u64,
    pub in_syscall: u64,
    /// Ring-3 deliveries whose user-controlled RFLAGS bits (NT / IOPL / RF)
    /// were cleared before the return to Ring 3.
    pub flags_sanitized: u64,
    /// Deepest IST1 frame seen, in bytes below the IST1 top
    /// ([`IST_FRAME_BYTES`] for a single, non-nested delivery).
    pub max_frame_depth: u64,
    /// Deliveries taken on top of another delivery's frame.
    pub nested: u64,
    pub unhandled: u64,
}

impl IrqStats {
    /// True when every delivered, non-spurious IRQ was acknowledged exactly
    /// once and no EOI was written without a delivery.
    pub fn eoi_balanced(&self) -> bool {
        self.eoi == self.delivered.saturating_sub(self.spurious) && self.eoi <= self.delivered
    }
}

/// Zero every IRQ accounting counter.
///
/// Bring-up calls this once, after the IDT is loaded and the firmware's
/// leftover state has been drained: the counters are meant to describe *this*
/// kernel's interrupt handling, and a delivery the firmware latched in the
/// local APIC before we took the APIC over is not something this kernel got
/// wrong. Anything counted from here on is ours.
pub fn reset_irq_stats() {
    IRQ_DELIVERED.store(0, Ordering::SeqCst);
    IRQ_EOI.store(0, Ordering::SeqCst);
    IRQ_SPURIOUS.store(0, Ordering::SeqCst);
    IRQ_FROM_RING3.store(0, Ordering::SeqCst);
    IRQ_FROM_RING0.store(0, Ordering::SeqCst);
    IRQ_IN_SYSCALL.store(0, Ordering::SeqCst);
    IRQ_FLAGS_SANITIZED.store(0, Ordering::SeqCst);
    IRQ_MAX_FRAME_DEPTH.store(0, Ordering::SeqCst);
    IRQ_NESTED.store(0, Ordering::SeqCst);
    IRQ_UNHANDLED.store(0, Ordering::SeqCst);
}

/// Read the IRQ counters atomically with respect to the dispatcher.
///
/// The previous IF state is restored rather than blindly re-enabled: this runs
/// during bring-up, while delivery is still deliberately off, and an
/// unconditional `sti` here would let the (already started) timer interrupt
/// code that is not finished setting itself up.
pub fn irq_stats() -> IrqStats {
    let saved_flags: u64;
    // SAFETY: pushfq/cli/pop is a standard way to capture and mask IF.
    unsafe {
        asm!(
            "pushfq",
            "cli",
            "pop {}",
            out(reg) saved_flags,
            options(nomem, nostack)
        );
    }
    let s = IrqStats {
        delivered: IRQ_DELIVERED.load(Ordering::Relaxed),
        eoi: IRQ_EOI.load(Ordering::Relaxed),
        spurious: IRQ_SPURIOUS.load(Ordering::Relaxed),
        from_ring3: IRQ_FROM_RING3.load(Ordering::Relaxed),
        from_ring0: IRQ_FROM_RING0.load(Ordering::Relaxed),
        in_syscall: IRQ_IN_SYSCALL.load(Ordering::Relaxed),
        flags_sanitized: IRQ_FLAGS_SANITIZED.load(Ordering::Relaxed),
        max_frame_depth: IRQ_MAX_FRAME_DEPTH.load(Ordering::Relaxed),
        nested: IRQ_NESTED.load(Ordering::Relaxed),
        unhandled: IRQ_UNHANDLED.load(Ordering::Relaxed),
    };
    // SAFETY: restores exactly the IF state captured above; every other bit
    // popfq could change is already the caller's own value.
    unsafe {
        asm!(
            "push {}",
            "popfq",
            in(reg) saved_flags,
            options(nomem, nostack)
        );
    }
    s
}

/// Raise a software interrupt on `vector` (used to exercise a gate directly).
///
/// `int` from CPL 0 through a DPL-0 interrupt gate is always permitted. The
/// gate runs on its IST stack exactly as a hardware delivery would, so this is
/// how the spurious-vector test drives vector 0x2F without hardware help.
///
/// `int` only takes an immediate, so the vector is matched rather than passed.
/// Only vectors that are actually gated can be raised; anything else is
/// silently ignored rather than turned into a #GP.
pub fn raise_software_irq(vector: u8) -> bool {
    // SAFETY: every vector reachable here is gated in the IDT (installed by
    // `smp::setup_shared_idt`), and the handler returns through `iretq`
    // without disturbing kernel state. No `nomem`/`nostack`: the handler runs
    // on the IST1 stack and touches memory the compiler cannot see.
    unsafe {
        match vector {
            SPURIOUS_VECTOR => asm!("int 0x2f"),
            LAPIC_TIMER_VECTOR => asm!("int 0x40"),
            crate::arch::x86_64::ioapic::IOAPIC_TEST_VECTOR => asm!("int 0x41"),
            _ => return false,
        }
    }
    true
}

// ── Interrupt entry ─────────────────────────────────────────────────────────

/// The IRQ-side counterpart of `idt::ExceptionFrame`.
///
/// Layout, from the lowest address:
///
/// ```text
/// [0..120)   SavedRegs   — all 15 GPRs, pushed by apic_irq_common
/// [120]      vector      — pushed by the per-vector stub
/// [128]      rip         ┐
/// [136]      cs          │
/// [144]      rflags      │ the raw hardware frame; it is five qwords on
/// [152]      user_rsp    │ *every* delivery, Ring 3 or Ring 0, because the
/// [160]      user_ss     ┘ gate uses IST1 (see `apic_irq_common`)
/// ```
///
/// On a Ring-0 delivery `user_rsp`/`user_ss` hold the interrupted RSP and
/// `KERNEL_DS`: the CPU pushed them because IST1 forces a stack switch, not
/// because the privilege level changed. The return path uses `user_rsp` to get
/// back off the interrupt stack — see `apic_irq_common`.
///
/// The vector is passed on the stack, matching the exception stubs, so no
/// interrupted register is overwritten before it is saved.
#[repr(C)]
pub struct IrqFrame {
    pub gpr: idt::SavedRegs,
    pub vector: u64,
    pub rip: u64,
    pub cs: u64,
    pub rflags: u64,
}

const _: () = {
    assert!(
        core::mem::size_of::<IrqFrame>() == 120 + 8 + 24,
        "IrqFrame is 152 bytes"
    );
    assert!(core::mem::offset_of!(IrqFrame, gpr) == 0);
    assert!(core::mem::offset_of!(IrqFrame, vector) == 120);
    assert!(core::mem::offset_of!(IrqFrame, rip) == 128);
    assert!(core::mem::offset_of!(IrqFrame, cs) == 136);
    assert!(core::mem::offset_of!(IrqFrame, rflags) == 144);
    // The user RSP/SS slots exist only for a Ring-3 delivery.
    assert!(core::mem::size_of::<IrqFrame>() + 16 == 168);
};

/// The complete interrupted state, i.e. [`IrqFrame`] plus the two stack slots
/// the CPU pushes on every IST delivery.
///
/// `apic_irq_common` does not build this struct — it stops at `rflags` because
/// the dispatcher has no use for the stack slots — but the slots are there on
/// the stack and `iretq` consumes them, so the layout is the contract:
///
/// ```text
/// base ─┬─ [  0 .. 120)  SavedRegs — 15 GPRs, stored by apic_irq_common
///       ├─ [120]         vector    — pushed by the per-vector stub
///       ├─ [128]         rip       ┐
///       ├─ [136]         cs        │
///       ├─ [144]         rflags    ├─ the CPU-pushed hardware frame; five
///       ├─ [152]         rsp       │  qwords on *every* delivery because
///       └─ [160]         ss        ┘  IST1 forces a stack switch
/// ```
///
/// On a CPL-0 delivery `cs`/`ss` hold the kernel selectors but `rsp` still
/// holds the *interrupted* stack pointer: the CPU pushed it because the gate
/// switched stacks, not because the privilege level changed. That is what
/// makes one `add rsp, 128; iretq` correct at both privilege levels, and it is
/// why a context switch can recover the interrupted stack from the frame
/// instead of from a second source of truth.
///
/// This is the state §3 copies to switch threads involuntarily. A switch also
/// needs CR3 (not in the frame: the interrupted address space) and the
/// `KernelCtx` of the interrupted kernel control path.
#[repr(C)]
pub struct IrqTrapFrame {
    pub gpr: idt::SavedRegs,
    pub vector: u64,
    pub rip: u64,
    pub cs: u64,
    pub rflags: u64,
    pub rsp: u64,
    pub ss: u64,
}

const _: () = {
    assert!(
        core::mem::size_of::<IrqTrapFrame>() == 168,
        "IrqTrapFrame is 168 bytes"
    );
    assert!(core::mem::align_of::<IrqTrapFrame>() == 8);
    assert!(core::mem::offset_of!(IrqTrapFrame, gpr) == 0);
    assert!(core::mem::offset_of!(IrqTrapFrame, vector) == 120);
    assert!(core::mem::offset_of!(IrqTrapFrame, rip) == 128);
    assert!(core::mem::offset_of!(IrqTrapFrame, cs) == 136);
    assert!(core::mem::offset_of!(IrqTrapFrame, rflags) == 144);
    assert!(core::mem::offset_of!(IrqTrapFrame, rsp) == 152);
    assert!(core::mem::offset_of!(IrqTrapFrame, ss) == 160);

    // The dispatcher's shorter view must agree with the full one, or the
    // struct a context switch copies and the struct the dispatcher reads are
    // describing different memory.
    assert!(core::mem::offset_of!(IrqFrame, gpr) == core::mem::offset_of!(IrqTrapFrame, gpr));
    assert!(core::mem::offset_of!(IrqFrame, vector) == core::mem::offset_of!(IrqTrapFrame, vector));
    assert!(core::mem::offset_of!(IrqFrame, rip) == core::mem::offset_of!(IrqTrapFrame, rip));
    assert!(core::mem::offset_of!(IrqFrame, cs) == core::mem::offset_of!(IrqTrapFrame, cs));
    assert!(core::mem::offset_of!(IrqFrame, rflags) == core::mem::offset_of!(IrqTrapFrame, rflags));
    assert!(core::mem::size_of::<IrqFrame>() == core::mem::offset_of!(IrqTrapFrame, rsp));

    // The stored GPR block is the same shape the exception path builds, so one
    // `SavedRegs` type describes both interrupt and exception entry.
    assert!(core::mem::size_of::<idt::SavedRegs>() == 120);

    // `proc::ThreadFrame` is the scheduler's copy of the same state in the
    // shape `resume_user` pops: 15 GPRs in SyscallFrame order followed by the
    // five-qword IRET frame. It has no vector slot, so its IRET tail sits 8
    // bytes lower than this struct's. Pin the relationship so the two views
    // can never drift apart unnoticed.
    assert!(core::mem::size_of::<crate::proc::ThreadFrame>() == 160);
    assert!(core::mem::align_of::<crate::proc::ThreadFrame>() == 8);
    assert!(
        core::mem::offset_of!(crate::proc::ThreadFrame, rip) + 8
            == core::mem::offset_of!(IrqTrapFrame, rip)
    );
    assert!(
        core::mem::offset_of!(crate::proc::ThreadFrame, user_rsp) + 8
            == core::mem::offset_of!(IrqTrapFrame, rsp)
    );
    assert!(
        core::mem::offset_of!(crate::proc::ThreadFrame, user_ss) + 8
            == core::mem::offset_of!(IrqTrapFrame, ss)
    );
};

impl IrqTrapFrame {
    /// Translate this interrupt frame into the scheduler's [`ThreadFrame`].
    ///
    /// The two carry the same information — 15 GPRs plus the five-qword IRET
    /// tail — but the GPRs are in a different order (`SavedRegs` vs
    /// `SyscallFrame`) because each entry path saves in the order it naturally
    /// produces. The conversion is therefore field-by-field, and it is written
    /// down here rather than in the scheduler so that a change to either layout
    /// breaks the build instead of silently switching threads into a
    /// half-translated frame.
    ///
    /// This is the conversion §3 (involuntary preemption) performs when it
    /// switches out of the timer IRQ. Phase 1 did not call it, because phase 1
    /// never switched in interrupt context.
    pub fn to_thread_frame(&self) -> crate::proc::ThreadFrame {
        let g = &self.gpr;
        crate::proc::ThreadFrame {
            rax: g.rax,
            rcx: g.rcx,
            r11: g.r11,
            rdi: g.rdi,
            rsi: g.rsi,
            rdx: g.rdx,
            r10: g.r10,
            r8: g.r8,
            r9: g.r9,
            rbx: g.rbx,
            rbp: g.rbp,
            r12: g.r12,
            r13: g.r13,
            r14: g.r14,
            r15: g.r15,
            rip: self.rip,
            cs: self.cs,
            rflags: self.rflags,
            user_rsp: self.rsp,
            user_ss: self.ss,
        }
    }
}

impl IrqFrame {
    /// True when the interrupt was taken from Ring 3 (`cs.rpl == 3`).
    pub fn from_user(&self) -> bool {
        self.cs & 0x3 == 0x3
    }

    /// The complete [`IrqTrapFrame`] this frame is the prefix of.
    ///
    /// `apic_irq_common` hands the dispatcher the shorter [`IrqFrame`], but the
    /// two slots that complete it (`rsp`, `ss`) are on the stack immediately
    /// above `rflags`: the gate uses IST1, so the CPU pushes all five qwords on
    /// every delivery, from Ring 0 and Ring 3 alike. Reading them through the
    /// longer struct is exactly what the `iretq` at the end of the entry path
    /// does, and the `const _` assertions above pin the two layouts together.
    pub fn as_trap_frame(&self) -> &IrqTrapFrame {
        // SAFETY: `IrqFrame` is a prefix of `IrqTrapField` at the same
        // alignment (asserted above), and the two extra slots the CPU pushed
        // are inside the same live frame on IST1.
        unsafe { &*(self as *const IrqFrame as *const IrqTrapFrame) }
    }
}

// The shared interrupt entry assembly.
//
// Entry state: `[rsp]` is the vector pushed by the per-vector stub and
// `[rsp + 8]` is the raw hardware frame. No register has been modified yet,
// so every interrupted value — RCX included — is still live.
//
// # The hardware frame is five qwords, always
//
// Every IRQ gate is installed with IST index 1, so delivery *always* performs
// a stack switch — and a stack switch makes the CPU push SS:RSP:RFLAGS:CS:RIP
// even when the interrupted code was already at CPL 0. The frame is therefore
// uniformly `[rip][cs][rflags][rsp][ss]`, not three qwords from Ring 0 and
// five from Ring 3. (Verified by dumping the frame from the dispatcher: with
// `IST1 = 0x516000` the `IrqFrame` base lands at `0x515f58`, i.e.
// `IST1 - (120 + 8 + 40)`, for a CPL-0 delivery as well.)
//
// The return is the payoff: because the delivery switched stacks, `iretq`
// runs the *stack-switch* return path and pops all five qwords, reloading RSP
// and SS from the frame. The interrupted stack pointer therefore comes back
// whether the CPU was at CPL 0 or CPL 3, and the same two instructions
// (`add rsp, 128; iretq`) are correct for both.
//
// (An earlier revision of this file assumed the frame was three qwords on a
// CPL-0 delivery and tried to rebuild a short frame on the interrupted stack
// before returning. That was wrong: the CPU pops the full five because the
// IST switch is a stack switch regardless of privilege change, so the short
// frame made `iretq` load RSP and SS from whatever followed it.)
//
// It saves all 15 GPRs *below* the vector slot, calls the Rust dispatcher
// with `(vector, &IrqFrame)` per the SysV ABI, then restores the GPRs and
// returns through the frame as described above.
core::arch::global_asm!(
    r#"
    .text
    .global apic_irq_common
    .align 16

apic_irq_common:
    # [rsp]     = vector (pushed by the per-vector stub)
    # [rsp + 8] = hardware frame (rip, cs, rflags, rsp, ss)

    # The interrupted context's Direction Flag is not ours to run on. Ring 3
    # can set it with a single `std`, and a kernel that then executes a
    # forward-copying string instruction (anything LLVM lowers a struct copy
    # into) walks the wrong way through memory. Clearing it here costs one
    # instruction and costs the interrupted code nothing: the hardware frame
    # still holds the original RFLAGS with DF set and the `iretq` below
    # restores it. `syscall_entry` does the same thing for the same reason.
    cld

    # NT, IOPL, RF and AC are the same class of live-kernel hazard as DF, and one the `iretq`
    # at the bottom of this path cannot restore its way out of: the interrupt
    # gate clears IF (and TF) but *preserves* NT and RF, so a Ring 3 context
    # that raised them with `popfq` hands them straight to the kernel on
    # entry. IRET in IA-32e with EFLAGS.NT set performs a task switch, which
    # is not supported, so the return faults with #GP(0) in ring 0 instead of
    # returning -- and it does that on the kernel's *own* exit path, which no
    # amount of sanitising the saved frame can prevent. The register itself
    # has to be fixed, here, before anything can execute an `iretq`.
    #
    # `pushfq`/`popfq` is balanced and touches no GPR, so this is safe before
    # the register save below, and the hardware frame is above RSP throughout:
    # it keeps the original image, which the dispatcher sanitizes separately
    # before the return. The mask is the model's, so the live register and the
    # saved image agree on what userspace may not set.
    pushfq
    and qword ptr [rsp], {sanitize_mask}
    popfq

    # Room for the 15 GPRs, below the vector slot.
    sub rsp, 120
    mov [rsp + {off_r15}], r15
    mov [rsp + {off_r14}], r14
    mov [rsp + {off_r13}], r13
    mov [rsp + {off_r12}], r12
    mov [rsp + {off_rbp}], rbp
    mov [rsp + {off_rbx}], rbx
    mov [rsp + {off_r11}], r11
    mov [rsp + {off_r10}], r10
    mov [rsp + {off_r9}],  r9
    mov [rsp + {off_r8}],  r8
    mov [rsp + {off_rax}], rax
    mov [rsp + {off_rcx}], rcx
    mov [rsp + {off_rdx}], rdx
    mov [rsp + {off_rsi}], rsi
    mov [rsp + {off_rdi}], rdi

    # RSP is now the IrqFrame base; every GPR is saved, so rax/rdx are free for
    # the call. Keep the base in RBX as well: RAX is caller-saved, so the
    # dispatcher is free to clobber it, and restoring RSP from a clobbered RAX
    # makes `iretq` return to a garbage address (a #GP at a nonsense RIP). RBX
    # is callee-saved under both the SysV and Microsoft x64 ABIs, and the
    # interrupted RBX is restored from the frame below.
    mov rax, rsp
    mov rbx, rax                    # frame base, survives the call
    and rsp, -16
    sub rsp, 32             # SysV: rsp is 16-byte aligned at the call

    mov rcx, [rax + {off_vector}]   # arg1 = vector
    mov rdx, rax                    # arg2 = &IrqFrame
    call apic_irq_dispatch

    mov rsp, rbx                    # back to the IrqFrame base

    mov r15, [rsp + {off_r15}]
    mov r14, [rsp + {off_r14}]
    mov r13, [rsp + {off_r13}]
    mov r12, [rsp + {off_r12}]
    mov rbp, [rsp + {off_rbp}]
    mov rbx, [rsp + {off_rbx}]
    mov r11, [rsp + {off_r11}]
    mov r10, [rsp + {off_r10}]
    mov r9,  [rsp + {off_r9}]
    mov r8,  [rsp + {off_r8}]
    mov rax, [rsp + {off_rax}]
    mov rcx, [rsp + {off_rcx}]
    mov rdx, [rsp + {off_rdx}]
    mov rsi, [rsp + {off_rsi}]
    mov rdi, [rsp + {off_rdi}]

    # Drop the SavedRegs block and the vector slot, leaving the five-qword
    # hardware frame. `iretq` pops all five and reloads RSP and SS, because the
    # delivery switched stacks through the IST: the interrupted stack pointer
    # is restored from the frame whether the CPU was at CPL 0 or CPL 3, so the
    # kernel never comes back running on the interrupt stack.
    add rsp, 128
    iretq
"#,
    off_r15 = const core::mem::offset_of!(idt::SavedRegs, r15),
    off_r14 = const core::mem::offset_of!(idt::SavedRegs, r14),
    off_r13 = const core::mem::offset_of!(idt::SavedRegs, r13),
    off_r12 = const core::mem::offset_of!(idt::SavedRegs, r12),
    off_rbp = const core::mem::offset_of!(idt::SavedRegs, rbp),
    off_rbx = const core::mem::offset_of!(idt::SavedRegs, rbx),
    off_r11 = const core::mem::offset_of!(idt::SavedRegs, r11),
    off_r10 = const core::mem::offset_of!(idt::SavedRegs, r10),
    off_r9 = const core::mem::offset_of!(idt::SavedRegs, r9),
    off_r8 = const core::mem::offset_of!(idt::SavedRegs, r8),
    off_rax = const core::mem::offset_of!(idt::SavedRegs, rax),
    off_rcx = const core::mem::offset_of!(idt::SavedRegs, rcx),
    off_rdx = const core::mem::offset_of!(idt::SavedRegs, rdx),
    off_rsi = const core::mem::offset_of!(idt::SavedRegs, rsi),
    off_rdi = const core::mem::offset_of!(idt::SavedRegs, rdi),
    off_vector = const core::mem::offset_of!(IrqFrame, vector),
    sanitize_mask = const crate::sched_model::RFLAGS_KERNEL_ENTRY_MASK,
);

extern "C" {
    fn apic_irq_common();
}

/// Address of the shared irq common entry (used to build per-vector stubs).
pub fn irq_common_addr() -> u64 {
    apic_irq_common as *const () as u64
}

/// Rust-level IRQ dispatcher, called by the assembly with the vector in RCX
/// and a pointer to the [`IrqFrame`] in RDX.
///
/// Contract: every delivered IRQ that is *not* on the spurious vector is
/// acknowledged with exactly one EOI, and spurious deliveries get none.
///
/// This function must stay allocation-free and must not touch GS: it runs on
/// the IST1 stack with a process address space possibly loaded, and it has to
/// be safe from Ring 3 where GS holds the *user* GS base.
/// One delivery's IST1 frame, in bytes: `SavedRegs`, the vector slot the stub
/// pushed, and the five-qword hardware frame the CPU pushed.
///
/// Asserted so the nesting test below cannot silently start comparing against
/// a number that no longer describes the frame.
pub const IST_FRAME_BYTES: u64 = core::mem::size_of::<IrqTrapFrame>() as u64;
const _: () = assert!(IST_FRAME_BYTES == 168);

/// Record how deep in IST1 this delivery's frame sits.
///
/// Every gate is an interrupt gate running on IST1, so a delivery always
/// starts from the same place: `IST1 top - IST_FRAME_BYTES`. A frame *below*
/// that can only have been pushed by a second delivery taken while the first
/// was still on the stack — a nested interrupt — and that is the thing worth
/// counting, because every handler in this kernel is written on the
/// assumption that it owns IST1 outright.
///
/// Measured rather than maintained with an enter/exit counter for a reason:
/// the timer's preemption path leaves through `resume_kernel` and never
/// returns, so a counter it incremented would never be decremented and would
/// report a nesting that never happened. The frame address is self-describing
/// and needs no matching exit.
fn note_frame_depth(base: u64) {
    let cpu = crate::percpu::current();
    // The BSP still runs on the boot GDT, whose IST1 differs from the
    // per-CPU stack recorded in slot 0. APs run on their per-CPU GDTs.
    let mut top = if cpu.cpu_id == 0 {
        crate::arch::x86_64::bsp_ist1()
    } else {
        cpu.ist1_top()
    };
    if top == 0 {
        top = crate::arch::x86_64::bsp_ist1();
    }
    if top == 0 || base >= top {
        return;
    }
    let depth = top - base;
    if depth > IST_FRAME_BYTES {
        IRQ_NESTED.fetch_add(1, Ordering::Relaxed);
    }
    IRQ_MAX_FRAME_DEPTH.fetch_max(depth, Ordering::Relaxed);
}

#[no_mangle]
pub extern "C" fn apic_irq_dispatch(vector: u64, frame: *mut IrqFrame) {
    let v = vector as u8;
    let measure = v == LAPIC_TIMER_VECTOR && crate::proc::servo_irq_probe();
    let entered = if measure { rdtsc() } else { 0 };
    IRQ_DELIVERED.fetch_add(1, Ordering::SeqCst);

    // SAFETY: apic_irq_common saved every GPR at [rsp] and passed that address
    // in RDX, so the pointer is valid for the whole call.
    let frame = unsafe { &mut *frame };
    note_frame_depth(frame as *mut IrqFrame as u64);
    if frame.from_user() {
        IRQ_FROM_RING3.fetch_add(1, Ordering::SeqCst);
        // A Ring-3 delivery returns to a context whose RFLAGS the interrupted
        // code controls, and three of those bits are a privilege problem
        // rather than a state problem:
        //
        // * NT — an `iretq` that pops NT set performs a *task switch*, which
        //   IA-32e does not support, so the return faults instead of
        //   returning. Ring 3 can set NT with `popfq`, so a timer interrupt
        //   taken at the wrong instant would fault in the kernel's own exit
        //   path.
        // * IOPL — must never let Ring 3 raise its own I/O privilege.
        // * RF — suppresses #DB on the resumed instruction.
        //
        // The mask is the one the scheduler model owns and the two resume
        // epilogues already apply, so every path that hands RFLAGS back to
        // Ring 3 agrees on what userspace may not set. DF is deliberately not
        // in it: it is ordinary user state and must survive the interrupt.
        frame.rflags &= crate::sched_model::RFLAGS_SANITIZE_MASK;
        IRQ_FLAGS_SANITIZED.fetch_add(1, Ordering::SeqCst);
    } else {
        IRQ_FROM_RING0.fetch_add(1, Ordering::SeqCst);
        // `percpu::current()` resolves the CPU by APIC id, never through GS,
        // so this is safe from any context. It reads the flag that says GS has
        // been exchanged in; we must not change it.
        if percpu::current().in_syscall() {
            IRQ_IN_SYSCALL.fetch_add(1, Ordering::SeqCst);
        }
    }

    // The spurious vector carries no ISR bit. It is counted and dropped
    // without an EOI: writing one would acknowledge a real in-service
    // interrupt. This is also why the gate must exist at all — an ungated
    // spurious vector raises #GP.
    if v == SPURIOUS_VECTOR {
        IRQ_SPURIOUS.fetch_add(1, Ordering::SeqCst);
        return;
    }

    match v {
        LAPIC_TIMER_VECTOR => {
            percpu::on_timer_tick();
            // TSC-deadline is one-shot: arm the next deadline.
            timer_rearm();
        }
        crate::arch::x86_64::ioapic::IOAPIC_TEST_VECTOR => {
            crate::arch::x86_64::ioapic::on_test_irq();
        }
        crate::arch::x86_64::ioapic::PS2_MOUSE_VECTOR => {
            crate::input::on_mouse_irq();
        }
        // Cross-CPU IPI from the transport in `smp` (Gate 5A). It publishes its
        // own acknowledgement and raises the target's reschedule flag; see the
        // consumer contract in that module's header.
        crate::arch::x86_64::smp::RESCHEDULE_VECTOR => {
            crate::arch::x86_64::smp::on_reschedule_ipi();
        }
        // Reserved MSI-X/MSI vectors: hand off to the consumer registered for
        // this vector. A vector with no consumer is acknowledged and dropped,
        // never counted as unhandled — the range is claimed by the device
        // transport even while a table entry is being reconfigured.
        v if crate::msix::is_msix_vector(v) => {
            crate::msix::dispatch(v, frame as *mut IrqFrame);
        }
        _ => {
            IRQ_UNHANDLED.fetch_add(1, Ordering::SeqCst);
        }
    }

    // Exactly one EOI per delivered, non-spurious IRQ.
    //
    // This stays *ahead* of the scheduler on purpose: the accounting has to be
    // complete before anything that might not come back.
    let ack = if measure { rdtsc() } else { 0 };
    eoi();
    let captured = if measure {
        let done = rdtsc();
        crate::proc::servo_irq_note(entered, ack, done, frame.from_user());
        done
    } else { 0 };

    // §3: the timer may take the CPU from the interrupted thread, whether or
    // not that thread asked to give it up.
    //
    // Kept behind the EOI and behind the vector match for two separate
    // reasons. The EOI has to be written first because a switch abandons the
    // interrupt stack and never returns here. Only the timer asks, because it
    // is the only vector whose arrival says something about how long the
    // interrupted thread has been running — a device IRQ is not a statement
    // about the slice.
    if v == LAPIC_TIMER_VECTOR {
        crate::proc::irq_preempt(frame);
        // A switch can abandon this stack. Only stamp an actual return.
        if captured != 0 {
            crate::proc::servo_irq_return(captured, rdtsc());
        }
    }
}
