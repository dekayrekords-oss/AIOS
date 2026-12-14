//! Pure memory rules shared by the kernel and the host test suite:
//! page-range arithmetic, permission conversion, user-range validation and
//! read-only page-table audit classification.
//!
//! This module is deliberately free of any kernel dependency (no `crate::`
//! paths, no allocator, no `std`): it is compiled into the kernel *and* into
//! the xtask host test suite (via `#[path]`), so the exact same arithmetic and
//! classification that run on real hardware are unit-tested off-target.
//!
//! Nothing here modifies page tables. The audit is read-only by construction:
//! the only inputs are (virtual address, physical address, leaf attributes).

#![allow(dead_code)]

/// Page size used by every rule in this module.
pub const PAGE_SIZE: u64 = 4096;

/// Number of bytes covered by `pages` pages, saturating instead of wrapping.
pub const fn bytes_for_pages(pages: u64) -> u64 {
    pages.saturating_mul(PAGE_SIZE)
}

/// Number of pages needed to cover `bytes`, rounded up.
pub const fn pages_for_bytes(bytes: u64) -> u64 {
    bytes.div_ceil(PAGE_SIZE)
}

/// A page-aligned virtual (or physical) run: `[start, start + pages * 4096)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Range {
    pub start: u64,
    pub pages: u64,
}

impl Range {
    pub const fn new(start: u64, pages: u64) -> Self {
        Range { start, pages }
    }

    /// A range covering the single page that contains `addr`.
    pub const fn page_of(addr: u64) -> Self {
        Range {
            start: addr & !(PAGE_SIZE - 1),
            pages: 1,
        }
    }

    /// End address, or `None` when the range overruns the address space.
    pub const fn end(self) -> Option<u64> {
        match bytes_for_pages(self.pages) {
            0 => Some(self.start),
            len => match self.start.checked_add(len) {
                Some(e) => Some(e),
                None => None,
            },
        }
    }

    /// End address, saturating at `u64::MAX` (reporting helper only).
    pub const fn end_saturating(self) -> u64 {
        match self.end() {
            Some(e) => e,
            None => u64::MAX,
        }
    }

    pub const fn is_empty(self) -> bool {
        self.pages == 0
    }

    pub const fn contains(self, addr: u64) -> bool {
        match self.end() {
            Some(e) => addr >= self.start && addr < e,
            None => false,
        }
    }

    /// True when every page of `other` lies inside `self`.
    pub const fn contains_range(self, other: Range) -> bool {
        if other.is_empty() {
            return true;
        }
        match (self.end(), other.end()) {
            (Some(se), Some(oe)) => self.start <= other.start && oe <= se,
            _ => false,
        }
    }

    /// True when the two ranges share at least one page.
    pub const fn overlaps(self, other: Range) -> bool {
        match (self.end(), other.end()) {
            (Some(se), Some(oe)) => {
                !self.is_empty() && !other.is_empty() && self.start < oe && other.start < se
            }
            _ => false,
        }
    }

    /// Range covering `[start, end)`; `None` when misaligned, inverted, or
    /// non-integral in page count.
    pub const fn from_bounds(start: u64, end: u64) -> Option<Range> {
        if !start.is_multiple_of(PAGE_SIZE) || !end.is_multiple_of(PAGE_SIZE) || end < start {
            return None;
        }
        match end.checked_sub(start) {
            Some(len) => Some(Range {
                start,
                pages: len / PAGE_SIZE,
            }),
            None => None,
        }
    }

    /// Range covering the byte span `[start, start + len)` (rounded out to
    /// whole pages). `None` when the span overflows the address space.
    pub const fn from_bytes(start: u64, len: u64) -> Option<Range> {
        let Some(end) = start.checked_add(len) else {
            return None;
        };
        let end = end.div_ceil(PAGE_SIZE).saturating_mul(PAGE_SIZE);
        let start_page = start & !(PAGE_SIZE - 1);
        match end.checked_sub(start_page) {
            Some(diff) => Some(Range {
                start: start_page,
                pages: diff / PAGE_SIZE,
            }),
            None => None,
        }
    }

    /// The page immediately below this range: the guard slot for a stack.
    pub const fn page_below(self) -> u64 {
        self.start.saturating_sub(PAGE_SIZE)
    }
}

/// Raw x86_64 page-table entry attribute bits.
pub mod flags {
    pub const PRESENT: u64 = 1 << 0;
    pub const WRITABLE: u64 = 1 << 1;
    pub const USER: u64 = 1 << 2;
    pub const WRITE_THROUGH: u64 = 1 << 3;
    pub const CACHE_DISABLE: u64 = 1 << 4;
    pub const ACCESSED: u64 = 1 << 5;
    pub const DIRTY: u64 = 1 << 6;
    /// Bit 7 is `PAT` on a PT entry and `PS` (page size) on PD/PDPT entries.
    pub const PAT: u64 = 1 << 7;
    pub const HUGE: u64 = 1 << 7;
    pub const GLOBAL: u64 = 1 << 8;
    pub const NO_EXECUTE: u64 = 1 << 63;
}

/// Attributes that define a mapping's meaning. The CPU sets ACCESSED/DIRTY on
/// its own, so two otherwise identical pages must compare equal for the audit
/// to coalesce them into one run.
pub const SIGNIFICANT_ATTRS: u64 = flags::PRESENT
    | flags::WRITABLE
    | flags::USER
    | flags::WRITE_THROUGH
    | flags::CACHE_DISABLE
    | flags::PAT
    | flags::GLOBAL
    | flags::NO_EXECUTE;

