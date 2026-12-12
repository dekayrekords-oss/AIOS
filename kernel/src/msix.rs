//! MSI-X/MSI interrupt support.
//!
//! Parses the PCI MSI-X capability, programs the MSI-X table in the device's
//! BAR, and routes vectors to dedicated non-RT cores. The kernel's vector
//! allocation is static (see `arch::x86_64::smp::VECTOR_MAP`), so MSI-X
//! vectors are claimed from a reserved range above the platform vectors.
//!
//! The table is mapped page-aligned (spec allows an 8-byte-aligned table
//! offset), every entry is masked before programming, and only the entries
//! this module owns are unmasked. Enabling also disables PCI INTx and records
//! the original command word so disabling the function restores it. The
//! mapping and the vector block are released on both the error paths of
//! [`msix_enable`] and in [`msix_disable`].

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use crate::arch::x86_64::pci;
use crate::hardware::pci as hw_pci;
use crate::percpu;

/// MSI-X capability ID.
const CAP_ID_MSIX: u8 = 0x11;
/// MSI capability ID.
const CAP_ID_MSI: u8 = 0x05;

/// A PCI function's config space is 256 bytes; capability registers must stay
/// inside it (a cap at 0xFC would otherwise read past the header).
const PCI_CONFIG_BYTES: u32 = 0x100;
/// First legal capability offset.
const PCI_CAP_FIRST: u8 = 0x40;
/// Capability-list pointer in the standard header.
const PCI_CAP_PTR: u32 = 0x34;
/// PCI Command register and its INTx Disable bit.
const PCI_COMMAND: u32 = 0x04;
const PCI_COMMAND_INTX_DISABLE: u16 = 1 << 10;

/// MSI-X Message Control register bits (offset 0x02 from capability).
///
/// These are the MSI-X layout, not the MSI one: bits 10:0 are the table size
/// (read-only), bit 14 is the function mask and bit 15 is Enable. They used to
/// be `1 << 0` / `1 << 1`, which are the *MSI* control bits — on an MSI-X
/// capability those land inside the read-only table-size field, so the write
/// was dropped and MSI-X was never enabled at the function level. Only the
/// per-entry programming worked, which is why the table read-backs passed.
const MSIX_CTRL_ENABLE: u16 = 1 << 15;
const MSIX_CTRL_MASK_ALL: u16 = 1 << 14;
const MSIX_CTRL_TABLE_SIZE_MASK: u16 = 0x07FF; // bits 10:0 = table size - 1

/// MSI Message Control register bits (offset 0x02 from capability).
const MSI_CTRL_ENABLE: u16 = 1 << 0;
const MSI_CTRL_64BIT: u16 = 1 << 7;
const MSI_CTRL_MME_MASK: u16 = 0x0070; // multiple-message enable (bits 6:4)

/// MSI-X table entry size (16 bytes per vector) and its per-entry mask bit.
const MSIX_ENTRY_SIZE: u64 = 16;
const MSIX_ENTRY_MASK: u32 = 1 << 0;

/// Reserved vector range for MSI-X/MSI: 0x50..0x7F (48 vectors).
/// Platform vectors: 0x2F (spurious), 0x40 (LAPIC timer), 0x41 (IOAPIC test),
/// 0x42 (IPI). We start at 0x50 to leave room for future platform vectors.
const MSIX_VECTOR_BASE: u8 = 0x50;
const MSIX_VECTOR_LIMIT: u8 = 0x7F; // inclusive
pub const MSIX_MAX_VECTORS: u32 = (MSIX_VECTOR_LIMIT - MSIX_VECTOR_BASE + 1) as u32;

/// Bitmap of allocated MSI-X vectors (bit i = vector MSIX_VECTOR_BASE + i).
/// The reserved range is 48 vectors, which needs a 64-bit word; a u32 silently
/// lost the top 16 bits, so a 32-vector allocation collided with the next one.
static MSIX_VECTOR_BITMAP: AtomicU64 = AtomicU64::new(0);

/// Number of slots in the reserved MSI-X vector range.
const MSIX_SLOTS: usize = MSIX_MAX_VECTORS as usize;

/// Handler installed per reserved vector, indexed by `vector - MSIX_VECTOR_BASE`.
/// Zero means the vector is claimed but has no consumer; the dispatcher just
/// acknowledges it. The device's IRQ always runs on the target CPU, so the
/// handler may only touch atomics (no allocation, printing or locks).
static MSIX_HANDLERS: [AtomicUsize; MSIX_SLOTS] = [const { AtomicUsize::new(0) }; MSIX_SLOTS];

/// Interrupt handler signature shared by the MSI-X and MSI paths.
pub type IrqHandler = extern "C" fn(u64, *mut crate::arch::x86_64::apic::IrqFrame);

/// True for a vector inside the reserved MSI-X/MSI range. The APIC dispatcher
/// hands these to [`dispatch`] instead of counting them as unhandled.
pub fn is_msix_vector(vector: u8) -> bool {
    (MSIX_VECTOR_BASE..=MSIX_VECTOR_LIMIT).contains(&vector)
}

