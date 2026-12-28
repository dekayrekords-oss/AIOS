//! Only selected by the opt-in QEMU camera desktop. The CPU back buffer
//! is authoritative. Reuse the PCI BAR mapper for the three hidden pages.
use super::scanout::{self, Chain, Device, Rect, BASE, FRAME, HEIGHT, PAGES, WIDTH};
use super::{graphics, wm, CrateFormat, GopFormat, ScreenInfo, SubRect};
use crate::bootcfg::{find_file, FwCfgPort};
use crate::hardware::pci;
use core::sync::atomic::{fence, AtomicBool, AtomicU32, AtomicU64, Ordering};

static MAPPING: AtomicU64 = AtomicU64::new(0);
static LOCKED: crate::sync::SpinLock<Chain> = crate::sync::SpinLock::new(Chain::new());
static COUNT: AtomicU32 = AtomicU32::new(0);
static RECEIPT: AtomicU32 = AtomicU32::new(0);
static SEEDED: AtomicBool = AtomicBool::new(false);
static FAULT: AtomicBool = AtomicBool::new(false);
static REPORTED: AtomicBool = AtomicBool::new(false);


// Only the simulated onboard servo workload defers success announcements.
// The BSP is the sole compositor. Capture actual page IDs after submit()
// succeeds, even if two presents occur between calls to report(). Never
// infer a successful page from the ordinal alone. The first stays live.
static MILESTONES: [AtomicU32; 32] = [const { AtomicU32::new(0) }; 32];
static RETIRED: AtomicBool = AtomicBool::new(false);

fn milestone(n: u32) -> Option<usize> {
    match n {
        2 => Some(0),
        3 => Some(1),
        v if v >= 4 && v.is_power_of_two() => Some(v.trailing_zeros() as usize),
        _ => None,
    }
}

pub(in crate::desktop) fn retire_flips() {
    if !super::super::robot_port::servo() || RETIRED.swap(true, Ordering::AcqRel) {
        return;
    }
    let count = COUNT.load(Ordering::Acquire);
    crate::kprintln!("[SCANOUT] retired transfers={}", count);
    for (slot, entry) in MILESTONES.iter().enumerate() {
        let value = entry.load(Ordering::Acquire);
        if value != 0 {
            let n = if slot < 2 { slot as u32 + 2 } else { 1u32 << slot };
            crate::kprintln!("[SCANOUT] flip={} page={}", n, value);
        }
    }
}

fn out(port: u16, word: u16) {
    // SAFETY: fixed DISPI ports on the checked, explicitly requested virtual VGA.
    unsafe {
        core::arch::asm!("out dx, ax", in("dx") port, in("ax") word, options(nostack, preserves_flags));
    }
}

fn read(index: u16) -> u16 {
    out(0x1ce, index);
    let word: u16;
    // SAFETY: same device, exclusively on the boot/compositor path.
    unsafe {
        core::arch::asm!("in ax, dx", in("dx") 0x1cfu16, out("ax") word, options(nostack, preserves_flags));
    }
    word
}

fn in_kernel() -> bool {
    // SAFETY: read the active page-table base only, in the x86_64 kernel.
    let cr3 = unsafe { crate::mm::vmm::read_cr3() };
    cr3 != 0 && cr3 == crate::mm::kernel_pml4()
}

fn attach() -> Option<u64> {
    let d = graphics::descriptor()?;
    if !in_kernel()
        || d.phys_addr != BASE
        || d.width != WIDTH
        || d.height != HEIGHT
        || d.stride != WIDTH
        || d.size_bytes != FRAME
        || d.format != GopFormat::Bgr
        || d.validate().is_err()
    {
        return None;
    }
    let pci = [0, 4, 8, 16].map(|reg| pci::read_config_u32(0, 2, 0, reg));
    if pci[0] != 0x1111_1234
        || pci[1] & 3 != 3
        || pci[2] >> 8 != 0x030000
        || pci[3] & !8 != BASE as u32
    {
        return None;
    }
    let regs = core::array::from_fn(|i| read(i as u16));
    if !scanout::allowed(pci, regs) {
        return None;
    }
    // Page-aligned disjoint suffix. No cache-type alias with GOP. The
    // reserved mapping lives until poweroff and is never handed to userspace.
    pci::map_bar(BASE + FRAME as u64, (PAGES * FRAME) as u64, false)
}