/// Strip the CPU-maintained A/D bits from a leaf entry.
pub const fn stable_attrs(entry: u64) -> u64 {
    entry & SIGNIFICANT_ATTRS
}

/// Memory type selected by the PWT/PCD/PAT triple of a leaf entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CachePolicy {
    WriteBack,
    WriteThrough,
    UncachableMinus,
    Uncachable,
    WriteCombining,
}

impl CachePolicy {
    pub const fn name(self) -> &'static str {
        match self {
            CachePolicy::WriteBack => "WB",
            CachePolicy::WriteThrough => "WT",
            CachePolicy::UncachableMinus => "UC-",
            CachePolicy::Uncachable => "UC",
            CachePolicy::WriteCombining => "WC",
        }
    }

    /// True when the policy is not cache-coherent for DMA (i.e. it looks like
    /// a device window rather than normal RAM).
    pub const fn is_uncached(self) -> bool {
        !matches!(self, CachePolicy::WriteBack | CachePolicy::WriteThrough)
    }
}

/// Decode the memory type of a leaf entry from its PWT/PCD/PAT bits.
///
/// PAT index = PAT<<2 | PCD<<1 | PWT. AIOS programs IA32_PAT so PA6=WC
/// (write-combining) while keeping the reset meanings for all other indices:
/// 0=WB, 1=WT, 2=UC-, 3=UC, 4=WB, 5=WT, 6=WC, 7=UC.
pub const fn cache_policy(entry: u64) -> CachePolicy {
    let pat = (entry >> 7) & 1;
    let pcd = (entry >> 4) & 1;
    let pwt = (entry >> 3) & 1;
    match (pat << 2) | (pcd << 1) | pwt {
        0b000 | 0b100 => CachePolicy::WriteBack,
        0b001 | 0b101 => CachePolicy::WriteThrough,
        0b010 => CachePolicy::UncachableMinus,
        0b011 | 0b111 => CachePolicy::Uncachable,
        0b110 => CachePolicy::WriteCombining,
        _ => CachePolicy::WriteBack,
    }
}

/// The decoded permission/cache view of one mapped page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Attrs {
    pub entry: u64,
}

impl Attrs {
    pub const fn new(entry: u64) -> Self {
        Attrs { entry }
    }

    pub const fn present(self) -> bool {
        self.entry & flags::PRESENT != 0
    }
    pub const fn writable(self) -> bool {
        self.entry & flags::WRITABLE != 0
    }
    pub const fn user(self) -> bool {
        self.entry & flags::USER != 0
    }
    /// True when the page may be fetched as code (NX clear).
    pub const fn executable(self) -> bool {
        self.entry & flags::NO_EXECUTE == 0
    }
    pub const fn global(self) -> bool {
        self.entry & flags::GLOBAL != 0
    }
    pub const fn cache_policy(self) -> CachePolicy {
        cache_policy(self.entry)
    }

    /// Compact permission string, e.g. `RWX`, `R-X-U`, `RW-`.
    pub const fn perms(self) -> &'static str {
        match (self.writable(), self.executable(), self.user()) {
            (true, true, true) => "RWXU",
            (true, true, false) => "RWX",
            (true, false, true) => "RW-U",
            (true, false, false) => "RW-",
            (false, true, true) => "R-XU",
            (false, true, false) => "R-X",
            (false, false, true) => "R--U",
            (false, false, false) => "R--",
        }
    }
}

/// What a mapping is *for*. Assigned by the auditor from the boot layout, not
/// from the page tables themselves.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RegionClass {
    /// Not present in the page tables.
    Unmapped,
    /// Supervisor pages inside the kernel image's executable sections.
    KernelText,
    /// Supervisor pages inside the kernel image's read-only sections.
    KernelRodata,
    /// Supervisor pages inside the kernel image's writable sections.
    KernelData,
    /// Supervisor pages inside the kernel image that could not be attributed
    /// to a section (headers, or section parsing unavailable).
    KernelImage,
    /// Supervisor pages used by the kernel heap.
    KernelHeap,
    /// Supervisor pages belonging to a registered kernel stack.
    KernelStack,
    /// Supervisor pages that are identity-mapped RAM but not part of any
    /// known kernel region (page tables, frame allocator bitmaps, ...).
    KernelOther,
    Mmio,
    UserText,
    UserRodata,
    UserData,
    UserStack,
    UserHeap,
    /// A user-accessible page outside every declared user region.
    UserOther,
}

impl RegionClass {
    /// Every class, in discriminant order. `COUNT` sizes the audit's per-class
    /// page census; the two must stay in step (enforced by a host test).
    pub const ALL: [RegionClass; 15] = [
        RegionClass::Unmapped,
        RegionClass::KernelText,
        RegionClass::KernelRodata,
        RegionClass::KernelData,
        RegionClass::KernelImage,
        RegionClass::KernelHeap,
        RegionClass::KernelStack,
        RegionClass::KernelOther,
        RegionClass::Mmio,
        RegionClass::UserText,
        RegionClass::UserRodata,
        RegionClass::UserData,
        RegionClass::UserStack,
        RegionClass::UserHeap,
        RegionClass::UserOther,
    ];

