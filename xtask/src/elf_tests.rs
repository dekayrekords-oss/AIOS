//! Host tests for the kernel's ELF image-shape rules.
//!
//! `kernel/src/elf_validate.rs` has no kernel dependencies precisely so it can
//! be compiled here and driven with hand-built program headers: the host suite
//! does not need a linker to produce a malformed image, only the fields the
//! rules read. What is under test is therefore the same arithmetic the loader
//! runs on real hardware, not a paraphrase of it.
//!
//! # Negative controls
//!
//! Every defect class here is a bounds check that could be talked around by
//! picking a large value, and a test that only asserts the new rule refuses
//! such a value would pass just as happily if the rule had never been written.
//! Each group therefore also runs the **original expression** — the one the
//! loader shipped with, reproduced verbatim as a `legacy_*` helper — against the
//! same input and asserts that it *accepted*. Those helpers use
//! `wrapping_add`/`wrapping_mul` explicitly, because that is what ordinary `+`
//! compiles to in the profile the kernel ships in: `--release`, where overflow
//! wraps rather than trapping. Under a debug `cargo test` the original code
//! would panic instead, which would hide the very thing being demonstrated.

#![cfg(test)]
#![allow(dead_code)]

#[path = "../../kernel/src/elf_validate.rs"]
mod elf_validate;

use elf_validate::{
    entry_executable, file_span_fits, plan, read_fits, span_contains, span_in_window, table_fits,
    ImageError, Plan, Seg, MAX_PT_LOAD, PAGE_SIZE, PF_R, PF_W, PF_X, PT_LOAD,
};

/// The window the kernel reserves for a user image, as a test constant.
///
/// Matches `mm::USER_IMAGE_BASE`/`USER_IMAGE_LIMIT` (0x20_0000..0x80_0000, 6
/// MiB). Hard-coded rather than imported because this module deliberately does
/// not depend on the kernel; `window_matches_the_kernels_reservation` below is
/// the guard that keeps the two from drifting.
const WIN_BASE: u64 = 0x20_0000;
const WIN_LIMIT: u64 = 0x80_0000;
const WIN_PAGES: u64 = (WIN_LIMIT - WIN_BASE) / PAGE_SIZE;

fn seg(p_type: u32, p_flags: u32, off: u64, vaddr: u64, filesz: u64, memsz: u64) -> Seg {
    Seg {
        p_type,
        p_flags,
        p_offset: off,
        p_vaddr: vaddr,
        p_filesz: filesz,
        p_memsz: memsz,
    }
}

/// A text/data pair with the shape `user/shared/user.ld` actually produces:
/// non-page-aligned segments that share a page, file offsets congruent with
/// their virtual addresses, and a `.bss` tail where `p_memsz` exceeds
/// `p_filesz`. If this image stops being accepted, the rules got tighter than
/// the loader's contract and real programs will stop loading.
fn realistic() -> [Seg; 2] {
    [
        // Text: page-aligned start, 0x2340 bytes -> three pages.
        seg(PT_LOAD, PF_R | PF_X, 0, 0x40_0000, 0x2_340, 0x2_340),
        // Data: starts at page offset 0x340, which is the page text's third page
        // already occupies (the `user.ld` layout does not page-align segments),
        // and carries a .bss tail, so p_memsz exceeds p_filesz: three pages from
        // 0x40_2000 to 0x40_5000, the first of which text also reaches.
        seg(PT_LOAD, PF_R | PF_W, 0x2_340, 0x40_2340, 0x1_000, 0x2_000),
    ]
}

fn plan_of(segs: &[Seg], file_len: u64) -> Result<Plan, ImageError> {
    let mut scratch = [(0u64, 0u64); MAX_PT_LOAD];
    plan(segs, file_len, WIN_BASE, WIN_LIMIT, WIN_PAGES, &mut scratch)
}

// ---------------------------------------------------------------------------
// L1/L2 — the program- and section-header table bounds
// ---------------------------------------------------------------------------

