//! QEMU launch configuration and execution.
//!
//! Every VM run is launched in its own process group (see
//! [`crate::process::ChildGuard`]) so the harness can terminate and reap only
//! that run's QEMU process tree — and so that it *always* does, on every exit
//! path including panics. All writable artifacts — the disk image, OVMF
//! variables, scratch disk, serial log and manifest — live together in a unique
//! directory owned by [`RunEnv`], which validates them with
//! [`crate::run::verify_artifact`] before they are trusted.
//!
//! QEMU is resolved, in order, from:
//!   1. the `QEMU` environment variable,
//!   2. `qemu-system-x86_64` found on `PATH`,
//!   3. the `QEMU_FALLBACK` environment variable,
//!   4. `$AIOS_TOOLS/bin/qemu-system-x86_64` (default `~/aios-tools/bin`),
//!   5. `$AIOS_TOOLS/src/qemu-build/qemu-system-x86_64-unsigned`.
//!
//! Firmware/bios data directories are discovered the same way. No hard-coded
//! per-user path is used: every absolute path comes from `HOME`, `AIOS_TOOLS`,
//! `QEMU`, `QEMU_FALLBACK`, `QEMU_BIOS_DIR` or `OVMF_DIR`. `source_guards`
//! fails the host suite the moment one creeps back in.

use crate::machine::{BootMode, MachineProfile};
use crate::process::ChildGuard;
use crate::run::RunContext;
use crate::timeout::TimeoutBudget;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::Duration;

/// The canonical QEMU binary name for this target.
pub const X86_64_QEMU: &str = "qemu-system-x86_64";

/// Environment variable naming the QEMU binary.
pub const QEMU_ENV: &str = "QEMU";
/// Environment variable naming a fallback QEMU binary.
pub const QEMU_FALLBACK_ENV: &str = "QEMU_FALLBACK";
/// Environment variable naming the QEMU data directory (the one holding
/// `pc-bios`, passed to `-L`).
pub const QEMU_BIOS_DIR_ENV: &str = "QEMU_BIOS_DIR";
/// Environment variable naming the OVMF firmware directory (`code.fd`,
/// `vars.fd`).
pub const OVMF_DIR_ENV: &str = "OVMF_DIR";
/// Environment variable naming the local `aios-tools` checkout.
pub const AIOS_TOOLS_ENV: &str = "AIOS_TOOLS";

/// The `fw_cfg` item that tells the guest which boot the machine asked for.
/// The kernel reads the same name (`kernel/src/bootcfg.rs`); a host test holds
/// the two together so they cannot drift apart.
pub const BOOT_FW_CFG_NAME: &str = "opt/aios.boot";

/// The value that asks the guest for a desktop boot: no self-test battery, the
/// session right after init.
pub const BOOT_FW_CFG_DESKTOP: &str = "desktop";

/// Environment variable selecting the QEMU accelerator (opt-in; see [`Accel`]).
pub const AIOS_ACCEL_ENV: &str = "AIOS_ACCEL";

/// Environment variable overriding the CPU model used with [`Accel::Kvm`].
pub const AIOS_KVM_CPU_ENV: &str = "AIOS_KVM_CPU";

/// The QEMU accelerator a run boots under.
///
/// TCG is the default and the only one every host can run: the harness has
/// always booted under it, and every budget, artifact and baseline on record
/// was produced that way. KVM is opt-in (`--accel kvm` / `AIOS_ACCEL=kvm`) and
/// only meaningful on a Linux host with `/dev/kvm`; it is what makes a
/// closer-to-hardware latency measurement possible without changing what the
/// default run does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Accel {
    /// QEMU's TCG emulation (default).
    #[default]
    Tcg,
    /// Linux KVM hardware virtualisation.
    Kvm,
}

impl Accel {
    /// The `accel=` value for `-machine`.
    pub fn as_str(self) -> &'static str {
        match self {
            Accel::Tcg => "tcg",
            Accel::Kvm => "kvm",
        }
    }

    /// Parse an accelerator name. Unknown names are an error rather than a
    /// silent fallback to TCG: a typo in `--accel` must not quietly produce a
    /// run that claims to be a hardware-virtualised measurement.
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "tcg" => Ok(Accel::Tcg),
            "kvm" => Ok(Accel::Kvm),
            other => Err(format!(
                "unsupported accelerator: {other} (expected tcg or kvm)"
            )),
        }
    }

    /// Read [`AIOS_ACCEL_ENV`]. Unset or empty means the default, TCG.
    pub fn from_env() -> Result<Self, String> {
        match std::env::var(AIOS_ACCEL_ENV) {
            Ok(value) if !value.trim().is_empty() => Self::parse(&value),
            _ => Ok(Accel::Tcg),
        }
    }
}

/// The CPU model a KVM run boots with: `host`, unless [`AIOS_KVM_CPU_ENV`]
/// names another one.
///
/// KVM needs this spelled out. The argv has never carried a `-cpu`, so under
/// TCG the machine's own default model is used and the default path stays
/// byte-identical; under KVM that same default is a minimal model, while the
/// point of the opt-in is that the guest sees the host's real CPU.
pub fn kvm_cpu_model_from_env() -> String {
    std::env::var(AIOS_KVM_CPU_ENV)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "host".to_string())
}

/// Display mode for QEMU execution.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum DisplayMode {
    /// Headless execution: `-display none -monitor none` (default).
    #[default]
    Headless,
    /// Native graphical window: `-display cocoa` on macOS.
    Cocoa,
    /// Headless execution with monitor enabled for screendump capture.
    Screendump(PathBuf),
}

/// QEMU launch configuration.
#[derive(Debug, Clone)]
pub struct QemuConfig {
    pub cpus: u32,
    pub memory_mb: u32,
    pub machine: String,
    pub display: DisplayMode,
    pub virtio_block: bool,
    pub virtio_net: bool,
    /// Mount a disposable FAT32 fixture on a third virtio-blk function
    /// (read-only), so the guest can open known files through the real
    /// VirtIO -> block -> FAT32 -> VFS stack. Off by default: the existing
    /// profiles stay byte-identical.
    pub virtio_fatfs: bool,
    /// Mount a disposable, empty, *writable* FAT32 fixture on a fourth
    /// virtio-blk function, for the persistent-write checkpoint. Off by
    /// default; independent of `virtio_fatfs`.
    pub virtio_fatfs_rw: bool,
    /// Mount a disposable exFAT fixture (see `crate::exfat_fixture`) on a
    /// read-only virtio-blk function, for the exFAT arm of the guest's
    /// filesystem gate. Off by default; independent of `virtio_fatfs`.
    pub virtio_exfat: bool,
    /// Mount a disposable, empty, *writable* exFAT volume on a further
    /// virtio-blk function, for the writable-exFAT arm of the guest's
    /// filesystem gate (STORAGE-4). Off by default; independent of
    /// `virtio_exfat`.
    pub virtio_exfat_rw: bool,
    /// Attach QEMU's educational PCI device (`-device edu`).
    pub edu: bool,
    /// Attach QEMU's PCI test device (`-device pci-testdev`).
    pub pci_testdev: bool,
    /// Attach the AMD Raphael iGPU stand-in (`-device amd-gfx-standin`), only
    /// present in the patched QEMU `scripts/build-qemu-amdgpu-standin.sh`
    /// builds.
    pub amd_gfx_standin: bool,
    /// Attach the NVIDIA GA102 GSP-RM stand-in (`-device nv-gsp-standin`),
    /// only present in the patched QEMU the same script builds. A stock QEMU
    /// rejects the argument, which is the intended signal.
    pub nv_gsp_standin: bool,
    /// Attach an Intel IOMMU (VT-d) via `-device intel-iommu,intremap=on`.
    pub iommu: bool,
    /// Attach an AMD IOMMU (AMD-Vi) via `-device amd-iommu`.
    pub amd_iommu: bool,
    /// Ask the guest for a desktop boot: `-fw_cfg name=opt/aios.boot,string=desktop`,
    /// which makes the kernel skip the self-test battery and start the session
    /// right after init. Off by default, so every other run's command line is
    /// byte-identical to what it was.
    pub boot_desktop: bool,
    /// Append one VFIO passthrough device. This is launch configuration only;
    /// the harness performs no host-side binding or device setup.
    pub vfio_bdf: Option<String>,
    /// Which QEMU accelerator boots this run. Defaults to [`Accel::Tcg`]; set it
    /// through [`QemuConfig::set_accel`] so the CPU model follows.
    pub accel: Accel,
    /// The `-cpu` model for this run, or `None` to let the machine decide.
    /// Only [`Accel::Kvm`] pins one (see [`kvm_cpu_model_from_env`]).
    pub cpu_model: Option<String>,
    pub scratch_mb: u32,
    pub serial_log: Option<PathBuf>,
    /// Operator-pinned total budget (`--timeout`, `AIOS_QEMU_TIMEOUT`).
    /// `None` means "derive it" — see [`QemuConfig::budget`].
    pub timeout_secs: Option<u64>,
    /// How many tests this configuration's suite is expected to contain.
    /// `None` falls back to [`crate::timeout::DEFAULT_EXPECTED_TESTS`]. It is a
    /// *budget* input only: the run is never failed for containing a different
    /// number of tests.
    pub expected_tests: Option<u32>,
}

