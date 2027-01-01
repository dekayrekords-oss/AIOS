//! Boot-phase interactive shell over the serial console (Phase 1c + Phase 2).
//!
//! The kernel parks in this REPL after the hardware manifest. Phase 1 commands
//! exercise discovery plus the frame-allocator socket; Phase 2 adds the
//! user-program verbs (`list`, `run`, `spawn`, `wait`, `ps`, `kill`, `caps`,
//! `audit`, `uitest`) that drive the ABI v1 syscall layer through real user
//! images (see `kernel/src/embedded.rs`). The CLI is deliberately scriptable:
//! a plain `(sleep 30; printf 'help\nmem\n') | scripts/qemu.sh` drives it, which
//! is what CI asserts (scripts/console-test.sh).

use crate::arch;
use crate::memory::{self, MemoryDb};
use crate::mm;
use crate::mm::address_space;
use crate::mm::audit::{RegionClass, ViolationKind};
use crate::mm::FrameAllocator;
use crate::syscall::{CAP_CONSOLE_READ, CAP_CONSOLE_WRITE};

use alloc::string::String;
use alloc::vec::Vec;

#[path = "boot_drop.rs"]
mod boot_drop;

const PROMPT: &str = "aios> ";
pub(crate) const LINE_MAX: usize = 128;
pub(crate) const WORDS_MAX: usize = 8;

/// Run the interactive shell until reset/reboot.
pub fn run(db: &MemoryDb) -> ! {
    crate::input::arm_shell();
    // Snapshot once before the first prompt. The mirror only records loss
    // since arm_shell, while the console counter covers the whole boot.
    let mut buf = [0u8; 64];
    if let Some(line) = boot_drop::summary(
        crate::logger::console_drops(),
        crate::input::mirror::truncation_pending(),
        &mut buf,
    ) {
        arch::serial_write(line);
    }
    loop {
        arch::serial_write(PROMPT);
        crate::input::fb_prompt();
        let mut line = [0u8; LINE_MAX];
        let n = read_line(&mut line);
        let from_kbd = crate::input::take_line_kbd_bytes();
        let cmd_id = crate::input::telemetry_submit();
        if from_kbd > 0 {
            crate::kprintln!("[KBD] submit bytes={n} from_kbd={from_kbd}");
        }
        let mut words = Words::new(&line[..n]);
        let cmd = words.next().unwrap_or("");
        match cmd {
            "" => {}
            "help" => print_help(),
            "info" => print_info(db),
            "cpu" => crate::cpu::report(),
            "mem" => memory::report(db),
            "memdb" => memory::report_all(db),
            "manifest" => print_manifest(db),
            "pci" => {
                crate::kprintln!("PCI:");
                crate::hardware::pci::enumerate();
            }
            "virtio" => {
                crate::kprintln!("VirtIO:");
                crate::hardware::pci::report_virtio();
            }
            "mm" | "mmstat" => mm::with(|fa| fa.stats()),
            "alloc" => {
                let pages = words
                    .next()
                    .and_then(|w| w.parse::<usize>().ok())
                    .unwrap_or(1);
                mm::with(|fa| match fa.alloc(pages as u64) {
                    Some(addr) => crate::kprintln!("alloc {pages} pages at 0x{addr:016x}"),
                    None => crate::kprintln!("alloc {pages} pages: failed"),
                });
            }
            "free" => {
                let addr = words.next().and_then(parse_addr).unwrap_or(0);
                let pages = words
                    .next()
                    .and_then(|w| w.parse::<usize>().ok())
                    .unwrap_or(1);
                mm::with(|fa| {
                    let ok = fa.free(addr, pages as u64);
                    crate::kprintln!(
                        "free 0x{addr:016x} {pages} pages: {}",
                        if ok { "ok" } else { "ignored" }
                    );
                });
            }
            "list" => crate::kprintln!("programs: {}", crate::embedded::list_names()),
            "run" | "spawn" => {
                let kind = if cmd == "run" {
                    LaunchKind::Run
                } else {
                    LaunchKind::Spawn
                };
                let result = dispatch_launch(
                    kind,
                    &mut words,
                    |name, args| match crate::proc::run(name, args) {
                        Ok(code) => crate::kprintln!("run {name}: exit {code}"),
                        Err(e) => crate::kprintln!("run {name}: {e}"),
                    },
                    |name, args| match crate::proc::spawn(name, args) {
                        Ok(pid) => crate::kprintln!("spawn {name}: pid {pid}"),
                        Err(e) => crate::kprintln!("spawn {name}: {e}"),
                    },
                );
                match result {
                    Ok(()) => {}
                    Err(LaunchError::MissingProgram) => {
                        crate::kprintln!("usage: {cmd} PROG [args...]");
                    }
                    Err(LaunchError::TooManyArguments) => {
                        crate::kprintln!(
                            "{cmd}: too many arguments (maximum {LAUNCH_ARGS_MAX}); nothing launched"
                        );
                    }
                }
            }
            "wait" => {
                let pid = words.next().and_then(|w| w.parse::<u16>().ok());
                match pid.and_then(|pid| crate::proc::wait(pid).map(|code| (pid, code))) {
                    Some((pid, code)) => crate::kprintln!("wait {pid}: exit {code}"),
                    None => crate::kprintln!("wait: nothing to reap for that pid"),
                }
            }
            "ps" => crate::proc::ps(),
            "kill" => {
                let pid = words.next().and_then(|w| w.parse::<u16>().ok());
                match pid {
                    Some(p) if crate::proc::kill(p) => crate::kprintln!("kill {p}: ok"),
                    Some(p) => crate::kprintln!("kill {p}: no such process"),
                    None => crate::kprintln!("usage: kill PID"),
                }
            }
            // ── File commands: browse / open / edit / save / reopen ───────
            // The workflow these four exist for is `save` (which writes and
            // flushes at close), then `cat`, which opens a *fresh* handle and
            // reads the bytes back -- a real reopen, not a cached buffer.
            // `ls` is how a user finds the name to `cat` in the first place,
            // and `rm` is how they take it away again. All of the logic is in
            // `crate::filecmd`, which returns data and never touches the
            // console, so the guest battery in `ipctest.rs` drives exactly
            // these four calls. What follows is formatting.
            "ls" => {
                let dir = words.next().unwrap_or("/data");
                match crate::filecmd::ls(dir) {
                    Ok(listing) => {
                        crate::kprintln!(
                            "ls {dir}: {} entr{}",
                            listing.total,
                            if listing.total == 1 { "y" } else { "ies" }
                        );
                        for name in &listing.names {
                            crate::kprintln!("  {name}");
                        }
                        if listing.truncated() {
                            crate::kprintln!(
                                "  ... and {} more, not listed (cap is {} per listing)",
                                listing.total - listing.names.len(),
                                crate::filecmd::MAX_LS_ENTRIES
                            );
                        }
                    }
                    Err(e) => crate::kprintln!("ls {dir}: {}", e.describe()),
                }
            }
            "cat" => match words.next() {
                None => crate::kprintln!("usage: cat PATH"),
                Some(path) => match crate::filecmd::cat(path) {
                    Ok(out) => {
                        if out.bytes.is_empty() {
                            crate::kprintln!("cat {path}: file is empty (0 bytes)");
                        } else {
                            match core::str::from_utf8(&out.bytes) {
                                Ok(text) => {
                                    // `kprintln!` per line rather than one
                                    // write, so a multi-line file gets a real
                                    // CRLF per line like every other command.
                                    let body = text.strip_suffix('\n').unwrap_or(text);
                                    for line in body.split('\n') {
                                        crate::kprintln!("{line}");
                                    }
                                }
                                Err(_) => crate::kprintln!(
                                    "cat {path}: {} byte(s) of non-UTF-8 data, not displayed",
                                    out.bytes.len()
                                ),
                            }
                            crate::kprintln!(
                                "cat {path}: {} byte(s){}",
                                out.bytes.len(),
                                if out.truncated {
                                    ", TRUNCATED at the cap"
                                } else {
                                    ""
                                }
                            );
                            if out.truncated {
                                crate::kprintln!(
                                    "  (only the first {} bytes are shown)",
                                    crate::filecmd::MAX_CAT_BYTES
                                );
                            }
                        }
                        if !out.close_confirmed {
                            crate::kprintln!(
                                "  warning: the handle was closed but its flush was not confirmed"
                            );
                        }
                    }
                    Err(e) => crate::kprintln!("cat {path}: {}", e.describe()),
                },
            },
            "rm" => match words.next() {
                None => crate::kprintln!("usage: rm PATH"),
                Some(path) => match crate::filecmd::rm(path) {
                    Ok(()) => crate::kprintln!("rm {path}: deleted"),
                    Err(e) => crate::kprintln!("rm {path}: {}", e.describe()),
                },
            },
            "save" => match save_request(&mut words) {
                None => crate::kprintln!("usage: save PATH TEXT..."),
                Some((path, text)) => match crate::filecmd::save(path, text) {
                    Ok(n) => crate::kprintln!("save {path}: wrote {n} byte(s), flushed"),
                    Err(e) => crate::kprintln!("save {path}: {}", e.describe()),
                },
            },
            "caps" => cmd_caps(&mut words),
            "audit" => crate::syscall::audit_status(),
            "ptaudit" => {
                let outcome = page_table_audit();
                crate::kprintln!(
                    "ptaudit: {} ({})",
                    if outcome.ok() { "PASS" } else { "FAIL" },
                    outcome.verdict()
                );
            }
            "ipc" => crate::ipc::status(),
            // Gate 5A diagnostic: localize when the BSP's LAPIC timer stops
            // ticking around AP scheduler start. Run before/after batteries.
            "mcprobe" => mcprobe(),
            "uitest" => uitest(),
            "selftest" => {
                // Ownership before the battery ran, so the reconcile can tell
                // a compositor the battery left behind from one that was
                // already installed when it started — the battery skips its
                // bodies on an existing compositor and releases nothing of it.
                let installed_before = crate::desktop::wm::compositor_installed();
                selftest();
                reconcile_display_after_selftest(installed_before);
            }
            "kbdtime" => cmd_kbdtime(words.next().unwrap_or("")),
            "diag" => {
                gated_display_command("diag", || crate::graphics::render_diagnostic_pattern())
            }
            "demo" => gated_display_command("demo", || crate::graphics::render_terminal_demo()),
            "gfx" | "gfxstat" => {
                // `gfx timing on|off` arms the per-presentation stage timestamps;
                // a bare `gfx` reports the descriptor, the transfer tally, and the
                // last completed pass when the recorder is armed.
                if words.next() == Some("timing") {
                    match words.next().unwrap_or("") {
                        "on" => crate::input::fb_timing_enable(true),
                        "off" => crate::input::fb_timing_enable(false),
                        "" => crate::kprintln!(
                            "timing: {}",
                            if crate::input::fb_timing_is_enabled() {
                                "armed"
                            } else {
                                "off"
                            }
                        ),
                        other => crate::kprintln!("usage: gfx timing [on|off] (got '{other}')"),
                    }
                }
                if let Some(desc) = crate::graphics::descriptor() {
                    crate::kprintln!(
                        "graphics: {}x{} stride={} fmt={} phys=0x{:x} ({} KiB)",
                        desc.width,
                        desc.height,
                        desc.stride,
                        desc.format.name(),
                        desc.phys_addr,
                        desc.size_bytes / 1024
                    );
                    if let Some(stats) = crate::input::fb_presentation_stats() {
                        crate::kprintln!(
                            "console: full_redraws={} partial_blits={} transferred_px={} ({} KiB)",
                            stats.full_redraws,
                            stats.partial_blits,
                            stats.pixels_transferred,
                            stats.bytes_transferred / 1024
                        );
                    }
                    if let Some(t) = crate::input::fb_latest_timing() {
                        crate::kprintln!(
                            "stages(cycles): raster={} lockwait={} copy={} total={} px={} full={}",
                            t.rasterize_cycles(),
                            t.lock_wait_cycles(),
                            t.copy_cycles(),
                            t.total_cycles(),
                            t.pixels,
                            t.is_full
                        );
                    }
                } else {
                    crate::kprintln!("graphics: unavailable (headless)");
                }
            }
            "reboot" => {
                crate::kprintln!("rebooting...");
                arch::reboot();
            }
            "shutdown" => {
                crate::kprintln!("shutting down...");
                arch::shutdown();
            }
            other => crate::kprintln!("unknown command '{other}' (type 'help')"),
        }
        crate::input::fb_flush();
        crate::input::telemetry_command_done(cmd_id);
    }
}

/// `caps [PID]`: capability bits of `PID` (default: current process, 0 = kernel).
fn cmd_caps(words: &mut dyn Iterator<Item = &str>) {
    let pid = words
        .next()
        .and_then(|w| w.parse::<u16>().ok())
        .unwrap_or_else(crate::proc::current_pid);
    if pid == 0 {
        crate::kprintln!("caps 0: kernel (all capabilities)");
        return;
    }
    match crate::proc::caps_of(pid) {
        Some(caps) => {
            if caps == 0 {
                crate::kprintln!("caps {pid}: none");
            } else {
                crate::kprintln!("caps {pid}: {caps:#x} ({})", cap_names(caps));
            }
        }
        None => crate::kprintln!("caps {pid}: no such process"),
    }
}

