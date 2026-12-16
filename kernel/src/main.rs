#![no_std]
#![no_main]
#![deny(asm_sub_register)]

extern crate alloc;

mod acpi;
mod arch;
// Which boot the machine asked for (DESKTOP-boot): the self-test battery, or
// the desktop session straight after init. Pure rules plus the fw_cfg port, and
// host-tested through `xtask/src/bootcfg_tests.rs` via `#[path]`.
mod bootcfg;
mod bus_test;
mod cpu;
// GPU-7 AMD Raphael iGPU identify + register-window layout (pure rules, also
// host-tested through `xtask/src/gpu_tests.rs` via `#[path]`). Kept as a
// sibling of `gpu/amd/` (steps 3+5) rather than inside it, so
// the two trees never resolve to the same module name.
#[path = "gpu/amd_identify.rs"]
mod gpu_amd_identify;
// GPU-9 NVIDIA GSP-RM bring-up: the pure rules under `gpu/nvidia/`. Declared as
// ONE directory module, not per-file `#[path]`s: `regwin.rs` reaches
// `identify.rs` through `super::`, which only resolves when the whole tree is a
// module. `gpu_test.rs` uses `crate::gpu_nvidia::{identify,regwin}`.
#[path = "gpu/nvidia/mod.rs"]
mod gpu_nvidia;
mod gpu_test;
// The desktop terminal. Declared so the adapter is type-checked in the default
// build rather than existing only as dormant code: it renders through
// `aios-text-render`, whose glyph drawing, VT-100 parser and framebuffer
// adapter are host-tested. Nothing calls `desktop::init()` yet, so the two
// functions in `desktop/mod.rs` are reported unused -- that is the wiring step,
// and it belongs with whoever owns the framebuffer bring-up.
mod desktop;
mod elf;
mod elf_validate;
mod embedded;
// Console-facing file commands (ls/cat/save/rm). Pure data in, pure data out --
// no console access and no global shell state -- so the guest battery in
// `ipctest.rs` can drive the same code the interactive shell drives. See
// `docs/WORKBUDDY_DESKTOP_FILE_WORKFLOW_20260924.md`.
mod file_stream;
mod filecmd;
mod fileio;
mod fpu_model;
mod fpu_test;
mod graphics;
mod hardware;
mod input;
mod interrupt;
mod iommu;
mod ipc;
mod ipc_lifetime;
mod ipc_race_test;
mod logger;
mod m1_test;
mod m2_test;
mod m3_test;
mod memory;
mod msix;
// Gate 5A multicore execution battery. Summoned last by shell::selftest:
// it turns AP scheduling on, so everything after it runs on a parallel
// machine and every earlier battery keeps its single-CPU meaning.
mod mm;
#[allow(dead_code)]
mod multicore_test;
mod panic;
mod percpu;
mod proc;
mod ring3_test;
mod scheduler;
// The scheduler's pure rules. No `crate::` dependencies and no allocator, so
// `xtask/src/sched_model_tests.rs` compiles the same file on the host and unit
// tests it off-target. Wiring `proc` to it is Gate 4 work; until then the
// module is rules-only and nothing in the kernel calls it.
mod ipctest;
#[allow(dead_code)]
mod sched_model;
mod shell;
mod storage;
mod svcmgr;
#[allow(dead_code)]
mod svcmgr_model;
mod sync;
mod syscall;
mod waitq;
#[allow(dead_code)]
mod waitq_model;
// Lock diagnostics (Gate 5C). No `crate::` dependencies and no allocator, so
// `xtask/src/sync_diag_tests.rs` compiles the same file on the host and tests
// the diagnostics the kernel will run. The kernel `LockSource` lives in
// `lock_src`; first production consumer is `syscall::AUDIT` (`audit.ring`).
mod lock_src;
mod sync_diag;

use log::info;
use uefi::boot::MemoryType;
use uefi::prelude::*;
use uefi::Status;

