//! GPU and IOMMU guest checks.
//!
//! GPU-1: PCIe enumeration finds deterministic gpu-sim devices.
//! GPU-2: BAR mapping exposes MMIO through UC and WC mappings.
use crate::hardware::pci;
use crate::iommu::{self, DmaAttrs, IommuDevId};
use crate::msix;
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

const EDU_DMA_SOURCE: u64 = 0x80;
const EDU_DMA_DEST: u64 = 0x88;

/// Delivery-check evidence: written only from the reserved-vector handler.
static MSIX_DELIVERY_HITS: AtomicU32 = AtomicU32::new(0);
static MSIX_DELIVERY_CPU: AtomicUsize = AtomicUsize::new(usize::MAX);
static MSIX_DELIVERY_TSC: AtomicU64 = AtomicU64::new(0);
static MSIX_DELIVERY_VECTOR: AtomicU32 = AtomicU32::new(0);

/// Empty consumer for the MSI-X table-routing check; delivery is counted by
/// `msix_delivery_handler` on its own reserved vector.
extern "C" fn msix_noop_handler(_vector: u64, _frame: *mut crate::arch::x86_64::apic::IrqFrame) {}

/// Real-device delivery handler. Runs on the CPU the device targeted, so it
/// records the CPU, vector and TSC and nothing else (no prints, allocation or
/// locks).
extern "C" fn msix_delivery_handler(vector: u64, _frame: *mut crate::arch::x86_64::apic::IrqFrame) {
    MSIX_DELIVERY_TSC.store(crate::arch::x86_64::apic::rdtsc(), Ordering::Relaxed);
    MSIX_DELIVERY_CPU.store(crate::percpu::current().cpu_id, Ordering::Relaxed);
    MSIX_DELIVERY_VECTOR.store(vector as u32, Ordering::Relaxed);
    MSIX_DELIVERY_HITS.fetch_add(1, Ordering::Relaxed);
}
const EDU_DMA_COUNT: u64 = 0x90;
const EDU_DMA_CMD: u64 = 0x98;
const DMA_CMD_START: u32 = 1;
const DMA_CMD_DIR: u32 = 2;
const DMA_CMD_IRQ: u32 = 4;
const EDU_IRQ_ACK: u64 = 0x64;
const EDU_DMA_BUFFER: u64 = 0x40000;
const IOVA_SRC: u64 = 0x0400_0000;
const IOVA_DST: u64 = IOVA_SRC + 0x1000;
const IOVA_BAD: u64 = IOVA_SRC + 0x2000;
const EXPECTED_DRHD_BASE: u64 = 0xfed9_0000;
const EXPECTED_IVHD_BASE: u64 = 0xfed8_0000;

fn reg32(base: u64, offset: u64) -> u32 {
    unsafe { core::ptr::read_volatile((base + offset) as *const u32) }
}
fn write32(base: u64, offset: u64, value: u32) {
    unsafe { core::ptr::write_volatile((base + offset) as *mut u32, value) }
}
fn write64(base: u64, offset: u64, value: u64) {
    unsafe { core::ptr::write_volatile((base + offset) as *mut u64, value) }
}

fn edu() -> Result<(pci::PciDevice, u64), &'static str> {
    let device = pci::find_device(pci::EDU_VENDOR, pci::EDU_DEVICE).ok_or("EDU device missing")?;
    let bar = pci::bar0(&device).ok_or("EDU BAR0 missing")?;
    if bar == 0 {
        return Err("EDU BAR0 is zero");
    }
    crate::mm::vmm::map_identity(
        crate::mm::kernel_pml4(),
        bar,
        bar + 0x1000,
        crate::mm::PAGE_FLAGS::PRESENT | crate::mm::PAGE_FLAGS::WRITABLE,
    )?;
    pci::enable_memory_bus_master(&device);
    Ok((device, bar))
}

fn device_id(device: &pci::PciDevice) -> IommuDevId {
    IommuDevId {
        segment: 0,
        bus: device.bus as u8,
        dev: device.dev as u8,
        func: device.func as u8,
    }
}
fn dma_start(bar: u64, src: u64, dst: u64, count: u64, reverse: bool) {
    write32(bar, EDU_IRQ_ACK, u32::MAX);
    write64(bar, EDU_DMA_SOURCE, src);
    write64(bar, EDU_DMA_DEST, dst);
    write64(bar, EDU_DMA_COUNT, count);
    write32(
        bar,
        EDU_DMA_CMD,
        DMA_CMD_START | DMA_CMD_IRQ | if reverse { DMA_CMD_DIR } else { 0 },
    );
    for _ in 0..100_000_000 {
        if reg32(bar, EDU_DMA_CMD) & DMA_CMD_START == 0 {
            break;
        }
        core::hint::spin_loop();
    }
    write32(bar, EDU_IRQ_ACK, u32::MAX);
}
fn page_words(frame: u64, value: u8) {
    unsafe { core::ptr::write_bytes(frame as *mut u8, value, crate::mm::PAGE_SIZE as usize) }
}

fn test_round_trip() -> Result<(), &'static str> {
    let (device, bar) = edu()?;
    let id = device_id(&device);
    let source = crate::mm::alloc_frame().ok_or("no source DMA frame")?;
    let dest = crate::mm::alloc_frame().ok_or("no destination DMA frame")?;
    page_words(source.start, 0x5a);
    page_words(dest.start, 0xa5);
    iommu::map_at(
        id,
        IOVA_SRC,
        source.start,
        crate::mm::PAGE_SIZE,
        DmaAttrs::read_write(),
    )?;
    iommu::map_at(
        id,
        IOVA_DST,
        dest.start,
        crate::mm::PAGE_SIZE,
        DmaAttrs::read_write(),
    )?;
    dma_start(bar, IOVA_SRC, EDU_DMA_BUFFER, 64, false);
    dma_start(bar, EDU_DMA_BUFFER, IOVA_DST, 64, true);
    let copied = unsafe { core::slice::from_raw_parts(dest.start as *const u8, 64) }
        .iter()
        .all(|&byte| byte == 0x5a);
    iommu::unmap(id, IOVA_SRC, crate::mm::PAGE_SIZE)?;
    iommu::unmap(id, IOVA_DST, crate::mm::PAGE_SIZE)?;
    if copied {
        Ok(())
    } else {
        Err("EDU DMA did not copy the mapped buffer")
    }
}

fn test_unmapped_fault() -> Result<(), &'static str> {
    let (device, bar) = edu()?;
    let id = device_id(&device);
    let source = crate::mm::alloc_frame().ok_or("no source DMA frame")?;
    let guard = crate::mm::alloc_frame().ok_or("no guard DMA frame")?;
    page_words(source.start, 0x3c);
    page_words(guard.start, 0x7e);
    iommu::map_at(
        id,
        IOVA_SRC,
        source.start,
        crate::mm::PAGE_SIZE,
        DmaAttrs::read_write(),
    )?;
    dma_start(bar, IOVA_SRC, EDU_DMA_BUFFER, 64, false);
    dma_start(bar, EDU_DMA_BUFFER, IOVA_BAD, 64, true);
    let fault = iommu::report_faults();
    let unchanged = unsafe { core::slice::from_raw_parts(guard.start as *const u8, 64) }
        .iter()
        .all(|&byte| byte == 0x7e);
    iommu::unmap(id, IOVA_SRC, crate::mm::PAGE_SIZE)?;
    if fault && unchanged {
        Ok(())
    } else {
        Err("unmapped EDU DMA was not faulted safely")
    }
}

fn run_iommu_all() -> (u32, u32, u32) {
    let (mut passed, mut failed, mut skipped) = (0, 0, 0);
    let name = "gpu.iommu_dmar_parsed";
    crate::kprintln!("[TEST:BEGIN] {}", name);
    if let Some(drhds) = crate::acpi::parse_dmar() {
        match drhds.as_slice() {
            [drhd] if drhd.register_base == EXPECTED_DRHD_BASE => {
                crate::kprintln!("[TEST:PASS] {} base=0x{:016x}", name, drhd.register_base);
                passed += 1;
            }
            _ => {
                crate::kprintln!("[TEST:FAIL] {} invalid_drhd_count={}", name, drhds.len());
                failed += 1;
            }
        }
    } else if let Some(ivhds) = crate::acpi::parse_ivrs() {
        match ivhds.as_slice() {
            [ivhd] if ivhd.register_base == EXPECTED_IVHD_BASE => {
                crate::kprintln!("[TEST:PASS] {} base=0x{:016x}", name, ivhd.register_base);
                passed += 1;
            }
            _ => {
                crate::kprintln!("[TEST:FAIL] {} invalid_ivhd_count={}", name, ivhds.len());
                failed += 1;
            }
        }
    } else {
        crate::kprintln!("[TEST:SKIP] {} reason=\"no IOMMU\"", name);
        skipped += 1;
    }
    for (name, test) in [
        (
            "gpu.iommu_dma_roundtrip",
            test_round_trip as fn() -> Result<(), &'static str>,
        ),
        ("gpu.iommu_dma_unmapped_fault", test_unmapped_fault),
    ] {
        crate::kprintln!("[TEST:BEGIN] {}", name);
        let result = test();
        match result {
            Ok(()) => {
                crate::kprintln!("[TEST:PASS] {}", name);
                passed += 1;
            }
            Err(reason) if !iommu::is_initialized() => {
                crate::kprintln!("[TEST:SKIP] {} reason=\"{}\"", name, reason);
                skipped += 1;
            }
            Err(reason) => {
                crate::kprintln!("[TEST:FAIL] {} {}", name, reason);
                failed += 1;
            }
        }
    }
    (passed, failed, skipped)
}

const EDU_VENDOR: u16 = 0x1234;
const EDU_DEVICE: u16 = 0x11E8;
const EDU_BAR0_SIZE: u64 = 1024 * 1024;
const EDU_REG0: u32 = 0x0100_00ED;
const PCI_TESTDEV_VENDOR: u16 = 0x1B36;
const PCI_TESTDEV_DEVICE: u16 = 0x0005;

fn find_device(devs: &[pci::PciDevice], vendor: u16, device: u16) -> Option<pci::PciDevice> {
    devs.iter()
        .copied()
        .find(|d| d.vendor == vendor && d.device == device)
}

fn skip_all(passed: u32, failed: u32, mut skipped: u32, reason: &str) -> (u32, u32, u32) {
    crate::kprintln!("[TEST:SKIP] gpu.pci_enumerate reason=\"{}\"", reason);
    skipped += 1;
    crate::kprintln!("[TEST:BEGIN] gpu.bar_map");
    crate::kprintln!("[TEST:SKIP] gpu.bar_map reason=\"{}\"", reason);
    skipped += 1;
    crate::kprintln!("[TEST:BEGIN] gpu.ecam_extended_config");
    crate::kprintln!("[TEST:SKIP] gpu.ecam_extended_config reason=\"{}\"", reason);
    skipped += 1;
    (passed, failed, skipped)
}

fn run_gpu12_all() -> (u32, u32, u32) {
    let mut passed = 0u32;
    let mut failed = 0u32;
    let mut skipped = 0u32;
    let devs = pci::list_devices();

    // gpu.pci_enumerate
    crate::kprintln!("[TEST:BEGIN] gpu.pci_enumerate");
    let edu = find_device(&devs, EDU_VENDOR, EDU_DEVICE);
    let testdev = find_device(&devs, PCI_TESTDEV_VENDOR, PCI_TESTDEV_DEVICE);
    if devs.is_empty() || devs.iter().any(|d| d.vendor == 0xFFFF) {
        crate::kprintln!("[TEST:FAIL] gpu.pci_enumerate reason=\"invalid PCI enumeration\"");
        failed += 1;
        crate::kprintln!("[TEST:BEGIN] gpu.bar_map");
        crate::kprintln!("[TEST:FAIL] gpu.bar_map reason=\"invalid PCI enumeration\"");
        failed += 1;
        crate::kprintln!("[TEST:BEGIN] gpu.ecam_extended_config");
        crate::kprintln!("[TEST:FAIL] gpu.ecam_extended_config reason=\"invalid PCI enumeration\"");
        failed += 1;
        return (passed, failed, skipped);
    }
    if edu.is_none() && testdev.is_none() {
        return skip_all(
            passed,
            failed,
            skipped,
            "gpu-sim devices not present on this profile",
        );
    }
    let Some(edu) = edu else {
        crate::kprintln!("[TEST:FAIL] gpu.pci_enumerate reason=\"missing edu 1234:11e8\"");
        failed += 1;
        crate::kprintln!("[TEST:BEGIN] gpu.bar_map");
        crate::kprintln!("[TEST:FAIL] gpu.bar_map reason=\"missing edu 1234:11e8\"");
        failed += 1;
        crate::kprintln!("[TEST:BEGIN] gpu.ecam_extended_config");
        crate::kprintln!("[TEST:FAIL] gpu.ecam_extended_config reason=\"missing edu 1234:11e8\"");
        failed += 1;
        return (passed, failed, skipped);
    };
    let Some(testdev) = testdev else {
        crate::kprintln!("[TEST:FAIL] gpu.pci_enumerate reason=\"missing pci-testdev 1b36:0005\"");
        failed += 1;
        crate::kprintln!("[TEST:BEGIN] gpu.bar_map");
        crate::kprintln!("[TEST:FAIL] gpu.bar_map reason=\"missing pci-testdev 1b36:0005\"");
        failed += 1;
        crate::kprintln!("[TEST:BEGIN] gpu.ecam_extended_config");
        crate::kprintln!(
            "[TEST:FAIL] gpu.ecam_extended_config reason=\"missing pci-testdev 1b36:0005\""
        );
        failed += 1;
        return (passed, failed, skipped);
    };

    let mut reason: Option<&'static str> = None;
    if edu.class_base != 0x00 || edu.class_sub != 0xFF {
        reason = Some("edu class mismatch");
    } else if testdev.class_base != 0x00 || testdev.class_sub != 0xFF {
        reason = Some("pci-testdev class mismatch");
    } else if edu.bars[0] == 0 || edu.bar_is_io[0] || edu.bar_sizes[0] != EDU_BAR0_SIZE {
        reason = Some("edu BAR0 mismatch");
    } else if testdev.bars[0] == 0
        || testdev.bar_is_io[0]
        || testdev.bar_sizes[0] != 4096
        || !testdev.bar_is_io[1]
        || testdev.bar_sizes[1] != 256
    {
        reason = Some("pci-testdev BAR mismatch");
    }
    match reason {
        None => {
            crate::kprintln!(
                "[TEST:PASS] gpu.pci_enumerate edu={:02x}:{:02x}.{} testdev={:02x}:{:02x}.{}",
                edu.bus,
                edu.dev,
                edu.func,
                testdev.bus,
                testdev.dev,
                testdev.func
            );
            passed += 1;
        }
        Some(reason) => {
            crate::kprintln!("[TEST:FAIL] gpu.pci_enumerate reason=\"{}\"", reason);
            failed += 1;
        }
    }

    // gpu.bar_map
    crate::kprintln!("[TEST:BEGIN] gpu.bar_map");
    if edu.bars[0] == 0 || edu.bar_is_io[0] || edu.bar_sizes[0] != EDU_BAR0_SIZE {
        crate::kprintln!("[TEST:FAIL] gpu.bar_map reason=\"edu BAR0 mismatch\"");
        failed += 1;
    } else {
        let bar_phys = edu.bars[0];
        let bar_size = edu.bar_sizes[0];
        let Some(vbase) = pci::map_bar(bar_phys, bar_size, false) else {
            crate::kprintln!("[TEST:FAIL] gpu.bar_map reason=\"UC map failed\"");
            failed += 1;
            // ecam test still runs below
            run_ecam_test(&devs, &mut passed, &mut failed, &mut skipped);
            return (passed, failed, skipped);
        };
        let cr3 = unsafe { crate::mm::vmm::read_cr3() };
        let uc_policy =
            crate::mm::vmm::walk(cr3, vbase).map(|m| crate::mm::audit::cache_policy(m.attrs));
        let uc_val = unsafe { core::ptr::read_volatile(vbase as *const u32) };
        if uc_val != EDU_REG0 {
            crate::kprintln!(
                "[TEST:FAIL] gpu.bar_map reason=\"edu reg0 UC mismatch\" got={:#x} expected={:#x}",
                uc_val,
                EDU_REG0
            );
            failed += 1;
        } else if !matches!(uc_policy, Some(crate::mm::audit::CachePolicy::Uncachable)) {
            crate::kprintln!("[TEST:FAIL] gpu.bar_map reason=\"UC PAT entry not UC\"");
            failed += 1;
        } else if pci::remap_bar(vbase, bar_phys, bar_size, true).is_none() {
            crate::kprintln!("[TEST:FAIL] gpu.bar_map reason=\"WC remap failed\"");
            failed += 1;
        } else {
            let wc_policy =
                crate::mm::vmm::walk(cr3, vbase).map(|m| crate::mm::audit::cache_policy(m.attrs));
            let wc_val = unsafe { core::ptr::read_volatile(vbase as *const u32) };
            let _ = pci::remap_bar(vbase, bar_phys, bar_size, false);
            if wc_val != EDU_REG0 {
                crate::kprintln!(
                    "[TEST:FAIL] gpu.bar_map reason=\"edu reg0 WC mismatch\" got={:#x} expected={:#x}",
                    wc_val, EDU_REG0
                );
                failed += 1;
            } else if !matches!(
                wc_policy,
                Some(crate::mm::audit::CachePolicy::WriteCombining)
            ) {
                crate::kprintln!("[TEST:FAIL] gpu.bar_map reason=\"WC PAT entry not WC\"");
                failed += 1;
            } else {
                crate::kprintln!(
                    "[TEST:PASS] gpu.bar_map edu_bar0={:#x} size={} uc={:#x} wc={:#x} pat_uc={:?} pat_wc={:?}",
                    bar_phys, bar_size, uc_val, wc_val, uc_policy, wc_policy
                );
                passed += 1;
            }
        }
    }

    run_ecam_test(&devs, &mut passed, &mut failed, &mut skipped);
    run_msix_units(&mut passed, &mut failed);
    run_msix_test(&devs, &mut passed, &mut failed, &mut skipped);
    run_amd_identify(&devs, &mut passed, &mut failed, &mut skipped);
    run_nvidia_identify(&devs, &mut passed, &mut failed, &mut skipped);
    run_nvidia_regs(&devs, &mut passed, &mut failed, &mut skipped);
    (passed, failed, skipped)
}