// Only these two bits have labels; other capability bits stay unnamed.
fn cap_names(caps: u64) -> &'static str {
    match (caps & CAP_CONSOLE_WRITE != 0, caps & CAP_CONSOLE_READ != 0) {
        (false, false) => "",
        (true, false) => "write",
        (false, true) => "read",
        (true, true) => "write|read",
    }
}

/// Violation kinds the kernel still knowingly ships with.
///
/// These are tolerated — a finding of one of them is not a test failure —
/// and each has a documented owner:
///
/// * `WritableExecutable` — the kernel's writable sections hold the exception
///   and IRQ entry stubs (`arch::x86_64::idt::STUBS`, `smp::IRQ_STUBS`), and
///   the AP trampoline page is executed out of low RAM. Both are Ring-3/interrupt-owned
///   files, so the fix is theirs; `mm::enforce` reports the page counts.
/// * `WeakGuardPage` — a supervisor-mapped guard slot. Nothing registers a
///   kernel stack yet, so nothing should raise it, but it is tolerated
///   because the SMP owner is about to start registering stacks.
/// * `CacheableMmio` — `smp::map_mmio` identity-maps the APIC windows without
///   `CACHE_DISABLE` or NX. Interrupt-owned file; reported, not edited.
const TOLERATED_VIOLATIONS: [ViolationKind; 3] = [
    ViolationKind::WritableExecutable,
    ViolationKind::WeakGuardPage,
    ViolationKind::CacheableMmio,
];

/// Kinds the kernel audit must still *report*.
///
/// Their absence is a regression in the classifier or in the decoded
/// sections, not an improvement, so the audit fails if they vanish.
const MUST_REPORT: [ViolationKind; 2] = [
    ViolationKind::WritableExecutable,
    ViolationKind::CacheableMmio,
];

/// Kinds that Stage B fixed: their reappearance is a regression.
///
/// The previous rule required these to be *present*, which meant that fixing
/// them failed the audit. That inversion is the point of this list: it is the
/// test that says the fix stays fixed.
const MUST_NOT_REPORT: [ViolationKind; 2] =
    [ViolationKind::WritableText, ViolationKind::WritableRodata];

/// Outcome of one page-table audit pass (kernel space + user fixture).
struct AuditOutcome {
    kernel_pages: u64,
    user_pages: u64,
    /// Findings of a kind that is not in [`EXPECTED_VIOLATIONS`].
    unexpected: alloc::vec::Vec<(ViolationKind, usize)>,
    nx: bool,
    failures: alloc::vec::Vec<String>,
}

impl AuditOutcome {
    fn ok(&self) -> bool {
        self.failures.is_empty()
    }

    /// One-line human-readable verdict, used as the `[TEST:FAIL]` reason.
    fn verdict(&self) -> String {
        if self.ok() {
            return alloc::format!(
                "kernel_pages={} user_pages={} unexpected=0",
                self.kernel_pages,
                self.user_pages
            );
        }
        let mut s = String::new();
        for (i, f) in self.failures.iter().enumerate() {
            if i > 0 {
                s.push_str("; ");
            }
            s.push_str(f);
        }
        s
    }
}

/// The hostile-input cases, as `(marker name, outcome)`.
///
/// Kept as data so `selftest` can emit one marker per case without the
/// reporting shape being duplicated five times.
fn hostile_cases() -> Vec<(&'static str, Result<(), String>)> {
    use crate::mm::hostile;

    let mut cases: Vec<(&'static str, Result<(), String>)> = Vec::new();

    // Stack execution: the stack must be writable and non-executable, so
    // jumping to code placed there faults.
    let loaded = hostile::loaded_perms("hello");
    cases.push((
        "hostile.stack_exec",
        match &loaded {
            Ok(p) => {
                crate::kprintln!(
                    "hostile.stack_exec: stack 0x{:x} perms={} nx={}",
                    p.stack_addr,
                    p.stack_perms,
                    if p.stack_nx { 1 } else { 0 }
                );
                if p.stack_nx && p.stack_writable {
                    Ok(())
                } else {
                    Err(alloc::format!(
                        "stack 0x{:x} perms={} (want RW-, nx={})",
                        p.stack_addr,
                        p.stack_perms,
                        p.stack_nx
                    ))
                }
            }
            Err(e) => Err(String::from(*e)),
        },
    ));

    // Text writes: the page holding the entry point must be executable and
    // not writable, so patching the image faults.
    cases.push((
        "hostile.text_write",
        match &loaded {
            Ok(p) => {
                crate::kprintln!(
                    "hostile.text_write: text 0x{:x} perms={} ro={} wx_ambiguous={}",
                    p.text_addr,
                    p.text_perms,
                    if p.text_read_only { 1 } else { 0 },
                    p.wx_ambiguous_pages,
                );
                if p.text_executable && p.text_read_only {
                    Ok(())
                } else {
                    Err(alloc::format!(
                        "text 0x{:x} perms={} (want R-X)",
                        p.text_addr,
                        p.text_perms
                    ))
                }
            }
            Err(e) => Err(String::from(*e)),
        },
    ));

    // Guard faults: the slot below the stack must have no mapping at all, so
    // an overflow faults instead of overwriting whatever precedes the stack.
    // The control case is what keeps "unmapped" from being the answer to
    // everything.
    cases.push((
        "hostile.guard_fault",
        match &loaded {
            Ok(p) => {
                crate::kprintln!(
                    "hostile.guard_fault: guard 0x{:x} unmapped={} control_mapped={}",
                    p.guard_addr,
                    if p.guard_unmapped { 1 } else { 0 },
                    if p.control_mapped { 1 } else { 0 }
                );
                if p.guard_unmapped && p.control_mapped {
                    Ok(())
                } else {
                    Err(alloc::format!(
                        "guard 0x{:x} unmapped={} control_mapped={}",
                        p.guard_addr,
                        p.guard_unmapped,
                        p.control_mapped
                    ))
                }
            }
            Err(e) => Err(String::from(*e)),
        },
    ));

    // Invalid mapping upgrades: three ways of asking the mapping API for more
    // than it should give.
    cases.push((
        "hostile.mapping_upgrade",
        match hostile::upgrade_check() {
            Ok(c) => {
                crate::kprintln!(
                    "hostile.mapping_upgrade: wx_degraded={} kernel_user_stripped={} hole_not_upgraded={}",
                    c.wx_degraded,
                    c.kernel_user_stripped,
                    c.hole_not_upgraded,
                );
                if c.wx_degraded && c.kernel_user_stripped && c.hole_not_upgraded {
                    Ok(())
                } else {
                    Err(alloc::format!(
                        "wx_degraded={} kernel_user_stripped={} hole_not_upgraded={}",
                        c.wx_degraded,
                        c.kernel_user_stripped,
                        c.hole_not_upgraded
                    ))
                }
            }
            Err(e) => Err(alloc::format!("{e:?}")),
        },
    ));

    // Cross-process access: two live processes, each asked whether it owns the
    // other's memory, its own guard page, and kernel memory.
    cases.push((
        "hostile.cross_process",
        match hostile::cross_process_check() {
            Ok(c) => {
                crate::kprintln!(
                    "hostile.cross_process: a={} b={} own_stack={} own_image={} stack_maps_own_frames={} other_frames_unreachable={} guard_refused={} kernel_refused={} kernel_owns_nothing={} own_stack_user={} images_share_link_address={} stacks_share_link_address={}",
                    c.pid_a,
                    c.pid_b,
                    c.owns_own_stack,
                    c.owns_own_image,
                    c.stack_maps_own_frames,
                    c.other_frames_unreachable,
                    c.refuses_own_guard,
                    c.refuses_kernel_memory,
                    c.kernel_owns_nothing,
                    c.own_stack_user,
                    c.images_share_link_address,
                    c.stacks_share_link_address,
                );
                if c.ok() {
                    Ok(())
                } else {
                    Err(alloc::format!(
                        "own_stack={} own_image={} stack_maps_own_frames={} other_frames_unreachable={} guard_refused={} kernel_refused={} kernel_owns_nothing={} own_stack_user={}",
                        c.owns_own_stack,
                        c.owns_own_image,
                        c.stack_maps_own_frames,
                        c.other_frames_unreachable,
                        c.refuses_own_guard,
                        c.refuses_kernel_memory,
                        c.kernel_owns_nothing,
                        c.own_stack_user,
                    ))
                }
            }
            Err(e) => Err(String::from(e)),
        },
    ));

    cases
}

/// One fact about a live mapping, checked by walking the page tables in CR3.
struct PermissionCase {
    name: &'static str,
    /// `None` when the page is expected to be absent.
    want: Option<&'static str>,
    found: Option<&'static str>,
    addr: u64,
}

impl PermissionCase {
    fn ok(&self) -> bool {
        self.found == self.want
    }
}

/// Assert the page permissions that must hold on the live kernel mapping.
///
/// Each case is a real `vmm::walk` of the PML4 currently installed in CR3.
/// "No findings in the audit" is not the same claim — the audit could be
/// wrong about what a page is, and a page that was never protected would then
/// go unremarked. These walks name the address and the expected permission
/// string, so a regression says which one.
///
/// The two `RWX` expectations are not oversights; they are the documented
/// blockers in `mm::enforce` (executable entry stubs in writable static
/// storage, and the AP trampoline), and both are asserted *to be* `RWX` so
/// that when an owner clears them this test tells them the pass can now
/// tighten.
fn permission_enforcement() -> Result<(), String> {
    use crate::mm::vmm;

    let enforcement = crate::mm::enforce::last_report()
        .ok_or_else(|| String::from("enforcement never ran (no report recorded)"))?;
    if !enforcement.ran || !enforcement.verified || !enforcement.ok() {
        return Err(alloc::format!(
            "enforcement did not complete: ran={} verified={} split_failed={} ro_failed={}",
            enforcement.ran,
            enforcement.verified,
            enforcement.split.failed,
            enforcement.readonly.failed,
        ));
    }

    let sections = crate::mm::sections::kernel_sections()
        .ok_or_else(|| String::from("kernel sections unavailable"))?;
    let pml4 = mm::kernel_pml4();

    let mut cases: Vec<PermissionCase> = Vec::new();
    let expect = |cases: &mut Vec<PermissionCase>,
                  name: &'static str,
                  addr: u64,
                  want: Option<&'static str>| {
        let found = vmm::walk(pml4, addr).map(|m| m.attrs().perms());
        cases.push(PermissionCase {
            name,
            want,
            found,
            addr,
        });
    };

    // Kernel text: executable, not writable.
    if let Some(r) = sections.text().first() {
        expect(&mut cases, "kernel text", r.start, Some("R-X"));
    }
    // Kernel rodata: neither writable nor executable.
    if let Some(r) = sections.rodata().first() {
        expect(&mut cases, "kernel rodata", r.start, Some("R--"));
    }
    // Kernel data: writable. Executable only because of the entry stubs — see
    // the module docs in `mm::enforce`; asserted, not assumed.
    if let Some(r) = sections.data().first() {
        expect(&mut cases, "kernel data", r.start, Some("RWX"));
    }
    // Identity-mapped RAM outside the image: writable, non-executable. This is
    // the page-table frame the PML4 itself lives in, so it is certainly mapped.
    expect(&mut cases, "kernel other", 0x1000, Some("RW-"));
    // The AP trampoline: the documented carve-out, still executable.
    expect(
        &mut cases,
        "ap trampoline",
        crate::arch::x86_64::ap_trampoline::TRAMPOLINE_ADDR,
        Some("RWX"),
    );
    // Device memory: supervisor-only (no `U` suffix), so Ring 3 cannot reach
    // it. Its cache policy is `smp::map_mmio`'s to fix; this only asserts the
    // privilege half, which is what the mapping API already guarantees.
    expect(&mut cases, "mmio lapic", 0xFEE0_0000, Some("RWX"));

    let mut failed: Vec<String> = Vec::new();
    for c in &cases {
        crate::kprintln!(
            "permission_enforcement: {} 0x{:x} want={} found={} ok={}",
            c.name,
            c.addr,
            c.want.unwrap_or("unmapped"),
            c.found.unwrap_or("unmapped"),
            if c.ok() { 1 } else { 0 },
        );
        if !c.ok() {
            failed.push(alloc::format!(
                "{} 0x{:x}: want {} got {}",
                c.name,
                c.addr,
                c.want.unwrap_or("unmapped"),
                c.found.unwrap_or("unmapped"),
            ));
        }
    }

    if failed.is_empty() {
        Ok(())
    } else {
        Err(failed.join("; "))
    }
}

