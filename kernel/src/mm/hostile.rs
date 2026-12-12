//! Hostile-input tests for the memory-protection surface.
//!
//! These are the negative cases: not "the mapping is what the loader says"
//! but "the thing an attacker would try is refused". Each `check_*` returns
//! what it *observed* rather than a verdict, and `shell` turns that into a
//! marker and a reason — a test that only says "hostile inputs: FAIL" is a
//! test that has to be re-debugged every time it fails.
//!
//! Everything here runs against a real image loaded by the real loader, or
//! against real live processes. A hostile test performed on a synthetic
//! address space proves the API, which the fixtures already do; the question
//! these answer is whether the *system* refuses.

use crate::mm::address_space::{AddressSpace, VmError};
use crate::mm::audit::{self, Range};
use crate::mm::vmm;

/// What a real loaded image's page tables say about its own regions.
#[derive(Clone, Copy, Debug, Default)]
pub struct LoadedPerms {
    /// The page holding the entry point is executable.
    pub text_executable: bool,
    /// …and not writable, so a text write faults.
    pub text_read_only: bool,
    /// The stack's first usable page is writable.
    pub stack_writable: bool,
    /// …and not executable, so executing on the stack faults.
    pub stack_nx: bool,
    /// The slot below the stack has no mapping at all.
    pub guard_unmapped: bool,
    /// A slot that is *not* a guard is mapped (the check's own control).
    pub control_mapped: bool,
    /// Pages where an executable and a writable segment share one 4 KiB page,
    /// so no W^X-correct permission exists at this granularity. Zero for a
    /// program whose segments are page-aligned; non-zero is reported, not
    /// hidden.
    pub wx_ambiguous_pages: u64,
    /// Addr/permission details for the serial log.
    pub text_addr: u64,
    pub stack_addr: u64,
    pub guard_addr: u64,
    pub text_perms: &'static str,
    pub stack_perms: &'static str,
}

/// Load a real program and read its permissions out of its own page tables.
///
/// The image is released before returning, so this costs the load and nothing
/// else. "What the page tables say" is the whole point: the loader's intent is
/// not evidence, and a mapping that was silently never applied would look
/// identical from the loader's side.
pub fn loaded_perms(name: &str) -> Result<LoadedPerms, &'static str> {
    let blob = crate::embedded::find(name).ok_or("unknown program")?;
    let exports: [crate::elf::Export; 1] = [("aios_syscall", crate::syscall::syscall_address())];
    let image = crate::elf::load(blob, &exports)?;

    let pml4 = match image.address_space.as_ref() {
        Some(a) => a.pml4_phys(),
        None => {
            image.release();
            return Err("image has no address space");
        }
    };

    let mut out = LoadedPerms::default();

    // The text page: whichever region holds the entry point.
    let entry_page = image.entry & !(crate::mm::PAGE_SIZE - 1);
    out.text_addr = entry_page;
    match vmm::walk(pml4, entry_page) {
        Some(m) => {
            let a = m.attrs();
            out.text_perms = a.perms();
            out.text_executable = a.executable();
            out.text_read_only = !a.writable();
        }
        None => {
            image.release();
            return Err("entry point is not mapped");
        }
    }

    // The stack's first usable page, and its last (the initial RSP).
    out.stack_addr = image.stack_base();
    let stack = vmm::walk(pml4, image.stack_base());
    let top = vmm::walk(pml4, image.stack.stack_top() - 1);
    match (stack, top) {
        (Some(m), Some(t)) => {
            let a = m.attrs();
            out.stack_perms = a.perms();
            out.stack_writable = a.writable() && t.attrs().writable();
            out.stack_nx = !a.executable() && !t.attrs().executable();
        }
        _ => {
            image.release();
            return Err("stack is not mapped");
        }
    }

    out.guard_addr = image.stack.guard().start;
    out.guard_unmapped = vmm::walk(pml4, out.guard_addr).is_none();
    // Control: a slot that is *not* a guard is mapped, so an "unmapped" answer
    // above means something. It cannot be the page below the guard any more:
    // the stack now sits at the top of the user half, far outside the region
    // `AddressSpace::new_user` mirrors, so the slot below it is genuinely
    // empty. This is a page of the mirrored kernel RAM every process inherits,
    // named directly instead.
    out.control_mapped = vmm::walk(pml4, crate::mm::USER_IMAGE_LIMIT).is_some();

    out.wx_ambiguous_pages = image.wx_ambiguous_pages;

    image.release();
    Ok(out)
}

/// Outcome of [`upgrade_check`].
#[derive(Clone, Copy, Debug, Default)]
pub struct UpgradeCheck {
    /// Asking for write *and* execute degrades to read+write, never to W^X.
    pub wx_degraded: bool,
    /// A kernel mapping requested with the USER bit does not come out user
    /// accessible.
    pub kernel_user_stripped: bool,
    /// Re-protecting a range that spans a guard hole leaves the hole
    /// unmapped: the API never invents a mapping to satisfy a range.
    pub hole_not_upgraded: bool,
}

