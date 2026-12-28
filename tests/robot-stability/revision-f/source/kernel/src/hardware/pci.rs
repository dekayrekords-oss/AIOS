//! Generic PCI enumeration (Phase 2 hardware discovery).
//!
//! The architecture-specific config-space access lives in
//! `arch/x86_64/pci.rs`; the traversal, class classification, vendor naming,
//! and VirtIO identification here are architecture-neutral and will feed the
//! hardware manifest service unchanged on aarch64.

use core::fmt::Write;

use log::info;

use crate::arch::x86_64::pci as arch_pci;
use crate::arch::x86_64::serial::SerialWriter;

use super::pci_config;
use super::pci_scan;

const VENDOR_NONE: u16 = 0xFFFF;

/// Read a 32-bit PCI config register (ECAM when available).
pub fn read_config_u32(bus: u32, dev: u32, func: u32, offset: u32) -> u32 {
    arch_pci::read_config_u32(bus, dev, func, offset)
}

/// Read a 16-bit PCI config register (ECAM when available).
pub fn read_config_u16(bus: u32, dev: u32, func: u32, offset: u32) -> u16 {
    arch_pci::read_config_u16(bus, dev, func, offset)
}

/// A single PCI function discovered on any bus.
#[derive(Clone, Copy, Debug)]
pub struct PciDevice {
    pub bus: u32,
    pub dev: u32,
    pub func: u32,
    pub vendor: u16,
    pub device: u16,
    pub revision: u8,
    pub class_base: u8,
    pub class_sub: u8,
    pub prog_if: u8,
    pub secondary_bus: Option<u32>,
    // BARs: physical base addresses (64-bit aware). 0 = unimplemented.
    pub bars: [u64; 6],
    pub bar_sizes: [u64; 6],
    pub bar_is_64: [bool; 6],
    pub bar_is_io: [bool; 6],
    pub bar_prefetch: [bool; 6],
}

pub const EDU_VENDOR: u16 = 0x1234;
pub const EDU_DEVICE: u16 = 0x11e8;

fn read_device(bus: u32, dev: u32, func: u32) -> Option<(PciDevice, bool)> {
    let id = arch_pci::read_config_u32(bus, dev, func, 0x00);
    let vendor = (id & 0xFFFF) as u16;
    if vendor == VENDOR_NONE {
        return None;
    }
    let device = ((id >> 16) & 0xFFFF) as u16;

    let rev_class = arch_pci::read_config_u32(bus, dev, func, 0x08);
    let revision = (rev_class & 0xFF) as u8;
    let prog_if = ((rev_class >> 8) & 0xFF) as u8;
    let class_sub = ((rev_class >> 16) & 0xFF) as u8;
    let class_base = ((rev_class >> 24) & 0xFF) as u8;

    let header = arch_pci::read_config_u32(bus, dev, func, 0x0C);
    let header_raw = ((header >> 16) & 0xFF) as u8;
    let header_type = header_raw & 0x7F;
    let multifunction = header_raw & 0x80 != 0;

    let secondary_bus = if class_base == 0x06 && class_sub == 0x04 {
        Some(arch_pci::read_config_u8(bus, dev, func, 0x19) as u32)
    } else {
        None
    };

    // Determine number of BARs by header type.
    let nbar = if header_type == 0 {
        6
    } else if header_type == 1 {
        2
    } else {
        0
    };

    // Save command register and disable decode during sizing.
    let cmd = arch_pci::read_config_u32(bus, dev, func, 0x04);
    arch_pci::write_config_u32(bus, dev, func, 0x04, pci_config::command_disable_io_mem(cmd)); // disable IO + memory decode

    let mut bars = [0u64; 6];
    let mut bar_sizes = [0u64; 6];
    let mut bar_is_64 = [false; 6];
    let mut bar_is_io = [false; 6];
    let mut bar_prefetch = [false; 6];

    let mut i = 0usize;
    while i < nbar {
        let off = 0x10 + (i as u32) * 4;
        let raw = arch_pci::read_config_u32(bus, dev, func, off);
        let is_io = raw & 1 == 1;
        bar_is_io[i] = is_io;
        if is_io {
            bars[i] = (raw & 0xFFFFFFFC) as u64;
            // size
            arch_pci::write_config_u32(bus, dev, func, off, 0xFFFFFFFF);
            let mask = arch_pci::read_config_u32(bus, dev, func, off) & 0xFFFFFFFC;
            bar_sizes[i] = if mask == 0 { 0 } else { (!mask as u64) + 1 };
            arch_pci::write_config_u32(bus, dev, func, off, raw);
            i += 1;
            continue;
        }
        let is_64 = (raw >> 1) & 0x3 == 0x2;
        let prefetch = raw & (1 << 3) != 0;
        bar_prefetch[i] = prefetch;
        let base_lo = (raw & 0xFFFFFFF0) as u64;
        let base = if is_64 {
            let hi = arch_pci::read_config_u32(bus, dev, func, off + 4) as u64;
            (hi << 32) | base_lo
        } else {
            base_lo
        };
        bars[i] = base;
        bar_is_64[i] = is_64;
        // size
        arch_pci::write_config_u32(bus, dev, func, off, 0xFFFFFFFF);
        if is_64 {
            arch_pci::write_config_u32(bus, dev, func, off + 4, 0xFFFFFFFF);
        }
        let mask_lo = arch_pci::read_config_u32(bus, dev, func, off) & 0xFFFFFFF0;
        let size = if is_64 {
            let mask_hi = arch_pci::read_config_u32(bus, dev, func, off + 4);
            let mask = ((mask_hi as u64) << 32) | (mask_lo as u64);
            if mask == 0 {
                0
            } else {
                (!mask) + 1
            }
        } else {
            if mask_lo == 0 {
                0
            } else {
                (!mask_lo as u64) + 1
            }
        };
        bar_sizes[i] = size;
        // restore
        arch_pci::write_config_u32(bus, dev, func, off, raw);
        if is_64 {
            arch_pci::write_config_u32(bus, dev, func, off + 4, (base >> 32) as u32);
            i += 2;
        } else {
            i += 1;
        }
    }

    // Restore command register.
    arch_pci::write_config_u32(bus, dev, func, 0x04, pci_config::command_restore(cmd));

    Some((
        PciDevice {
            bus,
            dev,
            func,
            vendor,
            device,
            revision,
            class_base,
            class_sub,
            prog_if,
            secondary_bus,
            bars,
            bar_sizes,
            bar_is_64,
            bar_is_io,
            bar_prefetch,
        },
        multifunction,
    ))
}