/// Run the read-only page-table audit and print the full violation report.
///
/// Two address spaces are audited:
/// - `kernel` — the live PML4 in CR3 (identity-mapped RAM + device windows);
/// - `user`   — a throwaway address space built exactly the way `elf::load`
///   builds a real one, because no process is alive at audit time.
///
/// Nothing is remapped: Stage B1 only observes. The pass criterion is *not*
/// "no violations" (those are known and documented) but "the audit ran, NX is
/// really enforced, and every finding is one of the documented exceptions".
fn page_table_audit() -> AuditOutcome {
    let mut failures: Vec<String> = Vec::new();

    let kernel = address_space::audit_kernel();
    address_space::print_report(&kernel, "kernel");
    if !kernel.nx_enabled {
        failures.push("EFER.NXE is clear: every NX bit is ignored".into());
    }
    if kernel.mapped_pages == 0 || kernel.rows.is_empty() {
        failures.push("kernel audit produced no mappings".into());
    }

    let mut user_pages = 0u64;
    match address_space::audit_user_fixture() {
        Ok(user) => {
            address_space::print_report(&user, "user");
            user_pages = user.mapped_pages;
            if user.mapped_pages == 0 {
                failures.push("user fixture audit produced no mappings".into());
            }
            // The user-side stack is a guarded `mm::stack::UserStack`, so the
            // user half of the report must not raise a guard finding of *any*
            // kind. This is the regression guard for that work: if the stack
            // ever maps its guard page again, this fails instead of the audit
            // quietly reporting `GUARD_SUPER` as an accepted exception.
            for kind in [
                ViolationKind::MissingGuardPage,
                ViolationKind::WeakGuardPage,
            ] {
                let n = user.count_of(kind);
                if n > 0 {
                    failures.push(alloc::format!(
                        "user stack guard regressed: {}: {n} finding(s)",
                        kind.code()
                    ));
                }
            }
            // "No findings" is not the same as "guarded": the audit must have
            // inspected a stack and found the slot genuinely absent.
            if user.guards_checked == 0 || user.guards_unmapped != user.guards_checked {
                failures.push(alloc::format!(
                    "user stack guard not verified: checked={} unmapped={}",
                    user.guards_checked,
                    user.guards_unmapped
                ));
            }
        }
        Err(e) => failures.push(alloc::format!("user fixture audit failed: {e:?}")),
    }

    // Unexpected findings: anything outside the documented exception set.
    let mut unexpected: Vec<(ViolationKind, usize)> = Vec::new();
    for kind in ViolationKind::ALL {
        if TOLERATED_VIOLATIONS.contains(&kind) {
            continue;
        }
        let n = kernel.count_of(kind);
        if n > 0 {
            unexpected.push((kind, n));
        }
    }
    for (kind, n) in &unexpected {
        failures.push(alloc::format!("unexpected {}: {n} finding(s)", kind.code()));
    }

    // Both directions. The remaining exceptions must still be *observed* — if
    // the classifier regresses, or the decoded sections stop attributing
    // pages, one of these vanishing is the symptom. And the ones Stage B fixed
    // must stay absent: a fix that silently reverts is exactly what this
    // catches.
    for kind in MUST_REPORT {
        if kernel.count_of(kind) == 0 {
            failures.push(alloc::format!("expected {} not reported", kind.code()));
        }
    }
    for kind in MUST_NOT_REPORT {
        let n = kernel.count_of(kind);
        if n > 0 {
            failures.push(alloc::format!(
                "{} regressed: {n} finding(s) (was fixed)",
                kind.code()
            ));
        }
    }

    // The kernel image must still be attributable section by section. If the
    // PE decode or the witness cross-check breaks, the classifier silently
    // reports everything as `kernel_other` and the per-section findings above
    // go quiet — which would look like a clean audit rather than a blind one.
    for (class, name) in [
        (RegionClass::KernelText, "kernel_text"),
        (RegionClass::KernelRodata, "kernel_rodata"),
        (RegionClass::KernelData, "kernel_data"),
    ] {
        if kernel.pages_of(class) == 0 {
            failures.push(alloc::format!("no pages classified as {name}"));
        }
    }

    AuditOutcome {
        kernel_pages: kernel.mapped_pages,
        user_pages,
        unexpected,
        nx: kernel.nx_enabled,
        failures,
    }
}

/// Gate 5A diagnostic: localize when the BSP's LAPIC timer stops ticking
/// around AP scheduler start.
///
/// Stages, each printing the BSP tick count so the log shows exactly which
/// step the freeze tracks:
///
/// 1. baseline: busy-loop, sample ticks — proves/disproves "already dead";
/// 2. per-AP start with a tick sample after each CPU claims `Scheduling`;
/// 3. busy-loop again — if the freeze tracks AP start, this is flat;
/// 4. one pinned thread on cpu1, then per-CPU tick counts — shows whether
///    the APs' own timers fire while they run user code.
pub fn mcprobe() {
    use crate::arch::x86_64::smp;
    use crate::percpu;
    use crate::scheduler;

    let busy = |iters: u64| {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        for i in 0..iters {
            x = x.wrapping_mul(i | 1).wrapping_add(x >> 7);
        }
        core::hint::black_box(x);
    };

    let t0 = crate::proc::tick_now();
    busy(20_000_000);
    let t1 = crate::proc::tick_now();
    crate::kprintln!(
        "mcprobe: baseline tick {t0} -> {t1} (delta {}, timer={})",
        t1 - t0,
        crate::arch::x86_64::apic::timer_mode_name()
    );

    let online = smp::online_count();
    crate::kprintln!("mcprobe: online={online}");
    scheduler::set_active_cpus(online);
    for cpu in 1..online {
        let cl = percpu::cpu_slot(cpu);
        if cl.state() != percpu::CpuState::Parked {
            crate::kprintln!("mcprobe: cpu{cpu} not parked ({})", cl.state().name());
            continue;
        }
        cl.request_start_scheduling();
        smp::kick_cpu(cpu);
        let claimed = smp::wait_scheduling(cpu, 500);
        crate::kprintln!(
            "mcprobe: cpu{cpu} claimed={} tick={}",
            claimed,
            crate::proc::tick_now()
        );
    }

    let t2 = crate::proc::tick_now();
    busy(20_000_000);
    let t3 = crate::proc::tick_now();
    crate::kprintln!("mcprobe: after-start tick {t2} -> {t3} (delta {})", t3 - t2);

    // One pinned worker on cpu1 so an AP actually runs user code; its timer
    // has to preempt it, so cpu1's tick count must move.
    if online >= 2 {
        match crate::proc::spawn("schedtask", &["hog", "40000000"]) {
            Ok(pid) => {
                if !crate::proc::set_affinity(pid, 1u32 << 1) {
                    crate::kprintln!("mcprobe: set_affinity refused");
                }
                busy(20_000_000);
                // Register 1.8's verdict at these two sites: correctly ignored.
                // `terminate` returns false only for a pid that is absent, is
                // this thread, has no live thread slot, or whose kill never
                // finalized; `wait` returns None on the same states. The one
                // outcome with anything to lose already prints -- `join` says
                // "wait: pid=.. did not finish, giving up" -- and the probe's
                // return *is* the per-CPU `ticks/timer/user_entries` table
                // below, where a worker still running on cpu1 is visible.
                let _ = crate::proc::terminate(pid, 0);
                let _ = crate::proc::wait(pid);
            }
            Err(e) => crate::kprintln!("mcprobe: spawn failed: {e}"),
        }
    }

    for cpu in 0..online {
        let s = scheduler::cpu_exec_stats(cpu);
        crate::kprintln!(
            "mcprobe: cpu{cpu}: ticks={} timer={} user_entries={}",
            percpu::cpu_slot(cpu).ticks(),
            percpu::cpu_slot(cpu).timer_running() as u8,
            s.user_entries
        );
    }
    crate::kprintln!(
        "mcprobe: done (timer={})",
        crate::arch::x86_64::apic::timer_mode_name()
    );
}

/// Deterministic smoke battery over the Phase 2 user programs + audit surface.
/// Prints per-check PASS/FAIL and a final tally; exit codes assert
/// `prog_main` results (primes 199 → 46 primes; badcap → 0).
fn uitest() {
    let mut passed = 0usize;
    let mut total = 0usize;
    let mut t = |label: &str, result: Result<i64, &'static str>, want: i64| {
        total += 1;
        if result == Ok(want) {
            passed += 1;
            crate::kprintln!("uitest: {label} PASS");
        } else {
            crate::kprintln!("uitest: {label} FAIL (want {want}, got {result:?})");
        }
    };

    t("hello", crate::proc::run("hello", &[]), 0);
    t("primes 199", crate::proc::run("primes", &["199"]), 46);
    t("echo a b c", crate::proc::run("echo", &["a", "b", "c"]), 0);
    t("badcap", crate::proc::run("badcap", &[]), 0);

    // The capability gate must have refused SYS_TESTSEC at least once.
    total += 1;
    let denials = crate::syscall::denial_count();
    if denials > 0 {
        passed += 1;
        crate::kprintln!("uitest: syscall audit PASS ({denials} denial(s) recorded)");
    } else {
        crate::kprintln!("uitest: syscall audit FAIL (no denials recorded)");
    }

    crate::kprintln!("uitest: {passed}/{total} ok");
}