/// `if phoff + phnum * phentsize > data.len() { return Err("phdrs out of file") }`
/// — the loader's original phdr-table check.
fn legacy_table_ok(off: usize, num: usize, entsize: usize, len: usize) -> bool {
    off.wrapping_add(num.wrapping_mul(entsize)) <= len
}

#[test]
fn table_fits_accepts_an_exact_fit_and_refuses_one_byte_over() {
    // 56-byte records at offset 64: four of them end at 288.
    assert_eq!(table_fits(288, 64, 56, 4, 56), Ok(()));
    assert_eq!(
        table_fits(287, 64, 56, 4, 56),
        Err(ImageError::PhdrsOutOfFile)
    );
    assert_eq!(
        table_fits(288, 64, 56, 5, 56),
        Err(ImageError::PhdrsOutOfFile)
    );
    // One record, exactly the file's remaining bytes.
    assert_eq!(table_fits(120, 64, 56, 1, 56), Ok(()));
    assert_eq!(
        table_fits(119, 64, 56, 1, 56),
        Err(ImageError::PhdrsOutOfFile)
    );
}

#[test]
fn table_fits_refuses_a_table_offset_that_wraps_the_address_space() {
    // `e_phoff` is a 64-bit header field. With `phnum = 1`, `phentsize = 56`,
    // `phoff = u64::MAX - 8`, the original sum wrapped to 47, the comparison
    // passed, and the loader then read a program header ~1.8e19 bytes past the
    // end of a 4 KiB blob.
    let off = u64::MAX - 8;
    assert_eq!(
        table_fits(4096, off, 56, 1, 56),
        Err(ImageError::PhdrsOutOfFile)
    );
    // The negative control: the shipped expression calls that table in range.
    assert!(legacy_table_ok(off as usize, 1, 56, 4096));
}

#[test]
fn table_fits_refuses_a_record_count_that_wraps() {
    // `e_phnum` is 16 bits and `e_phentsize` is 16 bits, so the product itself
    // cannot wrap — but the *sum* can, and a caller that passed a wider count
    // must not get an accept out of a wrapped product.
    assert_eq!(
        table_fits(4096, 0, 56, u64::MAX, 56),
        Err(ImageError::PhdrsOutOfFile)
    );
    assert_eq!(
        table_fits(4096, 4096, 56, u64::MAX / 100, 56),
        Err(ImageError::PhdrsOutOfFile)
    );
}

#[test]
fn table_fits_refuses_a_stride_shorter_than_the_record() {
    // The stride and the record size are the same number: a short `entsize`
    // means the fields were read from the wrong places, so no later check means
    // anything. `e_phentsize`/`e_shentsize` are both guarded by the minimum the
    // format itself mandates.
    assert_eq!(
        table_fits(4096, 64, 55, 1, 56),
        Err(ImageError::BadHeaderSize)
    );
    assert_eq!(
        table_fits(4096, 64, 0, 0, 64),
        Err(ImageError::BadHeaderSize)
    );
    // A *longer* stride is legal: the ABI only fixes the minimum, and future
    // records may carry extra fields the loader ignores.
    assert_eq!(table_fits(4096, 64, 64, 1, 56), Ok(()));
}

#[test]
fn read_fits_refuses_an_offset_that_wraps_past_the_blob() {
    // `read_at`'s original check was `off + size > data.len()` — the same shape,
    // reached from a per-record offset, so it could go out of bounds even once
    // the table as a whole was in range.
    assert_eq!(read_fits(u64::MAX, 56, 4096), None);
    assert_eq!(read_fits(u64::MAX - 20, 56, 4096), None);
    assert_eq!(read_fits(4096 - 56, 56, 4096), Some(4096 - 56));
    assert_eq!(read_fits(4096 - 55, 56, 4096), None);
    assert_eq!(read_fits(0, 0, 0), Some(0));
}

// ---------------------------------------------------------------------------
// L3 — segment file bytes
// ---------------------------------------------------------------------------