impl Default for QemuConfig {
    fn default() -> Self {
        Self {
            cpus: 1,
            memory_mb: 2048,
            machine: "pc".to_string(),
            display: DisplayMode::Headless,
            virtio_block: true,
            virtio_net: true,
            virtio_fatfs: false,
            virtio_fatfs_rw: false,
            virtio_exfat: false,
            virtio_exfat_rw: false,
            edu: false,
            pci_testdev: false,
            amd_gfx_standin: false,
            nv_gsp_standin: false,
            iommu: false,
            amd_iommu: false,
            boot_desktop: false,
            vfio_bdf: None,
            accel: Accel::Tcg,
            cpu_model: None,
            scratch_mb: 16,
            serial_log: None,
            timeout_secs: None,
            expected_tests: None,
        }
    }
}

impl QemuConfig {
    /// Select the accelerator, and with it the CPU model.
    ///
    /// The single place the pairing is decided, so a config can never end up
    /// asking for KVM with no `-cpu` or for TCG with a stray one.
    pub fn set_accel(&mut self, accel: Accel) {
        self.accel = accel;
        self.cpu_model = match accel {
            Accel::Tcg => None,
            Accel::Kvm => Some(kvm_cpu_model_from_env()),
        };
    }

    /// Apply settings from a machine profile.
    pub fn apply_profile(&mut self, profile: &MachineProfile) {
        self.cpus = profile.cpus;
        self.memory_mb = profile.memory_mb;
        self.machine = profile.machine.clone();
        self.virtio_block = profile.devices.virtio_block;
        self.virtio_net = profile.devices.virtio_net;
        self.virtio_fatfs = profile.devices.virtio_fatfs;
        self.virtio_fatfs_rw = profile.devices.virtio_fatfs_rw;
        self.virtio_exfat = profile.devices.virtio_exfat;
        self.virtio_exfat_rw = profile.devices.virtio_exfat_rw;
        self.edu = profile.devices.edu;
        self.pci_testdev = profile.devices.pci_testdev;
        self.amd_gfx_standin = profile.devices.amd_gfx_standin;
        self.nv_gsp_standin = profile.devices.nv_gsp_standin;
        self.iommu = profile.devices.iommu;
        self.amd_iommu = profile.devices.amd_iommu;
        self.boot_desktop = profile.boot == BootMode::Desktop;
        self.expected_tests = profile.expected_tests;
        if let Some(disp) = &profile.display {
            match disp.as_str() {
                "cocoa" | "gui" => self.display = DisplayMode::Cocoa,
                "none" | "headless" => self.display = DisplayMode::Headless,
                _ => {}
            }
        }
    }

    /// The wall-clock budget for this run: total plus the inactivity clock.
    ///
    /// A pinned `timeout_secs` (`--timeout` / `AIOS_QEMU_TIMEOUT`) sets the
    /// total exactly and only clamps the derived inactivity clock; otherwise
    /// both are derived from the CPU count and the expected test count.
    pub fn budget(&self) -> TimeoutBudget {
        let inputs = crate::timeout::BudgetInputs::from_env(
            self.cpus,
            self.expected_tests
                .unwrap_or(crate::timeout::DEFAULT_EXPECTED_TESTS),
        );
        match self.timeout_secs {
            Some(secs) => TimeoutBudget::pinned(secs, &inputs),
            None => TimeoutBudget::derive(&inputs),
        }
    }

    /// The total wall-clock budget for this run.
    ///
    /// Only the total: callers that monitor a run need [`QemuConfig::budget`].
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn timeout(&self) -> Duration {
        self.budget().total
    }
}

/// A per-run, isolated execution environment.
///
/// All writable files (`disk.img`, `ovmf-vars.fd`, `scratch.img`, `serial.log`,
/// `qemu.pid`, `manifest.txt`) live inside the [`RunContext`] directory, which
/// is created empty, is unique per run, and is removed when the `RunEnv` is
/// dropped (unless `--keep-artifacts` was passed). The OVMF *code* firmware is
/// read-only and may be shared across runs; only the OVMF *variables* (NVRAM)
/// are copied per run.
///
/// The `serial.log` path is never pre-created: QEMU opens it, so the harness
/// never parses a log that pre-existed from another run.
pub struct RunEnv {
    /// Backing run context; dropping it removes every file within.
    pub run: RunContext,
    /// Writable copy of the built disk image for this run.
    pub disk_img: PathBuf,
    /// Writable copy of the OVMF variables (NVRAM) for this run.
    pub ovmf_vars: PathBuf,
    /// Fresh scratch disk used for virtio-block tests.
    pub scratch_img: PathBuf,
    /// Second scratch disk, attached read-only so the guest sees a device
    /// advertising `VIRTIO_BLK_F_RO`.
    pub scratch_ro_img: PathBuf,
    /// Disposable FAT32 fixture image for the filesystem gate, attached
    /// read-only on a third virtio-blk function. Absent for profiles that do
    /// not enable it.
    pub fatfs_img: PathBuf,
    /// Disposable, empty, writable FAT32 image for `virtio_fatfs_rw`.
    /// Absent for profiles that do not enable it. Normally rebuilt fresh
    /// every run like every other disposable image; the two-boot
    /// persistence demo is the one caller that copies an *existing* image
    /// in via `AIOS_FATFS_RW_REUSE` instead of letting this be rebuilt
    /// empty (see `prepare`).
    pub fatfs_rw_img: PathBuf,
    /// Disposable exFAT fixture image for the exFAT arm of the filesystem
    /// gate, attached read-only. Absent for profiles that do not enable it.
    pub exfat_img: PathBuf,
    /// Disposable, empty, writable exFAT image for the writable-exFAT arm of
    /// the filesystem gate (STORAGE-4). Absent for profiles that do not
    /// enable it.
    pub exfat_rw_img: PathBuf,
    /// Serial capture log — created by QEMU, never pre-existing.
    pub serial_log: PathBuf,
}

impl RunEnv {
    /// Create a fresh, fully isolated run environment booting the *pristine*
    /// build image.
    ///
    /// Requires a built `disk.img` in the resolved Cargo target directory and
    /// an OVMF firmware directory
    /// (see [`find_ovmf_dir`]). The per-run copy is verified against the
    /// provenance sidecar before launch: a missing or mismatched record is a
    /// hard error (this run cannot certify what it is about to execute).
    pub fn prepare(config: &QemuConfig) -> Result<Self, Box<dyn std::error::Error>> {
        let root = crate::build::project_root();
        let paths = crate::provenance::ArtifactPaths::resolve(&root);
        let target = &paths.disk_image;
        if !target.exists() {
            return Err(format!(
                "{} not found; run `cargo xtask build` first",
                target.display()
            )
            .into());
        }

        let env = Self::prepare_from(config, target)?;

        // The image about to be booted must match the provenance record the
        // build wrote next to it in the resolved Cargo target directory, and
        // must still be the image of the *current* source: a source change or a
        // moved ref since the build refuses the launch instead of relabeling
        // old artifacts as new source.
        let sidecar = &paths.disk_provenance;
        crate::provenance::verify_boot_disk(&env.disk_img, sidecar)
            .map_err(|e| -> Box<dyn std::error::Error> { format!("provenance: {e}").into() })?;
        crate::provenance::verify_source_identity(&root, sidecar).map_err(
            |e| -> Box<dyn std::error::Error> { format!("source identity: {e}").into() },
        )?;
        Ok(env)
    }