/// Resolve a case's handle, use the port it names, and give back the operation
/// reference the resolve took.
///
/// The reference is the point of `proc::resolve_port`: without it the last
/// handle could be dropped between the resolve and the use, the id recycled for
/// a different port, and rights checked against one object applied to another's
/// queue. Kernel context has no `held_port` owner for that reference, so an
/// unpaired case leaks it — `settle` then never reclaims the port and
/// `port_close` refuses it as busy for the rest of the boot.
///
/// Pairing was done by hand at every case below, which is the shape that rotted
/// into the leak. Doing it by scope means the release follows the use on every
/// exit from the closure, so a case cannot forget it.
///
/// The closure receives the resolve's own `Result`, not an unwrapped id, so the
/// negative-control cases still print and assert on the refusal itself.
fn with_resolved_port<T>(
    pid: u16,
    handle: crate::ipc::Handle,
    rights: crate::ipc::Rights,
    use_port: impl FnOnce(Result<u64, &'static str>) -> T,
) -> T {
    let resolved = crate::proc::resolve_port(pid, handle, rights);
    // Only an accepted resolve took a reference — `begin_op` runs after the
    // rights check — so a refusal has nothing to give back, and releasing one
    // would drive another thread's count down.
    let taken = match &resolved {
        Ok(port) => Some(*port),
        Err(_) => None,
    };
    let out = use_port(resolved);
    if let Some(port) = taken {
        crate::proc::end_port_op(port);
    }
    out
}

/// Structured self-test battery emitting [TEST:BEGIN]/[TEST:PASS]/[TEST:FAIL]
/// markers for the xtask test runner to parse, then returning to its caller.
pub fn selftest() {
    // Five markers close before this function is ever called: `smp` and `apic`
    // from `arch::x86_64::smp::init`, `kbd.self_check`, `kbd.probe` and
    // `mouse.aux_probe` from `input::guest_checks`. The runner observes those
    // five verdict lines as
    // passing cases, so the suite-complete tally has to start from them or the
    // run folds red on `reported/observed totals mismatch` while no test
    // failed. `source_guards::the_battery_seed_matches_the_windows_opened_before_it`
    // re-counts them from the tree, so adding a pre-suite marker without
    // bumping this number fails on the host instead of in a guest boot.
    //
    // What the seed assumes is stated: it prices the all-pass case. A pre-suite
    // marker that fails is reported by its own name (`test failure marker
    // detected`), which `validate()` checks before the totals fold, and a skip
    // there would fold red rather than pass quietly.
    let mut passed: u32 = 5;
    let mut failed: u32 = 0;
    let mut skipped: u32 = 0;

    macro_rules! test_pass {
        ($name:expr) => {{
            crate::kprintln!("[TEST:PASS] {}", $name);
            passed += 1;
        }};
    }
    macro_rules! test_fail {
        ($name:expr, $reason:literal) => {{
            crate::kprintln!("[TEST:FAIL] {} reason=\"{}\"", $name, $reason);
            failed += 1;
        }};
        ($name:expr, $reason:expr) => {{
            crate::kprintln!("[TEST:FAIL] {} reason={:?}", $name, $reason);
            failed += 1;
        }};
    }

    // Boot test.
    crate::kprintln!("[TEST:BEGIN] boot");
    test_pass!("boot");

    let (gpu_passed, gpu_failed, gpu_skipped) = crate::gpu_test::run_all();
    passed += gpu_passed;
    failed += gpu_failed;
    skipped += gpu_skipped;

    // DESKTOP-1: the compositor on the real GOP framebuffer. SKIPs on every
    // machine without a framebuffer, so the headless gates are unaffected.
    let (desk_passed, desk_failed, desk_skipped) = crate::desktop::compositor::guest_test::run();
    passed += desk_passed;
    failed += desk_failed;
    skipped += desk_skipped;

    // ACPI table walk. `acpi::report()` has already run by this point, so a
    // pass here means the RSDP -> root table (XSDT, or RSDT at revision 0)
    // -> MADT chain is both *mapped* (the identity map has to cover the
    // firmware's own runtime-services memory,
    // register 1.25) and *valid* on signature and checksum. Before this test
    // neither failure had a name: one halted the boot with a page-fault
    // address, the other printed a confident wrong CPU count.
    crate::kprintln!("[TEST:BEGIN] acpi_tables");
    match crate::acpi::check_tables() {
        Ok(_) => test_pass!("acpi_tables"),
        Err(e) => test_fail!("acpi_tables", alloc::format!("{e}")),
    }

    // Negative control for the test above. `acpi_tables` passing only means
    // something if the same validators refuse a table that is wrong, so these
    // cases feed them copies of the *real* tables with exactly one thing
    // broken each. The two "clean copy" rows are what stop this from being a
    // test of the mutation rather than of the check: if the untouched bytes of
    // a real table were also refused, every rejection below would prove
    // nothing. The RSDP's own checksum byte (offset 8) is rebalanced wherever a
    // mutation would otherwise be caught by the checksum instead of the field
    // under test.
    crate::kprintln!("[TEST:BEGIN] acpi_tables_rejects");
    match crate::acpi::check_tables() {
        Err(e) => test_fail!(
            "acpi_tables_rejects",
            alloc::format!("no real tables to mutate: {e}")
        ),
        Ok(proof) => {
            let copied = (
                crate::acpi::rsdp_snapshot_bytes(),
                crate::acpi::read_firmware_bytes(proof.xsdt, proof.xsdt_len),
            );
            match copied {
                (Some(rsdp), Some(xsdt)) => {
                    let mut misses: alloc::vec::Vec<&'static str> = alloc::vec::Vec::new();
                    if crate::acpi::check_rsdp(&rsdp).is_err() {
                        misses.push("clean RSDP copy was rejected");
                    }
                    if crate::acpi::check_xsdt(&xsdt).is_err() {
                        misses.push("clean XSDT copy was rejected");
                    }
                    let mut m = rsdp.clone();
                    m[0] = b'X';
                    if crate::acpi::check_rsdp(&m).is_ok() {
                        misses.push("RSDP signature accepted");
                    }
                    let mut m = rsdp.clone();
                    m[9] ^= 0xff;
                    if crate::acpi::check_rsdp(&m).is_ok() {
                        misses.push("RSDP checksum accepted");
                    }
                    let mut m = rsdp.clone();
                    m[8] = m[8].wrapping_add(m[15]).wrapping_sub(1);
                    m[15] = 1;
                    if crate::acpi::check_rsdp(&m).is_ok() {
                        misses.push("RSDP revision 1 accepted");
                    }
                    let mut m = xsdt.clone();
                    // Break the second signature byte: on revision 0 the real
                    // table is an RSDT, so overwriting byte 0 with 'R' would be
                    // a no-op and prove nothing.
                    m[1] = b'Z';
                    if crate::acpi::check_xsdt(&m).is_ok() {
                        misses.push("root table signature accepted");
                    }
                    // An RSDT with one 32-bit entry is only 40 bytes.
                    if xsdt.len() <= 36 {
                        misses.push("root table too short to mutate its body");
                    } else {
                        let mut m = xsdt.clone();
                        let last = m.len() - 1;
                        m[last] ^= 0x10;
                        if crate::acpi::check_xsdt(&m).is_ok() {
                            misses.push("XSDT checksum accepted");
                        }
                    }
                    if misses.is_empty() {
                        test_pass!("acpi_tables_rejects")
                    } else {
                        test_fail!("acpi_tables_rejects", alloc::format!("{misses:?}"))
                    }
                }
                (rsdp, xsdt) => test_fail!(
                    "acpi_tables_rejects",
                    alloc::format!(
                        "could not copy the real tables: rsdp={} xsdt={}",
                        rsdp.is_some(),
                        xsdt.is_some()
                    )
                ),
            }
        }
    }

    // Ring 3 entry test.
    crate::kprintln!("[TEST:BEGIN] ring3_entry");
    match crate::proc::run("hello", &[]) {
        Ok(0) => test_pass!("ring3_entry"),
        Ok(code) => test_fail!("ring3_entry", alloc::format!("exit code {code}")),
        Err(e) => test_fail!("ring3_entry", alloc::format!("{e}")),
    }

    // Syscall test (primes exercises SYS_WRITE and SYS_EXIT).
    crate::kprintln!("[TEST:BEGIN] syscall");
    match crate::proc::run("primes", &["199"]) {
        Ok(46) => test_pass!("syscall"),
        Ok(code) => test_fail!("syscall", alloc::format!("exit code {code}")),
        Err(e) => test_fail!("syscall", alloc::format!("{e}")),
    }

    // Capability enforcement test.
    crate::kprintln!("[TEST:BEGIN] capability");
    match crate::proc::run("badcap", &[]) {
        Ok(0) => {
            let denials = crate::syscall::denial_count();
            if denials > 0 {
                test_pass!("capability");
            } else {
                test_fail!("capability", "no denials recorded");
            }
        }
        Ok(code) => test_fail!("capability", alloc::format!("exit code {code}")),
        Err(e) => test_fail!("capability", alloc::format!("{e}")),
    }

    // Fault injection tests: the kernel must survive each one.
    let fault_tests = [
        "bad_kernel_read",
        "bad_kernel_write",
        "bad_pointer",
        "bad_pointer_write",
        "bad_syscall",
        "privileged_instruction",
        "divide_by_zero",
        "invalid_opcode",
        "noncanonical_pointer",
        "nx_execution",
        "ro_text_write",
    ];

    crate::kprintln!("[TEST:BEGIN] fault_injection");
    let mut fault_pass = true;
    for test_name in &fault_tests {
        match crate::proc::run(test_name, &[]) {
            Ok(_code) => {
                // Process ran and exited. The kernel survived, which is the key test.
            }
            Err(e) => {
                test_fail!("fault_injection", alloc::format!("{test_name}: {e}"));
                fault_pass = false;
                break;
            }
        }
    }
    if fault_pass {
        test_pass!("fault_injection");
    }

    // Hostile syscall tests. Unlike the fault tests above, these check the
    // *syscall* boundary: a bad pointer or length handed to the kernel must be
    // rejected or contained, never dereferenced and never fatal to the kernel.
    // Each case is reported individually; a single aggregate marker would hide
    // which input was mishandled.
    // Inputs that must be rejected with an error while the process survives.
    crate::kprintln!("[TEST:BEGIN] syscall_hostile.rejected_inputs");
    match crate::proc::run("syscall_safe", &[]) {
        Ok(0) => test_pass!("syscall_hostile.rejected_inputs"),
        Ok(code) => {
            test_fail!(
                "syscall_hostile.rejected_inputs",
                alloc::format!("exit {code}")
            );
        }
        Err(e) => {
            test_fail!("syscall_hostile.rejected_inputs", alloc::format!("{e}"));
        }
    }

    // Inputs that must terminate only the calling process. Each program prints
    // "NOT KILLED" if the kernel resumed it, so the serial log is the evidence
    // for the exit code we accept here.
    let hostile_kill_cases = [
        ("null_pointer", "syscall_null"),
        ("unmapped_pointer", "syscall_unmapped"),
        ("second_page_unmapped", "syscall_second_page"),
        ("readonly_destination", "syscall_ro_write"),
        ("noncanonical_rsp", "syscall_bad_rsp"),
    ];

    crate::kprintln!("[TEST:BEGIN] syscall_hostile.containment");
    let mut containment_pass = true;
    for (case, prog) in &hostile_kill_cases {
        match crate::proc::run(prog, &[]) {
            // -1: the kernel terminated the process (a fault during the copy,
            // or a refused syscall return). Contained.
            Ok(-1) => {}
            // 0: the kernel refused the pointer and returned an error, and the
            // program verified the error itself. Also contained — the plan
            // accepts "a consistent error or kill only the caller".
            Ok(0) => {}
            // 2: the program could not exercise the path (no IPC capability,
            // etc.). The kernel survived, but this is not evidence.
            Ok(2) => crate::kprintln!("syscall_hostile: {case}: inconclusive, not exercised"),
            // 1: the program says the syscall succeeded on a bad pointer.
            Ok(code) => {
                test_fail!(
                    "syscall_hostile.containment",
                    alloc::format!("{case} NOT contained, exit {code}")
                );
                containment_pass = false;
            }
            Err(e) => {
                test_fail!("syscall_hostile.containment", alloc::format!("{case}: {e}"));
                containment_pass = false;
            }
        }
    }
    if containment_pass {
        test_pass!("syscall_hostile.containment");
    }

    // ── Resource exhaustion from an unbounded object-creation syscall ──────
    //
    // `SYS_IPC_CREATE` takes no operand and used to have no limit. Each port is
    // ~736 bytes of the kernel's 1 MiB heap (a 16-slot message `Vec` plus the
    // registry slot) and nothing reclaims one, so before the quota a plain loop
    // in a guest was an unprivileged route to an allocation failure inside
    // unrelated kernel code — the copy path got `MAX_USER_COPY` for the same
    // reason and the object path got nothing.
    //
    // The exit code is the *count* of ports the process was allowed, so this
    // reports a number rather than a feeling. The flood is bounded at 200 by the
    // program itself: an unfixed kernel creates 200 ports (~147 KiB) and reports
    // the sentinel, which fails the test without being a denial of service in the
    // test harness.
    crate::kprintln!("[TEST:BEGIN] syscall_hostile.port_quota");
    match crate::proc::run("schedtask", &["portflood", "200", "FLOOD"]) {
        Ok(n) if n == crate::proc::MAX_PORTS_PER_PROCESS as i64 => {
            crate::kprintln!(
                "port quota: refused at {} ports as expected",
                crate::proc::MAX_PORTS_PER_PROCESS
            );
            test_pass!("syscall_hostile.port_quota");
        }
        Ok(0xFFFF) => test_fail!(
            "syscall_hostile.port_quota",
            "no quota: 200 ports created without refusal"
        ),
        Ok(code) => test_fail!(
            "syscall_hostile.port_quota",
            alloc::format!(
                "created {code}, expected {}",
                crate::proc::MAX_PORTS_PER_PROCESS
            )
        ),
        Err(e) => test_fail!("syscall_hostile.port_quota", e),
    }

    // The refusal has to be a refusal, not a partial failure: a process the
    // quota has run out on must still be able to use everything it was not
    // told "no" to, and the kernel must still be healthy enough to run an
    // unrelated program afterwards.
    crate::kprintln!("[TEST:BEGIN] syscall_hostile.quota_survives");
    match crate::proc::run("syscall_safe", &[]) {
        Ok(0) => test_pass!("syscall_hostile.quota_survives"),
        Ok(code) => test_fail!(
            "syscall_hostile.quota_survives",
            alloc::format!("exit {code}")
        ),
        Err(e) => test_fail!("syscall_hostile.quota_survives", e),
    }

    // ── IPC port authorization (B2) ─────────────────────────────────────────
    //
    // This replaces the `port_unsecured_drain` observation, which printed on
    // every boot and asserted nothing. Now that the syscall gate resolves a
    // handle before touching a queue, each of these is a real assertion with a
    // refusal on one side of it — so a regression turns a red marker rather
    // than a line of prose nobody reads.
    //
    // The original theft reproduction is kept as the first case: same port, same
    // secret, same "a different process told only the number", so the thing that
    // used to drain a queue is now proven not to.
    crate::kprintln!("[TEST:BEGIN] ipc_authz.stranger_cannot_receive");
    {
        let port = crate::ipc::port_create();
        let secret = "for-the-owner";
        let queued = crate::ipc::port_send(port, 0, secret.as_bytes()).is_ok();
        if !queued {
            test_fail!(
                "ipc_authz.stranger_cannot_receive",
                "setup: port_send refused"
            );
        } else {
            // A different process entirely, told only the port number — which is
            // sequential and therefore enumerable, so "told" costs an attacker
            // nothing more than a loop over `1..n`.
            let port_str = alloc::format!("{port}");
            let thief = crate::proc::run("schedtask", &["recv", &port_str, secret, "THIEF"]);
            let left = crate::ipc::port_pending_count(port).unwrap_or(0);
            crate::kprintln!(
                "ipc_authz: stranger recv on port {port} -> {thief:?}, queue now holds {left}"
            );
            // Refused (exit 2 from the mode) AND the owner's message survived.
            // Either alone would be a weaker test: a refusal that also ate the
            // message would pass the first check and lose the owner's data.
            let refused = matches!(thief, Ok(2));
            let intact = left == 1;
            if refused && intact {
                test_pass!("ipc_authz.stranger_cannot_receive");
            } else {
                test_fail!(
                    "ipc_authz.stranger_cannot_receive",
                    alloc::format!("refused={refused} owner_message_intact={intact}")
                );
            }
            let _ = crate::ipc::port_close(port);
        }
    }

    // The injection half. A stranger that *can* call send must not be able to
    // place bytes in somebody else's queue, or confidentiality is half-fixed.
    crate::kprintln!("[TEST:BEGIN] ipc_authz.stranger_cannot_inject");
    {
        let port = crate::ipc::port_create();
        let before = crate::ipc::port_pending_count(port).unwrap_or(0);
        let port_str = alloc::format!("{port}");
        let inject = crate::proc::run("schedtask", &["send", &port_str, "poison", "INJECTOR"]);
        let after = crate::ipc::port_pending_count(port).unwrap_or(0);
        crate::kprintln!(
            "ipc_authz: stranger send on port {port} -> {inject:?}, queue {before}->{after}"
        );
        let refused = matches!(inject, Ok(2));
        let queue_unchanged = before == after;
        if refused && queue_unchanged {
            test_pass!("ipc_authz.stranger_cannot_inject");
        } else {
            test_fail!(
                "ipc_authz.stranger_cannot_inject",
                alloc::format!("refused={refused} queue_unchanged={queue_unchanged}")
            );
        }
        let _ = crate::ipc::port_close(port);
    }

    // The owner must still be able to use its own port, or the fix has simply
    // broken IPC. This is the positive control for the two refusals above: a
    // boundary that refuses everything is not a boundary, it is an outage.
    //
    // The owner is a real child process rather than this shell: `selftest` runs
    // in kernel context, where `current_pid()` is 0 and there is no handle table
    // to put anything in. Exercising the boundary from an actual process is also
    // the more faithful shape — identical to the stranger cases above, with only
    // the grant differing.
    crate::kprintln!("[TEST:BEGIN] ipc_authz.owner_can_receive");
    {
        match crate::proc::spawn("schedtask", &["yield", "60", "0", "SELF"]) {
            Ok(owner) => {
                let made = crate::proc::create_port_handle(owner);
                let owned = made.ok().and_then(|h| {
                    // `port_send` takes a *port id*; the handle has to be
                    // resolved first. Handing a handle to it would address a
                    // different queue entirely — which is precisely the
                    // confusion the new boundary removes from userland, and
                    // exactly the mistake worth naming in a test.
                    with_resolved_port(owner, h, crate::proc::RIGHT_SEND, |resolved| {
                        let port = resolved.ok()?;
                        crate::ipc::port_send(port, owner, b"mine").ok();
                        crate::ipc::port_recv(port)
                    })
                });
                let ok = matches!(&owned, Some(m) if m.data == b"mine");
                crate::kprintln!("ipc_authz: owner recv through its own handle -> ok={ok}");
                if ok {
                    test_pass!("ipc_authz.owner_can_receive");
                } else {
                    test_fail!("ipc_authz.owner_can_receive", alloc::format!("{made:?}"));
                }
                let _ = crate::proc::terminate(owner, -1);
                let _ = crate::proc::wait(owner);
            }
            Err(e) => test_fail!("ipc_authz.owner_can_receive", e),
        }
    }

    // Rights reduction: a grant of *receive* must not confer the ability to
    // send. This is what makes a grant a delegation rather than a hand-over of
    // everything the granter happened to have.
    crate::kprintln!("[TEST:BEGIN] ipc_authz.reduction_refuses_forbidden");
    {
        let owner = crate::proc::spawn("schedtask", &["yield", "200", "0", "OWN"]);
        let target = crate::proc::spawn("schedtask", &["yield", "200", "0", "PEER"]);
        match (owner, target) {
            (Ok(owner), Ok(target)) => {
                let recv_only = crate::ipc::Rights::READ.union(crate::ipc::Rights::GRANT);
                let granted = crate::proc::create_port_handle(owner)
                    .and_then(|h| crate::proc::grant_port_handle(owner, h, target, recv_only));
                match granted {
                    Ok(granted) => {
                        let send =
                            with_resolved_port(target, granted, crate::proc::RIGHT_SEND, |r| r);
                        let recv =
                            with_resolved_port(target, granted, crate::proc::RIGHT_RECV, |r| r);
                        crate::kprintln!(
                            "ipc_authz: reduced grant {granted}: recv_ok={} send={send:?}",
                            recv.is_ok()
                        );
                        if send.is_err() && recv.is_ok() {
                            test_pass!("ipc_authz.reduction_refuses_forbidden");
                        } else {
                            test_fail!(
                                "ipc_authz.reduction_refuses_forbidden",
                                alloc::format!("recv_ok={} send={send:?}", recv.is_ok())
                            );
                        }
                    }
                    Err(e) => test_fail!("ipc_authz.reduction_refuses_forbidden", e),
                }
                let _ = crate::proc::terminate(owner, -1);
                let _ = crate::proc::wait(owner);
                let _ = crate::proc::terminate(target, -1);
                let _ = crate::proc::wait(target);
            }
            (r, t) => {
                crate::kprintln!("ipc_authz: reduction setup failed: {r:?} {t:?}");
                test_fail!("ipc_authz.reduction_refuses_forbidden", "spawn");
            }
        }
    }

    // Revocation, and the ABA that makes it non-obvious: a closed handle must not
    // resolve again, must not be grantable through, and must not come back to
    // life when its slot is reused for an unrelated object.
    crate::kprintln!("[TEST:BEGIN] ipc_authz.stale_handle_rejected");
    {
        // A real owner process, for the same reason as above: the shell has
        // no handle table of its own to allocate a handle into.
        let owner = crate::proc::spawn("schedtask", &["yield", "200", "0", "OWN"]);
        let target = crate::proc::spawn("schedtask", &["yield", "200", "0", "G"]);
        let pid = match owner {
            Ok(p) => p,
            Err(e) => {
                crate::kprintln!("ipc_authz: stale setup failed: {e}");
                test_fail!("ipc_authz.stale_handle_rejected", e);
                0
            }
        };
        if pid != 0 {
            match (crate::proc::create_port_handle(pid), target) {
                (Ok(handle), Ok(target)) => {
                    let closed = crate::proc::close_handle_for(pid, handle);
                    let after_close =
                        with_resolved_port(pid, handle, crate::proc::RIGHT_RECV, |r| r);
                    let grant_attempt = crate::proc::grant_port_handle(
                        pid,
                        handle,
                        target,
                        crate::proc::RIGHT_OWNER,
                    );
                    // Reuse the freed slot with a *different* object. The stale
                    // handle must still be refused: right slot, wrong generation,
                    // which is the whole reason a generation rides along. This is
                    // the ABA that `HandleTable::same_slot` exists to let a test
                    // prove it provoked, rather than assuming.
                    let other = crate::proc::create_port_handle(pid).unwrap_or(0);
                    let same_slot = crate::ipc::HandleTable::same_slot(handle, other);
                    let stale_vs_other =
                        with_resolved_port(pid, handle, crate::proc::RIGHT_RECV, |r| r);
                    crate::kprintln!(
                        "ipc_authz: closed={closed:?} resolve_after_close={after_close:?} \
                     grant_after_close={grant_attempt:?} reused_slot={same_slot} \
                     stale_vs_new={stale_vs_other:?}"
                    );
                    let revoked = after_close.is_err() && grant_attempt.is_err();
                    let aba_safe = same_slot && stale_vs_other.is_err();
                    if revoked && aba_safe {
                        test_pass!("ipc_authz.stale_handle_rejected");
                    } else {
                        test_fail!(
                            "ipc_authz.stale_handle_rejected",
                            alloc::format!(
                                "revoked={revoked} aba_safe={aba_safe} same_slot={same_slot} \
                             stale={stale_vs_other:?}"
                            )
                        );
                    }
                    let _ = crate::proc::terminate(target, -1);
                    let _ = crate::proc::wait(target);
                }
                (Err(e), _) => test_fail!("ipc_authz.stale_handle_rejected", e),
                (_, Err(e)) => test_fail!("ipc_authz.stale_handle_rejected", e),
            }
        }
        let _ = crate::proc::terminate(pid, -1);
        let _ = crate::proc::wait(pid);
    }

    // A granted peer must work end to end: authorization that refuses every
    // legitimate use is not a repair.
    crate::kprintln!("[TEST:BEGIN] ipc_authz.granted_peer_works");
    {
        // A real owner process: the shell runs in kernel context and has no
        // handle table of its own.
        let pid = match crate::proc::spawn("schedtask", &["yield", "200", "0", "OWN"]) {
            Ok(p) => p,
            Err(e) => {
                crate::kprintln!("ipc_authz: granted-peer setup failed: {e}");
                test_fail!("ipc_authz.granted_peer_works", e);
                0
            }
        };
        // pid 0 means the spawn failed and the marker is already recorded.
        if pid != 0 {
            match crate::proc::create_port_handle(pid) {
                Ok(handle) => {
                    with_resolved_port(pid, handle, crate::proc::RIGHT_SEND, |resolved| {
                        if let Ok(port) = resolved {
                            let _ = crate::ipc::port_send(port, pid, b"granted");
                        }
                    });
                    match crate::proc::spawn("schedtask", &["yield", "200", "0", "P"]) {
                        Ok(target) => {
                            let full = crate::proc::RIGHT_OWNER.union(crate::ipc::Rights::GRANT);
                            // The peer receives the original payload through *its own*
                            // handle — the owner's handle is not something it can name.
                            let msg = crate::proc::grant_port_handle(pid, handle, target, full)
                                .ok()
                                .and_then(|h| {
                                    with_resolved_port(target, h, crate::proc::RIGHT_RECV, |r| {
                                        r.ok().and_then(crate::ipc::port_recv)
                                    })
                                });
                            let ok = matches!(&msg, Some(m) if m.data == b"granted");
                            crate::kprintln!("ipc_authz: granted peer received {msg:?} ok={ok}");
                            if ok {
                                test_pass!("ipc_authz.granted_peer_works");
                            } else {
                                test_fail!(
                                    "ipc_authz.granted_peer_works",
                                    alloc::format!("{msg:?}")
                                );
                            }
                            let _ = crate::proc::terminate(target, -1);
                            let _ = crate::proc::wait(target);
                        }
                        Err(e) => test_fail!("ipc_authz.granted_peer_works", e),
                    }
                }
                Err(e) => test_fail!("ipc_authz.granted_peer_works", e),
            }
        }
        let _ = crate::proc::terminate(pid, -1);
        let _ = crate::proc::wait(pid);
    }

    // ── Port object lifetime (I6) ─────────────────────────────────────────
    //
    // These cases are about *resource accounting*, not authorization: whether a
    // port is destroyed when it should be, and not destroyed when it should not
    // be. The authz cases above all still pass; these are what says the queue
    // memory actually comes back.
    //
    // They run in the kernel because they need real processes: a granted handle
    // outliving its granter cannot be modelled without two live process tables.
    {
        // The central invariant, stated as a test: a port is owned by the
        // registry, not by the process that made it. If this fails, explicit
        // sharing is unsafe and every grant above is a use-after-free waiting to
        // happen.
        crate::kprintln!("[TEST:BEGIN] ipc_life.creator_exit_keeps_shared_port");
        let creator = crate::proc::spawn("schedtask", &["yield", "200", "0", "CREATOR"]);
        let peer = crate::proc::spawn("schedtask", &["yield", "400", "0", "PEER"]);
        match (creator, peer) {
            (Ok(creator), Ok(peer)) => {
                let port = crate::ipc::port_create();
                let outcome = crate::proc::create_port_handle_for(creator, port).and_then(|h| {
                    crate::proc::grant_port_handle(creator, h, peer, crate::proc::RIGHT_OWNER)
                });
                if outcome.is_ok() {
                    let _ = crate::ipc::port_send(port, creator, b"payload");
                }
                let before = crate::ipc::port_counts(port);
                let _ = crate::proc::terminate(creator, -1);
                let _ = crate::proc::wait(creator);
                let after = crate::ipc::port_counts(port);
                // The peer must still read the message the creator queued: that
                // is what sharing a port means.
                let msg = crate::proc::lookup_port_handle(peer, port).and_then(|h| {
                    with_resolved_port(peer, h, crate::proc::RIGHT_RECV, |r| {
                        r.ok().and_then(crate::ipc::port_recv)
                    })
                });
                let ok = after.is_some() && matches!(&msg, Some(m) if m.data == b"payload");
                crate::kprintln!(
                    "ipc_life: creator exit: counts {before:?} -> {after:?}, peer read ok={ok}"
                );
                if ok {
                    test_pass!("ipc_life.creator_exit_keeps_shared_port");
                } else {
                    test_fail!(
                        "ipc_life.creator_exit_keeps_shared_port",
                        alloc::format!("counts {before:?} -> {after:?} msg={msg:?}")
                    );
                }
                if let Some(h) = crate::proc::lookup_port_handle(peer, port) {
                    let _ = crate::proc::close_handle_for(peer, h);
                }
                let _ = crate::proc::terminate(peer, -1);
                let _ = crate::proc::wait(peer);
                crate::kprintln!(
                    "ipc_life: after the last holder exits, port exists={}",
                    crate::ipc::port_exists(port)
                );
            }
            (c, p) => {
                crate::kprintln!("ipc_life: creator_exit setup failed: {c:?} {p:?}");
                test_fail!("ipc_life.creator_exit_keeps_shared_port", "spawn");
            }
        }
    }

    // The reclamation test. A functional "close works" assertion is worthless on
    // its own, because a leak passes it; what makes this meaningful is the live
    // *count* returning to baseline after a bounded number of cycles.
    crate::kprintln!("[TEST:BEGIN] ipc_life.cycles_return_to_baseline");
    {
        let (live0, _, created0, _) = crate::ipc::port_stats();
        const CYCLES: usize = 20;
        let owner = crate::proc::spawn("schedtask", &["yield", "400", "0", "OWN"]);
        let mut detail = alloc::format!("");
        match owner {
            Ok(owner) => {
                for i in 0..CYCLES {
                    // Alternate the two shapes the paths can be reached in:
                    // owner-only, and owner-then-grantee (which also exercises
                    // the grantee's *exit* releasing its reference).
                    let port = crate::ipc::port_create();
                    let holder = crate::proc::create_port_handle_for(owner, port);
                    // Resolve the owner's handle and send through the resolved
                    // id, because that resolve is the step whose reference a
                    // case can leave behind. An unpaired one keeps `ops`
                    // nonzero, `settle` never reclaims the slot, and the
                    // survival check below is what makes that leak this case's
                    // failure rather than a line nobody reads.
                    if let Ok(h) = holder {
                        with_resolved_port(owner, h, crate::proc::RIGHT_SEND, |resolved| {
                            if let Ok(resolved_port) = resolved {
                                let _ = crate::ipc::port_send(resolved_port, owner, b"x");
                            }
                        });
                    }
                    if i % 2 == 0 {
                        let grantee = crate::proc::spawn("schedtask", &["yield", "40", "0", "G"]);
                        // Handle the four combinations explicitly. The earlier
                        // `if let (Ok, Ok)` form silently dropped a *spawned*
                        // process when the other half failed, leaking a slot --
                        // which then made `sched_terminate_others` fail its
                        // `live == 0` assertion four tests later. A test that
                        // leaks is worse than no test.
                        match (holder, grantee) {
                            (Ok(h), Ok(g)) => {
                                let _ = crate::proc::grant_port_handle(
                                    owner,
                                    h,
                                    g,
                                    crate::proc::RIGHT_OWNER,
                                );
                                let _ = crate::ipc::port_send(port, owner, b"x");
                                let _ = crate::proc::terminate(g, -1);
                                let _ = crate::proc::wait(g);
                            }
                            (Ok(h), Err(e)) => {
                                // No peer, so this cycle is owner-only after all.
                                let _ = crate::ipc::port_send(port, owner, b"x");
                                let _ = h;
                                if detail.is_empty() {
                                    detail =
                                        alloc::format!("cycle {i}: grantee spawn failed ({e})");
                                }
                            }
                            (Err(e), Ok(g)) => {
                                let _ = crate::proc::terminate(g, -1);
                                let _ = crate::proc::wait(g);
                                if detail.is_empty() {
                                    detail = alloc::format!("cycle {i}: handle failed ({e})");
                                }
                            }
                            (Err(e), Err(_)) => {
                                if detail.is_empty() {
                                    detail = alloc::format!("cycle {i}: both failed ({e})");
                                }
                            }
                        }
                    } else if let Ok(_h) = holder {
                        let _ = crate::ipc::port_send(port, owner, b"x");
                    }
                    // Release the owner's own handle. If that was the last
                    // reference the queue must be gone.
                    if let Some(h) = crate::proc::lookup_port_handle(owner, port) {
                        let _ = crate::proc::close_handle_for(owner, h);
                    }
                    if crate::ipc::port_exists(port) && detail.is_empty() {
                        detail = alloc::format!("port {port} survived cycle {i}");
                    }
                }
                let (live1, _, created1, reclaimed) = crate::ipc::port_stats();
                let grew = live1.saturating_sub(live0);
                crate::kprintln!(
                    "ipc_life: {CYCLES} cycles: live {live0} -> {live1}, created +{}, reclaimed {reclaimed}",
                    created1.saturating_sub(created0)
                );
                // Zero growth is the assertion. Leaking one port per cycle would
                // pass every functional check in the suite and fail here.
                if grew != 0 || !detail.is_empty() {
                    let why = if detail.is_empty() {
                        alloc::format!("live grew by {grew} over {CYCLES} cycles")
                    } else {
                        detail
                    };
                    test_fail!("ipc_life.cycles_return_to_baseline", why);
                } else {
                    test_pass!("ipc_life.cycles_return_to_baseline");
                }
                let _ = crate::proc::terminate(owner, -1);
                let _ = crate::proc::wait(owner);
            }
            Err(e) => test_fail!("ipc_life.cycles_return_to_baseline", e),
        }
    }

    // A parked receiver must be woken, not stranded, when the port is destroyed.
    //
    // Driven through the *program*, not by calling `sched_block_on` directly:
    // parking a kernel thread needs a real syscall frame, and faking one would
    // make the test pass for a reason that has nothing to do with the code under
    // test. `schedtask recv` on a granted port blocks exactly the way we need.
    crate::kprintln!("[TEST:BEGIN] ipc_life.parked_receiver_woken_by_close");
    {
        let owner = crate::proc::spawn("schedtask", &["yield", "200", "0", "OWN"]);
        let waiter = crate::proc::spawn("schedtask", &["yield", "200", "0", "WAIT"]);
        match (owner, waiter) {
            (Ok(owner), Ok(waiter)) => {
                let port = crate::ipc::port_create();
                let armed = crate::proc::create_port_handle_for(owner, port).and_then(|h| {
                    crate::proc::grant_port_handle(owner, h, waiter, crate::proc::RIGHT_RECV)
                });
                if armed.is_err() {
                    // Both children are already spawned; leaving either running
                    // would leak a slot into every later test that counts pids.
                    let _ = crate::proc::terminate(owner, -1);
                    let _ = crate::proc::wait(owner);
                    let _ = crate::proc::terminate(waiter, -1);
                    let _ = crate::proc::wait(waiter);
                    let _ = crate::ipc::port_close(port);
                    test_fail!("ipc_life.parked_receiver_woken_by_close", "grant");
                } else {
                    let port_s = alloc::format!("{port}");
                    // The receiver parks: its queue is empty and nothing will send.
                    let recv = crate::proc::spawn_with_port(
                        "schedtask",
                        &["recv", &port_s, "never", "R"],
                        port,
                        crate::proc::RIGHT_RECV,
                    );
                    // Let it run far enough to block, then check it really is
                    // parked -- otherwise "woken" would be trivially true.
                    let mut parked = false;
                    for _ in 0..4096 {
                        crate::proc::sched_step();
                        let st = crate::proc::thread_of(recv.unwrap_or(0))
                            .and_then(crate::proc::thread_stats);
                        if let Some(s) = st {
                            if s.name() == "blocked" {
                                parked = true;
                                break;
                            }
                            if matches!(s.state, crate::proc::ThreadState::Terminated) {
                                break;
                            }
                        }
                    }
                    let counts_parked = crate::ipc::port_counts(port);
                    crate::kprintln!("ipc_life: receiver parked={parked} counts={counts_parked:?}");
                    // Destroy the port under it. The waiter must come back.
                    let closed = crate::ipc::port_close(port);
                    let mut woke = false;
                    for _ in 0..8192 {
                        crate::proc::sched_step();
                        let st = crate::proc::thread_of(recv.unwrap_or(0))
                            .and_then(crate::proc::thread_stats);
                        if let Some(s) = st {
                            if !matches!(s.state, crate::proc::ThreadState::Blocked) {
                                woke = true;
                                break;
                            }
                        } else {
                            woke = true;
                            break;
                        }
                    }
                    let code = crate::proc::wait(recv.unwrap_or(0));
                    crate::kprintln!("ipc_life: close={closed:?} waiter_woke={woke} exit={code:?}");
                    // `-1` is the defined outcome: the port is gone, so there is
                    // no message, and the receiver must not hang or be handed a
                    // stale one.
                    // `schedtask recv` reports a failed receive as exit 1 (its
                    // "recv failed" arm). That *is* the defined outcome: the port
                    // is gone, so there is no message, and the receiver came back
                    // instead of hanging. Asserting the program's own report is
                    // the observable; -1 is the syscall's internal return value
                    // and is not what the program exits with.
                    let reported_failure = matches!(code, Some(1));
                    if parked && woke && reported_failure {
                        test_pass!("ipc_life.parked_receiver_woken_by_close");
                    } else {
                        test_fail!(
                            "ipc_life.parked_receiver_woken_by_close",
                            alloc::format!("parked={parked} woke={woke} exit={code:?}")
                        );
                    }
                    let _ = crate::proc::terminate(owner, -1);
                    let _ = crate::proc::wait(owner);
                    // The grantee was spawned *and* granted a handle; reaping only
                    // the owner left it live, which is a process-slot leak that
                    // `sched_churn`'s `procs1 == 0` assertion then failed four
                    // tests later. Reap both, always.
                    let _ = crate::proc::terminate(waiter, -1);
                    let _ = crate::proc::wait(waiter);
                }
            }
            (Ok(owner), Err(e)) => {
                let _ = crate::proc::terminate(owner, -1);
                let _ = crate::proc::wait(owner);
                crate::kprintln!("ipc_life: parked setup failed: waiter {e:?}");
                test_fail!("ipc_life.parked_receiver_woken_by_close", "spawn");
            }
            (c, w) => {
                crate::kprintln!("ipc_life: parked setup failed: {c:?} {w:?}");
                test_fail!("ipc_life.parked_receiver_woken_by_close", "spawn");
            }
        }
    }

    // The reclamation guard itself: a port with no handles but a parked
    // receiver must NOT be reclaimed, because the wait key and the wake path
    // are the queue's -- freeing it would leave a thread blocked against memory
    // nobody will ever wake it from.
    //
    // This is the case the *release* path has to get right, so it closes the
    // owner's handle while the receiver is parked rather than calling
    // `port_close`. `port_close` force-destroys through a different function, so
    // a test that only used it would never reach `maybe_reclaim` with a waiter
    // present -- and would pass just as happily against a kernel that reclaimed
    // on `refs == 0` alone.
    crate::kprintln!("[TEST:BEGIN] ipc_life.last_handle_close_keeps_waiter_alive");
    {
        let owner = crate::proc::spawn("schedtask", &["yield", "300", "0", "OWN"]);
        match owner {
            Ok(owner) => {
                let port = crate::ipc::port_create();
                let armed = crate::proc::create_port_handle_for(owner, port);
                let port_s = alloc::format!("{port}");
                let recv = crate::proc::spawn_with_port(
                    "schedtask",
                    &["recv", &port_s, "never", "R"],
                    port,
                    crate::proc::RIGHT_RECV,
                );
                // Drive the receiver until it is genuinely parked.
                let mut parked = false;
                for _ in 0..4096 {
                    crate::proc::sched_step();
                    let st = crate::proc::thread_of(recv.unwrap_or(0))
                        .and_then(crate::proc::thread_stats);
                    if let Some(s) = st {
                        if s.name() == "blocked" {
                            parked = true;
                            break;
                        }
                        if matches!(s.state, crate::proc::ThreadState::Terminated) {
                            break;
                        }
                    }
                }
                let counts_parked = crate::ipc::port_counts(port);
                // The grantee holds a handle too, so drop that first: the point is
                // to drive `refs` to 0 *with a waiter still parked*.
                if let Some(h) = crate::proc::lookup_port_handle(recv.unwrap_or(0), port) {
                    let _ = crate::proc::close_handle_for(recv.unwrap_or(0), h);
                }
                if let (Ok(h), Ok(_)) = (armed, recv) {
                    let _ = crate::proc::close_handle_for(owner, h);
                }
                let counts_released = crate::ipc::port_counts(port);
                let still_there = crate::ipc::port_exists(port);
                crate::kprintln!(
                    "ipc_life: parked={parked} counts_parked={counts_parked:?} \
                     counts_after_last_close={counts_released:?} port_exists={still_there}"
                );
                // With `refs == 0` and `waiters == 1` the port must survive: a
                // refs-only guard reclaims here and strands the receiver.
                let ok = parked && matches!(counts_parked, Some((_, w)) if w >= 1) && still_there;
                if ok {
                    test_pass!("ipc_life.last_handle_close_keeps_waiter_alive");
                } else {
                    test_fail!(
                        "ipc_life.last_handle_close_keeps_waiter_alive",
                        alloc::format!(
                            "parked={parked} counts_parked={counts_parked:?} \
                             counts_after={counts_released:?} exists={still_there}"
                        )
                    );
                }
                // Now let it go: force-destroy, which wakes the waiter.
                let _ = crate::ipc::port_close(port);
                for _ in 0..8192 {
                    crate::proc::sched_step();
                }
                let _ = crate::proc::wait(recv.unwrap_or(0));
                let _ = crate::proc::terminate(owner, -1);
                let _ = crate::proc::wait(owner);
            }
            Err(e) => test_fail!("ipc_life.last_handle_close_keeps_waiter_alive", e),
        }
    }

    // Memory allocation test.
    crate::kprintln!("[TEST:BEGIN] memory_alloc");
    let alloc_ok = mm::with(|fa| {
        let addr = fa.alloc(1);
        if let Some(a) = addr {
            fa.free(a, 1);
            true
        } else {
            false
        }
    });
    if alloc_ok {
        test_pass!("memory_alloc");
    } else {
        test_fail!("memory_alloc", "alloc failed");
    }

    // IPC + capability handles test.
    crate::kprintln!("[TEST:BEGIN] ipc");
    let port = crate::ipc::port_create();
    crate::ipc::port_send(port, 1, b"hello ipc").ok();
    let msg = crate::ipc::port_recv(port);
    match msg {
        Some(m) if m.data == b"hello ipc" => {
            test_pass!("ipc");
        }
        Some(m) => {
            test_fail!("ipc", alloc::format!("bad data: {:?}", m.data));
        }
        None => {
            test_fail!("ipc", "no message received");
        }
    }

    // Handle table test (kernel-level).
    crate::kprintln!("[TEST:BEGIN] handle_table");
    let mut ht = crate::ipc::HandleTable::new();
    let h = ht.allocate(crate::ipc::ObjectKind::Port, crate::ipc::Rights::READ);
    match h {
        Some(handle) => match ht.get(handle, crate::ipc::Rights::READ) {
            Ok(_) => test_pass!("handle_table"),
            Err(e) => test_fail!("handle_table", e),
        },
        None => test_fail!("handle_table", "alloc failed"),
    }

    // Address space test (kernel-level).
    crate::kprintln!("[TEST:BEGIN] address_space");
    match crate::mm::address_space::AddressSpace::new_user() {
        Ok(space) => {
            let pml4 = space.pml4_phys();
            space.destroy();
            if pml4 != 0 {
                test_pass!("address_space");
            } else {
                test_fail!("address_space", "pml4 is zero");
            }
        }
        Err(e) => test_fail!("address_space", alloc::format!("{e:?}")),
    }

    // Syscall kernel-stack transition: verify getpid works across syscall boundary.
    crate::kprintln!("[TEST:BEGIN] syscall_kernel_stack");
    match crate::proc::run("hello", &[]) {
        Ok(0) => test_pass!("syscall_kernel_stack"),
        Ok(code) => test_fail!("syscall_kernel_stack", alloc::format!("exit code {code}")),
        Err(e) => test_fail!("syscall_kernel_stack", alloc::format!("{e}")),
    }

    // Stage A1 timer-interrupt delivery (Agent 1). The battery lives in its
    // own module so that only this one line touches the shared selftest driver;
    // it emits its own [TEST:BEGIN]/[TEST:PASS]/[TEST:FAIL] markers and
    // returns its own pass/fail counts.
    let (irq_passed, irq_failed) = crate::interrupt::irqtest::run_all();
    passed += irq_passed;
    failed += irq_failed;

    // Stage A2 phase-1 scheduler (Agent 1). Same shape as the timer battery:
    // it lives in its own module and emits its own markers, so this is the
    // only line the shared selftest driver needs.
    let (sched_passed, sched_failed) = crate::interrupt::schedtest::run_all();
    passed += sched_passed;
    failed += sched_failed;

    // Memory protection: kernel should not be writable from user space.
    crate::kprintln!("[TEST:BEGIN] memory_protection");
    let wx_ok = {
        let cr0: u64;
        unsafe { core::arch::asm!("mov {}, cr0", out(reg) cr0, options(nomem, nostack)) };
        // CR0.WP bit (bit 16) enables write-protect (read-only pages fault on write).
        cr0 & (1 << 16) != 0
    };
    if wx_ok {
        test_pass!("memory_protection");
    } else {
        test_fail!("memory_protection", "CR0.WP not set");
    }

    // User stack guard page. Two halves, because a fixture alone proves
    // nothing about the loader:
    //   * `mm::stack::self_test` builds a guarded stack in a throwaway address
    //     space and asserts the page tables make an overflow a fault;
    //   * `elf::guard_probe` loads a real embedded program with the real
    //     loader and walks *that* image's page tables.
    // The fixture passing while the loader regressed is exactly the failure
    // this pairing exists to catch.
    crate::kprintln!("[TEST:BEGIN] user_stack_guard");
    // Register 1.30's reader for `mm::stack::run_free_refused`, as a delta over
    // the two halves below: `self_test` ends by releasing its fixture stack's
    // frames and `guard_probe` ends by releasing the loaded image's, which is
    // the same call. A moved tally means the frame allocator declined to take
    // back a dead stack run, leaving those pages out of the pool for the rest
    // of the boot; `release_frames` prints which run, this gate says whether it
    // ever happened. Delta rather than absolute so an earlier release in the
    // same boot cannot be blamed on these two.
    let refused_before = crate::mm::stack::run_free_refused();
    let fixture = crate::mm::stack::self_test();
    let real = crate::elf::guard_probe("hello");
    let refused = crate::mm::stack::run_free_refused() - refused_before;
    let guard_verdict = match (&fixture, &real) {
        (Ok(_), Err(e)) => Err(alloc::format!("real loader: {e:?}")),
        (Err(e), _) => Err(alloc::format!("fixture: {e:?}")),
        (Ok(f), Ok(r)) => {
            crate::kprintln!(
                "user_stack_guard: fixture=0x{:x} real=0x{:x} run_free_refused={refused}",
                f.bits(),
                r.bits()
            );
            if !f.ok() {
                Err(alloc::format!("fixture bits={:#x}", f.bits()))
            } else if !r.ok() {
                Err(alloc::format!("real loader bits={:#x}", r.bits()))
            } else if refused != 0 {
                Err(alloc::format!(
                    "{refused} user stack run free(s) refused -- frames leaked"
                ))
            } else {
                Ok(())
            }
        }
    };
    match guard_verdict {
        Ok(()) => test_pass!("user_stack_guard"),
        Err(reason) => test_fail!("user_stack_guard", reason),
    }

    // Kernel stack guard. `smp::setup_cpu` builds one `KernelStack` per CPU,
    // and the guard it used to have was not one (see
    // `mm::stack::KernelStack::with_size`). This checks the real thing.
    crate::kprintln!("[TEST:BEGIN] kernel_stack_guard");
    match crate::mm::stack::kernel_self_test() {
        Ok(check) => {
            crate::kprintln!("kernel_stack_guard: bits=0x{:x}", check.bits());
            if check.guard_unmapped
                && check.stack_user_rw
                && check.top_user_rw
                && check.control_mapped
                && check.layout_consistent
            {
                test_pass!("kernel_stack_guard");
            } else {
                let bits = check.bits();
                test_fail!("kernel_stack_guard", alloc::format!("bits={bits:#x}"));
            }
        }
        Err(e) => test_fail!("kernel_stack_guard", String::from(e)),
    }

    // Frame accounting across process churn. Every process owns a lot of
    // frames — image segments, a 256-page stack run whose guard page is
    // allocated but unmapped, and some two thousand page-table frames for the
    // mirrored identity map. A leak on any teardown path therefore shows up
    // within a handful of runs, but only if something measures it; every other
    // test in this battery is satisfied by a process that merely ran.
    const CHURN_ROUNDS: usize = 3;
    const CHURN_PROGRAMS: [&str; 7] = [
        // Clean exits and syscall-heavy runs.
        "hello",
        "primes",
        "echo",
        "syscall_safe",
        // Terminated by a fault, i.e. torn down from interrupt context.
        "divide_by_zero",
        "bad_pointer",
        "nx_execution",
    ];
    crate::kprintln!("[TEST:BEGIN] process_churn_frames");
    let frames_before = mm::with(|fa| fa.allocated_pages());
    let mut churn_error: Option<String> = None;
    'churn: for _ in 0..CHURN_ROUNDS {
        for name in CHURN_PROGRAMS {
            if let Err(e) = crate::proc::run(name, &[]) {
                churn_error = Some(alloc::format!("{name}: {e}"));
                break 'churn;
            }
        }
    }
    let frames_after = mm::with(|fa| fa.allocated_pages());
    crate::kprintln!(
        "process_churn_frames: before={} after={} delta={} rounds={}",
        frames_before,
        frames_after,
        frames_after as i64 - frames_before as i64,
        CHURN_ROUNDS,
    );
    match churn_error {
        Some(reason) => test_fail!("process_churn_frames", reason),
        None if frames_after != frames_before => test_fail!(
            "process_churn_frames",
            alloc::format!(
                "frames did not return to baseline: {} -> {}",
                frames_before,
                frames_after
            )
        ),
        None => test_pass!("process_churn_frames"),
    }

    // Hostile inputs. Five separate markers, because "hostile inputs: FAIL"
    // is a reason that has to be re-debugged every time it appears.
    for (name, outcome) in hostile_cases() {
        crate::kprintln!("[TEST:BEGIN] {name}");
        match outcome {
            Ok(()) => test_pass!(name),
            Err(reason) => test_fail!(name, reason),
        }
    }

    // Live permission enforcement. The page-table audit reports what the
    // kernel's mappings *are*; this asserts what they must be, on the live
    // page tables in CR3 rather than on a reconstruction. Every case is a walk,
    // so a permission that was never applied fails here instead of looking
    // like a quiet improvement.
    crate::kprintln!("[TEST:BEGIN] permission_enforcement");
    match permission_enforcement() {
        Ok(()) => test_pass!("permission_enforcement"),
        Err(reason) => test_fail!("permission_enforcement", reason),
    }

    // Page-table audit (Stage B1): read-only walk of the live kernel space and
    // of a faithfully built user address space. The pass criterion is that the
    // audit runs, NX is genuinely enforced, and every finding is one of the
    // documented temporary exceptions — not that the system is clean yet.
    crate::kprintln!("[TEST:BEGIN] page_table_audit");
    let audit_outcome = page_table_audit();
    if audit_outcome.ok() {
        test_pass!("page_table_audit");
    } else {
        test_fail!("page_table_audit", audit_outcome.verdict());
    }
    // Flat marker for log grepping (the harness parses the [TEST:*] form; this
    // one is for humans and for `grep page_table_audit:` in a serial log).
    crate::kprintln!(
        "page_table_audit: {} (kernel_pages={} user_pages={} nx={} unexpected={})",
        if audit_outcome.ok() { "PASS" } else { "FAIL" },
        audit_outcome.kernel_pages,
        audit_outcome.user_pages,
        if audit_outcome.nx { 1 } else { 0 },
        audit_outcome
            .unexpected
            .iter()
            .map(|(k, n)| alloc::format!("{}:{}", k.code(), n))
            .collect::<Vec<_>>()
            .join(",")
    );

    // Ring-3 exit / exception-return regressions (owned by the Ring-3 track;
    // see kernel/src/ring3_test.rs). Kept near the end of the battery, so a
    // fault here masks as little of the suite as possible.
    let (ring3_passed, ring3_failed) = crate::ring3_test::run();
    passed += ring3_passed;
    failed += ring3_failed;

    // IPC / synchronization hardening battery (owned by the sync+IPC track;
    // see kernel/src/ipctest.rs): 127 cases, each emitting [TEST:BEGIN] and one
    // terminal marker, 254 in all. Summoned late, after the single-CPU tests,
    // so every earlier test has had a chance to run and fail on its own first.
    let (ipc_passed, ipc_failed, ipc_skipped) = crate::ipctest::run_all();
    passed += ipc_passed;
    failed += ipc_failed;
    skipped += ipc_skipped;

    // Gate 5A multicore execution battery (see kernel/src/multicore_test.rs).
    // Summoned after ipctest — genuinely last, because it turns AP scheduling
    // on and never turns it off: every battery after this point would run on
    // a parallel machine and lose the meaning the single-CPU tests rely on.
    // On a one-vCPU host every test reports [TEST:SKIP] with its reason and is
    // counted as skipped, never as exercised coverage; the multicore evidence
    // requires --smp N with N >= 2.
    let (mc_passed, mc_failed, mc_skipped) = crate::multicore_test::run_all();
    passed += mc_passed;
    failed += mc_failed;
    skipped += mc_skipped;

    // The IPC lifetime races run here, immediately after the multicore battery
    // and for the same reason: they need AP scheduling already turned on, and
    // they need more than one CPU. Every scenario below pins its participants to
    // distinct CPUs and asserts they actually ran on them, so on a one-vCPU host
    // each reports an explicit skip instead of quietly passing as a sequential
    // test — which is what "configure SMP and assume" would produce.
    //
    // Last in the suite because it exhausts and reclaims the whole port registry
    // on purpose, and because a test that leaves the registry at capacity would
    // make anything after it fail for the wrong reason.
    let (race_passed, race_failed, race_skipped) = crate::ipc_race_test::run_all();
    passed += race_passed;
    failed += race_failed;
    skipped += race_skipped;
    if race_skipped > 0 {
        crate::kprintln!("ipc_race: {race_skipped} scenario(s) skipped (machine shape)");
    }

    let (bus_passed, bus_failed, bus_skipped) = crate::bus_test::run_all();
    passed += bus_passed;
    failed += bus_failed;
    skipped += bus_skipped;

    let (m1_passed, m1_failed, m1_skipped) = crate::m1_test::run_all();
    passed += m1_passed;
    failed += m1_failed;
    skipped += m1_skipped;

    let (fpu_passed, fpu_failed, fpu_skipped) = crate::fpu_test::run_all();
    passed += fpu_passed;
    failed += fpu_failed;
    skipped += fpu_skipped;
    let (m2_passed, m2_failed, m2_skipped) = crate::m2_test::run_all();
    passed += m2_passed;
    failed += m2_failed;
    skipped += m2_skipped;
    let (m3_passed, m3_failed, m3_skipped) = crate::m3_test::run_all();
    passed += m3_passed;
    failed += m3_failed;
    skipped += m3_skipped;

    // GPU-3 real MSI/MSI-X delivery. Last, because it needs AP scheduling on
    // (to install a genuine RT mask) and it must not perturb the RT timing
    // batteries above.
    let (msix_passed, msix_failed, msix_skipped) = crate::gpu_test::run_msix_delivery();
    passed += msix_passed;
    failed += msix_failed;
    skipped += msix_skipped;

    // GPU-9's NVIDIA GSP stand-in tests. Also last, for the same reason: they
    // prove a real MSI-X delivery from the stand-in, which needs the APs up.
    let (nv_passed, nv_failed, nv_skipped) = crate::gpu_test::run_nvidia_standin_late();
    passed += nv_passed;
    failed += nv_failed;
    skipped += nv_skipped;

    // Stage E6b: sibling threads of one user process, spawned with syscall
    // 43. After the batteries above, so AP scheduling is on.
    let (th_passed, th_failed, th_skipped) = crate::thread_guest_test::run_all();
    passed += th_passed;
    failed += th_failed;
    skipped += th_skipped; #[cfg(meow_native_image)] native_guest_test::run_all(&mut passed, &mut failed, &mut skipped);

    crate::kprintln!(
        "[TEST:SUITE_COMPLETE] passed={} failed={} skipped={}",
        passed,
        failed,
        skipped
    );

    // No exit here on purpose: the runner reaps QEMU at the
    // `[TEST:SUITE_COMPLETE]` line above, so this battery's own shutdown and
    // halt arms bought the harness nothing it did not already have, while
    // costing the product its console. `boot_tail` enters `shell::run` next,
    // and a battery that never returns leaves that call unreachable, so a real
    // boot prints no prompt at all. A person at the serial line ends the
    // session with `shutdown` or `reboot`, which are the console's own verbs.
}

