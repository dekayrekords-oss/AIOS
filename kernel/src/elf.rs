//! Minimal ELF64 loader for AIOS user programs (Phase 2).
//!
//! Loads statically-linked `ET_EXEC` x86-64 images at their declared virtual
//! addresses, allocating physical frames at any free location and mapping them
//! to the ELF's virtual addresses in a per-process address space.
//! Requires the image to keep its `.symtab`/`.strtab` (release user binaries
//! are deliberately not `--strip`-ed).

use crate::elf_validate::{self as validate, ImageError, Seg, MAX_PT_LOAD};
use crate::mm;
use crate::mm::address_space::{AddressSpace, UserPageFlags};
use crate::mm::stack::{guard_check, StackGuardCheck, UserStack, USER_STACK_PAGES};
use crate::mm::FrameAllocator;
use alloc::vec::Vec;

#[path = "elf_region_records.rs"]
mod elf_region_records;

/// Verbose per-spawn ELF-loading trace. Off by default in every build
/// (including plain release) -- measured cost: ~13-20 unconditional
/// `kprintln!` calls per process spawn, each a real emulated-serial-port
/// write. On a 2-CPU QEMU/TCG guest this measurably dominated
/// `ipc.process_table_full`/`ipc.thread_table_full` (16 spawns each,
/// ~5.8s measured -- ~363ms/spawn for loading a two-region "hello"
/// binary). Real error paths (`address space error`, `map_user error`,
/// `stack map error`, the `W^X ambiguous` diagnostic) are NOT gated by
/// this flag -- those are rare and worth their cost unconditionally.
/// Flip to `cfg!(debug_assertions)` (or add an env-gated const, mirroring
/// `sync_diag::DIAG`) to get the trace back for real debugging; measured
/// and documented in docs/PERF_AUDIT_20260917_LEDGER.md before this
/// change, not guessed.
const ELF_TRACE: bool = false;

pub const ET_EXEC: u16 = 2;
pub const EM_X86_64: u16 = 62;

/// Program-header flags: executable / writable / readable.
const PF_X: u32 = 1;
const PF_W: u32 = 2;
const SHT_SYMTAB: u32 = 2;
const SHT_RELA: u32 = 4;
const SHT_STRTAB: u32 = 3;
const SHN_UNDEF: u16 = 0;