/// Kernel version string (crate version from Cargo.toml).
pub const fn kernel_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Permanently relocate the BSP onto an image-free, identity-mapped kernel
/// stack. The firmware hands the BSP a stack that overlaps the loaded image's
/// `.text`, so any deep stack growth (interrupt frames, the LAPIC timer test,
/// the shell) clobbers live code. `tail_jump_to_stack` sets RSP to a freshly
/// allocated low stack and tail-jumps into the continuation, so the BSP never
/// returns to the overlapping firmware stack for the rest of the boot.
#[inline(never)]
fn relocate_bsp_stack(db: &memory::MemoryDb) -> ! {
    // Reserve the BSP's dedicated kernel stack in image-free low memory, the
    // same region the AP stacks live in (identity-mapped and far from `.text`).
    const BSP_STACK_PAGES: u64 = 32;
    let bottom = match crate::mm::alloc_frame_range(BSP_STACK_PAGES) {
        Some(f) => f.start,
        None => {
            crate::kprintln!("[BOOT] ERROR: no memory for BSP kernel stack");
            loop {}
        }
    };
    let top = bottom + BSP_STACK_PAGES * crate::mm::PAGE_SIZE;
    // SAFETY: `top` is the top of a dedicated 128KiB kernel stack in
    // identity-mapped memory; `boot_tail` never returns, so no code runs on the
    // superseded firmware stack afterward. `db` is `memory::installed()`, the
    // kernel static, not the `boot_main` frame this jump abandons.
    unsafe {
        tail_jump_to_stack(
            top,
            boot_tail as extern "C" fn(*const core::ffi::c_void) -> Status as usize,
            (db as *const memory::MemoryDb).cast(),
        )
    }
}

// Set `rsp` to the low BSP kernel stack, stage the continuation's argument,
// then tail-jump into it so the new stack is used from here on (never returns).
core::arch::global_asm!(
    ".global tail_jump_to_stack",
    "tail_jump_to_stack:",
    "    mov rsp, rcx",  // rcx = new stack top
    "    and rsp, -16",  // keep 16-byte alignment
    "    sub rsp, 0x28", // shadow space + give the callee prologue room
    "    mov rcx, r8",   // r8 = continuation argument ("db" pointer)
    "    jmp rdx",       // rdx = continuation (tail call, never returns)
);

extern "C" {
    fn tail_jump_to_stack(top: u64, cont: usize, arg0: *const core::ffi::c_void) -> !;
}

#[entry]
fn efi_main() -> Status {
    // The firmware bootstraps the BSP on a stack that may overlap the kernel
    // image. boot_main does the shallow (frame-light) setup on it, then
    // relocate_bsp_stack moves the BSP onto an image-free low stack for the
    // remainder of the boot (AP bring-up, timer test, shell).
    boot_main()
}

/// Firmware-stack extent while the BSP is still on it.
///
/// The stack grows down. `efi_main` says it may overlap the image, so the
/// LoadedImage extent does not cover the part that extends below the image
/// base. The range is the page that contains RSP, plus 128 KiB below that
/// page: the same depth as `BSP_STACK_PAGES` (32), which is the stack the
/// BSP moves onto later.
fn firmware_stack_extent() -> (u64, u64) {
    let rsp: u64;
    unsafe {
        core::arch::asm!(
            "mov {}, rsp",
            out(reg) rsp,
            options(nomem, nostack, preserves_flags)
        );
    }
    const FIRMWARE_STACK_MARGIN: u64 = 32 * mm::PAGE_SIZE;
    let page = rsp & !(mm::PAGE_SIZE - 1);
    let start = page.saturating_sub(FIRMWARE_STACK_MARGIN);
    let bytes = page.saturating_add(mm::PAGE_SIZE).saturating_sub(start);
    (start, bytes)
}

/// Emit a fixed boot diagnostic without the formatted logger's stack buffer.
#[inline(never)]
fn raw_boot_message(msg: &[u8]) {
    for &byte in msg {
        arch::x86_64::serial::write_byte(byte);
    }
}

#[inline(never)]
/// Raw halt: a preformatted string, one raw byte at a time, and nothing else.
///
/// Used where the formatted logger is unavailable or unsafe. After the
/// handoff its scratch buffer lived on the firmware stack this function
/// abandoned at `exit_boot_services`, and the shell must not start on a map
/// the kernel could not fully adopt. Before the handoff (the LoadedImage
/// failure, plan step 4) a formatted print would use a stack buffer on the
/// live firmware stack, which is the corruption `vmm::capture_kernel_image`'s
/// note records. COM1 is plain port I/O, so it is safe in both places, and the
/// halt is deliberately silent beyond the string.
fn halt_post_exit(msg: &[u8]) -> ! {
    raw_boot_message(msg);
    loop {}
}

