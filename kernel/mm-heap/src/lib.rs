//! Kernel heap allocator core.
//!
//! A first-fit free-list allocator with boundary-tag coalescing.
//! This crate is `no_std` and architecture-independent; it contains only the
//! allocation algorithm and its host-testable invariants.
//!
//! A kernel wrapper (in `kernel/src/mm/heap.rs`) provides:
//! - the `static mut HEAP_MEM` backing storage,
//! - a `SpinLock` for SMP serialization,
//! - the `GlobalAlloc` trait implementation.
//!
//! ## Block layout
//!
//! ```text
//! ┌─────────────────────────────────────────────────────────────────────┐
//! │ Header (8 B): size with free-flag in bit 0                          │
//! ├─────────────────────────────────────────────────────────────────────┤
//! │ Backpointer (8 B): offset from aligned payload to header start      │
//! ├─────────────────────────────────────────────────────────────────────┤
//! │ Aligned payload (returned to caller)                                │
//! │   — when free, repurposed as FreeNode { next, prev }                │
//! ├─────────────────────────────────────────────────────────────────────┤
//! │ Footer (8 B): same size word as header, for backward coalescing     │
//! └─────────────────────────────────────────────────────────────────────┘
//! ```
//!
//! ## Invariants
//!
//! - Free blocks form a circular doubly-linked list.
//! - The size word has bit 0 set for free blocks, clear for allocated.
//! - Block sizes are multiples of 8 bytes.
//! - `self.end` is the end of the last block, not the end of the `init`
//!   argument: `[start, end)` tiles exactly. A region whose length is not a
//!   whole number of headers therefore ends up to `HEADER_SIZE - 1` bytes
//!   short, and those trailing bytes are never read or written.
//! - Adjacent free blocks are coalesced immediately on deallocation.
//! - Every free block is large enough to store a `FreeNode` (16 bytes).

#![no_std]

extern crate alloc;

use core::alloc::Layout;
use core::ptr;

/// Size of the block header (bytes) — one `usize`.
const HEADER_SIZE: usize = core::mem::size_of::<usize>();
/// Size of the backpointer word (bytes).
const BACKPOINTER_SIZE: usize = core::mem::size_of::<usize>();
/// Size of the block footer (bytes) — one `usize`.
const FOOTER_SIZE: usize = core::mem::size_of::<usize>();
/// Size of a free-list node (next + prev).
const FREE_NODE_SIZE: usize = 2 * core::mem::size_of::<usize>();

/// Minimum block size: must fit header + free-node + footer.
///
/// When a block is free its payload area stores a `FreeNode`, so the
/// payload must be at least 16 bytes.  The smallest possible block is
/// therefore 8 + 8 + 16 + 8 = 40 bytes.
pub const MIN_BLOCK_SIZE: usize = HEADER_SIZE + BACKPOINTER_SIZE + FREE_NODE_SIZE + FOOTER_SIZE;

/// Flag bit in the size word: 1 = free, 0 = allocated.
const FREE_FLAG: usize = 1;

// ── Low-level size-word helpers ─────────────────────────────────────────────

#[inline]
fn pack_size(size: usize, is_free: bool) -> usize {
    (size & !FREE_FLAG) | if is_free { FREE_FLAG } else { 0 }
}

#[inline]
fn unpack_size(word: usize) -> usize {
    word & !FREE_FLAG
}

#[inline]
fn is_free_flag(word: usize) -> bool {
    (word & FREE_FLAG) != 0
}

// ── BlockHeader ─────────────────────────────────────────────────────────────

/// Opaque type: all metadata is stored in-line at the block's start address.
pub struct BlockHeader {
    _opaque: [u8; 0],
}

impl BlockHeader {
    fn addr(&self) -> usize {
        self as *const _ as usize
    }

    unsafe fn raw_word(&self) -> usize {
        core::ptr::read(self.addr() as *const usize)
    }

    unsafe fn set_raw_word(&mut self, word: usize) {
        core::ptr::write(self.addr() as *mut usize, word);
    }

    /// Total block size (header + backpointer + payload + footer).
    ///
    /// # Safety
    ///
    /// `self` must be the start of a live block inside an initialized heap
    /// region: the metadata is in-line, so this reads the `usize` at the
    /// address and there is no way to tell a block boundary from any other
    /// word. A misaligned or fabricated `&BlockHeader` returns whatever that
    /// word happens to hold, decoded as a size.
    pub unsafe fn size(&self) -> usize {
        unpack_size(self.raw_word())
    }

    /// Set the block size and free/allocated flag.
    ///
    /// # Safety
    ///
    /// Same obligation as [`BlockHeader::size`], and the caller must additionally
    /// keep the invariant that every written size is a multiple of `HEADER_SIZE`:
    /// a size whose bit 0 is set is indistinguishable from the free flag
    /// (`pack_size(41, true) == 41`), and a size that is even but not header-aligned
    /// puts the footer at an address a `usize` may not be written at.
    pub unsafe fn set_size(&mut self, size: usize, free: bool) {
        self.set_raw_word(pack_size(size, free));
    }

    /// True if this block is marked free.
    ///
    /// # Safety
    ///
    /// Same obligation as [`BlockHeader::size`]. The answer is bit 0 of the word
    /// at this address, so a caller that passes a non-boundary pointer gets a
    /// bit of some unrelated value.
    pub unsafe fn is_free(&self) -> bool {
        is_free_flag(self.raw_word())
    }

    unsafe fn backpointer_addr(&self) -> usize {
        self.addr() + HEADER_SIZE
    }

    unsafe fn raw_payload_addr(&self) -> usize {
        self.backpointer_addr() + BACKPOINTER_SIZE
    }

    unsafe fn footer_addr(&self) -> usize {
        self.addr() + self.size() - FOOTER_SIZE
    }

    unsafe fn write_footer(&self) {
        let word = self.raw_word();
        core::ptr::write(self.footer_addr() as *mut usize, word);
    }

    unsafe fn next_physical_addr(&self) -> usize {
        self.addr() + self.size()
    }

    unsafe fn prev_physical_addr(&self) -> usize {
        let prev_footer = self.addr() - FOOTER_SIZE;
        let prev_size = unpack_size(core::ptr::read(prev_footer as *const usize));
        self.addr() - prev_size
    }
}

// ── FreeNode ────────────────────────────────────────────────────────────────

struct FreeNode {
    next: *mut BlockHeader,
    prev: *mut BlockHeader,
}

impl FreeNode {
    unsafe fn read(block: *const BlockHeader) -> Self {
        let payload = (*block).raw_payload_addr() as *const usize;
        FreeNode {
            next: *(payload as *const *mut BlockHeader),
            prev: *(payload.add(1) as *const *mut BlockHeader),
        }
    }