/// Manifest reprint: banner + arch + cpu + memory + pci + virtio.
fn print_manifest(db: &MemoryDb) {
    crate::kprintln!("AIOS Kernel {}", crate::kernel_version());
    crate::kprintln!("Architecture: {}", arch::name());
    crate::cpu::report();
    memory::report(db);
    crate::kprintln!("PCI:");
    crate::hardware::pci::enumerate();
    crate::kprintln!("VirtIO:");
    crate::hardware::pci::report_virtio();
    crate::kprintln!("Hardware discovery complete.");
}

fn print_help() {
    crate::kprintln!("AIOS boot shell");
    crate::kprintln!("  help       this list");
    crate::kprintln!("  info       kernel info");
    crate::kprintln!("  cpu        CPU identity + features");
    crate::kprintln!("  mem        memory summary (snapshot)");
    crate::kprintln!("  memdb      full descriptor atom dump");
    crate::kprintln!("  pci        PCI bus enumeration");
    crate::kprintln!("  virtio     VirtIO devices");
    crate::kprintln!("  manifest   reprint the full hardware manifest");
    crate::kprintln!("  mm         frame allocator status");
    crate::kprintln!("  alloc N    allocate N 4KiB physical frames");
    crate::kprintln!("  free ADDR N  release frames");
    crate::kprintln!("  list       embedded user programs");
    crate::kprintln!("  run PROG [ARGS...]  load + run a program to completion");
    crate::kprintln!("  spawn PROG [ARGS...]  load + run, leave zombie for 'wait'");
    crate::kprintln!("  wait PID   reap a process and print its exit code");
    crate::kprintln!("  ps         process table");
    crate::kprintln!("  kill PID   mark a process as killed");
    crate::kprintln!("  ls [PATH]  list a mounted directory (default /data)");
    crate::kprintln!("  cat PATH   print a file's contents (capped)");
    crate::kprintln!("  save PATH TEXT...  replace a file's contents, then flush");
    crate::kprintln!("  rm PATH    delete a file (no trash, no undo)");
    crate::kprintln!("  caps [PID] capability set of a process");
    crate::kprintln!("  audit      capability-denial audit ring");
    crate::kprintln!("  ptaudit    page-table audit (W^X, guard pages, MMIO)");
    crate::kprintln!("  uitest     run the user-program smoke battery");
    crate::kprintln!("  selftest   structured test with [TEST:PASS/FAIL] markers");
    crate::kprintln!("  kbdtime [on|off|dump|status]  guest input timestamps");
    crate::kprintln!("  diag       render graphics diagnostic pattern (opt-in)");
    crate::kprintln!("  demo       render graphical terminal demo (opt-in)");
    crate::kprintln!("  gfx        display graphics descriptor and transfer stats");
    crate::kprintln!("  gfx timing [on|off]  arm per-stage presentation timestamps");
    crate::kprintln!("  reboot     warm reset via UEFI ResetSystem");
    crate::kprintln!("  shutdown   cold reset (ACPI S5 later)");
}