fn handler_slot(vector: u8) -> Option<usize> {
    if !is_msix_vector(vector) {
        return None;
    }
    Some((vector - MSIX_VECTOR_BASE) as usize)
}

/// Install the handler for a reserved vector. Must be called before the
/// device is allowed to raise it.
pub fn register_handler(vector: u8, handler: IrqHandler) {
    if let Some(slot) = handler_slot(vector) {
        MSIX_HANDLERS[slot].store(handler as usize, Ordering::Release);
    }
}

/// Remove a vector's handler (device disabled first).
pub fn clear_handler(vector: u8) {
    if let Some(slot) = handler_slot(vector) {
        MSIX_HANDLERS[slot].store(0, Ordering::Release);
    }
}

/// Deliver one reserved-vector interrupt to its registered handler.
///
/// Runs from the APIC dispatcher on the CPU the device targeted. A missing
/// handler is a normal, counted-but-ignored delivery: the dispatcher still
/// EOIs exactly once after this returns.
pub fn dispatch(vector: u8, frame: *mut crate::arch::x86_64::apic::IrqFrame) {
    let Some(slot) = handler_slot(vector) else {
        return;
    };
    let raw = MSIX_HANDLERS[slot].load(Ordering::Acquire);
    if raw == 0 {
        return;
    }
    // SAFETY: only `register_handler` stores here, and it stores the address
    // of a function with this exact signature.
    let handler: IrqHandler = unsafe { core::mem::transmute::<usize, IrqHandler>(raw) };
    handler(vector as u64, frame);
}

/// An MSI-X table entry (16 bytes).
#[derive(Clone, Copy, Debug, Default)]
#[repr(C, packed)]
pub struct MsixTableEntry {
    pub addr_lo: u32,
    pub addr_hi: u32,
    pub data: u32,
    pub vector_ctrl: u32,
}

/// MSI-X capability configuration for a device.
#[derive(Debug, Clone, Copy)]
pub struct MsixCap {
    pub cap_offset: u8,
    pub table_offset: u32,
    pub table_bir: u8, // BAR Indicator Register (0-5)
    pub pba_offset: u32,
    pub pba_bir: u8,
    pub table_size: u16, // number of vectors (N = table_size + 1)
}

/// MSI capability configuration (one vector, used for the delivery check).
#[derive(Debug, Clone, Copy)]
pub struct MsiCap {
    pub cap_offset: u8,
    pub is_64bit: bool,
}

/// A configured MSI-X vector with its handler.
#[derive(Debug)]
pub struct MsixVector {
    pub vector: u8,
    pub entry_index: u16,
    pub target_cpu: usize,
    /// Message address low word read back from the programmed table entry.
    pub addr_lo: u32,
    /// Message data read back from the programmed table entry.
    pub data: u32,
    /// Mask bit read back after programming (must still be set at that point).
    pub masked: bool,
    pub handler: IrqHandler,
}

/// One enabled MSI-X function. Owns the vector block and the table mapping so
/// disable can release both, and records the PCI command word taken before
/// INTx was disabled.
#[derive(Debug)]
pub struct MsixBlock {
    pub vectors: Vec<MsixVector>,
    /// First vector of the contiguous block (also the allocator's base).
    pub first_vector: u8,
    /// Number of vectors in the block.
    pub count: u32,
    /// MSI-X capability offset, so disable does not have to re-walk the list.
    pub cap_offset: u8,
    /// Device table size (all entries are masked on enable/disable).
    pub table_size: u16,
    /// Adjusted virtual address of table entry 0.
    pub table_va: u64,
    map_va: u64,
    map_len: u64,
    /// PCI Command value before INTx was disabled; only bit 10 is restored.
    cmd_orig: u16,
}

/// Result of enabling a device's single-vector MSI capability.
#[derive(Debug)]
pub struct MsiEnable {
    pub cap: MsiCap,
    pub vector: u8,
    cmd_orig: u16,
}

/// A bitmap of the low `count` bits. `count` may be 0..=64; exactly 64 gives
/// all ones. The wide helper is what keeps the 48-vector range representable.
fn low_bits(count: u32) -> u64 {
    if count >= 64 {
        u64::MAX
    } else {
        (1u64 << count) - 1
    }
}

/// Allocate `count` contiguous MSI-X vectors from the reserved range.
/// Returns the base vector number, or `None` if not enough vectors available.
fn alloc_msix_vectors(count: u32) -> Option<u8> {
    if count == 0 || count > MSIX_MAX_VECTORS {
        return None;
    }
    let mask = low_bits(count);
    loop {
        let bitmap = MSIX_VECTOR_BITMAP.load(Ordering::Acquire);
        // Find first run of `count` zero bits.
        let mut found_base: Option<u32> = None;
        for base in 0..=(MSIX_MAX_VECTORS - count) {
            if bitmap & (mask << base) == 0 {
                found_base = Some(base);
                break;
            }
        }
        let base = found_base?;
        let new_bitmap = bitmap | (mask << base);
        if MSIX_VECTOR_BITMAP
            .compare_exchange(bitmap, new_bitmap, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return Some(MSIX_VECTOR_BASE + base as u8);
        }
    }
}

