//! Per-run isolation for the QEMU harness.
//!
//! Every harness invocation gets its own [`RunContext`]: a unique run id and a
//! freshly created directory that holds *all* mutable state for that run
//! (serial log, QEMU pid file, writable OVMF vars, disk/scratch images,
//! manifest). Nothing outside the run directory is written, so two runs — even
//! two runs started in the same millisecond — cannot collide or read each
//! other's output.
//!
//! Stale results are impossible by construction:
//!
//! * the run directory is created empty and removed when the run ends,
//! * the run id, start time, owning pid and **git branch/commit/dirty state**
//!   are recorded in a manifest inside it, and
//! * every artifact read back is validated with [`verify_artifact`]
//!   (exists, belongs to this run, written after the run started, non-empty).
//!
//! A violation is a hard error, never a silent pass.
//!
//! Ported from the old `feature/qemu-harness-isolation` branch. The only
//! change is that [`RunManifest`] now also carries the git provenance defined
//! in [`crate::metadata`], because Gate D requires branch/commit/dirty
//! evidence for every run.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::metadata::{self, GitState};
use crate::process;

/// Prefix of every run id / run directory.
pub const RUN_PREFIX: &str = "aios-run";

/// Name of the serial log inside a run directory.
pub const SERIAL_LOG_NAME: &str = "serial.log";
/// Name of the QEMU pid file inside a run directory.
pub const PIDFILE_NAME: &str = "qemu.pid";

/// Where the harness puts its scratch when the environment's temp root is
/// unusable. The harness already writes here by default on this host.
const FALLBACK_TEMP: &str = "/tmp";

/// Name of the run manifest inside a run directory.
const MANIFEST_NAME: &str = "manifest.txt";

/// Clock skew tolerated when comparing artifact mtime with the run start.
const FRESHNESS_SKEW: Duration = Duration::from_secs(2);

/// Monotonic-ish counter combined with pid + timestamp to build run ids.
static RUN_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Parent directory for every scratch path the harness creates.
///
/// Do not call `std::env::temp_dir()` directly for these paths. It returns `""`
/// when `TMPDIR` is set-but-empty -- which is exactly what
/// `export AIOS_HARNESS_TMPDIR=$D TMPDIR=$AIOS_HARNESS_TMPDIR` produces on one
/// line, because bash expands the right-hand side before the first assignment
/// takes effect -- and it returns a relative path when `TMPDIR` names one. A
/// relative parent turns every fixture, run directory, test lock and default
/// `interrupted-write` work dir into a path inside the source tree: the host
/// suite then fails with `fatal: cannot change to 'aios-refcheck-<pid>-<nanos>/wt'`
/// for eleven tests, which reads as a broken source-identity gate rather than as
/// one empty environment variable. Falling back to `/tmp` keeps the harness's
/// own scratch where it claims to be instead of trusting a broken `TMPDIR`.
pub fn temp_base() -> PathBuf {
    resolve_temp_base(std::env::temp_dir())
}

/// The absolute-root rule, split out so it is testable without mutating the
/// process environment (the suite runs in parallel).
fn resolve_temp_base(candidate: PathBuf) -> PathBuf {
    if candidate.is_absolute() {
        candidate
    } else {
        PathBuf::from(FALLBACK_TEMP)
    }
}

/// Root directory holding one subdirectory per run.
///
/// Override with `AIOS_HARNESS_TMPDIR` (mainly for tests).
pub fn artifacts_root() -> PathBuf {
    if let Ok(dir) = std::env::var("AIOS_HARNESS_TMPDIR") {
        let dir = PathBuf::from(dir.trim());
        if !dir.as_os_str().is_empty() {
            return dir;
        }
    }
    temp_base().join("aios-harness")
}

/// Build the next candidate run id.
///
/// `<prefix>-<nanos hex>-<pid>-<counter>`: unique per process, per timestamp
/// and per call, and readable in `ps` output.
pub fn next_run_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = RUN_COUNTER.fetch_add(1, Ordering::SeqCst);
    format!("{RUN_PREFIX}-{nanos:x}-{}-{seq}", std::process::id())
}

/// Everything a single harness invocation owns.
pub struct RunContext {
    id: String,
    dir: PathBuf,
    started: SystemTime,
    keep: bool,
}

impl RunContext {
    /// Create a brand new, empty run directory.
    pub fn create() -> io::Result<Self> {
        Self::create_in(&artifacts_root())
    }

