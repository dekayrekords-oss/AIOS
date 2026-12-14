//! Intel VT-d DMA remapping.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::lock_src::KernelLock;
use crate::sync_diag::IrqDiagSpinLock;

use crate::acpi;
use crate::mm::{self, PAGE_SIZE};

const REG_CAP: u64 = 0x08;
const REG_GCMD: u64 = 0x18;
const REG_GSTS: u64 = 0x1c;
const REG_RTADDR: u64 = 0x20;
const REG_CCMD: u64 = 0x28;
const REG_FSTS: u64 = 0x34;
const REG_IOTLB: u64 = 0xf8;
const GCMD_TE: u32 = 1 << 31;
const GCMD_SRTP: u32 = 1 << 30;
const GSTS_TES: u32 = 1 << 31;
const GSTS_RTPS: u32 = 1 << 30;
const CCMD_ICC: u64 = 1 << 63;
const CCMD_CIRG_GLOBAL: u64 = 1 << 61;
const CCMD_CIRG_DEVICE: u64 = 3 << 61;
const CCMD_SID_SHIFT: u32 = 16;
const IOTLB_IVT: u64 = 1 << 63;
const IOTLB_GLOBAL: u64 = 1 << 60;
const ROOT_PRESENT: u64 = 1;
const CTX_PRESENT: u64 = 1;
const CTX_TT_TRANSLATE: u64 = 0;
const CTX_DID_MASK: u64 = 0xffff;
const CTX_DID_SHIFT: u32 = 8;
const CTX_AW_SHIFT: u32 = 0;
const PTE_PRESENT: u64 = 1;
const PTE_READ: u64 = 1;
const PTE_WRITE: u64 = 1 << 1;
const ADDRESS_MASK: u64 = 0x000f_ffff_ffff_f000;

const AMD_REG_DEVICE_TABLE: u64 = 0x00;
const AMD_REG_COMMAND_BASE: u64 = 0x08;
const AMD_REG_EVENT_BASE: u64 = 0x10;
const AMD_REG_CONTROL: u64 = 0x18;
const AMD_REG_COMMAND_HEAD: u64 = 0x2000;
const AMD_REG_COMMAND_TAIL: u64 = 0x2008;
const AMD_REG_EVENT_HEAD: u64 = 0x2010;
const AMD_REG_EVENT_TAIL: u64 = 0x2018;
const AMD_REG_STATUS: u64 = 0x2020;
const AMD_CONTROL_ENABLE: u64 = 1 << 0;
const AMD_CONTROL_EVENT_LOG_ENABLE: u64 = 1 << 2;
const AMD_CONTROL_COMMAND_BUFFER_ENABLE: u64 = 1 << 12;
const AMD_DTE_VALID: u64 = 1 << 0;
const AMD_DTE_TRANSLATION_VALID: u64 = 1 << 1;
const AMD_DTE_MODE_SHIFT: u32 = 9;
const AMD_DTE_MODE_4_LEVEL: u64 = 4;
const AMD_COMMAND_COMPLETION_WAIT: u64 = 0x01 << 60;
const AMD_COMMAND_INVALIDATE_DEVICE: u64 = 0x02 << 60;
const AMD_COMMAND_INVALIDATE_ALL: u64 = 0x08 << 60;
const AMD_EVENT_OVERFLOW: u64 = 1 << 0;

#[derive(Clone, Debug)]
pub struct VtdDeviceScope { pub bus: u8, pub dev: u8, pub func: u8 }

#[derive(Clone, Debug)]
pub struct VtdUnit {
    pub register_base: u64,
    pub segment_number: u16,
    pub include_all: bool,
    pub device_scopes: Vec<VtdDeviceScope>,
    root_table_phys: u64,
    context_tables: [Option<u64>; 256],
    slpt_root: Option<u64>,
    address_width: u64,
    initialized: bool,
}