pub fn run_all() -> (u32, u32, u32) {
    let (mut passed, mut failed, mut skipped) = run_iommu_all();
    let (gpu_passed, gpu_failed, gpu_skipped) = run_gpu12_all();
    passed += gpu_passed;
    failed += gpu_failed;
    skipped += gpu_skipped;
    (passed, failed, skipped)
}

fn run_msix_test(devs: &[pci::PciDevice], passed: &mut u32, failed: &mut u32, _skipped: &mut u32) {
    crate::kprintln!("[TEST:BEGIN] gpu.msix_enable");
    // Every gate machine exposes a virtio-blk; a missing MSI-X capability is a
    // failure here, not a skip, so the routing evidence cannot silently vanish.
    // Prefer the virtio-blk the gate machines expose; q35 profiles also put an
    // MSI-X e1000e first, which must not hide the GPU-3 target device.
    let mut test_dev = None;
    let mut cap = None;
    let mut fallback = None;
    for d in devs {
        if let Some(c) = msix::parse_msix_cap(d.bus, d.dev, d.func) {
            if d.vendor == 0x1AF4 && d.device == 0x1001 {
                test_dev = Some(*d);
                cap = Some(c);
                break;
            }
            if fallback.is_none() {
                fallback = Some((*d, c));
            }
        }
    }
    if test_dev.is_none() {
        if let Some((d, c)) = fallback {
            test_dev = Some(d);
            cap = Some(c);
        }
    }
    let Some(dev) = test_dev else {
        crate::kprintln!("[TEST:FAIL] gpu.msix_enable reason=\"no device has MSI-X capability\"");
        *failed += 1;
        return;
    };
    let cap = cap.unwrap();

    // This check runs before the multicore battery turns AP scheduling on, so
    // it cannot install an RT mask (proc refuses a CPU that is not
    // scheduling). RT exclusion is asserted by `gpu.msix_delivery`, which runs
    // later under a live mask; here the routing/table evidence is the point.
    let online = crate::arch::x86_64::smp::online_mask();
    let Some(block) = msix::msix_enable(&dev, msix_noop_handler) else {
        crate::kprintln!("[TEST:FAIL] gpu.msix_enable reason=\"msix_enable returned None\"");
        *failed += 1;
        return;
    };
    // Message Control read back: Enable is bit 15 on an MSI-X capability. It
    // used to be written as bit 0, which lands in the read-only table-size
    // field, so the function was never enabled and no MSI-X ever arrived.
    if !msix::msix_enabled(&dev) {
        crate::kprintln!(
            "[TEST:FAIL] gpu.msix_enable reason=\"Message Control Enable (bit 15) not set after msix_enable\""
        );
        *failed += 1;
        msix::msix_disable(&dev, &block);
        return;
    }
    let vs = &block.vectors;
    let expected = cap.table_size.min(msix::MSIX_MAX_VECTORS as u16) as usize;

    let mut bad: Option<&'static str> = None;
    let mut targets_ap = false;
    let mut rows = 0usize;
    for v in vs {
        rows += 1;
        if v.target_cpu != 0 {
            targets_ap = true;
        }
        let cpu_online = v.target_cpu < 32 && (online & (1u32 << v.target_cpu)) != 0;
        let apic_id = crate::percpu::cpu_slot(v.target_cpu).apic_id as u32;
        let want_addr = 0xFEE0_0000u32 | ((apic_id & 0xFF) << 12);
        crate::kprintln!(
            "msix: vector=0x{:x} cpu={} addr=0x{:08x} data=0x{:x} online={}",
            v.vector,
            v.target_cpu,
            v.addr_lo,
            v.data,
            cpu_online
        );
        if v.entry_index as usize + 1 != rows {
            bad = Some("table entry index is not the allocation order");
        } else if !cpu_online {
            bad = Some("vector routed to an offline CPU");
        } else if v.addr_lo != want_addr || v.data != v.vector as u32 {
            bad = Some("programmed table entry does not match the target CPU/vector");
        } else if v.vector < 0x50 || v.vector > 0x7F {
            bad = Some("vector outside the reserved 0x50..0x7f range");
        }
    }
    if vs.is_empty() || vs.len() != expected {
        bad = Some("vector count mismatch");
    } else if bad.is_none() && (online & !1) != 0 && !targets_ap {
        bad = Some("no vector targets an application processor");
    }

    if let Some(reason) = bad {
        if reason == "vector count mismatch" {
            crate::kprintln!(
                "[TEST:FAIL] gpu.msix_enable reason=\"{}\" got={} want={}",
                reason,
                vs.len(),
                expected
            );
        } else {
            crate::kprintln!("[TEST:FAIL] gpu.msix_enable reason=\"{}\"", reason);
        }
        *failed += 1;
        msix::msix_disable(&dev, &block);
        return;
    }

    crate::kprintln!(
        "[TEST:PASS] gpu.msix_enable dev={:02x}:{:02x}.{} id={:04x}:{:04x} vectors={} first=0x{:x} cap_offset=0x{:x} table_size={} online=0x{:x}",
        dev.bus, dev.dev, dev.func, dev.vendor, dev.device,
        vs.len(), vs[0].vector, cap.cap_offset, cap.table_size, online
    );
    *passed += 1;
    msix::msix_disable(&dev, &block);
}

/// Unit-level checks for the MSI-X support code (bitmap width, allocation,
/// RT-excluding target selection, page-aligned table layout, cap bounds).
fn run_msix_units(passed: &mut u32, failed: &mut u32) {
    crate::kprintln!("[TEST:BEGIN] gpu.msix_units");
    match msix::selftest() {
        Ok(()) => {
            crate::kprintln!(
                "[TEST:PASS] gpu.msix_units bitmap=u64 alloc=32+48 targets=non-rt layout=page-aligned caps=bounded"
            );
            *passed += 1;
        }
        Err(reason) => {
            crate::kprintln!("[TEST:FAIL] gpu.msix_units reason=\"{}\"", reason);
            *failed += 1;
        }
    }
}

/// GPU-7 step 1+2: identify an AMD Raphael iGPU and validate its register
/// windows.
///
/// The gate machines have no AMD GPU, so this SKIPs cleanly when none is
/// present: it scans the enumerated functions for the Raphael id and only ever
/// reads config space of an exact `1002:164e` match. No non-AMD device is
/// touched, and no BAR is mapped or read unless identify() has already
/// accepted the layout. On real hardware (meow) the test maps BAR0 UC and
/// BAR2 WC and reads the version registers.
fn run_amd_identify(
    devs: &[pci::PciDevice],
    passed: &mut u32,
    failed: &mut u32,
    skipped: &mut u32,
) {
    use crate::gpu_amd_identify as amd;

    crate::kprintln!("[TEST:BEGIN] gpu.amd_identify");
    let amd_devs: alloc::vec::Vec<&pci::PciDevice> = devs
        .iter()
        .filter(|d| d.vendor == amd::AMD_VENDOR)
        .collect();
    if amd_devs.is_empty() {
        crate::kprintln!("[TEST:SKIP] gpu.amd_identify reason=\"no AMD device on this machine\"");
        *skipped += 1;
        return;
    }
    // Report every AMD function so a wrong-device match is visible, then only
    // proceed for the exact Raphael id.
    for d in &amd_devs {
        crate::kprintln!(
            "amd: {:02x}:{:02x}.{} id={:04x}:{:04x} rev={:#04x} class={:02x}{:02x}",
            d.bus,
            d.dev,
            d.func,
            d.vendor,
            d.device,
            d.revision,
            d.class_base,
            d.class_sub
        );
    }
    let Some(dev) = devs
        .iter()
        .find(|d| amd::classify(d.vendor, d.device) == amd::AmdKind::Raphael)
    else {
        crate::kprintln!(
            "[TEST:SKIP] gpu.amd_identify reason=\"AMD devices present but none is the Raphael 1002:164e\""
        );
        *skipped += 1;
        return;
    };

    let facts = amd::PciFacts {
        vendor: dev.vendor,
        device: dev.device,
        revision: dev.revision,
        class_base: dev.class_base,
        class_sub: dev.class_sub,
        bars: dev.bars,
        bar_sizes: dev.bar_sizes,
        bar_is_io: dev.bar_is_io,
    };
    let windows = match amd::identify(&facts) {
        Ok(w) => w,
        Err(e) => {
            crate::kprintln!(
                "[TEST:FAIL] gpu.amd_identify reason=\"identify refused the Raphael layout\" err={:?}",
                e
            );
            *failed += 1;
            return;
        }
    };
    crate::kprintln!(
        "amd: raphael {:02x}:{:02x}.{} rev={:#04x} regs=0x{:x}/{}MiB doorbell=0x{:x}/{}MiB",
        dev.bus,
        dev.dev,
        dev.func,
        facts.revision,
        windows.regs_phys,
        windows.regs_bytes >> 20,
        windows.doorbell_phys,
        windows.doorbell_bytes >> 20
    );

    // Step 2: map the register window UC and the doorbell aperture WC, then
    // read the version registers. Mapping is read-only here: no register is
    // written, so a real card is left exactly as it was found.
    let Some(regs_va) = pci::map_bar(windows.regs_phys, windows.regs_bytes, false) else {
        crate::kprintln!("[TEST:FAIL] gpu.amd_identify reason=\"register BAR0 UC map failed\"");
        *failed += 1;
        return;
    };
    let Some(doorbell_va) = pci::map_bar(windows.doorbell_phys, windows.doorbell_bytes, true)
    else {
        crate::kprintln!("[TEST:FAIL] gpu.amd_identify reason=\"doorbell BAR2 WC map failed\"");
        pci::unmap_bar(regs_va, windows.regs_bytes);
        *failed += 1;
        return;
    };

    // Version-register reads. `mmGC_VERSION` classifies the family before the
    // discovery table (step 3) is trusted; `mmGRBM_STATUS` is a read-only status
    // word. Both are plain reads through the UC window.
    let gc_raw = reg32(regs_va, amd::regs::GC_VERSION);
    let grbm = reg32(regs_va, amd::regs::GRBM_STATUS);
    let gc = amd::decode_gc_version_reg(gc_raw);
    let target = amd::gc_version_reg_to_target(gc);
    crate::kprintln!(
        "amd: mmGC_VERSION={:#010x} major={} minor={} rev={} gfx_target_version={} supported={} mmGRBM_STATUS={:#010x}",
        gc_raw,
        gc.major,
        gc.minor,
        gc.revision,
        target,
        amd::is_supported_gc(target),
        grbm
    );

    pci::unmap_bar(doorbell_va, windows.doorbell_bytes);
    pci::unmap_bar(regs_va, windows.regs_bytes);

    if !amd::is_supported_gc(target) {
        crate::kprintln!(
            "[TEST:FAIL] gpu.amd_identify reason=\"unsupported GC family\" gfx_target_version={}",
            target
        );
        *failed += 1;
        return;
    }

    crate::kprintln!(
        "[TEST:PASS] gpu.amd_identify bdf={:02x}:{:02x}.{} rev={:#04x} gc={}.{}.{} gfx_target_version={} regs_uc=0x{:x} doorbell_wc=0x{:x}",
        dev.bus,
        dev.dev,
        dev.func,
        facts.revision,
        gc.major,
        gc.minor,
        gc.revision,
        target,
        windows.regs_phys,
        windows.doorbell_phys
    );
    *passed += 1;
}