/// Free `count` MSI-X vectors starting at `base_vector`.
fn free_msix_vectors(base_vector: u8, count: u32) {
    if count == 0 || count > MSIX_MAX_VECTORS || base_vector < MSIX_VECTOR_BASE {
        return;
    }
    let base = (base_vector - MSIX_VECTOR_BASE) as u32;
    if base + count > MSIX_MAX_VECTORS {
        return;
    }
    let mask = low_bits(count) << base;
    MSIX_VECTOR_BITMAP.fetch_and(!mask, Ordering::AcqRel);
}

/// A capability register block must start inside the standard header area and
/// end inside the 256-byte config space.
fn cap_region_fits(offset: u8, len: u32) -> bool {
    let off = offset as u32;
    off >= PCI_CAP_FIRST as u32
        && off
            .checked_add(len)
            .is_some_and(|end| end <= PCI_CONFIG_BYTES)
}

/// Parse the MSI-X capability for a PCI device.
/// Returns `None` if the device doesn't have a well-formed MSI-X capability.
pub fn parse_msix_cap(bus: u32, dev: u32, func: u32) -> Option<MsixCap> {
    let mut ptr = pci::read_config_u8(bus, dev, func, PCI_CAP_PTR) & 0xFC;
    let mut guard = 0;
    while ptr != 0 && guard < 48 {
        guard += 1;
        if !cap_region_fits(ptr, 2) {
            return None;
        }
        let off = ptr as u32;
        let id = pci::read_config_u8(bus, dev, func, off);
        let next = pci::read_config_u8(bus, dev, func, off + 1) & 0xFC;
        if id == CAP_ID_MSIX {
            // cap id/next (2) + message control (2) + table (4) + PBA (4).
            if !cap_region_fits(ptr, 12) {
                return None;
            }
            let msg_ctrl = pci::read_config_u16(bus, dev, func, off + 2);
            let table_info = pci::read_config_u32(bus, dev, func, off + 4);
            let pba_info = pci::read_config_u32(bus, dev, func, off + 8);

            let table_bir = (table_info & 0x7) as u8;
            let table_offset = table_info & 0xFFFF_FFF8;
            let pba_bir = (pba_info & 0x7) as u8;
            let pba_offset = pba_info & 0xFFFF_FFF8;
            let table_size = (msg_ctrl & MSIX_CTRL_TABLE_SIZE_MASK) + 1; // N = size + 1

            // BIR indexes one of the six 32-bit BARs; BIR 6/7 are reserved.
            if table_bir >= 6 || table_size == 0 {
                return None;
            }

            return Some(MsixCap {
                cap_offset: ptr,
                table_offset,
                table_bir,
                pba_offset,
                pba_bir,
                table_size,
            });
        }
        if next != 0 && next <= ptr {
            // A chain that does not advance would loop or read backwards.
            return None;
        }
        ptr = next;
    }
    None
}

/// Page layout of a table inside a BAR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TableLayout {
    /// BAR physical address rounded down to a page.
    page_phys: u64,
    /// Offset of table entry 0 inside that page.
    page_offset: u64,
    /// Bytes to map (page-rounded, covers the whole table).
    map_len: u64,
    /// Bytes occupied by the table itself.
    table_bytes: u64,
}

/// Compute the page-aligned mapping for a table.
///
/// The MSI-X spec only requires the table offset to be 8-byte aligned, so the
/// table can start part-way into a page. Mapping `bar_phys + table_offset`
/// directly would make `vmm::map_page` silently drop the low bits and program
/// the wrong page; the table VA has to add the page offset back instead.
fn table_layout(bar_phys: u64, table_offset: u64, table_size: u16) -> Option<TableLayout> {
    if bar_phys == 0 || table_size == 0 {
        return None;
    }
    let page_size = crate::mm::PAGE_SIZE;
    let table_bytes = (table_size as u64).checked_mul(MSIX_ENTRY_SIZE)?;
    let table_phys = bar_phys.checked_add(table_offset)?;
    let page_offset = table_phys & (page_size - 1);
    let page_phys = table_phys & !(page_size - 1);
    let span = page_offset.checked_add(table_bytes)?;
    let map_len = span.checked_add(page_size - 1)? & !(page_size - 1);
    if map_len < span {
        return None;
    }
    Some(TableLayout {
        page_phys,
        page_offset,
        map_len,
        table_bytes,
    })
}

/// A mapped MSI-X table.
struct MappedTable {
    /// Virtual address of table entry 0 (mapping base + page offset).
    va: u64,
    map_va: u64,
    map_len: u64,
}