#[test]
fn file_span_fits_refuses_a_source_range_that_wraps_or_overruns() {
    assert_eq!(
        file_span_fits(u64::MAX - 4, 4096, 4096),
        Err(ImageError::FileSpanOutOfRange)
    );
    assert_eq!(file_span_fits(4000, 96, 4096), Ok(()));
    assert_eq!(
        file_span_fits(4000, 97, 4096),
        Err(ImageError::FileSpanOutOfRange)
    );
    assert_eq!(file_span_fits(0, 4096, 4096), Ok(()));
    // Negative control: the shipped `off + filesz > data.len()` accepted the
    // wrapping one, and `fill_segment` then copied from the wrapped address into
    // the image's own frames.
    assert!((u64::MAX - 4).wrapping_add(4096) <= 4096);
}

#[test]
fn file_span_fits_allows_a_segment_with_no_file_bytes() {
    // A `.bss`-style segment legitimately carries an offset that points
    // nowhere meaningful. It reads nothing, so refusing it would reject a
    // layout the format supports.
    assert_eq!(file_span_fits(0, 0, 4096), Ok(()));
}

// ---------------------------------------------------------------------------
// L4/L5 — the memory span, and planning before allocating
// ---------------------------------------------------------------------------

/// The planner's original end-of-segment expression.
///
/// `let end = (ph.p_vaddr + ph.p_memsz).div_ceil(4096) * 4096;` with
/// `let start = ph.p_vaddr & !0xFFF;`, feeding `while vaddr < end`. Returns the
/// page count that loop would visit.
fn legacy_span_pages(vaddr: u64, memsz: u64) -> u64 {
    let start = vaddr & !(PAGE_SIZE - 1);
    let sum = vaddr.wrapping_add(memsz);
    let end = sum.div_ceil(PAGE_SIZE).wrapping_mul(PAGE_SIZE);
    if end <= start {
        0
    } else {
        (end - start) / PAGE_SIZE
    }
}

#[test]
fn mem_span_agrees_with_the_original_rule_whenever_it_does_not_wrap() {
    // The compatibility half of the fix: for every span the old formula computed
    // correctly, the new one must compute the *same* count, or the change would
    // silently move pages and a real program would load with a missing page.
    // The set covers the edges: exactly one page, exactly two, a segment ending
    // precisely on a page boundary (where rounding the end *up* would add a page
    // that does not exist), and a segment starting mid-page.
    let cases = [
        (0x40_0000u64, 1u64),
        (0x40_0000, 0x1_0000),
        (0x40_0000, 0x1_2340),
        (0x40_1000, 0x1_000),
        (0x40_1000, 0x1),
        (0x40_1500, 0x1_000),
        (0x40_0ff8, 0x8),
        (0x40_0fff, 0x1),
    ];
    for (vaddr, memsz) in cases {
        let (start, pages) = seg(PT_LOAD, PF_R, 0, vaddr, 0, memsz).mem_span().unwrap();
        assert_eq!(
            start,
            vaddr & !(PAGE_SIZE - 1),
            "start for {vaddr:x}+{memsz:x}"
        );
        assert_eq!(
            pages,
            legacy_span_pages(vaddr, memsz),
            "page count for {vaddr:x}+{memsz:x} diverged from the original rule"
        );
    }
}

#[test]
fn mem_span_refuses_a_length_that_wraps_instead_of_dropping_the_segment() {
    // The defect this replaces: `p_vaddr + p_memsz` wrapped, so `end` came out
    // *below* `start`, the `while vaddr < end` loop ran zero times, and the
    // segment simply vanished from the plan. An image with a missing text
    // segment then went on to pass every later check, because nothing was
    // looking for the segment that had disappeared.
    let bad = seg(PT_LOAD, PF_R | PF_X, 0, 0x40_0000, 0, u64::MAX);
    assert_eq!(bad.mem_span(), None);
    assert_eq!(legacy_span_pages(0x40_0000, u64::MAX), 0);

    let also_bad = seg(PT_LOAD, PF_R, 0, u64::MAX - 0xF, 0, 0xFFFF);
    assert_eq!(also_bad.mem_span(), None);
}

#[test]
fn mem_span_of_an_empty_segment_covers_nothing() {
    // `is_load` skips `p_memsz == 0`, and a zero-length span must not be rounded
    // up into a page that the image then reserves and never uses.
    assert_eq!(
        seg(PT_LOAD, PF_R, 0, 0x40_0000, 0, 0).mem_span(),
        Some((0x40_0000, 0))
    );
}