    /// Create a fresh, fully isolated run environment booting an *explicit*
    /// source image instead of the pristine resolved-target `disk.img`.
    ///
    /// Used by the two-boot verifier (Checkpoint 4): the verifier boots the
    /// same bytes its writer left behind, so it skips the pristine sidecar
    /// check and instead trusts the caller's two-boot guard ([`crate::twoboot`])
    /// to have certified the source shelf already.
    pub fn prepare_from(
        config: &QemuConfig,
        source_disk: &Path,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let run = RunContext::create()?;

        let disk_img = run.disk_image();
        let ovmf_vars = run.ovmf_vars();
        let scratch_img = run.scratch_image();
        let scratch_ro_img = run.scratch_ro_image();
        let fatfs_img = run.scratch_fatfs_image();
        let fatfs_rw_img = run.scratch_fatfs_rw_image();
        let exfat_img = run.scratch_exfat_image();
        let exfat_rw_img = run.scratch_exfat_rw_image();
        let serial_log = run.serial_log();

        if !source_disk.exists() {
            return Err(format!("boot image not found: {}", source_disk.display()).into());
        }
        fs::copy(source_disk, &disk_img).map_err(|e| format!("copy disk image to run dir: {e}"))?;

        let ovmf_dir = find_ovmf_dir()?;
        let vars_src = ovmf_dir.join("vars.fd");
        if !vars_src.exists() {
            return Err(format!("OVMF vars firmware not found: {}", vars_src.display()).into());
        }
        fs::copy(&vars_src, &ovmf_vars)?;

        create_scratch_disk(&scratch_img, config.scratch_mb, DISK_ID_RW)?;
        // Created writable here; QEMU opens it with readonly=on, which is what
        // makes the device advertise VIRTIO_BLK_F_RO to the guest.
        create_scratch_disk(&scratch_ro_img, config.scratch_mb, DISK_ID_RO)?;

        if config.virtio_fatfs {
            create_fatfs_fixture(&fatfs_img)?;
        }

        if config.virtio_exfat {
            create_exfat_fixture(&exfat_img)?;
        }

        if config.virtio_exfat_rw {
            // Disposable, empty, writable exFAT volume for the STORAGE-4
            // write gate: fresh every run like every other disposable image.
            fs::write(&exfat_rw_img, crate::exfat_fixture::build_empty_writable())?;
        }

        if config.virtio_fatfs_rw {
            // `AIOS_FATFS_RW_REUSE=<path>` copies an existing image in
            // instead of building a fresh empty one -- the one hook the
            // two-boot persistence demo needs: VM A's image, after it
            // wrote and closed (flushed) a file, becomes VM B's starting
            // image, not a freshly regenerated empty volume. Every other
            // caller (ordinary `xtask test` runs) leaves this unset and
            // gets the same fresh-disposable-image behavior every other
            // fixture already has.
            match std::env::var("AIOS_FATFS_RW_REUSE") {
                Ok(reuse_path) if !reuse_path.is_empty() => {
                    fs::copy(&reuse_path, &fatfs_rw_img)
                        .map_err(|e| format!("AIOS_FATFS_RW_REUSE: copy {reuse_path}: {e}"))?;
                }
                _ => {
                    fs::write(&fatfs_rw_img, crate::fatfs_fixture::build_empty_writable())?;
                }
            }
        }

        // Belt and braces: the run directory is brand new, but if a previous
        // process died between creating the dir and opening the log, a leftover
        // file must not be mistaken for this run's output.
        run.prepare_serial_log()?;

        Ok(Self {
            run,
            disk_img,
            ovmf_vars,
            scratch_img,
            scratch_ro_img,
            fatfs_img,
            fatfs_rw_img,
            exfat_img,
            exfat_rw_img,
            serial_log,
        })
    }

    /// Keep the run directory after the run ends (`--keep-artifacts`).
    pub fn keep_artifacts(&mut self) {
        self.run.keep_artifacts();
    }
}

/// A running QEMU owned by the harness.
///
/// The VM is launched as the leader of its own process group and is wrapped in
/// a [`ChildGuard`], so dropping, returning early, panicking or aborting all
/// terminate and reap the whole VM tree.
///
/// `guard` is declared before `_lock` so `Drop` terminates and reaps QEMU
/// *before* the QEMU mutual-exclusion lock is released: a concurrent run must
/// not be allowed to boot until this guest is fully gone.
pub struct QemuProcess {
    guard: ChildGuard,
    /// Held for the entire lifetime of the guest; released after QEMU.
    _lock: crate::lock::GuestSlot,
    /// Exact argv the VM was launched with (recorded in the run dir).
    #[allow(dead_code)]
    pub argv: Vec<String>,
    /// Resolved QEMU binary.
    #[allow(dead_code)]
    pub qemu_bin: PathBuf,
}

impl QemuProcess {
    /// Process id of the QEMU process (== its process-group id).
    #[allow(dead_code)]
    pub fn id(&self) -> u32 {
        self.guard.id()
    }

    /// Wait up to `timeout` for the VM to exit on its own.
    pub fn wait_timeout(&mut self, timeout: Duration) -> std::io::Result<Option<ExitStatus>> {
        self.guard.wait_timeout(timeout)
    }

    /// Block until the VM exits on its own.
    pub fn wait(&mut self) -> std::io::Result<ExitStatus> {
        self.guard.wait()
    }

    /// Terminate the VM's process group and reap it. Idempotent.
    pub fn terminate(&mut self) -> std::io::Result<()> {
        self.guard.terminate()
    }

    /// Exit status, when the VM has already been reaped.
    #[allow(dead_code)]
    pub fn status(&self) -> Option<ExitStatus> {
        self.guard.status()
    }
}

/// Build the exact QEMU argv for a run.
///
/// Pure: every path and every flag is derived from the arguments, so the CPU
/// count, machine type, device set and per-run artifact paths can be asserted
/// on the host without launching a VM.
pub fn build_qemu_args(
    config: &QemuConfig,
    env: &RunEnv,
    qemu_bin: &Path,
    ovmf_dir: &Path,
    bios_dir: Option<&Path>,
) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();

    if let Some(bios) = bios_dir {
        args.push("-L".to_string());
        args.push(bios.to_string_lossy().into_owned());
    }

    let (disp_flag, mon_flag) = match &config.display {
        DisplayMode::Headless => ("none".to_string(), "none".to_string()),
        DisplayMode::Cocoa => ("cocoa".to_string(), "none".to_string()),
        DisplayMode::Screendump(_) => ("none".to_string(), "stdio".to_string()),
    };

    args.extend([
        "-machine".to_string(),
        if config.iommu || config.amd_iommu {
            format!(
                "{},accel={},kernel-irqchip=split",
                config.machine,
                config.accel.as_str()
            )
        } else {
            format!("{},accel={}", config.machine, config.accel.as_str())
        },
        "-m".to_string(),
        config.memory_mb.to_string(),
        "-smp".to_string(),
        config.cpus.to_string(),
        "-display".to_string(),
        disp_flag,
        "-monitor".to_string(),
        mon_flag,
        "-no-reboot".to_string(),
        "-drive".to_string(),
        format!(
            "if=pflash,format=raw,readonly=on,file={}",
            ovmf_dir.join("code.fd").display()
        ),
        "-drive".to_string(),
        format!("if=pflash,format=raw,file={}", env.ovmf_vars.display()),
        "-drive".to_string(),
        format!("file={},format=raw,if=ide", env.disk_img.display()),
    ]);

    // A desktop boot is asked for through fw_cfg rather than through a device:
    // the kernel reads `opt/aios.boot` before it decides whether the battery
    // runs, and a machine that was not asked carries no item at all.
    if config.boot_desktop {
        args.push("-fw_cfg".to_string());
        args.push(format!(
            "name={BOOT_FW_CFG_NAME},string={BOOT_FW_CFG_DESKTOP}"
        ));
    }

    // Only an accelerator that needs a pinned CPU model emits `-cpu`; under TCG
    // the machine default stands, exactly as before.
    if let Some(model) = &config.cpu_model {
        args.push("-cpu".to_string());
        args.push(model.clone());
    }

    if config.virtio_block {
        args.push("-device".to_string());
        args.push("virtio-blk-pci,drive=blk0".to_string());
        args.push("-drive".to_string());
        args.push(format!(
            "if=none,id=blk0,file={},format=raw",
            env.scratch_img.display()
        ));
        // A second virtio-blk function, read-only. QEMU sets
        // VIRTIO_BLK_F_RO from the drive's readonly flag, which is what lets
        // the guest prove the session refuses writes on a real RO device --
        // and, by contrast with blk0 above, that the bit is read from the
        // device rather than assumed.
        args.push("-device".to_string());
        args.push("virtio-blk-pci,drive=blkro".to_string());
        args.push("-drive".to_string());
        args.push(format!(
            "if=none,id=blkro,file={},format=raw,readonly=on",
            env.scratch_ro_img.display()
        ));
    }

    if config.virtio_fatfs {
        // A third virtio-blk function: the filesystem gate's disposable
        // fixture, attached read-only (VIRTIO_BLK_F_RO) and carrying a FAT32
        // superfloppy stamped by create_fatfs_fixture.
        args.push("-device".to_string());
        args.push("virtio-blk-pci,drive=blkfi".to_string());
        args.push("-drive".to_string());
        args.push(format!(
            "if=none,id=blkfi,file={},format=raw,readonly=on",
            env.fatfs_img.display()
        ));
    }

    if config.virtio_fatfs_rw {
        // A fourth virtio-blk function: a disposable, empty, *writable*
        // FAT32 volume for the persistent-write checkpoint. Not
        // read-only -- no `readonly=on`.
        args.push("-device".to_string());
        args.push("virtio-blk-pci,drive=blkfw".to_string());
        args.push("-drive".to_string());
        args.push(format!(
            "if=none,id=blkfw,file={},format=raw",
            env.fatfs_rw_img.display()
        ));
    }

    if config.virtio_exfat {
        // The exFAT fixture, attached read-only like the FAT32 one. Attached
        // after the FAT32 devices, so on a profile that enables only
        // `virtio_exfat` it still enumerates as device index 2 (the
        // filesystem gate's fixture slot).
        args.push("-device".to_string());
        args.push("virtio-blk-pci,drive=blkfx".to_string());
        args.push("-drive".to_string());
        args.push(format!(
            "if=none,id=blkfx,file={},format=raw,readonly=on",
            env.exfat_img.display()
        ));
    }

    if config.virtio_exfat_rw {
        // The writable exFAT volume (STORAGE-4), attached after the
        // read-only fixture so a profile with both exFAT flags enumerates it
        // as index 3. Not read-only -- no `readonly=on`.
        args.push("-device".to_string());
        args.push("virtio-blk-pci,drive=blkxw".to_string());
        args.push("-drive".to_string());
        args.push(format!(
            "if=none,id=blkxw,file={},format=raw",
            env.exfat_rw_img.display()
        ));
    }

    if config.amd_iommu {
        args.push("-device".to_string());
        args.push("amd-iommu,dma-remap=on".to_string());
    }

    if config.edu {
        args.push("-device".to_string());
        args.push("edu".to_string());
    }

    if config.pci_testdev {
        args.push("-device".to_string());
        args.push("pci-testdev".to_string());
    }

    if config.amd_gfx_standin {
        args.push("-device".to_string());
        args.push("amd-gfx-standin".to_string());
    }

    if config.nv_gsp_standin {
        args.push("-device".to_string());
        args.push("nv-gsp-standin".to_string());
    }

    if config.iommu {
        args.push("-device".to_string());
        args.push("intel-iommu,intremap=on,caching-mode=on".to_string());
    }
    if let Some(bdf) = &config.vfio_bdf {
        args.push("-device".to_string());
        args.push(format!("vfio-pci,host={bdf}"));
    }

    if config.virtio_net {
        args.push("-nic".to_string());
        args.push("user,model=virtio-net-pci".to_string());
    }

    // Operator-hooked interrupt tracing: when `AIOS_QEMU_DEBUG` is set, QEMU
    // logs every exception and CPU reset to the named file. This is the only
    // way to see where a silent early-boot triple fault lands — the kernel
    // cannot print between a fault and the reset.
    if let Ok(trace) = std::env::var("AIOS_QEMU_DEBUG") {
        if !trace.is_empty() {
            args.push("-d".to_string());
            args.push("int,cpu_reset".to_string());
            args.push("-D".to_string());
            args.push(trace);
        }
    }

    match &config.serial_log {
        Some(log) => {
            args.push("-serial".to_string());
            args.push(format!("file:{}", log.display()));
        }
        None => {
            args.push("-serial".to_string());
            args.push("stdio".to_string());
        }
    }

    // Keep the binary name in the recorded argv so an uploaded argv file is
    // self-describing.
    let mut full: Vec<String> = Vec::with_capacity(args.len() + 1);
    full.push(qemu_bin.to_string_lossy().into_owned());
    full.extend(args);
    full
}