    pub const COUNT: usize = RegionClass::ALL.len();

    pub const fn name(self) -> &'static str {
        match self {
            RegionClass::Unmapped => "unmapped",
            RegionClass::KernelText => "kernel_text",
            RegionClass::KernelRodata => "kernel_rodata",
            RegionClass::KernelData => "kernel_data",
            RegionClass::KernelImage => "kernel_image",
            RegionClass::KernelHeap => "kernel_heap",
            RegionClass::KernelStack => "kernel_stack",
            RegionClass::KernelOther => "kernel_other",
            RegionClass::Mmio => "mmio",
            RegionClass::UserText => "user_text",
            RegionClass::UserRodata => "user_rodata",
            RegionClass::UserData => "user_data",
            RegionClass::UserStack => "user_stack",
            RegionClass::UserHeap => "user_heap",
            RegionClass::UserOther => "user_other",
        }
    }

    /// True for classes that must never be reachable from Ring 3.
    pub const fn is_kernel(self) -> bool {
        matches!(
            self,
            RegionClass::KernelText
                | RegionClass::KernelRodata
                | RegionClass::KernelData
                | RegionClass::KernelImage
                | RegionClass::KernelHeap
                | RegionClass::KernelStack
                | RegionClass::KernelOther
        )
    }

    pub const fn is_user(self) -> bool {
        matches!(
            self,
            RegionClass::UserText
                | RegionClass::UserRodata
                | RegionClass::UserData
                | RegionClass::UserStack
                | RegionClass::UserHeap
                | RegionClass::UserOther
        )
    }

    pub const fn is_text(self) -> bool {
        matches!(self, RegionClass::KernelText | RegionClass::UserText)
    }

    pub const fn is_rodata(self) -> bool {
        matches!(self, RegionClass::KernelRodata | RegionClass::UserRodata)
    }

    pub const fn is_stack(self) -> bool {
        matches!(self, RegionClass::KernelStack | RegionClass::UserStack)
    }

    pub const fn is_heap(self) -> bool {
        matches!(self, RegionClass::KernelHeap | RegionClass::UserHeap)
    }
}

/// The boot-time layout the auditor classifies against.
///
/// Every range is page-granular and expressed in virtual addresses (the kernel
/// is identity-mapped, so virtual == physical for kernel regions).
#[derive(Clone, Copy, Debug, Default)]
pub struct Layout<'a> {
    /// Highest address covered by usable RAM. Anything mapped above this is
    /// not backed by usable RAM and is therefore treated as device memory,
    /// unless a firmware descriptor says the range is retained firmware RAM.
    pub mem_top: u64,
    /// The whole kernel image (fallback when sections cannot be split out).
    pub kernel_image: &'a [Range],
    pub kernel_text: &'a [Range],
    pub kernel_rodata: &'a [Range],
    pub kernel_data: &'a [Range],
    pub kernel_heap: &'a [Range],
    /// Known device windows (LAPIC, I/O APIC, ...).
    pub mmio: &'a [Range],
    /// Registered kernel stacks (a guard page is expected below each).
    pub stacks: &'a [Range],
    pub user_text: &'a [Range],
    pub user_rodata: &'a [Range],
    pub user_data: &'a [Range],
    pub user_stack: &'a [Range],
    pub user_heap: &'a [Range],
}

impl<'a> Layout<'a> {
    /// A layout with no known regions: everything classifies as `KernelOther`
    /// (supervisor) or `UserOther` (user), above `mem_top` as `Mmio`.
    pub const fn empty(mem_top: u64) -> Self {
        Layout {
            mem_top,
            kernel_image: &[],
            kernel_text: &[],
            kernel_rodata: &[],
            kernel_data: &[],
            kernel_heap: &[],
            mmio: &[],
            stacks: &[],
            user_text: &[],
            user_rodata: &[],
            user_data: &[],
            user_stack: &[],
            user_heap: &[],
        }
    }

    fn in_any(ranges: &[Range], addr: u64) -> bool {
        let mut i = 0;
        while i < ranges.len() {
            if ranges[i].contains(addr) {
                return true;
            }
            i += 1;
        }
        false
    }
}

/// The user region a virtual address names, most specific first.
fn user_region(virt: u64, layout: &Layout) -> Option<RegionClass> {
    if Layout::in_any(layout.user_text, virt) {
        Some(RegionClass::UserText)
    } else if Layout::in_any(layout.user_rodata, virt) {
        Some(RegionClass::UserRodata)
    } else if Layout::in_any(layout.user_stack, virt) {
        Some(RegionClass::UserStack)
    } else if Layout::in_any(layout.user_heap, virt) {
        Some(RegionClass::UserHeap)
    } else if Layout::in_any(layout.user_data, virt) {
        Some(RegionClass::UserData)
    } else {
        None
    }
}

/// The kernel region a virtual address names, most specific first.
fn supervisor_region(virt: u64, layout: &Layout) -> Option<RegionClass> {
    if Layout::in_any(layout.stacks, virt) {
        Some(RegionClass::KernelStack)
    } else if Layout::in_any(layout.kernel_heap, virt) {
        Some(RegionClass::KernelHeap)
    } else if Layout::in_any(layout.kernel_text, virt) {
        Some(RegionClass::KernelText)
    } else if Layout::in_any(layout.kernel_rodata, virt) {
        Some(RegionClass::KernelRodata)
    } else if Layout::in_any(layout.kernel_data, virt) {
        Some(RegionClass::KernelData)
    } else if Layout::in_any(layout.kernel_image, virt) {
        Some(RegionClass::KernelImage)
    } else {
        None
    }
}