struct LiveScan<'a, F: FnMut(&PciDevice)> {
    visit: &'a mut F,
    pending: Option<(u8, u8, u8, PciDevice)>,
}

impl<F: FnMut(&PciDevice)> pci_scan::BusAccess for LiveScan<'_, F> {
    fn read(&mut self, bus: u8, dev: u8, func: u8) -> Option<pci_scan::FnInfo> {
        let (device, multifunction) = read_device(bus as u32, dev as u32, func as u32)?;
        let secondary_bus = device.secondary_bus.and_then(|b| u8::try_from(b).ok());
        let info = pci_scan::FnInfo {
            multifunction,
            secondary_bus,
        };
        self.pending = Some((bus, dev, func, device));
        Some(info)
    }

    fn visit(&mut self, bus: u8, dev: u8, func: u8, _info: pci_scan::FnInfo) {
        if let Some((pb, pd, pf, device)) = self.pending.take() {
            if pb == bus && pd == dev && pf == func {
                (self.visit)(&device);
                return;
            }
            debug_assert!(false, "pci scan visit order mismatch");
            let _ = device;
        }
        debug_assert!(false, "pci scan visit without pending device");
    }
}

/// Invoke `visit` for every PCI function present on the machine.
fn scan<F: FnMut(&PciDevice)>(visit: &mut F) {
    let mut access = LiveScan {
        visit,
        pending: None,
    };
    pci_scan::scan_hierarchy(&mut access);
}

/// Find the first function matching a vendor and device identifier.
pub fn find_device(vendor: u16, device: u16) -> Option<PciDevice> {
    let mut found = None;
    scan(&mut |candidate| {
        if found.is_none() && candidate.vendor == vendor && candidate.device == device {
            found = Some(*candidate);
        }
    });
    found
}

/// Read a device's first memory BAR. The returned address excludes BAR flags.
pub fn bar0(device: &PciDevice) -> Option<u64> {
    let low = arch_pci::read_config_u32(device.bus, device.dev, device.func, 0x10);
    if low & 1 != 0 {
        return None;
    }
    let base = (low & 0xffff_fff0) as u64;
    if low & 0x6 == 0x4 {
        let high = arch_pci::read_config_u32(device.bus, device.dev, device.func, 0x14);
        Some(base | ((high as u64) << 32))
    } else {
        Some(base)
    }
}