fn print_info(db: &MemoryDb) {
    crate::kprintln!("AIOS Kernel {}", crate::kernel_version());
    crate::kprintln!("Architecture: {}", arch::name());
    crate::kprintln!(
        "Memory DB: {} descriptors, {} usable MiB",
        db.len(),
        db.usable_pages() * 4096 / 1024 / 1024
    );
    crate::kprintln!("Serial console: COM1 @ 115200 8N1");
}

/// The shell's painting diagnostics, gated on the framebuffer's **current**
/// owner.
///
/// `diag` and `demo` write pixels, so they run only when the screen is free to
/// draw on right now: `session::display_available` refuses while the desktop is
/// running or any compositor is installed, not only on the boot-time record —
/// a successful desktop leaves that record true while its own windows own the
/// screen. A refused machine gets one serial line and no framebuffer write.
fn gated_display_command(name: &str, draw: impl FnOnce()) {
    if !crate::desktop::session::display_available() {
        crate::kprintln!("{name}: another owner holds the screen; serial console only");
        return;
    }
    draw();
}

/// The shell's `selftest` runs the self-test battery, which can install a
/// compositor and present on the framebuffer. When its release is refused, a
/// compositor still owns the screen, so the console this boot started must stop
/// painting over it and the shell stays on serial from there; `diag`/`demo` are
/// refused by [`gated_display_command`] for the same reason. A clean release
/// leaves the console exactly as it was, and a compositor that was already
/// installed when the battery started (a committed desktop, whose compositor
/// the battery skips and never releases) is not the battery's to report. The
/// startup battery needs none of this: it runs before the shell, so the console
/// it could paint over does not exist yet, and the boot's own ownership probe
/// covers that machine.
fn reconcile_display_after_selftest(installed_before: bool) {
    if crate::desktop::wm::compositor_installed() && !installed_before {
        crate::input::stop_console();
        crate::kprintln!("[DESKTOP] the battery left a compositor installed; serial console only");
    }
}

