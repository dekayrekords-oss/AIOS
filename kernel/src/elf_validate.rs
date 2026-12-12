#![allow(dead_code)]

//! Pure ELF64 image-shape rules shared by the kernel loader and the host suite.
//!
//! Like `crate::mm::audit`, this module has no `crate::` dependencies, no
//! allocator and no `std`, so the *same* arithmetic the loader runs on real
//! hardware is compiled into `xtask`'s host suite via `#[path]` and unit tested
//! off-target against synthetic header values. That matters more here than in
//! the audit module: every rule below is a bounds check over integers that a
//! malformed image chooses.
//!
//! # Why the checks live here rather than inline
//!
//! The defect class is integer overflow. The kernel is built `--release`, where
//! `a + b` wraps instead of trapping, so a bounds check written with `+` is a
//! check that can be talked around by picking a large `size`. Every rule here
//! uses checked arithmetic, says *which* rule refused, and is host-tested
//! against the exact values that would have wrapped it.
//!
//! # Which constraints are the loader's own contract
//!
//! Each rule is justified by something this loader requires, not by a general
//! idea of a "safe ELF" — rejecting layouts the format supports would only move
//! failures into the linker:
//!
//! * `PT_LOAD` page-offset congruence and `p_filesz <= p_memsz` are the ABI's
//!   rules, and `elf::fill_segment` is correct *because of* the first one: it
//!   copies file bytes at `p_offset + done` into a destination offset by
//!   `p_vaddr` within its page. If the two disagree the copy is silently
//!   misaligned, so such an image would load garbage instead of failing.
//! * The image must lie inside the frame allocator's reserved window. That is
//!   enforced today, but only *after* the loader materialises one `Vec` entry
//!   per page — so a `p_memsz` of a few gigabytes exhausts the 1 MiB kernel heap
//!   on its way to being refused. The bound is applied **before** planning, and
//!   the page cap is derived from the window rather than invented: a page
//!   outside the window is refused anyway, so no image can legitimately need
//!   more pages than the window holds.
//! * `e_entry` must be covered by an executable `PT_LOAD`. `entry` is where the
//!   process starts; if nothing executable covers it, `spawn` succeeds and the
//!   process dies on its first instruction, which reports as a runtime fault
//!   rather than as the refused image it is.

/// Page size the loader maps at, and the modulus for every alignment rule here.
pub const PAGE_SIZE: u64 = 4096;

/// The only program-header type the loader maps. Every other type is ignored,
/// which is correct: `PT_NOTE` / `PT_GNU_STACK` / `PT_GNU_RELRO` describe
/// properties this loader does not act on.
pub const PT_LOAD: u32 = 1;

/// `PT_LOAD` program-header flag bits.
pub const PF_X: u32 = 1;
pub const PF_W: u32 = 2;
pub const PF_R: u32 = 4;

/// Largest number of `PT_LOAD` segments the loader will plan.
///
/// Real statically linked images here have 2–4. The bound is not for the common
/// case: `e_phnum` is 16 bits, so an image may claim 65 535 loadable segments,
/// and the page-union pass is `O(pages × segments)` because it looks each page
/// up by linear search. Bounding the segment count bounds that product without
/// rejecting any layout the toolchain actually produces.
/// Largest number of `PT_LOAD` segments the loader will plan.
///
/// Real statically linked images here have 2-4. The bound is not for the common
/// case: `e_phnum` is 16 bits, so an image may claim 65 535 loadable segments,
/// and the page-union pass is `O(pages x segments)` because it looks each page
/// up by linear search. Bounding the segment count bounds that product without
/// rejecting any layout the toolchain actually produces.
pub const MAX_PT_LOAD: usize = 16;