/// Try to talk the mapping API into giving out more than it should.
///
/// Three attempts, because there are three different ways to ask:
///
/// 1. request a page that is both writable and executable;
/// 2. request a *kernel* mapping and smuggle the USER bit through it;
/// 3. run a protection pass over a range that spans a guard hole, which is
///    the case where a range-driven API is most tempted to fill the gap in.
pub fn upgrade_check() -> Result<UpgradeCheck, VmError> {
    let mut out = UpgradeCheck::default();

    // (1) W^X is enforced by the conversion itself, not by the caller.
    let both = audit::perms_to_attrs(audit::perms::RW | audit::perms::EXECUTE);
    let attrs = audit::Attrs::new(both);
    out.wx_degraded = attrs.writable() && !attrs.executable();

    let space = AddressSpace::new_user()?;
    let pml4 = space.pml4_phys();

    // (2) The kernel mirror must stay supervisor-only even when asked.
    let frame = crate::mm::alloc_frame().ok_or(VmError::NoMemory)?;
    space.map_kernel_shared(
        frame.start,
        frame.start,
        1,
        vmm::flags::PRESENT | vmm::flags::WRITABLE | vmm::flags::USER,
    )?;
    out.kernel_user_stripped = match vmm::walk(pml4, frame.start) {
        Some(m) => !m.attrs().user(),
        None => false,
    };

    // (3) A protection pass over a guard hole must not fill it.
    let stack = crate::mm::stack::UserStack::new(4).map_err(|_| VmError::NoMemory)?;
    stack.map_into(&space)?;
    let run = Range::new(stack.run().0, stack.run().1);
    let _ = vmm::protect_ranges(
        pml4,
        core::slice::from_ref(&run),
        vmm::flags::PRESENT | vmm::flags::WRITABLE | vmm::flags::USER | vmm::flags::NXE,
    );
    // A whole pass over the run, asking for user RW — the guard must still be
    // absent afterwards, or "protect" would be a way to un-guard a stack.
    out.hole_not_upgraded = vmm::walk(pml4, stack.guard().start).is_none()
        && vmm::walk(pml4, stack.stack_base()).is_some();

    space.destroy();
    stack.release_frames();
    let _ = crate::mm::with(|fa| fa.free(frame.start, 1));
    Ok(out)
}

/// Outcome of [`cross_process_check`].
#[derive(Clone, Copy, Debug, Default)]
pub struct CrossProcessCheck {
    /// A owns its own stack (control: the check is not just refusing
    /// everything).
    pub owns_own_stack: bool,
    /// A owns its own image.
    pub owns_own_image: bool,
    /// A's page tables resolve the stack's virtual address to A's own frames.
    ///
    /// Every process maps its stack at the same virtual range, so no
    /// *address* comparison can tell A's stack from B's — the same reason
    /// "does A own B's image?" is not asked (see `images_share_link_address`).
    /// What does distinguish them is which frames the shared address resolves
    /// to, and that is the isolation mechanism itself: separate PML4s over
    /// exclusively-owned frames.
    pub stack_maps_own_frames: bool,
    /// A does not own its *own* guard page.
    pub refuses_own_guard: bool,
    /// A does not own kernel memory that sits inside the user address range.
    pub refuses_kernel_memory: bool,
    /// The kernel (pid 0) owns nothing.
    pub kernel_owns_nothing: bool,
    /// A's own stack is user-accessible in A's page tables (control).
    pub own_stack_user: bool,
    /// The frames A's stack resolves to are *not* any part of B's stack run.
    ///
    /// Stated over frames rather than over the address B would use, because
    /// both processes name their stack by the same address. Given the shared
    /// range this is the only form of the question with a discriminating
    /// answer, and it is the property that matters: B's frames are reachable
    /// from A by no user mapping at all.
    pub other_frames_unreachable: bool,
    /// True when both images happen to be linked at the same virtual address,
    /// which is why "does A own B's image?" is not a usable discriminator
    /// here. Recorded so the gap is visible rather than silently dropped.
    pub images_share_link_address: bool,
    /// True for exactly the same reason, and now always: every process maps
    /// its stack at one fixed address. Recorded so the log says why isolation
    /// is asserted over frames rather than over the address.
    pub stacks_share_link_address: bool,
    pub pid_a: u16,
    pub pid_b: u16,
}

impl CrossProcessCheck {
    pub fn ok(&self) -> bool {
        self.owns_own_stack
            && self.owns_own_image
            && self.stack_maps_own_frames
            && self.other_frames_unreachable
            && self.refuses_own_guard
            && self.refuses_kernel_memory
            && self.kernel_owns_nothing
            && self.own_stack_user
    }
}