/// Refuse a KVM run on a host that cannot provide KVM.
///
/// Cheap and host-side, so callers can run it before spending a kernel build:
/// `/dev/kvm` has to exist and be openable read+write (membership of the `kvm`
/// group is the usual reason it is not).
pub fn kvm_host_available() -> Result<(), String> {
    let kvm = Path::new("/dev/kvm");
    if !kvm.exists() {
        return Err(format!(
            "kvm is not available on this host: {} does not exist (use the default tcg)",
            kvm.display()
        ));
    }
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(kvm)
        .map(|_| ())
        .map_err(|e| {
            format!(
                "kvm is not usable on this host: cannot open {} read+write ({e})",
                kvm.display()
            )
        })
}

/// Refuse a KVM run when the resolved QEMU build does not offer KVM.
///
/// A binary built without KVM fails with a one-line message after the argv is
/// recorded, which reads like a boot failure; asking it up front keeps the
/// refusal in the harness.
fn ensure_qemu_supports_kvm(qemu_bin: &Path) -> Result<(), String> {
    let out = Command::new(qemu_bin)
        .arg("-accel")
        .arg("help")
        .output()
        .map_err(|e| {
            format!(
                "cannot ask {} which accelerators it supports ({e})",
                qemu_bin.display()
            )
        })?;
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    if !text.contains("kvm") {
        return Err(format!(
            "{} does not list kvm among its accelerators (use the default tcg)",
            qemu_bin.display()
        ));
    }
    Ok(())
}

/// Launch QEMU inside the given isolated [`RunEnv`].
///
/// The VM is placed in its own process group and wrapped in a [`ChildGuard`],
/// so it is terminated and reaped on every exit path. Its pid and exact argv
/// are recorded in the run directory for post-mortems.
///
/// **A QEMU mutual-exclusion lock is taken before the guest is spawned and held
/// until the [`QemuProcess`] is dropped** (see [`crate::lock`]). Two concurrent
/// TCG + OVMF boots stall in the firmware and never hand off to the kernel, so
/// the harness never launches a VM without holding the lock. If the previous run
/// did not release it, this call waits and retries rather than racing.
pub fn launch_qemu(
    config: &QemuConfig,
    env: &RunEnv,
) -> Result<QemuProcess, Box<dyn std::error::Error>> {
    // Refuse an impossible accelerator before taking a guest slot.
    if config.accel == Accel::Kvm {
        kvm_host_available()?;
    }

    // Take a guest slot *before* resolving the rest.
    let slots = if config.cpus >= 8 { 2 } else { 1 };
    let qemu_lock = crate::lock::GuestSlot::acquire(slots)
        .map_err(|e| -> Box<dyn std::error::Error> { format!("guest slot: {e}").into() })?;

    let qemu_bin = resolve_qemu_binary()?;
    println!("Using QEMU: {}", qemu_bin.display());
    if config.accel == Accel::Kvm {
        ensure_qemu_supports_kvm(&qemu_bin)?;
        println!(
            "Accelerator: kvm (cpu={})",
            config.cpu_model.as_deref().unwrap_or("host")
        );
    }

    let ovmf_dir = find_ovmf_dir()?;
    let code_fd = ovmf_dir.join("code.fd");
    if !code_fd.exists() {
        return Err(format!("OVMF code firmware not found: {}", code_fd.display()).into());
    }

    let bios_dir = find_qemu_bios_dir(&qemu_bin);
    let argv = build_qemu_args(config, env, &qemu_bin, &ovmf_dir, bios_dir.as_deref());

    let mut cmd = Command::new(&qemu_bin);
    cmd.args(argv.iter().skip(1));
    if config.serial_log.is_none() {
        cmd.stdout(Stdio::inherit());
        cmd.stderr(Stdio::inherit());
    } else {
        cmd.stdout(Stdio::null());
        cmd.stderr(Stdio::null());
    }

    // Launch in a new process group (PGID == PID) and take a guard: the VM
    // cannot outlive this handle.
    let guard = match ChildGuard::spawn("qemu", &mut cmd) {
        Ok(g) => g,
        Err(e) => {
            // We never spawned the guest; release the lock so a later run is not
            // blocked by a directory left behind by a failed launch.
            drop(qemu_lock);
            return Err(e.into());
        }
    };
    let pid = guard.id();

    env.run.record_pid(pid)?;
    env.run.record("qemu-argv.txt", &argv.join("\n"))?;

    println!(
        "Launched QEMU (PID={pid}, PGID={pgid}, CPUs={cpus}, RAM={ram}MB, run={run}) holding slot {lock}",
        pgid = pid,
        cpus = config.cpus,
        ram = config.memory_mb,
        run = env.run.id(),
        lock = crate::lock::lock_path().display(),
    );

    Ok(QemuProcess {
        guard,
        _lock: qemu_lock,
        argv,
        qemu_bin,
    })
}

/// Errors raised while resolving QEMU.
#[derive(Debug)]
pub enum QemuError {
    /// No usable QEMU binary could be resolved.
    BinaryNotFound,
}

impl std::fmt::Display for QemuError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            QemuError::BinaryNotFound => {
                write!(
                    f,
                    "QEMU binary not found; set the {QEMU_ENV} or {QEMU_FALLBACK_ENV} env var, \
                     put qemu-system-x86_64 on PATH, or install it under ${AIOS_TOOLS_ENV} \
                     (default ~/aios-tools/bin)"
                )
            }
        }
    }
}

impl std::error::Error for QemuError {}