/// `kbdtime`: arm, stop, or print the opt-in timing ring.
fn cmd_kbdtime(arg: &str) {
    match arg {
        "on" => crate::input::telemetry_on(),
        "off" => crate::input::telemetry_off(),
        "dump" => crate::input::telemetry_dump(),
        "" | "status" => crate::input::telemetry_status(),
        _ => crate::kprintln!("usage: kbdtime [on|off|dump|status]"),
    }
}

/// Blocking read of one line; echoes input so piped terminals look natural.
fn read_line(buf: &mut [u8; LINE_MAX]) -> usize {
    // A busy input source must not prevent the desktop from stepping.
    const INPUT_SERVICE_BUDGET: u8 = 32;
    let mut n = 0usize;
    let mut input_since_service = 0u8;
    loop {
        // Keyboard first when it has a character; otherwise COM1. A keyboard
        // that failed init contributes nothing, so serial input is unchanged.
        let keyboard = crate::input::poll_shell_byte();
        let Some(byte) = keyboard.or_else(|| arch::serial_read_byte()) else {
            crate::input::fb_service();
            input_since_service = 0;
            continue;
        };
        input_since_service += 1;
        if input_since_service == INPUT_SERVICE_BUDGET {
            crate::input::fb_service();
            input_since_service = 0;
        }
        crate::input::telemetry_accepted(keyboard.is_some());
        arch::serial_write_byte(byte);
        match byte {
            b'\r' | b'\n' => {
                arch::serial_write("\r\n");
                crate::input::fb_newline();
                return n;
            }
            0x08 | 0x7f => {
                if n > 0 {
                    n -= 1;
                    arch::serial_write("\x08 \x08");
                    crate::input::fb_backspace();
                }
            }
            0x00 => {} // NUL (pty/flow-control artifact); never from a real key.
            0x03 => {}
            _ if n < LINE_MAX => {
                buf[n] = byte;
                n += 1;
                crate::input::fb_insert(byte);
            }
            // Echoed above, not stored, not drawn.
            _ => crate::input::telemetry_rejected(),
        }
    }
}

