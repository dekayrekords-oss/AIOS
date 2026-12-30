//! AIOS build orchestrator and test harness.
//!
//! Subcommands:
//!   build        Build user programs, kernel, and disk image
//!   qemu         Launch QEMU with configurable parameters
//!   test         Run automated tests with serial marker parsing
//!   stress-boot  Repeated boot/soak testing with failure tracking
//!   soak1        The one-vCPU soak: the same loop, pinned to a single CPU
//!   smp-matrix   Run the test suite across CPU-count configurations
//!   host-test    Run every host suite, each gated on having run something
//!   cleanup      Report (and optionally reap) leftover runs / QEMU processes

mod acceptance;
#[cfg(test)]
mod audit_tests;
mod build;
mod coverage;
mod elf_tests;
mod exfat_fixture;
mod fatfs_fixture;
mod fatfs_inspect;
mod fatfs_shelf;
mod host_test;
mod interrupted_write;
mod lock;
mod machine;
mod metadata;
mod persist;
mod process;
mod progress;
mod protocol;
mod provenance;
mod qemu;
mod refcheck;
mod run;
mod runner;
mod smp_matrix;
mod soak;
#[cfg(test)]
mod source_guards;
mod stress;
mod timeout;
mod twoboot;

// Host tests for the M2-3 streaming ABI helpers, compiled in from
// `kernel/src/file_stream.rs` through `#[path]`. Only the tests use them
// here, so the module is not built into the xtask binary.
#[cfg(test)]
mod file_stream_tests;
#[cfg(test)]
mod fpu_model_tests;
#[cfg(test)]
mod nx_policy_tests;
#[cfg(test)]
mod boot_interrupt_tests;
#[cfg(test)]
mod graphics_tests;

// The desktop's look and session content (DESKTOP-3/6): the kernel's pure
// modules compiled in through `#[path]`, their host tests, and the preview
// that renders a whole frame to a PNG without a guest.
mod desktop_preview;
// A minimal PNG writer and PPM reader, for the preview and for the QEMU
// screendump a desktop smoke run leaves behind.
mod png;
#[cfg(test)]
mod desktop_tests;
// Production i8042 text for the aux-ring drop, arm_shell discard exits, and
// the not-ready poll/drain returns. Port asm stays out of this crate.
#[cfg(test)]
mod i8042_fail_host;
#[cfg(test)]
mod assistant_tests;
#[cfg(test)]
mod llm_bridge_tests;
// Host tests for the assistant transport's pure start-attempt policy
// (`kernel/src/desktop/llm_start_gate.rs`).
#[cfg(test)]
mod llm_start_gate_tests;
// The boot mode a machine asks for (DESKTOP-boot): the kernel's fw_cfg reader
// compiled in through `#[path]` and driven against a fake port.
#[cfg(test)]
mod bootcfg_tests;
// Host tests for the kernel's pure scheduler rules (runqueue discipline, slice
// accounting, state transitions, preemption guards). `sched_model.rs` has no
// `crate::` dependencies and no allocator, so it compiles into this host crate
// and the tests cover the same arithmetic the kernel runs.
#[cfg(test)]
mod sched_model_tests;
#[cfg(test)]
mod thread_tree_guards;
#[cfg(test)]
mod primes_report_tests;
mod shootdown_tests;
mod storage_validate_tests;
#[cfg(test)]
mod boot_storage_probe_tests;

// Host tests for the FAT32 failed-write contract: what a handle, the medium,
// and a retry each do when the size publication at the end of
// `FatFilesystem::write` fails after the data write has already run. Uses the
// project's own `aios-fatfs` over a fault-injecting block device, so the
// ordering under test is the real one.
#[cfg(test)]
mod fatfs_write_contract_tests;

// Host tests for the DMA frame-pool lifecycle state machine. `dma_state.rs`
// has no `crate::` dependencies, so it compiles into this host crate and the
// tests exercise the same ownership rules the kernel's `DmaPool` enforces.
#[cfg(test)]
mod dma_state_tests;

// Host tests for the composed production I/O flow (A2): the real
// `BlockIoSession` over a scripted transport plus the real pool lifecycle
// machine, driven in the exact sequence adapter.rs implements. Mixed async
// I/O, out-of-order completions, stash delivery, exhaustion/backpressure,
// timeout/cancel/reset recovery and RO refusal are exercised here; the
// adapter itself needs MMIO and is proven by the QEMU storage smoke.
#[cfg(test)]
mod adapter_flow_tests;

// Host tests for the lock discipline that spans the handle-slot table and the
// device barrier (M2). `kernel/src/fileio.rs` cannot compile here, so this
// models exactly two things -- the slot table and where the collection lock
// is released -- while the device half is the real `BlockIoSession`. It
// enumerates *every* schedulable interleaving of a `write` and a concurrent
// `close` on one slot and checks the invariant on each, under the discipline
// the kernel uses and under the naive narrowing, which is the negative
// control. See docs/WORKBUDDY_STORAGE_CONCURRENCY_20260930.md.
#[cfg(test)]
mod storage_order_tests;

// session.rs does `use crate::BlockError;` — compiled into this crate the
// root is here, so re-export the real type from the included module tree.
#[cfg(test)]
pub use adapter_flow_tests::BlockError;
// ...and the same for the sync contract: `storage/block/src/session.rs` uses
// `crate::SyncError`, and the block crate's own `session/tests.rs` uses
// `crate::SyncBehaviour`. Compiled in here, both roots are this file.
#[cfg(test)]
pub use adapter_flow_tests::SyncBehaviour;
#[cfg(test)]
pub use adapter_flow_tests::SyncError;
// desktop/session.rs and assistant_window.rs name kernel services as `crate::`.
// Compiled into this crate, that root is here. The rollback fixture is a
// separate crate and does not see these.
#[cfg(test)]
#[path = "desktop_host.rs"]
mod desktop_host;
#[cfg(test)]
pub use desktop_host::{arch, graphics, input, mm, proc};
// session.rs (and the block lib generally) uses `alloc::` paths, and so does
// the window manager the desktop preview compiles in (`desktop_preview::wm`),
// which is built into the binary as well as into the tests.
extern crate alloc;

// Host tests for the lock diagnostics (Gate 5C). `kernel/src/sync_diag.rs`
// has no `crate::` dependencies and no allocator, so it compiles into this
// host crate and the tests cover the same owner tracking, recursion checks,
// lock-order table and serial markers the kernel binary carries.
#[cfg(test)]
mod sync_diag_tests;

// Adversarial cross-CPU tests for the port reclamation state machine.
// `kernel/src/ipc_lifetime.rs` is written with no `crate::` dependencies, no
// allocator and no locks, so this exact file compiles into the host crate and
// the tests drive the same decision code the kernel binary carries — from real
// threads, with barriers placed at named points in the state machine.
#[cfg(test)]
mod ipc_lifetime_tests;

// Host tests for the desktop terminal's place in the lock hierarchy.
// `kernel/src/desktop/vt_policy.rs` has no `crate::` dependencies, so it
// compiles in here and the tests check its declared rank against the *real*
// `sync_diag::LOCK_CLASSES` table — including a negative control that the
// order checker rejects the inversions the rank forbids. The rank is not yet
// registered, and one test is a tripwire that fires when it is.
#[cfg(test)]
mod vt_lock_tests;

// Host tests for Stage 1 user shared memory rules (`kernel/src/mm/shm_model.rs`).
#[cfg(test)]
#[path = "../../kernel/src/mm/shm_model.rs"]
mod shm_model;

#[cfg(test)]
mod shm_tests;

#[cfg(test)]
mod shm_alloc_tests;

// Host tests for the GPU-6 device ledger and pinned/device quotas.
#[cfg(test)]
mod gpu_tests;

// Host tests for Stage 2 wait/wake data structures & races (`kernel/src/waitq_model.rs`).
#[cfg(test)]
mod waitq_tests;
#[cfg(test)]
mod svcmgr_tests;

// Host tests for PCI config word-merge and RW1C Command/Status masking
// (`kernel/src/hardware/pci_config.rs`).
#[cfg(test)]
mod pci_config_tests;

use std::env;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();

    let result = match args.first().map(String::as_str) {
        Some("build") => cmd_build(&args[1..]),
        Some("qemu") => cmd_qemu(&args[1..]),
        Some("test") => cmd_test(&args[1..]),
        Some("log-verdict") => cmd_log_verdict(&args[1..]),
        Some("m1-check") => cmd_m1_check(&args[1..]),
        Some("m2-check") => cmd_m2_check(&args[1..]),
        Some("m3-check") => cmd_m3_check(&args[1..]),
        Some("stress-boot") => cmd_stress_boot(&args[1..]),
        Some("soak1") => cmd_soak1(&args[1..]),
        Some("soak") => cmd_soak(&args[1..]),
        Some("persist-contract") => cmd_persist_contract(&args[1..]),
        Some("smp-matrix") => cmd_smp_matrix(&args[1..]),
        Some("two-boot") => cmd_two_boot(&args[1..]),
        Some("acceptance") => cmd_acceptance(&args[1..]),
        Some("interrupted-write") => cmd_interrupted_write(&args[1..]),
        Some("host-test") => cmd_host_test(&args[1..]),
        Some("desktop-preview") => cmd_desktop_preview(&args[1..]),
        Some("ppm-to-png") => cmd_ppm_to_png(&args[1..]),
        Some("preflight") => cmd_preflight(&args[1..]),
        Some("ref-move") => cmd_ref_move(&args[1..]),
        Some("cleanup") => cmd_cleanup(&args[1..]),
        Some("writable-fixture") => cmd_writable_fixture(&args[1..]),
        Some("hold-slots") => cmd_hold_slots(&args[1..]),
        // A request for usage is not an unknown subcommand: it prints the
        // usage and succeeds, so `cargo xtask --help` can be the left side of
        // a pipeline instead of a red exit 1.
        Some("help") | Some("--help") | Some("-h") => {
            print_usage();
            Ok(())
        }
        Some(other) => {
            eprintln!("unknown subcommand: {other}");
            print_usage();
            Err("unknown subcommand".into())
        }
        None => {
            print_usage();
            Ok(())
        }
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Write the harness's pristine writable FAT volume to a path.
///
/// Every `fatfs_rw` run regenerates that volume in place: `qemu.rs` writes
/// `fatfs_fixture::build_empty_writable()` into its own run directory before the
/// boot, so the pristine bytes exist only transiently and no subcommand emitted
/// them. A caller that needs a writable device *with free space* could then only
/// start from a retained post-boot volume — and the battery's own disk-full
/// probes leave that at capacity, which is what made a second boot refuse a
/// `create`. This calls the same function the boot path calls, so what lands on
/// disk is the supported fixture rather than a reconstruction of it, and it
/// refuses to overwrite anything.
fn cmd_writable_fixture(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut out: Option<std::path::PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--out" => {
                i += 1;
                out = Some(std::path::PathBuf::from(
                    args.get(i).ok_or("--out needs a path")?,
                ));
            }
            other => {
                return Err(format!("writable-fixture: unexpected argument {other}").into());
            }
        }
        i += 1;
    }

    let path = out.ok_or("writable-fixture: --out PATH is required")?;
    if path.exists() {
        return Err(format!("writable-fixture: refusing to overwrite {}", path.display()).into());
    }

    let bytes = fatfs_fixture::build_empty_writable();
    std::fs::write(&path, &bytes)?;
    println!(
        "writable-fixture: {} bytes, sha256 {}, written to {}",
        bytes.len(),
        provenance::sha256_hex(&bytes),
        path.display()
    );
    Ok(())
}