    /// Create a brand new, empty run directory below `root`.
    pub fn create_in(root: &Path) -> io::Result<Self> {
        fs::create_dir_all(root)?;
        for _ in 0..64 {
            let id = next_run_id();
            // `create_dir` (not `create_dir_all`) is exclusive: a collision
            // with another concurrent run is detected instead of reused.
            match fs::create_dir(root.join(&id)) {
                Ok(()) => {
                    let dir = root.join(&id);
                    let context = Self {
                        id,
                        dir,
                        started: SystemTime::now(),
                        keep: false,
                    };
                    context.write_manifest()?;
                    return Ok(context);
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
        Err(io::Error::other(format!(
            "could not create a unique run directory under {}",
            root.display()
        )))
    }

    /// Unique run id (also used as the QEMU guest name).
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Per-run directory; every artifact lives here.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// When this run started (freshness baseline for artifacts).
    pub fn started(&self) -> SystemTime {
        self.started
    }

    /// Path of the per-run serial log.
    pub fn serial_log(&self) -> PathBuf {
        self.dir.join(SERIAL_LOG_NAME)
    }

    /// Path of the per-run QEMU pid file.
    pub fn pidfile(&self) -> PathBuf {
        self.dir.join(PIDFILE_NAME)
    }

    /// Path of the per-run monitor socket (only used with `--monitor-socket`).
    #[allow(dead_code)]
    pub fn monitor_socket(&self) -> PathBuf {
        self.dir.join("monitor.sock")
    }

    /// Writable per-run copy of the OVMF variable store.
    pub fn ovmf_vars(&self) -> PathBuf {
        self.dir.join("ovmf-vars.fd")
    }

    /// Per-run copy of the boot disk image.
    pub fn disk_image(&self) -> PathBuf {
        self.dir.join("disk.img")
    }

    /// Per-run scratch disk image.
    pub fn scratch_image(&self) -> PathBuf {
        self.dir.join("scratch.img")
    }

    /// Second scratch disk, attached to QEMU read-only so the guest sees a
    /// device advertising `VIRTIO_BLK_F_RO`.
    pub fn scratch_ro_image(&self) -> PathBuf {
        self.dir.join("scratch-ro.img")
    }

    /// Disposable FAT32 fixture for the filesystem gate (third virtio-blk
    /// device, read-only). Only present when `virtio_fatfs` is enabled.
    pub fn scratch_fatfs_image(&self) -> PathBuf {
        self.dir.join("scratch-fatfs.img")
    }

    /// Disposable, empty, writable FAT32 image for `virtio_fatfs_rw`.
    /// Only present when that device is enabled.
    pub fn scratch_fatfs_rw_image(&self) -> PathBuf {
        self.dir.join("scratch-fatfs-rw.img")
    }

    /// Disposable exFAT fixture for the exFAT arm of the filesystem gate
    /// (read-only virtio-blk device). Only present when `virtio_exfat` is
    /// enabled.
    pub fn scratch_exfat_image(&self) -> PathBuf {
        self.dir.join("scratch-exfat.img")
    }

    /// Disposable, empty, writable exFAT image for `virtio_exfat_rw` (the
    /// writable-exFAT arm of the filesystem gate, STORAGE-4). Only present
    /// when that device is enabled.
    pub fn scratch_exfat_rw_image(&self) -> PathBuf {
        self.dir.join("scratch-exfat-rw.img")
    }

    /// Any other per-run artifact path.
    pub fn artifact(&self, name: &str) -> PathBuf {
        debug_assert!(
            !name.contains('/') && !name.is_empty(),
            "artifact names must be plain file names"
        );
        self.dir.join(name)
    }

    /// Write `text` to a per-run artifact.
    pub fn record(&self, name: &str, text: &str) -> io::Result<()> {
        fs::write(self.artifact(name), text)
    }

    /// Preserve the run directory after the run ends (debug flag).
    pub fn keep_artifacts(&mut self) {
        self.keep = true;
    }

    /// Are artifacts kept after the run?
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn keeps_artifacts(&self) -> bool {
        self.keep
    }

    /// Record the pid of the QEMU process for this run.
    pub fn record_pid(&self, pid: u32) -> io::Result<()> {
        fs::write(self.pidfile(), pid.to_string())
    }

    /// Pid recorded by [`RunContext::record_pid`], if any.
    #[allow(dead_code)]
    pub fn recorded_pid(&self) -> Option<u32> {
        fs::read_to_string(self.pidfile())
            .ok()
            .and_then(|text| text.trim().parse().ok())
    }

    /// Ensure the serial log does not exist, so QEMU writes a fresh file.
    pub fn prepare_serial_log(&self) -> io::Result<()> {
        match fs::remove_file(self.serial_log()) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }

    fn manifest_path(&self) -> PathBuf {
        self.dir.join(MANIFEST_NAME)
    }

    fn write_manifest(&self) -> io::Result<()> {
        let manifest = RunManifest {
            run_id: self.id.clone(),
            created_unix: unix_secs(self.started),
            pid: std::process::id(),
            git: metadata::git_state().clone(),
            ..RunManifest::default()
        };
        fs::write(self.manifest_path(), manifest.to_text())
    }

    /// Manifest written when this run started.
    pub fn manifest(&self) -> Option<RunManifest> {
        RunManifest::from_dir(&self.dir)
    }

    /// Append the reproducibility evidence collected at run teardown.
    ///
    /// Rewrites the same `manifest.txt` (read -> apply -> write), so a kept
    /// run directory exposes the full story — toolchain, firmware, artifact
    /// hashes, QEMU argv, elapsed time and per-test verdicts — in one file.
    pub fn finalize(&self, extras: &ManifestExtras) -> io::Result<()> {
        let mut manifest = RunManifest::from_dir(&self.dir)
            .ok_or_else(|| io::Error::other("run manifest missing; cannot finalize"))?;
        manifest.apply(extras);
        fs::write(self.manifest_path(), manifest.to_text())
    }

    /// Git provenance recorded for this run.
    pub fn git(&self) -> GitState {
        self.manifest().map(|m| m.git).unwrap_or_default()
    }
}

impl Drop for RunContext {
    fn drop(&mut self) {
        if self.keep {
            return;
        }
        if let Err(err) = fs::remove_dir_all(&self.dir) {
            eprintln!(
                "[harness] warning: could not remove run directory {}: {err}",
                self.dir.display()
            );
        }
    }
}

/// Metadata persisted in every run directory.
///
/// The required fields are written when the run starts. The optional fields
/// are the reproducibility evidence, completed at run teardown by
/// [`RunContext::finalize`]: the exact toolchain, firmware hash, artifact
/// hashes, QEMU argv, elapsed time and per-test verdicts that make the run
/// reproducible from this one file alone.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RunManifest {
    pub run_id: String,
    pub created_unix: u64,
    pub pid: u32,
    /// Branch/commit/dirty state of the tree under test.
    pub git: GitState,
    /// Resolved QEMU executable path.
    pub qemu_bin: Option<String>,
    /// Exact argv the VM was launched with.
    pub qemu_argv: Option<String>,
    /// Machine model / CPU count / RAM the guest ran under.
    pub machine: Option<String>,
    pub cpus: Option<u32>,
    pub memory_mb: Option<u32>,
    /// Wall-clock budgets that were in force.
    pub budget_total_secs: Option<u64>,
    pub budget_inactivity_secs: Option<u64>,
    /// Firmware location + content hash of the executed OVMF firmware.
    pub ovmf_dir: Option<String>,
    pub ovmf_code_sha256: Option<String>,
    pub ovmf_vars_sha256: Option<String>,
    /// Hashes of the executed artifacts and the source that built them.
    pub disk_image_sha256: Option<String>,
    pub kernel_efi_sha256: Option<String>,
    pub source_digest: Option<String>,
    /// Which `scripts/build.sh` route produced that EFI: selected by an
    /// environment variable, so no source digest distinguishes the two.
    pub kernel_route: Option<String>,
    /// Toolchain that built the disk.
    pub rustc: Option<String>,
    pub cargo: Option<String>,
    /// Wall-clock guest lifetime, start to finish.
    pub run_elapsed_secs: Option<f64>,
    /// Per-test verdict tokens (`name=PASS`, `name=SKIP`, ...), sorted.
    pub verdicts: Option<String>,
    /// Suite totals included as a quick cross-check of `verdicts`.
    pub totals: Option<String>,
}

/// Everything Checkpoint 3 requires a finished run to record, on top of the
/// fields written at run start.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ManifestExtras {
    pub qemu_bin: Option<String>,
    pub qemu_argv: Option<String>,
    pub machine: Option<String>,
    pub cpus: Option<u32>,
    pub memory_mb: Option<u32>,
    pub budget_total_secs: Option<u64>,
    pub budget_inactivity_secs: Option<u64>,
    pub ovmf_dir: Option<String>,
    pub ovmf_code_sha256: Option<String>,
    pub ovmf_vars_sha256: Option<String>,
    pub disk_image_sha256: Option<String>,
    pub kernel_efi_sha256: Option<String>,
    pub source_digest: Option<String>,
    pub kernel_route: Option<String>,
    pub rustc: Option<String>,
    pub cargo: Option<String>,
    pub run_elapsed_secs: Option<f64>,
    pub verdicts: Option<String>,
    pub totals: Option<String>,
}

impl RunManifest {
    /// Read the manifest of a run directory.
    pub fn from_dir(dir: &Path) -> Option<Self> {
        let text = fs::read_to_string(dir.join(MANIFEST_NAME)).ok()?;
        Self::from_text(&text)
    }