pub(crate) fn configure(port: &mut impl FwCfgPort) {
    let Some(f) = find_file(port, "opt/aios.scanout") else {
        return;
    };
    if !matches!(f.size, 7 | 8)
        || f.select > u16::MAX as u32
        || MAPPING.load(Ordering::Acquire) != 0
    {
        return;
    }
    port.select(f.select as u16);
    let mut flag = [0u8; 8];
    let bytes = &mut flag[..f.size as usize];
    for b in bytes.iter_mut() {
        *b = port.read_byte();
    }
    if !scanout::requested(bytes) {
        return;
    }
    if let Some(addr) = attach() {
        MAPPING.store(addr, Ordering::Release);
        crate::kprintln!("[SCANOUT] page-v1 attached 1280x800x32 hidden=3");
    } else {
        crate::kprintln!("[SCANOUT] refused page-v1");
    }
}

struct Vga<'a> {
    base: u64,
    desc: graphics::FramebufferDescriptor,
    back: &'a [u32],
    seed: bool,
}

impl Device for Vga<'_> {
    fn seed_on_boot(&mut self) -> bool {
        self.seed = super::super::robot_port::servo();
        self.seed
    }

    fn visible_y(&mut self) -> u16 {
        read(9)
    }

    fn copy(&mut self, page: usize, Rect(x, y, w, h): Rect) -> usize {
        if !(1..=PAGES).contains(&page) {
            return 0;
        }
        let offset = (page - 1) * FRAME;
        let Some(va) = self.base.checked_add(offset as u64) else {
            return 0;
        };
        // SAFETY: page is inside attach's lifetime mapping in the same
        // CR3. The device lock covers copy and handoff. FRAME is the exact
        // validated extent and the surface uses only offset-checked writes.
        let mut dst = unsafe { graphics::FramebufferSurface::new(&self.desc, va as *mut u8) };
        dst.blit_subrect(self.back, WIDTH, SubRect::new(x, y, w, h), x, y)
    }

    fn select_y(&mut self, y: u16) {
        fence(Ordering::SeqCst);
        out(0x1ce, 9);
        out(0x1cf, y);
    }
}

pub(super) fn present(
    report: &wm::ComposeReport,
    back: &[u32],
    screen: ScreenInfo,
) -> Option<usize> {
    let base = MAPPING.load(Ordering::Acquire);
    if base == 0 {
        return None;
    }
    let result = (|| {
        if !in_kernel()
            || screen != ScreenInfo::new(WIDTH, HEIGHT, CrateFormat::GOP_BGR)
            || back.len() < WIDTH * HEIGHT
        {
            return None;
        }
        let desc = graphics::descriptor()?;
        if desc.size_bytes != FRAME || desc.phys_addr != BASE {
            return None;
        }
        let mut vga = Vga { base, desc, back, seed:false };
        let damage = report.rects().iter().map(|r| Rect(r.x, r.y, r.w, r.h));
        let page = LOCKED.try_lock()?.submit(damage, report.pixels, &mut vga)?;
        if vga.seed { SEEDED.store(true, Ordering::Release); }
        Some(page)
    })();
    if let Some(page) = result {
        let n = COUNT.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        if n <= 3 || n.is_power_of_two() {
            if n == 1 || !super::super::robot_port::servo() || RETIRED.load(Ordering::Acquire) {
                RECEIPT.store((n << 2) | page as u32, Ordering::Release);
            } else if let Some(i) = milestone(n) {
                if MILESTONES[i].compare_exchange(0, page as u32, Ordering::AcqRel, Ordering::Acquire).is_err() {
                    FAULT.store(true, Ordering::Release);
                }
            }
        }
        // Report logical damage only. Historical tile repair is internal.
        Some(report.pixels)
    } else {
        if !FAULT.swap(true, Ordering::AcqRel) {
            RECEIPT.store(u32::MAX, Ordering::Release);
        }
        Some(0)
    }
}

/// Called only after both the compositor and framebuffer locks are released.
pub(super) fn report() {
    if SEEDED.swap(false, Ordering::AcqRel) {
        crate::kprintln!("[SCANOUT] initialized pages={} before_control=true", PAGES);
    }
    let bits = RECEIPT.swap(0, Ordering::AcqRel);
    if super::super::robot_port::servo() && FAULT.load(Ordering::Acquire) {
        // A later successful transfer cannot overwrite the failure.
        if !REPORTED.swap(true, Ordering::AcqRel) {
            crate::kprintln!("[SCANOUT] transfer refused");
        }
        return;
    }
    match bits {
        0 => (),
        u32::MAX => crate::kprintln!("[SCANOUT] transfer refused"),
        bits => crate::kprintln!("[SCANOUT] flip={} page={}", bits >> 2, bits & 3),
    }
}