// x86-64 relocations (ABI 5.9).
const R_X86_64_64: u32 = 1;
const R_X86_64_PC32: u32 = 2;
const R_X86_64_RELATIVE: u32 = 8;
const R_X86_64_32: u32 = 10;
const R_X86_64_32S: u32 = 11;
const R_X86_64_PLT32: u32 = 4;
const R_X86_64_GOTPCREL: u32 = 9;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct Ehdr64 {
    e_ident: [u8; 16],
    e_type: u16,
    e_machine: u16,
    e_version: u32,
    e_entry: u64,
    e_phoff: u64,
    e_shoff: u64,
    e_flags: u32,
    e_ehsize: u16,
    e_phentsize: u16,
    e_phnum: u16,
    e_shentsize: u16,
    e_shnum: u16,
    e_shstrndx: u16,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct Phdr64 {
    p_type: u32,
    p_flags: u32,
    p_offset: u64,
    p_vaddr: u64,
    p_paddr: u64,
    p_filesz: u64,
    p_memsz: u64,
    p_align: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct Shdr64 {
    sh_name: u32,
    sh_type: u32,
    sh_flags: u64,
    sh_addr: u64,
    sh_offset: u64,
    sh_size: u64,
    sh_link: u32,
    sh_info: u32,
    sh_addralign: u64,
    sh_entsize: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct Sym64 {
    st_name: u32,
    st_info: u8,
    st_other: u8,
    st_shndx: u16,
    st_value: u64,
    st_size: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct Rela64 {
    r_offset: u64,
    r_info: u64,
    r_addend: i64,
}

/// A fully loaded, executable user image ready for `_start`.
pub struct Image {
    /// Entry point (virtual == physical address to jump to).
    pub entry: u64,
    /// Frames allocated for the image (vaddr, phys, pages), released on reap.
    pub regions: Vec<(u64, u64, u64)>,
    /// The process stack: a guarded run whose page below the stack is
    /// **unmapped** in `address_space`.
    pub stack: UserStack,
    /// What the page tables actually say about [`Image::stack`]'s guard slot.
    ///
    /// Filled in by [`load`] from a real page-table walk of the image's own
    /// address space, so it is evidence rather than a restatement of intent.
    pub stack_guard: StackGuardCheck,
    /// Pages where an executable and a writable `PT_LOAD` segment share one
    /// 4 KiB page. No W^X-correct answer exists at that granularity, so the
    /// loader resolves them executable-wins and reports the count instead of
    /// pretending the ambiguity is not there.
    pub wx_ambiguous_pages: u64,
    /// The per-process address space (kernel mapped as supervisor + user pages
    /// mapped with user permissions and W^X enforced).
    pub address_space: Option<AddressSpace>,
}

/// Symbol bindable against the kernel's export surface (ABI v1).
pub type Export = (&'static str, u64);

impl Image {
    /// The mapped, usable stack (the guard page is *not* part of it).
    pub fn stack_base(&self) -> u64 {
        self.stack.stack_base()
    }

    /// Number of usable stack pages.
    pub fn stack_pages(&self) -> u64 {
        self.stack.stack_pages()
    }

    /// The whole allocated stack run, guard page included: what must be freed.
    pub fn stack_run(&self) -> (u64, u64) {
        self.stack.run()
    }

    /// Physical address of the stack's first usable page.
    ///
    /// Where the kernel writes the stack's initial contents before the process
    /// runs — see `proc::build_argv`. The usable stack is mapped at
    /// [`stack_base`] in the process page table only, so this is the one
    /// address at which the kernel can reach it from its own CR3.
    ///
    /// [`stack_base`]: Image::stack_base
    pub fn stack_phys(&self) -> u64 {
        self.stack.stack_phys()
    }

    /// Release every frame owned by this image (segments + stack + page tables).
    ///
    /// Safe on a partially built image: every field is optional in the sense
    /// that an empty region list, an absent address space and a run of zero
    /// pages are all no-ops here.
    pub fn release(self) {
        free_all(&self.regions);
        self.stack.release_frames();
        if let Some(aspace) = self.address_space {
            aspace.destroy();
        }
    }
}

/// Load a real embedded program with the real loader and report what the page
/// tables say about its stack guard.
///
/// This is the counterpart to `mm::stack::self_test`: that one proves
/// `UserStack` behaves in a throwaway address space, this one proves the
/// *loader* wires one in for a genuine program. The image is released before
/// returning, so it costs nothing but the walk.
pub fn guard_probe(name: &str) -> Result<StackGuardCheck, &'static str> {
    let blob = crate::embedded::find(name).ok_or("unknown program")?;
    let exports: [Export; 1] = [("aios_syscall", crate::syscall::syscall_address())];
    let image = load(blob, &exports)?;
    let check = image.stack_guard;
    image.release();
    Ok(check)
}

pub fn load(data: &[u8], exports: &[Export]) -> Result<Image, &'static str> {
    if ELF_TRACE {
        crate::kprintln!("elf: start");
    }
    let ehdr = parse_header(data)?;
    if ELF_TRACE {
        crate::kprintln!("elf: header ok");
    }
    // Bounds-checked replacement for `phoff + phnum * phentsize > data.len()`,
    // which wrapped when `e_phoff` was large enough and so accepted a table that
    // then got read hundreds of terabytes past the end of the blob.
    validate::table_fits(
        data.len() as u64,
        ehdr.e_phoff,
        ehdr.e_phentsize as u64,
        ehdr.e_phnum as u64,
        size_of_phdr() as u64,
    )
    .map_err(ImageError::as_str)?;
    let phoff = ehdr.e_phoff as usize;
    let phentsize = ehdr.e_phentsize as usize;
    let phnum = ehdr.e_phnum as usize;

    // Read the loadable segments out, then validate the *shapes* before
    // materialising anything. `validate::plan` refuses an overflowing range, file
    // bytes outside the file, an offset that disagrees with `p_vaddr` modulo the
    // page size, and an image that does not fit the window the frame allocator
    // reserves — all while allocating nothing at all. The old order built one
    // `Vec` entry per page first, so `p_memsz` alone chose how much of the 1 MiB
    // kernel heap a rejected image could consume.
    let (loads, nloads) = collect_loads(data, phoff, phentsize, phnum)?;
    let segs = &loads[..nloads];
    let mut scratch = [(0u64, 0u64); MAX_PT_LOAD];
    let plan = validate::plan(
        segs,
        data.len() as u64,
        mm::USER_IMAGE_BASE,
        mm::USER_IMAGE_LIMIT,
        mm::USER_IMAGE_WINDOW_PAGES,
        &mut scratch,
    )
    .map_err(ImageError::as_str)?;
    if ELF_TRACE {
        crate::kprintln!("elf: {} segment(s), ~{} page(s)", plan.segments, plan.pages);
    }

    // Where the process starts has to be somewhere it is allowed to execute.
    // Without this the image is accepted, `jump_user` enters it, and the new
    // process dies on its first instruction: a fault attributed to a running
    // program rather than the refused image this is.
    if !validate::entry_executable(ehdr.e_entry, segs) {
        return Err(ImageError::EntryNotExecutable.as_str());
    }

    if ELF_TRACE {
        crate::kprintln!("elf: building ranges");
    }
    let regions = plan_regions(segs)?;
    if ELF_TRACE {
        crate::kprintln!("elf: planned {} regions", regions.len());
    }

    // Allocate the frames the planned regions need. Any failure here releases
    // what has been taken so far: a caller that retries must not see a
    // shrinking pool.
    if ELF_TRACE {
        crate::kprintln!("elf: allocating segments");
    }
    // Reserve the complete rollback ledger before taking any physical frames.
    // Each region contributes at most one entry, so the pushes cannot grow it.
    let mut loaded = elf_region_records::reserve(regions.len())?;
    for region in &regions {
        if ELF_TRACE {
            crate::kprintln!(
                "elf: alloc {} pages for vaddr=0x{:x} ({:?})",
                region.pages,
                region.start,
                region.flags
            );
        }
        // Allocate any free physical frames — the ELF's virtual address may be
        // occupied by the kernel binary itself (identity-mapped loader region),
        // so we don't try to allocate at the virtual address. Instead we map
        // the allocated physical frames to the ELF's virtual address in the
        // process address space.
        let phys = mm::with(|fa| fa.allocate(region.pages));
        match phys {
            Some(frame) => {
                loaded.push((region.start, frame.start, region.pages));
                if ELF_TRACE {
                    crate::kprintln!("  -> phys=0x{:x}", frame.start);
                }
            }
            None => {
                free_all(&loaded);
                return Err("no free frames for program segments");
            }
        }
    }
    if ELF_TRACE {
        crate::kprintln!("elf: segments done");
    }

    if ELF_TRACE {
        crate::kprintln!("elf: filling segments");
    }
    if let Err(e) = fill_all(data, segs, &loaded) {
        free_all(&loaded);
        return Err(e);
    }
    if ELF_TRACE {
        crate::kprintln!("elf: fill done");
    }

    if ELF_TRACE {
        crate::kprintln!("elf: applying relocations");
    }
    if let Err(e) = apply_relocations(data, &ehdr, exports, &loaded) {
        free_all(&loaded);
        return Err(e);
    }
    if ELF_TRACE {
        crate::kprintln!("elf: relocs done");
    }

    if ELF_TRACE {
        crate::kprintln!("elf: allocating stack");
    }
    let stack = match UserStack::new(USER_STACK_PAGES) {
        Ok(s) => s,
        Err(e) => {
            free_all(&loaded);
            return Err(e);
        }
    };
    // Defence in depth. The allocator refuses the image's window, so this can
    // only fire if that reservation is dropped or rebuilt — but the failure it
    // prevents is silent, not loud. Every frame is addressable at its own
    // physical address through the identity map, so a frame inside the image's
    // window is also a kernel-writable alias of a virtual address the image
    // occupies; handing one out for any purpose reopens the aliasing that
    // window is reserved to prevent. The stack no longer maps identity itself,
    // so this guards the reservation rather than this one caller. Cheaper to
    // state the rule than to debug that twice.
    let (run_base, run_pages) = stack.run();
    if mm::overlaps_user_window(run_base, run_pages) {
        stack.release_frames();
        free_all(&loaded);
        return Err("elf: stack run overlaps the user image window");
    }
    crate::kprintln!(
        "elf: stack 0x{:x}..0x{:x} guard=0x{:x} (run 0x{:x}+{}p)",
        stack.stack_base(),
        stack.stack_top(),
        stack.guard().start,
        run_base,
        run_pages
    );

    if ELF_TRACE {
        crate::kprintln!("elf: creating user address space");
    }
    let address_space = match AddressSpace::new_user() {
        Ok(aspace) => aspace,
        Err(e) => {
            crate::kprintln!("elf: address space error: {:?}", e);
            free_all(&loaded);
            stack.release_frames();
            return Err("address space creation failed");
        }
    };

    // Map all program segments as user pages (overwriting the supervisor
    // mapping inherited from the kernel mirror). W^X is enforced: the
    // conversion from requested permissions to leaf attributes lives in
    // `mm::audit`, so a request for both write and execute degrades to
    // read+write rather than producing a writable-executable page.
    for (region, &(vaddr, phys_addr, pages)) in regions.iter().zip(loaded.iter()) {
        if let Err(e) = address_space.map_user_range(
            vaddr,
            crate::mm::PhysFrame::from_addr(phys_addr),
            pages,
            region.flags,
        ) {
            crate::kprintln!("elf: map_user error: {:?}", e);
            // A half-mapped image is not loadable: it would fault at an
            // arbitrary instruction instead of failing here. Release
            // everything and report the failure.
            free_all(&loaded);
            stack.release_frames();
            address_space.destroy();
            return Err("failed to map program segment");
        }
    }

    // Map the stack's usable pages and leave the guard page unmapped.
    if let Err(e) = stack.map_into(&address_space) {
        crate::kprintln!("elf: stack map error: {:?}", e);
        free_all(&loaded);
        stack.release_frames();
        address_space.destroy();
        return Err("failed to map user stack");
    }

    // Evidence, not intent: walk the image's own page tables and record what
    // they say about the slot below the stack.
    let stack_guard = guard_check(&address_space, &stack);
    let wx_ambiguous_pages = regions.iter().filter(|r| r.mixed).map(|r| r.pages).sum();
    crate::kprintln!(
        "elf: stack guard walk slot=0x{:x} unmapped={} bits=0x{:x} ok={}",
        stack.guard().start,
        if stack_guard.guard_unmapped { 1 } else { 0 },
        stack_guard.bits(),
        if stack_guard.ok() { 1 } else { 0 },
    );
    if wx_ambiguous_pages > 0 {
        crate::kprintln!("elf: W^X ambiguous pages={wx_ambiguous_pages} (text and data share a page; executable wins)");
    }

    crate::kprintln!(
        "elf: address space ready (PML4=0x{:x})",
        address_space.pml4_phys()
    );

    Ok(Image {
        entry: ehdr.e_entry,
        regions: loaded,
        stack,
        stack_guard,
        wx_ambiguous_pages,
        address_space: Some(address_space),
    })
}

/// One planned, contiguous run of image pages sharing one permission set.
struct RegionPlan {
    start: u64,
    pages: u64,
    flags: UserPageFlags,
    /// An executable and a writable segment both cover at least one page of
    /// this run: no W^X-correct answer exists at 4 KiB granularity.
    mixed: bool,
}

/// Turn the validated `PT_LOAD` segments into page-granular, W^X-classified runs.
///
/// Permissions come from each segment's own `p_flags` rather than from the
/// address it happens to be linked at — the previous rule (`vaddr <
/// 0x500000` means text) mapped `.rodata` executable and `.data`/`.bss`
/// read-only, which is both wrong and fragile: it held only because no
/// current user program writes to `.data`.
///
/// The user linker script (`user/shared/user.ld`) does not page-align
/// segments, so a single 4 KiB page routinely holds both `.text` and `.data`.
/// Such a page is resolved executable-wins — the alternative is a
/// non-executable text page, which faults on the first instruction — and
/// counted as `mixed` so the compromise is reported rather than hidden.
///
/// `segs` has already been through [`validate::plan`], so every span is
/// representable and inside the reserved window. That is what makes the loop
/// below bounded by the window rather than by `p_memsz`, which is the whole
/// point of validating before planning.
fn plan_regions(segs: &[Seg]) -> Result<Vec<RegionPlan>, &'static str> {
    // Per-page union of the flags of every segment covering that page.
    let mut pages: Vec<(u64, u32)> = Vec::new();
    for seg in segs {
        let (start, span_pages) = match seg.mem_span() {
            Some(sp) => sp,
            None => return Err(ImageError::RangeOverflow.as_str()),
        };
        let end = match span_pages
            .checked_mul(mm::PAGE_SIZE)
            .and_then(|b| start.checked_add(b))
        {
            Some(e) => e,
            None => return Err(ImageError::RangeOverflow.as_str()),
        };
        let mut vaddr = start;
        while vaddr < end {
            match pages.iter_mut().find(|(p, _)| *p == vaddr) {
                Some((_, flags)) => *flags |= seg.p_flags,
                None => pages.push((vaddr, seg.p_flags)),
            }
            vaddr += mm::PAGE_SIZE;
        }
    }
    pages.sort_unstable_by_key(|&(p, _)| p);

    // Defence in depth for the rule `validate::plan` already applied: if the
    // page count exceeds the window, the reservation check above was dropped or
    // rebuilt, and continuing would allocate from a pool that cannot satisfy it.
    if pages.len() as u64 > mm::USER_IMAGE_WINDOW_PAGES {
        return Err(ImageError::ImageTooLarge.as_str());
    }

    let mut out: Vec<RegionPlan> = Vec::new();
    for (vaddr, flags) in pages {
        let exec = flags & PF_X != 0;
        let write = flags & PF_W != 0;
        let mixed = exec && write;
        // Executable wins over writable: a text page made non-executable
        // faults on the first instruction, whereas a data page that shares a
        // page with text becoming read-only merely constrains the program.
        let page_flags = if exec {
            UserPageFlags::RX
        } else if write {
            UserPageFlags::RW
        } else {
            UserPageFlags::RO
        };
        match out.last_mut() {
            Some(last)
                if last.flags == page_flags
                    && last.mixed == mixed
                    && last.start + last.pages * 4096 == vaddr =>
            {
                last.pages += 1;
            }
            _ => out.push(RegionPlan {
                start: vaddr,
                pages: 1,
                flags: page_flags,
                mixed,
            }),
        }
    }

    Ok(out)
}

/// Read the program-header table and keep every segment the loader maps.
///
/// Mechanical on purpose: this decides nothing about whether a segment is
/// *sane* — the rules that need the file's length and the reserved window all
/// live in `elf_validate`, where the host suite can drive them from synthetic
/// header values. The single judgement made here is the count, because holding
/// the segments is the thing that must not grow with `e_phnum`.
fn collect_loads(
    data: &[u8],
    phoff: usize,
    phentsize: usize,
    phnum: usize,
) -> Result<([Seg; MAX_PT_LOAD], usize), &'static str> {
    let mut out = [Seg::default(); MAX_PT_LOAD];
    let mut n = 0usize;
    for i in 0..phnum {
        let off = (phoff as u64) + (i as u64) * (phentsize as u64);
        if validate::read_fits(off, size_of_phdr() as u64, data.len()).is_none() {
            return Err(ImageError::PhdrsOutOfFile.as_str());
        }
        let ph: Phdr64 = read_at(data, off as usize)?;
        let seg = Seg::from(ph);
        if !seg.is_load() {
            continue;
        }
        if n >= MAX_PT_LOAD {
            return Err(ImageError::TooManySegments.as_str());
        }
        out[n] = seg;
        n += 1;
    }
    Ok((out, n))
}

impl From<Phdr64> for Seg {
    fn from(p: Phdr64) -> Seg {
        Seg {
            p_type: p.p_type,
            p_flags: p.p_flags,
            p_offset: p.p_offset,
            p_vaddr: p.p_vaddr,
            p_filesz: p.p_filesz,
            p_memsz: p.p_memsz,
        }
    }
}

fn fill_all(data: &[u8], segs: &[Seg], regions: &[(u64, u64, u64)]) -> Result<(), &'static str> {
    for &seg in segs {
        fill_segment(data, seg, regions)?;
    }
    Ok(())
}

