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
mod boot_refusal;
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
mod panic_line;
mod percpu;
mod proc;
mod ring3_test;
// Stage E6b guest battery: sibling threads of a real user process.
mod thread_guest_test;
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
#[allow(dead_code)]
mod thread_model;
#[allow(dead_code)]
mod thread_group;
// `thread_model` mirrors four kernel constants so it can compile on the host
// without `crate::` paths. The build fails here if any copy drifts.
const _: () = assert!(
    thread_model::PAGE_SIZE == mm::PAGE_SIZE
        && thread_model::USER_STACK_VA_TOP == mm::stack::USER_STACK_VA_TOP
        && thread_model::USER_MIN == mm::audit::USER_MIN
        && thread_model::USER_TOP == mm::audit::USER_TOP
);
// Pure adapter from the scheduler's current thread to its `thread_group`
// member. The file gates itself on the cfg of the group's syscall entry, so
// this build leaves it out until a build script sets that cfg.
#[allow(dead_code)]
mod thread_adapter;
// Kernel glue for syscalls 43-46 over `proc` and `mm`. Gated like the adapter;
// `kernel/build.rs` sets the cfg. Nothing calls it: dispatch is unchanged.
#[allow(dead_code)]
mod thread_kernel;
// Pure per-process thread rules (Stage E2: the group CPU policy). Host
// suites compile the same file; `proc` gathers its inputs under the guard.
#[allow(dead_code)]
mod thread_proc;
// Lock diagnostics (Gate 5C). No `crate::` dependencies and no allocator, so
// `xtask/src/sync_diag_tests.rs` compiles the same file on the host and tests
// the diagnostics the kernel will run. The kernel `LockSource` lives in
// `lock_src`; first production consumer is `syscall::AUDIT` (`audit.ring`).
mod entry_stack;
mod lock_src;
mod sync_diag;
#[cfg(feature = "unified-desktop")]
mod project_boot;
#[cfg(feature = "unified-desktop")]
mod unified_desktop;

use log::info;
use uefi::boot::MemoryType;
use uefi::Status;

/// Kernel version string (crate version from Cargo.toml).
pub const fn kernel_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Leave the reserved image stack for a permanently guarded, registered BSP stack.
#[inline(never)]
fn relocate_bsp_stack(db: &memory::MemoryDb) -> ! {
    let stack = match mm::stack::KernelStack::with_size(entry_stack::ENTRY_STACK_PAGES as u64) {
        Ok(stack) => stack,
        Err(_) => halt_post_exit(b"Boot: ERROR permanent BSP stack allocation failed; halting\n"),
    };
    let layout = entry_stack::Layout::new(stack.base()).expect("guarded stack extent");
    if entry_stack::verify_tables(mm::kernel_pml4(), layout).is_err() {
        halt_post_exit(b"Boot: ERROR permanent BSP stack verification failed; halting\n");
    }
    let top = stack.top();
    core::mem::forget(stack);
    // SAFETY: a guarded, NX, identity-mapped stack. The continuation is
    // divergent and borrows only the installed static, not this abandoned frame.
    unsafe {
        tail_jump_to_stack(
            top,
            boot_tail as extern "C" fn(*const core::ffi::c_void) -> !,
            (db as *const memory::MemoryDb).cast(),
        )
    }
}

// Microsoft x64 EFI ABI: RCX/RDX survive untouched until the Rust entry body.
// Only volatile R10 is used before the stack switch; no firmware-stack
// data is read. The post-EBS path never reads the saved RSP and never returns.
core::arch::global_asm!(
    ".text",
    ".p2align 4",
    ".global efi_main",
    ".global aios_entry",
    "efi_main:",
    "aios_entry:",
    "mov qword ptr [rip + {region} + {saved}], rsp",
    "mov r10, {canary}",
    "mov qword ptr [rip + {region}], r10",
    "mov qword ptr [rip + {region} + {middle}], r10",
    "mov qword ptr [rip + {region} + {last}], r10",
    "lea rsp, [rip + {region} + {call_rsp}]",
    "call {rust_entry}",
    "cmp byte ptr [rip + {phase}], 0",
    "jne 2f",
    "mov rsp, qword ptr [rip + {region} + {saved}]",
    "ret",
    "2:",
    "cli",
    "3:",
    "hlt",
    "jmp 3b",
    rust_entry = sym aios_rust_entry,
    region = sym entry_stack::AIOS_ENTRY_STACK_REGION,
    phase = sym entry_stack::AIOS_EBS_COMMITTED,
    saved = const entry_stack::SAVED_RSP_OFFSET,
    call_rsp = const entry_stack::CALL_OFFSET,
    canary = const entry_stack::CANARY,
    middle = const entry_stack::CANARY_OFFSETS[1],
    last = const entry_stack::CANARY_OFFSETS[2],
);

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
    fn tail_jump_to_stack(
        top: u64,
        cont: extern "C" fn(*const core::ffi::c_void) -> !,
        arg0: *const core::ffi::c_void,
    ) -> !;
}