fn print_usage() {
    eprintln!("Usage: cargo xtask <COMMAND>");
    eprintln!();
    eprintln!("Commands:");
    eprintln!("  build              Build user programs, kernel, and disk image");
    eprintln!("  qemu               Launch QEMU");
    eprintln!("  test               Run automated tests");
    eprintln!(
        "  log-verdict        Re-apply the current success contract to a retained serial log"
    );
    eprintln!(
        "  m1-check           Validate M1 jitter/safety thresholds on a serial log (--hw for Tier 3A)"
    );
    eprintln!(
        "  m2-check           Validate M2 coexistence on a serial log, or boot once (--smp N, --hw)"
    );
    eprintln!(
        "  m3-check           Validate M3 gates on a serial log, or boot once (--smp N, --hw, --soak MINUTES)"
    );
    eprintln!("  stress-boot        Repeated boot/soak testing");
    eprintln!("  soak1              One-vCPU boot/teardown soak (pinned, CI-sized)");
    eprintln!("  soak               Bounded full-suite soak with guest resource summary");
    eprintln!("  persist-contract   Certify a two-boot persistence handoff from raw serial logs");
    eprintln!("  smp-matrix         Run the suite across CPU-count configurations");
    eprintln!(
        "  two-boot           Two-boot handoff: writer run -> preserved shelf -> verifier boot"
    );
    eprintln!("  acceptance         One-entry C6 acceptance gate (build -> host -> profiles -> persistence -> soak -> fold)");
    eprintln!("  interrupted-write  Interrupted-write experiment: kill own QEMU mid-slow-write, preserve, host-inspect, recovery boot (requires the merged RW-FAT harness)");
    eprintln!("  host-test          Run all host suites (each fails if <N tests ran)");
    eprintln!("  desktop-preview    Render the desktop look to a PNG (--out PATH [--format bgr|rgb])");
    eprintln!("  ppm-to-png         Convert a QEMU screendump to PNG (--in PPM --out PNG)");
    eprintln!("  preflight          Integrity preflight: classify every registered worktree");
    eprintln!("  ref-move           Guarded branch advance for maintenance (never touches files)");
    eprintln!("  cleanup            Report leftover runs / orphaned QEMU processes");
    eprintln!(
        "  writable-fixture   Write the harness's pristine writable FAT volume to --out PATH"
    );
    eprintln!("  hold-slots         Hold N guest slots for SECS seconds (test helper)");
    eprintln!("  help               Print this message and exit 0 (--help, -h)");
    eprintln!();
    eprintln!("QEMU options:");
    eprintln!("  --smp N            Number of CPUs (default: 1)");
    eprintln!("  --memory MB        Memory in megabytes (default: 2048)");
    eprintln!("  --machine NAME     Machine profile from tests/machines/");
    eprintln!("  --vfio BDF         Append -device vfio-pci,host=BDF (hardware-gated)");
    eprintln!("  --serial-log PATH  Write the guest's serial output to PATH (qemu; required with --screendump)");
    eprintln!("  --accel tcg|kvm    Accelerator (default: tcg; kvm needs a Linux host");
    eprintln!("                     with /dev/kvm and boots -cpu host)");
    eprintln!();
    eprintln!("Test options:");
    eprintln!("  [FILTER]           Test filter: ring3, syscall, smp, memory");
    eprintln!("  --machine NAME     Machine profile");
    eprintln!("  --smp N            Number of CPUs (default: 1)");
    eprintln!("  --memory MB        Memory in megabytes");
    eprintln!("  --vfio BDF         Append -device vfio-pci,host=BDF (hardware-gated)");
    eprintln!("  --serial-log PATH  Write the guest's serial output to PATH (qemu; required with --screendump)");
    eprintln!("  --accel tcg|kvm    Accelerator (default: tcg, or $AIOS_ACCEL)");
    eprintln!("  --keep-artifacts   Preserve the serial log of a passing run");
    eprintln!("  --timeout SECS     Pin the total budget (default: derived, see below)");
    eprintln!();
    eprintln!("Stress-boot options:");
    eprintln!("  --count N          Number of boot iterations (default: 10)");
    eprintln!("  --smp N            Number of CPUs");
    eprintln!();
    eprintln!("Soak1 options (one vCPU pinned; --smp and --machine error out):");
    eprintln!("  --count N          Number of boot iterations (default: 10)");
    eprintln!("  --memory MB        Memory in megabytes");
    eprintln!("  --timeout SECS     Budget per boot (default: 15, or $AIOS_QEMU_TIMEOUT)");
    eprintln!();
    eprintln!("Soak options:");
    eprintln!("  --iterations N     Boot iterations (default: 3, must be >= 1)");
    eprintln!("  --machine NAME     Machine profile");
    eprintln!("  --smp N            Number of CPUs");
    eprintln!("  --memory MB        Memory in megabytes");
    eprintln!("  --timeout SECS     Budget per boot");
    eprintln!("  --keep-artifacts   Preserve the serial log of a passing run");
    eprintln!("  --compare PATH     Baseline report to compare this run against");
    eprintln!("  --write-baseline PATH");
    eprintln!("                     Write this run out as a baseline report");
    eprintln!();
    eprintln!("SMP matrix options:");
    eprintln!("  --fail-fast        Stop the matrix on the first failing config");
    eprintln!("  --timeout SECS     Per-configuration budget (default: 120)");
    eprintln!();
    eprintln!("Persist-contract options:");
    eprintln!("  --writer-log PATH          Serial log of the writer boot (required)");
    eprintln!("  --verifier-log PATH        Serial log of the verifier boot (required)");
    eprintln!("  --writer-fixture-sha256 H  sha256 of the writer's scratch-fatfs-rw.img");
    eprintln!("  --verifier-fixture-sha256 H  sha256 of the reuse image (default: writer's)");
    eprintln!("  --writer-no-provenance     Mark the writer's executed artifacts uncertified");
    eprintln!("  --verifier-no-provenance   Mark the verifier's executed artifacts uncertified");
    eprintln!("  --guest-profile NAME       Profile these guest totals belong to (default pc)");
    eprintln!("  --host-passed/--host-failed/--host-skipped N  Host suite totals");
    eprintln!("  --interrupted-writer-log P Serial log of an interrupted writer run");
    eprintln!("  --interrupted-file PATH    The file being written at interruption");
    eprintln!("  --soak-report PATH         Soak report artifact to fold into the manifest");
    eprintln!(
        "  --manifest PATH            Manifest output (default target/checkpoint6-manifest.txt)"
    );
    eprintln!();
    eprintln!("Two-boot options:");
    eprintln!("  --machine NAME     Machine profile (the writer and the verifier");
    eprintln!("                     boot the same one, against the same image)");
    eprintln!("  --smp N            Number of CPUs");
    eprintln!("  --memory MB        Memory in megabytes");
    eprintln!("  --timeout SECS     Budget per boot");
    eprintln!("  --keep-artifacts   Preserve the serial log of a passing run");
    eprintln!();
    eprintln!("Acceptance options:");
    eprintln!("  --profiles LIST    Comma-separated guest profiles to run the suite");
    eprintln!("                     stage over (default: smp1,smp2,smp4,smp8,virtio,fatfs).");
    eprintln!("                     The persistence stage always uses fatfs_rw.");
    eprintln!("  --host-filter STR  Repeatable; each value filters the host stage");
    eprintln!("  --soak-iterations N");
    eprintln!("                     Boots in the soak stage (default: 3)");
    eprintln!("  --soak-machine NAME");
    eprintln!("                     Profile for the soak stage (default: the");
    eprintln!("                     single-CPU base machine of the soak runner)");
    eprintln!();
    eprintln!("Interrupted-write options:");
    eprintln!("  --outdir PATH, -o  Where the image, logs and recovery report go");
    eprintln!("                     (default: aios-interrupted-write under $TMPDIR)");
    eprintln!("  --kill-after N     Kill the writer after N slow-write iterations");
    eprintln!("                     (default: 2, accepted range 1..=39)");
    eprintln!();
    eprintln!("Preflight options:");
    eprintln!("  --json             Also print the worktree classification as JSON");
    eprintln!();
    eprintln!("Ref-move options:");
    eprintln!("  --allow-after-detach");
    eprintln!("                     Move even when a linked worktree has the branch");
    eprintln!("                     checked out, by detaching that worktree first");
    eprintln!("                     (files and index untouched, pre-move heads printed)");
    eprintln!();
    eprintln!("Host-test options:");
    eprintln!("  --min N            Require at least N passing tests (default: 1)");
    eprintln!("  [ARGS]             Extra arguments forwarded to `cargo test`");
    eprintln!();
    eprintln!("Cleanup options:");
    eprintln!("  --kill             Terminate QEMU processes of leftover runs");
    eprintln!("  --release-lock     Remove a stuck QEMU lock directory (see Concurrency)");
    eprintln!();
    eprintln!("Environment:");
    eprintln!("  QEMU              Path to qemu-system-x86_64");
    eprintln!("  QEMU_FALLBACK     Fallback path to qemu-system-x86_64");
    eprintln!("  QEMU_BIOS_DIR     QEMU data directory (the one holding pc-bios)");
    eprintln!("  OVMF_DIR          Directory holding code.fd and vars.fd");
    eprintln!("  AIOS_TOOLS        Root of the local tool checkout (default ~/aios-tools)");
    eprintln!("  QEMU_SMP/AIOS_SMP Number of vCPUs for `test`/`stress-boot` (flag overrides)");
    eprintln!("  AIOS_ACCEL        Accelerator for every run: tcg (default) or kvm (flag");
    eprintln!("                     overrides; kvm needs a Linux host with /dev/kvm)");
    eprintln!("  AIOS_KVM_CPU       CPU model for a kvm run (default: host)");
    eprintln!("  AIOS_QEMU_TIMEOUT Pin the total wall-clock budget (seconds) for a run");
    eprintln!("  AIOS_TEST_ALLOWANCE_SECS  Seconds of budget per test (default 4)");
    eprintln!("  AIOS_BOOT_ALLOWANCE_SECS  Seconds of budget for boot (default 40)");
    eprintln!("  AIOS_EXPECTED_TESTS       Test count the budget is sized for (default 64)");
    eprintln!("  AIOS_INACTIVITY_SECS      Pin the inactivity budget (silence = hung)");
    eprintln!("  AIOS_QEMU_LOCK    Override the QEMU mutual-exclusion lock directory");
    eprintln!("  AIOS_QEMU_LOCK_TIMEOUT  Max seconds to wait for the QEMU lock (default 1800)");
}

/// Which machine settings were explicitly provided on the command line.
///
/// Used so environment defaults (CPU count, timeout) only fill in values the
/// operator did not already pin with a flag — see [`apply_env_defaults`].
#[derive(Default)]
struct MachineOverrides {
    smp: Option<u32>,
    memory: Option<u32>,
    machine: Option<String>,
    /// Set when `--accel` pinned the accelerator, so `AIOS_ACCEL` cannot
    /// override an explicit choice.
    accel: Option<qemu::Accel>,
}

/// Apply `--machine`/`--smp`/`--memory` to a config, recording which were set.
fn apply_machine_args(
    config: &mut qemu::QemuConfig,
    args: &[String],
) -> Result<MachineOverrides, Box<dyn std::error::Error>> {
    let mut over = MachineOverrides::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--machine" => {
                i += 1;
                let name = args.get(i).ok_or("--machine requires a name")?;
                let profile = machine::load_profile(name)?;
                config.apply_profile(&profile);
                over.machine = Some(name.clone());
            }
            "--smp" => {
                i += 1;
                let value = args.get(i).ok_or("--smp requires a count")?;
                let cpus: u32 = value.parse()?;
                config.cpus = cpus;
                over.smp = Some(cpus);
            }
            "--memory" => {
                i += 1;
                let value = args.get(i).ok_or("--memory requires a size")?;
                let mb: u32 = value.parse()?;
                config.memory_mb = mb;
                over.memory = Some(mb);
            }
            "--vfio" => {
                i += 1;
                let bdf = args.get(i).ok_or("--vfio requires a PCI BDF")?;
                config.vfio_bdf = Some(bdf.clone());
            }
            // `qemu` is the interactive command, so it leaves the guest's serial
            // on stdio unless told otherwise. That is unusable together with
            // `--screendump`, whose monitor is also stdio: QEMU refuses two
            // character devices on stdio. A caller that wants both names a file.
            "--serial-log" => {
                i += 1;
                let path = args.get(i).ok_or("--serial-log requires a file path")?;
                config.serial_log = Some(std::path::PathBuf::from(path));
            }
            "--accel" => {
                i += 1;
                let value = args.get(i).ok_or("--accel requires a name (tcg or kvm)")?;
                let accel = qemu::Accel::parse(value)?;
                config.set_accel(accel);
                over.accel = Some(accel);
            }
            "--gui" => {
                config.display = qemu::DisplayMode::Cocoa;
            }
            "--display" => {
                i += 1;
                let mode = args
                    .get(i)
                    .ok_or("--display requires a mode (cocoa, none)")?;
                match mode.as_str() {
                    "cocoa" | "gui" => config.display = qemu::DisplayMode::Cocoa,
                    "none" | "headless" => config.display = qemu::DisplayMode::Headless,
                    other => return Err(format!("unsupported display mode: {other}").into()),
                }
            }
            "--screendump" => {
                i += 1;
                let path = args.get(i).ok_or("--screendump requires a file path")?;
                config.display = qemu::DisplayMode::Screendump(std::path::PathBuf::from(path));
            }
            _ => {}
        }
        i += 1;
    }
    Ok(over)
}

