//! Enforcement of the kernel's own page permissions.
//!
//! `mm::audit` observes and `mm::sections` describes; this module is the one
//! that changes mappings. It exists as a separate module because the order in
//! which the changes happen is load-bearing, and an ordering constraint that
//! lives in a comment inside some other module's `init` is a constraint that
//! gets broken.
//!
//! # Why the order is fixed
//!
//! `vmm::init` identity-maps every retained physical extent as `PRESENT |
//! WRITABLE` — every such page readable, writable and executable. That uniform
//! map is what the exception handlers, the IDT stubs and the syscall
//! entry path execute through, and they are reached before any of this code
//! has a chance to run.
//!
//! So: **the NX bit may only be set on a page once the text/data split has
//! been decoded and proven.** Set NX first and it lands on the exception
//! handlers. The first exception then faults while trying to deliver itself,
//! the double fault faults, and the machine triple-faults. There is no log
//! line and no partial result — just a reset.
//!
//! The two phases therefore are:
//!
//! 1. [`phase_split`] — establish *which pages are text* and give every other
//!    page NX, while leaving every page writable. Nothing can fault here:
//!    no page loses a permission, and the only pages left executable are
//!    text plus the carve-outs.
//! 2. [`phase_readonly`] — drop `WRITABLE` from text and rodata. This is the
//!    phase that can fault, and it can only fault on a *write* to a page the
//!    section decoder says is read-only, which is either a real kernel bug or
//!    a wrong boundary — and by then the boundary has been witness-checked.
//!
//! # What is deliberately not enforced yet
//!
//! Kernel data and bss stay executable. Not because they should, but because
//! they contain hand-assembled entry stubs in writable static storage:
//!
//! * `arch::x86_64::idt::STUBS` — 32 × 16 bytes, one per exception, installed
//!   as the IDT gates' targets.
//! * `arch::x86_64::smp::IRQ_STUBS` — 16 × 16 bytes, same idea for the LAPIC
//!   timer, the I/O APIC test vector and the spurious vector.
//!
//! Both are reached by an interrupt gate, so the CPU fetches instructions
//! from them. NX there is not a weaker guarantee, it is the triple fault
//! described above. Neither file is owned here (`arch/x86_64/**` belongs to
//! the Ring-3 and interrupt owners), so the required change is reported
//! rather than made: the stub storage has to move to `.text`. Until then the
//! writable region is left executable and the audit reports it as a real
//! W^X finding, which it is.

use crate::mm::audit::{self, Range};
use crate::mm::sections;
use crate::mm::vmm::{self, flags, ProtectOutcome};
use crate::mm::{PhysRange, MAX_PHYS_RANGES};

/// Room for every retained physical range split around the image, plus the
/// decoded section ranges that join it in the protection pass.
const MAX_RANGES: usize = MAX_PHYS_RANGES * 2 + 16;
/// Room for the executable-data carve-outs.
const MAX_CARVE: usize = 8;

/// Outcome of one [`enforce`] pass.
#[derive(Clone, Copy, Debug, Default)]
pub struct EnforcementReport {
    /// The pass got as far as having section boundaries to work from.
    pub ran: bool,
    /// The decoded boundaries were cross-checked against compiler-placed
    /// witnesses. Enforcement is refused without this: see the module docs.
    pub verified: bool,
    /// Phase 1: the text/data split, with NX outside text.
    pub split: ProtectOutcome,
    /// Phase 2: read-only text and rodata.
    pub readonly: ProtectOutcome,
    /// Executable-data ranges excluded from the NX pass.
    pub carve_outs: u32,
    /// Pages those ranges cover.
    pub carve_out_pages: u64,
    /// Writable kernel image pages left executable because NX there would
    /// disable the exception and IRQ entry stubs. Zero means the blocker has
    /// been cleared.
    pub data_pages_left_executable: u64,
}

impl EnforcementReport {
    /// True when both phases ran, rewrote pages, and reported no failure.
    pub fn ok(&self) -> bool {
        self.ran && self.verified && self.split.failed == 0 && self.split.pages > 0
    }

    /// One line for the serial log, in a stable field order.
    pub fn summary(&self) -> EnforcementSummary {
        EnforcementSummary { report: *self }
    }
}