/// Real-interrupt delivery check, run after the multicore battery has turned
/// AP scheduling on so a genuine RT mask can be installed.
///
/// The MSI-X table check above only proves what was programmed. This proves a
/// device interrupt is actually delivered: the EDU device raises its MSI, the
/// reserved-vector handler records the CPU and TSC it ran on, and the test
/// asserts that CPU is online and outside the RT-isolated mask. The MSI-X
/// table is re-armed under the same mask and its routing re-measured, then
/// disabled again so the block driver's polling path is left untouched.
pub fn run_msix_delivery() -> (u32, u32, u32) {
    // EDU's write-only IRQ raise/ack registers (`hw/misc/edu.c`): writing 0x60
    // ORs the status bits and raises the line/MSI, 0x64 clears them. 0x24 is
    // the read-only status register and writing it raises nothing.
    const EDU_REG_IRQ_RAISE: u64 = 0x60;
    const EDU_REG_IRQ_ACK: u64 = 0x64;
    const DELIVERY_VECTOR_LIMIT: u8 = 0x7F;

    crate::kprintln!("[TEST:BEGIN] gpu.msix_delivery");
    let devs = pci::list_devices();
    let gpu_profile = devs
        .iter()
        .any(|d| d.vendor == 0x1B36 && d.device == 0x0005);
    let online = crate::arch::x86_64::smp::online_mask();
    if online.count_ones() < 2 {
        crate::kprintln!("[TEST:SKIP] gpu.msix_delivery reason=\"needs >= 2 online cpus\"");
        return (0, 0, 1);
    }
    let Some(edu) = devs
        .iter()
        .find(|d| d.vendor == 0x1234 && d.device == 0x11E8 && d.bars[0] != 0 && !d.bar_is_io[0])
        .copied()
    else {
        if gpu_profile {
            crate::kprintln!("[TEST:FAIL] gpu.msix_delivery reason=\"edu device missing\"");
            return (0, 1, 0);
        }
        crate::kprintln!("[TEST:SKIP] gpu.msix_delivery reason=\"no edu device on this profile\"");
        return (0, 0, 1);
    };
    let Some(blk) = devs
        .iter()
        .find(|d| {
            d.vendor == 0x1AF4
                && d.device == 0x1001
                && msix::parse_msix_cap(d.bus, d.dev, d.func).is_some()
        })
        .copied()
    else {
        if gpu_profile {
            crate::kprintln!("[TEST:FAIL] gpu.msix_delivery reason=\"no virtio-blk with MSI-X\"");
            return (0, 1, 0);
        }
        crate::kprintln!(
            "[TEST:SKIP] gpu.msix_delivery reason=\"no MSI-X virtio-blk on this profile\""
        );
        return (0, 0, 1);
    };
    let blk_cap = msix::parse_msix_cap(blk.bus, blk.dev, blk.func).unwrap();

    // A real mask: this runs after `multicore.ap_schedulers_start`, so cpu1 is
    // scheduling and proc accepts it as the isolated RT core.
    let iso_bit = 1u32 << 1;
    if !crate::proc::set_rt_isolated_cpus(iso_bit) {
        crate::kprintln!("[TEST:FAIL] gpu.msix_delivery reason=\"could not install the RT mask\"");
        return (0, 1, 0);
    }
    let rt_mask = crate::proc::rt_isolated_cpus();

    let mut failure: Option<&'static str> = None;
    let mut blk_vectors = 0usize;
    let mut delivery_vector = 0u8;
    let mut target_cpu = usize::MAX;
    let mut msi_cap = None;
    let mut bar_va = None;
    let mut handler_cpu = usize::MAX;
    let mut handler_vector = 0u32;
    let mut latency_ticks = 0u64;
    let mut hits = 0u32;

    // 1. MSI-X routing under the live mask.
    let blk_block = msix::msix_enable(&blk, msix_noop_handler);
    if let Some(block) = blk_block.as_ref() {
        blk_vectors = block.vectors.len();
        let expected = blk_cap.table_size.min(msix::MSIX_MAX_VECTORS as u16) as usize;
        if block.vectors.is_empty() || block.vectors.len() != expected {
            failure = Some("MSI-X vector count mismatch under the RT mask");
        } else {
            for v in &block.vectors {
                let cpu_online = v.target_cpu < crate::percpu::MAX_CPUS
                    && (online & (1u32 << v.target_cpu)) != 0;
                let cpu_non_rt = v.target_cpu < 32 && (rt_mask & (1u32 << v.target_cpu)) == 0;
                let apic_id = crate::percpu::cpu_slot(v.target_cpu).apic_id as u32;
                let want_addr = 0xFEE0_0000u32 | ((apic_id & 0xFF) << 12);
                crate::kprintln!(
                    "msix: rt_vector=0x{:x} cpu={} addr=0x{:08x} data=0x{:x} online={} non_rt={}",
                    v.vector,
                    v.target_cpu,
                    v.addr_lo,
                    v.data,
                    cpu_online,
                    cpu_non_rt
                );
                if !cpu_online || !cpu_non_rt {
                    failure = Some("MSI-X vector targeted an offline or RT-isolated CPU");
                } else if v.addr_lo != want_addr || v.data != v.vector as u32 {
                    failure = Some("MSI-X table entry does not match the target CPU/vector");
                }
            }
        }
    } else {
        failure = Some("MSI-X re-enable under the RT mask failed");
    }

    // 2. Pick a reserved vector the MSI-X table did not use, and a non-RT AP.
    if failure.is_none() {
        let mut candidate = DELIVERY_VECTOR_LIMIT;
        loop {
            if candidate < 0x50 {
                failure = Some("no free reserved vector for the delivery check");
                break;
            }
            let used = blk_block
                .as_ref()
                .is_some_and(|block| block.vectors.iter().any(|v| v.vector == candidate));
            if !used {
                delivery_vector = candidate;
                break;
            }
            candidate -= 1;
        }
    }
    if failure.is_none() {
        target_cpu = (1..crate::percpu::MAX_CPUS)
            .find(|&c| (online & (1u32 << c)) != 0 && (rt_mask & (1u32 << c)) == 0)
            .unwrap_or(0);
        if (online & (1u32 << target_cpu)) == 0 {
            failure = Some("no online non-RT CPU to target");
        }
    }

    // 3. Program the EDU's MSI at that CPU/vector and raise its interrupt.
    if failure.is_none() {
        bar_va = pci::map_bar(edu.bars[0], crate::mm::PAGE_SIZE, false);
        if bar_va.is_none() {
            failure = Some("edu BAR0 map failed");
        }
    }
    if failure.is_none() {
        match msix::msi_enable(&edu, delivery_vector, target_cpu, msix_delivery_handler) {
            Some(cap) => msi_cap = Some(cap),
            None => failure = Some("edu MSI enable failed"),
        }
    }
    if failure.is_none() {
        MSIX_DELIVERY_HITS.store(0, Ordering::SeqCst);
        MSIX_DELIVERY_CPU.store(usize::MAX, Ordering::SeqCst);
        MSIX_DELIVERY_TSC.store(0, Ordering::SeqCst);
        MSIX_DELIVERY_VECTOR.store(0, Ordering::SeqCst);
        let bar = bar_va.unwrap();
        let t0 = crate::arch::x86_64::apic::rdtsc();
        write32(bar, EDU_REG_IRQ_RAISE, 1);
        let timeout = crate::arch::x86_64::apic::tsc_hz().max(1) / 5; // 200 ms
        while MSIX_DELIVERY_HITS.load(Ordering::SeqCst) == 0
            && crate::arch::x86_64::apic::rdtsc().wrapping_sub(t0) < timeout
        {
            core::hint::spin_loop();
        }
        hits = MSIX_DELIVERY_HITS.load(Ordering::SeqCst);
        handler_cpu = MSIX_DELIVERY_CPU.load(Ordering::SeqCst);
        handler_vector = MSIX_DELIVERY_VECTOR.load(Ordering::SeqCst);
        let t1 = MSIX_DELIVERY_TSC.load(Ordering::SeqCst);
        latency_ticks = t1.saturating_sub(t0);
        write32(bar, EDU_REG_IRQ_ACK, 0xFFFF_FFFF);

        if hits == 0 {
            failure = Some("device interrupt was not delivered");
        } else if handler_vector != delivery_vector as u32 {
            failure = Some("handler ran for a different vector than the MSI data");
        } else if handler_cpu != target_cpu {
            failure = Some("handler ran on a different CPU than the MSI target");
        } else if handler_cpu >= crate::percpu::MAX_CPUS || (online & (1u32 << handler_cpu)) == 0 {
            failure = Some("handler ran on an offline CPU");
        } else if (rt_mask & (1u32 << handler_cpu)) != 0 {
            failure = Some("handler ran on the RT-isolated CPU");
        }
    }

    // 4. Put both devices back: EDU MSI off, virtio-blk MSI-X off and re-read.
    if let Some(cap) = msi_cap.as_ref() {
        msix::msi_disable(&edu, cap);
    }
    if let Some(block) = blk_block.as_ref() {
        msix::msix_disable(&blk, block);
    }
    let msix_off = !msix::msix_enabled(&blk);
    let _ = crate::proc::set_rt_isolated_cpus(0);

    let hz = crate::arch::x86_64::apic::tsc_hz();
    let latency_us = if hz > 0 {
        latency_ticks.saturating_mul(1_000_000) / hz
    } else {
        0
    };
    if failure.is_none() && !msix_off {
        failure = Some("MSI-X stayed enabled after the test");
    }

    if let Some(reason) = failure {
        crate::kprintln!(
            "gpu: msix_delivery: trigger=edu-msi vector=0x{:x} handler_vector=0x{:x} target_cpu={} handler_cpu={} hits={} latency_us={} rt_isolated=0x{:x} msix_disabled={}",
            delivery_vector, handler_vector, target_cpu, handler_cpu, hits, latency_us, rt_mask, msix_off
        );
        crate::kprintln!("[TEST:FAIL] gpu.msix_delivery reason=\"{}\"", reason);
        return (0, 1, 0);
    }

    crate::kprintln!(
        "[TEST:PASS] gpu.msix_delivery trigger=edu-msi vector=0x{:x} handler_vector=0x{:x} target_cpu={} handler_cpu={} hits={} latency_us={} rt_isolated=0x{:x} online=0x{:x} blk_vectors={} msix_disabled={}",
        delivery_vector,
        handler_vector,
        target_cpu,
        handler_cpu,
        hits,
        latency_us,
        rt_mask,
        online,
        blk_vectors,
        msix_off
    );
    (1, 0, 0)
}
fn run_ecam_test(devs: &[pci::PciDevice], passed: &mut u32, failed: &mut u32, skipped: &mut u32) {
    crate::kprintln!("[TEST:BEGIN] gpu.ecam_extended_config");
    let Some(region) = crate::acpi::mcfg_region() else {
        crate::kprintln!("[TEST:SKIP] gpu.ecam_extended_config reason=\"no MCFG/ECAM\"");
        *skipped += 1;
        return;
    };
    for d in devs {
        if (d.bus as u8) < region.start_bus || (d.bus as u8) > region.end_bus {
            continue;
        }
        let hdr = pci::read_config_u32(d.bus as u32, d.dev as u32, d.func as u32, 0x100);
        if hdr != 0 && hdr != 0xFFFF_FFFF {
            let cap_id = hdr & 0xFFFF;
            let next = ((hdr >> 20) & 0xFFF) as u16;
            if cap_id == 0 || cap_id == 0xFFFF {
                crate::kprintln!(
                    "[TEST:FAIL] gpu.ecam_extended_config reason=\"invalid ext cap header\" hdr={:#x}",
                    hdr
                );
                *failed += 1;
            } else {
                crate::kprintln!(
                    "[TEST:PASS] gpu.ecam_extended_config bdf={:02x}:{:02x}.{} off=0x100 hdr={:#x} cap_id={:#x} next={:#x}",
                    d.bus, d.dev, d.func, hdr, cap_id, next
                );
                *passed += 1;
            }
            return;
        }
    }
    crate::kprintln!(
        "[TEST:SKIP] gpu.ecam_extended_config reason=\"no PCIe extended capability found\""
    );
    *skipped += 1;
}

/// GPU-9 step 1: identify an NVIDIA GA102 and validate its measured BAR layout.
///
/// The gate machines have no NVIDIA card, so this SKIPs cleanly when none is
/// present: it scans the enumerated functions for the NVIDIA vendor id and only
/// ever reads config space of an exact `10de:2204` / `10de:2203` match. No
/// non-NVIDIA device is touched, and no BAR is mapped unless identify() has
/// already accepted the layout. On real hardware (meow) the test maps BAR0 UC and
/// reads the GSP falcon registers; it never writes one, so the card is left
/// exactly as it was found.
fn run_nvidia_identify(
    devs: &[pci::PciDevice],
    passed: &mut u32,
    failed: &mut u32,
    skipped: &mut u32,
) {
    use crate::gpu_nvidia::identify as nv;

    crate::kprintln!("[TEST:BEGIN] gpu.nvidia_identify");
    let nv_devs: alloc::vec::Vec<&pci::PciDevice> = devs
        .iter()
        .filter(|d| d.vendor == nv::NVIDIA_VENDOR)
        .collect();
    if nv_devs.is_empty() {
        crate::kprintln!(
            "[TEST:SKIP] gpu.nvidia_identify reason=\"no NVIDIA device on this machine\""
        );
        *skipped += 1;
        return;
    }
    // Report every NVIDIA function so a wrong-device match is visible, then only
    // proceed for an exact GA102 id.
    for d in &nv_devs {
        crate::kprintln!(
            "nvidia: {:02x}:{:02x}.{} id={:04x}:{:04x} rev={:#04x} class={:02x}{:02x}",
            d.bus,
            d.dev,
            d.func,
            d.vendor,
            d.device,
            d.revision,
            d.class_base,
            d.class_sub
        );
    }
    let Some(dev) = devs
        .iter()
        .find(|d| nv::classify(d.vendor, d.device) == nv::NvidiaKind::Ga102)
    else {
        crate::kprintln!(
            "[TEST:SKIP] gpu.nvidia_identify reason=\"NVIDIA devices present but none is a GA102 (10de:2204 / 10de:2203)\""
        );
        *skipped += 1;
        return;
    };

    let facts = nv::PciFacts {
        vendor: dev.vendor,
        device: dev.device,
        revision: dev.revision,
        class_base: dev.class_base,
        class_sub: dev.class_sub,
        bars: dev.bars,
        bar_sizes: dev.bar_sizes,
        bar_is_io: dev.bar_is_io,
        bar_is_64: dev.bar_is_64,
        bar_prefetch: dev.bar_prefetch,
    };
    let layout = match nv::identify(&facts) {
        Ok(l) => l,
        Err(e) => {
            crate::kprintln!(
                "[TEST:FAIL] gpu.nvidia_identify reason=\"identify refused the GA102 layout\" err={:?} why=\"{}\"",
                e,
                e.reason()
            );
            *failed += 1;
            return;
        }
    };
    crate::kprintln!(
        "nvidia: ga102 {:02x}:{:02x}.{} rev={:#04x} regs=0x{:x}/{}MiB fb=0x{:x}/{}GiB bar3=0x{:x}/{}MiB",
        dev.bus,
        dev.dev,
        dev.func,
        facts.revision,
        layout.regs_phys,
        layout.regs_bytes >> 20,
        layout.fb_phys,
        layout.fb_bytes >> 30,
        layout.second_mmio_phys,
        layout.second_mmio_bytes >> 20
    );

    // The BAR1 guard: 32 GiB against a 1 GiB MMIO_VA_LIMIT, so a full
    // framebuffer map is refused and only the WPR2 sub-range is map-sized.
    if nv::fb_map_is_safe(layout.fb_bytes) {
        crate::kprintln!(
            "[TEST:FAIL] gpu.nvidia_identify reason=\"BAR1 map guard would allow a full {}GiB map\"",
            layout.fb_bytes >> 30
        );
        *failed += 1;
        return;
    }

    // Map only the register window (BAR0, 16 MiB, UC) and read the GSP falcon
    // registers. Reads only: no register is written, so a real card is left
    // exactly as found.
    let Some(regs_va) = pci::map_bar(layout.regs_phys, layout.regs_bytes, false) else {
        crate::kprintln!("[TEST:FAIL] gpu.nvidia_identify reason=\"register BAR0 UC map failed\"");
        *failed += 1;
        return;
    };
    let mailbox0 = reg32(regs_va, nv::regs::FALCON_MAILBOX0);
    let mailbox1 = reg32(regs_va, nv::regs::FALCON_MAILBOX1);
    let engine = reg32(regs_va, nv::regs::FALCON_ENGINE);
    let queue_head0 = reg32(regs_va, nv::regs::queue_head(0));
    let in_reset = engine & nv::regs::FALCON_ENGINE_RESET != 0;
    crate::kprintln!(
        "nvidia: PGSP mailbox0={:#010x} mailbox1={:#010x} engine={:#010x} reset={} queue_head0={:#010x}",
        mailbox0,
        mailbox1,
        engine,
        in_reset,
        queue_head0
    );
    pci::unmap_bar(regs_va, layout.regs_bytes);

    crate::kprintln!(
        "[TEST:PASS] gpu.nvidia_identify bdf={:02x}:{:02x}.{} id={:04x}:{:04x} rev={:#04x} regs_uc=0x{:x}/{}MiB fb=0x{:x}/{}GiB gsp_reset={}",
        dev.bus,
        dev.dev,
        dev.func,
        facts.vendor,
        facts.device,
        facts.revision,
        layout.regs_phys,
        layout.regs_bytes >> 20,
        layout.fb_phys,
        layout.fb_bytes >> 30,
        in_reset
    );
    *passed += 1;
}