/// Classify one mapping.
///
/// `virt` / `phys` are the mapped addresses; `attrs` is the raw leaf entry.
/// Callers with retained firmware RAM use [`classify_with_firmware_ram`], and
/// [`for_each_piece`] to cut a leaf where the answer can change.
pub fn classify(virt: u64, phys: u64, attrs: Attrs, layout: &Layout) -> RegionClass {
    if !attrs.present() {
        return RegionClass::Unmapped;
    }

    // Device memory: above the top of usable RAM, or inside a known window.
    // Tested before the user/supervisor split so that a user-accessible device
    // page is still reported as MMIO (and separately flagged).
    if phys >= layout.mem_top || Layout::in_any(layout.mmio, phys) {
        return RegionClass::Mmio;
    }

    if attrs.user() {
        return user_region(virt, layout).unwrap_or(RegionClass::UserOther);
    }

    // Supervisor: most specific region wins. Stacks and the heap are identified
    // by the kernel explicitly; text/rodata/data come from the image sections.
    supervisor_region(virt, layout).unwrap_or(RegionClass::KernelOther)
}

/// What the audit records for one piece of a mapping.
///
/// A piece is a run of pages inside one attribute-uniform run that all
/// classify the same way; [`for_each_piece`] produces them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Piece {
    /// First virtual address of the piece.
    pub virt: u64,
    /// Physical address backing `virt`.
    pub phys: u64,
    /// Number of 4 KiB pages in the piece.
    pub pages: u64,
    /// The class the piece is reported and counted as.
    pub class: RegionClass,
    /// The user region the piece's virtual address names, when it is a text,
    /// rodata, stack or heap and the firmware rule reported the piece as
    /// kernel memory instead. [`Piece::violations`] checks this class too, so
    /// the firmware rule can never hide a finding.
    pub also: Option<RegionClass>,
}

impl Piece {
    /// The policy violations of this piece: those of `class`, and those of
    /// `also` when it is set.
    pub fn violations(self, attrs: Attrs) -> Violations {
        let own = check(self.virt, attrs, self.class);
        match self.also {
            Some(plain) => own.union(check(self.virt, attrs, plain)),
            None => own,
        }
    }
}

/// Classify one address with retained firmware RAM taken into account.
///
/// Firmware RAM is supervisor memory: a mapping that exposes it to Ring 3 is
/// reported as a kernel page, so `UserAccessibleKernel` is raised, and a range
/// above `mem_top` that a firmware descriptor covers is RAM rather than a
/// device window. A known device window (`layout.mmio`) still wins.
///
/// The regions the layout names are looked up by virtual address here, ahead of
/// the `mem_top` rule, so the firmware class cannot suppress a region finding:
///
/// * a supervisor page in a kernel text, rodata, data, image, heap or stack
///   range keeps that class, and its rules still apply;
/// * a Ring 3 page is reported as `KernelOther`, and when its virtual address
///   names a user text, rodata, stack or heap, that class is returned beside
///   it so [`Piece::violations`] checks it as well.
///
/// Returns the class to report and that second class, when there is one.
pub fn classify_with_firmware_ram(
    virt: u64,
    phys: u64,
    attrs: Attrs,
    layout: &Layout,
    firmware_ram: &[Range],
) -> (RegionClass, Option<RegionClass>) {
    if !attrs.present() || !Layout::in_any(firmware_ram, phys) || Layout::in_any(layout.mmio, phys)
    {
        return (classify(virt, phys, attrs, layout), None);
    }
    if attrs.user() {
        let keep = match user_region(virt, layout) {
            Some(region)
                if region.is_text()
                    || region.is_rodata()
                    || region.is_stack()
                    || region.is_heap() =>
            {
                Some(region)
            }
            _ => None,
        };
        return (RegionClass::KernelOther, keep);
    }
    (
        supervisor_region(virt, layout).unwrap_or(RegionClass::KernelOther),
        None,
    )
}

/// Visit every piece of one attribute-uniform run, in address order.
///
/// A run is cut at every address where a classification rule can change its
/// answer: `mem_top`, both ends of every device window and firmware range, and
/// both ends of every kernel and user region the layout names. Every piece is
/// therefore class-homogeneous, and a 1 GiB leaf costs one step per boundary
/// rather than one per 4 KiB page.
///
/// `bytes` is the run's length; a run is a whole number of leaves, so it is a
/// whole number of pages. The leaf size the walker reported is not changed by
/// this: the caller keeps reporting it.
///
/// Neighbouring pieces that agree are visited as one: same class, same second
/// class, and both addresses continuing. A cut that does not change the answer
/// -- an adjacent descriptor, an end in a list the answer does not read --
/// therefore costs no row and no finding. The run has one set of attributes,
/// so they always agree.
pub fn for_each_piece<F: FnMut(Piece)>(
    virt: u64,
    phys: u64,
    bytes: u64,
    attrs: Attrs,
    layout: &Layout,
    firmware_ram: &[Range],
    mut visit: F,
) {
    let mut pending: Option<Piece> = None;
    let mut offset = 0u64;
    while offset < bytes {
        let at_virt = virt.saturating_add(offset);
        let at_phys = phys.saturating_add(offset);
        let next = next_boundary(virt, phys, offset, bytes, layout, firmware_ram);
        let (class, also) =
            classify_with_firmware_ram(at_virt, at_phys, attrs, layout, firmware_ram);
        let piece = Piece {
            virt: at_virt,
            phys: at_phys,
            pages: (next - offset) / PAGE_SIZE,
            class,
            also,
        };
        offset = next;
        pending = Some(match pending {
            Some(open) if continues(open, piece) => Piece {
                pages: open.pages.saturating_add(piece.pages),
                ..open
            },
            Some(open) => {
                visit(open);
                piece
            }
            None => piece,
        });
    }
    if let Some(open) = pending {
        visit(open);
    }
}