fn boot_main() -> Status {
    // Order matters: the serial console must be live before any logging starts.
    arch::initialize();
    logger::init();

    // Initialize the kernel heap before any alloc usage: `mm::init`'s region
    // building takes a `Vec`, and so does the pool's bitmap split. `HEAP_MEM`
    // is image memory, so this uses no boot service.
    mm::heap::init();

    // LoadedImage extent before the pool records it. The handle drops inside
    // the capture. HEAP_MEM and MEMORY_DB are statics inside that extent.
    // The GetMemoryMap scratch buffer is freed when `capture` returns; its
    // type is loader data, which the pool filter does not admit.
    if !mm::vmm::capture_kernel_image() {
        // Plan step 4: halt with a preformatted string and a raw byte write,
        // not a formatted log — a formatted print uses a stack buffer on the
        // firmware stack, and that buffer is what corrupted the first process
        // exit (see the note in `vmm::capture_kernel_image`).
        halt_post_exit(b"Memory: ERROR LoadedImage extent unavailable; halting\n");
    }

    // GOP, one shot: select, SetMode only when the current mode is unacceptable,
    // read the mode and the framebuffer again, store that descriptor. Headless
    // is a successful result. The exclusive handle drops inside the acquire.
    graphics::init_boot_graphics();

    // Sizing GetMemoryMap, still boot services. A `Firmware` error keeps the
    // packaged empty-DB fallback — the empty map is not installed, and
    // `alloc_bitmap` refuses it (no regions) with the usual halt before the
    // handoff, so the fallback records the failure rather than promising a
    // shell. A map longer than the kernel buffer halts here too.
    let captured = match memory::MemoryDb::capture(MemoryType::LOADER_DATA) {
        Ok(db) => db,
        Err(memory::CaptureError::ExceedsCapacity) => {
            halt_post_exit(b"Memory: ERROR map exceeds the kernel buffer; halting\n");
        }
        Err(memory::CaptureError::Firmware(status)) => {
            raw_boot_message(b"Memory: ERROR capturing UEFI memory map: 0x");
            for digit in (0..usize::BITS / 4).rev() {
                let nibble = ((status.0 >> (digit * 4)) & 0xf) as u8;
                let byte = if nibble < 10 {
                    b'0' + nibble
                } else {
                    b'a' + nibble - 10
                };
                arch::x86_64::serial::write_byte(byte);
            }
            raw_boot_message(b"\n");
            // Packaged fallback: an empty DB keeps the capture total (every
            // descriptor refused, none silently dropped). It never reaches the
            // shell — the pool refuses it moments later and the boot halts.
            memory::MemoryDb::empty()
        }
    };

    // Snapshot the configuration-table root while firmware mappings are live.
    // No root reference or UEFI table lookup is used after the handoff.
    if let Err(reason) = acpi::capture_root(&captured) {
        raw_boot_message(b"ACPI: ERROR root snapshot: ");
        raw_boot_message(reason.as_bytes());
        halt_post_exit(b"; halting\n");
    }

    // Plan C2: `allocate_pool` is a boot service, so the frame bitmap is
    // allocated here — the last boot-service allocation before the handoff —
    // and `FrameAlloc::new` (inside `mm::init`, below) only consumes it. Same
    // fail-closed halt as the steps around it.
    let Some(bitmap) = mm::pmm::alloc_bitmap(&captured) else {
        halt_post_exit(b"Memory: ERROR frame bitmap allocation failed; halting\n");
    };
    mm::pmm::install_bitmap(bitmap);

    // The handoff (EBS C4). The crate tries GetMemoryMap + ExitBootServices
    // twice and cold-resets if both attempts fail, so a return is a successful
    // exit and its map is the only accurate one. Nothing of ours runs inside
    // that two-try loop: no log, no allocate, no protocol, no pool free, and
    // no second retry around the call — the failure policy is the crate's
    // COLD reset.
    let final_map = unsafe { uefi::boot::exit_boot_services(MemoryType::LOADER_DATA) };

    // Copy the final map into the kernel's buffer and publish it once. A map
    // longer than the buffer is a halt, never a prefix — and this halt is
    // post-exit, so it is the raw-serial `halt_post_exit`, not the formatted
    // logger.
    let Some(final_db) = memory::MemoryDb::from_final_map(&final_map) else {
        halt_post_exit(b"Memory: ERROR final map exceeds the kernel buffer; halting\n");
    };
    memory::install(final_db);
    let db = memory::installed();

    // Establish NXE after firmware's last boot-service call and before any
    // kernel paging setup. Refusal must not enter the formatted logger.
    if let Err(msg) = arch::x86_64::enable_bsp_nx() {
        halt_post_exit(msg);
    }

    // Boot manifest, after the single install (D1). `memory::report` reads the
    // installed static — a `db` captured before `install` would panic on the
    // one-shot publish — and PCI enumeration stays before `vmm::init` because
    // ECAM resolves through the kernel page tables.
    info!("AIOS Kernel {}", kernel_version());
    info!("Architecture: {}", arch::name());

    cpu::report();
    memory::report(db);

    info!("PCI:");
    hardware::pci::enumerate();

    info!("VirtIO:");
    hardware::pci::report_virtio();

    info!("Hardware discovery complete.");
    info!("Type 'help' at the aios> prompt. Boot shell ready.");

    if !mm::init(db) {
        info!("mm: frame allocator failed; halting");
        loop {}
    }
    let Some((image_base, image_size)) = mm::vmm::kernel_image() else {
        info!("Memory: ERROR LoadedImage extent missing after capture; halting");
        loop {}
    };
    let image_pages = image_size.div_ceil(mm::PAGE_SIZE);
    let (stack_base, stack_bytes) = firmware_stack_extent();
    let stack_pages = stack_bytes.div_ceil(mm::PAGE_SIZE);
    let fb = graphics::descriptor().and_then(|desc| {
        if desc.phys_addr == 0 || desc.size_bytes == 0 {
            None
        } else {
            Some((
                desc.phys_addr,
                (desc.size_bytes as u64).div_ceil(mm::PAGE_SIZE),
            ))
        }
    });
    // A range outside the pool (the GOP aperture can sit above the last
    // usable page) is recorded in `reserved` and is not written into `free`.
    mm::with(|fa| {
        fa.reserve_range(image_base, image_pages);
        fa.reserve_range(stack_base, stack_pages);
        if let Some((addr, pages)) = fb {
            fa.reserve_range(addr, pages);
        }
    });
    proc::init();

    // Phase 3 handover: set up GDT (Ring 3 / TSS / sysret), paging, IDT,
    // and syscall MSRs before entering userland.
    // Refuse a malformed map (a usable descriptor's end overflows) with the same
    // fail-closed halt the pool and the extent capture use.
    let Some(top) = db.top_address() else {
        info!("Memory: ERROR usable descriptor end overflows; halting");
        loop {}
    };
    let ksp = mm::vmm::init(top).expect("paging init failed");
    let stack_top =
        crate::mm::with(|fa| fa.alloc(16)).expect("no IST stack") + 16 * mm::vmm::PAGE_SIZE;
    arch::init_gdt(stack_top);
    arch::init_idt();
    arch::init_syscall(syscall::syscall_address());
    unsafe { mm::vmm::load_cr3(ksp) };

    // Everything from here on runs on the BSP's dedicated image-free kernel
    // stack (relocated in-place, never returning to the firmware stack).
    relocate_bsp_stack(db)
}