/// Resolve the QEMU binary using the environment.
///
/// Order: `QEMU` → `PATH` → `QEMU_FALLBACK` → the `AIOS_TOOLS` checkout. No
/// hard-coded per-user paths.
pub fn resolve_qemu_binary() -> Result<PathBuf, QemuError> {
    resolve_qemu(
        std::env::var_os(QEMU_ENV).as_deref(),
        std::env::var_os(QEMU_FALLBACK_ENV).as_deref(),
        |cmd| which::which(cmd).ok(),
    )
    .or_else(|_| resolve_qemu_in_tools(aios_tools_root().as_deref()))
}

/// Conventional QEMU locations inside the `AIOS_TOOLS` checkout.
fn resolve_qemu_in_tools(tools: Option<&Path>) -> Result<PathBuf, QemuError> {
    let tools = tools.ok_or(QemuError::BinaryNotFound)?;
    for candidate in [
        "bin/qemu-system-x86_64",
        "src/qemu-build/qemu-system-x86_64-unsigned",
    ] {
        let path = tools.join(candidate);
        if is_executable(&path).unwrap_or(false) {
            return Ok(path);
        }
    }
    Err(QemuError::BinaryNotFound)
}

/// Pure, environment-independent core of [`resolve_qemu_binary`].
///
/// Search order: `qemu_env` path → `path_search(cmd)` (typically `PATH`) →
/// `fallback_env` path. Each candidate must exist and be executable.
pub fn resolve_qemu(
    qemu_env: Option<&OsStr>,
    fallback_env: Option<&OsStr>,
    path_search: impl Fn(&str) -> Option<PathBuf>,
) -> Result<PathBuf, QemuError> {
    if let Some(candidate) = qemu_env {
        let p = PathBuf::from(candidate);
        if is_executable(&p).unwrap_or(false) {
            return Ok(p);
        }
    }

    if let Some(p) = path_search(X86_64_QEMU) {
        if is_executable(&p).unwrap_or(false) {
            return Ok(p);
        }
    }

    if let Some(candidate) = fallback_env {
        let p = PathBuf::from(candidate);
        if is_executable(&p).unwrap_or(false) {
            return Ok(p);
        }
    }

    Err(QemuError::BinaryNotFound)
}

/// Returns true if `err` (or its source chain) is a "QEMU not found" error.
pub fn is_qemu_missing_err(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = current {
        if let Some(qe) = e.downcast_ref::<QemuError>() {
            if matches!(qe, QemuError::BinaryNotFound) {
                return true;
            }
        }
        current = e.source();
    }
    false
}

/// Check if a path is an executable file.
#[cfg(unix)]
fn is_executable(path: &Path) -> Result<bool, std::io::Error> {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::metadata(path)?;
    Ok(meta.is_file() && (meta.permissions().mode() & 0o111 != 0))
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> Result<bool, std::io::Error> {
    let meta = std::fs::metadata(path)?;
    Ok(meta.is_file())
}

/// Root of the host's AIOS tooling tree: QEMU builds, firmware, `pc-bios`.
///
/// `$AIOS_TOOLS` when set, otherwise `$HOME/aios-tools`. No host-specific path
/// is ever hard-coded.
pub fn aios_tools_root() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var(AIOS_TOOLS_ENV) {
        let dir = PathBuf::from(dir.trim());
        if !dir.as_os_str().is_empty() && dir.is_dir() {
            return Some(dir);
        }
    }
    let home = std::env::var("HOME").ok()?;
    let p = PathBuf::from(home).join("aios-tools");
    if p.is_dir() {
        Some(p)
    } else {
        None
    }
}

/// Does `dir` hold both OVMF firmware files?
pub fn has_ovmf_firmware(dir: &Path) -> bool {
    dir.join("code.fd").is_file() && dir.join("vars.fd").is_file()
}

/// Newest `edk2*-bin/x64` directory below the `AIOS_TOOLS` checkout, if any.
///
/// The edk2 release name carries a date, so sorting the candidates and taking
/// the last one picks the newest release without hard-coding a version — which
/// is what lets CI use whatever OVMF build it downloaded.
pub fn newest_edk2_dir(tools: &Path) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = fs::read_dir(tools)
        .ok()?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("edk2") && name.contains("-bin"))
        })
        .map(|path| path.join("x64"))
        .filter(|dir| has_ovmf_firmware(dir))
        .collect();

    candidates.sort();
    candidates.pop()
}