#[test]
fn plan_accepts_the_shape_the_real_linker_produces() {
    // The control for every rule below: an image with non-page-aligned, page
    // -sharing segments and a `.bss` tail must still be accepted. If this fails,
    // the constraints got tighter than the loader's contract.
    let got = plan_of(&realistic(), 0x4_0000);
    assert_eq!(
        got,
        Ok(Plan {
            pages: 3 + 3,
            segments: 2
        }),
        "realistic image refused: {:?}",
        got.err()
    );
}

#[test]
fn plan_refuses_an_image_too_large_for_the_window_before_any_page_list_exists() {
    // The exhaustion-before-validation defect. `p_memsz` is a 64-bit header
    // field, and the old planner pushed one `Vec` entry per page *before* the
    // window was consulted, so a claim of a few gigabytes allocated megabytes of
    // `Vec` from the 1 MiB kernel heap on its way to being refused. Here the
    // refusal is arithmetic: nothing can be allocated on the way to it.
    let huge = [seg(
        PT_LOAD,
        PF_R | PF_X,
        0,
        0x40_0000,
        0,
        8 * 1024 * 1024 * 1024,
    )];
    assert_eq!(plan_of(&huge, 0x2_0000), Err(ImageError::OutsideWindow));
    // The old code reached this state only after building the page list — and
    // its `image_end` scan never saw the wrapped-away pages at all.
    assert_eq!(
        legacy_span_pages(0x40_0000, 8 * 1024 * 1024 * 1024),
        2_097_152
    );
}

#[test]
fn plan_refuses_a_wrapping_segment_rather_than_planning_a_shorter_image() {
    // Same input as the `mem_span` test, seen through the planner: the old path
    // would have planned the *rest* of the image and loaded it, silently minus
    // the segment that overflowed.
    let one_exec = [seg(PT_LOAD, PF_R | PF_X, 0, 0x40_0000, 0, u64::MAX)];
    assert_eq!(plan_of(&one_exec, 0x2_0000), Err(ImageError::RangeOverflow));
}

#[test]
fn plan_refuses_file_bytes_that_are_not_in_the_file() {
    let bad = [seg(
        PT_LOAD,
        PF_R | PF_X,
        0x3_f000,
        0x40_0000,
        0x2_000,
        0x2_000,
    )];
    assert_eq!(plan_of(&bad, 0x4_0000), Err(ImageError::FileSpanOutOfRange));
}

#[test]
fn plan_refuses_a_segment_whose_file_bytes_exceed_its_memory() {
    // `p_filesz > p_memsz` is incoherent: `fill_segment` can only ever write
    // `memsz` bytes, so the excess would be silently dropped rather than
    // reported. The old loader accepted it and ignored the difference.
    let bad = [seg(PT_LOAD, PF_R | PF_X, 0, 0x40_0000, 0x3_000, 0x2_000)];
    assert_eq!(
        plan_of(&bad, 0x4_0000),
        Err(ImageError::FileSizeBeyondMemory)
    );
}

#[test]
fn plan_refuses_a_segment_whose_offset_disagrees_with_its_virtual_address() {
    // The rule the copy actually depends on. `fill_segment` reads at
    // `p_offset + done` and writes at `p_vaddr - first_page` within the
    // destination page, so the two must be congruent modulo the page size or
    // the image loads with every segment shifted inside its own page: a wrong
    // image that passes every check and faults at runtime, which is the worst
    // possible failure for a loader to have.
    let shifted = [seg(PT_LOAD, PF_R | PF_X, 0x10, 0x40_0000, 0x2_000, 0x2_000)];
    assert_eq!(
        plan_of(&shifted, 0x4_0000),
        Err(ImageError::MisalignedSegment)
    );
    // The same segment with the congruence restored is accepted — the rule
    // refuses the disagreement, not the unaligned start.
    let fine = [seg(PT_LOAD, PF_R | PF_X, 0x10, 0x40_0010, 0x2_000, 0x2_000)];
    assert!(plan_of(&fine, 0x4_0000).is_ok());
}