struct AmdviUnit {
    register_base: u64,
    segment_number: u16,
    device_table: u64,
    page_table: Option<u64>,
    command_buffer: u64,
    event_log: u64,
    completion: u64,
    command_tail: u32,
    completion_value: u64,
    initialized: bool,
}

impl AmdviUnit {
    fn new(register_base: u64, segment_number: u16) -> Self {
        Self { register_base, segment_number, device_table: 0, page_table: None,
            command_buffer: 0, event_log: 0, completion: 0, command_tail: 0,
            completion_value: 0, initialized: false }
    }
    #[inline] fn read64(&self, offset: u64) -> u64 { unsafe { core::ptr::read_volatile((self.register_base + offset) as *const u64) } }
    #[inline] fn write64(&self, offset: u64, value: u64) { unsafe { core::ptr::write_volatile((self.register_base + offset) as *mut u64, value) } }
    #[inline] fn read32(&self, offset: u64) -> u32 { unsafe { core::ptr::read_volatile((self.register_base + offset) as *const u32) } }
    #[inline] fn write32(&self, offset: u64, value: u32) { unsafe { core::ptr::write_volatile((self.register_base + offset) as *mut u32, value) } }
    fn init(&mut self) -> Result<(), &'static str> {
        if self.initialized { return Ok(()) }
        mm::vmm::map_identity(mm::kernel_pml4(), self.register_base, self.register_base + 0x3000, mm::PAGE_FLAGS::PRESENT | mm::PAGE_FLAGS::WRITABLE)?;
        self.device_table = alloc_zeroed_pages(512)?;
        self.command_buffer = alloc_zeroed_page()?;
        self.event_log = alloc_zeroed_page()?;
        self.completion = alloc_zeroed_page()?;
        self.write64(AMD_REG_DEVICE_TABLE, self.device_table | 2047);
        self.write64(AMD_REG_COMMAND_BASE, self.command_buffer | (8 << 56));
        self.write64(AMD_REG_EVENT_BASE, self.event_log | (8 << 56));
        self.write64(AMD_REG_COMMAND_HEAD, 0);
        self.write64(AMD_REG_COMMAND_TAIL, 0);
        self.write64(AMD_REG_EVENT_HEAD, 0);
        self.write64(AMD_REG_EVENT_TAIL, 0);
        self.write64(AMD_REG_CONTROL, AMD_CONTROL_ENABLE | AMD_CONTROL_EVENT_LOG_ENABLE | AMD_CONTROL_COMMAND_BUFFER_ENABLE);
        for _ in 0..1_000_000 {
            if self.read64(AMD_REG_CONTROL) & AMD_CONTROL_ENABLE != 0 { self.initialized = true; break }
            core::hint::spin_loop();
        }
        if !self.initialized { return Err("AMD-Vi translation enable timed out") }
        crate::kprintln!("AMD-Vi: IVHD base=0x{:016x} segment={} device_table=0x{:016x}", self.register_base, self.segment_number, self.device_table);
        Ok(())
    }
    fn map_page(&mut self, iova: u64, pa: u64, read: bool, write: bool) -> Result<(), &'static str> {
        let root = match self.page_table { Some(root) => root, None => { let root = alloc_zeroed_page()?; self.page_table = Some(root); root } };
        let pdpt = amd_table_child(root, ((iova >> 39) & 0x1ff) as usize, 3)?;
        let pd = amd_table_child(pdpt, ((iova >> 30) & 0x1ff) as usize, 2)?;
        let pt = amd_table_child(pd, ((iova >> 21) & 0x1ff) as usize, 1)?;
        let index = ((iova >> 12) & 0x1ff) as usize;
        let mut flags = PTE_PRESENT; if read { flags |= 1 << 61 } if write { flags |= 1 << 62 }
        unsafe { core::ptr::write_volatile((pt as *mut u64).add(index), (pa & ADDRESS_MASK) | flags) }
        Ok(())
    }
    fn unmap_page(&mut self, iova: u64) {
        let Some(root) = self.page_table else { return };
        let Some(pdpt) = table_child_existing(root, ((iova >> 39) & 0x1ff) as usize) else { return };
        let Some(pd) = table_child_existing(pdpt, ((iova >> 30) & 0x1ff) as usize) else { return };
        let Some(pt) = table_child_existing(pd, ((iova >> 21) & 0x1ff) as usize) else { return };
        unsafe { core::ptr::write_volatile((pt as *mut u64).add(((iova >> 12) & 0x1ff) as usize), 0) }
    }
    fn configure_device(&mut self, bus: u8, dev: u8, func: u8) -> Result<(), &'static str> {
        let root = self.page_table.ok_or("missing AMD-Vi page table")?;
        let device_id = ((bus as usize) << 8) | ((dev as usize) << 3) | func as usize;
        let entry = (self.device_table + device_id as u64 * 32) as *mut u64;
        unsafe {
            core::ptr::write_volatile(entry, (root & ADDRESS_MASK) | AMD_DTE_VALID | AMD_DTE_TRANSLATION_VALID | (AMD_DTE_MODE_4_LEVEL << AMD_DTE_MODE_SHIFT) | (1 << 61) | (1 << 62));
            core::ptr::write_volatile(entry.add(1), 1);
        }
        self.write64(AMD_REG_CONTROL, AMD_CONTROL_ENABLE | AMD_CONTROL_EVENT_LOG_ENABLE | AMD_CONTROL_COMMAND_BUFFER_ENABLE);
        self.invalidate(device_id as u16)
    }
    fn push_command(&mut self, first: u64, second: u64) {
        let slot = (self.command_tail as usize / 16) % 256;
        unsafe {
            let command = (self.command_buffer + slot as u64 * 16) as *mut u64;
            core::ptr::write_volatile(command, first);
            core::ptr::write_volatile(command.add(1), second);
        }
        self.command_tail = ((self.command_tail as usize + 16) % 4096) as u32;
    }
    fn invalidate(&mut self, device_id: u16) -> Result<(), &'static str> {
        self.push_command(AMD_COMMAND_INVALIDATE_DEVICE | device_id as u64, 0);
        self.push_command(AMD_COMMAND_INVALIDATE_ALL, 0);
        self.completion_value = self.completion_value.wrapping_add(1);
        unsafe { core::ptr::write_volatile(self.completion as *mut u64, 0) }
        self.push_command(AMD_COMMAND_COMPLETION_WAIT | 1 | (self.completion & ADDRESS_MASK), self.completion_value);
        self.write64(AMD_REG_COMMAND_TAIL, self.command_tail as u64);
        for _ in 0..1_000_000 {
            let complete = unsafe { core::ptr::read_volatile(self.completion as *const u64) } == self.completion_value;
            if self.read32(AMD_REG_COMMAND_HEAD) == self.command_tail && complete { return Ok(()) }
            core::hint::spin_loop();
        }
        crate::kprintln!("AMD-Vi command timeout head=0x{:x} tail=0x{:x} status=0x{:x}", self.read32(AMD_REG_COMMAND_HEAD), self.command_tail, self.read64(AMD_REG_STATUS));
        Err("AMD-Vi command-buffer invalidation timed out")
    }
    fn fault_logged(&self) -> bool {
        self.read32(AMD_REG_EVENT_HEAD) != self.read32(AMD_REG_EVENT_TAIL) || self.read64(AMD_REG_STATUS) & AMD_EVENT_OVERFLOW != 0
    }
}