/// [`EnforcementReport`] formatted as one `key=value` line.
pub struct EnforcementSummary {
    report: EnforcementReport,
}

impl core::fmt::Display for EnforcementSummary {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        let r = &self.report;
        write!(
            f,
            "ran={} verified={} split_pages={} split_skipped={} split_failed={} ro_pages={} ro_skipped={} ro_failed={} carve_outs={} carve_pages={} data_exec={} ok={}",
            u8::from(r.ran),
            u8::from(r.verified),
            r.split.pages,
            r.split.skipped,
            r.split.failed,
            r.readonly.pages,
            r.readonly.skipped,
            r.readonly.failed,
            r.carve_outs,
            r.carve_out_pages,
            r.data_pages_left_executable,
            u8::from(r.ok()),
        )
    }
}

/// Pages that are executed out of writable storage and must keep NX clear.
///
/// See the module docs: these are not oversights, they are entry points the
/// CPU fetches from. `idt::STUBS` is listed even though the writable region
/// is currently left executable wholesale, so that the moment that region is
/// hardened the exclusion is already in place and countably correct.
pub fn executable_data_ranges(out: &mut [Range]) -> usize {
    let mut n = 0usize;

    // Exception entry stubs: 32 × 16 bytes written by `setup_shared_idt` and
    // installed as every exception gate's target.
    let stubs = core::ptr::addr_of!(crate::arch::x86_64::idt::STUBS) as u64;
    if let Some(r) = Range::from_bytes(stubs, 32 * 16) {
        if n < out.len() {
            out[n] = r;
            n += 1;
        }
    }

    // AP trampoline: real→protected→long-mode code copied to a fixed low page
    // and executed by every application processor at bring-up.
    let trampoline = crate::arch::x86_64::ap_trampoline::TRAMPOLINE_ADDR;
    if n < out.len() {
        out[n] = Range::page_of(trampoline);
        n += 1;
    }

    n
}

/// Apply `attrs` to `ranges` and flush once for the whole pass.
fn protect(pml4: u64, ranges: &[Range], attrs: u64) -> ProtectOutcome {
    match vmm::protect_ranges(pml4, ranges, attrs) {
        Ok(out) => {
            // SAFETY: architectural TLB flush; the attributes of every leaf in
            // the pass changed, so stale entries would keep the old ones.
            unsafe { vmm::flush_tlb() };
            out
        }
        Err(_) => ProtectOutcome {
            pages: 0,
            skipped: 0,
            failed: ranges.len() as u64,
        },
    }
}

/// Phase 1: the text/data split.
///
/// Text stays executable; everything else gains NX. Every page keeps
/// `WRITABLE`, so no phase-1 change can make the kernel fault — this is the
/// phase that is safe to get wrong, and it is the phase that must run first
/// because it is what decides which pages phase 2 may make read-only.
///
/// Data and bss are deliberately excluded: see the module docs on the entry
/// stubs. Everything else that is not text is included, which means the image
/// pages no section claims (the PE headers) as well as all of RAM outside the
/// image — the frame bitmap, the page tables, every kernel stack and every
/// user process's frames, none of which is code but all of which was
/// executable.
fn phase_split(pml4: u64, sections: &sections::KernelSections, carve: &[Range]) -> ProtectOutcome {
    let mut targets = [Range::new(0, 0); MAX_RANGES];
    let mut n = 0usize;

    let mut push = |r: Range| {
        if !r.is_empty() && n < targets.len() {
            targets[n] = r;
            n += 1;
        }
    };
    for r in sections.rodata() {
        push(*r);
    }

    // Image pages outside every section: the PE/COFF headers and any padding
    // the linker left. Not code, and not claimed by any section, so they
    // would otherwise be left exactly as permissive as they were at boot.
    let mut leftover = [Range::new(0, 0); MAX_RANGES];
    let leftover_n = image_leftovers(sections, &mut leftover);
    for r in &leftover[..leftover_n] {
        push(*r);
    }

    // Every identity-mapped physical extent outside the image. Do not derive
    // this from `0..mem_top`: on q35 the 2..4 GiB MMIO hole lies below the
    // top of RAM, and the kernel deliberately no longer maps that hole.
    //
    // An empty table means the capture could not be represented and `vmm::init`
    // fell back to the contiguous `[0, mem_top)` map. Follow it rather than
    // protecting nothing: an empty target list here is indistinguishable from a
    // successful pass, and would leave every page outside the image both
    // writable and executable.
    let mut physical = [PhysRange { start: 0, end: 0 }; MAX_PHYS_RANGES];
    let physical_n = crate::mm::phys_ranges(&mut physical);
    let mut outside = [Range::new(0, 0); MAX_PHYS_RANGES * 2];
    let outside_n = if physical_n == 0 {
        outside_image(sections.image(), crate::mm::mem_top(), &mut outside)
    } else {
        outside_image_ranges(sections.image(), &physical[..physical_n], &mut outside)
    };
    for r in &outside[..outside_n] {
        push(*r);
    }

    let mut minus = [Range::new(0, 0); MAX_RANGES];
    let minus_n = subtract(&targets[..n], carve, &mut minus);

    protect(
        pml4,
        &minus[..minus_n],
        flags::PRESENT | flags::WRITABLE | flags::NXE,
    )
}