/// Why an image was refused, as a variant rather than a bare string so a test
/// can assert *which* rule fired. [`ImageError::as_str`] renders the wording
/// the loader has always reported, so fixing the arithmetic does not change any
/// observable error text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageError {
    /// The program-header table does not lie wholly inside the file.
    PhdrsOutOfFile,
    /// `e_phentsize` / `e_shentsize` is smaller than the format's own record.
    BadHeaderSize,
    /// The section-header table does not lie wholly inside the file.
    ShdrsOutOfFile,
    /// `p_vaddr + p_memsz` would wrap the address space.
    RangeOverflow,
    /// `p_offset + p_filesz` would wrap, or runs past the end of the file.
    FileSpanOutOfRange,
    /// More `PT_LOAD` segments than [`MAX_PT_LOAD`].
    TooManySegments,
    /// `p_filesz > p_memsz`: file bytes with nowhere to live.
    FileSizeBeyondMemory,
    /// `p_offset` and `p_vaddr` disagree modulo the page size.
    MisalignedSegment,
    /// A segment falls outside the reserved user window.
    OutsideWindow,
    /// The image needs more pages than the reserved window holds.
    ImageTooLarge,
    /// No `PT_LOAD` segment with `PF_X` covers the entry point.
    EntryNotExecutable,
}

impl ImageError {
    pub const fn as_str(self) -> &'static str {
        match self {
            ImageError::PhdrsOutOfFile => "phdrs out of file",
            ImageError::BadHeaderSize => "bad phdrs",
            ImageError::ShdrsOutOfFile => "shdrs out of file",
            ImageError::RangeOverflow => "elf: segment range overflow",
            ImageError::FileSpanOutOfRange => "segment out of file",
            ImageError::TooManySegments => "elf: too many PT_LOAD segments",
            ImageError::FileSizeBeyondMemory => "elf: p_filesz exceeds p_memsz",
            ImageError::MisalignedSegment => "elf: segment offset not congruent with vaddr",
            ImageError::OutsideWindow => "elf: image outside the reserved user window",
            ImageError::ImageTooLarge => "elf: image exceeds the reserved user window",
            ImageError::EntryNotExecutable => "elf: entry point is not in an executable segment",
        }
    }
}

/// The loader's view of one program header.
///
/// A plain data type so the rules can be tested with hand-built values: the
/// host suite does not need a linker to produce a malformed image, only the
/// fields the rules actually read.
#[derive(Clone, Copy, Debug, Default)]
pub struct Seg {
    pub p_type: u32,
    pub p_flags: u32,
    pub p_offset: u64,
    pub p_vaddr: u64,
    pub p_filesz: u64,
    pub p_memsz: u64,
}

impl Seg {
    /// True for a segment the loader will actually map.
    ///
    /// `p_memsz == 0` is skipped rather than refused: a zero-length `PT_LOAD` is
    /// meaningless but harmless, and the loader has always ignored it.
    pub const fn is_load(self) -> bool {
        self.p_type == PT_LOAD && self.p_memsz != 0
    }

    /// The first and last byte of this segment's memory image, or `None` when
    /// the range would wrap.
    ///
    /// This is the fix for the worst of the wrapping bugs: the old planner
    /// computed `(p_vaddr + p_memsz).div_ceil(4096) * 4096`, so a `p_memsz`
    /// large enough to overflow made `end` *smaller* than `start`, the
    /// `while vaddr < end` loop ran zero times, and the segment vanished — an
    /// image with a missing segment that passed every later check.
    pub const fn mem_span(self) -> Option<(u64, u64)> {
        let start = self.p_vaddr & !(PAGE_SIZE - 1);
        if self.p_memsz == 0 {
            return Some((start, 0));
        }
        // Bytes from the start of the first page to the last byte of the
        // segment: the offset within the page plus the segment itself.
        let in_page = self.p_vaddr - start;
        let span = match in_page.checked_add(self.p_memsz) {
            Some(s) => s,
            None => return None,
        };
        let pages = span.div_ceil(PAGE_SIZE);
        // The final page has to be a real address, so an image whose top would
        // touch the end of the address space is refused rather than wrapped.
        // Nested match rather than `and_then`: `Option::and_then` is not
        // const-stable, and this has to be usable in a `const` context.
        match pages.checked_mul(PAGE_SIZE) {
            Some(bytes) => match start.checked_add(bytes) {
                Some(_) => Some((start, pages)),
                None => None,
            },
            None => None,
        }
    }
}