// The target's normal efi_main symbol is the assembly entry above. Perform
// the same state setup as uefi::entry only after switching to the image stack.
// SAFETY: the EFI loader supplies the live image handle and system table;
// the assembly preserves both arguments unchanged until this sole call.
#[no_mangle]
extern "efiapi" fn aios_rust_entry(
    image_handle: uefi::Handle,
    system_table: *const core::ffi::c_void,
) -> Status {
    unsafe {
        uefi::boot::set_image_handle(image_handle);
        uefi::table::set_system_table(system_table.cast());
    }
    boot_main()
}

// Keep the entry body's ABI, argument types and status return checked even
// though its only caller is assembly, which cannot enforce Rust signatures.
const _: extern "efiapi" fn(uefi::Handle, *const core::ffi::c_void) -> Status = aios_rust_entry;

fn check_entry_canary() {
    if !entry_stack::canary_ok() {
        halt_post_exit(b"Boot: ERROR entry stack canary damaged; halting\n");
    }
}

// ExitBootServices can dismantle ConOut before returning or retrying. This
// latch closes firmware output before entering that transaction, permanently.
static CONOUT_CLOSED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static CONOUT_PANIC_SEEN: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

fn console_services_live() -> bool {
    !CONOUT_CLOSED.load(core::sync::atomic::Ordering::Acquire)
        && !entry_stack::AIOS_EBS_COMMITTED.load(core::sync::atomic::Ordering::Acquire)
}

/// Preserve UART bytes; mirror to firmware text only before the exit begins.
#[inline(never)]
fn raw_boot_message(msg: &[u8]) {
    boot_refusal::message(
        msg,
        console_services_live(),
        arch::x86_64::serial::write_byte,
        firmware_console_chunk,
    );
    graphics::stage_fatal_refusal_bytes(msg);
}

/// Best-effort firmware text. Never dereference the system table after exit.
/// Called only on the BSP before AP startup; no protocol handle is retained.
/// Kept out of line so the panic-stack measurement finds the one firmware
/// call (ConOut OutputString, unreachable once the exit latch is set) in this
/// symbol and nowhere else.
#[inline(never)]
fn firmware_console_chunk(text: &[u16]) -> bool {
    if !console_services_live() { return false; }
    let Some(table) = uefi::table::system_table_raw() else { return false; };
    // SAFETY: the entry installed this firmware table, and boot services have
    // not begun exiting. Check optional pointers before using ConOut directly;
    // with_stdout would panic if firmware supplied no text console.
    unsafe {
        let table = table.as_ref();
        if table.boot_services.is_null() || table.stdout.is_null() { return false; }
        let output = table.stdout;
        !((*output).output_string)(output, text.as_ptr()).is_error()
    }
}

/// The panic line, already on the UART, also goes to ConOut (no formatting).
/// All post-exit calls return before any firmware-table access.
pub(crate) fn pre_exit_panic(line: &[u8]) {
    if CONOUT_PANIC_SEEN.swap(true, core::sync::atomic::Ordering::AcqRel) { return; }
    if console_services_live() {
        let _ = boot_refusal::console_bytes(line, firmware_console_chunk)
            && boot_refusal::console_bytes(b"\n", firmware_console_chunk);
    }
}

#[inline(never)]
/// Halt after the original UART diagnostic and any admitted phase-specific screen mirror.
/// Firmware ConOut closes before exit begins; direct framebuffer painting runs
/// only in post-CR3 `K` phase before battery, compositor, or fallback ownership.
fn halt_post_exit(msg: &[u8]) -> ! {
    raw_boot_message(msg);
    graphics::paint_staged_fatal_refusal(msg);
    loop {}
}