impl VtdUnit {
    fn new(register_base: u64, segment_number: u16, include_all: bool, device_scopes: Vec<VtdDeviceScope>) -> Self {
        Self { register_base, segment_number, include_all, device_scopes, root_table_phys: 0,
            context_tables: [const { None }; 256], slpt_root: None, address_width: 2, initialized: false }
    }
    fn manages(&self, segment: u16, bus: u8, dev: u8, func: u8) -> bool {
        self.segment_number == segment && (self.include_all || self.device_scopes.iter().any(|s| s.bus == bus && s.dev == dev && s.func == func))
    }
    #[inline] fn read32(&self, offset: u64) -> u32 { unsafe { core::ptr::read_volatile((self.register_base + offset) as *const u32) } }
    #[inline] fn read64(&self, offset: u64) -> u64 { unsafe { core::ptr::read_volatile((self.register_base + offset) as *const u64) } }
    #[inline] fn write32(&self, offset: u64, value: u32) { unsafe { core::ptr::write_volatile((self.register_base + offset) as *mut u32, value) } }
    #[inline] fn write64(&self, offset: u64, value: u64) { unsafe { core::ptr::write_volatile((self.register_base + offset) as *mut u64, value) } }
    fn wait_status(&self, bit: u32, want_set: bool) -> Result<(), &'static str> {
        for _ in 0..1_000_000 { if (self.read32(REG_GSTS) & bit != 0) == want_set { return Ok(()) } core::hint::spin_loop(); }
        Err("VT-d status transition timed out")
    }
    fn invalidate_global(&self) -> Result<(), &'static str> {
        self.write64(REG_CCMD, CCMD_CIRG_GLOBAL | CCMD_ICC);
        for _ in 0..1_000_000 {
            if self.read64(REG_CCMD) & CCMD_ICC == 0 { return Ok(()) }
            core::hint::spin_loop();
        }
        Err("VT-d global context invalidation timed out")
    }
    fn invalidate_device(&self, bus: u8, dev: u8, func: u8) -> Result<(), &'static str> {
        let sid = ((bus as u64) << 8) | ((dev as u64) << 3) | func as u64;
        self.write64(REG_CCMD, (sid << CCMD_SID_SHIFT) | CCMD_CIRG_DEVICE | CCMD_ICC);
        for _ in 0..1_000_000 {
            if self.read64(REG_CCMD) & CCMD_ICC == 0 { return Ok(()) }
            core::hint::spin_loop();
        }
        Err("VT-d device context invalidation timed out")
    }
    fn invalidate_iotlb(&self) {
        self.write64(REG_IOTLB, IOTLB_IVT | IOTLB_GLOBAL);
        for _ in 0..1_000_000 { if self.read64(REG_IOTLB) & IOTLB_IVT == 0 { break } core::hint::spin_loop(); }
    }
    fn init(&mut self) -> Result<(), &'static str> {
        if self.initialized { return Ok(()) }
        mm::vmm::map_identity(mm::kernel_pml4(), self.register_base, self.register_base + PAGE_SIZE, mm::PAGE_FLAGS::PRESENT | mm::PAGE_FLAGS::WRITABLE)?;
        let cap = self.read64(REG_CAP);
        let sagaw = ((cap >> 8) & 0x1f) as u8;
        self.address_width = if sagaw & (1 << 2) != 0 { 2 } else if sagaw & (1 << 1) != 0 { 1 } else { 0 };
        self.root_table_phys = alloc_zeroed_page()?;
        self.write64(REG_RTADDR, self.root_table_phys & ADDRESS_MASK);
        self.write32(REG_GCMD, GCMD_SRTP); self.wait_status(GSTS_RTPS, true).map_err(|_| "VT-d root pointer transition timed out")?;
        self.invalidate_global().map_err(|_| "VT-d global invalidation timed out")?;
        self.write32(REG_GCMD, GCMD_TE); self.wait_status(GSTS_TES, true).map_err(|_| "VT-d translation enable timed out")?;
        self.initialized = true;
        crate::kprintln!("VT-d: DRHD base=0x{:016x} segment={} root=0x{:016x} gaw={}", self.register_base, self.segment_number, self.root_table_phys, 30 + self.address_width * 9);
        Ok(())
    }
    fn context_table(&mut self, bus: u8) -> Result<u64, &'static str> {
        if let Some(table) = self.context_tables[bus as usize] { return Ok(table) }
        let table = alloc_zeroed_page()?;
        unsafe { core::ptr::write_volatile((self.root_table_phys + bus as u64 * 8) as *mut u64, table | ROOT_PRESENT) }
        self.context_tables[bus as usize] = Some(table); Ok(table)
    }
    fn configure_device(&mut self, bus: u8, dev: u8, func: u8) -> Result<(), &'static str> {
        let table = self.context_table(bus)?;
        let index = ((dev as u64) << 3) | func as u64;
        let low = CTX_PRESENT | CTX_TT_TRANSLATE | (self.slpt_root.ok_or("missing SLPT")? & ADDRESS_MASK);
        let high = ((1 & CTX_DID_MASK) << CTX_DID_SHIFT) | (self.address_width << CTX_AW_SHIFT);
        unsafe { let entry = (table + index * 16) as *mut u64; core::ptr::write_volatile(entry, low); core::ptr::write_volatile(entry.add(1), high); }
        self.invalidate_device(bus, dev, func)?;
        self.invalidate_iotlb();
        Ok(())
    }
    fn map_page(&mut self, iova: u64, pa: u64, read: bool, write: bool) -> Result<(), &'static str> {
        let root = match self.slpt_root { Some(root) => root, None => { let root = alloc_zeroed_page()?; self.slpt_root = Some(root); root } };
        let pdpt = table_child(root, ((iova >> 39) & 0x1ff) as usize)?;
        let pd = table_child(pdpt, ((iova >> 30) & 0x1ff) as usize)?;
        let pt = table_child(pd, ((iova >> 21) & 0x1ff) as usize)?;
        let index = ((iova >> 12) & 0x1ff) as usize;
        let mut flags = PTE_PRESENT; if read { flags |= PTE_READ } if write { flags |= PTE_WRITE }
        unsafe { core::ptr::write_volatile((pt as *mut u64).add(index), (pa & ADDRESS_MASK) | flags) }
        Ok(())
    }
    fn unmap_page(&mut self, iova: u64) {
        let Some(root) = self.slpt_root else { return };
        let Some(pdpt) = table_child_existing(root, ((iova >> 39) & 0x1ff) as usize) else { return };
        let Some(pd) = table_child_existing(pdpt, ((iova >> 30) & 0x1ff) as usize) else { return };
        let Some(pt) = table_child_existing(pd, ((iova >> 21) & 0x1ff) as usize) else { return };
        unsafe { core::ptr::write_volatile((pt as *mut u64).add(((iova >> 12) & 0x1ff) as usize), 0) }
    }
}