    /// Parse the `key=value` manifest text.
    ///
    /// Required keys (`run_id`, `created_unix`, `pid`) make a manifest
    /// readable; everything else is optional and defaulted, so manifests
    /// written by an older harness (or by hand) still parse, they simply carry
    /// the reproducibility evidence that recent runs add. Unknown keys are
    /// ignored, keeping the format forward-compatible.
    pub fn from_text(text: &str) -> Option<Self> {
        let mut m = RunManifest::default();
        for line in text.lines() {
            if line.starts_with("git_") {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim();
            let str_field = |dst: &mut Option<String>| {
                if !value.is_empty() {
                    *dst = Some(value.to_string());
                }
            };
            let num_field = |dst: &mut Option<u32>| {
                if !value.is_empty() {
                    *dst = value.parse().ok();
                }
            };
            match key.trim() {
                "run_id" => m.run_id = value.to_string(),
                "created_unix" => m.created_unix = value.parse().ok()?,
                "pid" => m.pid = value.parse().ok()?,
                "machine" => str_field(&mut m.machine),
                "cpus" => num_field(&mut m.cpus),
                "memory_mb" => num_field(&mut m.memory_mb),
                "budget_total_secs" => {
                    m.budget_total_secs = value.parse().ok();
                }
                "budget_inactivity_secs" => {
                    m.budget_inactivity_secs = value.parse().ok();
                }
                "run_elapsed_secs" => m.run_elapsed_secs = value.parse().ok(),
                "qemu_bin" => str_field(&mut m.qemu_bin),
                "qemu_argv" => str_field(&mut m.qemu_argv),
                "ovmf_dir" => str_field(&mut m.ovmf_dir),
                "ovmf_code_sha256" => str_field(&mut m.ovmf_code_sha256),
                "ovmf_vars_sha256" => str_field(&mut m.ovmf_vars_sha256),
                "disk_image_sha256" => str_field(&mut m.disk_image_sha256),
                "kernel_efi_sha256" => str_field(&mut m.kernel_efi_sha256),
                "source_digest" => str_field(&mut m.source_digest),
                "kernel_route" => str_field(&mut m.kernel_route),
                "rustc" => str_field(&mut m.rustc),
                "cargo" => str_field(&mut m.cargo),
                "verdicts" => str_field(&mut m.verdicts),
                "totals" => str_field(&mut m.totals),
                _ => {}
            }
        }
        let valid =
            !m.run_id.is_empty() && m.created_unix > 0 && m.pid > 0 && !m.run_id.contains('=');
        if !valid {
            return None;
        }
        m.git = GitState::from_text(text).unwrap_or_default();
        Some(m)
    }

    fn to_text(&self) -> String {
        let mut out = format!(
            "run_id={}\ncreated_unix={}\npid={}\n{}",
            self.run_id,
            self.created_unix,
            self.pid,
            self.git.to_text()
        );
        manifest_line(&mut out, "qemu_bin", &self.qemu_bin);
        manifest_line(&mut out, "qemu_argv", &self.qemu_argv);
        manifest_line(&mut out, "machine", &self.machine);
        if let Some(v) = self.cpus {
            out.push_str(&format!("cpus={v}\n"));
        }
        if let Some(v) = self.memory_mb {
            out.push_str(&format!("memory_mb={v}\n"));
        }
        if let Some(v) = self.budget_total_secs {
            out.push_str(&format!("budget_total_secs={v}\n"));
        }
        if let Some(v) = self.budget_inactivity_secs {
            out.push_str(&format!("budget_inactivity_secs={v}\n"));
        }
        manifest_line(&mut out, "ovmf_dir", &self.ovmf_dir);
        manifest_line(&mut out, "ovmf_code_sha256", &self.ovmf_code_sha256);
        manifest_line(&mut out, "ovmf_vars_sha256", &self.ovmf_vars_sha256);
        manifest_line(&mut out, "disk_image_sha256", &self.disk_image_sha256);
        manifest_line(&mut out, "kernel_efi_sha256", &self.kernel_efi_sha256);
        manifest_line(&mut out, "source_digest", &self.source_digest);
        manifest_line(&mut out, "kernel_route", &self.kernel_route);
        manifest_line(&mut out, "rustc", &self.rustc);
        manifest_line(&mut out, "cargo", &self.cargo);
        if let Some(elapsed) = self.run_elapsed_secs {
            out.push_str(&format!("run_elapsed_secs={elapsed:.3}\n"));
        }
        manifest_line(&mut out, "verdicts", &self.verdicts);
        manifest_line(&mut out, "totals", &self.totals);
        out
    }

    /// Record the reproducibility evidence collected at run teardown.
    pub fn apply(&mut self, extras: &ManifestExtras) {
        self.qemu_bin = extras.qemu_bin.clone();
        self.qemu_argv = extras.qemu_argv.clone();
        self.machine = extras.machine.clone();
        self.cpus = extras.cpus;
        self.memory_mb = extras.memory_mb;
        self.budget_total_secs = extras.budget_total_secs;
        self.budget_inactivity_secs = extras.budget_inactivity_secs;
        self.ovmf_dir = extras.ovmf_dir.clone();
        self.ovmf_code_sha256 = extras.ovmf_code_sha256.clone();
        self.ovmf_vars_sha256 = extras.ovmf_vars_sha256.clone();
        self.disk_image_sha256 = extras.disk_image_sha256.clone();
        self.kernel_efi_sha256 = extras.kernel_efi_sha256.clone();
        self.source_digest = extras.source_digest.clone();
        self.kernel_route = extras.kernel_route.clone();
        self.rustc = extras.rustc.clone();
        self.cargo = extras.cargo.clone();
        self.run_elapsed_secs = extras.run_elapsed_secs;
        self.verdicts = extras.verdicts.clone();
        self.totals = extras.totals.clone();
    }
}

/// Append one optional `key=value` line when the value is present.
fn manifest_line(out: &mut String, key: &str, value: &Option<String>) {
    if let Some(value) = value {
        out.push_str(&format!("{key}={value}\n"));
    }
}

/// Why an artifact cannot be trusted for the current run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArtifactProblem {
    /// The artifact does not exist.
    Missing { path: PathBuf },
    /// The artifact exists but the file is empty.
    Empty { path: PathBuf },
    /// The artifact lives outside this run's directory.
    Foreign { path: PathBuf, run_id: String },
    /// The artifact was written before this run started (leftover).
    Stale { path: PathBuf, age: Duration },
    /// The artifact exists but cannot be read.
    Unreadable { path: PathBuf, detail: String },
}

impl std::fmt::Display for ArtifactProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ArtifactProblem::Missing { path } => {
                write!(f, "artifact missing: {}", path.display())
            }
            ArtifactProblem::Empty { path } => {
                write!(f, "artifact is empty: {}", path.display())
            }
            ArtifactProblem::Foreign { path, run_id } => write!(
                f,
                "artifact {} does not belong to run {run_id}",
                path.display()
            ),
            ArtifactProblem::Stale { path, age } => write!(
                f,
                "artifact {} predates this run by {}s",
                path.display(),
                age.as_secs()
            ),
            ArtifactProblem::Unreadable { path, detail } => {
                write!(f, "artifact {} unreadable: {detail}", path.display())
            }
        }
    }
}

impl std::error::Error for ArtifactProblem {}

/// Validate that `path` was produced by the *current* run.
pub fn verify_artifact(path: &Path, run: &RunContext) -> Result<(), ArtifactProblem> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(_) => {
            return Err(ArtifactProblem::Missing {
                path: path.to_path_buf(),
            })
        }
    };

    if !metadata.is_file() {
        return Err(ArtifactProblem::Unreadable {
            path: path.to_path_buf(),
            detail: "not a regular file".to_string(),
        });
    }

    // Canonicalize both sides: on macOS the temp dir is reached through a
    // symlink (/var -> /private/var).
    let artifact = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let run_dir = run
        .dir()
        .canonicalize()
        .unwrap_or_else(|_| run.dir().to_path_buf());
    if !artifact.starts_with(&run_dir) {
        return Err(ArtifactProblem::Foreign {
            path: path.to_path_buf(),
            run_id: run.id().to_string(),
        });
    }

    if metadata.len() == 0 {
        return Err(ArtifactProblem::Empty {
            path: path.to_path_buf(),
        });
    }

    let modified = metadata.modified().unwrap_or(UNIX_EPOCH);
    let age = run.started().duration_since(modified).unwrap_or_default();
    if age > FRESHNESS_SKEW {
        return Err(ArtifactProblem::Stale {
            path: path.to_path_buf(),
            age,
        });
    }

    Ok(())
}