/// Enable memory decoding and bus mastering before a driver touches a BAR.
pub fn enable_memory_bus_master(device: &PciDevice) {
    let command = arch_pci::read_config_u32(device.bus, device.dev, device.func, 0x04);
    arch_pci::write_config_u32(
        device.bus,
        device.dev,
        device.func,
        0x04,
        pci_config::command_enable_mem_bus_master(command),
    );
}

fn vendor_name(vendor: u16) -> &'static str {
    match vendor {
        0x1022 => "AMD",
        0x10DE => "NVIDIA",
        0x10EC => "Realtek",
        0x1234 => "QEMU/Bochs",
        0x144D => "Samsung",
        0x14E4 => "Broadcom",
        0x15AD => "VMware",
        0x1AF4 => "RedHat/QEMU",
        0x1B36 => "RedHat/QEMU",
        0x8086 => "Intel",
        _ => "Unknown",
    }
}

fn class_name(base: u8, sub: u8) -> &'static str {
    match (base, sub) {
        (0x01, 0x01) => "IDE controller",
        (0x01, 0x02) => "Floppy controller",
        (0x01, 0x04) => "RAID controller",
        (0x01, 0x06) => "SATA controller",
        (0x01, 0x08) => "NVMe controller",
        (0x01, _) => "Storage controller",
        (0x02, 0x00) => "Ethernet controller",
        (0x02, _) => "Network controller",
        (0x03, 0x00) => "VGA compatible",
        (0x03, _) => "Display controller",
        (0x04, _) => "Multimedia controller",
        (0x05, _) => "Memory controller",
        (0x06, 0x00) => "Host bridge",
        (0x06, 0x01) => "ISA bridge",
        (0x06, 0x04) => "PCI-to-PCI bridge",
        (0x06, 0x05) => "CardBus bridge",
        (0x06, _) => "Bridge",
        (0x07, _) => "Communication controller",
        (0x08, _) => "Generic system peripheral",
        (0x0C, 0x00) => "Serial controller",
        (0x0C, 0x03) => "USB controller",
        (0x0C, 0x05) => "SMBus controller",
        (0x0D, _) => "Wireless controller",
        (0x11, _) => "Signal processing controller",
        _ => "Unknown device",
    }
}

fn is_virtio(vendor: u16) -> bool {
    vendor == 0x1AF4 || vendor == 0x1B36
}

fn virtio_name(device: u16) -> &'static str {
    match device {
        0x1000 | 0x1041 => "network",
        0x1001 | 0x1042 => "block",
        0x1002 | 0x1043 => "balloon",
        0x1003 | 0x1044 => "console",
        0x1004 | 0x1045 => "SCSI",
        0x1005 | 0x1046 => "entropy (RNG)",
        0x1006 => "9p",
        0x1007 => "WLAN",
        0x1008 | 0x1009 => "serial",
        0x100A => "memory balloon",
        0x100B | 0x1050 => "GPU",
        0x100C => "timer",
        0x100D => "input",
        0x100E => "socket",
        0x100F => "crypto",
        0x1010 => "IO msg",
        0x1012 | 0x105A => "file system",
        _ => "device",
    }
}

const MMIO_VA_BASE: u64 = 0xFFFF_D000_0000_0000;
const MMIO_VA_LIMIT: u64 = 0xFFFF_D000_4000_0000; // 1 GiB window
static MMIO_VA_NEXT: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(MMIO_VA_BASE);

/// Freed MMIO windows, reused before the bump pointer advances. Without this,
/// every MSI-X enable/disable cycle would leak the window even after the pages
/// are unmapped.
const MMIO_FREE_SLOTS: usize = 8;
struct MmioFreeList {
    ranges: [(u64, u64); MMIO_FREE_SLOTS],
    len: usize,
}
static MMIO_FREE: crate::sync::SpinLock<MmioFreeList> = crate::sync::SpinLock::new(MmioFreeList {
    ranges: [(0, 0); MMIO_FREE_SLOTS],
    len: 0,
});

