//! Kernel image section boundaries: text / rodata / data / bss.
//!
//! # Why the boundaries come from the PE section table
//!
//! The obvious way to get section boundaries is a linker script that exports
//! `__text_start` / `__etext` / `__edata` / `__end`. That is **not available**
//! on this target, and the reason is not a matter of taste:
//!
//! * `x86_64-unknown-uefi` links with `rust-lld -flavor link`, i.e. LLVM's
//!   COFF/`lld-link` driver. It ignores GNU `-T` scripts outright:
//!   `rust-lld: ignoring unknown argument '-Tkernel.ld'`.
//! * `lld-link` does not synthesise the GNU `__start_<section>` /
//!   `__stop_<section>` symbols either. A probe image that references them
//!   fails to link with `undefined symbol: __start_aios_probe`.
//! * COFF `$`-section ordering (`.rdata$zz`, `.data$zz`) does work — those
//!   merge into their base section — but it cannot bracket `.text`:
//!   `#[link_section = ".text$zz"]` on a *static* makes rustc emit the item as
//!   data, and `lld-link` then emits a **second, non-executable `.text`
//!   output section** to hold it. A probe image built that way ends up with
//!   two `.text` sections, the second carrying `0x40000040`
//!   (initialised data) instead of `0x60000020` (code). That would corrupt
//!   the very layout we are trying to describe.
//!
//! So the image's own section table — emitted by that same linker, and
//! already present in memory at boot — is the only trustworthy description of
//! the image's extents. This module decodes it.
//!
//! # Where `.bss` went
//!
//! A linked `aios-kernel.efi` has **no `.bss` section**: rustc emits
//! zero-initialised statics into `.data`, and the linker records that by
//! giving `.data` a `VirtualSize` larger than its `SizeOfRawData`
//! (`0x7780` vs `0x800` in the reference build). Everything past the
//! file-backed part of a writable section is zero-filled by the loader, which
//! is exactly what `.bss` means, so [`KernelSections::bss`] is derived from
//! that gap. It is flagged as inferred in the report rather than presented as
//! something the linker stated outright.
//!
//! # What Stage B2 does with this
//!
//! Nothing here changes a mapping. [`KernelSections`] only answers "which
//! pages are text / rodata / data / bss"; `vmm::protect_kernel_sections` is
//! the (not yet called) API that applies [`SectionKind::attrs`] to them.
//! Verification lives in [`verify`], which cross-checks the decoded ranges
//! against witness symbols the compiler placed in each section.

use crate::mm::audit::{self, align_up, pages_in, Range, SectionKind};
use crate::mm::vmm;

/// Maximum number of ranges recorded per section kind. A real image has five
/// sections; the slack absorbs future ones without a heap.
const MAX_RANGES: usize = 8;

/// Page-granular boundaries of the running kernel image.
#[derive(Clone, Copy)]
pub struct KernelSections {
    text: [Range; MAX_RANGES],
    text_n: usize,
    rodata: [Range; MAX_RANGES],
    rodata_n: usize,
    data: [Range; MAX_RANGES],
    data_n: usize,
    bss: [Range; MAX_RANGES],
    bss_n: usize,
    image: Range,
    /// Sections listed in the table.
    pub listed: u32,
    /// Sections skipped because the loader discards them (`.reloc`).
    pub discarded: u32,
    /// Sections skipped because they claim more than the image holds.
    pub rejected: u32,
    /// True when at least one bss range was derived from a
    /// `VirtualSize > SizeOfRawData` gap rather than a `.bss` section.
    pub bss_inferred: bool,
}

impl KernelSections {
    fn push(
        kind: SectionKind,
        into: &mut [Range; MAX_RANGES],
        n: &mut usize,
        range: Range,
    ) -> bool {
        if *n >= MAX_RANGES {
            return false;
        }
        into[*n] = range;
        *n += 1;
        let _ = kind;
        true
    }

    pub fn text(&self) -> &[Range] {
        &self.text[..self.text_n]
    }
    pub fn rodata(&self) -> &[Range] {
        &self.rodata[..self.rodata_n]
    }
    pub fn data(&self) -> &[Range] {
        &self.data[..self.data_n]
    }
    pub fn bss(&self) -> &[Range] {
        &self.bss[..self.bss_n]
    }
    /// The whole image, page-rounded outwards.
    pub fn image(&self) -> Range {
        self.image
    }