fn boot_main() -> Status {
    // Order matters: the serial console must be live before any logging starts.
    arch::initialize();
    logger::init();
    check_entry_canary();

    // Initialize the kernel heap before any alloc usage: `mm::init`'s region
    // building takes a `Vec`, and so does the pool's bitmap split. `HEAP_MEM`
    // is image memory, so this uses no boot service.
    mm::heap::init();

    // LoadedImage extent before the pool records it. The handle drops inside
    // the capture. HEAP_MEM and MEMORY_DB are statics inside that extent.
    // The GetMemoryMap scratch buffer is freed when `capture` returns; its
    // type is loader data, which the pool filter does not admit.
    if !mm::vmm::capture_kernel_image() {
        // Keep boot refusal output independent of formatting and allocation.
        halt_post_exit(b"Memory: ERROR LoadedImage extent unavailable; halting\n");
    }

    check_entry_canary();
    let image = mm::vmm::kernel_image().expect("image captured above");
    if !entry_stack::layout().is_some_and(|s| s.inside_image(image.0, image.1)) {
        halt_post_exit(b"Boot: ERROR entry stack outside LoadedImage; halting\n");
    }

    // GOP, one shot: select, SetMode only when the current mode is unacceptable,
    // read the mode and the framebuffer again, store that descriptor. Headless
    // is a successful result. The exclusive handle drops inside the acquire.
    graphics::init_boot_graphics();
    if graphics::descriptor().is_none() {
        let reason = graphics::fallback_reason().unwrap_or("GOP unavailable; continuing headless");
        boot_refusal::console_bytes(b"[GRAPHICS] ", firmware_console_chunk);
        boot_refusal::console_bytes(reason.as_bytes(), firmware_console_chunk);
        boot_refusal::console_bytes(b"\n", firmware_console_chunk);
    }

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
            let hex = {
                // BEGIN PRE_EXIT_STATUS_HEX
                let mut hex = [b'0'; 16];
                for (index, digit) in hex.iter_mut().enumerate() {
                    let nibble = ((status.0 >> ((15 - index) * 4)) & 0xf) as u8;
                    *digit = if nibble < 10 { b'0' + nibble } else { b'a' + nibble - 10 };
                }
                hex
                // END PRE_EXIT_STATUS_HEX
            };
            raw_boot_message(&hex);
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
    check_entry_canary();
    CONOUT_CLOSED.store(true, core::sync::atomic::Ordering::SeqCst);
    let final_map = unsafe { uefi::boot::exit_boot_services(MemoryType::LOADER_DATA) };
    entry_stack::AIOS_EBS_COMMITTED.store(true, core::sync::atomic::Ordering::SeqCst);

    // Copy the final map into the kernel's buffer and publish it once. A map
    // longer than the buffer is a halt, never a prefix — and this halt is
    // post-exit, so it is the raw-serial `halt_post_exit`, not the formatted
    // logger.
    let Some(final_db) = memory::MemoryDb::from_final_map(&final_map) else {
        halt_post_exit(b"Memory: ERROR final map exceeds the kernel buffer; halting\n");
    };
    memory::install(final_db);
    check_entry_canary();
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
    check_entry_canary();
    let ksp = match mm::vmm::init(top) {
        Ok(ksp) => ksp,
        Err(reason) => {
            raw_boot_message(b"Boot: ERROR paging/entry-stack protection: ");
            raw_boot_message(reason.as_bytes());
            halt_post_exit(b"; halting\n");
        }
    };
    let Some(stack_base) = crate::mm::with(|fa| fa.alloc(16)) else {
        halt_post_exit(
            b"Boot: ERROR interrupt stack allocation failed (16 contiguous pages required); halting\n",
        );
    };
    let stack_top = stack_base + 16 * mm::vmm::PAGE_SIZE;
    arch::init_gdt(stack_top);
    arch::init_idt();
    arch::init_syscall(syscall::syscall_address());
    unsafe { mm::vmm::load_cr3(ksp) };
    graphics::arm_fatal_refusal_display(ksp);

    // Everything from here on runs on the BSP's dedicated image-free kernel
    // stack (relocated in-place, never returning to the entry stack).
    relocate_bsp_stack(db)
}