fn alloc_zeroed_page() -> Result<u64, &'static str> {
    let frame = mm::alloc_frame().ok_or("VT-d page-table allocation failed")?;
    unsafe { core::ptr::write_bytes(frame.start as *mut u8, 0, PAGE_SIZE as usize) }
    Ok(frame.start)
}
fn alloc_zeroed_pages(count: usize) -> Result<u64, &'static str> {
    let frame = mm::alloc_frame_range(count as u64).ok_or("IOMMU page-table allocation failed")?;
    unsafe { core::ptr::write_bytes(frame.start as *mut u8, 0, count * PAGE_SIZE as usize) }
    Ok(frame.start)
}
fn table_child(parent: u64, index: usize) -> Result<u64, &'static str> {
    let slot = (parent as *mut u64).wrapping_add(index); let old = unsafe { core::ptr::read_volatile(slot) };
    if old & PTE_PRESENT != 0 { return Ok(old & ADDRESS_MASK) }
    let child = alloc_zeroed_page()?; unsafe { core::ptr::write_volatile(slot, child | PTE_PRESENT | PTE_READ | PTE_WRITE) }; Ok(child)
}
fn amd_table_child(parent: u64, index: usize, next_level: u64) -> Result<u64, &'static str> {
    let slot = (parent as *mut u64).wrapping_add(index); let old = unsafe { core::ptr::read_volatile(slot) };
    if old & PTE_PRESENT != 0 { return Ok(old & ADDRESS_MASK) }
    let child = alloc_zeroed_page()?;
    unsafe { core::ptr::write_volatile(slot, child | PTE_PRESENT | (1 << 61) | (1 << 62) | (next_level << 9)) }
    Ok(child)
}
fn table_child_existing(parent: u64, index: usize) -> Option<u64> {
    let old = unsafe { core::ptr::read_volatile((parent as *const u64).add(index)) }; (old & PTE_PRESENT != 0).then_some(old & ADDRESS_MASK)
}