/// GPU-9 step 2: map the BAR0 UC register window and exercise the BAR1
/// sub-range VA-window guard.
///
/// SKIPs cleanly when there is no GA102, exactly like `gpu.nvidia_identify`: it
/// reuses the same classify/identify path, so no non-NVIDIA device is touched and
/// no BAR is mapped unless identify() has already accepted the layout. **Reads
/// only**: it maps BAR0 UC and reads the GSP falcon registers, then maps one
/// 64 KiB BAR1 sub-range and reads a single word. No register is written, so a
/// real card is left exactly as it was found.
///
/// The guard is the point: BAR1 is 32 GiB against a 1 GiB `MMIO_VA_LIMIT`, so the
/// test asserts the guard refuses the full framebuffer and names the exact byte
/// limit, then maps a sub-range that does fit.
fn run_nvidia_regs(devs: &[pci::PciDevice], passed: &mut u32, failed: &mut u32, skipped: &mut u32) {
    use crate::gpu_nvidia::identify as nv;
    use crate::gpu_nvidia::regwin;

    crate::kprintln!("[TEST:BEGIN] gpu.nvidia_regs");
    if !devs.iter().any(|d| d.vendor == nv::NVIDIA_VENDOR) {
        crate::kprintln!("[TEST:SKIP] gpu.nvidia_regs reason=\"no NVIDIA device on this machine\"");
        *skipped += 1;
        return;
    }
    let Some(dev) = devs
        .iter()
        .find(|d| nv::classify(d.vendor, d.device) == nv::NvidiaKind::Ga102)
    else {
        crate::kprintln!(
            "[TEST:SKIP] gpu.nvidia_regs reason=\"NVIDIA devices present but none is a GA102\""
        );
        *skipped += 1;
        return;
    };
    let facts = nv::PciFacts {
        vendor: dev.vendor,
        device: dev.device,
        revision: dev.revision,
        class_base: dev.class_base,
        class_sub: dev.class_sub,
        bars: dev.bars,
        bar_sizes: dev.bar_sizes,
        bar_is_io: dev.bar_is_io,
        bar_is_64: dev.bar_is_64,
        bar_prefetch: dev.bar_prefetch,
    };
    let layout = match nv::identify(&facts) {
        Ok(l) => l,
        Err(e) => {
            crate::kprintln!(
                "[TEST:FAIL] gpu.nvidia_regs reason=\"identify refused the GA102 layout\" err={:?}",
                e
            );
            *failed += 1;
            return;
        }
    };

    // The guard, before anything is mapped: a fresh window must refuse the full
    // 32 GiB framebuffer and name the exact limit that would have fitted.
    let full = regwin::check_bar_subrange(&layout, true, 0, layout.fb_bytes, regwin::MMIO_VA_BASE);
    if full.is_allowed() {
        crate::kprintln!(
            "[TEST:FAIL] gpu.nvidia_regs reason=\"BAR1 guard allowed a full {}GiB map\"",
            layout.fb_bytes >> 30
        );
        *failed += 1;
        return;
    }
    crate::kprintln!(
        "nvidia: bar1_guard full_fb={}GiB refused why=\"{}\" limit={}MiB rounded={}MiB",
        layout.fb_bytes >> 30,
        full.error.map(|e| e.reason()).unwrap_or("none"),
        full.limit_mib(),
        full.rounded_bytes >> 20
    );
    if full.error != Some(regwin::MapError::ExceedsWindow) {
        crate::kprintln!(
            "[TEST:FAIL] gpu.nvidia_regs reason=\"BAR1 guard refused for the wrong reason\" err={:?}",
            full.error
        );
        *failed += 1;
        return;
    }

    // BAR0: the 16 MiB UC register window.
    let Some(regs_va) = pci::map_bar(layout.regs_phys, layout.regs_bytes, false) else {
        crate::kprintln!("[TEST:FAIL] gpu.nvidia_regs reason=\"BAR0 UC map failed\"");
        *failed += 1;
        return;
    };
    let mailbox0 = reg32(regs_va, nv::regs::FALCON_MAILBOX0);
    let engine = reg32(regs_va, nv::regs::FALCON_ENGINE);
    let queue_head0 = reg32(regs_va, nv::regs::queue_head(0));
    let fbif = reg32(regs_va, nv::regs::FBIF_BASE);
    let in_reset = engine & nv::regs::FALCON_ENGINE_RESET != 0;
    crate::kprintln!(
        "nvidia: bar0_uc=0x{:x}/{}MiB mailbox0={:#010x} engine={:#010x} reset={} queue_head0={:#010x} fbif={:#010x}",
        layout.regs_phys,
        layout.regs_bytes >> 20,
        mailbox0,
        engine,
        in_reset,
        queue_head0,
        fbif
    );

    // BAR1: one 64 KiB sub-range, guarded, read once. This proves the sub-range
    // path end to end without mapping anything like the whole framebuffer.
    const SUBRANGE_BYTES: u64 = 64 * 1024;
    let sub = regwin::check_bar_subrange(
        &layout,
        true,
        0,
        SUBRANGE_BYTES,
        regwin::MMIO_VA_BASE + layout.regs_bytes,
    );
    if !sub.is_allowed() {
        crate::kprintln!(
            "[TEST:FAIL] gpu.nvidia_regs reason=\"BAR1 sub-range guard refused a {}KiB map\" err={:?} limit={}MiB",
            SUBRANGE_BYTES >> 10,
            sub.error,
            sub.limit_mib()
        );
        pci::unmap_bar(regs_va, layout.regs_bytes);
        *failed += 1;
        return;
    }
    let Some(fb_va) = pci::map_bar(layout.fb_phys, SUBRANGE_BYTES, false) else {
        crate::kprintln!("[TEST:FAIL] gpu.nvidia_regs reason=\"BAR1 sub-range map failed\"");
        pci::unmap_bar(regs_va, layout.regs_bytes);
        *failed += 1;
        return;
    };
    // One read-only word out of the framebuffer window.
    let fb_word = reg32(fb_va, 0);
    crate::kprintln!(
        "nvidia: bar1_subrange=0x{:x}/{}KiB word0={:#010x} limit_after_bar0={}MiB",
        layout.fb_phys,
        SUBRANGE_BYTES >> 10,
        fb_word,
        sub.limit_mib()
    );
    pci::unmap_bar(fb_va, SUBRANGE_BYTES);
    pci::unmap_bar(regs_va, layout.regs_bytes);

    crate::kprintln!(
        "[TEST:PASS] gpu.nvidia_regs bdf={:02x}:{:02x}.{} id={:04x}:{:04x} bar0_uc=0x{:x}/{}MiB bar1_guard=refused-full-{}-GiB limit={}MiB bar1_subrange={}KiB gsp_reset={}",
        dev.bus,
        dev.dev,
        dev.func,
        dev.vendor,
        dev.device,
        layout.regs_phys,
        layout.regs_bytes >> 20,
        layout.fb_bytes >> 30,
        full.limit_mib(),
        SUBRANGE_BYTES >> 10,
        in_reset
    );
    *passed += 1;
}

// ── GPU-9 steps 4/5/6/10: the NVIDIA GSP QEMU stand-in ──────────────────────
//
// The stand-in (`tools/nv-gsp-standin/`) is our own QEMU device, not a card:
// BAR0 carries the real NV_PGSP offsets and BAR1 is a stand-in-only control
// window (`gpu_nvidia::standin`). These two tests drive the kernel's own msgq,
// framing, RPC-chain and event decode against a device that really DMAs, so
// they need the stand-in. The SKIP rule is deliberately narrow: the only SKIP is
// "no 1b36:0016 on this machine". Once the device is present every path
// asserts, so a broken device FAILS instead of skipping.

use crate::gpu_nvidia::identify as nv;
use crate::gpu_nvidia::msgq::MsgqMemory as _;
use crate::gpu_nvidia::{events as nv_events, framing as nv_framing, msgq as nv_msgq};
use crate::gpu_nvidia::{rpcchain as nv_rpc, standin as nv_standin, submit as nv_submit};

/// MSI-X hits from the stand-in's single vector, counted in the handler.
static STANDIN_IRQ_HITS: AtomicU32 = AtomicU32::new(0);

extern "C" fn standin_irq_handler(_vector: u64, _frame: *mut crate::arch::x86_64::apic::IrqFrame) {
    STANDIN_IRQ_HITS.fetch_add(1, Ordering::Relaxed);
}

/// The shared queue block in DMA memory, plus the stand-in's BAR0 queue
/// registers behind the four head/tail registers.
///
/// `msgq` addresses a queue's *header* by the absolute `backing_store_offset`
/// it was handed, but every buffer offset it gives back
/// (`tx_get_write_buffer`, `rx_get_read_buffer`, and the magic read inside
/// `rx_receive`) is relative to that queue's own base. `base` is therefore set
/// around each phase: 0 for the header calls, the command-queue offset for TX
/// buffers, the status-queue offset for RX buffers.
struct StandinMem {
    block: *mut u8,
    len: usize,
    regs_va: u64,
    base: usize,
}

impl StandinMem {
    fn slot(&self, offset: usize, len: usize) -> Result<*mut u8, nv_msgq::MsgqError> {
        let at = self
            .base
            .checked_add(offset)
            .ok_or(nv_msgq::MsgqError::OutOfBounds)?;
        let end = at.checked_add(len).ok_or(nv_msgq::MsgqError::OutOfBounds)?;
        if end > self.len {
            return Err(nv_msgq::MsgqError::OutOfBounds);
        }
        Ok(unsafe { self.block.add(at) })
    }
}

fn standin_reg_off(reg: nv_msgq::Reg) -> u64 {
    match reg {
        nv_msgq::Reg::TxHead => nv_standin::TX_HEAD,
        nv_msgq::Reg::TxTail => nv_standin::TX_TAIL,
        nv_msgq::Reg::RxHead => nv_standin::RX_HEAD,
        nv_msgq::Reg::RxTail => nv_standin::RX_TAIL,
    }
}

impl nv_msgq::MsgqMemory for StandinMem {
    fn write(&mut self, offset: usize, data: &[u8]) -> Result<(), nv_msgq::MsgqError> {
        let dst = self.slot(offset, data.len())?;
        unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len()) };
        Ok(())
    }
    fn read(&self, offset: usize, out: &mut [u8]) -> Result<(), nv_msgq::MsgqError> {
        let src = self.slot(offset, out.len())?;
        unsafe { core::ptr::copy_nonoverlapping(src, out.as_mut_ptr(), out.len()) };
        Ok(())
    }
    fn read_reg(&self, reg: nv_msgq::Reg) -> u32 {
        reg32(self.regs_va, standin_reg_off(reg))
    }
    fn write_reg(&mut self, reg: nv_msgq::Reg, value: u32) {
        unsafe {
            core::ptr::write_volatile((self.regs_va + standin_reg_off(reg)) as *mut u32, value)
        };
    }
    fn fence_store(&mut self) {
        core::sync::atomic::fence(Ordering::Release);
    }
    fn fence_load(&mut self) {
        core::sync::atomic::fence(Ordering::Acquire);
    }
    fn fence_full(&mut self) {
        core::sync::atomic::fence(Ordering::SeqCst);
    }
}

struct Standin {
    dev: pci::PciDevice,
    bar0_va: u64,
    bar1_va: u64,
    block_pa: u64,
    block_len: usize,
    layout: nv_framing::QueueLayout,
    msgq: nv_msgq::Msgq<StandinMem>,
    msix: msix::MsixBlock,
    sequence: u32,
}

enum StandinSetup {
    Ready(Standin),
    /// No `1b36:0016` on this machine: the one and only SKIP.
    Absent,
    Failed(&'static str),
}

impl Standin {
    fn ctl_read(&self, offset: u64) -> u32 {
        reg32(self.bar1_va, offset)
    }

    fn ctl_write(&self, offset: u64, value: u32) {
        unsafe { core::ptr::write_volatile((self.bar1_va + offset) as *mut u32, value) };
    }

    fn status(&self) -> u32 {
        self.ctl_read(nv_standin::CTL_STATUS)
    }

    /// Wait, bounded, for the handler to count an interrupt the stand-in just
    /// raised. QEMU delivers an MSI to the vCPU asynchronously, so an
    /// immediate check can read zero even when the interrupt is on its way.
    fn wait_for_irq(&self, at_least: u32) -> bool {
        for _ in 0..8_000_000u32 {
            if STANDIN_IRQ_HITS.load(Ordering::Relaxed) >= at_least {
                return true;
            }
            core::hint::spin_loop();
        }
        false
    }

    /// Fill one command-queue slot and publish it behind the protocol's fences.
    fn submit(&mut self, element: &[u8]) -> Result<(), &'static str> {
        let offset = self
            .msgq
            .tx_get_write_buffer(0)
            .map_err(|_| "tx_get_write_buffer refused a free slot")?;
        self.msgq.memory_mut().base = self.layout.command_queue_offset as usize;
        self.msgq
            .memory_mut()
            .write(offset as usize, element)
            .map_err(|_| "the command-queue element did not fit")?;
        self.msgq
            .tx_submit_buffers(1)
            .map_err(|_| "tx_submit_buffers refused")?;
        Ok(())
    }

    fn next_sequence(&mut self) -> u32 {
        let sequence = self.sequence;
        self.sequence = self.sequence.wrapping_add(1);
        sequence
    }