/// Map the MSI-X table BAR into kernel virtual address space.
fn map_msix_table(dev: &hw_pci::PciDevice, cap: &MsixCap) -> Option<MappedTable> {
    let bir = cap.table_bir as usize;
    if bir >= dev.bars.len() {
        return None;
    }
    let bar_phys = dev.bars[bir];
    let bar_size = dev.bar_sizes[bir];
    if bar_phys == 0 || bar_size == 0 {
        return None;
    }
    let layout = table_layout(bar_phys, cap.table_offset as u64, cap.table_size)?;
    let table_end = (cap.table_offset as u64).checked_add(layout.table_bytes)?;
    if table_end > bar_size {
        return None;
    }
    let span = layout.page_offset.checked_add(layout.table_bytes)?;
    if span > layout.map_len {
        return None;
    }
    // Map uncached (UC) for the MSI-X table.
    let map_va = hw_pci::map_bar(layout.page_phys, layout.map_len, false)?;
    Some(MappedTable {
        va: map_va.checked_add(layout.page_offset)?,
        map_va,
        map_len: layout.map_len,
    })
}

// ── Table entry access ─────────────────────────────────────────────────────

/// Pointer to one 16-byte table entry. The table VA is page-offset adjusted;
/// entries are 16-byte aligned, so every u32 field is naturally aligned.
fn entry_ptr(table_va: u64, entry_index: u16) -> *mut MsixTableEntry {
    (table_va + entry_index as u64 * MSIX_ENTRY_SIZE) as *mut MsixTableEntry
}

fn read_entry(table_va: u64, entry_index: u16) -> (u32, u32, u32) {
    let entry = entry_ptr(table_va, entry_index);
    unsafe {
        (
            core::ptr::read_volatile(core::ptr::addr_of!((*entry).addr_lo)),
            core::ptr::read_volatile(core::ptr::addr_of!((*entry).data)),
            core::ptr::read_volatile(core::ptr::addr_of!((*entry).vector_ctrl)),
        )
    }
}

/// Program a table entry with its mask bit set; the caller unmasks only the
/// entries it owns after the whole table has been written.
fn write_entry(table_va: u64, entry_index: u16, addr_lo: u32, data: u32) {
    let entry = entry_ptr(table_va, entry_index);
    unsafe {
        core::ptr::write_volatile(core::ptr::addr_of_mut!((*entry).addr_lo), addr_lo);
        core::ptr::write_volatile(core::ptr::addr_of_mut!((*entry).addr_hi), 0);
        core::ptr::write_volatile(core::ptr::addr_of_mut!((*entry).data), data);
        core::ptr::write_volatile(
            core::ptr::addr_of_mut!((*entry).vector_ctrl),
            MSIX_ENTRY_MASK,
        );
    }
}

/// Set or clear an entry's mask bit, preserving the reserved bits.
fn set_entry_masked(table_va: u64, entry_index: u16, masked: bool) {
    let entry = entry_ptr(table_va, entry_index);
    unsafe {
        let ctrl_ptr = core::ptr::addr_of_mut!((*entry).vector_ctrl);
        let current = core::ptr::read_volatile(ctrl_ptr);
        let next = if masked {
            current | MSIX_ENTRY_MASK
        } else {
            current & !MSIX_ENTRY_MASK
        };
        core::ptr::write_volatile(ctrl_ptr, next);
    }
}

/// Mask every entry of the table. Called before any entry is programmed and
/// again before the function is disabled: an unprogrammed entry is address 0 /
/// data 0, i.e. a delivery of vector 0 (#DE), not a no-op.
fn mask_all_entries(table_va: u64, table_size: u16) {
    for entry_index in 0..table_size {
        set_entry_masked(table_va, entry_index, true);
    }
}

// ── PCI command INTx handling ──────────────────────────────────────────────

/// Disable PCI INTx for MSI/MSI-X and return the original command word.
fn disable_intx(dev: &hw_pci::PciDevice) -> u16 {
    let cmd = pci::read_config_u16(dev.bus, dev.dev, dev.func, PCI_COMMAND);
    pci::write_config_u16(
        dev.bus,
        dev.dev,
        dev.func,
        PCI_COMMAND,
        cmd | PCI_COMMAND_INTX_DISABLE,
    );
    cmd
}

/// Restore only the INTx Disable bit of the command register; leave every
/// other bit as the driver/firmware currently has it.
fn restore_intx(dev: &hw_pci::PciDevice, cmd_orig: u16) {
    let current = pci::read_config_u16(dev.bus, dev.dev, dev.func, PCI_COMMAND);
    let restored = (current & !PCI_COMMAND_INTX_DISABLE) | (cmd_orig & PCI_COMMAND_INTX_DISABLE);
    pci::write_config_u16(dev.bus, dev.dev, dev.func, PCI_COMMAND, restored);
}

// ── Target CPU selection ───────────────────────────────────────────────────