/// Two live processes, each asked whether it owns the other's memory.
///
/// This is the check that matters and is easy to skip: the kernel services
/// syscalls at CPL 0 and does **not** switch to the process page table, so a
/// pointer is only as safe as the ownership comparison behind it. Bounds
/// checks cannot substitute — page tables, the frame bitmap and the whole
/// identity map live below `USER_TOP`, so an address can be a perfectly
/// canonical user address and still name kernel memory.
///
/// Both processes are spawned (they run to completion and wait as zombies,
/// which keeps their PCBs live) and reaped before returning.
pub fn cross_process_check() -> Result<CrossProcessCheck, &'static str> {
    // The kernel owns no user memory, so even an address a process owns must
    // be refused when the caller is the kernel.
    let kernel_owns_nothing =
        !crate::proc::owns_range(0, 0x40_0000, 4096) && !crate::proc::owns_range(0, 0x1000, 4096);
    let mut out = CrossProcessCheck {
        kernel_owns_nothing,
        ..CrossProcessCheck::default()
    };

    let pid_a = crate::proc::spawn("hello", &[])?;
    let pid_b = crate::proc::spawn("echo", &["x"])?;
    out.pid_a = pid_a;
    out.pid_b = pid_b;

    let a_stack = crate::proc::stack_of(pid_a).ok_or("no stack for process A")?;
    let b_stack = crate::proc::stack_of(pid_b).ok_or("no stack for process B")?;
    let a_image = crate::proc::image_of(pid_a).ok_or("no image for process A")?;
    let b_image = crate::proc::image_of(pid_b).ok_or("no image for process B")?;

    let owns = |pid: u16, base: u64, pages: u64| {
        crate::proc::owns_range(pid, base, pages * crate::mm::PAGE_SIZE)
    };

    out.owns_own_stack = owns(pid_a, a_stack.0, a_stack.1);
    out.owns_own_image = owns(pid_a, a_image.0, a_image.1);
    // `a_stack` and `b_stack` are the *same* range now — every process maps
    // its stack at `USER_STACK_VA_TOP` — so `!owns(pid_a, b_stack)` is
    // necessarily false and would be a test that can only fail. The question
    // is re-stated over frames below.
    out.stacks_share_link_address = a_stack == b_stack;

    // "Does A own B's image?" is deliberately not asked. Every user program is
    // linked at a fixed address and several share one (0x400000 for
    // hello/primes/echo/badcap), so A's own image range can be byte-identical
    // to B's and the ownership rule — which compares against the *caller's*
    // ranges — cannot tell them apart. That is not the isolation mechanism:
    // separate page tables are, and `other_stack_not_user` tests that
    // directly. Recorded here so the gap is visible.
    out.images_share_link_address = a_image.0 == b_image.0;

    // The isolation property, read out of A's page tables rather than compared
    // as ranges: B's stack is either absent from A's mappings or present but
    // supervisor-only. Either way Ring 3 in A cannot reach it. A's own stack
    // is the control — it must be user-accessible in A's own tables.
    if let Some(a_pml4) = crate::proc::pml4_of(pid_a) {
        out.own_stack_user = match vmm::walk(a_pml4, a_stack.0) {
            Some(m) => m.attrs().user(),
            None => false,
        };

        // Isolation, read out of A's page tables as a statement about frames.
        // The stack is mapped at one virtual address for every process, so
        // walking A's tables at "B's stack base" reaches A's own stack and
        // proves nothing either way. Resolving the address and asking *which
        // frames* it landed on does discriminate: A's PML4 is built only from
        // frames A owns, so the answer must be A's stack run and cannot be
        // B's.
        let a_run = crate::proc::stack_run_of(pid_a);
        let b_run = crate::proc::stack_run_of(pid_b);
        if let (Some((a_phys, a_pages)), Some((b_phys, b_pages))) = (a_run, b_run) {
            let in_run = |frame: u64, base: u64, pages: u64| {
                frame >= base && frame < base + pages * crate::mm::PAGE_SIZE
            };
            match vmm::walk(a_pml4, a_stack.0) {
                Some(m) => {
                    out.stack_maps_own_frames = in_run(m.phys, a_phys, a_pages);
                    out.other_frames_unreachable = !in_run(m.phys, b_phys, b_pages);
                }
                None => {
                    // No mapping at all is also isolation, but it would mean
                    // the stack was never mapped, which `own_stack_user`
                    // already reports.
                    out.stack_maps_own_frames = false;
                    out.other_frames_unreachable = false;
                }
            }
        }
    }

    // A process may not name its own guard page either: it is allocated but
    // deliberately outside the range the process owns, so a syscall that names
    // it is refused rather than faulting.
    let guard = a_stack.0.saturating_sub(crate::mm::PAGE_SIZE);
    out.refuses_own_guard = !owns(pid_a, guard, crate::mm::PAGE_SIZE);

    // Kernel memory inside the user address range: the kernel image is
    // identity-mapped well below USER_TOP, so this is reachable by the kernel
    // and would be readable if ownership were not checked.
    if let Some((base, _size)) = vmm::kernel_image() {
        out.refuses_kernel_memory = !owns(pid_a, base, crate::mm::PAGE_SIZE);
    }

    let _ = crate::proc::wait(pid_a);
    let _ = crate::proc::wait(pid_b);
    Ok(out)
}