/// Both unit tables live behind one interrupt-safe spin lock, class
/// `iommu` at rank 0 (`docs/lock-ordering.md`), so every read and every
/// mutation is mutually exclusive with `init` and with each other (A25-215).
///
/// The invariant this relies on: `IOMMU_STATE` is the single reader and
/// writer of the unit vectors. `INIT_DONE` and `IOMMU_KIND` remain as
/// *published hints* — an acquire on `INIT_DONE` observes a completed
/// initialization and one on `IOMMU_KIND` selects the backend — but
/// neither is ever touched to reach a vector: selection reads the atomic,
/// access takes the lock, and `init_*` stores both release-published while
/// holding it, so a caller that observes `INIT_DONE == true` sees fully
/// built units. The lock is IRQ-masking because these entry points are
/// public and their callers' interrupt context is not provably excluded;
/// the unit `init` handshakes poll hardware with the guard held, which is
/// bounded, and the console path is the innermost, owner-reentrant lock
/// (lock-context-matrix §6), so a boot-time print under the guard cannot
/// deadlock. Report paths copy the fields they print while locked and log
/// after the guard drops.
struct IommuUnits {
    intel: Option<Vec<VtdUnit>>,
    amd: Option<Vec<AmdviUnit>>,
}

impl IommuUnits {
    const EMPTY: Self = Self { intel: None, amd: None };
}

