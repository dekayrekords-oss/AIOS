//! PCI configuration-space access (I/O port mechanism).
//!
//! Classic CAM configuration mechanism: write the target address to
//! `0xCF8`, read/write 32 bits at `0xCFC`. Valid while the kernel runs in
//! the UEFI environment (33-bit-only map is sufficient for QEMU and real
//! firmware in the boot phase). The generic scan logic lives in
//! `crate::hardware::pci`.

use core::arch::asm;
use core::sync::atomic::{AtomicU8, Ordering};

const CONFIG_ADDRESS: u16 = 0xCF8;
const CONFIG_DATA: u16 = 0xCFC;

/// One flag per PCI bus: `0` = that bus's 1 MiB ECAM window has not been
/// mapped yet, `1` = it is mapped in the kernel page table.
///
/// ECAM is mapped once per bus window and then left alone. The previous
/// implementation re-entered `map_page` for the page of *every* config access,
/// which is pure overhead on the scan path and only gets worse when config
/// space is read again later (e.g. by a driver). Mapping is idempotent, so a
/// race between two CPUs that both map the same window is harmless.
static ECAM_BUS_MAPPED: [AtomicU8; 256] = [const { AtomicU8::new(0) }; 256];

/// Page table the [`ECAM_BUS_MAPPED`] bitmap describes. Drivers may read config
/// space under a process table, so the bitmap is only trusted while CR3 still
/// matches the table it was built in.
static ECAM_MAPPED_CR3: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

#[inline]
fn out_u32(port: u16, val: u32) {
    unsafe {
        asm!(
            "out dx, eax",
            in("dx") port,
            in("eax") val,
            options(nomem, nostack, preserves_flags)
        );
    }
}

#[inline]
fn in_u32(port: u16) -> u32 {
    let v: u32;
    unsafe {
        asm!(
            "in eax, dx",
            out("eax") v,
            in("dx") port,
            options(nomem, nostack, preserves_flags)
        );
    }
    v
}

fn ecam_addr(base: u64, bus: u32, dev: u32, func: u32, offset: u32) -> u64 {
    base + ((bus as u64) << 20)
        + ((dev as u64) << 15)
        + ((func as u64) << 12)
        + ((offset as u64) & 0xFFC)
}

const ECAM_BUS_WINDOW: u64 = 1 << 20;
const ECAM_PAGE_SIZE: u64 = 4096;

/// Map this bus's whole 1 MiB ECAM window the first time it is touched, then
/// report success without walking page tables again.
fn ensure_ecam_bus_mapped(base: u64, bus: u32) -> bool {
    let cr3 = unsafe { crate::mm::vmm::read_cr3() };
    if ECAM_MAPPED_CR3.load(Ordering::Acquire) != cr3 {
        // Windows built for another address space are not present here. The
        // mapping itself is idempotent, so a racing remap is harmless.
        for slot in ECAM_BUS_MAPPED.iter() {
            slot.store(0, Ordering::Release);
        }
        ECAM_MAPPED_CR3.store(cr3, Ordering::Release);
    }
    let slot = &ECAM_BUS_MAPPED[(bus & 0xFF) as usize];
    if slot.load(Ordering::Acquire) == 1 {
        return true;
    }
    let window = base + ((bus as u64) << 20);
    let attrs = crate::mm::vmm::flags::PRESENT
        | crate::mm::vmm::flags::WRITABLE
        | crate::mm::vmm::flags::CACHE_DISABLE
        | crate::mm::vmm::flags::NXE;
    let mut off = 0u64;
    while off < ECAM_BUS_WINDOW {
        if crate::mm::vmm::map_page(cr3, window + off, window + off, attrs).is_err() {
            return false;
        }
        off += ECAM_PAGE_SIZE;
    }
    slot.store(1, Ordering::Release);
    true
}

fn ecam_region_for(bus: u32) -> Option<u64> {
    // The boot scan runs before `vmm::init`, i.e. on the firmware's page
    // tables. OVMF maps its own page-table pages read-only, so lazily adding
    // an ECAM window there faults writing the active PML4E (CR2 = CR3). Port
    // I/O covers every offset the scan reads, so until the kernel owns the
    // tables (kernel_pml4 is set in `vmm::init`) config space takes the
    // port-IO path and ECAM is only entered afterwards.
    if crate::mm::kernel_pml4() == 0 {
        return None;
    }
    let region = crate::acpi::mcfg_region()?;
    if bus < region.start_bus as u32 || bus > region.end_bus as u32 {
        return None;
    }
    // ECAM is MMIO above the top of usable RAM. If firmware ever reports an
    // MCFG base inside RAM, an identity mapping there would alias live memory,
    // so refuse ECAM and let callers take the port-IO path.
    if region.base != 0 && region.base + ECAM_BUS_WINDOW <= crate::mm::mem_top() {
        return None;
    }
    Some(region.base)
}