/// Continuation that runs entirely on the BSP's dedicated low kernel stack.
/// `passed` is `*const c_void` so `MemoryDb` stays out of this `extern "C"` type.
extern "C" fn boot_tail(passed: *const core::ffi::c_void) -> Status {
    // Address compare only. The shell borrows the installed static, whose
    // storage is not the firmware stack this trampoline just left.
    let db = memory::installed();
    assert!(
        core::ptr::eq(
            passed.cast::<memory::MemoryDb>(),
            db as *const memory::MemoryDb,
        ),
        "boot_tail argument is not the installed MemoryDb"
    );
    crate::kprintln!("[BOOTPHASE] kernel_init_start tsc={}", crate::arch::x86_64::apic::rdtsc());
    // Initialize ACPI parsing and APIC (needs paging active for MMIO).
    acpi::report();

    match iommu::init() {
        Ok(()) => iommu::report(),
        Err(e) => crate::kprintln!("VT-d: unavailable: {e}"),
    }

    // Initialize IPC subsystem + capability handle tables.
    ipc::init();

    // Configure BSP FPU/SSE/XSAVE policy before publishing control bits to APs.
    arch::x86_64::fpu::init_bsp();

    crate::kprintln!("[BOOTPHASE] smp_start tsc={}", crate::arch::x86_64::apic::rdtsc());
    // SMP + APIC bring-up: enable the local APIC, start the LAPIC timer,
    // configure the I/O APIC, and launch each application processor through
    // the low-memory trampoline so all logical CPUs come online.
    arch::x86_64::smp::init(db);
    crate::kprintln!("[BOOTPHASE] smp_done tsc={}", crate::arch::x86_64::apic::rdtsc());

    // Clear the panel to black on the relocated stack. The write is a volatile
    // MMIO transfer through the identity mapping, so it still verifies that
    // mapping exactly as the diagnostic pattern did; if the framebuffer extent
    // were unmapped here the boot would fault at the same instruction. The
    // SMPTE pattern and the terminal demo are opt-in shell commands now
    // (`diag`, `demo`), so the production console's margins stay black and the
    // display qualification script can require zero pattern pixels off-band.
    graphics::clear_screen(graphics::Color::BLACK);

    // Block storage bring-up. Diagnostics only: the block probe prints
    // `[BLK]` lines and the filesystem gate prints `[FS]` lines, and neither
    // emits the [TEST:*] markers the runner tallies, so a machine without a
    // virtio-blk device is still a clean run.
    let fixture_devices = storage::probe::run();
    storage::fsprobe::run(fixture_devices);

    // Keyboard source. Failure leaves COM1 as the only console input.
    // Markers are emitted before the suite so a probe fault is not buried
    // under a later timeout. The shell still runs either way.
    input::init();

    // Which boot the machine asked for (DESKTOP-boot). `xtask` puts
    // `-fw_cfg name=opt/aios.boot,string=desktop` on the command line of a
    // profile whose `boot` is `desktop` and nothing on every other profile, so
    // a machine that was not asked runs the battery exactly as it did before.
    let boot_mode = bootcfg::boot_mode();
    crate::kprintln!("[BOOTMODE] {}", boot_mode.name());

    if boot_mode.runs_the_battery() {
        input::guest_checks();

        crate::kprintln!("[BOOTPHASE] first_test tsc={}", crate::arch::x86_64::apic::rdtsc());
        // The battery first, then the console below it: `selftest` returns at its
        // own `[TEST:SUITE_COMPLETE]` line, which is where the runner reaps QEMU.
        shell::selftest();
    } else {
        // The keyboard is already up (`input::init` above); the guest checks
        // are the battery's, so a desktop boot does not open their windows.
        crate::kprintln!("[BOOTMODE] desktop boot: the self-test battery is skipped");
    }

    // The desktop session (DESKTOP-3): a framebuffer brings up the window
    // manager, the top bar, the terminal window that hosts this shell and the
    // system-info window, and prints `[DESKTOP:READY]` once the first frame
    // is on screen. A headless boot, an unsupported format or a screen too
    // small for the layout leaves the serial console exactly as it was; only
    // the last two say so, because a machine with no framebuffer is normal.
    if !desktop::session::boot() && graphics::descriptor().is_some() {
        // Every refusal path above logs its own cause — the compositor's, the
        // layout's, the heap's, the screen query's, a refused window's, a
        // first frame that never presented; only a machine with no framebuffer
        // is silent by design. This line is the summary, so it names no cause
        // it does not know.
        crate::kprintln!("[DESKTOP] no desktop session this boot; serial console only");
    }

    shell::run(db)
}