/// A validated serial log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SerialLog {
    pub text: String,
    /// The log ends mid-line: QEMU was killed while flushing.
    pub truncated: bool,
}

/// Read and validate this run's serial log.
pub fn load_serial_log(run: &RunContext) -> Result<SerialLog, ArtifactProblem> {
    let path = run.serial_log();
    verify_artifact(&path, run)?;
    let bytes = fs::read(&path).map_err(|err| ArtifactProblem::Unreadable {
        path: path.clone(),
        detail: err.to_string(),
    })?;

    // Invalid UTF-8 (a torn write or garbage on the wire) must not abort the
    // run: decode lossily and let the parser report the failure.
    Ok(SerialLog {
        text: String::from_utf8_lossy(&bytes).into_owned(),
        truncated: serial_log_is_truncated(&bytes),
    })
}

/// The one truncation rule for serial bytes, shared by the live runner and the
/// re-certification door (`cargo xtask log-verdict`).
///
/// `TestReport::validate` refuses `truncated_log`, and nothing in it can tell
/// a torn tail from a whole one — the caller has to set the flag. Duplicating
/// the expression is what let `log-verdict` re-certify a log the runner would
/// have rejected, so both doors now call here.
pub fn serial_log_is_truncated(bytes: &[u8]) -> bool {
    looks_truncated(bytes) && !open_console_tail(bytes)
}

/// A non-empty byte buffer that does not end in a newline was cut short.
pub fn looks_truncated(bytes: &[u8]) -> bool {
    !bytes.is_empty() && !bytes.ends_with(b"\n")
}

/// The console prompt, as `kernel/src/shell.rs` writes it through
/// `arch::serial_write`. A prompt is not a line, so it carries no newline:
/// since the battery returns into `shell::run`, every healthy interactive boot
/// ends its log on these six bytes.
const CONSOLE_PROMPT: &[u8] = b"aios> ";

/// The kernel's closing report line, printed before the console opens.
const SUITE_COMPLETE: &[u8] = b"[TEST:SUITE_COMPLETE]";

/// Whether a partial final line is the console opening rather than a torn log.
///
/// Both halves are required, and neither is cosmetic:
///
/// * the tail must be exactly the prompt, so a report cut mid-word stays fatal;
/// * a `[TEST:SUITE_COMPLETE]` marker must appear with a newline after it, so a
///   boot killed mid-battery with an earlier prompt on the wire stays fatal.
///
/// This narrows what is excused; it does not soften the rule for any other
/// partial tail.
pub fn open_console_tail(bytes: &[u8]) -> bool {
    if !bytes.ends_with(CONSOLE_PROMPT) {
        return false;
    }
    let marker = bytes
        .windows(SUITE_COMPLETE.len())
        .position(|window| window == SUITE_COMPLETE);
    match marker {
        Some(index) => bytes[index + SUITE_COMPLETE.len()..].contains(&b'\n'),
        None => false,
    }
}

/// A run directory that outlived its process (crashed or killed harness).
#[derive(Debug, Clone)]
pub struct OrphanedRun {
    pub run_id: String,
    pub dir: PathBuf,
    /// The pid used to report this orphan: the QEMU pid from `qemu.pid` when
    /// present, otherwise the owning xtask pid from the run manifest.
    pub pid: Option<u32>,
    /// The QEMU pid recorded in `qemu.pid`, if any. `None` means the run has
    /// not launched QEMU yet (still preparing) — only the manifest pid can
    /// vouch for it then. Reaping never kills this-less orphans, because
    /// there is no QEMU process to terminate.
    pub pidfile_pid: Option<u32>,
    pub alive: bool,
    pub command: Option<String>,
}

/// Options for [`reap_orphans_in`].
#[derive(Debug, Clone, Copy, Default)]
pub struct ReapOptions {
    /// Terminate processes that are still alive.
    pub kill: bool,
    /// Kill even when the process does not look like QEMU (tests only).
    pub force: bool,
}

/// Find leftover run directories below `root`.
pub fn leftover_runs_in(root: &Path) -> io::Result<Vec<OrphanedRun>> {
    if !root.exists() {
        return Ok(Vec::new());
    }

    let mut orphans = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let is_run_dir = dir
            .file_name()
            .and_then(|name| name.to_str())
            .map(|name| name.starts_with(RUN_PREFIX))
            .unwrap_or(false);
        if !is_run_dir {
            continue;
        }

        let manifest = RunManifest::from_dir(&dir);
        let run_id = manifest
            .as_ref()
            .map(|m| m.run_id.clone())
            .or_else(|| {
                dir.file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_string)
            })
            .unwrap_or_default();

        // The QEMU pidfile is written only after QEMU has spawned. A run that
        // is still preparing (copying its disk image, building scratch disks)
        // or that has just exited QEMU but not yet read its log therefore has
        // no pidfile — or one whose recorded QEMU has already been reaped.
        // Such a directory must NOT be treated as dead just because the pidfile
        // is missing: the owning xtask process (recorded in the manifest when
        // the run directory was created) is the authority for whether the run
        // is still alive. This is the race that deleted live run directories:
        // a concurrent `cleanup` saw no pidfile and removed the whole tree
        // while QEMU was still writing to the (now unlinked) serial log.
        let pidfile_pid = fs::read_to_string(dir.join(PIDFILE_NAME))
            .ok()
            .and_then(|text| text.trim().parse().ok());
        let manifest_pid = manifest.as_ref().map(|m| m.pid).filter(|&p| p != 0);

        let pid = pidfile_pid.or(manifest_pid);
        let alive = pidfile_pid.map(process::process_alive).unwrap_or(false)
            || manifest_pid.map(process::process_alive).unwrap_or(false);
        let command = pidfile_pid.and_then(process::process_command);

        orphans.push(OrphanedRun {
            run_id,
            dir,
            pid,
            pidfile_pid,
            alive,
            command,
        });
    }

    orphans.sort_by(|a, b| a.run_id.cmp(&b.run_id));
    Ok(orphans)
}

/// Report (and optionally clean up) leftover runs below `root`.
///
/// With `kill`, processes that are still alive are terminated, but only when
/// they look like QEMU unless `force` is set. Directories belonging to
/// terminated or already-dead runs are removed.
pub fn reap_orphans_in(root: &Path, options: &ReapOptions) -> io::Result<Vec<OrphanedRun>> {
    let mut orphans = leftover_runs_in(root)?;

    for orphan in &mut orphans {
        // Only a run that actually recorded a QEMU pid has a process we can
        // terminate. A preparing run (no pidfile) is owned by its xtask
        // process, which is never ours to kill.
        let Some(pid) = orphan.pidfile_pid else {
            continue;
        };
        if !orphan.alive {
            continue;
        }

        let looks_like_qemu = orphan
            .command
            .as_deref()
            .map(|command| command.contains("qemu-system"))
            .unwrap_or(false);

        if !options.kill || !(options.force || looks_like_qemu) {
            continue;
        }

        terminate_pid(pid);
        orphan.alive = process::process_alive(pid);
    }

    for orphan in &orphans {
        if orphan.alive {
            continue;
        }
        if let Err(err) = fs::remove_dir_all(&orphan.dir) {
            eprintln!(
                "[harness] warning: could not remove {}: {err}",
                orphan.dir.display()
            );
        }
    }

    Ok(orphans)
}