fn free_all(regions: &[(u64, u64, u64)]) {
    for &(_, phys_addr, pages) in regions {
        // Register 1.30: this is the rollback path, so a refusal means the
        // image is gone but its frames are still marked allocated -- leaked
        // with no owner left to reclaim them. The bool is read out of the
        // closure rather than printed inside it: printing under `pmm.frames`
        // is lock-ordering rule 3.
        let freed = mm::with(|fa| fa.free(phys_addr, pages));
        if !freed {
            crate::kprintln!(
                "elf: rollback free refused for 0x{:x} x{} pages -- frames leaked",
                phys_addr,
                pages
            );
        }
    }
}

fn parse_header(data: &[u8]) -> Result<Ehdr64, &'static str> {
    if data.len() < 64 {
        return Err("image too small");
    }
    let ehdr: Ehdr64 = read_at(data, 0)?;
    if &ehdr.e_ident[0..4] != b"\x7fELF" {
        return Err("not ELF");
    }
    if ehdr.e_ident[4] != 2 {
        return Err("not ELF64");
    }
    if ehdr.e_type != ET_EXEC {
        return Err("not ET_EXEC");
    }
    if ehdr.e_machine != EM_X86_64 {
        return Err("not x86-64");
    }
    Ok(ehdr)
}

/// Translate a virtual address to its physical address using the loaded segments.
/// Returns `None` if the address is not within any allocated region.
fn vaddr_to_phys(vaddr: u64, regions: &[(u64, u64, u64)]) -> Option<u64> {
    for &(seg_vaddr, seg_phys, seg_pages) in regions {
        let seg_end = seg_vaddr + seg_pages * crate::mm::PAGE_SIZE;
        if vaddr >= seg_vaddr && vaddr < seg_end {
            return Some(seg_phys + (vaddr - seg_vaddr));
        }
    }
    None
}