    unsafe fn write(block: *mut BlockHeader, node: &FreeNode) {
        let payload = (*block).raw_payload_addr() as *mut usize;
        *(payload as *mut *mut BlockHeader) = node.next;
        *(payload.add(1) as *mut *mut BlockHeader) = node.prev;
    }
}

// ── HeapState ───────────────────────────────────────────────────────────────

/// The mutable state of the free-list allocator.
///
/// This struct is not `Sync`; the kernel wrapper serializes access with a
/// `SpinLock`.
pub struct HeapState {
    start: usize,
    end: usize,
    free_list: Option<*mut BlockHeader>,
    used_bytes: usize,
    peak_used_bytes: usize,
    alloc_failures: usize,
}

// SAFETY: pointer fields are only accessed through `&mut self`.
unsafe impl Send for HeapState {}

/// The uninitialized state, identical to [`HeapState::new`]. `new` stays a
/// `const fn` because the kernel's `static ALLOCATOR` needs a const
/// initializer, so `Default` forwards rather than replacing it.
impl Default for HeapState {
    fn default() -> Self {
        Self::new()
    }
}

impl HeapState {
    pub const fn new() -> Self {
        HeapState {
            start: 0,
            end: 0,
            free_list: None,
            used_bytes: 0,
            peak_used_bytes: 0,
            alloc_failures: 0,
        }
    }

    /// Initialize the heap region as one large free block.
    ///
    /// `start` must be a multiple of `HEADER_SIZE`: every block header, footer
    /// and backpointer is a `usize` read or written at `start + k * HEADER_SIZE`,
    /// so a misaligned base makes those accesses misaligned. The kernel wrapper
    /// satisfies this with a `#[repr(C, align(4096))]` static.
    ///
    /// At most `HEADER_SIZE - 1` trailing bytes are left unused; see below.
    ///
    /// # Safety
    ///
    /// `start` must be a multiple of `HEADER_SIZE` and `[start, end)` must be
    /// mapped, writable memory owned exclusively by this heap — the first write
    /// is a `usize` at `start`. It must be called exactly once, before any
    /// allocation: a second call rewrites the block at `start` while earlier
    /// live blocks still point into the old free list. The kernel wrapper
    /// satisfies all three by calling it once, under its spin lock, on a
    /// `#[repr(C, align(4096))]` static.
    pub unsafe fn init(&mut self, start: usize, end: usize) {
        self.start = start;
        // `self.end` is the end of the last block, not the end of the argument.
        //
        // `deallocate` and `realloc_in_place` decide "is there a next block to
        // coalesce with?" with `next_addr < self.end`. If `self.end` ran past
        // the last block that test is true for the last block, so the bytes
        // after it are read as a block header — a read past the end of the
        // region — and merged into if bit 0 happens to be set.
        //
        // The usable length is rounded down to a whole number of headers for
        // two reasons. `pack_size` keeps the free flag in bit 0 of the size
        // word, so a length whose bit 0 is set cannot be stored as a block size
        // at all (`pack_size(41, true) == pack_size(40, true) == 41`). And a
        // size that is even but not a multiple of `HEADER_SIZE` — which is what
        // rounding to a multiple of 2 would leave — puts the footer of a split
        // remainder at an address a `usize` may not be written at, and breaks
        // the "block sizes are multiples of 8 bytes" invariant above.
        let total = end.saturating_sub(start) & !(HEADER_SIZE - 1);
        self.end = start + total;
        self.used_bytes = 0;
        self.peak_used_bytes = 0;
        self.alloc_failures = 0;

        if total >= MIN_BLOCK_SIZE {
            let block = start as *mut BlockHeader;
            (*block).set_size(total, true);
            (*block).write_footer();
            FreeNode::write(
                block,
                &FreeNode {
                    next: block,
                    prev: block,
                },
            );
            self.free_list = Some(block);
        } else {
            self.free_list = None;
        }
    }

    /// Sum of sizes of all currently allocated blocks.
    pub fn used_bytes(&self) -> usize {
        self.used_bytes
    }

    /// Maximum live footprint observed since the last `init`.
    pub fn peak_used_bytes(&self) -> usize {
        self.peak_used_bytes
    }

    /// Number of allocations that returned null.
    pub fn alloc_failures(&self) -> usize {
        self.alloc_failures
    }

    fn find_first_fit(&self, need_size: usize) -> Option<*mut BlockHeader> {
        let head = self.free_list?;
        let mut cur = head;
        loop {
            let size = unsafe { (*cur).size() };
            if size >= need_size {
                return Some(cur);
            }
            let next = unsafe { FreeNode::read(cur).next };
            if next == head {
                return None;
            }
            cur = next;
        }
    }

    unsafe fn remove_free(&mut self, block: *mut BlockHeader) {
        let node = FreeNode::read(block);
        if node.next == block {
            self.free_list = None;
        } else {
            let mut prev_n = FreeNode::read(node.prev);
            prev_n.next = node.next;
            FreeNode::write(node.prev, &prev_n);

            let mut next_n = FreeNode::read(node.next);
            next_n.prev = node.prev;
            FreeNode::write(node.next, &next_n);

            if self.free_list == Some(block) {
                self.free_list = Some(node.next);
            }
        }
    }

    unsafe fn insert_free(&mut self, block: *mut BlockHeader) {
        match self.free_list {
            None => {
                FreeNode::write(
                    block,
                    &FreeNode {
                        next: block,
                        prev: block,
                    },
                );
                self.free_list = Some(block);
            }
            Some(head) => {
                let tail = FreeNode::read(head).prev;

                FreeNode::write(
                    block,
                    &FreeNode {
                        next: head,
                        prev: tail,
                    },
                );

                let mut tail_n = FreeNode::read(tail);
                tail_n.next = block;
                FreeNode::write(tail, &tail_n);

                // Re-read head: on a one-element list tail *is* head, so the
                // write above already changed the links a copy would restore.
                let mut head_n = FreeNode::read(head);
                head_n.prev = block;
                FreeNode::write(head, &head_n);

                self.free_list = Some(block);
            }
        }
    }

    /// Compute the total block size needed for a layout.
    ///
    /// Returns `None` on arithmetic overflow.
    pub fn needed_size(layout: Layout) -> Option<usize> {
        let align = layout.align();
        let payload = layout.size();
        let padding = align.checked_sub(1)?;
        let payload_area = payload.max(FREE_NODE_SIZE);
        let sum = HEADER_SIZE
            .checked_add(BACKPOINTER_SIZE)?
            .checked_add(padding)?
            .checked_add(payload_area)?
            .checked_add(FOOTER_SIZE)?;
        let rounded = (sum + HEADER_SIZE - 1) & !(HEADER_SIZE - 1);
        Some(rounded.max(MIN_BLOCK_SIZE))
    }