/// Apply environment defaults for settings the command line did not override.
///
/// * `QEMU_SMP` / `AIOS_SMP`           -> default vCPU count
/// * `AIOS_QEMU_TIMEOUT` / `QEMU_TIMEOUT` -> default wall-clock budget
/// * `AIOS_ACCEL`                      -> accelerator (`tcg` unless set)
///
/// CI sets `AIOS_QEMU_TIMEOUT` precisely so a slow TCG runner gets a longer
/// budget without editing the command line; this is what makes that variable
/// meaningful.
///
/// An unparseable `AIOS_ACCEL` is an error rather than a fallback: a typo must
/// not quietly produce an emulated run that is recorded as a KVM one.
fn apply_env_defaults(
    config: &mut qemu::QemuConfig,
    over: &MachineOverrides,
) -> Result<(), Box<dyn std::error::Error>> {
    if over.smp.is_none() {
        for var in ["QEMU_SMP", "AIOS_SMP"] {
            if let Ok(value) = std::env::var(var) {
                if let Ok(cpus) = value.trim().parse::<u32>() {
                    if cpus > 0 {
                        config.cpus = cpus;
                        break;
                    }
                }
            }
        }
    }
    if config.timeout_secs.is_none() {
        for var in ["AIOS_QEMU_TIMEOUT", "QEMU_TIMEOUT"] {
            if let Ok(value) = std::env::var(var) {
                if let Ok(secs) = value.trim().parse::<u64>() {
                    config.timeout_secs = Some(secs);
                    break;
                }
            }
        }
    }
    if over.accel.is_none() {
        config.set_accel(qemu::Accel::from_env()?);
    }
    Ok(())
}

/// Refuse an accelerator this host cannot provide, before spending a build.
///
/// [`qemu::launch_qemu`] checks again — it is the choke point every run passes
/// through — but this one means `test` fails in a second instead of after a
/// full kernel build.
fn preflight_accel(config: &qemu::QemuConfig) -> Result<(), Box<dyn std::error::Error>> {
    if config.accel == qemu::Accel::Kvm {
        qemu::kvm_host_available()?;
    }
    Ok(())
}

/// Take the QEMU lock for the lifetime of a whole command.
///
/// The lock used to cover only the QEMU spawn, but the build and the
/// run-environment preparation that precede it are heavy I/O, and a guest that
/// boots while a second suite is doing that work stalls in the firmware with
/// the same `BdsDxe` signature as two concurrent guests. Holding the lock from
/// before the build until the command returns closes that window.
///
/// Nested acquires inside the command ([`qemu::launch_qemu`]) are re-entrant
/// for the owning thread, so this does not deadlock — see [`lock::QemuLock`].
/// Pin a configuration to a single vCPU for the `soak1` command.
///
/// Setting `over.smp` is the load-bearing half: [`apply_env_defaults`] only
/// fills in `AIOS_SMP`/`QEMU_SMP` for counts the command line did *not* pin, so
/// recording the pin here is what stops a machine with `AIOS_SMP=8` in its
/// environment from silently turning the one-vCPU soak into an 8-vCPU one — the
/// whole point of the command is that its width does not depend on the caller.
fn pin_soak1(config: &mut qemu::QemuConfig, over: &mut MachineOverrides) {
    config.cpus = 1;
    over.smp = Some(1);
}

/// Hold `count` guest slots for `secs` seconds, then exit. Used by the
/// host test for the slot cap to occupy slots from a separate process.
fn cmd_hold_slots(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let dir = std::path::PathBuf::from(args.first().ok_or("dir required")?);
    let count: usize = args.get(1).ok_or("count required")?.parse()?;
    let secs: u64 = args.get(2).ok_or("secs required")?.parse()?;
    let slot = lock::GuestSlot::acquire_at(&dir, count, count, secs + 5)?;
    // Hold for secs.
    std::thread::sleep(std::time::Duration::from_secs(secs));
    drop(slot);
    Ok(())
}

fn qemu_lock_for_command() -> Result<lock::QemuLock, Box<dyn std::error::Error>> {
    lock::QemuLock::acquire()
        .map_err(|e| -> Box<dyn std::error::Error> { format!("QEMU lock: {e}").into() })
}

/// Acquire guest slots for a command. `slots` is 1 normally, 2 for --smp 8.
fn guest_slot_for_command(slots: usize) -> Result<lock::GuestSlot, Box<dyn std::error::Error>> {
    lock::GuestSlot::acquire(slots)
        .map_err(|e| -> Box<dyn std::error::Error> { format!("guest slot: {e}").into() })
}

fn cmd_build(_args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    println!("=== AIOS Build ===");
    build::build_all()?;
    println!("Build complete.");
    Ok(())
}

fn cmd_qemu(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut config = qemu::QemuConfig::default();
    let over = apply_machine_args(&mut config, args)?;
    apply_env_defaults(&mut config, &over)?;
    preflight_accel(&config)?;

    let slots = if config.cpus >= 8 { 2 } else { 1 };
    let _slot = guest_slot_for_command(slots)?;
    build::build_all()?;
    let run_env = qemu::RunEnv::prepare(&config)?;
    let mut vm = qemu::launch_qemu(&config, &run_env)?;
    let status = vm.wait()?;
    if !status.success() {
        return Err(format!("QEMU exited with non-zero status: {status}").into());
    }
    Ok(())
}

fn cmd_test(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut config = qemu::QemuConfig::default();
    let mut filter: Option<String> = None;
    let mut keep_artifacts = false;
    // Tracks whether `--smp` was given, so an environment default only fills in
    // the count when the operator did not already pin it.
    let mut smp_overridden = false;
    // Same for `--accel` versus `AIOS_ACCEL`.
    let mut accel_overridden = false;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "--machine" => {
                i += 1;
                let name = args.get(i).ok_or("--machine requires a name")?;
                let profile = machine::load_profile(name)?;
                config.apply_profile(&profile);
            }
            "--smp" => {
                i += 1;
                let value = args.get(i).ok_or("--smp requires a count")?;
                config.cpus = value.parse()?;
                smp_overridden = true;
            }
            "--memory" => {
                i += 1;
                let value = args.get(i).ok_or("--memory requires a size")?;
                config.memory_mb = value.parse()?;
            }
            "--vfio" => {
                i += 1;
                let bdf = args.get(i).ok_or("--vfio requires a PCI BDF")?;
                config.vfio_bdf = Some(bdf.clone());
            }
            // `qemu` is the interactive command, so it leaves the guest's serial
            // on stdio unless told otherwise. That is unusable together with
            // `--screendump`, whose monitor is also stdio: QEMU refuses two
            // character devices on stdio. A caller that wants both names a file.
            "--serial-log" => {
                i += 1;
                let path = args.get(i).ok_or("--serial-log requires a file path")?;
                config.serial_log = Some(std::path::PathBuf::from(path));
            }
            "--accel" => {
                i += 1;
                let value = args.get(i).ok_or("--accel requires a name (tcg or kvm)")?;
                let accel = qemu::Accel::parse(value)?;
                config.set_accel(accel);
                accel_overridden = true;
            }
            "--keep-artifacts" => {
                keep_artifacts = true;
            }
            "--gui" => {
                config.display = qemu::DisplayMode::Cocoa;
            }
            "--display" => {
                i += 1;
                let mode = args
                    .get(i)
                    .ok_or("--display requires a mode (cocoa, none)")?;
                match mode.as_str() {
                    "cocoa" | "gui" => config.display = qemu::DisplayMode::Cocoa,
                    "none" | "headless" => config.display = qemu::DisplayMode::Headless,
                    other => return Err(format!("unsupported display mode: {other}").into()),
                }
            }
            "--screendump" => {
                i += 1;
                let path = args.get(i).ok_or("--screendump requires a file path")?;
                config.display = qemu::DisplayMode::Screendump(std::path::PathBuf::from(path));
            }
            "--timeout" => {
                i += 1;
                let value = args
                    .get(i)
                    .ok_or("--timeout requires a number of seconds")?;
                config.timeout_secs = Some(value.parse()?);
            }
            other if !other.starts_with("--") => {
                filter = Some(other.to_string());
            }
            other => {
                return Err(format!("unknown test option: {other}").into());
            }
        }
        i += 1;
    }

    // Environment defaults fill in anything the command line left implicit
    // (CPU count from `QEMU_SMP`/`AIOS_SMP`, timeout from `AIOS_QEMU_TIMEOUT`,
    // accelerator from `AIOS_ACCEL`).
    let over = MachineOverrides {
        smp: if smp_overridden {
            Some(config.cpus)
        } else {
            None
        },
        accel: if accel_overridden {
            Some(config.accel)
        } else {
            None
        },
        ..Default::default()
    };
    apply_env_defaults(&mut config, &over)?;
    preflight_accel(&config)?;

    println!("=== AIOS Test Suite ===");
    if let Some(ref f) = filter {
        println!("Filter: {f}");
    }
    println!(
        "Configuration: {} CPU(s), {} MB, machine={}, budget={}",
        config.cpus,
        config.memory_mb,
        config.machine,
        config.budget().describe()
    );
    println!("Provenance: {}", metadata::git_state().describe());
    println!();

    let slots = if config.cpus >= 8 { 2 } else { 1 };
    let _slot = guest_slot_for_command(slots)?;
    build::build_all()?;

    let report = runner::run_tests(&config, filter.as_deref(), keep_artifacts)?;
    runner::print_report(&report);

    let iommu_skips = report
        .results
        .iter()
        .filter(|result| matches!(result, protocol::TestResult::Skipped { name, .. } if name.starts_with("gpu.iommu_")))
        .count();
    if (config.iommu || config.amd_iommu) && iommu_skips != 0 {
        return Err(format!(
            "IOMMU profile skipped {} GPU/IOMMU test(s); required hardware/tests are missing",
            iommu_skips
        ).into());
    }
    if report.has_failures() {
        Err("test suite failed".into())
    } else {
        Ok(())
    }
}

/// Re-certify a retained serial log against the *current* success contract,
/// without booting anything: `cargo xtask log-verdict <serial.log>`.
///
/// `runner::TestReport::validate` is a contract that grows — the lock-order
/// census is its newest clause — so a boot certified by an older runner is not
/// certified by this one. Printing the verdict over the bytes a run actually
/// produced is what makes "this run passes" checkable after the fact, instead
/// of only at the moment it was run.
fn cmd_log_verdict(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut path: Option<String> = None;
    let mut filter: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--filter" => {
                i += 1;
                filter = Some(args.get(i).ok_or("--filter requires a name")?.clone());
            }
            other if path.is_none() => path = Some(other.to_string()),
            other => return Err(format!("unexpected argument: {other}").into()),
        }
        i += 1;
    }
    let path = path.ok_or("log-verdict requires a serial log path")?;
    let path_buf = std::path::PathBuf::from(&path);
    let mut report = runner::parse_serial_log(&path_buf, filter.as_deref())?;
    // `parse_serial_log` hands back what the markers *say*; only
    // `run::load_serial_log`, which the live runner reads through, decides
    // whether the bytes end whole. Skipping that here let a serial log torn
    // mid-line — `[TEST:SUITE_COMPLETE]` and all — re-certify as PASS.
    if path_buf.exists() {
        let bytes = std::fs::read(&path_buf)?;
        runner::apply_truncation(&mut report, run::serial_log_is_truncated(&bytes));
    }
    runner::print_report(&report);
    // The refusal names the clause it read: a wrapper that records only the
    // exit path still gets why, instead of a path and a nonzero status.
    if let Err(reason) = report.validate() {
        return Err(format!("log verdict: FAIL ({path}): {reason}").into());
    }
    Ok(())
}