/// Copy one `PT_LOAD` segment's file bytes (and zero its `.bss` tail) into the
/// frames backing `regions`.
///
/// The copy is **page by page**, translating each page on its own. Adjacent
/// virtual pages are not necessarily adjacent frames: `plan_regions` splits the
/// image on permission boundaries and each region is allocated separately, so
/// the allocator is free to place them wherever it likes. A single copy from
/// one physical base writes straight off the end of the first region's frames
/// and into whatever frame happens to follow them — and leaves the segment's
/// last page holding whatever that frame held before, which is kernel data and
/// therefore usually a kernel address. The symptom is a user process that
/// faults reading a pointer it never had.
fn fill_segment(data: &[u8], seg: Seg, regions: &[(u64, u64, u64)]) -> Result<(), &'static str> {
    let memsz = seg.p_memsz as usize;
    if memsz == 0 {
        return Ok(());
    }
    // Re-checked rather than trusted: this is the one bound that makes every
    // source byte the copy reads come from the image, so it is asserted where it
    // is used and not only where the segment was first read. It replaces
    // `off + filesz > data.len()`, which wrapped for a large `p_offset` and let
    // the copy read from the wrapped address and write what it found into the
    // image's own frames. A segment with no file bytes reads nothing, so its
    // `p_offset` is not consulted.
    if seg.p_filesz != 0 {
        validate::file_span_fits(seg.p_offset, seg.p_filesz, data.len() as u64)
            .map_err(ImageError::as_str)?;
    }
    let filesz = seg.p_filesz as usize;
    let off = seg.p_offset as usize;
    // PT_LOAD segments need not begin on a page boundary. Multiple segments
    // commonly share one page (for example .text followed by .rodata), so the
    // copy destination must retain the segment's offset within that page.
    let (first_page, span_pages) = match seg.mem_span() {
        Some(sp) => sp,
        None => return Err(ImageError::RangeOverflow.as_str()),
    };
    let page_offset = (seg.p_vaddr - first_page) as usize;
    let last_page = match span_pages
        .checked_mul(mm::PAGE_SIZE)
        .and_then(|b| first_page.checked_add(b))
    {
        Some(end) => (end - 1) & !(mm::PAGE_SIZE - 1),
        None => return Err(ImageError::RangeOverflow.as_str()),
    };

    let page_size = mm::PAGE_SIZE as usize;
    // Bytes of the segment already written, walked a page at a time.
    let mut done = 0usize;
    let mut page = first_page;
    while done < memsz {
        let phys = vaddr_to_phys(page, regions).ok_or("segment vaddr not in region")?;
        let start_in_page = if page == first_page { page_offset } else { 0 };
        let n = (page_size - start_in_page).min(memsz - done);
        // SAFETY: `phys` is a frame the allocator handed this image and the
        // kernel is identity-mapped, so it is addressable; the destination stays
        // inside the one page just translated.
        unsafe {
            let dst = (phys + start_in_page as u64) as *mut u8;
            let copied = n.min(filesz.saturating_sub(done));
            if copied > 0 {
                core::ptr::copy_nonoverlapping(data.as_ptr().add(off + done), dst, copied);
            }
            if n > copied {
                core::ptr::write_bytes(dst.add(copied), 0, n - copied);
            }
        }
        done += n;
        if page >= last_page || n == 0 {
            break;
        }
        page = page.saturating_add(mm::PAGE_SIZE);
    }
    Ok(())
}