    /// Allocate and return the aligned payload pointer, or null on failure.
    ///
    /// # Safety
    ///
    /// The heap must already be initialized, and this `HeapState` must not be
    /// reachable from another core while it runs: `&mut self` rules out a second
    /// Rust borrow, not a second core, and the free list is walked and rewritten
    /// non-atomically. The kernel wrapper satisfies both by holding its spin lock
    /// across every entry point, so no path can allocate before `init` or observe
    /// a half-updated list.
    pub unsafe fn allocate(&mut self, layout: Layout) -> *mut u8 {
        let need = match Self::needed_size(layout) {
            Some(n) => n,
            None => {
                self.alloc_failures += 1;
                return ptr::null_mut();
            }
        };

        let block = match self.find_first_fit(need) {
            Some(b) => b,
            None => {
                self.alloc_failures += 1;
                return ptr::null_mut();
            }
        };

        let block_size = (*block).size();
        self.remove_free(block);

        let alloc_size = if block_size.saturating_sub(need) >= MIN_BLOCK_SIZE {
            let rem_size = block_size - need;
            (*block).set_size(need, false);
            (*block).write_footer();

            let rem = (*block).next_physical_addr() as *mut BlockHeader;
            (*rem).set_size(rem_size, true);
            (*rem).write_footer();
            self.insert_free(rem);

            need
        } else {
            (*block).set_size(block_size, false);
            (*block).write_footer();
            block_size
        };

        let raw_payload = (*block).raw_payload_addr();
        let align = layout.align();
        let aligned = (raw_payload + align - 1) & !(align - 1);
        let offset = aligned - (*block).addr();
        *(aligned as *mut usize).sub(1) = offset;

        self.used_bytes += alloc_size;
        if self.used_bytes > self.peak_used_bytes {
            self.peak_used_bytes = self.used_bytes;
        }

        aligned as *mut u8
    }

    /// Free a block given the aligned payload pointer returned by `allocate`.
    ///
    /// # Safety
    ///
    /// `ptr` must be a payload pointer returned by [`HeapState::allocate`] on
    /// this same heap, still live, and the caller must serialize access to this
    /// state as it does for `allocate`. The block boundary is rebuilt from the
    /// offset word stored in the machine word directly below `ptr`, so a pointer
    /// from anywhere else — one already freed, one into unrelated memory — is
    /// read as that offset and the free list is written through the block it
    /// names. The `used_bytes` subtraction is a second, silent corruption of its
    /// own in that case.
    pub unsafe fn deallocate(&mut self, ptr: *mut u8) {
        if ptr.is_null() {
            return;
        }

        let aligned = ptr as usize;
        let offset = *(aligned as *const usize).sub(1);
        let block = (aligned - offset) as *mut BlockHeader;
        let block_size = (*block).size();

        self.used_bytes -= block_size;

        // Coalesce forward.
        let next_addr = (*block).next_physical_addr();
        if next_addr < self.end {
            let next_block = next_addr as *mut BlockHeader;
            if (*next_block).is_free() {
                let next_size = (*next_block).size();
                self.remove_free(next_block);
                let new_size = block_size + next_size;
                (*block).set_size(new_size, true);
                (*block).write_footer();
            }
        }

        // Coalesce backward.
        if (*block).addr() > self.start {
            let prev_addr = (*block).prev_physical_addr();
            if prev_addr >= self.start {
                let prev_block = prev_addr as *mut BlockHeader;
                if (*prev_block).is_free() {
                    let prev_size = (*prev_block).size();
                    self.remove_free(prev_block);
                    let new_size = prev_size + (*block).size();
                    (*prev_block).set_size(new_size, true);
                    (*prev_block).write_footer();
                    self.insert_free(prev_block);
                    return;
                }
            }
        }

        (*block).set_size((*block).size(), true);
        (*block).write_footer();
        self.insert_free(block);
    }

    /// Attempt in-place reallocation.
    ///
    /// Returns the old pointer if growth succeeded, or `null_mut()` if
    /// in-place growth is impossible.
    ///
    /// # Safety
    ///
    /// `ptr` must be a payload pointer returned by [`HeapState::allocate`] on
    /// this same heap and still live — the block is rebuilt from the offset word
    /// below `ptr`, exactly as in [`HeapState::deallocate`] — and `old_layout`
    /// must carry the alignment that pointer was returned at, because the
    /// padding folded into `needed_size` here is what has to match the padding
    /// the block was created with. The caller must serialize access to this state
    /// as it does for `allocate`: the growth path unlinks the neighbouring free
    /// block from the list.
    pub unsafe fn realloc_in_place(
        &mut self,
        ptr: *mut u8,
        old_layout: Layout,
        new_size: usize,
    ) -> *mut u8 {
        if ptr.is_null() {
            return ptr::null_mut();
        }

        let aligned = ptr as usize;
        let offset = *(aligned as *const usize).sub(1);
        let block = (aligned - offset) as *mut BlockHeader;
        let block_size = (*block).size();

        let new_layout = match Layout::from_size_align(new_size, old_layout.align()) {
            Ok(l) => l,
            Err(_) => return ptr::null_mut(),
        };
        let need = match Self::needed_size(new_layout) {
            Some(n) => n,
            None => return ptr::null_mut(),
        };

        if need <= block_size {
            return ptr;
        }

        let next_addr = (*block).next_physical_addr();
        if next_addr < self.end {
            let next_block = next_addr as *mut BlockHeader;
            if (*next_block).is_free() {
                let combined = block_size + (*next_block).size();
                if combined >= need {
                    self.remove_free(next_block);
                    let remainder = combined - need;
                    if remainder >= MIN_BLOCK_SIZE {
                        (*block).set_size(need, false);
                        (*block).write_footer();
                        let rem = (*block).next_physical_addr() as *mut BlockHeader;
                        (*rem).set_size(remainder, true);
                        (*rem).write_footer();
                        self.insert_free(rem);
                    } else {
                        (*block).set_size(combined, false);
                        (*block).write_footer();
                    }
                    self.used_bytes = self.used_bytes - block_size + (*block).size();
                    if self.used_bytes > self.peak_used_bytes {
                        self.peak_used_bytes = self.used_bytes;
                    }
                    return ptr;
                }
            }
        }

        ptr::null_mut()
    }
}

