//! Pure, host-testable shared-queue page-table build for GPU-9 step 4.
//!
//! The PTE array the CPU-RM writes at the head of the shared queue block, laid
//! out exactly as `GspMsgQueuesInit` expects. The `Coherent` allocation and the
//! `iommu::map` are deliberately *not* here: this module takes the resulting
//! physical page addresses as inputs and only builds and validates the array.
//!
//! No `crate::` dependencies and no allocator, so `xtask/src/gpu_tests.rs`
//! compiles this exact file. Every constant and offset cites the MIT
//! `open-gpu-kernel-modules` tree at pin
//! `a4b95f6a2db0bba10ccaccef79190a3c18dcf14a` (driver `620.73.04`); nothing is
//! derived from a firmware blob, which `LICENCE.nvidia` forbids
//! (`GPU_LICENCES.md` §7.1).

use super::framing::{QueueLayout, RM_PAGE_SHIFT, RM_PAGE_SIZE};

// ── Constants ───────────────────────────────────────────────────────────────

/// `sizeof(RmPhysAddr)` — a 64-bit physical address, so one PTE is 8 bytes.
/// `message_queue_cpu.c` sizes the table as
/// `RM_PAGE_ALIGN_UP(numPtes * sizeof(RmPhysAddr))`.
pub const PTE_BYTES: usize = 8;
/// `RM_PAGE_SHIFT` re-exported for callers that only need the shift.
pub const PAGE_SHIFT: u32 = RM_PAGE_SHIFT;

/// Why a page table could not be built or parsed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageTableError {
    /// A buffer was shorter than the array it has to hold.
    Truncated,
    /// The physical-page list did not have one entry per block page.
    PageCountMismatch,
    /// A physical address was not `RM_PAGE_SIZE` aligned.
    MisalignedPage,
    /// A physical address was zero, so it cannot be a real mapping.
    ZeroPage,
    /// An arithmetic overflowed `u64`.
    Overflow,
    /// The array does not fit in the page-table region the layout reserved.
    TooManyEntries,
    /// A PTE read back from a buffer was not one of the supplied pages.
    UnknownPage,
}

impl PageTableError {
    /// A short static reason, so a caller can print without allocating.
    pub const fn reason(self) -> &'static str {
        match self {
            PageTableError::Truncated => "buffer shorter than the page-table array",
            PageTableError::PageCountMismatch => "physical page list does not cover the block",
            PageTableError::MisalignedPage => "physical address is not RM_PAGE_SIZE aligned",
            PageTableError::ZeroPage => "physical address is zero",
            PageTableError::Overflow => "page-table arithmetic overflowed u64",
            PageTableError::TooManyEntries => "entries do not fit the reserved page-table region",
            PageTableError::UnknownPage => "PTE is not one of the supplied pages",
        }
    }
}

// ── Build ───────────────────────────────────────────────────────────────────

/// A built page table: the entry count and the block base the GSP reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageTable {
    /// `pageTableEntryCount`: one entry per `RM_PAGE_SIZE` page of the block.
    pub entry_count: u64,
    /// `sharedMemPA`: `pPageTbl[0]`, the block's GPU physical address
    /// (`message_queue_cpu.c`, `GspMsgQueuesInit`).
    pub shared_mem_pa: u64,
    /// Bytes the entries occupy, `entry_count * PTE_BYTES`.
    pub entries_bytes: u64,
    /// `pageTableSize`: the page-aligned region the entries live in.
    pub page_table_bytes: u64,
}

impl PageTable {
    /// Bytes of the block the entries describe: `entry_count * RM_PAGE_SIZE`.
    ///
    /// For the default silicon layout this is exactly the whole block
    /// (193 entries x 4 KiB = 790528 B = 4096 + 256 KiB + 512 KiB), because
    /// `_getMsgQueueParams` pads `numPtes` by the pages the PTEs themselves
    /// need.
    pub const fn described_bytes(&self) -> u64 {
        self.entry_count * RM_PAGE_SIZE
    }

    /// True when the entries exactly cover the shared block.
    pub const fn covers_block(&self, shared_bytes: u64) -> bool {
        self.described_bytes() == shared_bytes
    }
}

/// How many entries a block of `shared_bytes` needs.
///
/// `_getMsgQueueParams` (`message_queue_cpu.c`) computes `numPtes` from the
/// *queue* bytes and then adds the pages the PTE array itself occupies, which
/// makes the total exactly cover the whole block. This is that arithmetic:
/// `numPtes = (commandQueueSize + statusQueueSize) >> RM_PAGE_SHIFT`, then
/// `numPtes += NV_DIV_AND_CEIL(numPtes * sizeof(RmPhysAddr), RM_PAGE_SIZE)`.
pub fn entries_for_queues(command_queue_bytes: u64, status_queue_bytes: u64) -> Option<u64> {
    if command_queue_bytes == 0 || status_queue_bytes == 0 {
        return None;
    }
    if command_queue_bytes % RM_PAGE_SIZE != 0 || status_queue_bytes % RM_PAGE_SIZE != 0 {
        return None;
    }
    let queue_size = command_queue_bytes.checked_add(status_queue_bytes)?;
    if queue_size & (RM_PAGE_SIZE - 1) != 0 {
        return None;
    }
    let base = queue_size >> RM_PAGE_SHIFT;
    let pte_pages = (base * PTE_BYTES as u64).div_ceil(RM_PAGE_SIZE);
    base.checked_add(pte_pages)
}