fn apply_relocations(
    data: &[u8],
    ehdr: &Ehdr64,
    exports: &[Export],
    regions: &[(u64, u64, u64)],
) -> Result<(), &'static str> {
    let (shdrs, symtab_off, strtab_off) = parse_sections(data, ehdr)?;
    for sh in shdrs.iter() {
        if sh.sh_type != SHT_RELA || sh.sh_entsize < 24 {
            continue;
        }
        let count = (sh.sh_size / sh.sh_entsize) as usize;
        for i in 0..count {
            let rela: Rela64 = read_at(data, (sh.sh_offset as usize) + i * 24)?;
            let sym = (rela.r_info >> 32) as usize;
            let reltype = (rela.r_info & 0xFFFF_FFFF) as u32;
            // `--emit-relocs` writes absolute virtual addresses in r_offset.
            // Translate to the physical address where the segment was loaded.
            let vaddr = rela.r_offset;
            let p = vaddr_to_phys(vaddr, regions).ok_or("relocation vaddr not in region")?;
            let s = resolve_symbol(sym, &shdrs, symtab_off, strtab_off, exports, data)?;
            apply_one(p, vaddr, reltype, s, rela.r_addend)?;
        }
    }
    Ok(())
}

/// Returns section headers plus file offsets of symtab and the strtab that the
/// symtab links to (`.sh_link`, not merely the first STR TAB section).
fn parse_sections(data: &[u8], ehdr: &Ehdr64) -> Result<(Vec<Shdr64>, usize, usize), &'static str> {
    let shnum = ehdr.e_shnum as usize;
    let shentsize = ehdr.e_shentsize as usize;
    if shentsize < size_of_shdr() {
        return Err("bad shdrs");
    }
    let shoff = ehdr.e_shoff as usize;
    validate::table_fits(
        data.len() as u64,
        ehdr.e_shoff,
        ehdr.e_shentsize as u64,
        ehdr.e_shnum as u64,
        size_of_shdr() as u64,
    )
    .map_err(ImageError::as_str)?;
    if shnum == 0 {
        return Err("shdrs out of file");
    }
    let mut shdrs = Vec::with_capacity(shnum);
    let mut symtab_off = 0usize;
    let mut symtab_link = 0usize;
    for i in 0..shnum {
        let sh: Shdr64 = read_at(data, shoff + i * shentsize)?;
        if sh.sh_type == SHT_SYMTAB {
            symtab_off = sh.sh_offset as usize;
            symtab_link = sh.sh_link as usize;
        }
        shdrs.push(sh);
    }
    if symtab_off == 0 {
        return Err("image has no symtab (was it stripped?)");
    }
    let strtab_sh = shdrs
        .get(symtab_link)
        .ok_or("symtab has no linked string table")?;
    let strtab_off = strtab_sh.sh_offset as usize;
    if strtab_sh.sh_type != SHT_STRTAB {
        return Err("symtab string table missing");
    }
    Ok((shdrs, symtab_off, strtab_off))
}