/// Validate Milestone 1 latency and safety-supervisor metrics from a serial log.
///
/// Enforces functional gate thresholds (`misses=0`, `vetoes>=1`,
/// `stale_fallbacks>=1`, `ai_inferences>=10`, `torn=0`) and, when `--hw` is
/// passed, Tier 3A hardware jitter budgets (`p99 <= 200 us`, `max <= 500 us`
/// by default, overridable via `--max-p99-us` and `--max-jitter-us`).
fn cmd_m1_check(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut path: Option<String> = None;
    let mut hw = false;
    let mut max_p99_ns = protocol::M1_HW_MAX_P99_NS;
    let mut max_jitter_ns = protocol::M1_HW_MAX_JITTER_NS;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--hw" => hw = true,
            "--max-p99-us" => {
                i += 1;
                let us: u64 = args
                    .get(i)
                    .ok_or("--max-p99-us requires microseconds")?
                    .parse()?;
                max_p99_ns = us.saturating_mul(1_000);
            }
            "--max-jitter-us" => {
                i += 1;
                let us: u64 = args
                    .get(i)
                    .ok_or("--max-jitter-us requires microseconds")?
                    .parse()?;
                max_jitter_ns = us.saturating_mul(1_000);
            }
            other if path.is_none() => path = Some(other.to_string()),
            other => return Err(format!("m1-check: unexpected argument: {other}").into()),
        }
        i += 1;
    }

    let path = path.ok_or("m1-check requires a serial log path")?;
    let report = runner::parse_serial_log(std::path::Path::new(&path), None)?;
    if !report.m1_gate_violations.is_empty() {
        return Err(format!(
            "m1-check: FAIL ({path}): {}",
            report.m1_gate_violations.join("; ")
        )
        .into());
    }
    if report.m1_metrics.is_empty() {
        return Err(format!("m1-check: FAIL ({path}): no M1 gate metrics found in log").into());
    }

    println!("=== M1 Latency Report ({path}) ===");
    for m in &report.m1_metrics {
        println!(
            "  {}: p50={}ns ({:.1}us) p99={}ns ({:.1}us) max={}ns ({:.1}us) misses={} vetoes={} stale_fallbacks={} ai_inferences={} torn={}",
            m.test_name,
            m.p50_jitter_ns,
            m.p50_jitter_ns as f64 / 1_000.0,
            m.p99_jitter_ns,
            m.p99_jitter_ns as f64 / 1_000.0,
            m.max_jitter_ns,
            m.max_jitter_ns as f64 / 1_000.0,
            m.misses,
            m.vetoes,
            m.stale_fallbacks,
            m.ai_inferences,
            m.torn,
        );
        if hw {
            m.check_hw_thresholds(max_p99_ns, max_jitter_ns)?;
        } else {
            m.check_thresholds()?;
        }
    }
    println!(
        "m1-check: PASS ({} record(s){})",
        report.m1_metrics.len(),
        if hw {
            format!(
                ", Tier 3A p99<={}us max<={}us",
                max_p99_ns / 1_000,
                max_jitter_ns / 1_000
            )
        } else {
            String::new()
        }
    );
    Ok(())
}

/// Validate the Milestone 2 end-to-end coexistence gate.
///
/// With a serial-log path, re-applies the gate to a retained capture (this is
/// the `--hw` path for a real Tier 3A capture). Without one, boots QEMU once
/// with the read-only `/data/M2_MICRO.GGUF` fixture attached, runs the suite,
/// and gates on the structured `m2:` marker emitted by `m2_test.rs`.
fn cmd_m2_check(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut path: Option<String> = None;
    let mut hw = false;
    let mut cpus: u32 = 4;
    let mut max_prefill_ms = protocol::M2_HW_MAX_PREFILL_MS;
    let mut max_decode_ms = protocol::M2_HW_MAX_DECODE_MS;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--hw" => hw = true,
            "--smp" => {
                i += 1;
                let value = args.get(i).ok_or("--smp requires a count")?;
                cpus = value.parse()?;
            }
            "--max-prefill-ms" => {
                i += 1;
                let value = args
                    .get(i)
                    .ok_or("--max-prefill-ms requires milliseconds")?;
                max_prefill_ms = value.parse()?;
            }
            "--max-decode-ms" => {
                i += 1;
                let value = args.get(i).ok_or("--max-decode-ms requires milliseconds")?;
                max_decode_ms = value.parse()?;
            }
            other if path.is_none() => path = Some(other.to_string()),
            other => return Err(format!("m2-check: unexpected argument: {other}").into()),
        }
        i += 1;
    }

    let report = if let Some(path) = path {
        let p = std::path::Path::new(&path);
        let mut r = runner::parse_serial_log(p, None)?;
        if p.exists() {
            let bytes = std::fs::read(p)?;
            runner::apply_truncation(&mut r, run::serial_log_is_truncated(&bytes));
        }
        r
    } else {
        let _slot = guest_slot_for_command(1)?;
        build::build_all()?;
        let over = MachineOverrides {
            smp: Some(cpus),
            ..Default::default()
        };
        let mut config = qemu::QemuConfig::default();
        config.cpus = cpus;
        // The worker streams /data/M2_MICRO.GGUF from this disposable RO disk.
        config.virtio_fatfs = true;
        apply_env_defaults(&mut config, &over)?;
        println!("=== M2 End-to-End Gate ===");
        println!(
            "Configuration: {} CPU(s), read-only micro-GGUF fixture attached, budget={}",
            config.cpus,
            config.budget().describe()
        );
        let r = runner::run_tests(&config, None, false)?;
        runner::print_report(&r);
        r
    };

    if report.has_failures() {
        return Err(format!("m2-check: FAIL: {}", report.validate().unwrap_err()).into());
    }
    if !report.m2_gate_violations.is_empty() {
        return Err(format!("m2-check: FAIL: {}", report.m2_gate_violations.join("; ")).into());
    }
    if report.m2_metrics.is_empty() {
        return Err("m2-check: FAIL: no M2 gate metrics found in log".into());
    }

    println!("=== M2 Coexistence Report ===");
    for m in &report.m2_metrics {
        println!(
            "  {}: tokens={} tok_s={:.2} prefill_ms={} decode_ms={} rt_misses={} torn={} quota_ok={} fpu_ok={}",
            m.test_name,
            m.tokens,
            m.tok_s_x100 as f64 / 100.0,
            m.prefill_ms,
            m.decode_ms,
            m.rt_misses,
            m.torn,
            m.quota_ok,
            m.fpu_ok,
        );
        if hw {
            m.check_hw_thresholds(max_prefill_ms, max_decode_ms)?;
        } else {
            m.check_thresholds()?;
        }
    }
    println!(
        "m2-check: PASS ({} record(s), {} suite tests{})",
        report.m2_metrics.len(),
        report.pass_count(),
        if hw {
            format!(", Tier 3A prefill<={max_prefill_ms}ms decode<={max_decode_ms}ms")
        } else {
            String::new()
        }
    );
    Ok(())
}

/// Read the EFI hash the boot disk's provenance sidecar recorded. The sidecar
/// is written by `build_all`; a missing one is reported, never invented.
fn kernel_efi_sha256() -> Option<String> {
    let paths = provenance::ArtifactPaths::resolve(&build::project_root());
    let text = std::fs::read_to_string(&paths.disk_provenance).ok()?;
    provenance::parse_build_provenance(&text)
        .get("kernel_efi_sha256")
        .cloned()
}

/// Validate the Milestone 3 gate (`M3-7`, host-side harness).
///
/// With a serial-log path, re-applies the M3 gate to a retained capture — the
/// `--hw` path for a physical Tier 3A capture. Without one, boots QEMU once
/// (default `--smp 4`) with the read-only fixture disk attached and gates on
/// the structured `m3:` markers emitted by the M3 guest tests. `--soak N` adds
/// an N-minute bounded boot soak, or, with a capture, requires N minutes of
/// soak evidence in it.
///
/// The guest tests land after this harness, so a tree with no `m3:` markers
/// prints `SKIP` and returns an unsuccessful status. A present-but-broken record is a
/// failure. `--hw` demands the wake/lock/RT evidence a physical capture must
/// carry and applies the Tier 3A budgets; it is refused without a log path.
fn cmd_m3_check(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut path: Option<String> = None;
    let mut hw = false;
    let mut cpus: u32 = 4;
    let mut soak_minutes: Option<u64> = None;
    let mut keep_artifacts = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--hw" => hw = true,
            "--smp" => {
                i += 1;
                let value = args.get(i).ok_or("--smp requires a count")?;
                cpus = value.parse()?;
            }
            "--soak" => {
                i += 1;
                let value = args.get(i).ok_or("--soak requires a number of minutes")?;
                let minutes: u64 = value.parse()?;
                if minutes == 0 {
                    return Err("m3-check: --soak must be >= 1 minute".into());
                }
                soak_minutes = Some(minutes);
            }
            "--keep-artifacts" => keep_artifacts = true,
            other if path.is_none() => path = Some(other.to_string()),
            other => return Err(format!("m3-check: unexpected argument: {other}").into()),
        }
        i += 1;
    }

    let from_log = path.is_some();
    if hw && !from_log {
        return Err("m3-check: --hw requires a captured serial log path".into());
    }

    let report;
    let mut qemu_verdict: Option<runner::M3Verdict> = None;
    if let Some(path) = path {
        // Parse and check the tail of the very same capture.
        let bytes = std::fs::read(&path)?;
        let mut r = runner::parse_serial_log_text(&String::from_utf8_lossy(&bytes), None);
        r.log_path = Some(path.into());
        runner::apply_truncation(&mut r, run::serial_log_is_truncated(&bytes));
        report = r;
    } else {
        let _slot = guest_slot_for_command(1)?;
        build::build_all()?;
        let over = MachineOverrides {
            smp: Some(cpus),
            ..Default::default()
        };
        let mut config = qemu::QemuConfig::default();
        config.cpus = cpus;
        // M3-5's real Q4_K_M volume is not on this tree yet; attach the same
        // read-only fixture disk M2 uses so the boot path is identical and a
        // future `/data` volume lands without another harness change.
        config.virtio_fatfs = true;
        apply_env_defaults(&mut config, &over)?;
        println!("=== M3 Gate Run ===");
        println!(
            "Configuration: {} CPU(s), read-only fixture disk attached, budget={}",
            config.cpus,
            config.budget().describe()
        );
        if let Some(minutes) = soak_minutes {
            println!("Soak: {minutes} minute(s) after the gate boot");
        }
        report = runner::run_tests(&config, None, keep_artifacts)?;
        runner::print_report(&report);
        println!();
        match kernel_efi_sha256() {
            Some(sha) => println!("kernel_efi_sha256={sha}"),
            None => println!("kernel_efi_sha256=unavailable (no target/disk.img.provenance)"),
        }

        // Evaluate before the soak so a broken gate does not spend the soak
        // budget. Keep the skip diagnostic without starting another run.
        let verdict = runner::evaluate_m3_gate(&report, false, None)?;
        if let Some(minutes) = soak_minutes.filter(|_| verdict == runner::M3Verdict::Pass) {
            println!();
            println!("=== M3 Soak ({minutes} minute(s)) ===");
            let soak_report = soak::run_soak_for(&config, minutes, keep_artifacts)?;
            soak::print_report(&soak_report);
            let (verdict, reason) = soak_report.verdict();
            if verdict != "PASS" {
                return Err(format!("m3-check: soak FAIL: {reason}").into());
            }
            println!(
                "m3-soak: PASS ({} iteration(s), {:.1}s)",
                soak_report.iterations, soak_report.elapsed_secs
            );
        }
        qemu_verdict = Some(verdict);
    }

    let verdict = match qemu_verdict {
        Some(verdict) => verdict,
        None => runner::evaluate_m3_gate(&report, hw, soak_minutes)?,
    };

    println!("=== M3 Gate Report ===");
    for metrics in &report.m3_metrics {
        println!("  {}: {}", metrics.test_name, metrics.describe());
    }
    if report.m3_metrics.is_empty() {
        println!("  (no m3: records)");
    }
    match verdict {
        runner::M3Verdict::Pass => {
            println!(
                "m3-check: PASS ({} record(s), {} suite tests{})",
                report.m3_metrics.len(),
                report.pass_count(),
                if hw { ", Tier 3A budgets applied" } else { "" }
            );
            Ok(())
        }
        runner::M3Verdict::Skip(reason) => {
            println!("m3-check: SKIP ({reason})");
            Err("m3-check: required M3 evidence is incomplete".into())
        }
    }
}