static IOMMU_STATE: IrqDiagSpinLock<IommuUnits, KernelLock> =
    IrqDiagSpinLock::new_named("iommu.units", IommuUnits::EMPTY);

static INIT_DONE: AtomicBool = AtomicBool::new(false);
static IOMMU_KIND: AtomicBool = AtomicBool::new(false);

pub fn is_vtd_initialized() -> bool { INIT_DONE.load(Ordering::Acquire) }

/// Parse the DMAR table and initialize every DRHD unit. The caller holds
/// `IOMMU_STATE`; a failure leaves the locked state untouched.
fn init_intel_units() -> Result<Vec<VtdUnit>, &'static str> {
    let drhds = acpi::parse_dmar().ok_or("no DMAR table")?;
    let mut units = Vec::new();
    for drhd in drhds {
        let scopes = drhd.device_scopes.iter().filter(|s| s.scope_type == 1).map(|s| VtdDeviceScope { bus: s.start_bus, dev: s.device, func: s.function }).collect();
        let mut unit = VtdUnit::new(drhd.register_base, drhd.segment_number, drhd.include_all, scopes);
        unit.init()?; units.push(unit);
    }
    Ok(units)
}

pub fn init_vtd() -> Result<(), &'static str> {
    let mut guard = IOMMU_STATE.lock();
    if INIT_DONE.load(Ordering::Acquire) { return Ok(()) }
    let units = init_intel_units()?;
    guard.intel = Some(units);
    INIT_DONE.store(true, Ordering::Release);
    crate::kprintln!("VT-d: initialized");
    Ok(())
}