/// Build the PTE array for a shared queue block.
///
/// `pages` is the caller's physical page list, one `RM_PAGE_SIZE`-aligned
/// address per page of the whole block, in block order. `layout` supplies
/// `pageTableEntryCount` and `pageTableSize`; both are checked against the page
/// list rather than trusted, so a caller cannot emit a table the GSP would
/// misread.
///
/// Writes `pageTableEntryCount` little-endian `u64` entries at the head of
/// `buf` and zero-fills the rest of the `pageTableSize` region, matching
/// `portMemSet((void *)pVaKernel, 0, sharedBufSize)` followed by
/// `memdescGetPhysAddrs(..., RM_PAGE_SIZE, pageTableEntryCount, pPageTbl)`.
pub fn build_page_table(
    buf: &mut [u8],
    layout: &QueueLayout,
    pages: &[u64],
) -> Result<PageTable, PageTableError> {
    let entry_count = layout.page_table_entries;
    if entry_count == 0 {
        return Err(PageTableError::PageCountMismatch);
    }
    if pages.len() as u64 != entry_count {
        return Err(PageTableError::PageCountMismatch);
    }
    let entries_bytes = entry_count
        .checked_mul(PTE_BYTES as u64)
        .ok_or(PageTableError::Overflow)?;
    if entries_bytes > layout.page_table_bytes {
        return Err(PageTableError::TooManyEntries);
    }
    let table_bytes = layout.page_table_bytes as usize;
    let region = buf
        .get_mut(..table_bytes)
        .ok_or(PageTableError::Truncated)?;

    // Zero the whole page-table region first: the driver zeroes the entire
    // shared block before writing the PTEs, so the padding after the last entry
    // must read as zero, not as whatever the buffer held.
    region.fill(0);

    for (index, page) in pages.iter().enumerate() {
        if *page == 0 {
            return Err(PageTableError::ZeroPage);
        }
        if *page % RM_PAGE_SIZE != 0 {
            return Err(PageTableError::MisalignedPage);
        }
        let offset = index * PTE_BYTES;
        let slot = region
            .get_mut(offset..offset + PTE_BYTES)
            .ok_or(PageTableError::Truncated)?;
        slot.copy_from_slice(&page.to_le_bytes());
    }

    Ok(PageTable {
        entry_count,
        shared_mem_pa: pages[0],
        entries_bytes,
        page_table_bytes: layout.page_table_bytes,
    })
}

/// Read one PTE back out of a built array, or `Truncated` if the buffer is
/// short.
pub fn read_pte(buf: &[u8], index: usize) -> Result<u64, PageTableError> {
    let offset = index
        .checked_mul(PTE_BYTES)
        .ok_or(PageTableError::Overflow)?;
    let end = offset
        .checked_add(PTE_BYTES)
        .ok_or(PageTableError::Overflow)?;
    let bytes = buf.get(offset..end).ok_or(PageTableError::Truncated)?;
    let mut word = [0u8; 8];
    word.copy_from_slice(bytes);
    Ok(u64::from_le_bytes(word))
}

/// Read every PTE back and check it against `pages`.
///
/// The padding after the last entry must read as zero, which is what the
/// driver leaves there; a non-zero padding word means the array was written
/// over something else.
pub fn verify_page_table(
    buf: &[u8],
    table: &PageTable,
    pages: &[u64],
) -> Result<(), PageTableError> {
    if pages.len() as u64 != table.entry_count {
        return Err(PageTableError::PageCountMismatch);
    }
    let region = buf
        .get(..table.page_table_bytes as usize)
        .ok_or(PageTableError::Truncated)?;
    for (index, page) in pages.iter().enumerate() {
        let pte = read_pte(region, index)?;
        if pte != *page {
            return Err(PageTableError::UnknownPage);
        }
    }
    // Everything past the entries must still be zero.
    let entries_end = table.entries_bytes as usize;
    if region
        .get(entries_end..)
        .ok_or(PageTableError::Truncated)?
        .iter()
        .any(|byte| *byte != 0)
    {
        return Err(PageTableError::UnknownPage);
    }
    Ok(())
}

/// The offset of the command queue inside the block, from the layout: the
/// page table occupies the first `pageTableSize` bytes, so
/// `pRmQueueInfo->pCommandQueue = pVaKernel + pageTableSize`
/// (`message_queue_cpu.c`, `GspMsgQueuesInit`).
pub const fn command_queue_offset(layout: &QueueLayout) -> u64 {
    layout.command_queue_offset
}

/// The offset of the status queue inside the block:
/// `pCommandQueue + commandQueueSize`.
pub const fn status_queue_offset(layout: &QueueLayout) -> u64 {
    layout.status_queue_offset
}

/// True when `pa` is a legal PTE value: non-zero and `RM_PAGE_SIZE` aligned.
pub const fn pte_is_legal(pa: u64) -> bool {
    pa != 0 && pa % RM_PAGE_SIZE == 0
}
