//! Page-granular ELF load planning, shared with host tests.
use alloc::vec::Vec;
use super::{mm, ImageError, Seg, UserPageFlags};
use super::validate::{PF_W, PF_X};

/// One planned, contiguous run of image pages sharing one permission set.
pub(super) struct RegionPlan {
    pub(super) start: u64,
    pub(super) pages: u64,
    pub(super) flags: UserPageFlags,
    /// An executable and a writable segment both cover at least one page of
    /// this run: no W^X-correct answer exists at 4 KiB granularity.
    pub(super) mixed: bool,
}

/// Turn the validated `PT_LOAD` segments into page-granular, W^X-classified runs.
///
/// Permissions come from each segment's own `p_flags` rather than from the
/// address it happens to be linked at — the previous rule (`vaddr <
/// 0x500000` means text) mapped `.rodata` executable and `.data`/`.bss`
/// read-only, which is both wrong and fragile: it held only because no
/// current user program writes to `.data`.
///
/// The user linker script (`user/shared/user.ld`) does not page-align
/// segments, so a single 4 KiB page routinely holds both `.text` and `.data`.
/// Such a page is resolved executable-wins — the alternative is a
/// non-executable text page, which faults on the first instruction — and
/// counted as `mixed` so the compromise is reported rather than hidden.
///
/// `segs` has already been through `validate::plan`, so every span is
/// representable and inside the reserved window. That is what makes the loop
/// below bounded by the window rather than by `p_memsz`, which is the whole
/// point of validating before planning.
pub(super) fn plan_regions(segs: &[Seg]) -> Result<Vec<RegionPlan>, &'static str> {
    plan_regions_with(segs,
        |pages| pages.try_reserve(1).map_err(|_| "cannot reserve image page plan"),
        |runs| runs.try_reserve(1).map_err(|_| "cannot reserve image region plan"),
    )
}

fn plan_regions_with(
    segs: &[Seg],
    mut reserve_page: impl FnMut(&mut Vec<(u64, u32)>) -> Result<(), &'static str>,
    mut reserve_region: impl FnMut(&mut Vec<RegionPlan>) -> Result<(), &'static str>,
) -> Result<Vec<RegionPlan>, &'static str> {
    // Per-page union of the flags of every segment covering that page.
    let mut pages: Vec<(u64, u32)> = Vec::new();
    for seg in segs {
        let (start, span_pages) = match seg.mem_span() {
            Some(sp) => sp,
            None => return Err(ImageError::RangeOverflow.as_str()),
        };
        let end = match span_pages
            .checked_mul(mm::PAGE_SIZE)
            .and_then(|b| start.checked_add(b))
        {
            Some(e) => e,
            None => return Err(ImageError::RangeOverflow.as_str()),
        };
        let mut vaddr = start;
        while vaddr < end {
            match pages.iter_mut().find(|(p, _)| *p == vaddr) {
                Some((_, flags)) => *flags |= seg.p_flags,
                None => {
                    reserve_page(&mut pages)?;
                    pages.push((vaddr, seg.p_flags));
                }
            }
            vaddr += mm::PAGE_SIZE;
        }
    }
    pages.sort_unstable_by_key(|&(p, _)| p);

    // Defence in depth for the rule `validate::plan` already applied: if the
    // page count exceeds the window, the reservation check above was dropped or
    // rebuilt, and continuing would allocate from a pool that cannot satisfy it.
    if pages.len() as u64 > mm::USER_IMAGE_WINDOW_PAGES {
        return Err(ImageError::ImageTooLarge.as_str());
    }

    let mut out: Vec<RegionPlan> = Vec::new();
    for (vaddr, flags) in pages {
        let exec = flags & PF_X != 0;
        let write = flags & PF_W != 0;
        let mixed = exec && write;
        // Executable wins over writable: a text page made non-executable
        // faults on the first instruction, whereas a data page that shares a
        // page with text becoming read-only merely constrains the program.
        let page_flags = if exec {
            UserPageFlags::RX
        } else if write {
            UserPageFlags::RW
        } else {
            UserPageFlags::RO
        };
        match out.last_mut() {
            Some(last)
                if last.flags == page_flags
                    && last.mixed == mixed
                    && last.start + last.pages * 4096 == vaddr =>
            {
                last.pages += 1;
            }
            _ => {
                reserve_region(&mut out)?;
                out.push(RegionPlan {
                    start: vaddr,
                    pages: 1,
                    flags: page_flags,
                    mixed,
                });
            }
        }
    }

    Ok(out)
}


#[cfg(test)]
mod tests {
    use super::*;

    fn segment(start: u64, pages: u64, flags: u32) -> Seg {
        Seg { p_type: 1, p_flags: flags, p_offset: 0, p_vaddr: start,
              p_filesz: 0, p_memsz: pages * mm::PAGE_SIZE }
    }

    #[test]
    fn page_and_region_reservation_failures_refuse_the_real_plan() {
        let segs = [segment(0x1000, 2, PF_X), segment(0x3000, 1, PF_W)];
        let page_error = plan_regions_with(&segs,
            |_| Err("page allocation refused"),
            |v| v.try_reserve(1).map_err(|_| "region allocation refused"));
        assert!(matches!(page_error, Err("page allocation refused")));
        let mut attempts = 0;
        let region_error = plan_regions_with(&segs,
            |v| v.try_reserve(1).map_err(|_| "page allocation refused"),
            |v| { attempts += 1; if attempts == 2 { Err("region allocation refused") }
                  else { v.try_reserve(1).map_err(|_| "region allocation refused") } });
        assert!(matches!(region_error, Err("region allocation refused")));
        assert_eq!(attempts, 2);
    }

    #[test]
    fn real_plan_preserves_overlapping_permissions_and_coalescing() {
        let segs = [segment(0x1000, 2, PF_X), segment(0x2000, 2, PF_W)];
        let plan = plan_regions(&segs).expect("plan fits");
        assert_eq!(plan.len(), 3);
        assert_eq!((plan[0].start, plan[0].pages, plan[0].flags, plan[0].mixed),
                   (0x1000, 1, UserPageFlags::RX, false));
        assert_eq!((plan[1].start, plan[1].pages, plan[1].flags, plan[1].mixed),
                   (0x2000, 1, UserPageFlags::RX, true));
        assert_eq!((plan[2].start, plan[2].pages, plan[2].flags, plan[2].mixed),
                   (0x3000, 1, UserPageFlags::RW, false));

        let coalesced = plan_regions(&[segment(0x4000, 2, PF_X),
                                       segment(0x6000, 2, 0)]).expect("plan fits");
        assert_eq!(coalesced.len(), 2);
        assert_eq!((coalesced[0].start, coalesced[0].pages, coalesced[0].flags, coalesced[0].mixed),
                   (0x4000, 2, UserPageFlags::RX, false));
        assert_eq!((coalesced[1].start, coalesced[1].pages, coalesced[1].flags, coalesced[1].mixed),
                   (0x6000, 2, UserPageFlags::RO, false));
    }
}