fn read_config_u32_port(bus: u32, dev: u32, func: u32, offset: u32) -> u32 {
    let addr = (1u32 << 31)
        | ((bus & 0xFF) << 16)
        | ((dev & 0x1F) << 11)
        | ((func & 0x07) << 8)
        | (offset & 0xFC);
    out_u32(CONFIG_ADDRESS, addr);
    in_u32(CONFIG_DATA)
}

fn write_config_u32_port(bus: u32, dev: u32, func: u32, offset: u32, value: u32) {
    let addr = (1u32 << 31)
        | ((bus & 0xFF) << 16)
        | ((dev & 0x1F) << 11)
        | ((func & 0x07) << 8)
        | (offset & 0xFC);
    out_u32(CONFIG_ADDRESS, addr);
    out_u32(CONFIG_DATA, value);
}

/// Read config via ECAM (MMIO) when MCFG covers this bus, else port IO.
pub fn read_config_u32_ecam(bus: u32, dev: u32, func: u32, offset: u32) -> u32 {
    if let Some(base) = ecam_region_for(bus) {
        let addr = ecam_addr(base, bus, dev, func, offset);
        if ensure_ecam_bus_mapped(base, bus) {
            return unsafe { core::ptr::read_volatile(addr as *const u32) };
        }
    }
    read_config_u32_port(bus, dev, func, offset)
}

/// Read a 32-bit value from PCI config space.
///
/// Prefers ECAM when MCFG covers the bus and supports extended offsets up to
/// 0xFFC; falls back to port IO for legacy config space.
pub fn read_config_u32(bus: u32, dev: u32, func: u32, offset: u32) -> u32 {
    if offset <= 0xFF {
        return read_config_u32_ecam(bus, dev, func, offset);
    }
    if let Some(base) = ecam_region_for(bus) {
        let addr = ecam_addr(base, bus, dev, func, offset);
        if ensure_ecam_bus_mapped(base, bus) {
            return unsafe { core::ptr::read_volatile(addr as *const u32) };
        }
    }
    0xFFFF_FFFF
}

/// Write a 32-bit value to PCI config space.
///
/// Prefers ECAM when MCFG covers the bus and supports extended offsets up to
/// 0xFFC; falls back to port IO for legacy config space.
pub fn write_config_u32(bus: u32, dev: u32, func: u32, offset: u32, value: u32) {
    if offset <= 0xFF {
        if let Some(base) = ecam_region_for(bus) {
            let addr = ecam_addr(base, bus, dev, func, offset);
            if ensure_ecam_bus_mapped(base, bus) {
                unsafe { core::ptr::write_volatile(addr as *mut u32, value) };
                return;
            }
        }
        write_config_u32_port(bus, dev, func, offset, value);
        return;
    }
    if let Some(base) = ecam_region_for(bus) {
        let addr = ecam_addr(base, bus, dev, func, offset);
        if ensure_ecam_bus_mapped(base, bus) {
            unsafe { core::ptr::write_volatile(addr as *mut u32, value) };
        }
    }
}

/// Read a 16-bit value from PCI config space.
pub fn read_config_u16(bus: u32, dev: u32, func: u32, offset: u32) -> u16 {
    (read_config_u32(bus, dev, func, offset & !3) >> (8 * (offset & 2))) as u16
}

/// Write a 16-bit value to PCI config space.
pub fn write_config_u16(bus: u32, dev: u32, func: u32, offset: u32, value: u16) {
    let current = read_config_u32(bus, dev, func, offset & !3);
    // Do not replay write-one-to-clear status bits when writing the command word.
    // A status-word write still uses the caller's explicit value below.
    let current = if offset & !3 == 0x04 {
        current & 0x0000_ffff
    } else {
        current
    };
    let shift = 8 * (offset & 2);
    let new_val = (current & !(0xFFFF << shift)) | ((value as u32) << shift);
    write_config_u32(bus, dev, func, offset & !3, new_val);
}

/// Read an 8-bit value from PCI config space. Implementation detail of
/// offset `0x19` (secondary bus) reads during enumeration.
pub fn read_config_u8(bus: u32, dev: u32, func: u32, offset: u32) -> u8 {
    (read_config_u32(bus, dev, func, offset) >> (8 * (offset & 3))) as u8
}