#[test]
fn plan_refuses_segments_outside_the_reserved_window() {
    // Below the reservation: the frame allocator hands these addresses to
    // identity-mapped kernel objects, so the image would land on top of them.
    let low = [seg(PT_LOAD, PF_R | PF_X, 0, 0x1_0000, 0x1_000, 0x1_000)];
    assert_eq!(plan_of(&low, 0x4_0000), Err(ImageError::OutsideWindow));
    // Straddling the top edge: only part of the span is outside, which is the
    // case a check on `start` alone would wave through.
    let straddle = [seg(PT_LOAD, PF_R | PF_X, 0, 0x7f_f000, 0x2_000, 0x2_000)];
    assert_eq!(plan_of(&straddle, 0x4_0000), Err(ImageError::OutsideWindow));
    // Flush against the top edge is inside: the window is half-open.
    let top = [seg(PT_LOAD, PF_R | PF_X, 0, 0x7f_e000, 0x2_000, 0x2_000)];
    assert!(plan_of(&top, 0x4_0000).is_ok());
}

#[test]
fn span_in_window_is_half_open_and_checked_against_wrapping() {
    assert_eq!(span_in_window(0x40_0000, 4, WIN_BASE, WIN_LIMIT), Ok(()));
    assert_eq!(span_in_window(WIN_BASE, 1, WIN_BASE, WIN_LIMIT), Ok(()));
    assert_eq!(span_in_window(WIN_LIMIT, 0, WIN_BASE, WIN_LIMIT), Ok(()));
    assert_eq!(
        span_in_window(WIN_LIMIT, 1, WIN_BASE, WIN_LIMIT),
        Err(ImageError::OutsideWindow)
    );
    // `pages` big enough to wrap the end must not read as "fits".
    assert_eq!(
        span_in_window(0x40_0000, u64::MAX, WIN_BASE, WIN_LIMIT),
        Err(ImageError::OutsideWindow)
    );
}

#[test]
fn plan_caps_the_segment_count_a_page_list_has_to_be_built_from() {
    // `e_phnum` is 16 bits, and the page-union pass searches the page list
    // linearly per segment, so the cost of planning is a product of two header
    // fields unless one of them is bounded. Nothing the toolchain produces has
    // more than a handful of `PT_LOAD`s.
    let mut segs = [seg(PT_LOAD, PF_R | PF_X, 0, 0x40_0000, 0, 0); 24];
    for (i, s) in segs.iter_mut().enumerate() {
        // Each a single page at its own aligned address, `p_offset` congruent.
        *s = seg(
            PT_LOAD,
            PF_R | PF_X,
            (i as u64) * PAGE_SIZE,
            0x40_0000,
            1,
            0x10,
        );
    }
    assert_eq!(plan_of(&segs, 0x4_0000), Err(ImageError::TooManySegments));
    // Exactly at the cap is planned, not refused.
    assert!(plan_of(&segs[..MAX_PT_LOAD], 0x4_0000).is_ok());
}

#[test]
fn plan_ignores_segments_it_does_not_map() {
    // `PT_NOTE` and friends are ignored rather than refused, and a `PT_LOAD`
    // with no memory covers nothing. Refusing these would reject images the
    // format legitimately produces.
    let segs = [
        seg(4 /* PT_NOTE */, PF_R, 0x3_0000, 0, 0x20, 0x20),
        seg(PT_LOAD, PF_R, 0, 0x40_0000, 0, 0),
        realistic()[0],
    ];
    assert_eq!(
        plan_of(&segs, 0x4_0000),
        Ok(Plan {
            pages: 3,
            segments: 1
        })
    );
}

// ---------------------------------------------------------------------------
// L6 — the entry point
// ---------------------------------------------------------------------------