/// SIGTERM, brief wait, then SIGKILL for a stray pid.
fn terminate_pid(pid: u32) {
    // The group id is unknown for orphans; `signal_group` falls back to the
    // direct pid when `killpg` finds no such group.
    process::terminate_pid(pid, pid as i32, Duration::from_secs(3));
}

fn unix_secs(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The scratch root must never be relative: a relative one puts harness
    /// artifacts and test fixtures inside the source tree, where the build-input
    /// cleanliness gate cannot see them and where they outlive the run.
    #[test]
    fn temp_base_rejects_an_empty_or_relative_tmpdir() {
        assert_eq!(
            resolve_temp_base(PathBuf::from("")),
            PathBuf::from(FALLBACK_TEMP),
            "a set-but-empty TMPDIR must not resolve to the working directory"
        );
        assert_eq!(
            resolve_temp_base(PathBuf::from("relative/scratch")),
            PathBuf::from(FALLBACK_TEMP),
            "a relative TMPDIR must not resolve inside the worktree"
        );
        assert_eq!(
            resolve_temp_base(PathBuf::from("/var/tmp")),
            PathBuf::from("/var/tmp"),
            "an absolute temp root must be passed through untouched"
        );
        // The live configuration, not just the rule: whatever this run's environment
        // says, paths derived from it must be absolute.
        assert!(
            temp_base().is_absolute(),
            "temp_base() returned {:?}; harness scratch would land in the source tree",
            temp_base()
        );
        assert!(
            artifacts_root().is_absolute(),
            "artifacts_root() returned {:?}; run directories would land in the source tree",
            artifacts_root()
        );
    }

    /// Private artifact root so tests never see each other's run dirs.
    fn test_root(name: &str) -> PathBuf {
        let dir = temp_base().join(format!(
            "aios-harness-test-{}-{}-{}",
            name,
            std::process::id(),
            RUN_COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir_all(&dir).expect("create test root");
        dir
    }

    fn run_in(root: &Path) -> RunContext {
        RunContext::create_in(root).expect("create run context")
    }

    /// Set a file's modification time (used to fabricate stale artifacts).
    fn set_mtime(path: &Path, secs_ago: u64) {
        use std::os::unix::ffi::OsStrExt;
        let target = std::time::SystemTime::now() - Duration::from_secs(secs_ago);
        let secs = target.duration_since(UNIX_EPOCH).expect("time").as_secs() as libc::time_t;
        let times = [libc::timeval {
            tv_sec: secs,
            tv_usec: 0,
        }; 2];
        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).expect("cstring");
        unsafe {
            libc::utimes(c_path.as_ptr(), times.as_ptr());
        }
    }

    fn write_artifact(run: &RunContext, name: &str, contents: &str) -> PathBuf {
        let path = run.artifact(name);
        fs::write(&path, contents).expect("write artifact");
        path
    }

    /// A perfect, green serial log: everything the kernel emits on a passing
    /// run. Used to plant logs the harness must *refuse* to certify — the
    /// planted content is never the problem, the provenance is.
    const PLANTED_PASS_LOG: &str = "\
Hardware discovery complete.
Boot shell ready.
[TEST:BEGIN] boot
[TEST:PASS] boot
[TEST:BEGIN] ring3_entry
[TEST:PASS] ring3_entry
[TEST:SUITE_COMPLETE] passed=2 failed=0
";

    #[test]
    fn run_ids_are_unique() {
        let ids: std::collections::BTreeSet<String> = (0..250).map(|_| next_run_id()).collect();
        assert_eq!(ids.len(), 250, "run ids collided");
        assert!(ids.iter().all(|id| id.starts_with(RUN_PREFIX)));
    }

    #[test]
    fn successive_run_dirs_never_collide() {
        let root = test_root("successive");
        let mut dirs = std::collections::BTreeSet::new();
        for _ in 0..25 {
            let run = run_in(&root);
            assert!(
                dirs.insert(run.dir().to_path_buf()),
                "run dir reused: {}",
                run.dir().display()
            );
            assert!(run.dir().is_dir());
        }
        assert_eq!(dirs.len(), 25);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn concurrent_run_dirs_are_independent() {
        let root = test_root("concurrent");
        let shared = root.clone();

        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|thread| {
                    let owned = shared.clone();
                    scope.spawn(move || {
                        let mut dirs = Vec::new();
                        for index in 0..10 {
                            let run = run_in(&owned);
                            // Each run owns its artifacts: no cross-talk.
                            let path = run.artifact("marker.txt");
                            fs::write(&path, format!("{thread}-{index}")).expect("write marker");
                            assert_eq!(
                                fs::read_to_string(&path).expect("read marker"),
                                format!("{thread}-{index}"),
                                "another run overwrote our artifact"
                            );
                            dirs.push(run.dir().to_path_buf());
                        }
                        dirs
                    })
                })
                .collect();

            let mut all = Vec::new();
            for handle in handles {
                all.extend(handle.join().expect("thread panicked"));
            }

            let unique: std::collections::BTreeSet<_> = all.iter().collect();
            assert_eq!(
                unique.len(),
                all.len(),
                "concurrent runs shared a directory"
            );
        });

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn run_dir_is_removed_on_drop() {
        let root = test_root("drop");
        let dir = {
            let run = run_in(&root);
            write_artifact(&run, "artifact.txt", "data");
            let dir = run.dir().to_path_buf();
            assert!(dir.is_dir());
            dir
        };
        assert!(!dir.exists(), "run directory leaked: {}", dir.display());
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn run_dir_survives_when_kept() {
        let root = test_root("keep");
        let dir = {
            let mut run = run_in(&root);
            run.keep_artifacts();
            assert!(run.keeps_artifacts());
            write_artifact(&run, "artifact.txt", "data");
            run.dir().to_path_buf()
        };
        assert!(dir.is_dir(), "kept run directory was removed");
        assert!(dir.join("artifact.txt").exists());
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn artifacts_stay_inside_the_run_dir() {
        let root = test_root("paths");
        let run = run_in(&root);
        for path in [
            run.serial_log(),
            run.pidfile(),
            run.ovmf_vars(),
            run.disk_image(),
            run.scratch_image(),
            run.scratch_ro_image(),
            run.monitor_socket(),
            run.artifact("qemu.stderr"),
        ] {
            assert!(
                path.starts_with(run.dir()),
                "artifact escaped the run dir: {}",
                path.display()
            );
        }
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn manifest_round_trips() {
        let root = test_root("manifest");
        let run = run_in(&root);
        let manifest = run.manifest().expect("manifest");
        assert_eq!(manifest.run_id, run.id());
        assert_eq!(manifest.pid, std::process::id());
        assert!(manifest.created_unix > 1_700_000_000);
        assert_eq!(manifest, RunManifest::from_dir(run.dir()).expect("reload"));
        assert_eq!(
            manifest,
            RunManifest::from_text(&manifest.to_text()).expect("parse")
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn extended_manifest_round_trips() {
        let extras = ManifestExtras {
            qemu_bin: Some("/usr/bin/qemu-system-x86_64".to_string()),
            qemu_argv: Some("-machine pc -m 2048".to_string()),
            machine: Some("pc".to_string()),
            cpus: Some(2),
            memory_mb: Some(2048),
            budget_total_secs: Some(90),
            budget_inactivity_secs: Some(45),
            ovmf_dir: Some("/firmware".to_string()),
            ovmf_code_sha256: Some("c0".repeat(32)),
            ovmf_vars_sha256: Some("v0".repeat(32)),
            disk_image_sha256: Some("d0".repeat(32)),
            kernel_efi_sha256: Some("k0".repeat(32)),
            source_digest: Some("s0".repeat(32)),
            kernel_route: Some("default".to_string()),
            rustc: Some("rustc 1.87.0".to_string()),
            cargo: Some("cargo 1.87.0".to_string()),
            run_elapsed_secs: Some(42.5),
            verdicts: Some("boot=PASS;ring3_entry=PASS".to_string()),
            totals: Some("pass:2,fail:0,skip:0,timeout:0".to_string()),
        };
        let root = test_root("manifest-full");
        let run = run_in(&root);
        run.finalize(&extras).expect("finalize");

        let manifest = run.manifest().expect("manifest");
        assert_eq!(manifest.cpus, Some(2));
        assert_eq!(manifest.machine.as_deref(), Some("pc"));
        assert_eq!(manifest.ovmf_code_sha256, Some("c0".repeat(32)));
        assert_eq!(manifest.disk_image_sha256, Some("d0".repeat(32)));
        let elapsed = manifest.run_elapsed_secs.expect("elapsed");
        assert!((elapsed - 42.5).abs() < 1e-9, "elapsed drifted: {elapsed}");
        assert_eq!(
            manifest.verdicts.as_deref(),
            Some("boot=PASS;ring3_entry=PASS")
        );

        // Parsed -> reserialized -> reparsed is identity.
        assert_eq!(manifest, RunManifest::from_dir(run.dir()).expect("reload"));
        assert_eq!(
            manifest,
            RunManifest::from_text(&manifest.to_text()).expect("reparse")
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn manifest_parses_evidenced_run() {
        // A hand-written manifest exactly as a reproducible run records it.
        let text = "run_id=aios-run-abc\n\
            created_unix=1750000000\n\
            pid=4242\n\
            git_branch=agent/opencode-validation\n\
            git_commit=eaf09a3e82a81ba3eb4f86e2e6a1c3f3b3c3f4f5\n\
            git_short_commit=eaf09a3e\n\
            git_dirty=0\n\
            qemu_bin=/usr/bin/qemu-system-x86_64\n\
            qemu_argv=-accel tcg -machine pc,accel=tcg -cpu max -smp 2 -m 2048\n\
            machine=pc\n\
            cpus=2\n\
            memory_mb=2048\n\
            budget_total_secs=90\n\
            budget_inactivity_secs=45\n\
            ovmf_dir=$HOME/aios-tools/ovmf-x64\n\
            ovmf_code_sha256=aaa\n\
            ovmf_vars_sha256=bbb\n\
            disk_image_sha256=abc123\n\
            kernel_efi_sha256=def456\n\
            source_digest=deadbeef\n\
            rustc=rustc 1.87.0 (abc)\n\
            cargo=cargo 1.87.0\n\
            run_elapsed_secs=42.500\n\
            verdicts=boot=PASS;controlled_migration=SKIP;ring3_entry=PASS\n\
            totals=pass:2,fail:0,skip:1,timeout:0";
        let manifest = RunManifest::from_text(text).expect("parse");
        assert_eq!(manifest.run_id, "aios-run-abc");
        assert_eq!(manifest.pid, 4242);
        assert_eq!(manifest.cpus, Some(2));
        assert_eq!(manifest.budget_total_secs, Some(90));
        assert_eq!(
            manifest.qemu_bin.as_deref(),
            Some("/usr/bin/qemu-system-x86_64")
        );
        assert_eq!(
            manifest.verdicts.as_deref(),
            Some("boot=PASS;controlled_migration=SKIP;ring3_entry=PASS")
        );
        assert_eq!(
            manifest.totals.as_deref(),
            Some("pass:2,fail:0,skip:1,timeout:0")
        );
        assert_eq!(
            manifest.git.branch.as_deref(),
            Some("agent/opencode-validation")
        );
        assert!(!manifest.git.dirty);
    }

    #[test]
    fn manifest_ignores_unknown_keys() {
        let text = "run_id=aios-run-abc\n\
            created_unix=1750000000\n\
            pid=7\n\
            future_field=not-a-problem";
        let manifest = RunManifest::from_text(text).expect("parse");
        assert_eq!(manifest.run_id, "aios-run-abc");
        assert!(manifest.qemu_bin.is_none());
        assert!(manifest.verdicts.is_none());
    }

    #[test]
    fn manifest_requires_core_keys() {
        // Only extras, no run identity: not a manifest.
        assert!(RunManifest::from_text("machine=pc\ncpus=2\n").is_none());
        assert!(RunManifest::from_text("").is_none());
    }

    #[test]
    fn old_manifests_still_parse() {
        // A manifest from before Checkpoint 3 is fully readable: the optional
        // reproducibility fields simply default to absent.
        let text = "run_id=aios-run-abc\ncreated_unix=1750000000\npid=9";
        let manifest = RunManifest::from_text(text).expect("parse");
        assert_eq!(manifest.run_id, "aios-run-abc");
        assert_eq!(manifest.cpus, None);
        assert_eq!(manifest.ovmf_code_sha256, None);
        assert_eq!(manifest.verdicts, None);
    }

    #[test]
    fn finalize_is_idempotent() {
        let root = test_root("manifest-finalize");
        let run = run_in(&root);

        let base = run.manifest().expect("manifest");
        assert!(base.disk_image_sha256.is_none());

        let partial = ManifestExtras {
            cpus: Some(4),
            ..Default::default()
        };
        run.finalize(&partial).expect("finalize partial");
        let once = run.manifest().expect("manifest");
        assert_eq!(once.cpus, Some(4));
        assert_eq!(once.memory_mb, None);

        run.finalize(&partial).expect("finalize again");
        let twice = run.manifest().expect("manifest");
        assert_eq!(once, twice, "applying the same extras twice must not drift");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn manifest_records_git_provenance() {
        let root = test_root("manifest-git");
        let run = run_in(&root);
        let manifest = run.manifest().expect("manifest");

        // Gate D: every run records branch/commit/dirty state.
        assert!(
            manifest.git.available,
            "no git state recorded: {manifest:?}"
        );
        let commit = manifest.git.commit.as_deref().unwrap_or_default();
        assert_eq!(commit.len(), 40, "unexpected commit: {commit:?}");
        assert!(manifest.git.branch.is_some(), "no branch recorded");
        assert_eq!(manifest.git, run.git());

        let text = fs::read_to_string(run.dir().join(MANIFEST_NAME)).expect("manifest file");
        assert!(text.contains("git_branch="));
        assert!(text.contains("git_commit="));
        assert!(text.contains("git_dirty="));
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn finalize_never_replaces_the_frozen_build_identity() {
        // The relabel protection: a run manifest is written once with the
        // cached, per-process git identity, and finalize (run teardown) can
        // only add reproducibility evidence — the identity fields (`git`,
        // `created_unix`, `run_id`, `pid`) are immutable. A ref moving mid-run
        // therefore cannot change what this run says it executed.
        let root = test_root("identity-frozen");
        let run = run_in(&root);
        let before = run.manifest().expect("manifest");

        let extras = ManifestExtras {
            qemu_bin: Some("/usr/bin/qemu-system-x86_64".to_string()),
            disk_image_sha256: Some("abc".to_string()),
            source_digest: Some("s0".repeat(64)),
            run_elapsed_secs: Some(12.5),
            verdicts: Some("boot=PASS".to_string()),
            totals: Some("passed=1".to_string()),
            ..ManifestExtras::default()
        };
        run.finalize(&extras).expect("finalize");

        let after = run.manifest().expect("manifest");
        assert_eq!(
            after.git, before.git,
            "git identity must never be relabeled"
        );
        assert_eq!(after.created_unix, before.created_unix);
        assert_eq!(after.run_id, before.run_id);
        assert_eq!(after.pid, before.pid);
        assert_eq!(after.disk_image_sha256.as_deref(), Some("abc"));
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn manifest_without_git_lines_still_parses() {
        let old = "run_id=aios-run-1\ncreated_unix=1700000000\npid=42\n";
        let manifest = RunManifest::from_text(old).expect("parse");
        assert_eq!(manifest.run_id, "aios-run-1");
        assert_eq!(manifest.pid, 42);
        assert!(!manifest.git.available);
    }

    #[test]
    fn verify_artifact_accepts_a_fresh_artifact() {
        let root = test_root("fresh");
        let run = run_in(&root);
        let path = write_artifact(&run, "serial.log", "[TEST:PASS] boot\n");
        assert_eq!(verify_artifact(&path, &run), Ok(()));
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn verify_artifact_rejects_missing() {
        let root = test_root("missing");
        let run = run_in(&root);
        let path = run.artifact("serial.log");
        assert!(matches!(
            verify_artifact(&path, &run),
            Err(ArtifactProblem::Missing { .. })
        ));
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn verify_artifact_rejects_empty() {
        let root = test_root("empty");
        let run = run_in(&root);
        let path = write_artifact(&run, "serial.log", "");
        assert!(matches!(
            verify_artifact(&path, &run),
            Err(ArtifactProblem::Empty { .. })
        ));
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn verify_artifact_rejects_foreign_path() {
        let root = test_root("foreign");
        let run = run_in(&root);

        // A file outside this run's directory, even if brand new.
        let outside = root.join("someone-elses.log");
        fs::write(&outside, "[TEST:SUITE_COMPLETE] passed=9 failed=0\n").expect("write");
        assert!(matches!(
            verify_artifact(&outside, &run),
            Err(ArtifactProblem::Foreign { .. })
        ));

        // ... and one that belongs to a *different* run.
        let other = run_in(&root);
        let theirs = write_artifact(&other, "serial.log", "[TEST:PASS] boot\n");
        assert!(matches!(
            verify_artifact(&theirs, &run),
            Err(ArtifactProblem::Foreign { .. })
        ));
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn verify_artifact_rejects_stale_mtime() {
        let root = test_root("stale");
        let run = run_in(&root);
        let path = write_artifact(&run, "serial.log", "[TEST:PASS] boot\n");
        set_mtime(&path, 3_600);

        match verify_artifact(&path, &run) {
            Err(ArtifactProblem::Stale { age, .. }) => assert!(age > Duration::from_secs(3_000)),
            other => panic!("expected a stale artifact, got {other:?}"),
        }
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn load_serial_log_rejects_stale_and_foreign_logs() {
        let root = test_root("load");
        let run = run_in(&root);

        assert!(matches!(
            load_serial_log(&run),
            Err(ArtifactProblem::Missing { .. })
        ));

        let path = write_artifact(&run, "serial.log", "[TEST:PASS] boot\n");
        set_mtime(&path, 600);
        assert!(matches!(
            load_serial_log(&run),
            Err(ArtifactProblem::Stale { .. })
        ));
        fs::remove_dir_all(&root).ok();
    }

    /// A log outside the run directory is refused even when it is brand new
    /// and perfectly green — including when the run's *own* log path is a
    /// symlink onto it, which is exactly what a shared or reused serial path
    /// looks like in practice. Content cannot save it; provenance decides.
    #[test]
    fn a_foreign_log_reached_through_a_symlink_is_refused() {
        let root = test_root("foreign-symlink");
        let run = run_in(&root);

        // Someone else's passing log, outside every run directory.
        let foreign_root = test_root("foreign-source");
        let foreign = foreign_root.join("someone-elses.log");
        fs::write(&foreign, PLANTED_PASS_LOG).expect("write foreign log");

        // This run's log path resolves onto it.
        std::os::unix::fs::symlink(&foreign, run.serial_log()).expect("symlink");
        assert!(
            run.serial_log().exists(),
            "the planted symlink must be visible, or the test proves nothing"
        );

        match load_serial_log(&run) {
            Err(ArtifactProblem::Foreign { path, run_id }) => {
                assert_eq!(run_id, run.id());
                assert_eq!(path, run.serial_log());
            }
            other => panic!("expected a foreign artifact, got {other:?}"),
        }

        // ... and the same log read directly is foreign for this run too.
        assert!(matches!(
            verify_artifact(&foreign, &run),
            Err(ArtifactProblem::Foreign { .. })
        ));

        fs::remove_dir_all(&root).ok();
        fs::remove_dir_all(&foreign_root).ok();
    }

    /// A log left in the run directory before the guest starts is *cleared*,
    /// so a run whose guest dies before writing anything cannot inherit a
    /// previous run's passing output.
    #[test]
    fn a_log_planted_before_the_run_is_cleared_not_read() {
        let root = test_root("planted");
        let run = run_in(&root);

        // A leftover from a run that died between creating the directory and
        // spawning QEMU. On its own it is perfectly readable and green.
        fs::write(run.serial_log(), PLANTED_PASS_LOG).expect("plant log");
        assert!(
            load_serial_log(&run).is_ok(),
            "the planted log must read cleanly, or the test proves nothing"
        );

        run.prepare_serial_log().expect("prepare");
        assert!(!run.serial_log().exists(), "planted log survived prepare");

        // Nothing left to certify: the run fails rather than passing on a
        // leftover.
        assert!(matches!(
            load_serial_log(&run),
            Err(ArtifactProblem::Missing { .. })
        ));

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn load_serial_log_reports_truncation() {
        let root = test_root("truncated");
        let run = run_in(&root);
        write_artifact(&run, "serial.log", "[TEST:BEGIN] boot\n[TEST:PA");
        let log = load_serial_log(&run).expect("load");
        assert!(log.truncated);
        assert!(log.text.contains("[TEST:PA"));

        let run2 = run_in(&root);
        write_artifact(&run2, "serial.log", "[TEST:PASS] boot\n");
        assert!(!load_serial_log(&run2).expect("load").truncated);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn load_serial_log_survives_invalid_utf8() {
        let root = test_root("invalid-utf8");
        let run = run_in(&root);
        fs::write(run.serial_log(), [0xff, 0xfe, b'\n', b'[', b'T']).expect("write");
        let log = load_serial_log(&run).expect("load");
        assert!(log.text.contains('\u{fffd}'));
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn looks_truncated_only_flags_partial_tails() {
        assert!(!looks_truncated(b""));
        assert!(!looks_truncated(b"complete\n"));
        assert!(looks_truncated(b"partial"));
    }

    /// The shape a healthy boot leaves since `shell::selftest` returns into
    /// `shell::run`: a terminated report line, then the prompt.
    const OPEN_CONSOLE: &[u8] = b"[TEST:PASS] persist.marker\r\r\n\
        [TEST:SUITE_COMPLETE] passed=316 failed=0 skipped=3\r\r\naios> ";

    #[test]
    fn an_open_console_prompt_is_not_reported_as_a_torn_log() {
        assert!(
            looks_truncated(OPEN_CONSOLE),
            "the raw newline test must still see no newline, or the pair below proves nothing"
        );
        assert!(
            open_console_tail(OPEN_CONSOLE),
            "a completed report followed by the prompt is the console opening"
        );
    }

    #[test]
    fn a_torn_report_line_stays_fatal_even_with_a_prompt_shaped_tail() {
        // The case the rule exists for: the guest was killed *while reporting
        // success*. The marker is present but never terminated, so no amount of
        // prompt-matching may excuse it.
        let torn = b"[TEST:SUITE_COMPLETE\naios> ";
        assert!(looks_truncated(torn));
        assert!(
            !open_console_tail(torn),
            "an unterminated report marker must keep the log fatal"
        );
    }

    #[test]
    fn a_partial_line_that_is_not_the_prompt_stays_fatal() {
        for tail in [
            &b"[TEST:SUITE_COMPLETE] passed=316 failed=0 skipp"[..],
            &b"multi"[..],
            &b"aios>\n"[..],
            &b"aios>x"[..],
            &b"aios"[..],
        ] {
            assert!(
                !open_console_tail(tail),
                "excused a tail that is not a prompt: {tail:?}"
            );
        }
    }

    #[test]
    fn the_load_path_applies_the_prompt_exception_and_nothing_else() {
        let root = test_root("open-console");
        let run = run_in(&root);
        fs::write(run.serial_log(), OPEN_CONSOLE).expect("write open console");
        assert!(
            !load_serial_log(&run).expect("load").truncated,
            "a boot that reached the console was still called truncated"
        );
        fs::write(run.serial_log(), b"[TEST:SUITE_COMPLETE\naios> ").expect("write torn");
        assert!(
            load_serial_log(&run).expect("load").truncated,
            "a torn report line was excused"
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn prepare_serial_log_clears_any_leftover() {
        let root = test_root("prepare");
        let run = run_in(&root);
        write_artifact(&run, "serial.log", "old output\n");
        run.prepare_serial_log().expect("prepare");
        assert!(!run.serial_log().exists());
        run.prepare_serial_log().expect("prepare again");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn recorded_pid_round_trips() {
        let root = test_root("pidfile");
        let run = run_in(&root);
        assert_eq!(run.recorded_pid(), None);
        run.record_pid(4242).expect("record pid");
        assert_eq!(run.recorded_pid(), Some(4242));
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn orphan_scan_finds_a_crashed_run() {
        let root = test_root("orphans");

        // Simulate a crashed run: a live process plus a leftover run dir.
        // The process is spawned without a guard on purpose: nothing may
        // terminate it behind our back except the reaper.
        let mut stray = std::process::Command::new("sleep")
            .arg("120")
            .spawn()
            .expect("spawn sleep");
        let pid = stray.id();

        let crashed = run_in(&root);
        crashed.record_pid(pid).expect("record pid");
        let crashed_dir = crashed.dir().to_path_buf();
        std::mem::forget(crashed); // leak the dir: that is the crash.

        let orphans = leftover_runs_in(&root).expect("scan");
        assert_eq!(orphans.len(), 1, "expected exactly one orphan: {orphans:?}");
        assert_eq!(orphans[0].pid, Some(pid));
        assert!(orphans[0].alive);

        // Reaping kills the stray process and removes the directory.
        let options = ReapOptions {
            kill: true,
            force: true,
        };
        let reaped = reap_orphans_in(&root, &options).expect("reap");
        assert!(!reaped[0].alive, "stray process survived reaping");
        assert!(!process::process_alive(pid), "stray pid {pid} still alive");
        assert!(!crashed_dir.exists(), "orphan dir was not removed");
        assert!(leftover_runs_in(&root).expect("scan").is_empty());

        let _ = stray.kill();
        let _ = stray.wait();
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn orphan_scan_ignores_unrelated_directories() {
        let root = test_root("unrelated");
        fs::create_dir_all(root.join("not-a-run")).expect("mkdir");
        fs::write(root.join("stray-file.txt"), "hello").expect("write");
        assert!(leftover_runs_in(&root).expect("scan").is_empty());
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn reap_without_kill_leaves_live_processes_alone() {
        let root = test_root("no-kill");
        let mut stray = std::process::Command::new("sleep")
            .arg("120")
            .spawn()
            .expect("spawn sleep");
        let pid = stray.id();

        let run = run_in(&root);
        run.record_pid(pid).expect("record pid");
        let dir = run.dir().to_path_buf();
        std::mem::forget(run);

        let orphans = reap_orphans_in(&root, &ReapOptions::default()).expect("reap");
        assert!(orphans[0].alive, "process was killed without --kill");
        assert!(dir.exists(), "dir of a live run was removed");
        assert!(process::process_alive(pid));

        let _ = stray.kill();
        let _ = stray.wait();
        fs::remove_dir_all(&root).ok();
    }

    /// A run that has been created (manifest written, owning xtask alive) but
    /// has not yet launched QEMU has no `qemu.pid`. Before the fix, a
    /// concurrent `cleanup` saw no pidfile, classified it as dead, and removed
    /// the whole directory — while the run was still preparing or, worse, after
    /// QEMU had opened its serial log on an already-unlinked inode. Reproduces
    /// that race: the directory must survive reaping.
    #[test]
    fn preparing_run_without_pidfile_is_not_reaped() {
        let root = test_root("preparing-no-pidfile");

        let run = run_in(&root);
        let dir = run.dir().to_path_buf();
        // Sanity: create_in writes the manifest with this process's pid and no
        // qemu.pid yet.
        assert!(dir.join("manifest.txt").is_file());
        assert!(!dir.join("qemu.pid").exists());
        std::mem::forget(run);

        let orphans = leftover_runs_in(&root).expect("scan");
        assert_eq!(orphans.len(), 1, "expected one orphan: {orphans:?}");
        assert!(
            orphans[0].alive,
            "a preparing run whose owning xtask is alive must not be classified dead"
        );
        assert_eq!(orphans[0].pidfile_pid, None);

        let reaped = reap_orphans_in(&root, &ReapOptions::default()).expect("reap");
        assert!(
            dir.exists(),
            "preparing run directory was reaped (race reproduced): {}",
            dir.display()
        );
        // The orphan is reported but not removed.
        assert_eq!(reaped.len(), 1);
        assert!(reaped[0].alive);

        fs::remove_dir_all(&root).ok();
    }

    /// A run whose owning xtask has exited (manifest pid dead) and which has
    /// no pidfile is a genuine orphan and must be reaped.
    #[test]
    fn orphaned_preparing_run_with_dead_owner_is_reaped() {
        let root = test_root("orphan-dead-owner");

        // Build a run dir by hand with a manifest naming a dead pid, so no
        // live process vouches for it.
        let id = format!("aios-run-{:x}-999999999-0", 1u64);
        let dir = root.join(&id);
        fs::create_dir_all(&dir).expect("mkdir");
        let manifest = format!(
            "run_id={id}\ncreated_unix=1\npid=999999999\ngit_branch=HEAD\ngit_commit=0000000000000000000000000000000000000000\ngit_short_commit=0000000\ngit_dirty=0\n"
        );
        fs::write(dir.join("manifest.txt"), manifest).expect("write manifest");

        assert!(leftover_runs_in(&root).expect("scan")[0].alive == false);
        let reaped = reap_orphans_in(&root, &ReapOptions::default()).expect("reap");
        assert!(!dir.exists(), "dead-owner run dir was not reaped");
        assert_eq!(reaped.len(), 1);

        fs::remove_dir_all(&root).ok();
    }
}
