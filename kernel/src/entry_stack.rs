//! Image-backed entry stack and checks applied to the inactive kernel tables.
use alloc::vec::Vec;
use core::sync::atomic::AtomicBool;
use crate::mm::{audit::Range, vmm::{self, flags}};

pub const PAGE_BYTES: usize = 4096;
pub const GUARD_PAGES: usize = 1;
#[cfg(feature = "unified-desktop")]
pub const ENTRY_STACK_PAGES: usize = 256;
#[cfg(not(feature = "unified-desktop"))]
pub const ENTRY_STACK_PAGES: usize = 32;
pub const REGION_BYTES: usize = (GUARD_PAGES + ENTRY_STACK_PAGES) * PAGE_BYTES;
pub const CALL_OFFSET: usize = REGION_BYTES - 64;
pub const SAVED_RSP_OFFSET: usize = REGION_BYTES - 8;
pub const CANARY: u64 = 0x6b73_7461_636b_21a5;
pub const CANARY_OFFSETS: [usize; 3] = [0, PAGE_BYTES / 2, PAGE_BYTES - 8];

#[repr(C, align(4096))]
pub struct EntryStackRegion {
    pub guard: [u8; PAGE_BYTES],
    pub stack: [u8; ENTRY_STACK_PAGES * PAGE_BYTES],
}
const _: () = assert!(core::mem::align_of::<EntryStackRegion>() == PAGE_BYTES);
const _: () = assert!(core::mem::size_of::<EntryStackRegion>() == REGION_BYTES);
const _: () = assert!(core::mem::offset_of!(EntryStackRegion, guard) == 0);
const _: () = assert!(core::mem::offset_of!(EntryStackRegion, stack) == PAGE_BYTES);
const _: () = assert!(CALL_OFFSET % 16 == 0 && REGION_BYTES % 16 == 0);

// Keep normal zero-initialized static placement, as for BSS_WITNESS.
// The linked PE/map check must prove virtual zero-fill, not raw file payload.
#[used]
#[no_mangle]
pub static mut AIOS_ENTRY_STACK_REGION: EntryStackRegion = EntryStackRegion {
    guard: [0; PAGE_BYTES], stack: [0; ENTRY_STACK_PAGES * PAGE_BYTES],
};

/// Assembly reads this byte before touching the saved firmware RSP. Monotonic:
/// the first project statement after successful EBS stores true, never false.
#[used]
#[no_mangle]
pub static AIOS_EBS_COMMITTED: AtomicBool = AtomicBool::new(false);
const _: () = assert!(core::mem::size_of::<AtomicBool>() == 1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    pub guard: u64,
    pub body: u64,
    pub top: u64,
}
impl Layout {
    pub fn new(guard: u64) -> Option<Self> {
        if guard == 0 || guard % PAGE_BYTES as u64 != 0 { return None; }
        Some(Self {
            guard,
            body: guard.checked_add(PAGE_BYTES as u64)?,
            top: guard.checked_add(REGION_BYTES as u64)?,
        })
    }
    pub fn inside_image(self, base: u64, bytes: u64) -> bool {
        base.checked_add(bytes).is_some_and(|end| base <= self.guard && self.top <= end)
    }
    pub fn body_range(self) -> Range {
        Range::new(self.body, ENTRY_STACK_PAGES as u64)
    }
}

pub fn layout() -> Option<Layout> {
    Layout::new(core::ptr::addr_of!(AIOS_ENTRY_STACK_REGION) as u64)
}

pub fn canaries_intact(values: [u64; 3]) -> bool {
    values == [CANARY; 3]
}

/// Only before loading the kernel CR3: its guard is deliberately absent.
/// Volatile raw reads create no shared reference to the live stack object.
pub fn canary_ok() -> bool {
    let base = core::ptr::addr_of!(AIOS_ENTRY_STACK_REGION) as *const u8;
    let mut values = [0; 3];
    for (i, off) in CANARY_OFFSETS.iter().enumerate() {
        values[i] = unsafe { core::ptr::read_volatile(base.add(*off).cast::<u64>()) };
    }
    canaries_intact(values)
}

/// Validate every resulting body leaf and the absent guard, not just the
/// protect pass's requested attributes. The tables are inactive throughout.
pub fn verify_tables(pml4: u64, stack: Layout) -> Result<(), &'static str> {
    if vmm::walk(pml4, stack.guard).is_some() { return Err("entry stack: guard still mapped"); }
    for page in 0..ENTRY_STACK_PAGES as u64 {
        let addr = stack.body + page * PAGE_BYTES as u64;
        let m = vmm::walk(pml4, addr).ok_or("entry stack: body page absent")?;
        let attrs = m.attrs();
        if m.virt != addr || m.phys != addr || m.size != PAGE_BYTES as u64 ||
            !attrs.present() || !attrs.writable() || attrs.user() || attrs.executable() {
            return Err("entry stack: body permissions or identity mapping invalid");
        }
    }
    Ok(())
}

/// Harden exactly the stack body. The caller supplies decoded section and
/// executable-storage witnesses; no other data pages are made NX here.
pub fn protect_tables(
    pml4: u64, stack: Layout, writable: &[Range], forbidden: &[Range],
    executable: &[Range], nx_enabled: bool,
) -> Result<(), &'static str> {
    if Layout::new(stack.guard) != Some(stack) || !nx_enabled {
        return Err("entry stack: invalid layout or NXE disabled");
    }
    let whole = Range::new(stack.guard, (GUARD_PAGES + ENTRY_STACK_PAGES) as u64);
    for page in 0..(GUARD_PAGES + ENTRY_STACK_PAGES) as u64 {
        let addr = stack.guard + page * PAGE_BYTES as u64;
        if !writable.iter().any(|r| r.end().is_some() && r.contains(addr)) {
            return Err("entry stack: witness outside writable image sections");
        }
    }
    if forbidden.iter().chain(executable).any(|r| r.end().is_none() || whole.overlaps(*r)) {
        return Err("entry stack: overlaps code or executable storage");
    }
    let mut before = Vec::new();
    for range in executable {
        let end = range.end().ok_or("entry stack: executable extent overflow")?;
        let mut addr = range.start;
        while addr < end {
            let m = vmm::walk(pml4, addr).ok_or("entry stack: executable witness absent")?;
            if !m.attrs().present() || !m.attrs().executable() {
                return Err("entry stack: executable witness already NX");
            }
            before.try_reserve(1).map_err(|_| "entry stack: witness allocation failed")?;
            before.push((addr, m));
            addr = addr.checked_add(PAGE_BYTES as u64).ok_or("entry stack: witness overflow")?;
        }
    }
    let body = stack.body_range();
    let outcome = vmm::protect_ranges(pml4, core::slice::from_ref(&body), flags::KERNEL_RW)?;
    if outcome.pages != ENTRY_STACK_PAGES as u64 || outcome.skipped != 0 || outcome.failed != 0 {
        return Err("entry stack: incomplete NX protection");
    }
    vmm::unmap_page(pml4, stack.guard)?;
    verify_tables(pml4, stack)?;
    for (addr, old) in before {
        if vmm::walk(pml4, addr) != Some(old) {
            return Err("entry stack: executable witness changed");
        }
    }
    Ok(())
}