/// Two-boot handoff (Checkpoint 4):
///
///   1. writer VM A runs the suite against a disposable per-run disk copy;
///   2. that copy is preserved in its own run directory and *identified* by a
///      two-boot identity marker (content hash + writer run id);
///   3. the verifier VM B boots from the same preserved bytes, which the
///      guard re-hashes and re-derives before the run.
///
/// This proves the harness handoff: an image produced by one guest reaches the
/// next guest byte-identical. It does not claim guest filesystem persistence
/// (see `docs/ledger` Checkpoint 4 and the labeled `vld::twoboot` tests).
fn cmd_two_boot(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut config = qemu::QemuConfig::default();
    let mut keep_artifacts = false;
    let mut smp_overridden = false;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "--machine" => {
                i += 1;
                let name = args.get(i).ok_or("--machine requires a name")?;
                let profile = machine::load_profile(name)?;
                config.apply_profile(&profile);
            }
            "--smp" => {
                i += 1;
                let value = args.get(i).ok_or("--smp requires a count")?;
                config.cpus = value.parse()?;
                smp_overridden = true;
            }
            "--memory" => {
                i += 1;
                let value = args.get(i).ok_or("--memory requires a size")?;
                config.memory_mb = value.parse()?;
            }
            "--timeout" => {
                i += 1;
                let value = args
                    .get(i)
                    .ok_or("--timeout requires a number of seconds")?;
                config.timeout_secs = Some(value.parse()?);
            }
            "--keep-artifacts" => {
                keep_artifacts = true;
            }
            other => return Err(format!("unknown two-boot option: {other}").into()),
        }
        i += 1;
    }
    let over = MachineOverrides {
        smp: if smp_overridden {
            Some(config.cpus)
        } else {
            None
        },
        ..Default::default()
    };
    apply_env_defaults(&mut config, &over)?;

    println!("=== Two-boot handoff ===");
    println!(
        "Configuration: {} CPU(s), {} MB, machine={}, budget={}",
        config.cpus,
        config.memory_mb,
        config.machine,
        config.budget().describe()
    );
    println!("Provenance: {}", metadata::git_state().describe());
    println!();

    let _slot = guest_slot_for_command(1)?;
    build::build_all()?;

    // VM A: writer. Runs against a disposable per-run disk copy.
    let writer = runner::run_tests(&config, None, keep_artifacts)?;
    if writer.has_failures() {
        return Err("writer suite failed; no two-boot handoff".into());
    }
    let writer_run_id = writer
        .run_id
        .clone()
        .ok_or("writer report carries no run id")?;
    let writer_dir = run::artifacts_root().join(&writer_run_id);
    if !writer_dir.is_dir() {
        return Err(format!(
            "writer run dir {} missing (was --keep-artifacts passed?)",
            writer_dir.display()
        )
        .into());
    }

    // Preserve + identify the writer's disposable image as a two-boot shelf.
    let pristine = twoboot::pristine_image_path();
    let preserved = twoboot::preserve_image(&writer_dir, &pristine)
        .map_err(|r| format!("refusing two-boot shelf: {r}"))?;
    println!("Writer run:      {}", writer_run_id);
    println!("Preserved shelf: {}", writer_dir.display());
    println!(
        "Preserved disk:  {} ({} bytes)",
        twoboot::PRESERVED_DISK,
        preserved.size
    );
    println!("Preserved sha256: {}", preserved.sha256);

    // Guard: the shelf must re-verify byte-for-byte before VM B is allowed to
    // boot from it.
    let verified = twoboot::verify_source(&writer_dir, &pristine)
        .map_err(|r| format!("verifier guard refused the shelf: {r}"))?;
    println!(
        "Shelf verified:  marker sha256 == current bytes ({})",
        verified.sha256
    );

    // VM B: verifier. Boots from the preserved bytes, in a fresh run dir.
    let verifier = runner::run_tests_from(
        &config,
        None,
        keep_artifacts,
        Some(&writer_dir.join(twoboot::PRESERVED_DISK)),
    )?;
    runner::print_report(&verifier);
    println!(
        "Two-boot: verifier booted the preserved boot image {} sha256={}",
        twoboot::PRESERVED_DISK,
        verified.sha256
    );
    println!(
        "Two-boot: VM A wrote -> preserved+identified -> VM B verified the same boot image bytes: {}",
        if verifier.has_failures() {
            "FAIL"
        } else {
            "PASS"
        }
    );
    println!(
        "Two-boot subject: the {} byte boot image `{}`, which the guest never writes; this verdict \
         certifies the handoff (preserved bytes re-flashed and booted), not recovered volume \
         contents -- filesystem persistence is graded by `acceptance`'s persistence stage.",
        preserved.size,
        twoboot::PRESERVED_DISK
    );

    if verifier.has_failures() {
        Err("verifier suite failed".into())
    } else {
        Ok(())
    }
}

fn cmd_stress_boot(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut config = qemu::QemuConfig::default();
    let mut count = 10usize;
    let mut smp_overridden = false;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "--count" => {
                i += 1;
                let value = args.get(i).ok_or("--count requires a number")?;
                count = value.parse()?;
            }
            "--smp" => {
                i += 1;
                let value = args.get(i).ok_or("--smp requires a count")?;
                config.cpus = value.parse()?;
                smp_overridden = true;
            }
            "--memory" => {
                i += 1;
                let value = args.get(i).ok_or("--memory requires a size")?;
                config.memory_mb = value.parse()?;
            }
            "--machine" => {
                i += 1;
                let name = args.get(i).ok_or("--machine requires a name")?;
                let profile = machine::load_profile(name)?;
                config.apply_profile(&profile);
            }
            other => {
                return Err(format!("unknown stress-boot option: {other}").into());
            }
        }
        i += 1;
    }

    let over = MachineOverrides {
        smp: if smp_overridden {
            Some(config.cpus)
        } else {
            None
        },
        ..Default::default()
    };
    apply_env_defaults(&mut config, &over)?;

    println!("=== AIOS Boot Stress Test ===");
    println!("Configuration:");
    println!("  CPUs: {}", config.cpus);
    println!("  RAM: {} MB", config.memory_mb);
    println!("  Iterations: {count}");
    println!("  Provenance: {}", metadata::git_state().describe());
    println!();

    let _slot = guest_slot_for_command(1)?;
    build::build_all()?;

    let timeout_s = config
        .timeout_secs
        .unwrap_or(stress::DEFAULT_SOAK_BOOT_TIMEOUT_SECS);
    let report = stress::stress_boot(&config, count, timeout_s)?;
    stress::print_report(&report);

    if report.failures() > 0 || report.qemu_missing {
        Err("stress boot had failures".into())
    } else {
        Ok(())
    }
}

/// Checkpoint 6 acceptance (C2): one reproducible entry point that folds
/// build -> host suite -> CPU/device matrix -> real two-boot persistence ->
/// bounded soak into a unique per-run acceptance directory, with every stage
/// recorded (skips/timeouts distinct from passes) and an aggregate verdict
/// that fails the run (rc=1) on any stage failure.
fn cmd_acceptance(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    use std::fs;

    let mut profiles: Vec<String> = acceptance::DEFAULT_PROFILES
        .iter()
        .map(|s| s.to_string())
        .collect();
    let mut soak_iterations = soak::DEFAULT_ITERATIONS;
    let mut soak_machine: Option<String> = None;
    let mut host_filters: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--profiles" => {
                i += 1;
                let list = args
                    .get(i)
                    .ok_or("--profiles requires a comma-separated list")?;
                profiles = list.split(',').map(str::to_string).collect();
            }
            "--soak-iterations" => {
                i += 1;
                soak_iterations = args
                    .get(i)
                    .ok_or("--soak-iterations requires a number")?
                    .parse()?;
            }
            "--soak-machine" => {
                i += 1;
                soak_machine = Some(
                    args.get(i)
                        .ok_or("--soak-machine requires a profile name")?
                        .clone(),
                );
            }
            "--host-filter" => {
                i += 1;
                host_filters.push(
                    args.get(i)
                        .ok_or("--host-filter requires a filter string")?
                        .clone(),
                );
            }
            other => {
                return Err(format!("unknown acceptance option: {other}").into());
            }
        }
        i += 1;
    }
    if profiles.is_empty() {
        return Err("--profiles must not be empty".into());
    }
    if soak_iterations == 0 {
        return Err("--soak-iterations must be >= 1".into());
    }

    let _slot = guest_slot_for_command(1)?;

    println!("=== AIOS Acceptance (C2) ===");
    println!("Profiles: {}", profiles.join(","));
    println!("Soak iterations: {soak_iterations}");
    println!("Provenance: {}", metadata::git_state().describe());

    let run_dir = acceptance::create_acceptance_run_dir()?;
    println!("Acceptance run dir: {}", run_dir.display());
    println!();

    // CP3 per-stage evidence: every stage records wall-clock elapsed + the host
    // snapshot at the moment its verdict was reached.
    let start_host = acceptance::HostSnapshot::collect();
    let mut tick = std::time::Instant::now();
    let mut stage_tick = |rec: &mut acceptance::StageRecord| {
        let elapsed = tick.elapsed().as_secs_f64();
        tick = std::time::Instant::now();
        rec.finish(elapsed, &acceptance::HostSnapshot::collect());
    };

    let mut stages: Vec<acceptance::StageRecord> = Vec::new();

    // Stage 1 — build every artifact from the current tree (never stale).
    println!("[1/6] build");
    let mut build_stage = acceptance::StageRecord::new("build");
    match build::build_all() {
        Ok(()) => {
            let root = build::project_root();
            let paths = provenance::ArtifactPaths::resolve(&root);
            let disk = paths.disk_image;
            let sha = provenance::sha256_file(&disk)
                .map_err(|e| format!("cannot hash build output: {e}"))?;
            let digest = provenance::source_digest(&root)
                .map_err(|e| format!("cannot compute source digest: {e}"))?;
            build_stage.detail = format!("disk_sha256={sha} source_digest={digest}");
        }
        Err(e) => {
            build_stage.verdict = acceptance::StageVerdict::Fail(format!("build failed: {e}"));
        }
    }
    stage_tick(&mut build_stage);
    stages.push(build_stage);

    // Stage 2 — host suite (numbers parsed from this run's own output).
    println!("[2/6] host suite");
    let host_log = run_dir.join("stages").join("host.log");
    let mut host_stage = acceptance::StageRecord::new("host");
    let extra: Vec<&str> = host_filters.iter().map(String::as_str).collect();
    match acceptance::run_host_stage(&host_log, &extra) {
        Ok((passed, failed, skipped)) => {
            host_stage.passed = passed;
            host_stage.failed = failed;
            host_stage.skipped = skipped;
            host_stage.artifact = Some("stages/host.log".to_string());
            // Say in the manifest what this stage actually ran, so a filtered
            // selection can never be read as a full host suite.
            host_stage.detail = acceptance::host_stage_detail(&extra);
            // Zero tests that passed is a broken selection whether or not a
            // filter was supplied: a `--host-filter` that matches nothing
            // prints a complete `0 passed; 0 failed` summary and exits 0, which
            // certifies nothing about the suite.
            if let Some(reason) =
                acceptance::host_stage_refusal(failed, passed, !host_filters.is_empty())
            {
                host_stage.verdict = acceptance::StageVerdict::Fail(reason);
            }
        }
        Err(e) => {
            host_stage.verdict = acceptance::StageVerdict::Fail(e.to_string());
        }
    }
    stage_tick(&mut host_stage);
    stages.push(host_stage);

    // Stage 3 — CPU/device matrix, one isolated suite run per profile.
    println!("[3/6] CPU/device matrix");
    let mut contexts: Vec<coverage::Context> = Vec::new();
    for name in &profiles {
        println!("  profile {name}");
        let run = acceptance::run_profile_stage(name);
        if let Some(context) = run.context {
            contexts.push(context);
        }
        let mut stage = run.stage;
        stage_tick(&mut stage);
        stages.push(stage);
    }

    // Stage 4 — real two-boot persistence on the writable FAT volume.
    println!("[4/6] persistence (writer -> verifier)");
    let stage_dir = run_dir.join("stages");
    let persistence = acceptance::run_persistence_stage(&stage_dir);
    contexts.extend(persistence.contexts);
    let mut persistence_stage = persistence.stage;
    stage_tick(&mut persistence_stage);
    stages.push(persistence_stage);

    // Stage 5 — bounded soak.
    println!("[5/6] bounded soak");
    let mut soak_stage = acceptance::run_soak_stage(soak_machine.as_deref(), soak_iterations);
    stage_tick(&mut soak_stage);
    stages.push(soak_stage);

    // Stage 6 — required-coverage gate over every context this run actually
    // performed. A run that never exercised a required capability must FAIL
    // even though every other stage passed.
    println!("[6/6] required coverage");
    let coverage_report = coverage::evaluate(&contexts);
    for result in &coverage_report.results {
        let status = if result.exercised {
            "covered"
        } else {
            "UNCOVERED"
        };
        println!("  coverage {}: {status}", result.capability.id);
        if !result.exercised {
            println!(
                "      {}",
                result.unmet_reason.as_deref().unwrap_or("not covered")
            );
        }
    }
    println!(
        "  required coverage: {}",
        if coverage_report.is_covered() {
            "ALL COVERED"
        } else {
            "UNCOVERED"
        }
    );
    {
        let mut cov = acceptance::StageRecord::new("coverage");
        cov.passed = coverage_report
            .results
            .iter()
            .filter(|r| r.exercised)
            .count();
        cov.failed = coverage_report.results.len() - cov.passed;
        let coverage_path = run_dir.join("stages").join("coverage.txt");
        // Required evidence this run failed to write fails the stage and claims
        // no artifact; the previous `if let Ok(())` discarded the error, so the
        // aggregate could pass while pointing at a coverage.txt that did not
        // exist.
        match acceptance::write_required_evidence(
            &coverage_path,
            &coverage_report.to_text(),
            "stages/coverage.txt",
        ) {
            Ok(artifact) => cov.artifact = Some(artifact),
            Err(reason) => cov.verdict = acceptance::StageVerdict::Fail(reason),
        }
        cov.detail = format!(
            "capabilities exercised {}/{}",
            coverage_report
                .results
                .iter()
                .filter(|r| r.exercised)
                .count(),
            coverage_report.results.len(),
        );
        if let Some(unmet) = coverage_report.unmet().first() {
            let unmet_reason = format!(
                "{}: {}",
                unmet.capability.id,
                unmet.unmet_reason.as_deref().unwrap_or("not covered")
            );
            cov.verdict = acceptance::add_unmet_capability(&cov.verdict, &unmet_reason);
        }
        stage_tick(&mut cov);
        stages.push(cov);
    }

    // Stage 7 — fold into one machine-readable manifest.
    println!("[7/7] fold");
    let gi = metadata::git_state();
    let manifest = acceptance::render_manifest_with_host_snapshot(gi, &stages, &start_host);
    let manifest_path = run_dir.join("acceptance.txt");
    fs::write(&manifest_path, &manifest)?;
    println!("Manifest: {}", manifest_path.display());
    print!("{manifest}");

    let (verdict, _) = acceptance::aggregate(&stages, acceptance::REQUIRED_STAGES);
    println!("=== Acceptance verdict: {verdict} ===");
    if verdict != "PASS" {
        return Err(format!("acceptance {verdict} (see {})", manifest_path.display()).into());
    }
    Ok(())
}