/// Look for `*/pc-bios` under `dir`, one or two levels deep.
///
/// A UTM QEMU build unpacks as `qemu-utm/qemu-<version>-utm/pc-bios`, which is
/// one directory deeper than a plain install's `pc-bios`, so walk a little
/// rather than assuming a layout.
fn find_pc_bios_under(dir: &Path) -> Option<PathBuf> {
    let direct = dir.join("pc-bios");
    if direct.is_dir() {
        return Some(direct);
    }
    for depth1 in fs::read_dir(dir).ok()?.flatten() {
        let p = depth1.path();
        if !p.is_dir() {
            continue;
        }
        let candidate = p.join("pc-bios");
        if candidate.is_dir() {
            return Some(candidate);
        }
        for depth2 in fs::read_dir(&p).ok()?.flatten() {
            let q = depth2.path();
            if q.is_dir() {
                let candidate = q.join("pc-bios");
                if candidate.is_dir() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

/// `Some(data_dir)` when `candidate` holds QEMU's BIOS files.
fn as_qemu_data_dir(candidate: &Path) -> Option<PathBuf> {
    let pc_bios = candidate.join("pc-bios");
    if pc_bios.is_dir() {
        return Some(pc_bios);
    }
    if candidate.join("vgabios.bin").is_file() {
        return Some(candidate.to_path_buf());
    }
    None
}

/// Locate the QEMU BIOS directory (the `-L` data directory).
///
/// Order: `QEMU_BIOS_DIR` → next to the QEMU binary (`share/qemu`, then
/// `pc-bios`) → `pc-bios` discovered under the `AIOS_TOOLS` root (which is how
/// the UTM QEMU layout is found without hard-coding a per-user path).
pub fn find_qemu_bios_dir(qemu_bin: &Path) -> Option<PathBuf> {
    find_qemu_bios_dir_from(
        std::env::var(QEMU_BIOS_DIR_ENV).ok().as_deref(),
        qemu_bin,
        aios_tools_root().as_deref(),
    )
}

/// The BIOS-directory search, kept free of ambient state so it can be tested
/// without depending on what happens to be installed on this host.
pub fn find_qemu_bios_dir_from(
    bios_env: Option<&str>,
    qemu_bin: &Path,
    tools: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(dir) = bios_env.map(str::trim).filter(|v| !v.is_empty()) {
        let p = PathBuf::from(dir);
        if let Some(data) = as_qemu_data_dir(&p) {
            return Some(data);
        }
        if p.is_dir() {
            return Some(p);
        }
    }

    if let Some(bindir) = qemu_bin.parent() {
        // A plain install is `<prefix>/bin/qemu-system-x86_64` with its data
        // in `<prefix>/share/qemu`; a relocatable build keeps `pc-bios` right
        // next to the binary. Both layouts are probed.
        let prefix = bindir.parent();
        let mut candidates = vec![bindir.join("share").join("qemu"), bindir.join("pc-bios")];
        if let Some(prefix) = prefix {
            candidates.push(prefix.join("share").join("qemu"));
            candidates.push(prefix.join("pc-bios"));
        }
        candidates.push(bindir.to_path_buf());

        for candidate in candidates {
            if let Some(data) = as_qemu_data_dir(&candidate) {
                return Some(data);
            }
        }
    }

    let tools = tools?;
    find_pc_bios_under(tools)
}

/// Locate the OVMF firmware directory (`code.fd` + `vars.fd`).
///
/// Order: `OVMF_DIR` → the newest `edk2*-bin/x64` under the `AIOS_TOOLS` root
/// → the historically pinned `edk2-stable202605-r1-bin/x64` layout.
pub fn find_ovmf_dir() -> Result<PathBuf, Box<dyn std::error::Error>> {
    if let Ok(dir) = std::env::var(OVMF_DIR_ENV) {
        let p = PathBuf::from(dir.trim());
        if !p.as_os_str().is_empty() {
            if has_ovmf_firmware(&p) {
                return Ok(p);
            }
            return Err(format!(
                "{OVMF_DIR_ENV} is set to '{}' but that directory has no code.fd/vars.fd",
                p.display()
            )
            .into());
        }
    }

    if let Some(tools) = aios_tools_root() {
        if let Some(dir) = newest_edk2_dir(&tools) {
            return Ok(dir);
        }
    }

    Err(format!(
        "OVMF firmware not found; set {OVMF_DIR_ENV} to the directory holding code.fd and vars.fd, \
         or unpack an edk2 release under ${AIOS_TOOLS_ENV} (default ~/aios-tools/edk2-*-bin/x64)"
    )
    .into())
}

/// Non-failing variant of [`find_ovmf_dir`] for probing availability.
#[cfg_attr(not(test), allow(dead_code))]
pub fn find_ovmf_available() -> Option<PathBuf> {
    find_ovmf_dir().ok()
}

/// Bytes of the signature sector the guest reads back to prove a real
/// virtio-blk transfer happened.
///
/// A zero-filled disk cannot prove anything: a read that silently does
/// nothing leaves a zeroed DMA buffer looking exactly like a successful read
/// of an empty sector. Each stamped sector therefore carries a magic, its own
/// LBA, and a position-dependent fill, so the guest can tell "the device
/// wrote my buffer" from "my buffer was already like that", and "it read the
/// sector I asked for" from "it read some sector".
pub const SCRATCH_MAGIC: &[u8; 8] = b"AIOSBLK0";

/// Disk id of the writable scratch disk.
pub const DISK_ID_RW: u8 = 0;
/// Disk id of the read-only scratch disk.
pub const DISK_ID_RO: u8 = 1;

/// Build the 512-byte signature for sector `lba` of disk `disk_id`.
///
/// The disk id is stamped and also mixed into the fill, so the guest can prove
/// *which device* it read, not merely that it read something. Attaching to the
/// wrong virtio-blk function fails the id check and the payload check.
pub fn scratch_signature(disk_id: u8, lba: u64) -> [u8; 512] {
    let mut sector = [0u8; 512];
    sector[..8].copy_from_slice(SCRATCH_MAGIC);
    sector[8..16].copy_from_slice(&lba.to_le_bytes());
    sector[16] = disk_id;
    for (i, b) in sector.iter_mut().enumerate().skip(24) {
        *b = ((i as u64)
            .wrapping_mul(7)
            .wrapping_add(lba)
            .wrapping_add(u64::from(disk_id).wrapping_mul(131))
            .wrapping_add(13)
            & 0xFF) as u8;
    }
    sector
}

/// How many leading sectors get a signature.
pub const SCRATCH_SIGNED_SECTORS: u64 = 4;

/// Create a sparse scratch disk image for a run, with the leading sectors
/// stamped so a guest read is falsifiable (see [`scratch_signature`]).
fn create_scratch_disk(
    path: &Path,
    size_mb: u32,
    disk_id: u8,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::io::Write;
    let mut file = fs::File::create(path)?;
    file.set_len(u64::from(size_mb) * 1024 * 1024)?;
    for lba in 0..SCRATCH_SIGNED_SECTORS {
        file.write_all(&scratch_signature(disk_id, lba))?;
    }
    file.sync_all()?;
    Ok(())
}

/// Create the disposable FAT32 fixture image for a run.
///
/// Built with the project's own `aios_fatfs` (see `crate::fatfs_fixture`), so
/// the bytes the guest reads are exactly the bytes the same reader wrote.
fn create_fatfs_fixture(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    fs::write(path, crate::fatfs_fixture::build_fixture())?;
    Ok(())
}

/// Create the disposable exFAT fixture image for a run.
///
/// Built with the project's own `aios-exfat` (see `crate::exfat_fixture`), so
/// the bytes the guest reads are exactly the bytes the same reader wrote.
fn create_exfat_fixture(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    fs::write(path, crate::exfat_fixture::build_fixture())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::RunContext;
    use std::ffi::OsStr;

    fn make_exec(path: &Path) {
        std::fs::write(path, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    /// A run env in a private root, so argv assertions never touch a real VM.
    fn fake_run_env(name: &str) -> RunEnv {
        let root = crate::run::temp_base().join(format!(
            "aios-qemu-args-{}-{}-{}",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let run = RunContext::create_in(&root).expect("run context");
        RunEnv {
            disk_img: run.disk_image(),
            ovmf_vars: run.ovmf_vars(),
            scratch_img: run.scratch_image(),
            scratch_ro_img: run.scratch_ro_image(),
            fatfs_img: run.scratch_fatfs_image(),
            fatfs_rw_img: run.scratch_fatfs_rw_image(),
            exfat_img: run.scratch_exfat_image(),
            exfat_rw_img: run.scratch_exfat_rw_image(),
            serial_log: run.serial_log(),
            run,
        }
    }

    fn argv_for(config: &QemuConfig) -> (Vec<String>, RunEnv) {
        let env = fake_run_env("argv");
        let ovmf = std::path::PathBuf::from("/ovmf");
        let args = build_qemu_args(
            config,
            &env,
            std::path::Path::new("/bin/qemu-system-x86_64"),
            &ovmf,
            None,
        );
        (args, env)
    }

    /// Index of `flag` in `argv`, or panic.
    fn value_after(argv: &[String], flag: &str) -> String {
        let idx = argv
            .iter()
            .position(|a| a == flag)
            .unwrap_or_else(|| panic!("flag {flag} missing from {argv:?}"));
        argv[idx + 1].clone()
    }

    // ------------------------------------------------------------- resolution

    #[test]
    fn test_missing_qemu_binary() {
        // No env, no PATH hit, no fallback => a clean "not found" error.
        let res = resolve_qemu(None, None, |_| None);
        assert!(matches!(res, Err(QemuError::BinaryNotFound)));
    }

    #[test]
    fn test_qemu_env_takes_priority() {
        let dir = tempfile::TempDir::new().unwrap();
        let bin = dir.path().join("qemu-env");
        make_exec(&bin);

        // The path-search fallback would resolve this differently, but the
        // QEMU env var must win.
        let res = resolve_qemu(
            Some(OsStr::new(bin.to_str().unwrap())),
            Some(OsStr::new("/does/not/exist")),
            |_| Some(PathBuf::from("/bin/sh")),
        )
        .unwrap();
        assert_eq!(res, bin);
    }

    #[test]
    fn test_qemu_fallback_without_env() {
        let dir = tempfile::TempDir::new().unwrap();
        let bin = dir.path().join("qemu-fallback");
        make_exec(&bin);

        let res = resolve_qemu(None, Some(OsStr::new(bin.to_str().unwrap())), |_| None).unwrap();
        assert_eq!(res, bin);
    }

    #[test]
    fn test_non_executable_env_is_rejected() {
        let dir = tempfile::TempDir::new().unwrap();
        let bin = dir.path().join("qemu-notexec");
        std::fs::write(&bin, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o644)).unwrap();
        }

        let res = resolve_qemu(Some(OsStr::new(bin.to_str().unwrap())), None, |_| None);
        assert!(matches!(res, Err(QemuError::BinaryNotFound)));
    }

    #[test]
    fn test_qemu_is_found_under_the_tools_root() {
        let tools = tempfile::TempDir::new().unwrap();
        let bin = tools.path().join("bin").join(X86_64_QEMU);
        std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
        make_exec(&bin);

        assert_eq!(resolve_qemu_in_tools(Some(tools.path())).unwrap(), bin);
    }

    #[test]
    fn test_no_qemu_under_an_empty_tools_root() {
        let tools = tempfile::TempDir::new().unwrap();
        assert!(matches!(
            resolve_qemu_in_tools(Some(tools.path())),
            Err(QemuError::BinaryNotFound)
        ));
        assert!(matches!(
            resolve_qemu_in_tools(None),
            Err(QemuError::BinaryNotFound)
        ));
    }

    #[test]
    fn test_missing_qemu_error_names_the_knobs() {
        let message = QemuError::BinaryNotFound.to_string();
        assert!(message.contains(QEMU_ENV), "unhelpful error: {message}");
        assert!(
            message.contains(AIOS_TOOLS_ENV),
            "unhelpful error: {message}"
        );
        assert!(!message.contains("/Users/"), "host path leaked: {message}");
    }

    // ------------------------------------------------------------- firmware

    #[test]
    fn test_newest_edk2_dir_picks_the_latest_release() {
        let tools = tempfile::TempDir::new().unwrap();
        for release in ["edk2-stable202501-r1-bin", "edk2-stable202605-r1-bin"] {
            let x64 = tools.path().join(release).join("x64");
            std::fs::create_dir_all(&x64).unwrap();
            std::fs::write(x64.join("code.fd"), b"code").unwrap();
            std::fs::write(x64.join("vars.fd"), b"vars").unwrap();
        }
        // A directory that merely looks like a release must be ignored.
        std::fs::create_dir_all(tools.path().join("edk2-broken-bin/x64")).unwrap();

        let picked = newest_edk2_dir(tools.path()).expect("no edk2 dir");
        assert!(
            picked.ends_with("edk2-stable202605-r1-bin/x64"),
            "picked {picked:?}"
        );
    }

    #[test]
    fn test_newest_edk2_dir_requires_both_firmware_files() {
        let tools = tempfile::TempDir::new().unwrap();
        let x64 = tools.path().join("edk2-stable202605-r1-bin").join("x64");
        std::fs::create_dir_all(&x64).unwrap();
        std::fs::write(x64.join("code.fd"), b"code").unwrap();
        assert!(newest_edk2_dir(tools.path()).is_none());
    }

    #[test]
    fn test_has_ovmf_firmware() {
        let dir = tempfile::TempDir::new().unwrap();
        assert!(!has_ovmf_firmware(dir.path()));
        std::fs::write(dir.path().join("code.fd"), b"c").unwrap();
        assert!(!has_ovmf_firmware(dir.path()));
        std::fs::write(dir.path().join("vars.fd"), b"v").unwrap();
        assert!(has_ovmf_firmware(dir.path()));
    }

    #[test]
    fn test_bios_dir_is_found_next_to_the_binary() {
        let dir = tempfile::TempDir::new().unwrap();
        let bin = dir.path().join(X86_64_QEMU);
        make_exec(&bin);
        std::fs::create_dir_all(dir.path().join("pc-bios")).unwrap();

        // `tools` is None: the search must not depend on this host's layout.
        let found = find_qemu_bios_dir_from(None, &bin, None).expect("no bios dir");
        assert_eq!(found, dir.path().join("pc-bios"));
    }

    #[test]
    fn test_bios_dir_is_found_in_share_qemu() {
        let dir = tempfile::TempDir::new().unwrap();
        let bin = dir.path().join("bin").join(X86_64_QEMU);
        std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
        make_exec(&bin);
        std::fs::create_dir_all(dir.path().join("share/qemu/pc-bios")).unwrap();

        let found = find_qemu_bios_dir_from(None, &bin, None).expect("no bios dir");
        assert_eq!(found, dir.path().join("share/qemu/pc-bios"));
    }

    #[test]
    fn test_bios_dir_is_found_in_bindir_share_qemu() {
        // `<prefix>/bin/qemu-system-x86_64` + `<prefix>/bin/share/qemu`.
        let dir = tempfile::TempDir::new().unwrap();
        let bin = dir.path().join("bin").join(X86_64_QEMU);
        std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
        make_exec(&bin);
        std::fs::create_dir_all(dir.path().join("bin/share/qemu/pc-bios")).unwrap();

        let found = find_qemu_bios_dir_from(None, &bin, None).expect("no bios dir");
        assert_eq!(found, dir.path().join("bin/share/qemu/pc-bios"));
    }

    #[test]
    fn test_bios_dir_env_wins() {
        let dir = tempfile::TempDir::new().unwrap();
        let bin = dir.path().join(X86_64_QEMU);
        make_exec(&bin);
        std::fs::create_dir_all(dir.path().join("pc-bios")).unwrap();

        let env = dir.path().join("pc-bios");
        let found = find_qemu_bios_dir_from(env.to_str(), &bin, None).expect("no bios dir");
        assert_eq!(found, env);
    }

    #[test]
    fn test_bios_dir_falls_back_to_the_tools_root() {
        let tools = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(tools.path().join("qemu-utm/qemu-10.0.12-utm/pc-bios")).unwrap();

        let dir = tempfile::TempDir::new().unwrap();
        let bin = dir.path().join(X86_64_QEMU);
        make_exec(&bin);

        let found = find_qemu_bios_dir_from(None, &bin, Some(tools.path())).expect("no bios dir");
        assert_eq!(
            found,
            tools.path().join("qemu-utm/qemu-10.0.12-utm/pc-bios")
        );
    }

    #[test]
    fn test_bios_dir_is_none_when_nothing_looks_like_qemu_data() {
        let dir = tempfile::TempDir::new().unwrap();
        let bin = dir.path().join(X86_64_QEMU);
        make_exec(&bin);
        assert!(find_qemu_bios_dir_from(None, &bin, None).is_none());
    }

    #[test]
    fn test_bios_dir_accepts_a_flat_data_dir() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(dir.path().join("vgabios.bin"), b"vga").unwrap();
        assert_eq!(as_qemu_data_dir(dir.path()), Some(dir.path().to_path_buf()));
    }

    // ------------------------------------------------------------------ argv

    #[test]
    fn test_smp_flag_follows_the_cpu_count() {
        for cpus in [1u32, 2, 4, 8, 16] {
            let config = QemuConfig {
                cpus,
                ..Default::default()
            };
            let (argv, _env) = argv_for(&config);
            assert_eq!(value_after(&argv, "-smp"), cpus.to_string());
        }
    }

    #[test]
    fn test_machine_profile_drives_cpus_and_memory() {
        let mut config = QemuConfig::default();
        let profile = crate::machine::MachineProfile {
            name: "smp4".to_string(),
            memory_mb: 2048,
            cpus: 4,
            machine: "q35".to_string(),
            display: None,
            devices: crate::machine::DeviceConfig {
                virtio_block: true,
                virtio_net: true,
                virtio_fatfs: false,
                virtio_fatfs_rw: false,
                virtio_exfat: false,
                virtio_exfat_rw: false,
                edu: false,
                pci_testdev: false,
                amd_gfx_standin: false,
                nv_gsp_standin: false,
                iommu: false,
                amd_iommu: false,
            },
            expected_tests: None,
            boot: crate::machine::BootMode::Selftest,
        };
        config.apply_profile(&profile);

        let (argv, _env) = argv_for(&config);
        assert_eq!(value_after(&argv, "-smp"), "4");
        assert_eq!(value_after(&argv, "-m"), "2048");
        assert_eq!(value_after(&argv, "-machine"), "q35,accel=tcg");
    }

    /// A desktop boot is a `fw_cfg` item, and only a desktop boot has one: the
    /// default command line stays byte-identical to what it was, so no gate
    /// that pins the argv of an ordinary run can be moved by this.
    #[test]
    fn test_desktop_boot_is_asked_for_through_fw_cfg() {
        let (default_argv, _env) = argv_for(&QemuConfig::default());
        assert!(
            !default_argv.iter().any(|a| a.contains("fw_cfg")),
            "an ordinary run must carry no boot item: {default_argv:?}"
        );

        let desktop = QemuConfig {
            boot_desktop: true,
            ..Default::default()
        };
        let (argv, _env) = argv_for(&desktop);
        assert_eq!(
            value_after(&argv, "-fw_cfg"),
            format!("name={BOOT_FW_CFG_NAME},string={BOOT_FW_CFG_DESKTOP}")
        );
    }

    #[test]
    fn test_devices_follow_the_config() {
        let bare = QemuConfig {
            virtio_block: false,
            virtio_net: false,
            ..Default::default()
        };
        let (argv, _env) = argv_for(&bare);
        assert!(!argv.iter().any(|a| a.contains("virtio-blk-pci")));
        assert!(!argv.iter().any(|a| a.contains("virtio-net-pci")));

        let full = QemuConfig {
            virtio_block: true,
            virtio_net: true,
            ..Default::default()
        };
        let (argv, _env) = argv_for(&full);
        assert!(argv.iter().any(|a| a.contains("virtio-blk-pci")));
        assert!(argv.iter().any(|a| a.contains("user,model=virtio-net-pci")));
    }

    #[test]
    fn test_gpu_sim_devices_and_vfio_follow_the_config() {
        let (default_argv, _env) = argv_for(&QemuConfig::default());
        let default_args = default_argv.join(" ");
        assert!(!default_args.contains("-device edu"));
        assert!(!default_args.contains("-device pci-testdev"));
        assert!(!default_args.contains("-device vfio-pci"));

        let configured = QemuConfig {
            edu: true,
            pci_testdev: true,
            vfio_bdf: Some("0000:01:00.0".to_string()),
            ..Default::default()
        };
        let (argv, _env) = argv_for(&configured);
        let args = argv.join(" ");
        assert!(args.contains("-device edu"), "edu missing: {args}");
        assert!(
            args.contains("-device pci-testdev"),
            "pci-testdev missing: {args}"
        );
        assert!(
            args.contains("-device vfio-pci,host=0000:01:00.0"),
            "VFIO argument missing: {args}"
        );
    }

    /// The filesystem-gate fixture device is opt-in: off by default, and when
    /// on it is a third read-only virtio-blk function carrying the fixture.
    #[test]
    fn test_fatfs_fixture_device_follows_the_config() {
        let (argv, _env) = argv_for(&QemuConfig::default());
        assert!(
            !argv.iter().any(|a| a.contains("blkfi")),
            "fixture device must be off by default: {argv:?}"
        );

        let on = QemuConfig {
            virtio_fatfs: true,
            ..Default::default()
        };
        let (argv, _env) = argv_for(&on);
        let joined = argv.join(" ");
        assert!(
            joined.contains("virtio-blk-pci,drive=blkfi"),
            "fixture device missing: {joined}"
        );
        let drive: Vec<_> = argv
            .iter()
            .filter(|a| a.contains("blkfi"))
            .filter_map(|a| a.strip_prefix("if=none,id=blkfi,"))
            .collect();
        assert_eq!(drive.len(), 1, "exactly one blkfi drive: {joined}");
        assert!(
            drive[0].contains("readonly=on"),
            "fixture must be attached read-only"
        );
        assert!(joined.contains("scratch-fatfs.img"));
    }

    /// The exFAT gate fixture is opt-in like the FAT32 one: off by default,
    /// and when on it is a read-only virtio-blk function carrying the
    /// stamped exFAT image.
    #[test]
    fn test_exfat_fixture_device_follows_the_config() {
        let (argv, _env) = argv_for(&QemuConfig::default());
        assert!(
            !argv.iter().any(|a| a.contains("blkfx")),
            "exFAT fixture device must be off by default: {argv:?}"
        );

        let on = QemuConfig {
            virtio_exfat: true,
            ..Default::default()
        };
        let (argv, _env) = argv_for(&on);
        let joined = argv.join(" ");
        assert!(
            joined.contains("virtio-blk-pci,drive=blkfx"),
            "exFAT fixture device missing: {joined}"
        );
        let drive: Vec<_> = argv
            .iter()
            .filter(|a| a.contains("blkfx"))
            .filter_map(|a| a.strip_prefix("if=none,id=blkfx,"))
            .collect();
        assert_eq!(drive.len(), 1, "exactly one blkfx drive: {joined}");
        assert!(
            drive[0].contains("readonly=on"),
            "exFAT fixture must be attached read-only"
        );
        assert!(joined.contains("scratch-exfat.img"));
    }

    #[test]
    fn test_headless_and_no_reboot_are_forced() {
        let (argv, _env) = argv_for(&QemuConfig::default());
        assert_eq!(value_after(&argv, "-display"), "none");
        assert_eq!(value_after(&argv, "-monitor"), "none");
        assert!(argv.iter().any(|a| a == "-no-reboot"));
    }

    #[test]
    fn test_opt_in_display_modes() {
        let mut config = QemuConfig {
            display: DisplayMode::Cocoa,
            ..QemuConfig::default()
        };
        let (argv, _env) = argv_for(&config);
        assert_eq!(value_after(&argv, "-display"), "cocoa");
        assert_eq!(value_after(&argv, "-monitor"), "none");

        config.display = DisplayMode::Screendump(PathBuf::from("/tmp/screen.ppm"));
        let (argv, _env) = argv_for(&config);
        assert_eq!(value_after(&argv, "-display"), "none");
        assert_eq!(value_after(&argv, "-monitor"), "stdio");
    }

    #[test]
    fn test_every_mutable_path_lives_in_the_run_dir() {
        let mut env = fake_run_env("paths");
        let config = QemuConfig {
            serial_log: Some(env.serial_log.clone()),
            ..Default::default()
        };
        let argv = build_qemu_args(
            &config,
            &env,
            std::path::Path::new("/bin/qemu-system-x86_64"),
            std::path::Path::new("/ovmf"),
            None,
        );
        env.keep_artifacts();

        let run_dir = env.run.dir().to_path_buf();
        let joined = argv.join(" ");
        assert!(joined.contains(&format!("file:{}", env.serial_log.display())));
        assert!(joined.contains(&env.disk_img.display().to_string()));
        assert!(joined.contains(&env.ovmf_vars.display().to_string()));
        assert!(joined.contains(&env.scratch_img.display().to_string()));
        assert!(joined.contains(&env.scratch_ro_img.display().to_string()));
        // Not a single writable path escapes the run directory.
        for path in [
            &env.serial_log,
            &env.disk_img,
            &env.ovmf_vars,
            &env.scratch_img,
            &env.scratch_ro_img,
        ] {
            assert!(path.starts_with(&run_dir), "{path:?} escaped {run_dir:?}");
        }
        // The read-only firmware may safely live elsewhere.
        assert!(joined.contains("/ovmf/code.fd"));
        std::fs::remove_dir_all(&run_dir).ok();
    }

    #[test]
    fn test_serial_stdio_when_no_log_is_configured() {
        let config = QemuConfig::default();
        let (argv, _env) = argv_for(&config);
        assert_eq!(value_after(&argv, "-serial"), "stdio");
    }

    /// The budget is derived, not a constant: the old 30s flat default killed
    /// a healthy 47-test suite at test 21.
    #[test]
    fn test_timeout_default_is_derived_and_an_override_is_exact() {
        let derived = QemuConfig::default().budget();
        assert!(
            derived.total.as_secs() > 30,
            "the derived total ({}s) must beat the old 30s constant",
            derived.total.as_secs()
        );
        assert!(
            derived.inactivity < derived.total,
            "the inactivity clock must be the shorter one"
        );

        let config = QemuConfig {
            timeout_secs: Some(60),
            ..Default::default()
        };
        assert_eq!(config.budget().total.as_secs(), 60);
        assert_eq!(config.timeout().as_secs(), 60);
        // The derived inactivity clock is still applied, but cannot outlive a
        // pinned total.
        assert_eq!(config.budget().inactivity.as_secs(), 60);
    }

    /// A wider guest gets a wider budget: TCG pays for every vCPU.
    #[test]
    fn test_timeout_scales_with_the_cpu_count() {
        let one = QemuConfig {
            cpus: 1,
            expected_tests: Some(400),
            ..Default::default()
        };
        let eight = QemuConfig {
            cpus: 8,
            expected_tests: Some(400),
            ..Default::default()
        };
        assert!(eight.budget().total >= one.budget().total);
    }

    #[test]
    fn test_iommu_profile_emits_intel_iommu_and_split_irqchip() {
        let config = QemuConfig {
            iommu: true,
            machine: "q35".to_string(),
            ..Default::default()
        };
        let (argv, _env) = argv_for(&config);
        let args = argv.join(" ");
        assert!(
            args.contains("kernel-irqchip=split"),
            "split irqchip missing: {args}"
        );
        assert!(
            args.contains("-device intel-iommu,intremap=on,caching-mode=on"),
            "intel-iommu missing: {args}"
        );
    }
    #[test]
    fn test_default_accel_is_tcg_and_pins_no_cpu_model() {
        let (argv, _env) = argv_for(&QemuConfig::default());
        assert_eq!(value_after(&argv, "-machine"), "pc,accel=tcg");
        assert!(
            !argv.iter().any(|a| a == "-cpu"),
            "the default argv grew a -cpu: {argv:?}"
        );
    }

    #[test]
    fn test_kvm_accel_pins_the_host_cpu_model() {
        let mut config = QemuConfig::default();
        config.set_accel(Accel::Kvm);
        let (argv, _env) = argv_for(&config);
        assert_eq!(value_after(&argv, "-machine"), "pc,accel=kvm");
        let cpu = value_after(&argv, "-cpu");
        assert!(!cpu.is_empty(), "empty -cpu model: {argv:?}");
        // `AIOS_KVM_CPU` may legitimately override the model, so only the
        // default is asserted, and only when nothing overrode it.
        if std::env::var(AIOS_KVM_CPU_ENV).is_err() {
            assert_eq!(cpu, "host");
        }
    }

    #[test]
    fn test_kvm_accel_keeps_the_split_irqchip_of_an_iommu_profile() {
        let mut config = QemuConfig {
            iommu: true,
            machine: "q35".to_string(),
            ..Default::default()
        };
        config.set_accel(Accel::Kvm);
        let (argv, _env) = argv_for(&config);
        assert_eq!(
            value_after(&argv, "-machine"),
            "q35,accel=kvm,kernel-irqchip=split"
        );
    }

    #[test]
    fn test_set_accel_back_to_tcg_drops_the_cpu_model() {
        let mut config = QemuConfig::default();
        config.set_accel(Accel::Kvm);
        assert!(config.cpu_model.is_some());
        config.set_accel(Accel::Tcg);
        assert!(config.cpu_model.is_none());
        let (argv, _env) = argv_for(&config);
        assert!(!argv.iter().any(|a| a == "-cpu"));
    }

    #[test]
    fn test_accel_parse_accepts_only_tcg_and_kvm() {
        assert_eq!(Accel::parse("tcg").unwrap(), Accel::Tcg);
        assert_eq!(Accel::parse(" KVM ").unwrap(), Accel::Kvm);
        // A typo must not fall back to TCG: the run would claim to be a
        // hardware-virtualised measurement while being emulated.
        assert!(Accel::parse("hvf").is_err());
        assert!(Accel::parse("kvm2").is_err());
        assert!(Accel::parse("").is_err());
    }

    #[test]
    fn test_scratch_disk_is_the_requested_size() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("scratch.img");
        create_scratch_disk(&path, 4, DISK_ID_RW).expect("create scratch");
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 4 * 1024 * 1024);
    }
}