/// Only the 8-bit xAPIC destination field is supported. An APIC id >= 256
/// would be silently truncated by the `apic_id << 12` encoding, so those CPUs
/// are never selected.
fn target_cpu_usable(cpu: usize) -> bool {
    percpu::cpu_slot(cpu).apic_id < 256
}

/// Pick the CPUs a set of MSI-X vectors should target.
///
/// Excludes every RT-isolated CPU, and returns `None` when the online,
/// non-isolated set is empty. It never falls back to an isolated core: on a
/// 2-core machine with cpu1 isolated, the only legal target is the BSP
/// (cpu0). Application processors are listed first so most vectors leave the
/// BSP when APs are available.
fn select_target_cpus(online: u32, rt_isolated: u32, count: u32) -> Option<Vec<usize>> {
    if count == 0 {
        return None;
    }
    let mut order = Vec::new();
    for cpu in 1..percpu::MAX_CPUS {
        let bit = 1u32 << cpu;
        if online & bit != 0 && rt_isolated & bit == 0 && target_cpu_usable(cpu) {
            order.push(cpu);
        }
    }
    if online & 1 != 0 && rt_isolated & 1 == 0 && target_cpu_usable(0) {
        order.push(0);
    }
    if order.is_empty() {
        return None;
    }
    let mut targets = Vec::new();
    for i in 0..count as usize {
        targets.push(order[i % order.len()]);
    }
    Some(targets)
}

// ── Programming ────────────────────────────────────────────────────────────

/// Configure an MSI-X table entry.
/// `vector` is the interrupt vector to deliver.
/// `target_cpu` is the CPU (by cpu_id) that should receive the interrupt.
/// `handler` is the Rust interrupt handler.
///
/// The entry is written masked; `msix_enable` unmasks the ones it owns after
/// every entry has been programmed.
fn configure_msix_entry(
    table_va: u64,
    entry_index: u16,
    vector: u8,
    target_cpu: usize,
    handler: IrqHandler,
) {
    // Get the target CPU's APIC ID. Physical destination, fixed delivery,
    // edge triggered: address = 0xFEE00000 | (apic_id << 12), data = vector.
    let apic_id = percpu::cpu_slot(target_cpu).apic_id as u32;
    let addr_lo = 0xFEE0_0000 | ((apic_id & 0xFF) << 12);

    // Install the consumer before the entry can be unmasked, so a delivery can
    // never arrive with no handler installed.
    register_handler(vector, handler);
    write_entry(table_va, entry_index, addr_lo, vector as u32);
}

/// Enable MSI-X on the device.
pub fn enable_msix(dev: &hw_pci::PciDevice, cap: &MsixCap) {
    // Read the Message Control register.
    let msg_ctrl_off = cap.cap_offset as u32 + 2;
    let msg_ctrl = pci::read_config_u16(dev.bus, dev.dev, dev.func, msg_ctrl_off);
    // Enable MSI-X, unmask all vectors.
    let next = (msg_ctrl | MSIX_CTRL_ENABLE) & !MSIX_CTRL_MASK_ALL;
    pci::write_config_u16(dev.bus, dev.dev, dev.func, msg_ctrl_off, next);
}

/// Disable MSI-X on the device.
pub fn disable_msix(dev: &hw_pci::PciDevice, cap: &MsixCap) {
    let msg_ctrl_off = cap.cap_offset as u32 + 2;
    let msg_ctrl = pci::read_config_u16(dev.bus, dev.dev, dev.func, msg_ctrl_off);
    pci::write_config_u16(
        dev.bus,
        dev.dev,
        dev.func,
        msg_ctrl_off,
        msg_ctrl & !MSIX_CTRL_ENABLE,
    );
}

/// Read the MSI-X Enable bit, so a test can prove the device was put back.
pub fn msix_enabled(dev: &hw_pci::PciDevice) -> bool {
    let Some(cap) = parse_msix_cap(dev.bus, dev.dev, dev.func) else {
        return false;
    };
    let msg_ctrl_off = cap.cap_offset as u32 + 2;
    pci::read_config_u16(dev.bus, dev.dev, dev.func, msg_ctrl_off) & MSIX_CTRL_ENABLE != 0
}

/// Find a device's MSI capability (cap ID 0x05).
pub fn parse_msi_cap(bus: u32, dev: u32, func: u32) -> Option<MsiCap> {
    let mut ptr = pci::read_config_u8(bus, dev, func, PCI_CAP_PTR) & 0xFC;
    let mut guard = 0;
    while ptr != 0 && guard < 48 {
        guard += 1;
        if !cap_region_fits(ptr, 4) {
            return None;
        }
        let off = ptr as u32;
        let id = pci::read_config_u8(bus, dev, func, off);
        let next = pci::read_config_u8(bus, dev, func, off + 1) & 0xFC;
        if id == CAP_ID_MSI {
            let msg_ctrl = pci::read_config_u16(bus, dev, func, off + 2);
            let is_64bit = msg_ctrl & MSI_CTRL_64BIT != 0;
            // 32-bit: ctrl(2) + addr(4) + data(2) = 10; 64-bit adds 4.
            let cap_len = if is_64bit { 14 } else { 10 };
            if !cap_region_fits(ptr, cap_len) {
                return None;
            }
            return Some(MsiCap {
                cap_offset: ptr,
                is_64bit,
            });
        }
        if next != 0 && next <= ptr {
            return None;
        }
        ptr = next;
    }
    None
}