    /// Encode a pre-built RM RPC header and its payload into a queue element
    /// and submit it.
    fn send_rpc_header(
        &mut self,
        header: &nv_framing::RpcHeader,
        params: &[u8],
    ) -> Result<(), &'static str> {
        let nvdm = nv_framing::RPC_HEADER_BYTES + params.len();
        if header.length as usize != nvdm {
            return Err("RPC header length disagrees with params size");
        }
        let mut element = alloc::vec![0u8; nv_standin::ELEMENT_BYTES as usize];
        nv_framing::encode_queue_element(
            &mut element,
            nv_framing::Encryption::None,
            nv_framing::NVDM_TYPE_RM_RPC,
            nvdm as u32,
        )
        .map_err(|_| "encode_queue_element refused the RPC element")?;
        nv_framing::encode_rpc_header(&mut element, nv_framing::QE_NOENC_PAYLOAD_OFFSET, header)
            .map_err(|_| "encode_rpc_header refused")?;
        let at = nv_framing::QE_NOENC_PAYLOAD_OFFSET + nv_framing::RPC_HEADER_BYTES;
        element[at..at + params.len()].copy_from_slice(params);
        self.submit(&element)
    }

    /// Encode an RM RPC element, submit it, and return the sequence it carries.
    fn send_rpc(&mut self, function: u32, params: &[u8]) -> Result<u32, &'static str> {
        let sequence = self.next_sequence();
        let header = nv_framing::new_rpc_header(function, sequence, params.len() as u32);
        self.send_rpc_header(&header, params)?;
        Ok(sequence)
    }

    /// Encode a GMCAPI command element (a 40-byte header, no payload).
    fn send_gmcapi(&mut self, command: u32) -> Result<u64, &'static str> {
        let sequence = self.sequence as u64;
        self.sequence = self.sequence.wrapping_add(1);
        let mut element = alloc::vec![0u8; nv_standin::ELEMENT_BYTES as usize];
        nv_framing::encode_queue_element(
            &mut element,
            nv_framing::Encryption::None,
            nv_framing::NVDM_TYPE_GMCAPI,
            nv_events::GMCAPI_HEADER_BYTES as u32,
        )
        .map_err(|_| "encode_queue_element refused the GMCAPI element")?;
        let at = nv_framing::QE_NOENC_PAYLOAD_OFFSET;
        nv_framing::write_u32(&mut element, at + nv_events::GMCAPI_COMMAND, command)
            .map_err(|_| "GMCAPI command write")?;
        nv_framing::write_u32(&mut element, at + nv_events::GMCAPI_SIZE, 0)
            .map_err(|_| "GMCAPI size write")?;
        nv_framing::write_u64(&mut element, at + nv_events::GMCAPI_SEQUENCE, sequence)
            .map_err(|_| "GMCAPI sequence write")?;
        nv_framing::write_u32(&mut element, at + nv_events::GMCAPI_UNION, 0)
            .map_err(|_| "GMCAPI union write")?;
        self.submit(&element)?;
        Ok(sequence)
    }

    fn doorbell(&self) {
        self.ctl_write(nv_standin::CTL_DOORBELL, 1);
    }

    /// Take one status-queue element: receive, copy it out, mark it `SEEN` and
    /// publish the read pointer — the receive path's own order.
    fn recv_element(&mut self) -> Result<alloc::vec::Vec<u8>, &'static str> {
        self.msgq.memory_mut().base = self.layout.status_queue_offset as usize;
        let offset = self
            .msgq
            .rx_receive(16)
            .map_err(|_| "rx_receive found no fresh element")?;
        let mut element = alloc::vec![0u8; nv_standin::ELEMENT_BYTES as usize];
        self.msgq
            .memory()
            .read(offset as usize, &mut element)
            .map_err(|_| "the status-queue element did not fit")?;
        let seen = nv_framing::MCTP_MAGIC_SEEN.to_le_bytes();
        self.msgq
            .memory_mut()
            .write(offset as usize, &seen)
            .map_err(|_| "marking the element SEEN failed")?;
        self.msgq
            .rx_mark_consumed(1)
            .map_err(|_| "rx_mark_consumed refused")?;
        Ok(element)
    }

    fn decode_rpc(
        &self,
        element: &[u8],
    ) -> Result<(nv_framing::RpcHeader, alloc::vec::Vec<u8>), &'static str> {
        let parsed = nv_framing::decode_queue_element(element, nv_framing::Encryption::None)
            .map_err(|_| "the reply element did not decode")?;
        let payload =
            nv_framing::element_payload(element, &parsed).map_err(|_| "reply payload slice")?;
        let header =
            nv_framing::decode_rpc_header(payload, 0).map_err(|_| "reply RPC header decode")?;
        let data = nv_framing::rpc_data(payload, 0, &header)
            .map_err(|_| "reply RPC params slice")?
            .to_vec();
        Ok((header, data))
    }

    fn decode_gmcapi(&self, element: &[u8]) -> Result<nv_events::GmcapiHeader, &'static str> {
        let parsed = nv_framing::decode_queue_element(element, nv_framing::Encryption::None)
            .map_err(|_| "the reply element did not decode")?;
        let payload =
            nv_framing::element_payload(element, &parsed).map_err(|_| "reply payload slice")?;
        nv_events::decode_gmcapi_header(payload).map_err(|_| "reply GMCAPI header decode")
    }

    /// One `GSP_RM_ALLOC` round trip: `(rpc_result, the echoed params)`.
    fn alloc(
        &mut self,
        h_parent: u32,
        h_object: u32,
        h_class: u32,
    ) -> Result<(u32, nv_rpc::AllocParams), &'static str> {
        let params = nv_rpc::AllocParams {
            h_client: 0x1,
            h_parent,
            h_object,
            h_class,
            status: 0,
            params_size: 0,
            flags: nv_rpc::RMAPI_RPC_FLAGS_NONE,
        };
        let mut buf = alloc::vec![0u8; nv_rpc::ALLOC_FIXED_BYTES];
        params
            .encode(&mut buf, 0)
            .map_err(|_| "alloc params encode")?;
        let sequence = self.next_sequence();
        self.send_rpc_header(&nv_rpc::alloc_header(sequence, params.params_size), &buf)?;
        self.doorbell();
        let element = self.recv_element()?;
        let (header, data) = self.decode_rpc(&element)?;
        if header.function != nv_rpc::RPC_GSP_RM_ALLOC {
            return Err("the alloc reply named another function");
        }
        if header.sequence != sequence {
            return Err("the alloc reply did not echo the sequence");
        }
        let reply = nv_rpc::AllocParams::decode(&data, 0).map_err(|_| "alloc reply decode")?;
        if reply.status != header.rpc_result {
            return Err("the alloc reply's two status words disagree");
        }
        Ok((header.rpc_result, reply))
    }

    /// One `FREE` round trip: the status word.
    fn free(&mut self, h_parent: u32, h_old: u32) -> Result<u32, &'static str> {
        let params = nv_rpc::FreeParams {
            h_root: 0,
            h_object_parent: h_parent,
            h_object_old: h_old,
            status: 0,
        };
        let mut buf = alloc::vec![0u8; nv_rpc::FREE_BYTES];
        params
            .encode(&mut buf, 0)
            .map_err(|_| "free params encode")?;
        let sequence = self.next_sequence();
        self.send_rpc_header(&nv_rpc::free_header(sequence), &buf)?;
        self.doorbell();
        let element = self.recv_element()?;
        let (header, data) = self.decode_rpc(&element)?;
        if header.function != nv_rpc::RPC_FREE {
            return Err("the free reply named another function");
        }
        if header.sequence != sequence {
            return Err("the free reply did not echo the sequence");
        }
        let reply = nv_rpc::FreeParams::decode(&data, 0).map_err(|_| "free reply decode")?;
        if reply.status != header.rpc_result {
            return Err("the free reply's two status words disagree");
        }
        Ok(header.rpc_result)
    }

    /// A bare RPC with no params: the status word.
    fn rpc(&mut self, function: u32) -> Result<u32, &'static str> {
        let sequence = self.send_rpc(function, &[])?;
        self.doorbell();
        let element = self.recv_element()?;
        let (header, _) = self.decode_rpc(&element)?;
        if header.function != function {
            return Err("the reply named another function");
        }
        if header.sequence != sequence {
            return Err("the reply did not echo the sequence");
        }
        Ok(header.rpc_result)
    }

    fn teardown(self) {
        msix::msix_disable(&self.dev, &self.msix);
        pci::unmap_bar(self.bar1_va, nv_standin::BAR1_BYTES);
        pci::unmap_bar(self.bar0_va, nv_standin::BAR0_BYTES);
        // The queue block stays allocated on purpose: the device may still
        // DMA to it, and these tests run once at boot.
    }
}

fn standin_setup(devs: &[pci::PciDevice]) -> StandinSetup {
    let Some(dev) = find_device(devs, nv_standin::STANDIN_VENDOR, nv_standin::STANDIN_DEVICE)
    else {
        return StandinSetup::Absent;
    };
    // From here on nothing may skip: the device is present.
    if dev.bars[0] == 0 || dev.bar_is_io[0] || dev.bar_sizes[0] != nv_standin::BAR0_BYTES {
        return StandinSetup::Failed("BAR0 is not the 2 MiB NV_PGSP memory window");
    }
    if dev.bars[1] == 0 || dev.bar_is_io[1] || dev.bar_sizes[1] != nv_standin::BAR1_BYTES {
        return StandinSetup::Failed("BAR1 is not the 4 KiB stand-in control window");
    }
    let Some(bar0_va) = pci::map_bar(dev.bars[0], dev.bar_sizes[0], false) else {
        return StandinSetup::Failed("BAR0 UC map failed");
    };
    let Some(bar1_va) = pci::map_bar(dev.bars[1], dev.bar_sizes[1], false) else {
        pci::unmap_bar(bar0_va, dev.bar_sizes[0]);
        return StandinSetup::Failed("BAR1 UC map failed");
    };
    // Two tests share this device: start from a known one.
    unsafe { core::ptr::write_volatile((bar1_va + nv_standin::CTL_RESET) as *mut u32, 1) };
    crate::kprintln!(
        "nvidia: standin bdf={:02x}:{:02x}.{} bar0=0x{:x}/{}K bar1=0x{:x}/{}K reset",
        dev.bus,
        dev.dev,
        dev.func,
        dev.bars[0],
        dev.bar_sizes[0] >> 10,
        dev.bars[1],
        dev.bar_sizes[1] >> 10
    );

    // The register window, read and written at the real NV_PGSP offsets.
    let engine = reg32(bar0_va, nv::regs::FALCON_ENGINE as u64);
    if engine & nv::regs::FALCON_ENGINE_RESET != 0 {
        return StandinSetup::Failed("FALCON_ENGINE still reads in reset");
    }
    if reg32(bar0_va, nv::regs::FBIF_BASE as u64) != nv_standin::FBIF_BASE_VALUE {
        return StandinSetup::Failed("FBIF_BASE did not read the stand-in's value");
    }
    unsafe {
        core::ptr::write_volatile(
            (bar0_va + nv::regs::FALCON_MAILBOX0 as u64) as *mut u32,
            0xA5A5_5A5A,
        )
    };
    if reg32(bar0_va, nv::regs::FALCON_MAILBOX0 as u64) != 0xA5A5_5A5A {
        return StandinSetup::Failed("FALCON_MAILBOX0 is not read/write scratch");
    }
    for offset in [
        nv_standin::TX_HEAD,
        nv_standin::TX_TAIL,
        nv_standin::RX_HEAD,
        nv_standin::RX_TAIL,
    ] {
        if reg32(bar0_va, offset) != 0 {
            return StandinSetup::Failed("a queue pointer was not zero after the reset");
        }
    }

    // The shared queue block: page table + command queue + status queue.
    let Some(layout) = nv_framing::default_queue_layout() else {
        return StandinSetup::Failed("no default queue layout");
    };
    let pages = layout.shared_bytes.div_ceil(4096);
    let Some(frame) = crate::mm::alloc_aligned_frame_range(pages, 4096) else {
        return StandinSetup::Failed("no contiguous frames for the shared queue block");
    };
    let block_pa = frame.start;
    let block_len = (pages * 4096) as usize;
    if !crate::mm::identity_covers(block_pa, block_len as u64) {
        return StandinSetup::Failed("the shared queue block is not identity mapped");
    }
    if iommu::is_initialized() {
        let id = IommuDevId {
            segment: 0,
            bus: dev.bus as u8,
            dev: dev.dev as u8,
            func: dev.func as u8,
        };
        if iommu::map(id, block_pa, block_len as u64, DmaAttrs::read_write()).is_err() {
            return StandinSetup::Failed("iommu::map refused the shared queue block");
        }
    }
    unsafe { core::ptr::write_bytes(block_pa as *mut u8, 0, block_len) };
    crate::kprintln!(
        "nvidia: standin block pa=0x{:x} len={}K pages={} cmd_off={} status_off={}",
        block_pa,
        block_len >> 10,
        pages,
        layout.command_queue_offset,
        layout.status_queue_offset
    );

    let mut msgq = nv_msgq::Msgq::new(StandinMem {
        block: block_pa as *mut u8,
        len: block_len,
        regs_va: bar0_va,
        base: 0,
    });
    if msgq
        .tx_create(
            layout.command_queue_offset as usize,
            layout.command_queue_bytes as u32,
            nv_standin::ELEMENT_BYTES,
            nv_standin::HEADER_ALIGN,
            nv_standin::ENTRY_ALIGN,
        )
        .is_err()
    {
        return StandinSetup::Failed("tx_create refused the command queue");
    }

    // Hand the stand-in both bases. It validates the command header and
    // publishes the status-queue header the driver links against, exactly as a
    // GSP writes its own queue header.
    let tx_base = block_pa + layout.command_queue_offset;
    let rx_base = block_pa + layout.status_queue_offset;
    for (offset, value) in [
        (nv_standin::CTL_TX_BASE_LO, tx_base as u32),
        (nv_standin::CTL_TX_BASE_HI, (tx_base >> 32) as u32),
        (nv_standin::CTL_TX_SIZE, layout.command_queue_bytes as u32),
        (nv_standin::CTL_RX_BASE_LO, rx_base as u32),
        (nv_standin::CTL_RX_BASE_HI, (rx_base >> 32) as u32),
        (nv_standin::CTL_RX_SIZE, layout.status_queue_bytes as u32),
    ] {
        unsafe { core::ptr::write_volatile((bar1_va + offset) as *mut u32, value) };
    }

    if msgq
        .rx_link(
            layout.status_queue_offset as usize,
            layout.status_queue_bytes as u32,
            nv_standin::ELEMENT_BYTES,
        )
        .is_err()
    {
        return StandinSetup::Failed("rx_link refused the status queue the stand-in published");
    }
    if reg32(bar1_va, nv_standin::CTL_STATUS) & nv_standin::STATUS_ARMED == 0 {
        return StandinSetup::Failed("the stand-in did not arm both queues");
    }
    crate::kprintln!(
        "nvidia: standin queues armed status={:#x} tx_head={} tx_tail={} rx_head={} rx_tail={}",
        reg32(bar1_va, nv_standin::CTL_STATUS),
        reg32(bar0_va, nv_standin::TX_HEAD),
        reg32(bar0_va, nv_standin::TX_TAIL),
        reg32(bar0_va, nv_standin::RX_HEAD),
        reg32(bar0_va, nv_standin::RX_TAIL)
    );

    let Some(cap) = msix::parse_msix_cap(dev.bus as u32, dev.dev as u32, dev.func as u32) else {
        return StandinSetup::Failed("the stand-in has no MSI-X capability");
    };
    if cap.table_size != 1 {
        return StandinSetup::Failed("the stand-in does not expose exactly one MSI-X vector");
    }
    let Some(block) = msix::msix_enable(&dev, standin_irq_handler) else {
        return StandinSetup::Failed("msix_enable refused the stand-in");
    };
    STANDIN_IRQ_HITS.store(0, Ordering::Relaxed);
    let ctrl = pci::read_config_u16(dev.bus, dev.dev, dev.func, cap.cap_offset as u32 + 2);
    // Aim the stand-in's single vector at the CPU running this test. The
    // handler is installed on that CPU, so an entry pointed at another CPU
    // would deliver where nothing is registered to count it. The vector is a
    // high reserved one for the same reason `gpu.msix_delivery` uses one.
    let bsp_apic = crate::percpu::cpu_slot(0).apic_id as u32;
    const STANDIN_VECTOR: u8 = 0x7f;
    if let Some(v) = block.vectors.first() {
        let entry = block.table_va + v.entry_index as u64 * 16;
        msix::register_handler(STANDIN_VECTOR, standin_irq_handler);
        unsafe {
            core::ptr::write_volatile(entry as *mut u32, 0xFEE0_0000 | ((bsp_apic & 0xFF) << 12));
            core::ptr::write_volatile((entry + 4) as *mut u32, 0);
            core::ptr::write_volatile((entry + 8) as *mut u32, STANDIN_VECTOR as u32);
            core::ptr::write_volatile((entry + 12) as *mut u32, 0);
        }
        let (addr_lo, data, ctrl_now) = unsafe {
            (
                core::ptr::read_volatile(entry as *const u32),
                core::ptr::read_volatile((entry + 8) as *const u32),
                core::ptr::read_volatile((entry + 12) as *const u32),
            )
        };
        crate::kprintln!(
            "nvidia: standin msix re-aimed entry={} addr_lo={:#010x} data={:#x} ctrl={:#x} bsp_apic={}",
            v.entry_index,
            addr_lo,
            data,
            ctrl_now,
            bsp_apic
        );
    }
    crate::kprintln!(
        "nvidia: standin msix vectors={} cap_off={:#x} ctrl={:#x} table_bir={} table_off={:#x} enabled={}",
        block.count,
        cap.cap_offset,
        ctrl,
        cap.table_bir,
        cap.table_offset,
        msix::msix_enabled(&dev)
    );

    StandinSetup::Ready(Standin {
        dev,
        bar0_va,
        bar1_va,
        block_pa,
        block_len,
        layout,
        msgq,
        msix: block,
        sequence: 1,
    })
}