/// Serializes page-table walks and mutations on `[MMIO_VA_BASE, MMIO_VA_LIMIT)`
/// across [`remap_bar`] and [`unmap_bar`].
///
/// `[MMIO_VA_BASE, MMIO_VA_LIMIT)` is exclusively owned by `hardware::pci` (no
/// other page-table writer targets this VA window), and callers hold exclusive
/// lifetime ownership of a BAR window until `unmap_bar` retires it to
/// `MMIO_FREE`. Holding this lock across validate, `unmap_page`, and post-check
/// prevents concurrent BAR map/unmap operations from mutating shared page-table
/// levels between those steps. Always dropped before `kprintln!` or
/// `release_mmio_va` so it never nests with `CONSOLE_LOCKED` or `MMIO_FREE`.
static BAR_MAP_LOCK: crate::sync::SpinLock<()> = crate::sync::SpinLock::new(());

/// Take the smallest freed window that fits `size`, splitting off the tail.
fn reuse_mmio_va(size: u64) -> Option<u64> {
    let mut free = MMIO_FREE.lock();
    let mut best: Option<usize> = None;
    for i in 0..free.len {
        let len = free.ranges[i].1;
        if len >= size && best.map_or(true, |b| len < free.ranges[b].1) {
            best = Some(i);
        }
    }
    let i = best?;
    let (base, len) = free.ranges[i];
    let remaining = len - size;
    if remaining >= crate::mm::PAGE_SIZE {
        free.ranges[i] = (base + size, remaining);
    } else {
        free.ranges[i] = free.ranges[free.len - 1];
        free.len -= 1;
    }
    Some(base)
}

/// Return an unmapped window to the free list (dropped if the list is full).
fn release_mmio_va(base: u64, size: u64) {
    let mut free = MMIO_FREE.lock();
    if free.len < MMIO_FREE_SLOTS {
        let slot = free.len;
        free.ranges[slot] = (base, size);
        free.len += 1;
    }
}

fn alloc_mmio_va(size: u64) -> Option<u64> {
    let size = (size + 0xFFF) & !0xFFF;
    if size == 0 {
        return None;
    }
    if let Some(base) = reuse_mmio_va(size) {
        return Some(base);
    }
    loop {
        let cur = MMIO_VA_NEXT.load(core::sync::atomic::Ordering::Relaxed);
        let end = cur.checked_add(size)?;
        if end > MMIO_VA_LIMIT {
            return None;
        }
        if MMIO_VA_NEXT
            .compare_exchange(
                cur,
                end,
                core::sync::atomic::Ordering::SeqCst,
                core::sync::atomic::Ordering::Relaxed,
            )
            .is_ok()
        {
            return Some(cur);
        }
    }
}

fn bar_attrs(wc: bool) -> u64 {
    let mut attrs = crate::mm::vmm::flags::PRESENT
        | crate::mm::vmm::flags::WRITABLE
        | crate::mm::vmm::flags::NXE;
    if wc {
        // PAT index 6: PAT=1, PCD=1, PWT=0 => WC with our IA32_PAT.
        attrs |= crate::mm::vmm::flags::CACHE_DISABLE | crate::mm::vmm::flags::PAT;
    } else {
        // PAT index 3: PAT=0, PCD=1, PWT=1 => UC.
        attrs |= crate::mm::vmm::flags::CACHE_DISABLE | crate::mm::vmm::flags::WRITE_THROUGH;
    }
    attrs
}

/// Map a MMIO BAR into a dedicated kernel VA range (not identity-mapped).
/// `wc=false` selects uncached (UC), `wc=true` selects write-combining (WC).
pub fn map_bar(bar_phys: u64, size: u64, wc: bool) -> Option<u64> {
    if bar_phys == 0 || size == 0 {
        return None;
    }
    let map_size = (size + 0xFFF) & !0xFFF;
    let vbase = alloc_mmio_va(map_size)?;
    if remap_bar(vbase, bar_phys, map_size, wc).is_none() {
        // Retire a partial map; an uncertain unmap keeps its VA quarantined.
        unmap_bar(vbase, map_size);
        return None;
    }
    Some(vbase)
}

// Pure policy shared with the host fixture; no page-table dereferences here.
mod bar_retire_policy {
    pub(super) const TABLE_BYTES: u64 = 4096;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum Step {
        Absent,
        Leaf,
        Next(u64),
        Invalid,
    }

    pub(super) fn valid_table<F>(table: u64, mem_top: u64, covers: &F) -> bool
    where
        F: Fn(u64, u64) -> bool,
    {
        if table == 0 || table % TABLE_BYTES != 0 {
            return false;
        }
        let Some(end) = table.checked_add(TABLE_BYTES) else {
            return false;
        };
        end <= mem_top && covers(table, TABLE_BYTES)
    }