/// True when `next` follows `open` with the same classification, so the two
/// can be visited as one piece.
fn continues(open: Piece, next: Piece) -> bool {
    let open_bytes = bytes_for_pages(open.pages);
    open.class == next.class
        && open.also == next.also
        && next.virt == open.virt.saturating_add(open_bytes)
        && next.phys == open.phys.saturating_add(open_bytes)
}

/// Offset from the start of a run of the next address at which a rule can
/// change its answer, or `bytes` when there is none before the run ends.
///
/// A rule reads the address of a page, so a boundary that is not page-aligned
/// takes effect at the next page boundary.
fn next_boundary(
    virt: u64,
    phys: u64,
    offset: u64,
    bytes: u64,
    layout: &Layout,
    firmware_ram: &[Range],
) -> u64 {
    let mut next = bytes;
    let mut consider = |addr: u64, base: u64| {
        if let Some(off) = addr.checked_sub(base) {
            let off = off.saturating_add(PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
            if off > offset && off < next {
                next = off;
            }
        }
    };
    consider(layout.mem_top, phys);
    for ranges in [layout.mmio, firmware_ram] {
        let mut i = 0;
        while i < ranges.len() {
            consider(ranges[i].start, phys);
            if let Some(end) = ranges[i].end() {
                consider(end, phys);
            }
            i += 1;
        }
    }
    for ranges in [
        layout.kernel_image,
        layout.kernel_text,
        layout.kernel_rodata,
        layout.kernel_data,
        layout.kernel_heap,
        layout.stacks,
        layout.user_text,
        layout.user_rodata,
        layout.user_data,
        layout.user_stack,
        layout.user_heap,
    ] {
        let mut i = 0;
        while i < ranges.len() {
            consider(ranges[i].start, virt);
            if let Some(end) = ranges[i].end() {
                consider(end, virt);
            }
            i += 1;
        }
    }
    next
}

/// A policy violation found by the audit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ViolationKind {
    /// Page is both writable and executable.
    WritableExecutable,
    /// Ring 3 can reach a page that belongs to the kernel.
    UserAccessibleKernel,
    /// A stack can be executed.
    ExecutableStack,
    /// A heap can be executed.
    ExecutableHeap,
    /// Kernel or user text is writable.
    WritableText,
    /// Read-only data is writable.
    WritableRodata,
    /// Ring 3 can reach device memory.
    UserAccessibleMmio,
    /// The page below a stack is mapped *and* user-accessible: it is not a
    /// guard page at all.
    MissingGuardPage,
    /// The page below a stack is mapped supervisor-only. That stops a Ring 3
    /// overflow, but not the kernel — syscalls are serviced at CPL 0 on the
    /// process page table, so a kernel-side overrun walks straight into it.
    WeakGuardPage,
    /// Device memory mapped with a cacheable policy (should be UC or UC-).
    CacheableMmio,
}

impl ViolationKind {
    pub const ALL: [ViolationKind; 10] = [
        ViolationKind::WritableExecutable,
        ViolationKind::UserAccessibleKernel,
        ViolationKind::ExecutableStack,
        ViolationKind::ExecutableHeap,
        ViolationKind::WritableText,
        ViolationKind::WritableRodata,
        ViolationKind::UserAccessibleMmio,
        ViolationKind::MissingGuardPage,
        ViolationKind::WeakGuardPage,
        ViolationKind::CacheableMmio,
    ];

    /// Stable short code used in the serial report and in host tests.
    pub const fn code(self) -> &'static str {
        match self {
            ViolationKind::WritableExecutable => "WX",
            ViolationKind::UserAccessibleKernel => "USER_KERNEL",
            ViolationKind::ExecutableStack => "EXEC_STACK",
            ViolationKind::ExecutableHeap => "EXEC_HEAP",
            ViolationKind::WritableText => "W_TEXT",
            ViolationKind::WritableRodata => "W_RODATA",
            ViolationKind::UserAccessibleMmio => "USER_MMIO",
            ViolationKind::MissingGuardPage => "NO_GUARD",
            ViolationKind::WeakGuardPage => "GUARD_SUPER",
            ViolationKind::CacheableMmio => "MMIO_CACHE",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            ViolationKind::WritableExecutable => "writable and executable (W^X)",
            ViolationKind::UserAccessibleKernel => "kernel page reachable from ring 3",
            ViolationKind::ExecutableStack => "executable stack",
            ViolationKind::ExecutableHeap => "executable heap",
            ViolationKind::WritableText => "writable text",
            ViolationKind::WritableRodata => "writable read-only data",
            ViolationKind::UserAccessibleMmio => "device memory reachable from ring 3",
            ViolationKind::MissingGuardPage => "stack guard page is mapped and user-accessible",
            ViolationKind::WeakGuardPage => "stack guard page is supervisor-mapped (ring 3 only)",
            ViolationKind::CacheableMmio => "device memory mapped cacheable (needs UC)",
        }
    }

    const fn bit(self) -> u16 {
        1 << (self as u16)
    }
}