fn msgq_sim_body(st: &mut Standin) -> Result<(), &'static str> {
    let header = st.msgq.tx_header().ok_or("no command-queue header")?;
    let msg_count = header.msg_count;

    // 1. A NOP round trip through the real registers, DMA and fences.
    let sequence = st.send_rpc(nv_rpc::RPC_NOP, &[])?;
    crate::kprintln!(
        "nvidia: msgq nop submitted seq={} tx_head={} tx_tail={}",
        sequence,
        reg32(st.bar0_va, nv_standin::TX_HEAD),
        reg32(st.bar0_va, nv_standin::TX_TAIL)
    );
    st.doorbell();
    crate::kprintln!(
        "nvidia: msgq doorbell rung seq={} status={:#x} tx_tail={} rx_head={} irq_count={} pba={:#x}",
        st.ctl_read(nv_standin::CTL_SEQ),
        st.status(),
        reg32(st.bar0_va, nv_standin::TX_TAIL),
        reg32(st.bar0_va, nv_standin::RX_HEAD),
        st.ctl_read(nv_standin::CTL_IRQ_COUNT),
        reg32(st.bar1_va, nv_standin::MSIX_PBA_OFFSET)
    );
    let element = st.recv_element()?;
    let (reply, data) = st.decode_rpc(&element)?;
    if reply.function != nv_rpc::RPC_NOP {
        return Err("the NOP reply named another function");
    }
    if reply.sequence != sequence {
        return Err("the NOP reply did not echo the sequence");
    }
    if reply.rpc_result != nv_rpc::NV_OK {
        return Err("the NOP was not answered NV_OK");
    }
    if !data.is_empty() {
        return Err("the NOP reply carried params");
    }
    if !st.wait_for_irq(1) {
        return Err("no MSI-X delivery for the first batch");
    }
    if st.ctl_read(nv_standin::CTL_IRQ_COUNT) == 0 {
        return Err("the stand-in counted no interrupt");
    }

    // 2. The GMCAPI handshake, then a second one the GSP must refuse.
    let gseq = st.send_gmcapi(nv_rpc::GMCAPI_CMD_GSP_INIT)?;
    st.doorbell();
    let element = st.recv_element()?;
    let ghdr = st.decode_gmcapi(&element)?;
    if ghdr.command != nv_rpc::GMCAPI_CMD_GSP_INIT {
        return Err("the handshake reply named another command");
    }
    if ghdr.sequence != gseq {
        return Err("the handshake reply did not echo the sequence");
    }
    if ghdr.union_word != nv_standin::GMCAPI_UNION_OK {
        return Err("the first handshake was refused");
    }
    st.send_gmcapi(nv_rpc::GMCAPI_CMD_GSP_INIT)?;
    st.doorbell();
    let element = st.recv_element()?;
    let ghdr = st.decode_gmcapi(&element)?;
    if ghdr.union_word != nv_rpc::NV_ERR_INVALID_STATE {
        return Err("a second handshake was accepted");
    }

    // 3. One full lap of the ring in a single batch, then two more messages
    //    across the wrap point: every slot is used and the pointer arithmetic
    //    has to land back inside the ring.
    let mut wanted = alloc::vec::Vec::new();
    for _ in 0..msg_count {
        wanted.push(st.send_rpc(nv_rpc::RPC_NOP, &[])?);
    }
    st.doorbell();
    for want in &wanted {
        let element = st.recv_element()?;
        let (reply, _) = st.decode_rpc(&element)?;
        if reply.sequence != *want {
            return Err("a lap reply came back out of order");
        }
        if reply.rpc_result != nv_rpc::NV_OK {
            return Err("a lap reply was not NV_OK");
        }
    }
    let wrap_a = st.send_rpc(nv_rpc::RPC_NOP, &[])?;
    let wrap_b = st.send_rpc(nv_rpc::RPC_NOP, &[])?;
    st.doorbell();
    for want in [wrap_a, wrap_b] {
        let element = st.recv_element()?;
        let (reply, _) = st.decode_rpc(&element)?;
        if reply.sequence != want {
            return Err("a reply after the wrap came back wrong");
        }
        if reply.rpc_result != nv_rpc::NV_OK {
            return Err("a reply after the wrap was not NV_OK");
        }
    }
    if st.msgq.tx_write_ptr() <= msg_count {
        return Err("the write pointer never crossed the wrap point");
    }
    let processed = 1 + 2 + msg_count + 2;
    if st.ctl_read(nv_standin::CTL_SEQ) != processed {
        return Err("the stand-in processed a different number of messages");
    }

    // 4. The event path (step 10): the GSP posts an event into the status queue.
    st.ctl_write(
        nv_standin::CTL_EVENT_DOORBELL,
        nv_standin::EVENT_DOORBELL_POST_EVENT,
    );
    let element = st.recv_element()?;
    let (reply, body) = st.decode_rpc(&element)?;
    if reply.function != nv_events::EVENT_POST_EVENT {
        return Err("the event carried another event number");
    }
    let event = nv_events::decode_post_event(&body).map_err(|_| "decode_post_event refused")?;
    if event.h_client != 1 || event.h_event != 2 || event.status != nv_rpc::NV_OK {
        return Err("the POST_EVENT body is not the one the stand-in writes");
    }
    if event.event_data_size != 0 {
        return Err("the POST_EVENT claims event data it did not send");
    }

    // 5. Nothing in this run may have tripped a queue or DMA error.
    let bad = nv_standin::STATUS_BAD_QUEUE_HEADER
        | nv_standin::STATUS_BAD_MESSAGE
        | nv_standin::STATUS_DMA_ERROR
        | nv_standin::STATUS_RX_FULL;
    if st.status() & bad != 0 {
        return Err("the stand-in reported a queue, message or DMA error");
    }
    Ok(())
}

fn rpc_chain_sim_body(st: &mut Standin) -> Result<(), &'static str> {
    // The handshake first: every RM RPC before it is out of order.
    st.send_gmcapi(nv_rpc::GMCAPI_CMD_GSP_INIT)?;
    st.doorbell();
    let element = st.recv_element()?;
    let ghdr = st.decode_gmcapi(&element)?;
    if ghdr.union_word != nv_standin::GMCAPI_UNION_OK {
        return Err("the handshake was refused");
    }

    // The legacy vGPU path must stay refused: a stand-in that answered it would
    // let this test pass on something meow's GSP-RM refuses.
    let legacy = st.rpc(nv_rpc::RPC_SET_GUEST_SYSTEM_INFO)?;
    if legacy != nv_rpc::NV_ERR_INVALID_ARGUMENT {
        return Err("the legacy SET_GUEST_SYSTEM_INFO was not refused");
    }
    if st.status() & nv_standin::STATUS_UNSUPPORTED_FUNCTION == 0 {
        return Err("the refusal did not set UNSUPPORTED_FUNCTION");
    }

    // An unknown class is INVALID_CLASS, not a generic refusal.
    let (status, _) = st.alloc(0, 0x100, 0xDEAD_0000)?;
    if status != nv_rpc::NV_ERR_INVALID_CLASS {
        return Err("an unknown class was not NV_ERR_INVALID_CLASS");
    }

    // The root client: its parent is the RM root handle, which the stand-in
    // does not model, so any hParent is accepted here and only here.
    let (status, reply) = st.alloc(0, 0x100, nv_rpc::NV01_ROOT_CLIENT)?;
    if status != nv_rpc::NV_OK {
        return Err("the root-client allocation was refused");
    }
    if reply.h_object != 0x100 || reply.h_class != nv_rpc::NV01_ROOT_CLIENT {
        return Err("the root-client reply did not echo the handle and class");
    }

    // A bad parent, a known class out of order, and a duplicate handle.
    let (status, _) = st.alloc(0x999, 0x101, nv_rpc::NV01_DEVICE_0)?;
    if status != nv_rpc::NV_ERR_INVALID_OBJECT_PARENT {
        return Err("a bad parent was not NV_ERR_INVALID_OBJECT_PARENT");
    }
    let (status, _) = st.alloc(0x100, 0x101, nv_rpc::NV20_SUBDEVICE_0)?;
    if status != nv_rpc::NV_ERR_INVALID_STATE {
        return Err("an out-of-order class was not NV_ERR_INVALID_STATE");
    }
    let (status, _) = st.alloc(0x100, 0x100, nv_rpc::NV01_DEVICE_0)?;
    if status != nv_rpc::NV_ERR_INVALID_OBJECT_HANDLE {
        return Err("a duplicate handle was not NV_ERR_INVALID_OBJECT_HANDLE");
    }

    // The device, correctly parented.
    let (status, _) = st.alloc(0x100, 0x101, nv_rpc::NV01_DEVICE_0)?;
    if status != nv_rpc::NV_OK {
        return Err("the device allocation was refused");
    }

    // FREE: a handle that was never allocated, a parent with a live child, and
    // a mismatched parent link.
    let status = st.free(0, 0x777)?;
    if status != nv_rpc::NV_ERR_OBJECT_NOT_FOUND {
        return Err("freeing an unknown handle was not NV_ERR_OBJECT_NOT_FOUND");
    }
    let status = st.free(0, 0x100)?;
    if status != nv_rpc::NV_ERR_INVALID_STATE {
        return Err("freeing a parent with a live child was not NV_ERR_INVALID_STATE");
    }
    let status = st.free(0x999, 0x101)?;
    if status != nv_rpc::NV_ERR_INVALID_OBJECT_PARENT {
        return Err("freeing with a mismatched parent was not NV_ERR_INVALID_OBJECT_PARENT");
    }
    let status = st.free(0x100, 0x101)?;
    if status != nv_rpc::NV_OK {
        return Err("freeing the device was refused");
    }
    let status = st.free(0, 0x100)?;
    if status != nv_rpc::NV_OK {
        return Err("freeing the root client was refused");
    }

    // The whole chain, then FREE in reverse down to an empty table.
    let chain = [
        (0, 0x100, nv_rpc::NV01_ROOT_CLIENT),
        (0x100, 0x101, nv_rpc::NV01_DEVICE_0),
        (0x101, 0x102, nv_rpc::NV20_SUBDEVICE_0),
        (0x102, 0x103, nv_rpc::AMPERE_COMPUTE_A),
    ];
    for (parent, object, class) in chain {
        let (status, reply) = st.alloc(parent, object, class)?;
        if status != nv_rpc::NV_OK {
            return Err("a step of the object chain was refused");
        }
        if reply.h_object != object || reply.h_class != class {
            return Err("a chain reply did not echo its handle and class");
        }
    }
    for (parent, object, _) in chain.iter().rev() {
        let status = st.free(*parent, *object)?;
        if status != nv_rpc::NV_OK {
            return Err("a reverse FREE was refused");
        }
    }

    // A second handshake now that the GSP is up.
    st.send_gmcapi(nv_rpc::GMCAPI_CMD_GSP_INIT)?;
    st.doorbell();
    let element = st.recv_element()?;
    let ghdr = st.decode_gmcapi(&element)?;
    if ghdr.union_word != nv_rpc::NV_ERR_INVALID_STATE {
        return Err("a second handshake was accepted");
    }

    // The event path: RC_TRIGGERED, decoded with the driver's own decoder.
    st.ctl_write(
        nv_standin::CTL_EVENT_DOORBELL,
        nv_standin::EVENT_DOORBELL_RC_TRIGGERED,
    );
    let element = st.recv_element()?;
    let (reply, body) = st.decode_rpc(&element)?;
    if reply.function != nv_events::EVENT_RC_TRIGGERED {
        return Err("the event carried another event number");
    }
    let rc = nv_events::decode_rc_triggered(&body).map_err(|_| "decode_rc_triggered refused")?;
    if rc.chid != nv_events::INVALID_CHID {
        return Err("the RC_TRIGGERED body is not tied to a channel");
    }
    if rc.mmu_fault_addr_lo != 0x1000 || rc.mmu_fault_addr_hi != 0 {
        return Err("the RC_TRIGGERED MMU fault address is not the stand-in's");
    }
    if rc.instblk_addr_lo != 0x2000 || rc.instblk_addr_hi != 0 {
        return Err("the RC_TRIGGERED instance-block address is not the stand-in's");
    }

    let bad = nv_standin::STATUS_BAD_QUEUE_HEADER
        | nv_standin::STATUS_BAD_MESSAGE
        | nv_standin::STATUS_DMA_ERROR
        | nv_standin::STATUS_RX_FULL;
    if st.status() & bad != 0 {
        return Err("the stand-in reported a queue, message or DMA error");
    }
    Ok(())
}

/// What the push buffer's fence word holds before the device writes it.
const SUBMIT_FENCE_SENTINEL: u32 = 0xDEAD_BEEF;
/// The word the stand-in's `NOTIFY` writes (`CTL_FENCE_VALUE`).
const SUBMIT_FENCE_VALUE: u32 = 0xC0DE_CAFE;
/// The compute object the channel belongs to, as the chain allocates it.
const SUBMIT_CHANNEL: u32 = 0x103;

/// One incrementing method header on the compute subchannel, one data word.
fn submit_hdr(method: u32) -> Result<u32, &'static str> {
    nv_submit::encode_incr(method, 1, nv_submit::SUBC_NVC6C0)
        .map_err(|_| "a method header did not encode")
}

/// Wait a bounded 2 ms so an interrupt that was already on its way has landed.
/// The happy path waits for a hit with `wait_for_irq` (8M spins), so a "nothing
/// arrived" check has to give the same order of chance: a short fixed spin is
/// not a proof of absence.
fn settle() {
    let timeout = crate::arch::x86_64::apic::tsc_hz().max(1) / 500; // 2 ms
    let t0 = crate::arch::x86_64::apic::rdtsc();
    while crate::arch::x86_64::apic::rdtsc().wrapping_sub(t0) < timeout {
        core::hint::spin_loop();
    }
}

/// Write a raw method stream into the push buffer, put the sentinel back in the
/// fence word and ring the channel doorbell. Returns the interrupt count from
/// just before the doorbell, so a caller can prove nothing was raised.
fn submit_raw(st: &mut Standin, push_pa: u64, fence_pa: u64, stream: &[u32]) -> u32 {
    for (i, word) in stream.iter().enumerate() {
        unsafe { core::ptr::write_volatile((push_pa as *mut u32).add(i), *word) };
    }
    st.ctl_write(nv_standin::CTL_PUSH_SIZE, (stream.len() * 4) as u32);
    unsafe { core::ptr::write_volatile(fence_pa as *mut u32, SUBMIT_FENCE_SENTINEL) };
    let hits = STANDIN_IRQ_HITS.load(Ordering::Relaxed);
    st.ctl_write(nv_standin::CTL_CHANNEL_DOORBELL, 1);
    hits
}