pub fn init_iommu() -> Result<(), &'static str> {
    let mut guard = IOMMU_STATE.lock();
    if INIT_DONE.load(Ordering::Acquire) { return Ok(()) }
    if let Some(ivhds) = acpi::parse_ivrs() {
        let mut units = Vec::new();
        for ivhd in ivhds {
            let mut unit = AmdviUnit::new(ivhd.register_base, ivhd.segment_number);
            unit.init()?;
            units.push(unit);
        }
        guard.amd = Some(units);
        IOMMU_KIND.store(true, Ordering::Release);
        INIT_DONE.store(true, Ordering::Release);
        crate::kprintln!("AMD-Vi: initialized");
        Ok(())
    } else {
        let units = init_intel_units()?;
        guard.intel = Some(units);
        INIT_DONE.store(true, Ordering::Release);
        crate::kprintln!("VT-d: initialized");
        Ok(())
    }
}

fn with_unit<R>(segment: u16, bus: u8, dev: u8, func: u8, f: impl FnOnce(&mut VtdUnit) -> Result<R, &'static str>) -> Result<R, &'static str> {
    let mut guard = IOMMU_STATE.lock();
    let units = guard.intel.as_mut().ok_or("VT-d is not initialized")?;
    let unit = units.iter_mut().find(|u| u.manages(segment, bus, dev, func)).ok_or("no VT-d unit for device")?;
    f(unit)
}

pub fn map_dma(segment: u16, bus: u8, dev: u8, func: u8, iova: u64, pa: u64, len: u64, read: bool, write: bool) -> Result<(), &'static str> {
    if IOMMU_KIND.load(Ordering::Acquire) {
        if len == 0 || iova % PAGE_SIZE != pa % PAGE_SIZE { return Err("AMD-Vi DMA mapping is not page aligned") }
        let mut guard = IOMMU_STATE.lock();
        let units = guard.amd.as_mut().ok_or("AMD-Vi is not initialized")?;
        let unit = units.iter_mut().find(|u| u.segment_number == segment).ok_or("no AMD-Vi unit for device")?;
        let first_iova = iova & !(PAGE_SIZE - 1); let first_pa = pa & !(PAGE_SIZE - 1);
        let pages = (len + (iova - first_iova) + PAGE_SIZE - 1) / PAGE_SIZE;
        for n in 0..pages { unit.map_page(first_iova + n * PAGE_SIZE, first_pa + n * PAGE_SIZE, read, write)?; }
        unit.configure_device(bus, dev, func)
    } else {
    if len == 0 || iova % PAGE_SIZE != pa % PAGE_SIZE { return Err("VT-d DMA mapping is not page aligned") }
    with_unit(segment, bus, dev, func, |unit| {
        let first_iova = iova & !(PAGE_SIZE - 1); let first_pa = pa & !(PAGE_SIZE - 1);
        let pages = (len + (iova - first_iova) + PAGE_SIZE - 1) / PAGE_SIZE;
        for n in 0..pages { unit.map_page(first_iova + n * PAGE_SIZE, first_pa + n * PAGE_SIZE, read, write)?; }
        unit.configure_device(bus, dev, func)
    })
    }
}
pub fn unmap_dma(segment: u16, bus: u8, dev: u8, func: u8, iova: u64, len: u64) -> Result<(), &'static str> {
    if IOMMU_KIND.load(Ordering::Acquire) {
        let mut guard = IOMMU_STATE.lock();
        let units = guard.amd.as_mut().ok_or("AMD-Vi is not initialized")?;
        let unit = units.iter_mut().find(|u| u.segment_number == segment).ok_or("no AMD-Vi unit for device")?;
        let first = iova & !(PAGE_SIZE - 1); let pages = (len + (iova - first) + PAGE_SIZE - 1) / PAGE_SIZE;
        for n in 0..pages { unit.unmap_page(first + n * PAGE_SIZE) }
        unit.invalidate(((bus as u16) << 8) | ((dev as u16) << 3) | func as u16)
    } else {
    with_unit(segment, bus, dev, func, |unit| {
        let first = iova & !(PAGE_SIZE - 1); let pages = (len + (iova - first) + PAGE_SIZE - 1) / PAGE_SIZE;
        for n in 0..pages { unit.unmap_page(first + n * PAGE_SIZE) } unit.invalidate_device(bus, dev, func)
    })
    }
}
pub fn fault_status() -> u32 {
    let guard = IOMMU_STATE.lock();
    if IOMMU_KIND.load(Ordering::Acquire) {
        return guard.amd.as_ref().map(|units| units.iter().fold(0, |status, unit| status | unit.read64(AMD_REG_STATUS) as u32)).unwrap_or(0)
    }
    let Some(units) = guard.intel.as_ref() else { return 0 };
    units.iter().fold(0, |status, unit| status | unit.read32(REG_FSTS))
}
/// Copy the AMD-Vi unit fields a report prints, under the guard; logging
/// happens after it drops (A25-215).
fn amd_report_snapshot() -> Option<Vec<(u64, u16, bool)>> {
    let guard = IOMMU_STATE.lock();
    guard.amd.as_ref().map(|units| units.iter().map(|unit| (unit.register_base, unit.segment_number, unit.initialized)).collect())
}
/// The Intel counterpart of [`amd_report_snapshot`]: register base,
/// segment, initialized, include_all and the device-scope count.
fn intel_report_snapshot() -> Option<Vec<(u64, u16, bool, bool, usize)>> {
    let guard = IOMMU_STATE.lock();
    guard.intel.as_ref().map(|units| units.iter().map(|unit| (unit.register_base, unit.segment_number, unit.initialized, unit.include_all, unit.device_scopes.len())).collect())
}
pub fn report_faults() -> bool {
    if IOMMU_KIND.load(Ordering::Acquire) {
        let logged = {
            let guard = IOMMU_STATE.lock();
            guard.amd.as_ref().map(|units| units.iter().any(AmdviUnit::fault_logged)).unwrap_or(false)
        };
        if logged { crate::kprintln!("[IOMMU] AMD-Vi DMA fault event logged"); }
        return logged;
    }
    let status = fault_status(); if status != 0 { crate::kprintln!("[IOMMU] DMA fault status=0x{:08x}", status); true } else { false }
}
pub fn report_vtd() {
    if IOMMU_KIND.load(Ordering::Acquire) {
        match amd_report_snapshot() {
            Some(rows) => for (base, segment, initialized) in rows { crate::kprintln!("AMD-Vi: IVHD base=0x{:016x} segment={} init={}", base, segment, initialized); },
            None => crate::kprintln!("AMD-Vi: not initialized"),
        }
        return;
    }
    match intel_report_snapshot() {
        Some(rows) => for (base, segment, initialized, include_all, scopes) in rows { crate::kprintln!("VT-d: DRHD base=0x{:016x} segment={} init={} include_all={} scopes={}", base, segment, initialized, include_all, scopes); },
        None => crate::kprintln!("VT-d: not initialized"),
    }
}

pub struct Backend;

pub fn backend() -> Backend { Backend }

impl crate::iommu::IommuBackend for Backend {
    fn init(&self) -> Result<(), &'static str> { init_iommu() }
    fn is_initialized(&self) -> bool { is_vtd_initialized() }
    fn map_dma(&self, dev: crate::iommu::IommuDevId, iova: u64, pa: u64, len: u64, attrs: crate::iommu::DmaAttrs) -> Result<(), &'static str> {
        map_dma(dev.segment, dev.bus, dev.dev, dev.func, iova, pa, len, attrs.read, attrs.write)
    }
    fn unmap_dma(&self, dev: crate::iommu::IommuDevId, iova: u64, len: u64) -> Result<(), &'static str> {
        unmap_dma(dev.segment, dev.bus, dev.dev, dev.func, iova, len)
    }
    fn report(&self) { report_vtd() }
    fn fault_status(&self) -> u32 { fault_status() }
    fn report_faults(&self) -> bool { report_faults() }
}