/// A set of [`ViolationKind`]s, as a bitmask (no allocation, `Copy`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Violations(u16);

impl Violations {
    pub const fn empty() -> Self {
        Violations(0)
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub const fn contains(self, kind: ViolationKind) -> bool {
        self.0 & kind.bit() != 0
    }

    pub fn insert(&mut self, kind: ViolationKind) {
        self.0 |= kind.bit();
    }

    /// Every kind set in either set.
    pub const fn union(self, other: Violations) -> Violations {
        Violations(self.0 | other.0)
    }

    pub const fn count(self) -> u32 {
        self.0.count_ones()
    }

    pub const fn iter(self) -> ViolationIter {
        ViolationIter {
            remaining: self.0,
            index: 0,
        }
    }
}

/// Iterator over the kinds set in a [`Violations`] bitmask.
pub struct ViolationIter {
    remaining: u16,
    index: usize,
}

impl Iterator for ViolationIter {
    type Item = ViolationKind;

    fn next(&mut self) -> Option<ViolationKind> {
        while self.index < ViolationKind::ALL.len() {
            let kind = ViolationKind::ALL[self.index];
            self.index += 1;
            if self.remaining & kind.bit() != 0 {
                self.remaining &= !kind.bit();
                return Some(kind);
            }
        }
        None
    }
}

/// Check one classified mapping against the protection policy.
///
/// Takes the virtual address only for the guard-page rule; every other rule is
/// a pure function of (attributes, class).
pub fn check(_virt: u64, attrs: Attrs, class: RegionClass) -> Violations {
    let mut v = Violations::empty();

    if !attrs.present() || matches!(class, RegionClass::Unmapped) {
        return v;
    }

    if attrs.writable() && attrs.executable() {
        v.insert(ViolationKind::WritableExecutable);
    }
    if attrs.user() && class.is_kernel() {
        v.insert(ViolationKind::UserAccessibleKernel);
    }
    if attrs.executable() && class.is_stack() {
        v.insert(ViolationKind::ExecutableStack);
    }
    if attrs.executable() && class.is_heap() {
        v.insert(ViolationKind::ExecutableHeap);
    }
    if attrs.writable() && class.is_text() {
        v.insert(ViolationKind::WritableText);
    }
    if attrs.writable() && class.is_rodata() {
        v.insert(ViolationKind::WritableRodata);
    }
    if attrs.user() && matches!(class, RegionClass::Mmio) {
        v.insert(ViolationKind::UserAccessibleMmio);
    }
    if matches!(class, RegionClass::Mmio) && !attrs.cache_policy().is_uncached() {
        v.insert(ViolationKind::CacheableMmio);
    }

    v
}

/// The guard slot for a stack: the single page directly below `stack`.
///
/// A correct stack leaves this page unmapped, so an overflow faults instead of
/// corrupting whatever precedes the stack.
pub const fn guard_slot(stack: Range) -> Range {
    Range::new(stack.page_below(), 1)
}

// ---------------------------------------------------------------------------
// User permission conversion (single source of truth for W^X at map time).
// ---------------------------------------------------------------------------

/// Requested permissions for a user mapping, as plain bits so they can be
/// checked on the host.
pub mod perms {
    pub const READ: u8 = 1 << 0;
    pub const WRITE: u8 = 1 << 1;
    pub const EXECUTE: u8 = 1 << 2;

    /// Read + execute (code).
    pub const RX: u8 = READ | EXECUTE;
    /// Read + write (data, stack, heap).
    pub const RW: u8 = READ | WRITE;
    /// Read only.
    pub const RO: u8 = READ;
}

/// Attributes for a user mapping: present + user-accessible.
const USER_BASE: u64 = flags::PRESENT | flags::USER;

/// Convert requested user permission bits into leaf attributes.
///
/// W^X is enforced here rather than at the call site: a page that asks for
/// both write and execute degrades to read+write (never to executable), so no
/// caller can accidentally create a writable-executable user page.
pub const fn perms_to_attrs(p: u8) -> u64 {
    let writable = p & perms::WRITE != 0;
    let executable = p & perms::EXECUTE != 0;

    if writable && executable {
        // W^X violation: default to RW, non-executable.
        USER_BASE | flags::WRITABLE | flags::NO_EXECUTE
    } else if executable {
        // Code: read + execute, not writable.
        USER_BASE
    } else if writable {
        // Data: read + write, not executable.
        USER_BASE | flags::WRITABLE | flags::NO_EXECUTE
    } else {
        // Read-only: read only, not executable.
        USER_BASE | flags::NO_EXECUTE
    }
}

// ---------------------------------------------------------------------------
// User-range validation (pure part of `mm::usercopy`).
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// PE/COFF section classification (kernel image split).
//
// The kernel is linked by `rust-lld` in COFF/lld-link mode, so it carries a
// PE section table. That table is the only linker-provided description of the
// image's text/rodata/data/bss extents available on this target (see
// `docs/MEMORY_LAYOUT.md`, "Kernel section boundaries"). Decoding it is pure
// arithmetic, so it is unit-tested on the host together with the permissions
// Stage B2 will apply to each kind.
// ---------------------------------------------------------------------------

/// PE/COFF section characteristics flags.
pub mod scn {
    /// Section contains code (also set by Rust for `.text`).
    pub const CNT_CODE: u32 = 0x0000_0020;
    /// Section contains initialised data.
    pub const CNT_INITIALIZED_DATA: u32 = 0x0000_0040;
    /// Section contains uninitialised data (`.bss`).
    pub const CNT_UNINITIALIZED_DATA: u32 = 0x0000_0080;
    /// Section can be discarded after the image is loaded (`.reloc`).
    pub const MEM_DISCARDABLE: u32 = 0x0200_0000;
    pub const MEM_EXECUTE: u32 = 0x2000_0000;
    pub const MEM_READ: u32 = 0x4000_0000;
    pub const MEM_WRITE: u32 = 0x8000_0000;
}

/// What a PE section holds, decoded from its characteristics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SectionKind {
    /// Executable code.
    Text,
    /// Read-only, non-executable data.
    Rodata,
    /// Writable, initialised data.
    Data,
    /// Writable, zero-filled data (no image backing).
    Bss,
    /// Present in the image only for the loader (`.reloc`): never mapped.
    Discarded,
}