/// Program a device's MSI capability to raise `vector` on `target_cpu` and
/// enable it. Used by the delivery check; MSI-X devices still use the table.
/// INTx is disabled first and its original command bit is returned in the
/// result so [`msi_disable`] can restore it.
pub fn msi_enable(
    dev: &hw_pci::PciDevice,
    vector: u8,
    target_cpu: usize,
    handler: IrqHandler,
) -> Option<MsiEnable> {
    if !is_msix_vector(vector) || target_cpu >= percpu::MAX_CPUS {
        return None;
    }
    let apic_id = percpu::cpu_slot(target_cpu).apic_id;
    if apic_id >= 256 {
        return None;
    }
    let cap = parse_msi_cap(dev.bus, dev.dev, dev.func)?;
    let cmd_orig = disable_intx(dev);
    let ctrl_off = cap.cap_offset as u32 + 2;
    let off = cap.cap_offset as u32;

    // Quiesce the capability while its address/data words change.
    let mut ctrl = pci::read_config_u16(dev.bus, dev.dev, dev.func, ctrl_off);
    ctrl &= !(MSI_CTRL_ENABLE | MSI_CTRL_MME_MASK);
    pci::write_config_u16(dev.bus, dev.dev, dev.func, ctrl_off, ctrl);

    let addr = 0xFEE0_0000u32 | ((apic_id as u32) << 12);
    pci::write_config_u32(dev.bus, dev.dev, dev.func, off + 4, addr);
    if cap.is_64bit {
        pci::write_config_u32(dev.bus, dev.dev, dev.func, off + 8, 0);
        pci::write_config_u32(dev.bus, dev.dev, dev.func, off + 12, vector as u32);
    } else {
        pci::write_config_u32(dev.bus, dev.dev, dev.func, off + 8, vector as u32);
    }

    register_handler(vector, handler);
    ctrl = pci::read_config_u16(dev.bus, dev.dev, dev.func, ctrl_off);
    ctrl = (ctrl & !MSI_CTRL_MME_MASK) | MSI_CTRL_ENABLE;
    pci::write_config_u16(dev.bus, dev.dev, dev.func, ctrl_off, ctrl);
    Some(MsiEnable {
        cap,
        vector,
        cmd_orig,
    })
}

/// Disable a device's MSI capability, restore INTx and drop its handler.
pub fn msi_disable(dev: &hw_pci::PciDevice, block: &MsiEnable) {
    let ctrl_off = block.cap.cap_offset as u32 + 2;
    let ctrl = pci::read_config_u16(dev.bus, dev.dev, dev.func, ctrl_off);
    pci::write_config_u16(
        dev.bus,
        dev.dev,
        dev.func,
        ctrl_off,
        ctrl & !MSI_CTRL_ENABLE,
    );
    restore_intx(dev, block.cmd_orig);
    clear_handler(block.vector);
}

/// Tear down a partially-programmed block: mask the table, disable the
/// function, drop handlers, restore INTx, free the vector block and unmap.
fn abandon_enable(
    dev: &hw_pci::PciDevice,
    cap_offset: u8,
    table: &MappedTable,
    cap: &MsixCap,
    base_vector: u8,
    count: u32,
    cmd_orig: u16,
    vectors: &[MsixVector],
) {
    let ctrl_off = cap_offset as u32 + 2;
    let mut ctrl = pci::read_config_u16(dev.bus, dev.dev, dev.func, ctrl_off);
    ctrl |= MSIX_CTRL_MASK_ALL;
    ctrl &= !MSIX_CTRL_ENABLE;
    pci::write_config_u16(dev.bus, dev.dev, dev.func, ctrl_off, ctrl);
    mask_all_entries(table.va, cap.table_size);
    for v in vectors {
        clear_handler(v.vector);
    }
    restore_intx(dev, cmd_orig);
    free_msix_vectors(base_vector, count);
    hw_pci::unmap_bar(table.map_va, table.map_len);
}