/// Resolve symbol `index` from the image symtab: in-image values resolve
/// directly; undefined symbols must match a kernel export.
fn resolve_symbol(
    index: usize,
    _shdrs: &[Shdr64],
    symtab_off: usize,
    strtab_off: usize,
    exports: &[Export],
    data: &[u8],
) -> Result<u64, &'static str> {
    if index == 0 {
        return Ok(0);
    }
    let sym: Sym64 = read_at(data, symtab_off + index * size_of_sym())?;
    if sym.st_shndx != SHN_UNDEF {
        return Ok(sym.st_value);
    }
    // Undefined: look it up in the kernel export surface.
    let name = symbol_name(data, strtab_off, sym.st_name)?;
    for (n, addr) in exports {
        if *n == name {
            return Ok(*addr);
        }
    }
    Err("undefined symbol not in kernel exports")
}

fn symbol_name(data: &[u8], strtab_off: usize, index: u32) -> Result<&str, &'static str> {
    let base = strtab_off + index as usize;
    let mut end = base;
    while end < data.len() && data[end] != 0 {
        end += 1;
    }
    if end >= data.len() {
        return Err("symbol name out of strtab");
    }
    // SAFETY: names produced by the image toolchain are printable ASCII.
    Ok(unsafe { core::str::from_utf8_unchecked(&data[base..end]) })
}