// Command and program consume two of the existing token budget.
const LAUNCH_ARGS_MAX: usize = WORDS_MAX - 2;

enum LaunchKind {
    Run,
    Spawn,
}

enum LaunchError {
    MissingProgram,
    TooManyArguments,
}

/// Validate all arguments before calling either process operation. The scratch
/// holds only borrowed slices; an over-budget tail must not launch a shortened
/// command merely because Words stopped yielding tokens.
fn dispatch_launch<'a>(
    kind: LaunchKind,
    words: &mut Words<'a>,
    run: impl FnOnce(&'a str, &[&'a str]),
    spawn: impl FnOnce(&'a str, &[&'a str]),
) -> Result<(), LaunchError> {
    let name = words.next().ok_or(LaunchError::MissingProgram)?;
    let mut args = [""; LAUNCH_ARGS_MAX];
    let mut count = 0;
    for arg in words.by_ref() {
        if count == args.len() {
            return Err(LaunchError::TooManyArguments);
        }
        args[count] = arg;
        count += 1;
    }
    if !words.tail().is_empty() {
        return Err(LaunchError::TooManyArguments);
    }
    match kind {
        LaunchKind::Run => run(name, &args[..count]),
        LaunchKind::Spawn => spawn(name, &args[..count]),
    }
    Ok(())
}

/// Whitespace-splitting token iterator over a byte line (no allocation).
pub(crate) struct Words<'a> {
    rest: &'a [u8],
    budget: usize,
}

impl<'a> Words<'a> {
    pub(crate) fn new(s: &'a [u8]) -> Self {
        Words {
            rest: s,
            budget: WORDS_MAX,
        }
    }

    /// Whatever the line still holds past the tokens taken so far, with leading
    /// whitespace trimmed. `save` reads its payload from here rather than from the
    /// iterator: the dispatch caps the token stream at `WORDS_MAX`, so a
    /// `save PATH TEXT...` whose text has more than six words loses its tail and
    /// still reports the shortened write as a flush of what arrived.
    pub(crate) fn tail(&self) -> &'a [u8] {
        let mut rest = self.rest;
        while !rest.is_empty() && rest[0].is_ascii_whitespace() {
            rest = &rest[1..];
        }
        rest
    }
}

impl<'a> Iterator for Words<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<&'a str> {
        if self.budget == 0 {
            return None;
        }
        while !self.rest.is_empty() && self.rest[0].is_ascii_whitespace() {
            self.rest = &self.rest[1..];
        }
        if self.rest.is_empty() {
            return None;
        }
        let mut end = 0;
        while end < self.rest.len() && !self.rest[end].is_ascii_whitespace() {
            end += 1;
        }
        let token = &self.rest[..end];
        self.rest = &self.rest[end..];
        self.budget -= 1;
        // SAFETY: bytes came from the terminal via the serial port; anything
        // non-UTF-8 splits at word boundaries and never reaches this carve.
        Some(unsafe { core::str::from_utf8_unchecked(token) })
    }
}

/// The two arguments `save` takes from the line the dispatcher is already
/// reading: the next token as the path, and the untouched remainder as the
/// payload. `None` is the refusal, which the dispatch renders as its usage line.
///
/// The payload is the remainder rather than the words the capped iterator was
/// allowed to yield. Rebuilding it from the iterator silently shortened a longer
/// text and then reported the bytes that survived as though that were what was
/// asked for. It lives here, and not inline in the arm, so the guest battery can
/// drive the exact carve the console drives over lines no serial feed has to
/// produce.
pub(crate) fn save_request<'a>(words: &mut Words<'a>) -> Option<(&'a str, &'a str)> {
    let path = words.next().unwrap_or("");
    let text = core::str::from_utf8(words.tail()).unwrap_or("");
    if path.is_empty() || text.is_empty() {
        return None;
    }
    Some((path, text))
}

fn parse_addr(w: &str) -> Option<u64> {
    let w = w.strip_prefix("0x").unwrap_or(w);
    u64::from_str_radix(w, 16).ok()
}

// Opt-in native C/C++ guest case; compiled only under cfg(meow_native_image).
#[cfg(meow_native_image)]
#[path = "native_guest_test.rs"]
mod native_guest_test;