/// High-level MSI-X enable: parse capability, allocate vectors, program the
/// table, and enable MSI-X on the device.
///
/// `handler` is called for each vector (with the vector number encoded in the
/// interrupt frame). Returns the configured block, whose table mapping and
/// vector block are released by [`msix_disable`]; any failure releases them
/// here.
pub fn msix_enable(dev: &hw_pci::PciDevice, handler: IrqHandler) -> Option<MsixBlock> {
    let cap = parse_msix_cap(dev.bus, dev.dev, dev.func)?;
    let table = map_msix_table(dev, &cap)?;

    // Program at most the reserved range; a larger table keeps its remaining
    // entries masked (see `mask_all_entries`).
    let vector_count = cap.table_size.min(MSIX_MAX_VECTORS as u16) as u32;
    let Some(base_vector) = alloc_msix_vectors(vector_count) else {
        hw_pci::unmap_bar(table.map_va, table.map_len);
        return None;
    };
    let cmd_orig = disable_intx(dev);

    let online = crate::arch::x86_64::smp::online_mask();
    let rt_isolated = crate::proc::rt_isolated_cpus();
    let Some(targets) = select_target_cpus(online, rt_isolated, vector_count) else {
        abandon_enable(
            dev,
            cap.cap_offset,
            &table,
            &cap,
            base_vector,
            vector_count,
            cmd_orig,
            &[],
        );
        return None;
    };

    // Quiesce the function and mask every entry (including ones we do not
    // program) before changing any of them.
    let ctrl_off = cap.cap_offset as u32 + 2;
    let mut ctrl = pci::read_config_u16(dev.bus, dev.dev, dev.func, ctrl_off);
    ctrl |= MSIX_CTRL_MASK_ALL;
    ctrl &= !MSIX_CTRL_ENABLE;
    pci::write_config_u16(dev.bus, dev.dev, dev.func, ctrl_off, ctrl);
    mask_all_entries(table.va, cap.table_size);

    let mut vectors = Vec::new();
    for i in 0..vector_count {
        let vector = base_vector + i as u8;
        let entry_index = i as u16;
        let target_cpu = targets[i as usize];
        configure_msix_entry(table.va, entry_index, vector, target_cpu, handler);

        // Read the entry back so the test reports what the device will use.
        let (addr_lo, data, vector_ctrl) = read_entry(table.va, entry_index);
        let apic_id = percpu::cpu_slot(target_cpu).apic_id as u32;
        let want_addr = 0xFEE0_0000u32 | ((apic_id & 0xFF) << 12);
        let configured = MsixVector {
            vector,
            entry_index,
            target_cpu,
            addr_lo,
            data,
            masked: vector_ctrl & MSIX_ENTRY_MASK != 0,
            handler,
        };
        let bad = configured.addr_lo != want_addr
            || configured.data != vector as u32
            || !configured.masked;
        vectors.push(configured);
        if bad {
            abandon_enable(
                dev,
                cap.cap_offset,
                &table,
                &cap,
                base_vector,
                vector_count,
                cmd_orig,
                &vectors,
            );
            return None;
        }
    }

    // Enable with the function mask still set, then unmask only our entries
    // and finally drop the function mask.
    ctrl = pci::read_config_u16(dev.bus, dev.dev, dev.func, ctrl_off);
    ctrl |= MSIX_CTRL_ENABLE | MSIX_CTRL_MASK_ALL;
    pci::write_config_u16(dev.bus, dev.dev, dev.func, ctrl_off, ctrl);
    for i in 0..vector_count {
        set_entry_masked(table.va, i as u16, false);
    }
    ctrl = pci::read_config_u16(dev.bus, dev.dev, dev.func, ctrl_off);
    ctrl &= !MSIX_CTRL_MASK_ALL;
    pci::write_config_u16(dev.bus, dev.dev, dev.func, ctrl_off, ctrl);

    Some(MsixBlock {
        vectors,
        first_vector: base_vector,
        count: vector_count,
        cap_offset: cap.cap_offset,
        table_size: cap.table_size,
        table_va: table.va,
        map_va: table.map_va,
        map_len: table.map_len,
        cmd_orig,
    })
}

/// Disable MSI-X, free the vector block and unmap the table. Uses the block's
/// own base/count, so it does not assume `vectors[0]` is the block base.
pub fn msix_disable(dev: &hw_pci::PciDevice, block: &MsixBlock) {
    let ctrl_off = block.cap_offset as u32 + 2;
    // Mask first so nothing can be delivered while the function is stopped.
    let mut ctrl = pci::read_config_u16(dev.bus, dev.dev, dev.func, ctrl_off);
    ctrl |= MSIX_CTRL_MASK_ALL;
    pci::write_config_u16(dev.bus, dev.dev, dev.func, ctrl_off, ctrl);
    mask_all_entries(block.table_va, block.table_size);
    ctrl = pci::read_config_u16(dev.bus, dev.dev, dev.func, ctrl_off);
    pci::write_config_u16(
        dev.bus,
        dev.dev,
        dev.func,
        ctrl_off,
        ctrl & !MSIX_CTRL_ENABLE,
    );

    restore_intx(dev, block.cmd_orig);
    for v in &block.vectors {
        clear_handler(v.vector);
    }
    free_msix_vectors(block.first_vector, block.count);
    hw_pci::unmap_bar(block.map_va, block.map_len);
}

// ── Self-test used by the GPU battery ─────────────────────────────────────

