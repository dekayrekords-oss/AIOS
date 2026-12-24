/// The desktop's surfaces come from the page allocator, not the kernel heap.
///
/// Physical RAM is identity-mapped, so a frame's physical address is the
/// pointer the compositor writes through. That is what lets the 8 MiB kernel
/// heap stop paying for a 1280x800 back buffer (4 MiB) plus every client
/// surface — the reason the heap had to be doubled for the desktop.
pub struct PmmPixels;

/// The page-allocator allocator as a `'static` value, which is what the
/// compositor holds.
pub static PMM_PIXELS: PmmPixels = PmmPixels;

impl PixelAllocator for PmmPixels {
    fn alloc(&self, words: usize) -> Option<PixelBuf> {
        let bytes = (words as u64).checked_mul(4)?;
        let pages = bytes.div_ceil(4096);
        let frame = crate::mm::pmm::alloc_frame_range(pages)?;
        // Identity-mapped: the physical address is the kernel pointer. The
        // contents are undefined, which is the contract — the caller fills it.
        Some(PixelBuf::from_raw(frame.start as *mut u32, words))
    }

    unsafe fn free(&self, buf: PixelBuf) {
        let bytes = (buf.words() as u64).saturating_mul(4);
        let pages = bytes.div_ceil(4096);
        // `free` reports a refusal rather than absorbing it; a surface that
        // cannot be returned is a frame leak, and this is the only place that
        // would learn of it.
        let freed = crate::mm::pmm::with(|fa| fa.free(buf.addr(), pages));
        if !freed {
            crate::kprintln!(
                "[DESKTOP] compositor: {} pages at {:#x} were not returned to the frame allocator",
                pages,
                buf.addr()
            );
        }
    }
}