/// A refused submit: its status bit is set and no other error bit is, the fence
/// word still holds the sentinel, and no interrupt arrived — a device that wrote
/// the word anyway would make the happy path meaningless.
///
/// The channel status bits are sticky, so each refusal starts by clearing them
/// and asserting the device is clean; without that a later refusal would pass
/// on an earlier one's bit.
fn expect_refused(
    st: &mut Standin,
    push_pa: u64,
    fence_pa: u64,
    stream: &[u32],
    bit: u32,
) -> Result<(), &'static str> {
    st.ctl_write(nv_standin::CTL_CHANNEL_CLEAR, 1);
    if st.status() & !nv_standin::STATUS_ARMED != 0 {
        return Err("clearing the channel status bits left another error set");
    }
    let hits_before = submit_raw(st, push_pa, fence_pa, stream);
    // Give a stray interrupt the same bounded chance the happy path gets.
    settle();
    let status = st.status();
    if status & bit == 0 {
        return Err("a refused submit did not set its status bit");
    }
    if status & !(nv_standin::STATUS_ARMED | bit) != 0 {
        return Err("a refused submit set an error bit other than its own");
    }
    if unsafe { core::ptr::read_volatile(fence_pa as *const u32) } != SUBMIT_FENCE_SENTINEL {
        return Err("a refused submit wrote the fence word");
    }
    if STANDIN_IRQ_HITS.load(Ordering::Relaxed) != hits_before {
        return Err("a refused submit raised an interrupt");
    }
    Ok(())
}

/// GPU-9 step 9's stand-in half: one compute channel, one submitted no-op.
///
/// The exit test's on-card half (`gpu.nvidia_3090_first_channel`) needs a real
/// card. What is provable off-hardware is everything above the boot: the
/// channel is a live object from the RPC chain, a device that really DMAs
/// fetches the push buffer, the method stream is the plan's §7 step 7
/// sequence, the notify writes the fence word, and one completion MSI-X lands.
/// Every refusal the stand-in can make is exercised too, because a submit path
/// that cannot be refused proves nothing — and so is the one case where a
/// refusal follows a notify that already ran.
fn submit_sim_body(st: &mut Standin) -> Result<(), &'static str> {
    // 1. The channel: the handshake, then the chain down to the compute object.
    st.send_gmcapi(nv_rpc::GMCAPI_CMD_GSP_INIT)?;
    st.doorbell();
    let element = st.recv_element()?;
    let ghdr = st.decode_gmcapi(&element)?;
    if ghdr.union_word != nv_standin::GMCAPI_UNION_OK {
        return Err("the handshake was refused");
    }
    let chain = [
        (0, 0x100, nv_rpc::NV01_ROOT_CLIENT),
        (0x100, 0x101, nv_rpc::NV01_DEVICE_0),
        (0x101, 0x102, nv_rpc::NV20_SUBDEVICE_0),
        (0x102, SUBMIT_CHANNEL, nv_rpc::AMPERE_COMPUTE_A),
    ];
    for (parent, object, class) in chain {
        let (status, reply) = st.alloc(parent, object, class)?;
        if status != nv_rpc::NV_OK {
            return Err("a step of the object chain was refused");
        }
        if reply.h_object != object || reply.h_class != class {
            return Err("a chain reply did not echo its handle and class");
        }
    }

    // 2. The push buffer and the fence word, in DMA memory the device can
    //    reach: two pages, the fence word at the start of the second.
    let Some(frame) = crate::mm::alloc_aligned_frame_range(2, 4096) else {
        return Err("no contiguous frames for the push buffer");
    };
    let push_pa = frame.start;
    let buf_len = 8192u64;
    if !crate::mm::identity_covers(push_pa, buf_len) {
        return Err("the push buffer is not identity mapped");
    }
    if iommu::is_initialized() {
        let id = IommuDevId {
            segment: 0,
            bus: st.dev.bus as u8,
            dev: st.dev.dev as u8,
            func: st.dev.func as u8,
        };
        if iommu::map(id, push_pa, buf_len, DmaAttrs::read_write()).is_err() {
            return Err("iommu::map refused the push buffer");
        }
    }
    unsafe { core::ptr::write_bytes(push_pa as *mut u8, 0, buf_len as usize) };
    let fence_pa = push_pa + 4096;
    unsafe { core::ptr::write_volatile(fence_pa as *mut u32, SUBMIT_FENCE_SENTINEL) };
    crate::kprintln!(
        "nvidia: submit push_pa=0x{:x} fence_pa=0x{:x} sentinel={:#010x}",
        push_pa,
        fence_pa,
        SUBMIT_FENCE_SENTINEL
    );

    // 3. The plan's §7 step 7 stream, built by the pure module the host tests
    //    cover: SET_OBJECT, SET_QMD_VERSION + CHECK_QMD_VERSION, NO_OPERATION,
    //    then the notify address and a TYPE_WRITE_THEN_AWAKEN NOTIFY.
    let mut words = [0u32; 16];
    let qmd = nv_submit::nak_qmd_version_word();
    let used = nv_submit::build_exit_test_stream(&mut words, qmd, fence_pa)
        .map_err(|_| "the exit-test stream did not build")?;

    // 4. Hand the device the channel, the push buffer and the fence word, then
    //    ring the channel doorbell.
    st.ctl_write(nv_standin::CTL_CHANNEL_HANDLE, SUBMIT_CHANNEL);
    st.ctl_write(nv_standin::CTL_PUSH_BASE_LO, push_pa as u32);
    st.ctl_write(nv_standin::CTL_PUSH_BASE_HI, (push_pa >> 32) as u32);
    st.ctl_write(nv_standin::CTL_FENCE_VALUE, SUBMIT_FENCE_VALUE);
    let hits_before = submit_raw(st, push_pa, fence_pa, &words[..used]);

    // 5. The notify writes the fence word and the completion interrupt lands.
    //    QEMU delivers an MSI asynchronously, so both are waited for, bounded.
    let mut wrote = false;
    for _ in 0..2_000_000u32 {
        if unsafe { core::ptr::read_volatile(fence_pa as *const u32) } == SUBMIT_FENCE_VALUE {
            wrote = true;
            break;
        }
        core::hint::spin_loop();
    }
    if !wrote {
        return Err("the notify never wrote the fence word");
    }
    if !st.wait_for_irq(hits_before + 1) {
        return Err("no completion MSI-X for the submit");
    }

    // 6. The read-backs, before any later submit resets them.
    if st.status() & !nv_standin::STATUS_ARMED != 0 {
        return Err("the submit reported a status error");
    }
    if st.ctl_read(nv_standin::CTL_CHANNEL_METHODS) != 7 {
        return Err("the device executed a different number of methods");
    }
    if st.ctl_read(nv_standin::CTL_CHANNEL_NOOPS) != 1 {
        return Err("the device counted a different number of no-ops");
    }
    if st.ctl_read(nv_standin::CTL_CHANNEL_NOTIFY_COUNT) != 1 {
        return Err("the device counted a different number of notifies");
    }
    if st.ctl_read(nv_standin::CTL_CHANNEL_NOTIFY_ADDR_LO) != fence_pa as u32
        || st.ctl_read(nv_standin::CTL_CHANNEL_NOTIFY_ADDR_HI) != (fence_pa >> 32) as u32
    {
        return Err("the device wrote a different notify address");
    }
    if st.ctl_read(nv_standin::CTL_CHANNEL_QMD_VERSION) != qmd {
        return Err("the device recorded a different QMD version word");
    }
    if st.ctl_read(nv_standin::CTL_CHANNEL_COMPLETIONS) != 1 {
        return Err("the device counted a different number of completions");
    }
    crate::kprintln!(
        "nvidia: submit channel=0x{:x} methods={} noops={} notify_count={} notify_addr=0x{:x} qmd={:#010x} completions={} fence={:#010x}",
        SUBMIT_CHANNEL,
        st.ctl_read(nv_standin::CTL_CHANNEL_METHODS),
        st.ctl_read(nv_standin::CTL_CHANNEL_NOOPS),
        st.ctl_read(nv_standin::CTL_CHANNEL_NOTIFY_COUNT),
        fence_pa,
        qmd,
        st.ctl_read(nv_standin::CTL_CHANNEL_COMPLETIONS),
        unsafe { core::ptr::read_volatile(fence_pa as *const u32) }
    );

    // 7. A WRITE_ONLY notify writes the word and raises nothing.
    let mut second = [0u32; 16];
    let mut builder = nv_submit::PushBuilder::new(&mut second);
    builder
        .set_object(nv_rpc::AMPERE_COMPUTE_A, 0)
        .map_err(|_| "the write-only stream did not build")?;
    builder
        .set_notify_address(fence_pa)
        .map_err(|_| "the write-only stream did not build")?;
    builder
        .notify(nv_submit::NOTIFY_TYPE_WRITE_ONLY)
        .map_err(|_| "the write-only stream did not build")?;
    let second_len = builder.len();
    let hits = submit_raw(st, push_pa, fence_pa, &second[..second_len]);
    let mut wrote = false;
    for _ in 0..2_000_000u32 {
        if unsafe { core::ptr::read_volatile(fence_pa as *const u32) } == SUBMIT_FENCE_VALUE {
            wrote = true;
            break;
        }
        core::hint::spin_loop();
    }
    if !wrote {
        return Err("a write-only notify did not write the fence word");
    }
    settle();
    if STANDIN_IRQ_HITS.load(Ordering::Relaxed) != hits {
        return Err("a write-only notify raised an interrupt");
    }
    if st.ctl_read(nv_standin::CTL_CHANNEL_NOTIFY_COUNT) != 1
        || st.ctl_read(nv_standin::CTL_CHANNEL_COMPLETIONS) != 1
    {
        return Err("a write-only notify changed the completion counters");
    }

    // 8. The refusals. Each is refused by name, leaves the fence word alone and
    //    raises nothing.
    // (a) an opcode the stand-in does not model: END_PB_SEGMENT.
    let bad_opcode = [
        (nv_submit::OPCODE_END_PB_SEGMENT << nv_submit::PKHDR_OPCODE_SHIFT)
            | (1 << nv_submit::PKHDR_COUNT_SHIFT)
            | (nv_submit::SUBC_NVC6C0 << nv_submit::PKHDR_SUBCHANNEL_SHIFT),
        0,
    ];
    expect_refused(
        st,
        push_pa,
        fence_pa,
        &bad_opcode,
        nv_standin::STATUS_BAD_PUSH,
    )?;

    // (b) a data count that runs past the end of the buffer.
    let truncated = [
        nv_submit::encode_incr(nv_submit::NVC6C0_NO_OPERATION, 2, nv_submit::SUBC_NVC6C0)
            .map_err(|_| "a method header did not encode")?,
        0,
    ];
    expect_refused(
        st,
        push_pa,
        fence_pa,
        &truncated,
        nv_standin::STATUS_BAD_PUSH,
    )?;

    // (c) CHECK_QMD_VERSION disagreeing with SET_QMD_VERSION.
    let mismatch = [
        submit_hdr(nv_submit::NVC6C0_SET_QMD_VERSION)?,
        qmd,
        submit_hdr(nv_submit::NVC6C0_CHECK_QMD_VERSION)?,
        qmd ^ 0x0001_0000,
    ];
    expect_refused(
        st,
        push_pa,
        fence_pa,
        &mismatch,
        nv_standin::STATUS_QMD_VERSION_MISMATCH,
    )?;

    // (d) a notify before the address is set.
    let early_notify = [
        submit_hdr(nv_submit::NVC6C0_SET_OBJECT)?,
        nv_submit::set_object_word(nv_rpc::AMPERE_COMPUTE_A, 0),
        submit_hdr(nv_submit::NVC6C0_NOTIFY)?,
        nv_submit::NOTIFY_TYPE_WRITE_THEN_AWAKEN,
    ];
    expect_refused(
        st,
        push_pa,
        fence_pa,
        &early_notify,
        nv_standin::STATUS_NOTIFY_UNSET,
    )?;

    // (e) a real method the stand-in does not model: NVC6C0_LAUNCH_DMA.
    let unmodelled = [submit_hdr(0x01b0)?, 0];
    expect_refused(
        st,
        push_pa,
        fence_pa,
        &unmodelled,
        nv_standin::STATUS_UNSUPPORTED_METHOD,
    )?;

    // (f) a doorbell for a handle that is not a live compute object. The good
    //     stream is submitted, so only the handle can be what refuses it.
    st.ctl_write(nv_standin::CTL_CHANNEL_HANDLE, 0x999);
    let refused = expect_refused(
        st,
        push_pa,
        fence_pa,
        &words[..used],
        nv_standin::STATUS_NO_CHANNEL,
    );
    st.ctl_write(nv_standin::CTL_CHANNEL_HANDLE, SUBMIT_CHANNEL);
    refused?;
    if st.ctl_read(nv_standin::CTL_CHANNEL_METHODS) != 0 {
        return Err("a refused doorbell left stale per-submit read-backs");
    }

    // (g) a header on a subchannel other than the compute one.
    let bad_subchannel = [
        (nv_submit::OPCODE_INCR << nv_submit::PKHDR_OPCODE_SHIFT)
            | (1 << nv_submit::PKHDR_COUNT_SHIFT)
            | (nv_submit::NVC6C0_NO_OPERATION >> 2),
        0,
    ];
    expect_refused(
        st,
        push_pa,
        fence_pa,
        &bad_subchannel,
        nv_standin::STATUS_BAD_PUSH,
    )?;

    // (h) a data count other than 1 on a modelled method, with both words
    //     present, so truncation is not what refuses it.
    let two_words = [
        nv_submit::encode_incr(nv_submit::NVC6C0_NO_OPERATION, 2, nv_submit::SUBC_NVC6C0)
            .map_err(|_| "a method header did not encode")?,
        0,
        0,
    ];
    expect_refused(
        st,
        push_pa,
        fence_pa,
        &two_words,
        nv_standin::STATUS_BAD_PUSH,
    )?;

    // (i) SET_OBJECT naming Turing's compute class instead of Ampere's.
    let bad_class = [
        submit_hdr(nv_submit::NVC6C0_SET_OBJECT)?,
        nv_submit::set_object_word(0xC5C0, 0),
    ];
    expect_refused(
        st,
        push_pa,
        fence_pa,
        &bad_class,
        nv_standin::STATUS_BAD_PUSH,
    )?;

    // (j) a notify type the header does not publish, with the address set.
    let bad_type = [
        submit_hdr(nv_submit::NVC6C0_SET_NOTIFY_A)?,
        0,
        submit_hdr(nv_submit::NVC6C0_SET_NOTIFY_B)?,
        fence_pa as u32,
        submit_hdr(nv_submit::NVC6C0_NOTIFY)?,
        2,
    ];
    expect_refused(
        st,
        push_pa,
        fence_pa,
        &bad_type,
        nv_standin::STATUS_BAD_PUSH,
    )?;

    // (k) CHECK_QMD_VERSION before SET_QMD_VERSION.
    let check_first = [submit_hdr(nv_submit::NVC6C0_CHECK_QMD_VERSION)?, qmd];
    expect_refused(
        st,
        push_pa,
        fence_pa,
        &check_first,
        nv_standin::STATUS_QMD_VERSION_MISMATCH,
    )?;

    // (l) the one case where a refusal follows a notify that already ran. The
    //     engine executes in order, so the fence write and the completion
    //     interrupt stand and only the refusal is new.
    let latched = [
        submit_hdr(nv_submit::NVC6C0_SET_NOTIFY_A)?,
        0,
        submit_hdr(nv_submit::NVC6C0_SET_NOTIFY_B)?,
        fence_pa as u32,
        submit_hdr(nv_submit::NVC6C0_NOTIFY)?,
        nv_submit::NOTIFY_TYPE_WRITE_THEN_AWAKEN,
        submit_hdr(0x01b0)?,
        0,
    ];
    st.ctl_write(nv_standin::CTL_CHANNEL_CLEAR, 1);
    let before = st.status();
    if before & !nv_standin::STATUS_ARMED != 0 {
        return Err("clearing the channel status bits left another error set");
    }
    let hits = submit_raw(st, push_pa, fence_pa, &latched);
    settle();
    if unsafe { core::ptr::read_volatile(fence_pa as *const u32) } != SUBMIT_FENCE_VALUE {
        return Err("a notify that already ran lost its write when a later method was refused");
    }
    if STANDIN_IRQ_HITS.load(Ordering::Relaxed) != hits + 1 {
        return Err("a notify that already ran lost its interrupt when a later method was refused");
    }
    if st.status() & !before != nv_standin::STATUS_UNSUPPORTED_METHOD {
        return Err("the refusal after a completed notify set the wrong status bits");
    }

    // 9. Teardown: FREE in reverse down to an empty table. `Standin::teardown`
    //    unmaps both BARs; the DMA buffers stay allocated on purpose, exactly
    //    as the queue block does — the device may still DMA to them and these
    //    tests run once at boot.
    for (parent, object, _) in chain.iter().rev() {
        let status = st.free(*parent, *object)?;
        if status != nv_rpc::NV_OK {
            return Err("a reverse FREE was refused");
        }
    }
    Ok(())
}