    /// Copy the ranges the audit reports as `KernelData` into `out`:
    /// initialised data *and* bss, which carry identical permissions. Returns
    /// how many were copied.
    pub fn writable_ranges(&self, out: &mut [Range]) -> usize {
        let mut n = 0;
        for group in [self.data(), self.bss()] {
            for r in group {
                if n >= out.len() {
                    return n;
                }
                out[n] = *r;
                n += 1;
            }
        }
        n
    }

    /// Total pages of mappable image (text + rodata + data + bss).
    pub fn pages(&self) -> u64 {
        pages_in(self.text())
            + pages_in(self.rodata())
            + pages_in(self.data())
            + pages_in(self.bss())
    }

    /// Call `f` once per mappable range, in text/rodata/data/bss order.
    pub fn for_each<F: FnMut(SectionKind, Range)>(&self, mut f: F) {
        for r in self.text() {
            f(SectionKind::Text, *r);
        }
        for r in self.rodata() {
            f(SectionKind::Rodata, *r);
        }
        for r in self.data() {
            f(SectionKind::Data, *r);
        }
        for r in self.bss() {
            f(SectionKind::Bss, *r);
        }
    }
}

/// Decode section ranges for the running kernel image.
///
/// `None` only when the firmware did not report an image extent; a header
/// that fails to parse yields the whole-image fallback (`image` set,
/// everything else empty), which is what lets the audit still report its
/// W^X findings.
pub fn kernel_sections() -> Option<KernelSections> {
    let (base, size) = vmm::kernel_image()?;
    let mut out = KernelSections {
        text: [Range::new(0, 0); MAX_RANGES],
        text_n: 0,
        rodata: [Range::new(0, 0); MAX_RANGES],
        rodata_n: 0,
        data: [Range::new(0, 0); MAX_RANGES],
        data_n: 0,
        bss: [Range::new(0, 0); MAX_RANGES],
        bss_n: 0,
        image: Range::from_bytes(base, size).unwrap_or(Range::page_of(base)),
        listed: 0,
        discarded: 0,
        rejected: 0,
        bss_inferred: false,
    };

    if size < 0x200 {
        return Some(out);
    }

    // SAFETY: every read below is bounds-checked against `size` first, and the
    // image is identity-mapped (present) for the whole boot.
    unsafe {
        let start = base as *const u8;
        let pe_off = read_u32(start, 0x3C) as u64;
        if pe_off == 0 || pe_off.saturating_add(24) > size {
            return Some(out);
        }
        if read_u32(start, pe_off) != 0x0000_4550 {
            return Some(out); // "PE\0\0"
        }
        // COFF header: NumberOfSections at +2, SizeOfOptionalHeader at +16.
        let coff = pe_off + 4;
        if coff.saturating_add(20) > size {
            return Some(out);
        }
        let nsec = (read_u32(start, coff + 2) & 0xFFFF) as u64;
        let opt_size = (read_u32(start, coff + 16) & 0xFFFF) as u64;
        let opt = coff + 20;
        if opt.saturating_add(60) > size {
            return Some(out);
        }
        // Magic is a 16-bit field: mask off MajorLinkerVersion next to it.
        if read_u32(start, opt) & 0xFFFF != 0x020B {
            return Some(out); // not PE32+
        }
        // Optional header: FileAlignment at +36 (0 means "unknown" here).
        let file_align = read_u32(start, opt + 36) as u64;
        let file_align = if file_align.is_power_of_two() {
            file_align
        } else {
            0x200
        };
        let sec_off = opt.saturating_add(opt_size);

        for i in 0..nsec.min(64) {
            let s = sec_off.saturating_add(i * 40);
            if s.saturating_add(40) > size {
                break;
            }
            let vsize = read_u32(start, s + 8) as u64;
            let vaddr = read_u32(start, s + 12) as u64;
            let raw_size = read_u32(start, s + 16) as u64;
            let chars = read_u32(start, s + 36);
            // PE: a VirtualSize of 0 means the raw size is the virtual size.
            let vsize = if vsize != 0 { vsize } else { raw_size };
            out.listed += 1;
            if vaddr == 0 || vsize == 0 {
                out.discarded += 1;
                continue;
            }
            let vstart = base.saturating_add(vaddr);
            let vend = vstart.saturating_add(vsize);
            if vend > base.saturating_add(size) {
                out.rejected += 1;
                continue; // section claims more than the image: ignore it.
            }

            match audit::section_kind(chars) {
                SectionKind::Discarded => out.discarded += 1,
                SectionKind::Text => {
                    if let Some(r) = Range::from_bytes(vstart, vsize) {
                        if !KernelSections::push(
                            SectionKind::Text,
                            &mut out.text,
                            &mut out.text_n,
                            r,
                        ) {
                            out.rejected += 1;
                        }
                    }
                }
                SectionKind::Rodata => {
                    if let Some(r) = Range::from_bytes(vstart, vsize) {
                        if !KernelSections::push(
                            SectionKind::Rodata,
                            &mut out.rodata,
                            &mut out.rodata_n,
                            r,
                        ) {
                            out.rejected += 1;
                        }
                    }
                }
                SectionKind::Bss => {
                    if let Some(r) = Range::from_bytes(vstart, vsize) {
                        if !KernelSections::push(SectionKind::Bss, &mut out.bss, &mut out.bss_n, r)
                        {
                            out.rejected += 1;
                        }
                    }
                }
                SectionKind::Data => {
                    // Split the writable section into its file-backed part and
                    // the zero-filled tail the loader provides (`.bss`).
                    let backed = align_up(raw_size, file_align)
                        .unwrap_or(raw_size)
                        .min(vsize);
                    if let Some(r) = Range::from_bytes(vstart, backed) {
                        if !KernelSections::push(
                            SectionKind::Data,
                            &mut out.data,
                            &mut out.data_n,
                            r,
                        ) {
                            out.rejected += 1;
                        }
                    }
                    // Start the bss range on a page boundary so it can never
                    // overlap the initialised range above it.
                    let bss_start = align_up(vstart.saturating_add(backed), crate::mm::PAGE_SIZE);
                    if let Some(bss_start) = bss_start {
                        if bss_start < vend {
                            if let Some(r) = Range::from_bounds(
                                bss_start,
                                align_up(vend, crate::mm::PAGE_SIZE).unwrap_or(vend),
                            ) {
                                if KernelSections::push(
                                    SectionKind::Bss,
                                    &mut out.bss,
                                    &mut out.bss_n,
                                    r,
                                ) {
                                    out.bss_inferred = true;
                                } else {
                                    out.rejected += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    Some(out)
}

/// Read a little-endian u32 out of the (identity-mapped) kernel image.
///
/// SAFETY: caller guarantees `base + offset + 4 <= size`.
unsafe fn read_u32(base: *const u8, offset: u64) -> u32 {
    core::ptr::read_unaligned(base.add(offset as usize) as *const u32)
}

// ---------------------------------------------------------------------------
// Verification: are the decoded boundaries actually where the compiler put
// things?
// ---------------------------------------------------------------------------

/// A witness in `.text`. Taking the address of a real function is enough; no
/// `#[link_section]` is involved, because putting a *static* in `.text` makes
/// `lld-link` emit a second, non-executable `.text` (see module docs).
fn text_witness() -> u64 {
    // Via a typed fn pointer: casting a function *item* straight to an integer
    // is a `function_casts_as_integer` warning, and a witness must not cost a
    // warning of its own.
    let f: fn() -> bool = vmm::nx_enabled;
    f as u64
}

/// A witness in `.rdata`: eight literal bytes need no relocation, so the
/// compiler places them in the read-only data section.
#[used]
static RODATA_WITNESS: [u8; 8] = *b"RODATWTN";

/// A witness in `.data`: a non-zero initialised mutable static.
#[used]
static mut DATA_WITNESS: u64 = 0x5A5A_A1A1_1A1A_5A5A;

/// A witness for the zero-filled tail: a zero-initialised mutable static.
/// On this target rustc places it in `.data` (which the linker then reports as
/// partly file-backed), so it is checked against data ∪ bss.
#[used]
static mut BSS_WITNESS: [u8; 64] = [0; 64];

/// Outcome of [`verify`].
#[derive(Clone, Copy, Debug, Default)]
pub struct SectionCheck {
    pub text: bool,
    pub rodata: bool,
    pub data: bool,
    pub bss: bool,
    pub disjoint: bool,
    pub inside_image: bool,
}

impl SectionCheck {
    pub fn ok(&self) -> bool {
        self.text && self.rodata && self.data && self.bss && self.disjoint && self.inside_image
    }

    /// Bitmap for the report: one bit per check, in field order.
    pub fn bits(self) -> u32 {
        let mut bits = 0u32;
        bits |= (self.text as u32) << 0;
        bits |= (self.rodata as u32) << 1;
        bits |= (self.data as u32) << 2;
        bits |= (self.bss as u32) << 3;
        bits |= (self.disjoint as u32) << 4;
        bits |= (self.inside_image as u32) << 5;
        bits
    }
}

fn contains_any(ranges: &[Range], addr: u64) -> bool {
    let mut i = 0;
    while i < ranges.len() {
        if ranges[i].contains(addr) {
            return true;
        }
        i += 1;
    }
    false
}

/// Cross-check the decoded boundaries against witness addresses.
///
/// The section table is parsed from memory, so a parse bug would silently
/// report plausible-looking ranges. Each witness is an address the *compiler*
/// chose, so "the witness lies in the range the table claims for that kind" is
/// independent evidence that the decode is right.
pub fn verify(s: &KernelSections) -> SectionCheck {
    let mut check = SectionCheck::default();

    check.text = contains_any(s.text(), text_witness());
    check.rodata = contains_any(s.rodata(), core::ptr::addr_of!(RODATA_WITNESS) as u64);

    // Raw pointers to statics only: no reference is created and no data is
    // read, so there is no aliasing requirement to uphold.
    let data_addr = core::ptr::addr_of!(DATA_WITNESS) as u64;
    let bss_addr = core::ptr::addr_of!(BSS_WITNESS) as u64;
    check.data = contains_any(s.data(), data_addr);
    // Zero-initialised statics land in `.data` on this target, whose
    // file-backed part and zero-filled tail are reported separately.
    check.bss = contains_any(s.data(), bss_addr) || contains_any(s.bss(), bss_addr);

    // Independent compiler placement witness for every entry guard/body page.
    // The whole object must be writable data or loader-zero-filled BSS.
    check.bss &= crate::entry_stack::layout().is_some_and(|stack| {
        let whole = Range::new(stack.guard,
            (crate::entry_stack::GUARD_PAGES + crate::entry_stack::ENTRY_STACK_PAGES) as u64);
        s.image().contains_range(whole)
            && !(s.text().iter().chain(s.rodata()).any(|r| whole.overlaps(*r)))
            && (0..whole.pages).all(|page| {
                let addr = whole.start + page * audit::PAGE_SIZE;
                contains_any(s.data(), addr) || contains_any(s.bss(), addr)
            })
    });

    let mut disjoint = audit::ranges_disjoint(s.text())
        && audit::ranges_disjoint(s.rodata())
        && audit::ranges_disjoint(s.data())
        && audit::ranges_disjoint(s.bss());
    // Cross-kind disjointness: text must not overlap rodata/data/bss, etc.
    if disjoint {
        let mut all: [Range; MAX_RANGES * 4] = [Range::new(0, 0); MAX_RANGES * 4];
        let mut n = 0usize;
        s.for_each(|_kind, r| {
            if n < all.len() {
                all[n] = r;
                n += 1;
            }
        });
        disjoint = audit::ranges_disjoint(&all[..n]);
    }
    check.disjoint = disjoint;

    check.inside_image = audit::ranges_inside(s.image(), s.text())
        && audit::ranges_inside(s.image(), s.rodata())
        && audit::ranges_inside(s.image(), s.data())
        && audit::ranges_inside(s.image(), s.bss());

    check
}