impl SectionKind {
    pub const ALL: [SectionKind; 5] = [
        SectionKind::Text,
        SectionKind::Rodata,
        SectionKind::Data,
        SectionKind::Bss,
        SectionKind::Discarded,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            SectionKind::Text => "text",
            SectionKind::Rodata => "rodata",
            SectionKind::Data => "data",
            SectionKind::Bss => "bss",
            SectionKind::Discarded => "discarded",
        }
    }

    /// Leaf attributes this kind must carry once Stage B2 maps the image
    /// section by section. `Discarded` yields 0: such a section must not be
    /// mapped at all, and 0 is never a valid present leaf.
    ///
    /// Text is `PRESENT` only (read + execute, no NX, not writable) so the
    /// W^X rule holds; rodata and data carry NX.
    pub const fn attrs(self) -> u64 {
        match self {
            SectionKind::Text => flags::PRESENT,
            SectionKind::Rodata => flags::PRESENT | flags::NO_EXECUTE,
            SectionKind::Data => flags::PRESENT | flags::WRITABLE | flags::NO_EXECUTE,
            SectionKind::Bss => flags::PRESENT | flags::WRITABLE | flags::NO_EXECUTE,
            SectionKind::Discarded => 0,
        }
    }

    /// True when this kind occupies pages in the live mapping.
    pub const fn is_mappable(self) -> bool {
        !matches!(self, SectionKind::Discarded)
    }

    /// True when the attributes satisfy this kind's W^X requirement.
    pub const fn attrs_satisfied(self, attrs: u64) -> bool {
        let a = Attrs::new(attrs);
        if !self.is_mappable() {
            return false;
        }
        match self {
            SectionKind::Text => a.executable() && !a.writable(),
            SectionKind::Rodata => !a.executable() && !a.writable(),
            SectionKind::Data | SectionKind::Bss => !a.executable() && a.writable(),
            SectionKind::Discarded => false,
        }
    }
}

/// Decode a section's purpose from its PE characteristics.
pub const fn section_kind(chars: u32) -> SectionKind {
    // Discardable wins: `.reloc` carries CNT_INITIALIZED_DATA, but the loader
    // consumes it and nothing maps it afterwards.
    if chars & scn::MEM_DISCARDABLE != 0 {
        return SectionKind::Discarded;
    }
    if chars & (scn::MEM_EXECUTE | scn::CNT_CODE) != 0 {
        return SectionKind::Text;
    }
    if chars & scn::CNT_UNINITIALIZED_DATA != 0 {
        return SectionKind::Bss;
    }
    if chars & scn::MEM_WRITE != 0 {
        return SectionKind::Data;
    }
    if chars & (scn::CNT_INITIALIZED_DATA | scn::MEM_READ) != 0 {
        return SectionKind::Rodata;
    }
    SectionKind::Discarded
}

/// Round `value` up to the next multiple of `align` (a power of two).
/// `None` when the result would overrun the address space or `align` is 0.
pub const fn align_up(value: u64, align: u64) -> Option<u64> {
    if align == 0 || !align.is_power_of_two() {
        return None;
    }
    match value.checked_add(align - 1) {
        Some(v) => Some(v & !(align - 1)),
        None => None,
    }
}

/// Total pages covered by `ranges`, saturating instead of wrapping.
pub const fn pages_in(ranges: &[Range]) -> u64 {
    let mut total = 0u64;
    let mut i = 0;
    while i < ranges.len() {
        if !ranges[i].is_empty() {
            total = total.saturating_add(ranges[i].pages);
        }
        i += 1;
    }
    total
}

/// True when no two ranges in the slice share a page. Empty ranges are
/// ignored (they cover nothing, so they conflict with nothing).
pub const fn ranges_disjoint(ranges: &[Range]) -> bool {
    let mut i = 0;
    while i < ranges.len() {
        if !ranges[i].is_empty() {
            let mut j = i + 1;
            while j < ranges.len() {
                if !ranges[j].is_empty() && ranges[i].overlaps(ranges[j]) {
                    return false;
                }
                j += 1;
            }
        }
        i += 1;
    }
    true
}