/// Continuation that runs entirely on the BSP's dedicated low kernel stack.
/// `passed` is `*const c_void` so `MemoryDb` stays out of this `extern "C"` type.
extern "C" fn boot_tail(passed: *const core::ffi::c_void) -> ! {
    // Address compare only. The shell borrows the installed static, whose
    // storage is not the entry stack this trampoline just left.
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

    // Under `unified-desktop`, perform two-pass firmware service admission
    // before any generic block or filesystem probe can touch storage. Normal
    // unified desktop boots (memory, project, and/or assistant) skip generic
    // probes; only selftest boots with no new services keep them. Refusals log
    // `[MEOW] SERVICES REFUSED` and park permanently with no storage fallback.
    #[cfg(feature = "unified-desktop")]
    let (boot_selection, boot_mode, project_ticket) = {
        let pending = project_boot::inspect();
        let selection = bootcfg::boot_selector();
        let mode = selection.resolve(bootcfg::BootMode::Desktop);
        let ticket = project_boot::confirm(pending, mode);
        (selection, mode, ticket)
    };

    // Block storage bring-up. Diagnostics only: the block probe prints
    // `[BLK]` lines and the filesystem gate prints `[FS]` lines, and neither
    // emits the [TEST:*] markers the runner tallies, so a machine without a
    // virtio-blk device is still a clean run. Under `unified-desktop`, skip
    // generic probes on unified desktop boots so they never touch user media.
    #[cfg(feature = "unified-desktop")]
    if project_ticket.is_none() && boot_mode.runs_the_battery() {
        let fixture_devices = storage::probe::run();
        storage::fsprobe::run(fixture_devices);
    }
    #[cfg(not(feature = "unified-desktop"))]
    {
        let fixture_devices = storage::probe::run();
        storage::fsprobe::run(fixture_devices);
    }

    // Keyboard source. Failure leaves COM1 as the only console input.
    // Markers are emitted before the suite so a probe fault is not buried
    // under a later timeout. The shell still runs either way.
    input::init();

    // Which boot the machine asked for (DESKTOP-boot). Under `unified-desktop`
    // normal QEMU boots (no `opt/aios.boot` selector) and explicit `desktop`
    // enter the unified native workspace directly, while explicit `selftest`
    // or any unknown/invalid explicit selector preserves the legacy self-test
    // battery and original session. Without `unified-desktop`, `bootcfg::boot_mode`
    // keeps the diagnostic battery-first default.
    #[cfg(feature = "unified-desktop")]
    if boot_selection == bootcfg::BootSelector::Invalid {
        crate::kprintln!("[BOOTMODE] invalid opt/aios.boot selector; running selftest");
    }
    #[cfg(not(feature = "unified-desktop"))]
    let boot_mode = bootcfg::boot_mode();
    crate::kprintln!("[BOOTMODE] {}", boot_mode.name());

    graphics::revoke_fatal_refusal_display();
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

    // Drain any AP halt reasons latched after the SMP summary before presenting
    // the first desktop frame.
    arch::x86_64::smp::report_latched_ap_halts();

    // Unified MEOW native workspace (under `unified-desktop`): runs only on
    // desktop boots (never on explicit/fallback selftest). Returns only on
    // safe preflight fallback (before touching input) or after verified clean
    // Ctrl+Q -> confirm exit with clear and exclusive input reset; any
    // post-acquisition fault or partial transfer parks inside `run`.
    #[cfg(feature = "unified-desktop")]
    if !boot_mode.runs_the_battery() {
        if let Some(ticket) = project_ticket {
            let mounted = ticket.mounted();
            unified_desktop::run(ticket);
            if mounted {
                crate::arch::disable_interrupts();
                loop {
                    crate::arch::halt();
                }
            }
            arch::x86_64::smp::report_latched_ap_halts();
        }
    }

    // The desktop session (DESKTOP-3): a framebuffer brings up the window
    // manager, the top bar, the terminal window that hosts this shell and the
    // system-info window, and prints `[DESKTOP:READY]` once the first frame
    // is on screen. A headless boot leaves the serial console exactly as it
    // was. A mode the desktop cannot use, or a framebuffer the kernel could
    // not map, names that cause. A machine with no framebuffer stays quiet.
    if !desktop::session::boot() {
        if let Some(reason) = graphics::fallback_reason() {
            crate::kprintln!("[DESKTOP] {}; serial console only", reason);
        } else if graphics::descriptor().is_some() {
            // Every refusal path above logs its own cause — the compositor's, the
            // layout's, the heap's, the screen query's, a refused window's, a
            // first frame that never presented; only a machine with no framebuffer
            // is silent by design. This line is the summary, so it names no cause
            // it does not know.
            crate::kprintln!("[DESKTOP] no desktop session this boot; serial console only");
        }
    }

    shell::run(db)
}