/// Interrupted-write experiment (C4): boot on a fresh writable FAT volume,
/// watch the guest's own `: write_slowly iter=` sync line, kill *this run's
/// own* QEMU mid-loop, preserve the interrupted volume, inspect it host-side,
/// then boot a recovery verifier over the interrupted bytes. Writes a
/// machine-readable `recovery-report.txt`.
///
/// Only ever stops QEMU processes this process launched; the QEMU lock is held
/// for the whole experiment. Requires the merged RW-FAT harness
/// (`tests/machines/fatfs_rw.toml` + the `AIOS_FATFS_RW_REUSE` consumer);
/// on a tree without it, an explicit error is returned.
fn cmd_interrupted_write(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut work_dir = crate::run::temp_base().join("aios-interrupted-write");
    let mut kill_after_iterations = 2usize;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--outdir" | "-o" => {
                i += 1;
                work_dir = args.get(i).ok_or("--outdir requires a path")?.into();
            }
            "--kill-after" => {
                i += 1;
                let value = args.get(i).ok_or("--kill-after requires a number")?;
                kill_after_iterations = value.parse()?;
                if kill_after_iterations == 0 {
                    return Err("--kill-after must be >= 1".into());
                }
            }
            other => return Err(format!("unknown interrupted-write option: {other}").into()),
        }
        i += 1;
    }

    let report = interrupted_write::live_interrupted_write(&work_dir, kill_after_iterations)?;
    report.validate()?;
    println!("Report: {}", work_dir.join("recovery-report.txt").display());
    print!("{}", interrupted_write::render_recovery_report(&report));
    if !report.experiment_succeeded() {
        return Err(format!("interrupted-write outcome: {}", report.outcome).into());
    }
    Ok(())
}

/// The one-vCPU soak: repeated boot/teardown, pinned to a single vCPU.
///
/// `stress-boot --smp 1` could do this, but only as long as nobody exported
/// `AIOS_SMP`. This command is the profile that runs on every push, so its
/// width is part of its contract: there is no `--smp` flag and the environment
/// cannot widen it (see [`pin_soak1`]). It is also the cheap half of the SMP
/// story — the 2/4/8-vCPU profiles are exercised by `smp-matrix`, which is too
/// slow under TCG for a per-push job.
fn cmd_soak1(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut config = qemu::QemuConfig::default();
    let mut count = 10usize;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "--count" => {
                i += 1;
                let value = args.get(i).ok_or("--count requires a number")?;
                count = value.parse()?;
            }
            "--timeout" => {
                i += 1;
                let value = args
                    .get(i)
                    .ok_or("--timeout requires a number of seconds")?;
                config.timeout_secs = Some(value.parse()?);
            }
            "--memory" => {
                i += 1;
                let value = args.get(i).ok_or("--memory requires a size")?;
                config.memory_mb = value.parse()?;
            }
            // Deliberately no --smp / --machine: the profile is fixed.
            other => {
                return Err(format!("unknown soak1 option: {other}").into());
            }
        }
        i += 1;
    }

    let mut over = MachineOverrides::default();
    pin_soak1(&mut config, &mut over);
    apply_env_defaults(&mut config, &over)?;

    let timeout_s = config
        .timeout_secs
        .unwrap_or(stress::DEFAULT_SOAK_BOOT_TIMEOUT_SECS);

    println!("=== AIOS One-vCPU Soak ===");
    println!("Configuration:");
    println!("  CPUs: {} (pinned)", config.cpus);
    println!("  RAM: {} MB", config.memory_mb);
    println!("  Iterations: {count}");
    println!("  Boot budget: {timeout_s}s");
    println!("  Provenance: {}", metadata::git_state().describe());
    println!();

    let _slot = guest_slot_for_command(1)?;
    build::build_all()?;

    let report = stress::stress_boot(&config, count, timeout_s)?;
    stress::print_report(&report);

    if report.failures() > 0 || report.qemu_missing {
        Err("soak1 had failures".into())
    } else {
        Ok(())
    }
}

fn cmd_soak(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut config = qemu::QemuConfig::default();
    let mut iterations = soak::DEFAULT_ITERATIONS;
    let mut keep_artifacts = false;
    let mut compare_with: Option<String> = None;
    let mut write_baseline: Option<String> = None;
    let mut smp_overridden = false;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "--iterations" => {
                i += 1;
                let value = args.get(i).ok_or("--iterations requires a number")?;
                let count: usize = value.parse()?;
                if count == 0 {
                    return Err("--iterations must be >= 1".into());
                }
                iterations = count;
            }
            "--compare" => {
                i += 1;
                let value = args.get(i).ok_or("--compare requires a path")?;
                compare_with = Some(value.clone());
            }
            "--write-baseline" => {
                i += 1;
                let value = args.get(i).ok_or("--write-baseline requires a path")?;
                write_baseline = Some(value.clone());
            }
            "--machine" => {
                i += 1;
                let name = args.get(i).ok_or("--machine requires a name")?;
                let profile = machine::load_profile(name)?;
                config.apply_profile(&profile);
            }
            "--smp" => {
                i += 1;
                let value = args.get(i).ok_or("--smp requires a count")?;
                config.cpus = value.parse()?;
                smp_overridden = true;
            }
            "--memory" => {
                i += 1;
                let value = args.get(i).ok_or("--memory requires a size")?;
                config.memory_mb = value.parse()?;
            }
            "--timeout" => {
                i += 1;
                let value = args
                    .get(i)
                    .ok_or("--timeout requires a number of seconds")?;
                config.timeout_secs = Some(value.parse()?);
            }
            "--keep-artifacts" => {
                keep_artifacts = true;
            }
            other => {
                return Err(format!("unknown soak option: {other}").into());
            }
        }
        i += 1;
    }

    let over = MachineOverrides {
        smp: if smp_overridden {
            Some(config.cpus)
        } else {
            None
        },
        ..Default::default()
    };
    apply_env_defaults(&mut config, &over)?;

    println!("=== AIOS Bound Soak ===");
    println!("Configuration:");
    println!("  Machine: {}", config.machine);
    println!("  CPUs: {}", config.cpus);
    println!("  RAM: {} MB", config.memory_mb);
    println!("  Iterations: {iterations}");
    println!("  Provenance: {}", metadata::git_state().describe());
    if let Some(path) = &compare_with {
        println!("  Compare to baseline: {path}");
    }
    println!();

    soak::cmd_soak(
        &config,
        iterations,
        keep_artifacts,
        compare_with.as_deref().map(std::path::Path::new),
        write_baseline.as_deref().map(std::path::Path::new),
    )
}