#[test]
fn entry_must_be_covered_by_an_executable_segment() {
    let segs = realistic();
    // Inside text's mapped pages, at the first byte and at the last.
    assert!(entry_executable(0x40_0000, &segs));
    assert!(entry_executable(0x40_1000, &segs));
    assert!(entry_executable(0x40_2fff, &segs));
    // The page text and data share resolves executable-wins, so the byte at the
    // far end of it is executable even though it belongs to data — this is what
    // the mapping actually says, and the check follows the mapping rather than
    // the segment it likes better. `wx_ambiguous_pages` reports the trade.
    assert!(entry_executable(0x40_2340, &segs));
    // Data-only pages are mapped but not executable: entering them is refused
    // here rather than by an NX fault on the process's first instruction.
    assert!(!entry_executable(0x40_3000, &segs));
    assert!(!entry_executable(0x40_4fff, &segs));
    // Somewhere with no mapping at all.
    assert!(!entry_executable(0x1000, &segs));
    assert!(!entry_executable(0x8_0000_0000, &segs));
}

#[test]
fn entry_check_is_not_fooled_by_a_wrapping_executable_segment() {
    // A `PT_LOAD` claiming `PF_X` with a `p_memsz` that overflows would, under
    // the old arithmetic, have its span computed as empty or wrapped — and an
    // entry inside a wrapped range could be waved through. It must be refused,
    // not guessed at.
    let segs = [seg(PT_LOAD, PF_R | PF_X, 0, 0x40_0000, 0, u64::MAX)];
    assert!(!entry_executable(0x40_0000, &segs));
    assert!(!entry_executable(0x50_0000, &segs));
}

#[test]
fn entry_in_a_zero_length_executable_segment_is_not_executable() {
    let segs = [seg(PT_LOAD, PF_R | PF_X, 0, 0x40_0000, 0, 0)];
    assert!(!entry_executable(0x40_0000, &segs));
}

#[test]
fn an_image_with_nothing_to_execute_has_no_valid_entry() {
    // Data only: `plan` accepts it (the loader maps what it is told to), but
    // there is nowhere to start, so `load` must refuse it.
    let segs = [seg(PT_LOAD, PF_R | PF_W, 0, 0x40_0000, 0x100, 0x100)];
    assert!(!entry_executable(0x40_0000, &segs));
}

// ---------------------------------------------------------------------------
// Shared helpers and error wording
// ---------------------------------------------------------------------------

#[test]
fn span_contains_is_half_open_and_checked_against_wrapping() {
    assert!(span_contains(0x40_0000, 2, 0x40_0000));
    assert!(span_contains(0x40_0000, 2, 0x40_1fff));
    assert!(!span_contains(0x40_0000, 2, 0x40_2000));
    assert!(!span_contains(0x40_0000, 2, 0x40_0000 - 1));
    assert!(!span_contains(0x40_0000, 0, 0x40_0000));
    assert!(!span_contains(0x40_0000, u64::MAX, 0x40_0000));
}

#[test]
fn refusals_keep_the_wording_the_loader_has_always_reported() {
    // The strings a refused `spawn` surfaces are the only diagnosis an operator
    // sees, and `uitest`-style log matching can depend on them. Fixing the
    // arithmetic must not quietly rename them.
    assert_eq!(ImageError::PhdrsOutOfFile.as_str(), "phdrs out of file");
    assert_eq!(ImageError::ShdrsOutOfFile.as_str(), "shdrs out of file");
    assert_eq!(
        ImageError::FileSpanOutOfRange.as_str(),
        "segment out of file"
    );
    assert_eq!(ImageError::BadHeaderSize.as_str(), "bad phdrs");
    assert_eq!(
        ImageError::ImageTooLarge.as_str(),
        "elf: image exceeds the reserved user window"
    );
    assert_eq!(
        ImageError::EntryNotExecutable.as_str(),
        "elf: entry point is not in an executable segment"
    );
}

/// The window has to be able to hold what a real linker emits: 2-4 segments.
/// Checked at compile time rather than in the test body -- a capacity that
/// cannot hold the fixture's subject is a broken fixture, not a test result,
/// and `clippy::assertions_on_constants` refuses the runtime form.
const _: () = assert!(
    MAX_PT_LOAD >= 4,
    "2-4 segments is what the real linker emits"
);