/// True when every non-empty range lies inside `image`.
pub const fn ranges_inside(image: Range, ranges: &[Range]) -> bool {
    let mut i = 0;
    while i < ranges.len() {
        if !ranges[i].is_empty() && !image.contains_range(ranges[i]) {
            return false;
        }
        i += 1;
    }
    true
}

// ---------------------------------------------------------------------------
// User stack layout (guard page below the stack).
// ---------------------------------------------------------------------------

/// Split a `pages`-long frame run into the guard page and the stack.
///
/// The run is laid out low address first, because a stack grows down: the
/// guard is the *first* page and the usable stack is everything above it. The
/// guard page is deliberately excluded from the returned stack range, so the
/// process-ownership check never accepts a pointer into it.
///
/// `None` when the run is too small to hold a guard plus at least one usable
/// page.
pub const fn stack_layout(run: Range) -> Option<(Range, Range)> {
    if run.is_empty() || run.pages < 2 {
        return None;
    }
    let guard = Range::new(run.start, 1);
    let stack = Range::new(
        run.start.saturating_add(PAGE_SIZE),
        run.pages.saturating_sub(1),
    );
    Some((guard, stack))
}

/// True when `[addr, addr + len)` lies inside a guarded stack's *mapped*
/// extent, i.e. inside the stack and never inside its guard page.
pub const fn stack_owns(stack: Range, addr: u64, len: u64) -> bool {
    match Range::from_bytes(addr, len) {
        Some(span) => stack.contains_range(span) && !span.is_empty(),
        None => false,
    }
}

/// Remove every page of `except` from `ranges`, writing the remainder into
/// `out`. Returns how many ranges were written.
///
/// Ranges that become empty disappear; a range with a hole punched in the
/// middle yields two. Writing stops when `out` is full, so a caller that
/// cares must size `out` for the worst case (one more range than there are
/// exclusions, per input range).
///
/// This is how the enforcement pass applies "NX everywhere except the few
/// pages that are executed out of writable storage" without hand-splitting
/// ranges at the call site — and being pure arithmetic, it is host-testable.
pub fn subtract_ranges(ranges: &[Range], except: &[Range], out: &mut [Range]) -> usize {
    let mut n = 0usize;
    for r in ranges {
        if r.is_empty() {
            continue;
        }
        let Some(end) = r.end() else {
            continue;
        };
        let mut open: Option<Range> = None;
        let mut v = r.start;
        while v < end {
            let excluded = except.iter().any(|e| e.contains(v));
            if excluded {
                if let Some(run) = open.take() {
                    if n < out.len() {
                        out[n] = run;
                        n += 1;
                    }
                }
            } else {
                match open.as_mut() {
                    Some(run) => run.pages = run.pages.saturating_add(1),
                    None => open = Some(Range::new(v, 1)),
                }
            }
            v = v.saturating_add(PAGE_SIZE);
        }
        if let Some(run) = open.take() {
            if n < out.len() {
                out[n] = run;
                n += 1;
            }
        }
    }
    n
}

/// Upper bound of the canonical user address space on x86_64.
pub const USER_TOP: u64 = 0x0000_7fff_ffff_ffff;

/// Lowest address the kernel will accept from a user program.
///
/// The kernel runs at CPL 0 on the process page table, so it can read and
/// write pages that user code cannot. Until every range is checked against the
/// page tables' user/supervisor bit, refuse the whole low region the way Linux
/// refuses addresses below `mmap_min_addr`. 64 KiB also covers NULL-derived
/// offsets such as `ptr->field`.
pub const USER_MIN: u64 = 0x1_0000;

/// Largest single copy the kernel performs across the user boundary.
///
/// Bounds the work a syscall can ask for and stops a hostile `len` from
/// turning into an unbounded probe or copy loop.
pub const MAX_USER_COPY: u64 = 64 * 1024;

/// Why a user range was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UserRangeError {
    /// Address is not canonical or outside the user range.
    InvalidAddress,
    /// The range overflows the address space.
    Overflow,
    /// The range exceeds [`MAX_USER_COPY`].
    TooLong,
}

/// Validate that `[addr, addr + len)` is a canonical user-space range.
///
/// This is the half of `usercopy::validate_user_range` that needs no kernel
/// state. The other half — "does the calling process own this range?" — is
/// answered by `proc::current_owns_range` in the kernel, because with the
/// current design (syscalls serviced at CPL 0 on the process page table)
/// bounds alone do not stop a pointer from naming kernel memory.
pub fn check_user_range(addr: u64, len: u64) -> Result<(), UserRangeError> {
    if !(USER_MIN..USER_TOP).contains(&addr) {
        return Err(UserRangeError::InvalidAddress);
    }
    let end = addr.checked_add(len).ok_or(UserRangeError::Overflow)?;
    if end > USER_TOP {
        return Err(UserRangeError::Overflow);
    }
    Ok(())
}

/// [`check_user_range`] plus the copy-size cap, for the bulk-copy entry points.
pub fn check_user_copy(addr: u64, len: u64) -> Result<(), UserRangeError> {
    check_user_range(addr, len)?;
    if len > MAX_USER_COPY {
        return Err(UserRangeError::TooLong);
    }
    Ok(())
}