fn cmd_persist_contract(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    use std::fs;

    let mut writer_log: Option<String> = None;
    let mut verifier_log: Option<String> = None;
    let mut writer_fixture: Option<String> = None;
    let mut verifier_fixture: Option<String> = None;
    let mut writer_prov = true;
    let mut verifier_prov = true;
    let mut guest_profile = "pc".to_string();
    let mut host_passed = 0usize;
    let mut host_failed = 0usize;
    let mut host_skipped = 0usize;
    let mut interrupted_writer: Option<String> = None;
    let mut interrupted_file: Option<String> = None;
    let mut soak_report = None;
    let mut manifest: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--writer-log" => {
                i += 1;
                writer_log = Some(args.get(i).ok_or("--writer-log requires a path")?.clone());
            }
            "--verifier-log" => {
                i += 1;
                verifier_log = Some(args.get(i).ok_or("--verifier-log requires a path")?.clone());
            }
            "--writer-fixture-sha256" => {
                i += 1;
                writer_fixture = Some(
                    args.get(i)
                        .ok_or("--writer-fixture-sha256 requires a hash")?
                        .clone(),
                );
            }
            "--verifier-fixture-sha256" => {
                i += 1;
                verifier_fixture = Some(
                    args.get(i)
                        .ok_or("--verifier-fixture-sha256 requires a hash")?
                        .clone(),
                );
            }
            "--writer-no-provenance" => writer_prov = false,
            "--verifier-no-provenance" => verifier_prov = false,
            "--guest-profile" => {
                i += 1;
                guest_profile = args
                    .get(i)
                    .ok_or("--guest-profile requires a name")?
                    .clone();
            }
            "--host-passed" => {
                i += 1;
                host_passed = args
                    .get(i)
                    .ok_or("--host-passed requires a number")?
                    .parse()?;
            }
            "--host-failed" => {
                i += 1;
                host_failed = args
                    .get(i)
                    .ok_or("--host-failed requires a number")?
                    .parse()?;
            }
            "--host-skipped" => {
                i += 1;
                host_skipped = args
                    .get(i)
                    .ok_or("--host-skipped requires a number")?
                    .parse()?;
            }
            "--interrupted-writer-log" => {
                i += 1;
                interrupted_writer = Some(
                    args.get(i)
                        .ok_or("--interrupted-writer-log requires a path")?
                        .clone(),
                );
            }
            "--interrupted-file" => {
                i += 1;
                interrupted_file = Some(
                    args.get(i)
                        .ok_or("--interrupted-file requires a path")?
                        .clone(),
                );
            }
            "--soak-report" => {
                i += 1;
                soak_report = Some(args.get(i).ok_or("--soak-report requires a path")?.clone());
            }
            "--manifest" => {
                i += 1;
                manifest = Some(args.get(i).ok_or("--manifest requires a path")?.clone());
            }
            other => {
                return Err(format!("unknown persist-contract option: {other}").into());
            }
        }
        i += 1;
    }

    let writer_path = writer_log.ok_or("--writer-log is required")?;
    let verifier_path = verifier_log.ok_or("--verifier-log is required")?;
    let writer_text = fs::read_to_string(&writer_path)?;
    let verifier_text = fs::read_to_string(&verifier_path)?;
    let writer_fixture = writer_fixture.ok_or("--writer-fixture-sha256 is required")?;
    let verifier_fixture = verifier_fixture.unwrap_or_else(|| writer_fixture.clone());

    println!("=== AIOS Persistence Contract Certification ===");
    println!("Writer:   {writer_path}");
    println!("Verifier: {verifier_path}");
    println!("Writer fixture sha256: {writer_fixture}");
    println!(
        "Verifier fixture sha256: {} {}",
        verifier_fixture,
        if writer_fixture == verifier_fixture {
            "(identical to writer shelf)"
        } else {
            "(DIFFERS from writer shelf)"
        }
    );
    println!();

    let writer_ev = persist::parse_persistence_evidence(&writer_text);
    println!(
        "Writer evidence: begin={} pass={} branch={}",
        writer_ev.begin_seen,
        writer_ev.pass_seen,
        describe_branch(&writer_ev.branch)
    );
    if let Some(line) = &writer_ev.marker_line {
        println!("  {line}");
    }
    let verifier_ev = persist::parse_persistence_evidence(&verifier_text);
    println!(
        "Verifier evidence: begin={} pass={} branch={}",
        verifier_ev.begin_seen,
        verifier_ev.pass_seen,
        describe_branch(&verifier_ev.branch)
    );
    if let Some(line) = &verifier_ev.marker_line {
        println!("  {line}");
    }
    println!();

    let mut report = persist::GateReport {
        git: metadata::git_state().clone(),
        host_passed,
        host_failed,
        host_skipped,
        guest_profile,
        ..persist::GateReport::default()
    };
    if let Some((p, f, s)) = persist::reported_suite_totals(&verifier_text) {
        report.guest_passed = p;
        report.guest_failed = f;
        report.guest_skipped = s;
    }

    if let Some(path) = &interrupted_writer {
        let interrupted_text = fs::read_to_string(path)?;
        let obs = persist::interrupted_write_observation(
            &interrupted_text,
            &verifier_text,
            interrupted_file.as_deref(),
        );
        report.interrupted_write = persist::GateCategory::InterruptedWrite(obs);
    }

    if let Some(path) = &soak_report {
        let text = fs::read_to_string(path)?;
        if text.trim().is_empty() {
            return Err(format!(
                "soak report {path} is empty — refusing to treat it as a green soak"
            )
            .into());
        }
        match soak::parse_report(&text) {
            Ok(sr) => {
                if sr.iterations == 0 {
                    return Err(format!(
                        "soak report {path} recorded zero iterations — refusing to treat it as a green soak"
                    )
                    .into());
                }
                let (verdict, reason) = sr.verdict();
                report.soak = persist::GateCategory::Soak {
                    verdict: verdict.to_string(),
                    reason,
                };
            }
            Err(e) => {
                return Err(format!("cannot parse soak report {path}: {e}").into());
            }
        }
    }

    let cert = persist::certify_persistent_handoff(
        &writer_text,
        &verifier_text,
        &writer_fixture,
        &verifier_fixture,
        writer_prov,
        verifier_prov,
    );

    let refusal_reason: Option<String> = match cert {
        Ok(cert) => {
            println!(
                "RESULT: clean-shutdown persistence VERIFIED — {} bytes kept across a real reboot ({}).",
                cert.verified_bytes, cert.writer_fixture_sha256
            );
            report.persistence = persist::GateCategory::CleanPersistence {
                verified_bytes: cert.verified_bytes,
            };
            None
        }
        Err(why) => {
            let msg = why.to_string();
            eprintln!("RESULT: persistence contract REFUSED — {msg}");
            report.persistence = persist::GateCategory::PersistenceRefused(why);
            Some(msg)
        }
    };
    println!("Verdict: {} — {}", report.verdict().0, report.verdict().1);
    println!();

    let manifest_path = manifest.map(std::path::PathBuf::from).unwrap_or_else(|| {
        build::project_root()
            .join("target")
            .join("checkpoint6-manifest.txt")
    });
    fs::create_dir_all(manifest_path.parent().unwrap_or(std::path::Path::new(".")))?;
    fs::write(&manifest_path, report.to_text())?;
    println!("Manifest: {}", manifest_path.display());
    println!("{}", report.to_text());

    if let Some(msg) = refusal_reason {
        return Err(format!("persistence contract refused: {msg}").into());
    }
    Ok(())
}

fn describe_branch(branch: &persist::PersistBranch) -> String {
    match branch {
        persist::PersistBranch::Established { bytes } => format!("ESTABLISHED ({bytes} bytes)"),
        persist::PersistBranch::Verified { bytes } => format!("VERIFIED ({bytes} bytes)"),
        persist::PersistBranch::Failed(reason) => format!("FAILED ({reason})"),
        persist::PersistBranch::Missing => "MISSING".to_string(),
    }
}

fn cmd_smp_matrix(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut filter: Option<String> = None;
    let mut fail_fast = false;
    let mut timeout: Option<u64> = None;
    let mut keep_artifacts = false;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "--fail-fast" => {
                fail_fast = true;
            }
            "--keep-artifacts" => {
                keep_artifacts = true;
            }
            "--timeout" => {
                i += 1;
                let value = args
                    .get(i)
                    .ok_or("--timeout requires a number of seconds")?;
                timeout = Some(value.parse()?);
            }
            other if !other.starts_with("--") => {
                filter = Some(other.to_string());
            }
            other => {
                return Err(format!("unknown smp-matrix option: {other}").into());
            }
        }
        i += 1;
    }

    println!("=== AIOS SMP Matrix ===");
    if let Some(ref f) = filter {
        println!("Filter: {f}");
    }
    println!("Fail fast: {fail_fast}");
    match timeout {
        Some(secs) => println!("Timeout: {secs}s pinned per configuration"),
        None => println!(
            "Timeout: derived per profile (same as test --machine; historical pin was {}s)",
            smp_matrix::DEFAULT_MATRIX_TIMEOUT_SECS
        ),
    }
    println!("Keep artifacts: {keep_artifacts}");
    println!("Provenance: {}", metadata::git_state().describe());
    println!();

    let _slot = guest_slot_for_command(1)?;
    build::build_all()?;

    let matrix = smp_matrix::default_matrix();
    let results = smp_matrix::run_matrix(
        &matrix,
        filter.as_deref(),
        fail_fast,
        timeout,
        keep_artifacts,
    )?;
    smp_matrix::print_matrix_summary(&results);

    if smp_matrix::matrix_has_failures(&results) {
        Err("SMP matrix had failures".into())
    } else {
        Ok(())
    }
}

/// Run every host suite, each one gated on actually having run something.
///
/// `cargo test` exits 0 for a suite that executed nothing, so this is what
/// `make test` and CI run: every suite in `host_test::HOST_SUITES` is its own
/// cargo run and has to pass at least `--min` tests, so a crate whose suite
/// goes empty is a red build rather than a slightly smaller green one.
fn cmd_host_test(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut min = host_test::DEFAULT_MIN_PASSED;
    let mut extra: Vec<String> = Vec::new();
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "--min" => {
                i += 1;
                let value = args.get(i).ok_or("--min requires a number")?;
                min = value.parse()?;
            }
            other => extra.push(other.to_string()),
        }
        i += 1;
    }

    println!("=== AIOS Host Test Suite ===");
    println!("Minimum passing tests: {min}");
    println!();

    let results = host_test::run_all(min, &extra);
    for suite in &results {
        println!("{}", suite.describe());
    }
    if let Some(failed) = host_test::failures(&results) {
        return Err(failed.into());
    }

    let summary = host_test::totals(&results);
    let path = host_test::summary_path();
    if let Err(e) = host_test::write_report(&path, &host_test::report(&results)) {
        eprintln!("warning: could not write {}: {e}", path.display());
    } else {
        println!("Accounting written to {}", path.display());
    }

    println!();
    println!("host-test: OK - {}", summary.accounting());
    Ok(())
}

/// Report leftover run directories and the QEMU processes that own them.
///
/// A harness that is killed outright (`SIGKILL`, a CI timeout, a power loss)
/// cannot run its `Drop` impls, so its VM would survive. `cleanup --kill` is
/// the recovery path.
fn cmd_cleanup(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let kill = args.iter().any(|arg| arg == "--kill");
    let release_lock = args.iter().any(|arg| arg == "--release-lock");
    for arg in args {
        if arg != "--kill" && arg != "--release-lock" {
            return Err(format!("unknown cleanup option: {arg}").into());
        }
    }

    if release_lock {
        match lock::force_release() {
            Ok(()) => println!("Released QEMU lock at {}", lock::lock_path().display()),
            Err(err) => return Err(format!("could not release QEMU lock: {err}").into()),
        }
        // A stale lock is usually the symptom; still report leftover runs below.
    }

    let root = run::artifacts_root();
    println!("Run artifact root: {}", root.display());

    // Cleanup must not race a live guest boot: the floor QEMU lock is held for
    // the whole lifetime of a run (from `cmd_test` through QEMU teardown), so
    // taking it here serializes reaping against every active run. Without this,
    // a `cleanup` invoked by one agent could scan and delete another agent's
    // run directory in the preparation window. `--release-lock` is the one
    // path that must not take the lock (it exists to clear a stuck one).
    let _floor_lock = if release_lock {
        None
    } else {
        Some(qemu_lock_for_command()?)
    };

    let options = run::ReapOptions {
        kill,
        // Interactive use: only ever kill QEMU, never an unrelated pid that
        // happens to have been recorded in a leftover pidfile.
        force: false,
    };
    let orphans = run::reap_orphans_in(&root, &options)?;

    if orphans.is_empty() {
        println!("No leftover runs.");
        return Ok(());
    }

    for orphan in &orphans {
        let command = orphan.command.as_deref().unwrap_or("(unknown)");
        println!(
            "  {} pid={:?} alive={} {}",
            orphan.run_id, orphan.pid, orphan.alive, command
        );
    }

    let still_alive = orphans.iter().filter(|o| o.alive).count();
    if still_alive > 0 && !kill {
        println!();
        println!("{still_alive} run(s) still have a live process (re-run with --kill).");
    }

    Ok(())
}

/// Worktree/ref integrity preflight (Checkpoint 1): classify every registered
/// linked worktree (synced / local edits / detached / divergent) and print
/// recovery instructions for any instance where a checked-out branch moved
/// behind its checkout. Read-only. Exit code 1 when any worktree is divergent
/// or uninspectable, so scripts can gate on it.
fn cmd_preflight(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let json = args.iter().any(|arg| arg == "--json");
    for arg in args {
        if arg != "--json" {
            return Err(format!("unknown preflight option: {arg}").into());
        }
    }

    let cwd = std::env::current_dir()?;
    let summary = refcheck::run_preflight(&cwd)?;

    println!("=== AIOS worktree/ref preflight ===");
    let state_of = |state: &refcheck::WorktreeState| -> &str {
        match state {
            refcheck::WorktreeState::Synced => "SYNCED",
            refcheck::WorktreeState::LocalEdits => "LOCAL_EDITS",
            refcheck::WorktreeState::Detached { .. } => "DETACHED",
            refcheck::WorktreeState::Divergent => "DIVERGENT",
            refcheck::WorktreeState::Unavailable => "UNAVAILABLE",
            refcheck::WorktreeState::StaleEntry => "STALE_ENTRY",
        }
    };
    let branch_label = |b: &Option<String>| -> String {
        match b.as_deref() {
            None | Some("HEAD") => "(detached)".to_string(),
            Some(b) => b.to_string(),
        }
    };
    for report in &summary.reports {
        if json {
            println!(
                "wt={} branch={} head={} state={} staged={} unstaged={} untracked={}",
                report.path.display(),
                branch_label(&report.branch),
                report.head_commit.as_deref().unwrap_or("(none)"),
                state_of(&report.state),
                report.staged,
                report.unstaged,
                report.untracked,
            );
            continue;
        }
        let branch = &branch_label(&report.branch);
        let head = report
            .head_commit
            .as_deref()
            .map(|h| &h[..h.len().min(12)])
            .unwrap_or("(none)");
        println!();
        println!("  {} [{branch}@{head}]", report.path.display());
        println!("      state: {}", state_of(&report.state));
        if report.staged + report.unstaged + report.untracked > 0 {
            println!(
                "      diffs: {} staged, {} unstaged, {} untracked",
                report.staged, report.unstaged, report.untracked
            );
        }
        for note in &report.notes {
            println!("      note: {note}");
        }
    }

    if summary.divergent.is_empty() && summary.unavailable.is_empty() {
        println!();
        println!("preflight: OK — no divergent or uninspectable worktree");
        Ok(())
    } else if !summary.divergent.is_empty() {
        println!();
        println!(
            "preflight: {} divergent worktree(s) — see notes above; nothing was modified",
            summary.divergent.len()
        );
        Err("preflight found divergent worktree(s)".into())
    } else {
        println!();
        println!(
            "preflight: {} uninspectable worktree(s) (pruned/stale paths) — see notes above; \
             nothing was modified",
            summary.unavailable.len()
        );
        Err("preflight found uninspectable worktree(s)".into())
    }
}