// ── Host tests ──────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use core::alloc::Layout;

    // Tests run on the host and may use std for convenience.
    extern crate std;

    fn with_heap<F>(f: F)
    where
        F: FnOnce(&mut HeapState),
    {
        // Heap-allocate the test region so we do not blow the test thread
        // stack with a 1 MiB array.
        let mut buf = alloc::vec::Vec::new();
        buf.resize(1024 * 1024, 0u8);
        let start = buf.as_mut_ptr() as usize;
        let end = start + buf.len();
        let mut state = HeapState::new();
        unsafe {
            state.init(start, end);
        }
        f(&mut state);
    }

    #[test]
    fn alloc_single_and_free() {
        with_heap(|state| unsafe {
            let layout = Layout::from_size_align(64, 8).unwrap();
            let p = state.allocate(layout);
            assert!(!p.is_null());
            assert_eq!(p as usize % 8, 0);
            assert!(state.used_bytes() >= 64);
            state.deallocate(p);
            assert_eq!(state.used_bytes(), 0);
        });
    }

    #[test]
    fn alloc_multiple_and_free_all() {
        with_heap(|state| unsafe {
            let layout = Layout::from_size_align(32, 8).unwrap();
            let mut ptrs = [ptr::null_mut(); 100];
            for p in ptrs.iter_mut() {
                *p = state.allocate(layout);
                assert!(!p.is_null());
                assert_eq!((*p as usize) % 8, 0);
            }
            let used_before = state.used_bytes();
            assert!(used_before > 0);

            for p in ptrs.iter() {
                state.deallocate(*p);
            }
            assert_eq!(state.used_bytes(), 0);
        });
    }

    #[test]
    fn alloc_high_alignment() {
        with_heap(|state| unsafe {
            let layout = Layout::from_size_align(64, 256).unwrap();
            let p = state.allocate(layout);
            assert!(!p.is_null());
            assert_eq!(p as usize % 256, 0);
            state.deallocate(p);
            assert_eq!(state.used_bytes(), 0);
        });
    }

    #[test]
    fn alloc_page_alignment() {
        with_heap(|state| unsafe {
            let layout = Layout::from_size_align(64, 4096).unwrap();
            let p = state.allocate(layout);
            assert!(!p.is_null());
            assert_eq!(p as usize % 4096, 0);
            state.deallocate(p);
            assert_eq!(state.used_bytes(), 0);
        });
    }

    #[test]
    fn repeated_alloc_free_stabilizes() {
        with_heap(|state| unsafe {
            let layout = Layout::from_size_align(64, 8).unwrap();
            for _ in 0..1000 {
                let p = state.allocate(layout);
                assert!(!p.is_null());
                state.deallocate(p);
            }
            assert_eq!(state.used_bytes(), 0);
            assert_eq!(state.alloc_failures(), 0);
        });
    }

    /// The regression for the old bump allocator's permanent-growth
    /// limitation, stated positively: a freed block must be handed out again
    /// at the *same address*. A bump allocator advances `next` on every
    /// allocation and never rewinds, so `second != first` there; here they
    /// must be equal, and must stay equal across 1000 cycles.
    #[test]
    fn freed_block_is_reused_not_leaked() {
        with_heap(|state| unsafe {
            let layout = Layout::from_size_align(256, 8).unwrap();

            let first = state.allocate(layout);
            assert!(!first.is_null());
            state.deallocate(first);

            let second = state.allocate(layout);
            assert_eq!(
                first, second,
                "a freed block must be reused, not bypassed (bump-allocator behaviour)"
            );
            state.deallocate(second);

            // 1000 further cycles must keep returning the same address: any
            // drift would mean permanent growth.
            for i in 0..1000 {
                let p = state.allocate(layout);
                assert_eq!(p, first, "address drifted at cycle {i}: not reclaiming");
                state.deallocate(p);
            }
            assert_eq!(state.used_bytes(), 0);
        });
    }

    #[test]
    fn different_free_orders() {
        with_heap(|state| unsafe {
            let layout = Layout::from_size_align(64, 8).unwrap();
            let a = state.allocate(layout);
            let b = state.allocate(layout);
            let c = state.allocate(layout);
            assert!(!a.is_null() && !b.is_null() && !c.is_null());

            state.deallocate(b);
            assert!(state.used_bytes() > 0);
            state.deallocate(a);
            state.deallocate(c);
            assert_eq!(state.used_bytes(), 0);
        });
    }

    #[test]
    fn exhaustion_then_reuse() {
        with_heap(|state| unsafe {
            let layout = Layout::from_size_align(1024 * 64, 8).unwrap();
            let mut ptrs = [ptr::null_mut(); 20];
            let mut count = 0;
            for p in ptrs.iter_mut() {
                *p = state.allocate(layout);
                if p.is_null() {
                    break;
                }
                count += 1;
            }
            assert!(
                count >= 10,
                "should allocate at least 10 x 64 KiB from 1 MiB"
            );

            for p in ptrs[..count].iter() {
                state.deallocate(*p);
            }
            assert_eq!(state.used_bytes(), 0);

            for p in ptrs[..count].iter_mut() {
                *p = state.allocate(layout);
                assert!(!p.is_null(), "reuse after free should succeed");
            }
        });
    }

    #[test]
    fn fragmentation_does_not_hide_space() {
        with_heap(|state| unsafe {
            let small = Layout::from_size_align(64, 8).unwrap();
            let large = Layout::from_size_align(512, 8).unwrap();

            let mut odds = [ptr::null_mut(); 20];
            let mut evens = [ptr::null_mut(); 20];
            for i in 0..20 {
                odds[i] = state.allocate(small);
                evens[i] = state.allocate(small);
            }

            for p in evens.iter() {
                state.deallocate(*p);
            }

            let big = state.allocate(large);
            assert!(
                !big.is_null(),
                "coalescing should merge holes into usable space"
            );

            for p in odds.iter() {
                state.deallocate(*p);
            }
            state.deallocate(big);
            assert_eq!(state.used_bytes(), 0);
        });
    }

    #[test]
    fn realloc_grow_in_place() {
        with_heap(|state| unsafe {
            let layout = Layout::from_size_align(64, 8).unwrap();
            let p = state.allocate(layout);
            assert!(!p.is_null());
            *(p as *mut u64) = 0xDEADBEEF;

            let grown = state.realloc_in_place(p, layout, 128);
            assert!(
                !grown.is_null(),
                "should grow in place when next block is free"
            );
            assert_eq!(grown, p, "in-place growth returns same pointer");
            assert_eq!(*(grown as *mut u64), 0xDEADBEEF, "content preserved");

            state.deallocate(grown);
            assert_eq!(state.used_bytes(), 0);
        });
    }

    #[test]
    fn mixed_size_sequence() {
        with_heap(|state| unsafe {
            let layouts = [
                Layout::from_size_align(1, 1).unwrap(),
                Layout::from_size_align(7, 4).unwrap(),
                Layout::from_size_align(15, 8).unwrap(),
                Layout::from_size_align(31, 16).unwrap(),
                Layout::from_size_align(63, 32).unwrap(),
                Layout::from_size_align(127, 64).unwrap(),
                Layout::from_size_align(255, 128).unwrap(),
                Layout::from_size_align(511, 256).unwrap(),
            ];

            let mut ptrs = [(ptr::null_mut(), Layout::from_size_align(1, 1).unwrap()); 64];
            for i in 0..64 {
                let l = layouts[i % layouts.len()];
                ptrs[i] = (state.allocate(l), l);
                assert!(!ptrs[i].0.is_null(), "allocation {} failed", i);
                assert_eq!(ptrs[i].0 as usize % l.align(), 0, "alignment {} failed", i);
            }

            for i in (0..64).rev() {
                state.deallocate(ptrs[i].0);
            }
            assert_eq!(state.used_bytes(), 0);
        });
    }

    #[test]
    fn peak_tracking() {
        with_heap(|state| unsafe {
            let layout = Layout::from_size_align(1024, 8).unwrap();
            assert_eq!(state.peak_used_bytes(), 0);

            let a = state.allocate(layout);
            let peak1 = state.peak_used_bytes();
            assert!(peak1 >= 1024);

            let b = state.allocate(layout);
            let peak2 = state.peak_used_bytes();
            assert!(peak2 >= peak1 + 1024);

            state.deallocate(a);
            assert!(state.peak_used_bytes() == peak2, "peak should not decrease");

            state.deallocate(b);
            assert_eq!(state.used_bytes(), 0);
        });
    }

    #[test]
    fn null_dealloc_is_no_op() {
        with_heap(|state| unsafe {
            state.deallocate(ptr::null_mut());
            assert_eq!(state.used_bytes(), 0);
            assert_eq!(state.alloc_failures(), 0);
        });
    }

    #[test]
    fn zero_size_alloc_returns_valid_or_null() {
        with_heap(|state| unsafe {
            let layout = Layout::from_size_align(0, 1).unwrap();
            let p = state.allocate(layout);
            if !p.is_null() {
                state.deallocate(p);
            }
            assert_eq!(state.used_bytes(), 0);
        });
    }

    // ── Integrity instrument ────────────────────────────────────────────────
    //
    // The tests above assert what an allocation returns. These assert what the
    // region looks like *after* it, because the layout in the crate docs is
    // only sound if three properties hold at every moment: blocks tile the
    // region with header and footer agreeing, the free blocks form a cycle of
    // distinct boundaries with symmetric links, and the cycle contains every
    // block marked free and nothing else. A violation of the third is the
    // dangerous one — a later coalesce unlinks a block it believes is in the
    // list, and the link writes it performs land in whichever live allocation
    // now owns that payload.

    /// A region whose base is 16-byte aligned and whose length is a whole
    /// number of 16-byte units, so block addresses follow from the request
    /// sequence alone and not from the host allocator's own choice of base.
    fn with_aligned_heap<F>(bytes: usize, f: F)
    where
        F: FnOnce(&mut HeapState),
    {
        let mut buf = alloc::vec![0u8; bytes + 16];
        let start = (buf.as_mut_ptr() as usize + 15) & !15usize;
        let end = start + bytes;
        let mut state = HeapState::new();
        unsafe {
            state.init(start, end);
        }
        f(&mut state);
    }

    /// Every block boundary in the region as `(addr, size, is_free)`, plus the
    /// violations found on the way. Each dereference is bounds-checked first,
    /// so a corrupt size word is reported instead of followed past the region.
    unsafe fn physical_blocks(
        state: &HeapState,
    ) -> (
        alloc::vec::Vec<(usize, usize, bool)>,
        alloc::vec::Vec<alloc::string::String>,
    ) {
        let mut blocks = alloc::vec::Vec::new();
        let mut bad = alloc::vec::Vec::new();
        let mut cur = state.start;
        while cur < state.end {
            let avail = state.end - cur;
            if avail < MIN_BLOCK_SIZE {
                bad.push(alloc::format!(
                    "region ends with {avail} bytes at {cur:#x}, which cannot hold a block"
                ));
                break;
            }
            let word = *(cur as *const usize);
            let size = unpack_size(word);
            if size < MIN_BLOCK_SIZE {
                bad.push(alloc::format!(
                    "block at {cur:#x} has size {size}, below MIN_BLOCK_SIZE {MIN_BLOCK_SIZE}"
                ));
                break;
            }
            if !size.is_multiple_of(HEADER_SIZE) {
                bad.push(alloc::format!(
                    "block at {cur:#x} has size {size}, not a multiple of {HEADER_SIZE}"
                ));
                break;
            }
            if size > avail {
                bad.push(alloc::format!(
                    "block at {cur:#x} has size {size}, reaching {:#x} past the region end {:#x}",
                    cur + size,
                    state.end
                ));
                break;
            }
            let footer = *((cur + size - FOOTER_SIZE) as *const usize);
            if footer != word {
                bad.push(alloc::format!(
                    "block at {cur:#x} has header {word:#x} but footer {footer:#x}"
                ));
            }
            blocks.push((cur, size, is_free_flag(word)));
            cur += size;
        }
        (blocks, bad)
    }

    /// The free-ring invariants: a cycle of distinct in-region block
    /// boundaries, symmetric `next`/`prev` links, every member marked free,
    /// and every block marked free a member.
    unsafe fn ring_violations(state: &HeapState) -> alloc::vec::Vec<alloc::string::String> {
        let (blocks, mut bad) = physical_blocks(state);

        let head = match state.free_list {
            None => {
                for b in blocks.iter().filter(|b| b.2) {
                    bad.push(alloc::format!(
                        "block {:#x} is marked free but the free list is empty",
                        b.0
                    ));
                }
                return bad;
            }
            Some(h) => h as usize,
        };

        // A sound ring visits each free block at most once, so the number of
        // blocks in the region bounds the walk: a walk that goes past it
        // cannot close, and stopping here keeps a broken list from spinning.
        let limit = blocks.len() + 1;
        let mut members = alloc::vec::Vec::new();
        let mut cur = head;
        let mut closed = false;
        for _ in 0..limit {
            if !blocks.iter().any(|b| b.0 == cur) {
                bad.push(alloc::format!(
                    "free-list entry {cur:#x} is not a block boundary"
                ));
                return bad;
            }
            if members.contains(&cur) {
                bad.push(alloc::format!(
                    "free ring from {head:#x} returns to {cur:#x} instead of its head"
                ));
                return bad;
            }
            members.push(cur);
            let node = FreeNode::read(cur as *const BlockHeader);
            if node.next as usize == head {
                closed = true;
                break;
            }
            cur = node.next as usize;
        }
        if !closed {
            bad.push(alloc::format!(
                "free ring from {head:#x} does not close within {limit} steps"
            ));
            return bad;
        }

        for (i, m) in members.iter().enumerate() {
            let node = FreeNode::read(*m as *const BlockHeader);
            let expect_prev = members[(i + members.len() - 1) % members.len()];
            if node.prev as usize != expect_prev {
                bad.push(alloc::format!(
                    "free block {m:#x} has prev {:#x} but its predecessor in the ring is {expect_prev:#x}",
                    node.prev as usize
                ));
            }
            if !blocks.iter().any(|b| b.0 == *m && b.2) {
                bad.push(alloc::format!(
                    "free-list member {m:#x} is marked allocated"
                ));
            }
        }

        for b in blocks.iter().filter(|b| b.2) {
            if !members.contains(&b.0) {
                bad.push(alloc::format!(
                    "block {:#x} is marked free but is not reachable from the free list",
                    b.0
                ));
            }
        }
        bad
    }

    /// Payload pattern keyed to the allocation's ordinal, so a reported offset
    /// names a byte the caller owns rather than a byte position in a block.
    fn guard_byte(index: usize, offset: usize) -> u8 {
        (index as u8)
            .wrapping_mul(37)
            .wrapping_add(offset as u8)
            .wrapping_add(0x5A)
    }

    unsafe fn paint(ptr: *mut u8, len: usize, index: usize) {
        for i in 0..len {
            *ptr.add(i) = guard_byte(index, i);
        }
    }

    /// Offsets, up to `limit`, at which a live payload no longer holds its
    /// pattern. The payload always ends at least a footer before the next
    /// block, so a hole here was written by the allocator, not by a neighbour.
    unsafe fn holes(
        ptr: *mut u8,
        len: usize,
        index: usize,
        limit: usize,
    ) -> alloc::vec::Vec<usize> {
        let mut found = alloc::vec::Vec::new();
        let n = if limit < len { limit } else { len };
        for i in 0..n {
            if *ptr.add(i) != guard_byte(index, i) {
                found.push(i);
            }
        }
        found
    }

    /// `GlobalAlloc::realloc` as the kernel wrapper runs it: try in-place
    /// growth, otherwise copy out of the live block into a new one and free
    /// the old. `realloc_in_place` is therefore on the live path, so the soak
    /// exercises it rather than treating it as an unused entry point.
    unsafe fn realloc_like_kernel(
        state: &mut HeapState,
        ptr: *mut u8,
        old: Layout,
        new_len: usize,
    ) -> *mut u8 {
        let grown = state.realloc_in_place(ptr, old, new_len);
        if !grown.is_null() {
            return grown;
        }
        let new_layout = match Layout::from_size_align(new_len, old.align()) {
            Ok(l) => l,
            Err(_) => return ptr::null_mut(),
        };
        let new_ptr = state.allocate(new_layout);
        if !new_ptr.is_null() {
            let copy_len = if old.size() < new_len {
                old.size()
            } else {
                new_len
            };
            for i in 0..copy_len {
                *new_ptr.add(i) = *ptr.add(i);
            }
            state.deallocate(ptr);
        }
        new_ptr
    }

    /// Deterministic generator, so a failing soak is reproducible from the
    /// seed in its own message.
    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 11
        }
    }

    /// A block that cannot coalesce is inserted into a free list holding
    /// exactly one block. Two-element rings are where a link write can land on
    /// the block it is supposed to be updating, so the ring is what is asserted
    /// here, before any later operation can be blamed for the damage.
    #[test]
    fn inserting_into_a_single_block_free_list_keeps_the_ring_closed() {
        with_aligned_heap(64 * 1024, |state| unsafe {
            let small = Layout::from_size_align(64, 8).unwrap();
            let a = state.allocate(small);
            let b = state.allocate(small);
            let c = state.allocate(small);
            assert!(!a.is_null() && !b.is_null() && !c.is_null());

            // b sits between two allocated blocks: no coalescing, so this is
            // the insert-into-one-element-list path.
            state.deallocate(b);

            let v = ring_violations(state);
            assert!(
                v.is_empty(),
                "free ring after inserting into a one-element list: {v:?}"
            );
        });
    }

    /// The follow-on: a free block the list no longer names is invisible to
    /// first fit, and its stale links still name the block that replaced it.
    #[test]
    fn a_free_block_stays_reachable_from_the_free_list() {
        with_aligned_heap(64 * 1024, |state| unsafe {
            let small = Layout::from_size_align(64, 8).unwrap();
            let large = Layout::from_size_align(512, 8).unwrap();
            let a = state.allocate(small);
            let b = state.allocate(small);
            let c = state.allocate(small);
            assert!(!a.is_null() && !b.is_null() && !c.is_null());
            state.deallocate(b);

            // First fit steps over b (too small) and takes the tail block.
            let d = state.allocate(large);
            assert!(!d.is_null());

            let v = ring_violations(state);
            assert!(v.is_empty(), "free list lost a reachable block: {v:?}");
        });
    }

    /// The fault class: the allocator writing inside memory it handed to a
    /// caller and has not been given back. A B-tree node is one `Box` per
    /// node, so this is the shape a corrupted node header arrives by.
    #[test]
    fn freeing_one_block_does_not_modify_another_live_allocation() {
        with_aligned_heap(64 * 1024, |state| unsafe {
            let small = Layout::from_size_align(64, 8).unwrap();
            let large = Layout::from_size_align(512, 8).unwrap();
            let a = state.allocate(small);
            let b = state.allocate(small);
            let c = state.allocate(small);
            assert!(!a.is_null() && !b.is_null() && !c.is_null());
            state.deallocate(b);
            let d = state.allocate(large);
            assert!(!d.is_null());

            paint(d, 512, 1);
            state.deallocate(a);

            let h = holes(d, 512, 1, 512);
            assert!(
                h.is_empty(),
                "deallocate(a) rewrote the live allocation d at offsets {h:?}"
            );
            let v = ring_violations(state);
            assert!(v.is_empty(), "free ring after coalescing a with b: {v:?}");
        });
    }

    /// Mixed sizes, mixed alignments, out-of-order frees and in-place
    /// reallocation, with every invariant walked after every single operation.
    /// The walk is what makes this a falsifier rather than a stress test: it
    /// stops at the first violation, so a broken list is never handed to the
    /// next allocation.
    #[test]
    fn randomized_sequence_preserves_every_invariant() {
        const OPS: usize = 2000;
        with_aligned_heap(256 * 1024, |state| unsafe {
            let mut rng = Lcg(0x9E37_79B9_7F4A_7C15);
            let aligns = [1usize, 4, 8, 16, 32, 64, 128, 256];
            let mut live = alloc::vec::Vec::new();
            let mut index = 0usize;

            for op in 0..OPS {
                let roll = rng.next() % 10;
                if roll < 4 || live.is_empty() {
                    let len = (rng.next() % 1024) as usize + 1;
                    let align = aligns[(rng.next() % 8) as usize];
                    let layout = Layout::from_size_align(len, align).unwrap();
                    let p = state.allocate(layout);
                    if !p.is_null() {
                        paint(p, len, index);
                        live.push((p, layout, index));
                        index += 1;
                    }
                } else if roll < 8 {
                    let i = (rng.next() as usize) % live.len();
                    let (p, _, _) = live.swap_remove(i);
                    state.deallocate(p);
                } else {
                    let i = (rng.next() as usize) % live.len();
                    let (p, old, idx) = live[i];
                    let new_len = (rng.next() % 1024) as usize + 1;
                    let np = realloc_like_kernel(state, p, old, new_len);
                    if np.is_null() {
                        continue;
                    }
                    paint(np, new_len, idx);
                    let layout = Layout::from_size_align(new_len, old.align()).unwrap();
                    live[i] = (np, layout, idx);
                }

                let mut bad = alloc::vec::Vec::new();
                for (p, layout, idx) in live.iter() {
                    let h = holes(*p, layout.size(), *idx, 16);
                    if !h.is_empty() {
                        let addr = *p as usize;
                        bad.push(alloc::format!(
                            "live allocation #{idx} at {addr:#x} (len {}) was rewritten at offsets {h:?}",
                            layout.size()
                        ));
                    }
                }
                bad.extend(ring_violations(state));
                assert!(
                    bad.is_empty(),
                    "violation after op {op} (seed {:#x}): {bad:?}",
                    rng.0
                );
            }

            for (p, layout, idx) in live.iter() {
                let h = holes(*p, layout.size(), *idx, layout.size());
                assert!(
                    h.is_empty(),
                    "payload #{idx} was rewritten at offsets {h:?}"
                );
                state.deallocate(*p);
            }
            assert_eq!(state.used_bytes(), 0);
            // With everything freed, boundary tags must merge the region back
            // into the single block it started as. A block left behind is
            // space the allocator can no longer see, and an unmerged neighbour
            // is the precondition for the stale-link damage above.
            let (blocks, tiled) = physical_blocks(state);
            assert!(
                tiled.is_empty(),
                "region is not tiled after freeing everything: {tiled:?}"
            );
            assert_eq!(
                blocks.len(),
                1,
                "freed heap did not coalesce back to one block: {blocks:?}"
            );
            let v = ring_violations(state);
            assert!(v.is_empty(), "final free list is not sound: {v:?}");
        });
    }

    // ── Initialization contract ─────────────────────────────────────────────
    //
    // `init` is handed a start and an end. The size word keeps the free flag in
    // bit 0 and a block size must be a multiple of `HEADER_SIZE`, so only whole
    // headers are usable: at most `HEADER_SIZE - 1` trailing bytes are left
    // over. The first version stored the argument verbatim, which left
    // `state.end` up to `HEADER_SIZE - 1` bytes past the last block.
    // `deallocate` decides whether a next block exists with
    // `next_addr < state.end`, so on such a region that test is true for the
    // last block: the trailing bytes are read as a block header and, if bit 0
    // of that word is set, merged into — a write past the end of the region.
    //
    // The defect is invisible on a zeroed region, because a zero size word has
    // bit 0 clear. These tests therefore fill the whole buffer with a
    // position-dependent pattern first and assert that every byte the
    // allocator was not given still carries it.

    /// Slack before the heap, so a write below `start` is detectable.
    const GUARD_LEAD: usize = 64;
    /// Slack after the heap, so a write past `end` is detectable.
    const GUARD_TAIL: usize = 4096;

    fn guard_pattern(i: usize) -> u8 {
        (i as u8).wrapping_mul(31).wrapping_add(0x5A)
    }

    /// `GUARD_LEAD` bytes of slack, a `bytes`-long heap, then `GUARD_TAIL` bytes
    /// of slack, every byte set to `guard_pattern(i)`. `GUARD_LEAD` is a
    /// multiple of 16 and `start` is 16-byte aligned, so the heap base is too.
    struct Guarded {
        buf: alloc::vec::Vec<u8>,
        expect: alloc::vec::Vec<u8>,
        start: usize,
    }

    impl Guarded {
        fn new(bytes: usize) -> Guarded {
            let mut buf = alloc::vec![0u8; GUARD_LEAD + bytes + GUARD_TAIL + 16];
            for (i, b) in buf.iter_mut().enumerate() {
                *b = guard_pattern(i);
            }
            let base = (buf.as_mut_ptr() as usize + 15) & !15usize;
            let start = base + GUARD_LEAD;
            let expect = buf.clone();
            Guarded { buf, expect, start }
        }

        fn base(&self) -> usize {
            self.buf.as_ptr() as usize
        }

        /// The heap's offset within the buffer, which is `GUARD_LEAD`.
        fn heap_off(&self) -> usize {
            self.start - self.base()
        }

        /// Record the current bytes as the expectation. Used after a deliberate
        /// poison so the poison is not itself reported as a change.
        fn rebase(&mut self) {
            self.expect.copy_from_slice(&self.buf);
        }

        /// Buffer offsets whose byte no longer matches the expectation.
        fn changed(&self) -> alloc::vec::Vec<usize> {
            self.buf
                .iter()
                .zip(self.expect.iter())
                .enumerate()
                .filter(|(_, (got, want))| got != want)
                .map(|(i, _)| i)
                .collect()
        }

        /// Offsets at or after the first byte the allocator was not given: the
        /// unused tail plus the trailing slack.
        fn changed_past_usable(&self, usable: usize) -> alloc::vec::Vec<usize> {
            let from = self.heap_off() + usable;
            self.changed().into_iter().filter(|&i| i >= from).collect()
        }
    }

    /// Lengths whose whole-header part is exactly one block: `needed_size(0, 1)`
    /// is `MIN_BLOCK_SIZE`, so a `MIN_BLOCK_SIZE` request takes the whole block
    /// without splitting it. The list covers every residue modulo
    /// `HEADER_SIZE` and both sides of each block-size step.
    const INIT_CONTRACT_LENGTHS: [usize; 12] =
        [40, 41, 42, 44, 47, 48, 50, 55, 56, 1021, 1023, 4097];

    #[test]
    fn init_ends_at_the_last_block_not_at_the_argument() {
        for bytes in INIT_CONTRACT_LENGTHS {
            let g = Guarded::new(bytes);
            let mut state = HeapState::new();
            unsafe { state.init(g.start, g.start + bytes) };
            assert_eq!(
                state.end - state.start,
                bytes & !(HEADER_SIZE - 1),
                "a {bytes}-byte region must expose only its whole headers"
            );
            let (blocks, bad) = unsafe { physical_blocks(&state) };
            assert!(bad.is_empty(), "{bytes}: {bad:?}");
            assert_eq!(blocks.len(), 1, "{bytes}: {blocks:?}");
        }
    }

    #[test]
    fn init_leaves_the_unused_tail_and_surrounding_memory_untouched() {
        for bytes in INIT_CONTRACT_LENGTHS {
            let usable = bytes & !(HEADER_SIZE - 1);
            let mut g = Guarded::new(bytes);
            let mut state = HeapState::new();
            unsafe {
                // Poison the first byte after the last block with a size word
                // that claims a free block, so the forward coalesce takes its
                // merge path if it looks there at all. The links are a
                // one-element ring on the fabricated block, so `remove_free`
                // never follows a pointer this test did not choose.
                let fake = g.start + usable;
                let payload = fake + HEADER_SIZE + BACKPOINTER_SIZE;
                *(fake as *mut usize) = MIN_BLOCK_SIZE | FREE_FLAG;
                *(payload as *mut usize) = fake;
                *((payload + HEADER_SIZE) as *mut usize) = fake;
                g.rebase();

                state.init(g.start, g.start + bytes);

                // Takes the whole first block without splitting it.
                let p = state.allocate(Layout::from_size_align(0, 1).unwrap());
                assert!(
                    !p.is_null(),
                    "{bytes}: the single block must be allocatable"
                );
                state.deallocate(p);
                assert_eq!(state.used_bytes(), 0, "{bytes}");
            }
            let moved = g.changed_past_usable(usable);
            assert!(
                moved.is_empty(),
                "{bytes}: the allocator wrote {} byte(s) past the last whole header, first at \
                 buf+{}; the heap is buf+{}..buf+{}, whole headers to buf+{} (a block whose size is \
                 not a multiple of {HEADER_SIZE} puts its footer past that boundary, at an address a \
                 usize may not be written at)",
                moved.len(),
                moved.first().copied().unwrap_or(0),
                g.heap_off(),
                g.heap_off() + bytes,
                g.heap_off() + usable
            );
        }
    }

    #[test]
    fn init_odd_length_is_reusable_and_leaves_a_sound_free_list() {
        for bytes in INIT_CONTRACT_LENGTHS {
            let usable = bytes & !(HEADER_SIZE - 1);
            let g = Guarded::new(bytes);
            let mut state = HeapState::new();
            unsafe {
                state.init(g.start, g.start + bytes);
                let p = state.allocate(Layout::from_size_align(0, 1).unwrap());
                assert!(!p.is_null(), "{bytes}");
                state.deallocate(p);
                assert_eq!(state.used_bytes(), 0, "{bytes}");

                let (blocks, bad) = physical_blocks(&state);
                assert!(bad.is_empty(), "{bytes}: {bad:?}");
                assert_eq!(blocks.len(), 1, "{bytes}: {blocks:?}");
                assert_eq!(
                    blocks[0].1, usable,
                    "{bytes}: the whole usable region must come back as one block"
                );
                assert!(blocks[0].2, "{bytes}: it must be free again");
                let v = ring_violations(&state);
                assert!(v.is_empty(), "{bytes}: {v:?}");
            }
        }
    }

    #[test]
    fn init_below_the_minimum_block_size_exposes_no_usable_space() {
        for bytes in [0usize, 1, 8, 16, 24, 32, 39] {
            let g = Guarded::new(bytes);
            let mut state = HeapState::new();
            unsafe {
                state.init(g.start, g.start + bytes);
                let p = state.allocate(Layout::from_size_align(8, 8).unwrap());
                assert!(p.is_null(), "{bytes}: nothing may be allocatable");
                assert_eq!(state.alloc_failures(), 1, "{bytes}");
                assert_eq!(state.used_bytes(), 0, "{bytes}");
            }
            assert_eq!(
                state.end - state.start,
                bytes & !(HEADER_SIZE - 1),
                "{bytes}"
            );
            assert!(state.free_list.is_none(), "{bytes}");
            assert!(
                g.changed().is_empty(),
                "{bytes}: init must not write at all"
            );
        }
    }

    #[test]
    fn init_at_the_minimum_block_size_is_fully_usable() {
        let g = Guarded::new(MIN_BLOCK_SIZE);
        let mut state = HeapState::new();
        unsafe {
            state.init(g.start, g.start + MIN_BLOCK_SIZE);
            assert_eq!(state.end - state.start, MIN_BLOCK_SIZE);
            let p = state.allocate(Layout::from_size_align(0, 1).unwrap());
            assert!(!p.is_null(), "a MIN_BLOCK_SIZE region must hold one block");
            assert_eq!(state.used_bytes(), MIN_BLOCK_SIZE);
            state.deallocate(p);
            assert_eq!(state.used_bytes(), 0);
        }
        assert!(g.changed_past_usable(MIN_BLOCK_SIZE).is_empty());
    }

    #[test]
    fn init_with_an_end_before_the_start_exposes_nothing() {
        let g = Guarded::new(64);
        let mut state = HeapState::new();
        unsafe {
            state.init(g.start, g.start - 64);
            assert_eq!(state.end, state.start, "a reversed range owns no bytes");
            assert!(state.free_list.is_none());
            let p = state.allocate(Layout::from_size_align(8, 8).unwrap());
            assert!(p.is_null());
        }
        assert!(
            g.changed().is_empty(),
            "init must not write outside the range"
        );
    }

    #[test]
    fn init_aligned_length_uses_every_byte_it_was_given() {
        for bytes in [MIN_BLOCK_SIZE, 48, 4096, 8192] {
            let g = Guarded::new(bytes);
            let mut state = HeapState::new();
            unsafe { state.init(g.start, g.start + bytes) };
            assert_eq!(
                state.end - state.start,
                bytes,
                "{bytes}: a whole number of headers must all be usable"
            );
        }
    }
}