    pub(super) fn classify<F>(entry: u64, level: usize, mem_top: u64, covers: &F) -> Step
    where
        F: Fn(u64, u64) -> bool,
    {
        if level > 3 {
            return Step::Invalid;
        }
        if entry & 1 == 0 {
            return Step::Absent;
        }
        if level == 3 {
            return Step::Leaf;
        }
        if entry & (1 << 7) != 0 {
            return if level == 0 { Step::Invalid } else { Step::Leaf };
        }
        let next = entry & 0x000f_ffff_ffff_f000;
        if valid_table(next, mem_top, covers) {
            Step::Next(next)
        } else {
            Step::Invalid
        }
    }

    pub(super) fn walk_is_trustworthy<C, R>(
        cr3: u64,
        indices: [usize; 4],
        mem_top: u64,
        covers: C,
        mut read_entry: R,
    ) -> bool
    where
        C: Fn(u64, u64) -> bool,
        R: FnMut(u64, usize) -> u64,
    {
        let mut table = cr3;
        if !valid_table(table, mem_top, &covers) {
            return false;
        }
        for (level, index) in indices.into_iter().enumerate() {
            match classify(read_entry(table, index), level, mem_top, &covers) {
                Step::Absent | Step::Leaf => return true,
                Step::Next(next) => table = next,
                Step::Invalid => return false,
            }
        }
        false
    }
}

/// Validate every page-table frame against published identity-mapped RAM
/// extents (`mm::identity_covers`) before either mutable unmap or read-only
/// walk. A pointer into a below-`mem_top` unmapped hole is rejected before
/// `read_entry` can dereference it.
fn bar_walk_is_trustworthy(cr3: u64, va: u64) -> bool {
    use self::bar_retire_policy::walk_is_trustworthy;
    use crate::mm::vmm::{pd_index, pdpt_index, pml4_index, pt_index, read_entry};

    walk_is_trustworthy(
        cr3,
        [pml4_index(va), pdpt_index(va), pd_index(va), pt_index(va)],
        crate::mm::mem_top(),
        crate::mm::identity_covers,
        read_entry,
    )
}

static BAR_UNMAP_REFUSAL_REPORTED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// Unmap a region returned by [`map_bar`] and return its VA window for reuse.
///
/// Serialized under [`BAR_MAP_LOCK`] across pre-validation, `unmap_page`, and
/// post-check so no concurrent BAR map/unmap alters the shared page-table path
/// mid-retirement. An invalid path stops further unmap attempts and quarantines
/// the whole range, with one diagnostic per boot emitted after releasing
/// [`BAR_MAP_LOCK`]. `unmap_page` retains its existing per-page local TLB
/// invalidation.
pub fn unmap_bar(vbase: u64, size: u64) {
    if size == 0 || vbase < MMIO_VA_BASE || vbase >= MMIO_VA_LIMIT {
        return;
    }
    let map_size = (size + 0xFFF) & !0xFFF;
    if map_size == 0 {
        return;
    }
    let Some(end) = vbase.checked_add(map_size) else {
        return;
    };
    if end > MMIO_VA_LIMIT {
        return;
    }
    let map_guard = BAR_MAP_LOCK.lock();
    let cr3 = unsafe { crate::mm::vmm::read_cr3() };
    let pages = map_size / crate::mm::PAGE_SIZE;
    let mut all_unmapped = true;
    for i in 0..pages {
        let va = vbase + i * crate::mm::PAGE_SIZE;
        if !bar_walk_is_trustworthy(cr3, va) {
            all_unmapped = false;
            break;
        }
        let _ = crate::mm::vmm::unmap_page(cr3, va);
        if !bar_walk_is_trustworthy(cr3, va) {
            all_unmapped = false;
            break;
        }
        if crate::mm::vmm::walk(cr3, va).is_some() {
            all_unmapped = false;
        }
    }
    drop(map_guard);
    if !all_unmapped {
        if !BAR_UNMAP_REFUSAL_REPORTED.swap(true, core::sync::atomic::Ordering::Relaxed) {
            crate::kprintln!(
                "[PCI] BAR-UNMAP-REFUSED: VA range quarantined base=0x{vbase:x} size=0x{map_size:x}"
            );
        }
        return;
    }
    release_mmio_va(vbase, map_size);
}