/// The four NVIDIA GSP stand-in tests, run late.
///
/// They need AP scheduling on: the stand-in's single MSI-X vector is routed to
/// an online non-RT CPU, and a real delivery is only provable once the APs are
/// running — the same reason `run_msix_delivery` runs last. Running them here
/// also keeps their DMA and interrupts out of the RT timing batteries above.
pub fn run_nvidia_standin_late() -> (u32, u32, u32) {
    let mut passed = 0u32;
    let mut failed = 0u32;
    let mut skipped = 0u32;
    let devs = pci::list_devices();
    run_nvidia_msgq_sim(&devs, &mut passed, &mut failed, &mut skipped);
    run_nvidia_rpc_chain_sim(&devs, &mut passed, &mut failed, &mut skipped);
    run_nvidia_submit_sim(&devs, &mut passed, &mut failed, &mut skipped);
    run_nvidia_error_paths_sim(&devs, &mut passed, &mut failed, &mut skipped);
    (passed, failed, skipped)
}

fn run_nvidia_msgq_sim(
    devs: &[pci::PciDevice],
    passed: &mut u32,
    failed: &mut u32,
    skipped: &mut u32,
) {
    crate::kprintln!("[TEST:BEGIN] gpu.nvidia_msgq_sim");
    let mut st = match standin_setup(devs) {
        StandinSetup::Absent => {
            crate::kprintln!(
                "[TEST:SKIP] gpu.nvidia_msgq_sim reason=\"no nv-gsp-standin (1b36:0016) on this machine\""
            );
            *skipped += 1;
            return;
        }
        StandinSetup::Failed(why) => {
            crate::kprintln!("[TEST:FAIL] gpu.nvidia_msgq_sim reason=\"{}\"", why);
            *failed += 1;
            return;
        }
        StandinSetup::Ready(st) => st,
    };
    let header = st.msgq.tx_header();
    let outcome = msgq_sim_body(&mut st);
    match outcome {
        Ok(()) => {
            crate::kprintln!(
                "[TEST:PASS] gpu.nvidia_msgq_sim bdf={:02x}:{:02x}.{} id={:04x}:{:04x} block={}KiB msg_count={} entry_off={} seq={} irq_hits={} events={}",
                st.dev.bus,
                st.dev.dev,
                st.dev.func,
                st.dev.vendor,
                st.dev.device,
                st.block_len >> 10,
                header.map(|h| h.msg_count).unwrap_or(0),
                header.map(|h| h.entry_off).unwrap_or(0),
                st.ctl_read(nv_standin::CTL_SEQ),
                STANDIN_IRQ_HITS.load(Ordering::Relaxed),
                st.ctl_read(nv_standin::CTL_EVENT_COUNT),
            );
            *passed += 1;
        }
        Err(why) => {
            crate::kprintln!("[TEST:FAIL] gpu.nvidia_msgq_sim reason=\"{}\"", why);
            *failed += 1;
        }
    }
    st.teardown();
}

fn run_nvidia_rpc_chain_sim(
    devs: &[pci::PciDevice],
    passed: &mut u32,
    failed: &mut u32,
    skipped: &mut u32,
) {
    crate::kprintln!("[TEST:BEGIN] gpu.nvidia_rpc_chain_sim");
    let mut st = match standin_setup(devs) {
        StandinSetup::Absent => {
            crate::kprintln!(
                "[TEST:SKIP] gpu.nvidia_rpc_chain_sim reason=\"no nv-gsp-standin (1b36:0016) on this machine\""
            );
            *skipped += 1;
            return;
        }
        StandinSetup::Failed(why) => {
            crate::kprintln!("[TEST:FAIL] gpu.nvidia_rpc_chain_sim reason=\"{}\"", why);
            *failed += 1;
            return;
        }
        StandinSetup::Ready(st) => st,
    };
    let outcome = rpc_chain_sim_body(&mut st);
    match outcome {
        Ok(()) => {
            crate::kprintln!(
                "[TEST:PASS] gpu.nvidia_rpc_chain_sim bdf={:02x}:{:02x}.{} id={:04x}:{:04x} chain=root_client>device>subdevice>compute seq={} irq_hits={} last_fn={:#x}",
                st.dev.bus,
                st.dev.dev,
                st.dev.func,
                st.dev.vendor,
                st.dev.device,
                st.ctl_read(nv_standin::CTL_SEQ),
                STANDIN_IRQ_HITS.load(Ordering::Relaxed),
                st.ctl_read(nv_standin::CTL_LAST_FUNCTION),
            );
            *passed += 1;
        }
        Err(why) => {
            crate::kprintln!("[TEST:FAIL] gpu.nvidia_rpc_chain_sim reason=\"{}\"", why);
            *failed += 1;
        }
    }
    st.teardown();
}

fn run_nvidia_submit_sim(
    devs: &[pci::PciDevice],
    passed: &mut u32,
    failed: &mut u32,
    skipped: &mut u32,
) {
    crate::kprintln!("[TEST:BEGIN] gpu.nvidia_submit_sim");
    let mut st = match standin_setup(devs) {
        StandinSetup::Absent => {
            crate::kprintln!(
                "[TEST:SKIP] gpu.nvidia_submit_sim reason=\"no nv-gsp-standin (1b36:0016) on this machine\""
            );
            *skipped += 1;
            return;
        }
        StandinSetup::Failed(why) => {
            crate::kprintln!("[TEST:FAIL] gpu.nvidia_submit_sim reason=\"{}\"", why);
            *failed += 1;
            return;
        }
        StandinSetup::Ready(st) => st,
    };
    let outcome = submit_sim_body(&mut st);
    match outcome {
        Ok(()) => {
            crate::kprintln!(
                "[TEST:PASS] gpu.nvidia_submit_sim bdf={:02x}:{:02x}.{} id={:04x}:{:04x} channel=0x{:x} methods=7 noops=1 notify=1 qmd={:#010x} completions={} irq_hits={} status={:#x}",
                st.dev.bus,
                st.dev.dev,
                st.dev.func,
                st.dev.vendor,
                st.dev.device,
                SUBMIT_CHANNEL,
                nv_submit::nak_qmd_version_word(),
                st.ctl_read(nv_standin::CTL_CHANNEL_COMPLETIONS),
                STANDIN_IRQ_HITS.load(Ordering::Relaxed),
                st.status(),
            );
            *passed += 1;
        }
        Err(why) => {
            crate::kprintln!("[TEST:FAIL] gpu.nvidia_submit_sim reason=\"{}\"", why);
            *failed += 1;
        }
    }
    st.teardown();
}
/// The provoked path set its own status bit and no other: `now & !before` is
/// exactly what this step added, so a later refusal can never pass on an earlier
/// one's bit even though the queue status bits are sticky.
fn status_added(st: &Standin, before: u32, bit: u32) -> Result<(), &'static str> {
    let now = st.status();
    if now & bit == 0 {
        return Err("the provoked path did not set its status bit");
    }
    if now & !before & !bit != 0 {
        return Err("the provoked path set a status bit other than its own");
    }
    Ok(())
}

/// GPU-9 step 10's remaining guest side: `OS_ERROR_LOG` and the stand-in's four
/// queue/DMA status bits.
///
/// Every path is provoked on purpose and asserted by name. The SKIP rule is the
/// same narrow one the other stand-in tests use: only "no 1b36:0016 on this
/// machine". The order matters — each step restores what it broke, and the one
/// that leaves the status ring full runs last.
fn error_paths_sim_body(st: &mut Standin) -> Result<(), &'static str> {
    // 1. OS_ERROR_LOG: the third event body, decoded with the driver's decoder.
    //    The stand-in writes Xid 119 (GSP_RPC_TIMEOUT), no runlist, no channel
    //    and an empty error string, and posting an event trips no status bit.
    let before = st.status();
    st.ctl_write(
        nv_standin::CTL_EVENT_DOORBELL,
        nv_standin::EVENT_DOORBELL_OS_ERROR_LOG,
    );
    let element = st.recv_element()?;
    let (reply, body) = st.decode_rpc(&element)?;
    if reply.function != nv_events::EVENT_OS_ERROR_LOG {
        return Err("the event carried another event number");
    }
    if body.len() != nv_events::OS_ERROR_LOG_BYTES {
        return Err("the OS_ERROR_LOG body is not the fixed 272 bytes");
    }
    let log = nv_events::decode_os_error_log(&body).map_err(|_| "decode_os_error_log refused")?;
    if log.except_type != nv_events::XID_GSP_RPC_TIMEOUT {
        return Err("the OS_ERROR_LOG is not the stand-in's Xid");
    }
    if log.chid != nv_events::INVALID_CHID || log.runlist_id != 0 {
        return Err("the OS_ERROR_LOG is tied to a channel");
    }
    if log.err_string_len != 0 {
        return Err("the OS_ERROR_LOG carries a string the stand-in did not write");
    }
    if st.status() != before {
        return Err("posting an event set a status bit");
    }

    // 2. BAD_MESSAGE: an element whose magic is neither MCTP nor SEEN. The
    //    device consumes it and answers nothing.
    let before = st.status();
    let mut bad = alloc::vec![0u8; nv_standin::ELEMENT_BYTES as usize];
    nv_framing::write_u32(&mut bad, nv_framing::QE_MAGIC_OFFSET, 0xDEAD_BEEF)
        .map_err(|_| "the bad magic did not fit")?;
    st.submit(&bad)?;
    st.doorbell();
    status_added(st, before, nv_standin::STATUS_BAD_MESSAGE)?;

    // 3. BAD_QUEUE_HEADER: a command-queue header that fails the msgqRxLink
    //    checks. The version major is the first field the device validates, so
    //    one word is enough; the original goes back afterwards.
    let before = st.status();
    let header_pa = st.block_pa + st.layout.command_queue_offset;
    let original = unsafe { core::ptr::read_volatile(header_pa as *const u16) };
    unsafe { core::ptr::write_volatile(header_pa as *mut u16, original.wrapping_add(1)) };
    st.doorbell();
    status_added(st, before, nv_standin::STATUS_BAD_QUEUE_HEADER)?;
    unsafe { core::ptr::write_volatile(header_pa as *mut u16, original) };

    // 4. DMA_ERROR: a status-queue base that is not RAM. The device's next arm
    //    writes the status-queue header there and the write fails; the real base
    //    goes back afterwards and the device re-arms on that write.
    let before = st.status();
    let rx_base = st.block_pa + st.layout.status_queue_offset;
    st.ctl_write(nv_standin::CTL_RX_BASE_LO, 0xFF00_0000);
    status_added(st, before, nv_standin::STATUS_DMA_ERROR)?;
    st.ctl_write(nv_standin::CTL_RX_BASE_LO, rx_base as u32);
    st.ctl_write(nv_standin::CTL_RX_BASE_HI, (rx_base >> 32) as u32);
    if st.status() & !before & !nv_standin::STATUS_DMA_ERROR != 0 {
        return Err("re-arming the status queue set another status bit");
    }

    // 5. RX_FULL: more answers than the status ring can hold, because the guest
    //    stops consuming. Batches of 32 keep the command ring from filling
    //    before the device has drained it.
    let before = st.status();
    let status_count = st
        .msgq
        .rx_header()
        .ok_or("no status-queue header")?
        .msg_count;
    let mut rounds = 0u32;
    while st.status() & nv_standin::STATUS_RX_FULL == 0 {
        if rounds == 16 {
            return Err("the status ring never filled");
        }
        for _ in 0..32 {
            st.send_rpc(nv_rpc::RPC_NOP, &[])?;
        }
        st.doorbell();
        rounds += 1;
    }
    status_added(st, before, nv_standin::STATUS_RX_FULL)?;
    // The ring has to fill where its size says it will: 32 answers per doorbell
    // against `status_count` slots, so the `(status_count + 1)`-th answer is
    // the one that fails. Without this a device that set RX_FULL on the first
    // doorbell would still pass the bit check above.
    let expected_rounds = (status_count + 1).div_ceil(32);
    if rounds != expected_rounds {
        return Err("the status ring filled at a different point than its size says");
    }
    crate::kprintln!(
        "nvidia: error paths status={:#x} status_msg_count={} rounds={}",
        st.status(),
        status_count,
        rounds
    );
    Ok(())
}

fn run_nvidia_error_paths_sim(
    devs: &[pci::PciDevice],
    passed: &mut u32,
    failed: &mut u32,
    skipped: &mut u32,
) {
    crate::kprintln!("[TEST:BEGIN] gpu.nvidia_error_paths_sim");
    let mut st = match standin_setup(devs) {
        StandinSetup::Absent => {
            crate::kprintln!(
                "[TEST:SKIP] gpu.nvidia_error_paths_sim reason=\"no nv-gsp-standin (1b36:0016) on this machine\""
            );
            *skipped += 1;
            return;
        }
        StandinSetup::Failed(why) => {
            crate::kprintln!("[TEST:FAIL] gpu.nvidia_error_paths_sim reason=\"{}\"", why);
            *failed += 1;
            return;
        }
        StandinSetup::Ready(st) => st,
    };
    let outcome = error_paths_sim_body(&mut st);
    match outcome {
        Ok(()) => {
            crate::kprintln!(
                "[TEST:PASS] gpu.nvidia_error_paths_sim bdf={:02x}:{:02x}.{} id={:04x}:{:04x} os_error_log=xid119 status={:#x} seq={}",
                st.dev.bus,
                st.dev.dev,
                st.dev.func,
                st.dev.vendor,
                st.dev.device,
                st.status(),
                st.ctl_read(nv_standin::CTL_SEQ),
            );
            *passed += 1;
        }
        Err(why) => {
            crate::kprintln!("[TEST:FAIL] gpu.nvidia_error_paths_sim reason=\"{}\"", why);
            *failed += 1;
        }
    }
    st.teardown();
}