/// Does a table of `num` records of `entsize` bytes at `off` lie wholly inside
/// a file of `file_len` bytes?
///
/// The old check was `off + num * entsize > file_len`, where both operands come
/// straight out of the header. With `phoff` near `u64::MAX` the sum wraps to a
/// small number, the comparison passes, and the loader then reads each record at
/// an offset hundreds of terabytes past the end of the blob. `entsize` is also
/// checked against the format's minimum here, because the stride and the record
/// size are the same number and a short stride reads a different record than the
/// one the fields were taken from.
pub fn table_fits(
    file_len: u64,
    off: u64,
    entsize: u64,
    num: u64,
    min_entsize: u64,
) -> Result<(), ImageError> {
    if entsize < min_entsize {
        return Err(ImageError::BadHeaderSize);
    }
    let bytes = match num.checked_mul(entsize).and_then(|b| off.checked_add(b)) {
        Some(b) => b,
        None => return Err(ImageError::PhdrsOutOfFile),
    };
    if bytes > file_len {
        return Err(ImageError::PhdrsOutOfFile);
    }
    Ok(())
}

/// Can a `size`-byte record be read at `off` inside a `file_len`-byte file?
///
/// Returns the offset as a `usize` for the caller to index with. This is the
/// checked replacement for `read_at`'s `off + size > data.len()`, which wraps
/// exactly like [`table_fits`]'s old form and so could be talked into reading
/// out of bounds even once the table itself was in range.
pub fn read_fits(off: u64, size: u64, file_len: usize) -> Option<usize> {
    let end = off.checked_add(size)?;
    let file_len = file_len as u64;
    if end > file_len {
        return None;
    }
    usize::try_from(off).ok()
}

/// Does `[p_offset, p_offset + p_filesz)` lie wholly inside the file?
///
/// `elf::fill_segment` copies from `p_offset + done`, bounded by `p_filesz`, so
/// this one check is what makes every byte it reads come from the image.
pub fn file_span_fits(off: u64, filesz: u64, file_len: u64) -> Result<(), ImageError> {
    match off.checked_add(filesz) {
        Some(end) if end <= file_len => Ok(()),
        _ => Err(ImageError::FileSpanOutOfRange),
    }
}

/// Does `[start, start + pages * PAGE_SIZE)` lie wholly inside
/// `[base, limit)`?
pub fn span_in_window(start: u64, pages: u64, base: u64, limit: u64) -> Result<(), ImageError> {
    let end = match pages
        .checked_mul(PAGE_SIZE)
        .and_then(|b| start.checked_add(b))
    {
        Some(e) => e,
        None => return Err(ImageError::OutsideWindow),
    };
    if start < base || end > limit {
        return Err(ImageError::OutsideWindow);
    }
    Ok(())
}

/// What the bounded pre-pass established about an image.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Plan {
    /// The sum of every planned segment's page count. This is an upper bound on
    /// the pages actually needed: a page two segments share is counted twice,
    /// which is the conservative direction for a bound.
    pub pages: u64,
    /// `PT_LOAD` segments planned.
    pub segments: usize,
}

