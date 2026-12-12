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

const VENDOR_NONE: u16 = 0xFFFF;
const MAX_BUS_DEPTH: u32 = 12;

/// Read a 32-bit PCI config register (ECAM when available).
pub fn read_config_u32(bus: u32, dev: u32, func: u32, offset: u32) -> u32 {
    arch_pci::read_config_u32(bus, dev, func, offset)
}

/// Write a 32-bit PCI config register (ECAM when available).
pub fn write_config_u32(bus: u32, dev: u32, func: u32, offset: u32, value: u32) {
    arch_pci::write_config_u32(bus, dev, func, offset, value)
}

/// Read a 16-bit PCI config register (ECAM when available).
pub fn read_config_u16(bus: u32, dev: u32, func: u32, offset: u32) -> u16 {
    arch_pci::read_config_u16(bus, dev, func, offset)
}

/// Write a 16-bit PCI config register (ECAM when available).
pub fn write_config_u16(bus: u32, dev: u32, func: u32, offset: u32, value: u16) {
    arch_pci::write_config_u16(bus, dev, func, offset, value)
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
    pub header_type: u8,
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

fn read_device(bus: u32, dev: u32, func: u32) -> Option<PciDevice> {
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
    let header_type = ((header >> 16) & 0x7F) as u8;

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
    arch_pci::write_config_u32(bus, dev, func, 0x04, cmd & !0x03); // disable IO + memory decode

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
    arch_pci::write_config_u32(bus, dev, func, 0x04, cmd);

    Some(PciDevice {
        bus,
        dev,
        func,
        vendor,
        device,
        revision,
        class_base,
        class_sub,
        prog_if,
        header_type,
        secondary_bus,
        bars,
        bar_sizes,
        bar_is_64,
        bar_is_io,
        bar_prefetch,
    })
}

/// Invoke `visit` for every PCI function present on the machine.
fn scan<F: FnMut(&PciDevice)>(visit: &mut F) {
    scan_bus(0, 0, visit);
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
        command | (1 << 1) | (1 << 2),
    );
}

fn scan_bus<F: FnMut(&PciDevice)>(bus: u32, depth: u32, visit: &mut F) {
    if depth > MAX_BUS_DEPTH {
        return;
    }
    for dev in 0..32u32 {
        let func0 = match read_device(bus, dev, 0) {
            Some(d) => d,
            None => continue,
        };
        visit(&func0);

        if func0.header_type & 0x80 != 0 {
            for func in 1..8u32 {
                if let Some(d) = read_device(bus, dev, func) {
                    visit(&d);
                }
            }
        }

        if let Some(secondary) = func0.secondary_bus {
            scan_bus(secondary, depth + 1, visit);
        }
    }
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
        // Do not leak a half-mapped window (and the VA) when a page map fails.
        unmap_bar(vbase, map_size);
        return None;
    }
    Some(vbase)
}

/// Unmap a region returned by [`map_bar`] and return its VA window for reuse.
/// Pages that were never mapped are ignored; the TLB is flushed per page by
/// `unmap_page`.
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
    let cr3 = unsafe { crate::mm::vmm::read_cr3() };
    let pages = map_size / crate::mm::PAGE_SIZE;
    for i in 0..pages {
        let _ = crate::mm::vmm::unmap_page(cr3, vbase + i * crate::mm::PAGE_SIZE);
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

/// Map a BAR's first page uncached (UC). Returns virtual address, or None.
pub fn map_bar_uncached(bar_phys: u64) -> Option<u64> {
    map_bar(bar_phys, crate::mm::PAGE_SIZE, false)
}

/// Map a BAR's first page write-combining (WC). Returns virtual address, or None.
pub fn map_bar_wc(bar_phys: u64) -> Option<u64> {
    map_bar(bar_phys, crate::mm::PAGE_SIZE, true)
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
        if let Some(bus) = d.secondary_bus {
            let _ = write!(out, "    -> bridge to bus {:02X}\r\n", bus);
        }
    };
    scan(&mut visit);
    info!("  Total PCI devices: {}", count);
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