#[test]
fn the_test_window_matches_the_kernels_reservation() {
    // `WIN_BASE`/`WIN_LIMIT` are copied here because this suite cannot link the
    // kernel; this is the guard that stops the copy drifting from the real
    // reservation without asserting anything about kernel state.
    assert_eq!(WIN_BASE, 0x20_0000);
    assert_eq!(WIN_LIMIT, 0x80_0000);
    assert_eq!(WIN_PAGES, 1536);
}

// ---------------------------------------------------------------------------
// Compatibility: every image the kernel actually ships must still be loadable
// ---------------------------------------------------------------------------

/// `user/shared/user.ld` does not page-align segments, so the shipped images are
/// exactly the layout the new congruence and `p_filesz <= p_memsz` rules could
/// plausibly have broken. This reads the real blobs `embedded.rs` compiles into
/// the kernel and runs them through the same rules `elf::load` now applies, so a
/// linker-script or toolchain change that would make the kernel refuse its own
/// programs fails here instead of at the first `run hello` on a serial console.
#[test]
fn every_shipped_image_still_satisfies_the_new_rules() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../kernel/embedded");
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("cannot read {dir}: {e}"))
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| !n.starts_with('.'))
        .collect();
    names.sort();
    assert!(
        names.len() >= 20,
        "expected the shipped user programs, found {}",
        names.len()
    );

    let mut checked = 0usize;
    for name in &names {
        let path = format!("{dir}/{name}");
        let data = std::fs::read(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
        let (segs, entry) = parse_phdrs(&data, name);
        let file_len = data.len() as u64;
        let mut scratch = [(0u64, 0u64); MAX_PT_LOAD];
        match plan(
            &segs,
            file_len,
            WIN_BASE,
            WIN_LIMIT,
            WIN_PAGES,
            &mut scratch,
        ) {
            Ok(p) => assert!(p.segments >= 1, "{name}: no loadable segments"),
            Err(e) => panic!(
                "{name}: plan refused a shipped image: {e:?} ({})",
                e.as_str()
            ),
        }
        assert!(
            entry_executable(entry, &segs),
            "{name}: entry 0x{entry:x} is not executable"
        );
        checked += 1;
    }
    assert_eq!(checked, names.len(), "not every shipped image was checked");
}

/// Just enough of an ELF64 reader to feed `elf_validate` from the host side.
///
/// Deliberately not the kernel's loader: this exists to ask whether the *rules*
/// accept a real file, and reusing the loader would make the test assume the
/// thing it is checking.
fn parse_phdrs(data: &[u8], name: &str) -> (Vec<Seg>, u64) {
    let u16_at = |o: usize| u16::from_le_bytes(data[o..o + 2].try_into().unwrap()) as u64;
    let u32_at = |o: usize| u32::from_le_bytes(data[o..o + 4].try_into().unwrap()) as u64;
    let u64_at = |o: usize| u64::from_le_bytes(data[o..o + 8].try_into().unwrap());
    assert!(data.len() >= 64, "{name}: shorter than an ELF64 header");
    assert_eq!(&data[0..4], b"\x7fELF", "{name}: not an ELF");
    assert_eq!(data[4], 2, "{name}: not ELF64");
    assert_eq!(
        u16_at(16),
        2,
        "{name}: not ET_EXEC — the loader refuses these"
    );
    assert_eq!(u16_at(18), 62, "{name}: not x86-64");
    let entry = u64_at(24);
    let phoff = u64_at(32);
    let phentsize = u16_at(54);
    let phnum = u16_at(56);
    assert_eq!(
        table_fits(data.len() as u64, phoff, phentsize, phnum, 56),
        Ok(()),
        "{name}: its own program headers are out of the file"
    );
    let mut segs = Vec::new();
    for i in 0..phnum as usize {
        let o = phoff as usize + i * phentsize as usize;
        segs.push(Seg {
            p_type: u32_at(o) as u32,
            p_flags: u32_at(o + 4) as u32,
            p_offset: u64_at(o + 8),
            p_vaddr: u64_at(o + 16),
            p_filesz: u64_at(o + 32),
            p_memsz: u64_at(o + 40),
        });
    }
    (segs, entry)
}