/// Check every `PT_LOAD` segment and count the pages the image needs — without
/// allocating anything.
///
/// This is the reordering that fixes L4/L5: the old planner built its
/// page-by-page `Vec` first and only then asked whether the image fit the
/// reserved window, so an image claiming a gigabyte of `p_memsz` allocated
/// megabytes of `Vec` from the 1 MiB kernel heap on the way to being refused.
/// Here every range is checked against the window and the page count is summed
/// before a single entry exists, so the work a rejected image can cause is
/// bounded by the number of program headers, not by a header field.
///
/// `scratch` needs one slot per loadable segment; [`MAX_PT_LOAD`] is enough, and
/// the segment cap is what makes that true. `max_pages` is the budget the caller
/// derived from its own reservation, so this function knows how much room the
/// loader has without knowing anything about the machine.
pub fn plan(
    segs: &[Seg],
    file_len: u64,
    base: u64,
    limit: u64,
    max_pages: u64,
    scratch: &mut [(u64, u64)],
) -> Result<Plan, ImageError> {
    let mut n = 0usize;
    let mut pages_total = 0u64;
    for seg in segs {
        if !seg.is_load() {
            continue;
        }
        // One slot per loadable segment, and the cap is what makes `scratch`
        // big enough: refuse rather than plan past it.
        if n >= MAX_PT_LOAD || n >= scratch.len() {
            return Err(ImageError::TooManySegments);
        }
        // A segment with no file bytes reads nothing, so its `p_offset` is
        // irrelevant — `.bss`-style segments legitimately carry an offset that
        // points nowhere meaningful. Anything with bytes must be inside the file.
        if seg.p_filesz != 0 {
            file_span_fits(seg.p_offset, seg.p_filesz, file_len)?;
        }
        // `p_filesz > p_memsz` has file bytes with nowhere to be. The old loader
        // quietly ignored the excess; `fill_segment` can only ever write `memsz`
        // bytes, so such an image is not truncated, it is incoherent.
        if seg.p_filesz > seg.p_memsz {
            return Err(ImageError::FileSizeBeyondMemory);
        }
        // The ABI requires `p_offset ≡ p_vaddr (mod page size)`, and this loader
        // depends on it: `fill_segment` reads file bytes at `p_offset + done` and
        // writes them `p_vaddr - first_page` into the destination page. Break the
        // congruence and the copy is silently shifted — the image loads, and runs
        // bytes that are not the ones the file holds.
        if seg.p_offset % PAGE_SIZE != seg.p_vaddr % PAGE_SIZE {
            return Err(ImageError::MisalignedSegment);
        }
        let (start, pages) = match seg.mem_span() {
            Some(sp) => sp,
            None => return Err(ImageError::RangeOverflow),
        };
        span_in_window(start, pages, base, limit)?;
        if !matches!(pages_total.checked_add(pages), Some(t) if t <= max_pages) {
            return Err(ImageError::ImageTooLarge);
        }
        pages_total += pages;
        scratch[n] = (start, pages);
        n += 1;
    }
    Ok(Plan {
        pages: pages_total,
        segments: n,
    })
}

/// `true` when `addr` lies inside `[start, start + pages * PAGE_SIZE)`.
///
/// The checked form of `addr >= start && addr < start + pages * 4096`, which is
/// what `vaddr_to_phys` and the relocation path need to ask of a region.
pub fn span_contains(start: u64, pages: u64, addr: u64) -> bool {
    match pages
        .checked_mul(PAGE_SIZE)
        .and_then(|b| start.checked_add(b))
    {
        Some(end) => addr >= start && addr < end,
        None => false,
    }
}

/// Is `entry` covered by a `PT_LOAD` segment the loader will map executable?
///
/// "Executable" means the segment asks for `PF_X`, which is what makes the page
/// executable after `plan_regions` resolves each page's flag union — so this
/// tests the same property the mapping will have, not a guess at it. A segment
/// with `p_memsz == 0` covers nothing and is ignored, matching [`Seg::is_load`].
pub fn entry_executable(entry: u64, segs: &[Seg]) -> bool {
    segs.iter().any(|s| {
        if !s.is_load() || s.p_flags & PF_X == 0 {
            return false;
        }
        match s.mem_span() {
            Some((start, pages)) => match pages.checked_mul(PAGE_SIZE) {
                Some(bytes) => match start.checked_add(bytes) {
                    Some(end) => entry >= start && entry < end,
                    None => false,
                },
                None => false,
            },
            None => false,
        }
    })
}