/// Exercise the parts of this module that can be tested without a device:
/// the 48-vector bitmap and its wide mask, 32- and 48-vector allocations, the
/// RT-excluding target selector (including the 2-core cpu1-isolated case) and
/// the page-aligned table layout. Returns a static reason on failure.
pub fn selftest() -> Result<(), &'static str> {
    // Wide mask: 48 vectors must be representable, 32 must not wrap to zero.
    if low_bits(0) != 0
        || low_bits(1) != 1
        || low_bits(32) != 0xFFFF_FFFF
        || low_bits(48) != 0xFFFF_FFFF_FFFF
        || low_bits(64) != u64::MAX
    {
        return Err("wide bitmap mask");
    }

    // 32-vector allocations: two cannot both fit, and the second must not
    // alias the first (the old u32 bitmap wrapped its mask to zero at 32).
    let first = alloc_msix_vectors(32).ok_or("alloc of 32 vectors failed")?;
    if first != MSIX_VECTOR_BASE {
        free_msix_vectors(first, 32);
        return Err("32-vector block did not start at 0x50");
    }
    if alloc_msix_vectors(32).is_some() {
        free_msix_vectors(first, 32);
        return Err("a second 32-vector block was allocated");
    }
    let second = alloc_msix_vectors(16).ok_or("alloc of the remaining 16 vectors failed")?;
    if second != MSIX_VECTOR_BASE + 32 {
        free_msix_vectors(second, 16);
        free_msix_vectors(first, 32);
        return Err("16-vector block was not based at 0x70");
    }
    if alloc_msix_vectors(1).is_some() {
        free_msix_vectors(second, 16);
        free_msix_vectors(first, 32);
        return Err("allocated 1 vector past the full range");
    }
    free_msix_vectors(second, 16);
    free_msix_vectors(first, 32);

    // 48-vector allocation covers the whole range and empties on free.
    let all = alloc_msix_vectors(48).ok_or("alloc of 48 vectors failed")?;
    if all != MSIX_VECTOR_BASE || MSIX_VECTOR_BITMAP.load(Ordering::Acquire) != low_bits(48) {
        free_msix_vectors(all, 48);
        return Err("48-vector allocation did not occupy the whole range");
    }
    if alloc_msix_vectors(1).is_some() {
        free_msix_vectors(all, 48);
        return Err("allocated a vector after the 48-vector block");
    }
    free_msix_vectors(all, 48);
    if MSIX_VECTOR_BITMAP.load(Ordering::Acquire) != 0 {
        return Err("bitmap not empty after freeing all blocks");
    }

    // Target selection must never pick an RT-isolated CPU. The 2-core case
    // (cpu1 isolated) must fall back to the BSP, and all-isolated is None.
    let two = select_target_cpus(0b11, 0b10, 1).ok_or("2-core selection failed")?;
    if two[..] != [0] {
        return Err("2-core selection did not fall back to the BSP");
    }
    if select_target_cpus(0b11, 0b11, 1).is_some() {
        return Err("all-isolated online set still selected a target");
    }
    if select_target_cpus(0, 0, 1).is_some() {
        return Err("empty online set selected a target");
    }
    let order = select_target_cpus(0b1111, 0b0010, 5).ok_or("4-core selection failed")?;
    if order[..] != [2, 3, 0, 2, 3] {
        return Err("round-robin is not AP-first with the BSP last");
    }
    let wide = select_target_cpus(u32::MAX, 0, 1).ok_or("wide online mask failed")?;
    if wide.iter().any(|cpu| *cpu >= percpu::MAX_CPUS) {
        return Err("target CPU outside MAX_CPUS");
    }

    // Page-aligned table mapping, including an offset that crosses a page.
    let aligned = table_layout(0x8000_0000, 0x100, 3).ok_or("aligned layout failed")?;
    if (aligned.page_phys, aligned.page_offset, aligned.map_len) != (0x8000_0000, 0x100, 0x1000) {
        return Err("aligned table layout");
    }
    let crossing = table_layout(0x8000_0000, 0xFF0, 5).ok_or("crossing layout failed")?;
    if (crossing.page_phys, crossing.page_offset, crossing.map_len) != (0x8000_0000, 0xFF0, 0x2000)
    {
        return Err("page-crossing table layout");
    }
    let unaligned = table_layout(0x8000_0120, 0x10, 3).ok_or("unaligned layout failed")?;
    if (
        unaligned.page_phys,
        unaligned.page_offset,
        unaligned.map_len,
    ) != (0x8000_0000, 0x130, 0x1000)
    {
        return Err("unaligned BAR table layout");
    }

    // Capability register reads must stay inside the 256-byte config space.
    if !cap_region_fits(0xF4, 12)
        || cap_region_fits(0xF5, 12)
        || cap_region_fits(0x3C, 2)
        || !cap_region_fits(0x40, 2)
    {
        return Err("capability offset bounds");
    }

    Ok(())
}