/// Guarded branch advance (Checkpoint 1): `cargo xtask ref-move <branch>
/// <new-oid> [--allow-after-detach]`. Refuses while a live linked worktree has
/// the branch checked out (or, with the flag, detaches those worktrees first —
/// files and index are never touched) and only then calls `git update-ref`.
fn cmd_ref_move(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    if args.len() < 2 {
        return Err("usage: cargo xtask ref-move <branch> <new-oid> [--allow-after-detach]".into());
    }
    let branch = &args[0];
    let new_oid = &args[1];
    let allow_after_detach = args[2..].iter().any(|a| a == "--allow-after-detach");
    for arg in &args[2..] {
        if arg != "--allow-after-detach" {
            return Err(format!("unknown ref-move option: {arg}").into());
        }
    }
    let cwd = std::env::current_dir()?;
    let report = refcheck::move_ref_safely(&cwd, branch, new_oid, allow_after_detach)?;
    println!("{report}");
    Ok(())
}

/// Render the desktop's look to a PNG without booting anything:
/// `cargo xtask desktop-preview --out frame.png [--format bgr|rgb]`.
///
/// The frame is the one the session composes — wallpaper, top bar, the
/// terminal window focused, the system-info window below it, the pointer —
/// drawn by the same pure modules the kernel uses. It is how a change to the
/// look is looked at before a guest has booted, and what a reviewer opens
/// when a screenshot is worth more than a diff.
///
/// `--format` names the pixel layout the frame is composed in; both GOP
/// layouts produce the same picture, which is the point of the flag.
fn cmd_desktop_preview(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut out: Option<std::path::PathBuf> = None;
    let mut format = aios_text_render::PixelFormat::GOP_BGR;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--out" => {
                i += 1;
                let path = args
                    .get(i)
                    .ok_or("--out requires a file path")?;
                out = Some(std::path::PathBuf::from(path));
            }
            "--format" => {
                i += 1;
                let name = args.get(i).ok_or("--format requires bgr or rgb")?;
                format = match name.as_str() {
                    "bgr" => aios_text_render::PixelFormat::GOP_BGR,
                    "rgb" => aios_text_render::PixelFormat::GOP_RGB,
                    other => return Err(format!("unsupported pixel format: {other}").into()),
                };
            }
            other => return Err(format!("unknown desktop-preview option: {other}").into()),
        }
        i += 1;
    }
    let out = out.ok_or("usage: cargo xtask desktop-preview --out PATH [--format bgr|rgb]")?;

    let data = desktop_preview::SAMPLE_DATA;
    let rgb = desktop_preview::render_desktop_rgb(format, &data);
    let png = png::encode_rgb(
        desktop_preview::SCREEN_W as u32,
        desktop_preview::SCREEN_H as u32,
        &rgb,
    )?;
    std::fs::write(&out, &png)?;
    println!(
        "desktop-preview: {}x{} {} ({} bytes)",
        desktop_preview::SCREEN_W,
        desktop_preview::SCREEN_H,
        out.display(),
        png.len()
    );
    Ok(())
}

/// Convert a QEMU `screendump` (binary PPM) to PNG:
/// `cargo xtask ppm-to-png --in screen.ppm --out screen.png`.
///
/// The desktop smoke path captures the guest's framebuffer through the QEMU
/// monitor, which writes PPM; a PNG is what a person can open. The conversion
/// is lossless — the stored-deflate encoder changes the container, not the
/// pixels — so a screenshot stays evidence.
fn cmd_ppm_to_png(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut input: Option<std::path::PathBuf> = None;
    let mut out: Option<std::path::PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--in" => {
                i += 1;
                input = Some(std::path::PathBuf::from(
                    args.get(i).ok_or("--in requires a file path")?,
                ));
            }
            "--out" => {
                i += 1;
                out = Some(std::path::PathBuf::from(
                    args.get(i).ok_or("--out requires a file path")?,
                ));
            }
            other => return Err(format!("unknown ppm-to-png option: {other}").into()),
        }
        i += 1;
    }
    let input = input.ok_or("usage: cargo xtask ppm-to-png --in PPM --out PNG")?;
    let out = out.ok_or("usage: cargo xtask ppm-to-png --in PPM --out PNG")?;

    let bytes = std::fs::read(&input)?;
    let (width, height, rgb) = png::decode_ppm(&bytes)?;
    let encoded = png::encode_rgb(width, height, &rgb)?;
    std::fs::write(&out, &encoded)?;
    println!(
        "ppm-to-png: {width}x{height} {} -> {} ({} bytes)",
        input.display(),
        out.display(),
        encoded.len()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The subcommand must emit what the boot path emits, and must not write
    /// over anything that already exists.
    #[test]
    fn writable_fixture_emits_the_boot_paths_pristine_volume() {
        let dir = run::temp_base().join(format!("aios-writable-fixture-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create fixture dir");
        let out = dir.join("empty.img");
        std::fs::remove_file(&out).ok();

        cmd_writable_fixture(&["--out".to_string(), out.display().to_string()])
            .expect("emit the fixture");
        assert_eq!(
            std::fs::read(&out).expect("read back"),
            fatfs_fixture::build_empty_writable(),
            "the emitted bytes are not what qemu.rs writes for a fresh run"
        );

        let overwrite = cmd_writable_fixture(&["--out".to_string(), out.display().to_string()]);
        assert!(
            overwrite.is_err(),
            "the subcommand overwrote an existing file"
        );
        assert!(
            cmd_writable_fixture(&[]).is_err(),
            "missing --out was accepted"
        );
        assert!(
            cmd_writable_fixture(&["--nope".to_string()]).is_err(),
            "an unknown flag was accepted"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn accel_flag_pins_the_accelerator_and_rejects_others() {
        let mut config = qemu::QemuConfig::default();
        let over = apply_machine_args(&mut config, &["--accel".to_string(), "kvm".to_string()])
            .expect("parse --accel");
        assert_eq!(config.accel, qemu::Accel::Kvm);
        // The pin is recorded so `AIOS_ACCEL` cannot override an explicit flag.
        assert_eq!(over.accel, Some(qemu::Accel::Kvm));
        assert!(
            config.cpu_model.is_some(),
            "a kvm run must carry a -cpu model"
        );

        // A name that is not an accelerator this harness supports is refused,
        // never silently downgraded to TCG.
        assert!(
            apply_machine_args(&mut config, &["--accel".to_string(), "hvf".to_string()]).is_err()
        );
        assert!(apply_machine_args(&mut config, &["--accel".to_string()]).is_err());
    }

    #[test]
    fn vfio_argument_only_updates_launch_config() {
        let mut config = qemu::QemuConfig::default();
        apply_machine_args(
            &mut config,
            &["--vfio".to_string(), "0000:01:00.0".to_string()],
        )
        .expect("parse VFIO launch argument");
        assert_eq!(config.vfio_bdf.as_deref(), Some("0000:01:00.0"));
        assert!(apply_machine_args(&mut config, &["--vfio".to_string()]).is_err());
    }

    #[test]
    fn soak1_pins_one_cpu_and_records_the_pin() {
        let mut config = qemu::QemuConfig::default();
        let mut over = MachineOverrides::default();

        config.cpus = 8;
        pin_soak1(&mut config, &mut over);

        assert_eq!(config.cpus, 1, "soak1 must not inherit a wider CPU count");
        // The recorded pin is what stops `AIOS_SMP` from widening it later.
        assert_eq!(
            over.smp,
            Some(1),
            "soak1 must mark the CPU count as pinned so env defaults skip it"
        );
    }

    #[test]
    fn a_pinned_count_is_not_overwritten_by_env_defaults() {
        // `apply_env_defaults` only fills in what the command line left
        // implicit, so a pinned count survives it even if the environment
        // names a different one.
        let mut config = qemu::QemuConfig::default();
        let mut over = MachineOverrides::default();
        pin_soak1(&mut config, &mut over);
        apply_env_defaults(&mut config, &over).expect("env defaults");
        assert_eq!(config.cpus, 1);
    }

    // ------------------------------------ `log-verdict`: re-certification door
    //
    // This door is what a retained boot is judged by after the fact, so the four
    // shapes below are not parser exercises — they are the cases where a run's
    // bytes are the only evidence left.

    /// A boot that ran the battery, reported it, and ended on a newline.
    const WHOLE_PASS: &str = "\
Hardware discovery complete.
Boot shell ready.
[TEST:BEGIN] boot
[TEST:PASS] boot
[TEST:BEGIN] ring3_entry
[TEST:PASS] ring3_entry
[TEST:SUITE_COMPLETE] passed=2 failed=0
";

    /// Retain the fixture log under a name that identifies the test that left
    /// it, since an assertion that fires before the cleanup keeps the directory.
    fn verdict_log(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let dir = run::temp_base().join(format!(
            "aios-logverdict-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create door fixture dir");
        let path = dir.join("serial.log");
        std::fs::write(&path, bytes).expect("write door fixture log");
        path
    }

    /// The control the refusals are measured against: a whole log whose markers
    /// say the suite finished does re-certify.
    #[test]
    fn log_verdict_certifies_a_whole_successful_log() {
        let path = verdict_log("whole", WHOLE_PASS.as_bytes());
        cmd_log_verdict(&[path.display().to_string()])
            .expect("a whole, passing log must re-certify as PASS");
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    /// The fail-open this batch closes: `parse_serial_log` reports what the
    /// markers say and nothing about how the bytes end, so a log cut mid-line —
    /// `[TEST:SUITE_COMPLETE]` and all — used to re-certify as PASS.
    #[test]
    fn log_verdict_refuses_a_torn_tail() {
        let torn = WHOLE_PASS.trim_end_matches('\n');
        assert!(!torn.ends_with('\n'), "the fixture has to end mid-line");
        let path = verdict_log("torn", torn.as_bytes());
        let reason = cmd_log_verdict(&[path.display().to_string()])
            .expect_err("a log torn mid-line must not re-certify");
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
        let reason = reason.to_string();
        assert!(
            reason.contains("truncated"),
            "the refusal has to name the clause; got {reason}"
        );
    }

    /// A suite that never printed its completion line did not finish, however
    /// many PASS markers preceded the cut.
    #[test]
    fn log_verdict_refuses_a_missing_completion() {
        let no_complete = WHOLE_PASS.replace("[TEST:SUITE_COMPLETE] passed=2 failed=0\n", "");
        let path = verdict_log("no-complete", no_complete.as_bytes());
        let reason = cmd_log_verdict(&[path.display().to_string()])
            .expect_err("an unfinished suite must not re-certify");
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
        let reason = reason.to_string();
        assert!(
            reason.contains("suite-complete"),
            "the refusal has to name the clause; got {reason}"
        );
    }

    /// A `[TEST:FAIL]` in the retained bytes outranks every PASS around it.
    #[test]
    fn log_verdict_refuses_a_failure_marker() {
        let failed = WHOLE_PASS
            .replace(
                "[TEST:PASS] ring3_entry",
                "[TEST:FAIL] ring3_entry reason=\"content mismatch\"",
            )
            .replace("passed=2 failed=0", "passed=1 failed=1");
        let path = verdict_log("failure", failed.as_bytes());
        let reason = cmd_log_verdict(&[path.display().to_string()])
            .expect_err("a failed case must not re-certify");
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
        let reason = reason.to_string();
        assert!(
            reason.contains("failure marker"),
            "the refusal has to name the clause; got {reason}"
        );
    }
}