/// Remap an existing BAR VA range with different cache attributes.
/// Flushes TLB for each page to avoid stale cache-type aliases.
pub fn remap_bar(vbase: u64, bar_phys: u64, size: u64, wc: bool) -> Option<()> {
    if bar_phys == 0 || size == 0 || vbase == 0 {
        return None;
    }
    let map_size = (size + 0xFFF) & !0xFFF;
    let _map_guard = BAR_MAP_LOCK.lock();
    let cr3 = unsafe { crate::mm::vmm::read_cr3() };
    let attrs = bar_attrs(wc);
    let pages = map_size / crate::mm::PAGE_SIZE;
    for i in 0..pages {
        let off = i * crate::mm::PAGE_SIZE;
        let va = vbase + off;
        crate::mm::vmm::map_page(cr3, va, bar_phys + off, attrs).ok()?;
        unsafe {
            crate::mm::vmm::invlpg(va);
        }
    }
    Some(())
}

/// Collect all PCI devices into a Vec.
pub fn list_devices() -> alloc::vec::Vec<PciDevice> {
    let mut v = alloc::vec::Vec::new();
    let mut visit = |d: &PciDevice| {
        v.push(*d);
    };
    scan(&mut visit);
    v
}
/// Print the full PCI section of the hardware manifest.
pub fn enumerate() {
    // Reuse this one discovery pass. Never scan again to bind a driver.
    #[cfg(aios_nvdriver)]
    let mut nv = aios_nvdriver::BootScan::default();
    let mut count = 0usize;
    let mut visit = |d: &PciDevice| {
        count += 1;
        let mut out = SerialWriter;
        let _ = write!(
            out,
            "  {:02X}:{:02X}.{:X}  {:04X}:{:04X} rev {:02X}  {}  {}  [class={:02X}{:02X}:{:02X}]\r\n",
            d.bus,
            d.dev,
            d.func,
            d.vendor,
            d.device,
            d.revision,
            vendor_name(d.vendor),
            class_name(d.class_base, d.class_sub),
            d.class_base,
            d.class_sub,
            d.prog_if
        );
        #[cfg(aios_nvdriver)]
        if aios_nvdriver::needs_subsystem(d.vendor, d.class_base, d.class_sub) {
            // Only type-zero headers define the PCI subsystem ID at 0x2c.
            let header = read_config_u32(d.bus, d.dev, d.func, 0x0c);
            let pair = ((header >> 16) & 0x7f == 0)
                .then(|| read_config_u32(d.bus, d.dev, d.func, 0x2c));
            let facts = aios_nvdriver::ga102::PciFacts {
                vendor: d.vendor, device: d.device, revision: d.revision,
                class_base: d.class_base, class_sub: d.class_sub,
                bars: d.bars, bar_sizes: d.bar_sizes, bar_is_io: d.bar_is_io,
                bar_is_64: d.bar_is_64, bar_prefetch: d.bar_prefetch,
            };
            let (route, phase) = nv.probe(&facts, pair);
            let _ = write!(out, "    [NV] {:02X}:{:02X}.{} {:?} {:?}\r\n",
                           d.bus, d.dev, d.func, route, phase);
        }
        if let Some(bus) = d.secondary_bus {
            let _ = write!(out, "    -> bridge to bus {:02X}\r\n", bus);
        }
    };
    scan(&mut visit);
    info!("  Total PCI devices: {}", count);
    #[cfg(aios_nvdriver)]
    {
        use aios_nvdriver::{inventory_clean, preferred_abi, COMMIT, FALLBACK, ID};
        info!("[NV] default={} commit={} preferred={} displays={} candidates={} inventory={} fallback={}",
              ID, COMMIT, preferred_abi().unwrap_or("none"), nv.products.displays, nv.products.candidates,
              if inventory_clean() { "empty" } else { "unverified" }, FALLBACK);
        let phase = nv.publish();
        info!("[NV] state={:?} renderer=framebuffer compute=cpu", phase);
    }
}

/// Print only the VirtIO devices (Phase 2: VirtIO identification).
pub fn report_virtio() {
    let mut count = 0usize;
    let mut visit = |d: &PciDevice| {
        if is_virtio(d.vendor) {
            count += 1;
            let mut out = SerialWriter;
            let _ = write!(
                out,
                "  {:04X}:{:04X}  VirtIO {}  ({:02X}:{:02X}.{:X})\r\n",
                d.vendor,
                d.device,
                virtio_name(d.device),
                d.bus,
                d.dev,
                d.func
            );
        }
    };
    scan(&mut visit);
    if count == 0 {
        info!("  (none detected)");
    } else {
        info!("  {} VirtIO device(s)", count);
    }
}