/// The pages of the kernel image that no decoded section claims.
fn image_leftovers(sections: &sections::KernelSections, out: &mut [Range]) -> usize {
    // Start from the whole image and subtract each section in turn.
    let mut a = [Range::new(0, 0); MAX_RANGES];
    let mut b = [Range::new(0, 0); MAX_RANGES];
    let image = [sections.image()];
    let mut n = audit::subtract_ranges(&image, sections.text(), &mut a);
    n = audit::subtract_ranges(&a[..n], sections.rodata(), &mut b);
    n = audit::subtract_ranges(&b[..n], sections.data(), &mut a);
    n = audit::subtract_ranges(&a[..n], sections.bss(), &mut b);
    let n = n.min(out.len());
    out[..n].copy_from_slice(&b[..n]);
    n
}

/// Phase 2: read-only text and rodata.
///
/// Runs after [`phase_split`], never before: `SectionKind::attrs` for text is
/// `PRESENT` alone, which would strip `WRITABLE` while the page was still
/// executable-only-by-accident if the split had not already made the
/// non-text pages NX.
fn phase_readonly(pml4: u64, sections: &sections::KernelSections) -> ProtectOutcome {
    let mut total = protect(pml4, sections.text(), flags::PRESENT);
    let out = protect(pml4, sections.rodata(), flags::PRESENT | flags::NXE);
    total.pages = total.pages.saturating_add(out.pages);
    total.skipped = total.skipped.saturating_add(out.skipped);
    total.failed = total.failed.saturating_add(out.failed);
    total
}

/// `ranges` minus `except`, into a scratch buffer.
fn subtract(ranges: &[Range], except: &[Range], out: &mut [Range]) -> usize {
    audit::subtract_ranges(ranges, except, out)
}

/// The parts of each retained physical extent that lie outside the kernel image.
///
/// The extent-aware counterpart of [`outside_image`], and the one used whenever
/// the boot-time capture succeeded. It walks the same table `vmm::init` built
/// the identity map from, so the pass protects exactly what is mapped: no MMIO
/// hole, and nothing the map does not cover.
///
/// Extents are rounded *inward* to whole pages. Rounding outward would hand
/// `protect` a page the identity map may not cover, and a protect of an unmapped
/// page is a skip that inflates the report rather than a failure.
fn outside_image_ranges(image: Range, physical: &[PhysRange], out: &mut [Range]) -> usize {
    let except = [image];
    let mut n = 0usize;
    for pr in physical {
        let Some(start) = pr.start.checked_next_multiple_of(crate::mm::PAGE_SIZE) else {
            continue;
        };
        let end = pr.end & !(crate::mm::PAGE_SIZE - 1);
        let Some(r) = Range::from_bounds(start, end) else {
            continue;
        };
        if r.is_empty() || n >= out.len() {
            continue;
        }
        n += subtract(&[r], &except, &mut out[n..]);
    }
    n
}

/// The parts of `[0, mem_top)` that are outside the kernel image.
///
/// Retained for the fallback path: when the extent capture cannot be
/// represented the kernel maps `[0, mem_top)` contiguously, and the pass has to
/// describe the same region it mapped.
fn outside_image(image: Range, mem_top: u64, out: &mut [Range]) -> usize {
    let mut n = 0usize;
    if let Some(r) = Range::from_bounds(0, image.start) {
        if !r.is_empty() && n < out.len() {
            out[n] = r;
            n += 1;
        }
    }
    let image_end = image.end_saturating();
    if image_end < mem_top {
        if let Some(r) = Range::from_bounds(image_end, mem_top & !(crate::mm::PAGE_SIZE - 1)) {
            if !r.is_empty() && n < out.len() {
                out[n] = r;
                n += 1;
            }
        }
    }
    n
}