fn apply_one(
    physical_dst: u64,
    virtual_place: u64,
    reltype: u32,
    s: u64,
    addend: i64,
) -> Result<(), &'static str> {
    let dst = physical_dst as *mut u8;
    unsafe {
        match reltype {
            R_X86_64_64 => write_u64(dst, s.wrapping_add(addend as u64)),
            R_X86_64_PC32 | R_X86_64_PLT32 => {
                let v = s.wrapping_add(addend as u64);
                write_u32(dst, (v.wrapping_sub(virtual_place)) as u32)
            }
            R_X86_64_RELATIVE => write_u64(dst, addend as u64),
            R_X86_64_32 => write_u32(dst, (s.wrapping_add(addend as u64)) as u32),
            R_X86_64_32S => write_u32(dst, (s.wrapping_add(addend as u64)) as u32),
            // ET_EXEC images have a fixed address and the static linker has
            // already populated both the RIP-relative displacement and GOT
            // slot for defined symbols. `--emit-relocs` merely preserves the
            // record; applying S+A-P here would incorrectly target the
            // function body rather than its GOT entry.
            R_X86_64_GOTPCREL => {}
            _ => return Err("unsupported relocation type"),
        }
    }
    Ok(())
}

unsafe fn write_u32(p: *mut u8, v: u32) {
    core::ptr::write_unaligned(p as *mut u32, v.to_le())
}

unsafe fn write_u64(p: *mut u8, v: u64) {
    core::ptr::write_unaligned(p as *mut u64, v.to_le())
}

const fn size_of_phdr() -> usize {
    core::mem::size_of::<Phdr64>()
}
const fn size_of_shdr() -> usize {
    core::mem::size_of::<Shdr64>()
}
const fn size_of_sym() -> usize {
    core::mem::size_of::<Sym64>()
}

fn read_at<T: Copy + Default>(data: &[u8], off: usize) -> Result<T, &'static str> {
    let size = core::mem::size_of::<T>();
    // Checked: `off + size > data.len()` wrapped for a header field large
    // enough, and the unchecked `data.as_ptr().add(off)` below then read
    // wherever the wrap landed. Callers pass offsets taken from the image.
    if validate::read_fits(off as u64, size as u64, data.len()).is_none() {
        return Err("read out of image");
    }
    // SAFETY: range checked; the image is read-only bytes copied from the
    // embedded blob (never written by the loader).
    Ok(unsafe { core::ptr::read_unaligned(data.as_ptr().add(off) as *const T) })
}