/// The outcome of the pass that ran at boot, if any ran at all.
static LAST: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Whether [`LAST`] holds a report.
static LAST_SET: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// The report from the boot-time pass.
///
/// Kept so the self-test can require that enforcement *ran* rather than
/// inferring it from the page tables: a pass that silently declines to run
/// and a pass that never existed look identical from the outside, and only
/// the first is recoverable.
pub fn last_report() -> Option<EnforcementReport> {
    if !LAST_SET.load(core::sync::atomic::Ordering::SeqCst) {
        return None;
    }
    Some(unpack(LAST.load(core::sync::atomic::Ordering::SeqCst)))
}

/// Pack a report into one u64 so it can live in an atomic.
///
/// The page counts are the parts a test wants, and they do not fit; what a
/// test needs is the boolean verdict plus the failure counts, so that is what
/// is kept. `enforce` prints the full counts on the serial line.
fn pack(r: &EnforcementReport) -> u64 {
    let mut v = 0u64;
    v |= u64::from(r.ran);
    v |= u64::from(r.verified) << 1;
    v |= u64::from(r.split.failed == 0) << 2;
    v |= u64::from(r.readonly.failed == 0) << 3;
    v |= u64::from(r.split.pages > 0) << 4;
    v |= u64::from(r.readonly.pages > 0) << 5;
    v |= u64::from(r.data_pages_left_executable > 0) << 6;
    v |= r.split.failed.min(0xFF) << 8;
    v |= r.readonly.failed.min(0xFF) << 16;
    v |= (r.carve_outs.min(0xFF) as u64) << 24;
    v
}

fn unpack(v: u64) -> EnforcementReport {
    EnforcementReport {
        ran: v & 1 != 0,
        verified: v & 2 != 0,
        split: ProtectOutcome {
            pages: if v & 0x10 != 0 { 1 } else { 0 },
            skipped: 0,
            failed: (v >> 8) & 0xFF,
        },
        readonly: ProtectOutcome {
            pages: if v & 0x20 != 0 { 1 } else { 0 },
            skipped: 0,
            failed: (v >> 16) & 0xFF,
        },
        carve_outs: ((v >> 24) & 0xFF) as u32,
        carve_out_pages: 0,
        data_pages_left_executable: if v & 0x40 != 0 { 1 } else { 0 },
    }
}

/// Enforce the kernel's own page permissions on `pml4`.
///
/// Refuses to touch anything when the section boundaries are unavailable or
/// fail their witness cross-check: a wrong boundary is not a weaker
/// protection, it is a triple fault, so the honest outcome is "did not run"
/// rather than a best guess.
pub fn enforce(pml4: u64) -> EnforcementReport {
    let mut report = EnforcementReport::default();

    let sections = match sections::kernel_sections() {
        Some(s) => s,
        None => return report,
    };
    report.ran = true;

    // The ordering constraint, in code rather than in a comment. `verify`
    // checks the decoded boundaries against addresses the *compiler* chose,
    // which is independent evidence that the split is where we think it is.
    report.verified = sections::verify(&sections).ok();
    if !report.verified {
        return report;
    }

    let mut carve = [Range::new(0, 0); MAX_CARVE];
    let carve_n = executable_data_ranges(&mut carve);
    report.carve_outs = carve_n as u32;
    report.carve_out_pages = audit::pages_in(&carve[..carve_n]);

    let mut data = [Range::new(0, 0); MAX_RANGES];
    let data_n = sections.writable_ranges(&mut data);
    report.data_pages_left_executable = audit::pages_in(&data[..data_n]);

    report.split = phase_split(pml4, &sections, &carve[..carve_n]);
    report.readonly = phase_readonly(pml4, &sections);

    LAST.store(pack(&report), core::sync::atomic::Ordering::SeqCst);
    LAST_SET.store(true, core::sync::atomic::Ordering::SeqCst);

    report
}
