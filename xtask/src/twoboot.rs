//! Two-boot harness contract (Checkpoint 4).
//!
//! A disposable image produced during the "writer" VM A's run is preserved and
//! identified after A ends, then handed byte-for-byte to the "verifier" VM B,
//! which boots the same bytes again:
//!
//! ```text
//!    [VM A run] --writes--> run dir/disk.img
//!        |                        |
//!        +-- preserve ---------------> identity marker (two-boot)
//!        |
//!   shelf = writer run dir with a two-boot identity marker next to disk.img
//!        |
//!        +-- verified source --> [VM B run] boots the same bytes
//! ```
//!
//! The verifier never points at a path the harness does not own and certify:
//! `[`verify_source`]` is the only door, and it refuses, as hard errors:
//!
//! * physical targets — block/char devices (or symlinks to them),
//! * the pristine canonical image the build gate certifies (`target/disk.img`),
//!   whose bytes belong to the build gate, not to a two-boot handoff,
//! * unmarked shelves — a `disk.img` without the two-boot identity marker, or
//!   whose marker hashes do not match the current bytes (copied, renamed,
//!   overwritten: it is then not the artifact VM A produced),
//! * escaping `disk.img` — a symlink resolving outside its own shelf, and
//! * missing, directory, or non-regular images.
//!
//! NOTE: this checkpoint proves *orchestration*, not filesystem persistence.
//! The guest battery does not yet persist writes across a reboot, so the
//! "written by VM A, read by VM B" handoff is proven at the harness layer by
//! the clearly labeled `vld::twoboot::*` tests, with no claim that any guest
//! state survives. The live two-boot gate (`cargo xtask two-boot`) then boots
//! VM B from the same preserved bytes VM A booted, byte-identical. File-system
//! persistence semantics belong to the storage lane, not to this checkpoint.

use std::fs;
use std::io;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};

/// Name of the born-in-the-harness identity marker that makes a run directory
/// a certified two-boot shelf.
pub const TWO_BOOT_IDENTITY: &str = "two-boot-identity.txt";
/// Name of the preserved boot image inside a shelf.
pub const PRESERVED_DISK: &str = "disk.img";

/// Why a two-boot target cannot be trusted. A refusal is a hard error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TwoBootRefusal {
    /// Path does not exist or is not a directory.
    NotAShelf { path: PathBuf },
    /// The identity marker is missing: the image was not produced by a
    /// writer run of this harness, so it is ambiguous.
    Unmarked { path: PathBuf },
    /// The marker is present but malformed (missing `preserved_sha256`).
    MalformedMarker { path: PathBuf, detail: String },
    /// The preserved bytes no longer match the identity marker (mixup/tamper).
    BytesChanged {
        shelf: PathBuf,
        marker_sha256: String,
        current_sha256: String,
    },
    /// The image is or points at a physical device, never a disposable copy.
    PhysicalTarget { path: PathBuf },
    /// The verified image is the pristine canonical build output.
    PristineImage { path: PathBuf },
    /// `disk.img` inside the shelf is not a regular file it owns (missing,
    /// directory, or a symlink escaping the shelf).
    NotOwnedRegularFile { path: PathBuf },
    /// IO failed while checking the shelf.
    Io { path: PathBuf, detail: String },
}

impl std::fmt::Display for TwoBootRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAShelf { path } => {
                write!(f, "not a two-boot shelf: {}", path.display())
            }
            Self::Unmarked { path } => write!(
                f,
                "refusing ambiguous target: {} has no two-boot identity marker (\
                 copies and renamed images are not the artifact the writer produced)",
                path.display()
            ),
            Self::MalformedMarker { path, detail } => write!(
                f,
                "refusing {}: two-boot identity marker is malformed ({detail})",
                path.display()
            ),
            Self::BytesChanged {
                shelf,
                marker_sha256,
                current_sha256,
            } => write!(
                f,
                "shelf {} fails verification: marker records {marker_sha256} but the \
                 current bytes are {current_sha256} — the image was not preserved \
                 unchanged",
                shelf.display()
            ),
            Self::PhysicalTarget { path } => write!(
                f,
                "refusing physical target: {} is a device node — the verifier only \
                 boots disposable harness-owned copies",
                path.display()
            ),
            Self::PristineImage { path } => write!(
                f,
                "refusing pristine canonical image: {} is the build gate's own output, \
                 not a two-boot handoff artifact",
                path.display()
            ),
            Self::NotOwnedRegularFile { path } => write!(
                f,
                "refusing {}: inside a shelf the preserved image must be a regular \
                 file the shelf itself owns",
                path.display()
            ),
            Self::Io { path, detail } => {
                write!(f, "cannot inspect {}: {detail}", path.display())
            }
        }
    }
}

impl std::error::Error for TwoBootRefusal {}

/// The identity carried by a certified two-boot shelf.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreservedInfo {
    /// Content hash of the preserved image, as recorded by the marker and
    /// re-derived from the bytes before a verifier run.
    pub sha256: String,
    /// Image size in bytes.
    pub size: u64,
    /// Run id of the writer VM A that produced the image.
    pub writer_run_id: Option<String>,
    /// Git provenance of the tree that built the writer.
    pub writer_git: Option<String>,
    /// Unix timestamp the shelf was preserved at.
    pub created_unix: u64,
}

/// The canonical build-gate output. The pristine image is never a valid
/// two-boot handoff subject: it carries no write history and no identity marker.
pub fn pristine_image_path() -> PathBuf {
    crate::provenance::ArtifactPaths::resolve(&crate::build::project_root()).disk_image
}

fn marker_path(shelf: &Path) -> PathBuf {
    shelf.join(TWO_BOOT_IDENTITY)
}

fn image_path(shelf: &Path) -> PathBuf {
    shelf.join(PRESERVED_DISK)
}

/// Physical-target check that follows symlinks: a device node (or any path
/// resolving to one) is never an acceptable verifier source.
fn is_device(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.file_type())
        .map(|ft| ft.is_block_device() || ft.is_char_device())
        .unwrap_or(false)
}

/// Resolve a shelf image to its canonical file and refuse, whatever it is.
///
/// `expected_pristine` is the canonical build output that must not be verified
/// through the two-boot door. Production passes [`pristine_image_path`];
/// tests pass a disposable equivalent.
pub fn verify_source(
    shelf: &Path,
    expected_pristine: &Path,
) -> Result<PreservedInfo, TwoBootRefusal> {
    let meta = fs::symlink_metadata(shelf).map_err(|e| TwoBootRefusal::Io {
        path: shelf.to_path_buf(),
        detail: e.to_string(),
    })?;
    if !meta.is_dir() {
        return Err(TwoBootRefusal::NotAShelf {
            path: shelf.to_path_buf(),
        });
    }

    let marker = match fs::read_to_string(marker_path(shelf)) {
        Ok(text) => text,
        Err(_) => {
            return Err(TwoBootRefusal::Unmarked {
                path: shelf.to_path_buf(),
            })
        }
    };
    let record = parse_identity(&marker).ok_or_else(|| TwoBootRefusal::MalformedMarker {
        path: marker_path(shelf),
        detail: "missing required preserved_sha256".to_string(),
    })?;

    let image = image_path(shelf);
    // Physical targets refuse first: a device node (possibly reached through a
    // symlink) is never a disposable boot image, whatever a marker claims.
    if is_device(&image) {
        return Err(TwoBootRefusal::PhysicalTarget { path: image });
    }
    let meta = fs::symlink_metadata(&image).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            TwoBootRefusal::NotOwnedRegularFile {
                path: image.clone(),
            }
        } else {
            TwoBootRefusal::Io {
                path: image.clone(),
                detail: e.to_string(),
            }
        }
    })?;
    if !meta.is_file() {
        return Err(TwoBootRefusal::NotOwnedRegularFile { path: image });
    }

    // The image must be a real file inside its own shelf: a symlink that
    // escapes to another artifact (or to the pristine output) is ambiguous.
    let canonical = fs::canonicalize(&image).unwrap_or_else(|_| image.clone());
    let shelf_canonical = fs::canonicalize(shelf).unwrap_or_else(|_| shelf.to_path_buf());
    if !canonical.starts_with(&shelf_canonical) {
        return Err(TwoBootRefusal::NotOwnedRegularFile { path: image });
    }
    let pristine_canonical =
        fs::canonicalize(expected_pristine).unwrap_or_else(|_| expected_pristine.to_path_buf());
    if canonical == pristine_canonical {
        return Err(TwoBootRefusal::PristineImage { path: image });
    }

    let sha256 = crate::provenance::sha256_file(&canonical).map_err(|e| TwoBootRefusal::Io {
        path: canonical.clone(),
        detail: e.to_string(),
    })?;
    if sha256 != record.sha256 {
        return Err(TwoBootRefusal::BytesChanged {
            shelf: shelf.to_path_buf(),
            marker_sha256: record.sha256,
            current_sha256: sha256,
        });
    }

    Ok(record)
}

/// Turn a writer run directory into a certified two-boot shelf: write the
/// identity marker next to its `disk.img`. The writer's per-run disk is then
/// the preserved and identified artifact handed to the verifier.
///
/// The writer disk is in the writer's own run directory (never the pristine
/// `target/disk.img`, never a device), so a shelf is always a harness-owned,
/// disposable copy.
pub fn preserve_image(
    writer_run_dir: &Path,
    expected_pristine: &Path,
) -> Result<PreservedInfo, TwoBootRefusal> {
    let shelf = writer_run_dir.to_path_buf();
    let image = image_path(&shelf);

    if is_device(&image) {
        return Err(TwoBootRefusal::PhysicalTarget { path: image });
    }
    let canonical = fs::canonicalize(&image).unwrap_or_else(|_| image.clone());
    let pristine_canonical =
        fs::canonicalize(expected_pristine).unwrap_or_else(|_| expected_pristine.to_path_buf());
    if canonical == pristine_canonical {
        return Err(TwoBootRefusal::PristineImage { path: image });
    }

    let sha256 = crate::provenance::sha256_file(&canonical).map_err(|e| TwoBootRefusal::Io {
        path: canonical.clone(),
        detail: e.to_string(),
    })?;
    let size = fs::metadata(&canonical)
        .map_err(|e| TwoBootRefusal::Io {
            path: canonical.clone(),
            detail: e.to_string(),
        })?
        .len();

    let info = PreservedInfo {
        writer_run_id: shelf
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_string),
        writer_git: None,
        sha256: sha256.clone(),
        size,
        created_unix: now_unix_secs(),
    };
    let identity = render_identity(&info);
    fs::write(marker_path(&shelf), identity).map_err(|e| TwoBootRefusal::Io {
        path: marker_path(&shelf),
        detail: e.to_string(),
    })?;
    Ok(info)
}

/// Parse a two-boot identity marker.
pub fn parse_identity(text: &str) -> Option<PreservedInfo> {
    let mut info = PreservedInfo {
        sha256: String::new(),
        size: 0,
        writer_run_id: None,
        writer_git: None,
        created_unix: 0,
    };
    for line in text.lines() {
        if line.starts_with('#') {
            continue;
        }
        let (key, value) = line.split_once('=')?;
        match key.trim() {
            "preserved_sha256" => info.sha256 = value.trim().to_string(),
            "size" => info.size = value.trim().parse().ok()?,
            "writer_run_id" => info.writer_run_id = Some(value.trim().to_string()),
            "writer_git" => info.writer_git = Some(value.trim().to_string()),
            "created_unix" => info.created_unix = value.trim().parse().ok()?,
            _ => {}
        }
    }
    if info.sha256.is_empty() || info.size == 0 {
        return None;
    }
    Some(info)
}

fn render_identity(info: &PreservedInfo) -> String {
    let mut out = format!(
        "artifact=two-boot\npreserved_sha256={}\nsize={}\n",
        info.sha256, info.size
    );
    if let Some(run) = &info.writer_run_id {
        out.push_str(&format!("writer_run_id={run}\n"));
    }
    if let Some(git) = &info.writer_git {
        out.push_str(&format!("writer_git={git}\n"));
    }
    out.push_str(&format!("created_unix={}\n", info.created_unix));
    out
}

/// tiny wrapper so tests can also fabricate deterministic timestamps.
fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn tmp_root(name: &str) -> PathBuf {
        let dir = crate::run::temp_base().join(format!(
            "aios-twoboot-test-{name}-{}-{}",
            std::process::id(),
            PROBE.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        fs::create_dir_all(&dir).expect("create test root");
        dir
    }

    static PROBE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    /// Fabricate a "writer" run dir with a disposable disk of known bytes.
    fn fake_writer_run(root: &Path, bytes: &[u8]) -> PathBuf {
        let run = root.join("aios-run-writer-1");
        fs::create_dir_all(&run).expect("run dir");
        fs::write(run.join(PRESERVED_DISK), bytes).expect("write image");
        run
    }

    /// A pristine-image stand-in so the refusal is testable without touching
    /// the real build output. The check only sees the path, never the file.
    fn fake_pristine(it: &Path) -> PathBuf {
        it.join("target").join("disk.img")
    }

    #[test]
    fn twoboot_orchestration_handover_is_byte_identical() {
        // The labeled harness-level proof (clear label: orchestration only,
        // NOT filesystem persistence): an image produced in the writer's run
        // dir is preserved, identified and then verified as the byte-identical
        // artifact a verifier would boot.
        let root = tmp_root("handover");
        let writer = fake_writer_run(&root, b"AIOS-WRITER-BYTES-\x00\x01\x02");
        let pristine = fake_pristine(&root);

        let before = fs::read(writer.join(PRESERVED_DISK)).expect("writer image");
        let info = preserve_image(&writer, &pristine).expect("preserve");
        let expected = crate::provenance::sha256_file(&writer.join(PRESERVED_DISK)).expect("sha");

        assert_eq!(info.sha256, expected, "marker must record the real hash");
        assert_eq!(info.writer_run_id.as_deref(), Some("aios-run-writer-1"));

        // Verifier side: the same shelf re-derives the hash and it matches the
        // marker — the exact bytes the writer produced are the verifier's boot
        // source. A verifier boot then copies THIS file, byte for byte.
        let verified = verify_source(&writer, &pristine).expect("verify shelf");
        assert_eq!(verified.sha256, info.sha256);

        let after = fs::read(writer.join(PRESERVED_DISK)).expect("preserved image");
        assert_eq!(after, before, "preservation must not alter the bytes");
        assert!(
            writer.join(TWO_BOOT_IDENTITY).is_file(),
            "preserve must write the identity marker"
        );

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn twoboot_marks_are_parseable() {
        let text = "artifact=two-boot\n\
            preserved_sha256=abc123def\n\
            size=4096\n\
            writer_run_id=aios-run-w-9\n\
            writer_git=agent/opencode-validation@5e09ccf\n\
            created_unix=1750000000\n";
        let info = parse_identity(text).expect("parse");
        assert_eq!(info.sha256, "abc123def");
        assert_eq!(info.size, 4096);
        assert_eq!(info.writer_run_id.as_deref(), Some("aios-run-w-9"));
        assert_eq!(info.created_unix, 1_750_000_000);
        assert!(parse_identity("size=1\n").is_none(), "no sha -> malformed");
    }

    #[test]
    fn twoboot_refuses_a_symlink_to_a_device() {
        if !Path::new("/dev/zero").exists() {
            return;
        }
        let root = tmp_root("device");
        let writer = fake_writer_run(&root, b"bytes");
        preserve_image(&writer, &fake_pristine(&root)).expect("preserve");
        fs::remove_file(writer.join(PRESERVED_DISK)).unwrap();
        symlink("/dev/zero", writer.join(PRESERVED_DISK)).expect("symlink");

        match verify_source(&writer, &fake_pristine(&root)) {
            Err(TwoBootRefusal::PhysicalTarget { .. }) => {}
            other => panic!("expected PhysicalTarget refusal, got {other:?}"),
        }
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn twoboot_refuses_unmarked_image() {
        let root = tmp_root("unmarked");
        let writer = fake_writer_run(&root, b"bytes");
        match verify_source(&writer, &fake_pristine(&root)) {
            Err(TwoBootRefusal::Unmarked { .. }) => {}
            other => panic!("expected Unmarked refusal, got {other:?}"),
        }
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn twoboot_refuses_changed_bytes() {
        let root = tmp_root("changed");
        let writer = fake_writer_run(&root, b"original-bytes");
        preserve_image(&writer, &fake_pristine(&root)).expect("preserve");

        // The shelf no longer holds what the writer produced.
        fs::write(writer.join(PRESERVED_DISK), b"tampered-bytes!").unwrap();
        match verify_source(&writer, &fake_pristine(&root)) {
            Err(TwoBootRefusal::BytesChanged { .. }) => {}
            other => panic!("expected BytesChanged refusal, got {other:?}"),
        }
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn twoboot_refuses_pristine_canonical_image() {
        let root = tmp_root("pristine");
        let pristine_file = fake_pristine(&root);
        fs::create_dir_all(pristine_file.parent().unwrap()).unwrap();
        fs::write(&pristine_file, b"pristine").unwrap();

        // A caller that mistakes the build gate's own output for a run-dir
        // shelf (preserving `target/disk.img` as if a writer had produced it)
        // must be refused: the pristine image carries no write history and is
        // not a two-boot handoff artifact.
        match preserve_image(pristine_file.parent().unwrap(), &pristine_file) {
            Err(TwoBootRefusal::PristineImage { .. }) => {}
            other => panic!("expected PristineImage refusal, got {other:?}"),
        }
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn twoboot_refuses_escaping_symlink() {
        let root = tmp_root("escape");
        let writer = fake_writer_run(&root, b"bytes");
        preserve_image(&writer, &fake_pristine(&root)).expect("preserve");

        let outside = root.join("elsewhere.img");
        fs::write(&outside, b"foreign bytes").unwrap();
        fs::remove_file(writer.join(PRESERVED_DISK)).unwrap();
        symlink(&outside, writer.join(PRESERVED_DISK)).expect("symlink");

        match verify_source(&writer, &fake_pristine(&root)) {
            Err(TwoBootRefusal::NotOwnedRegularFile { .. }) => {}
            other => panic!("expected NotOwnedRegularFile refusal, got {other:?}"),
        }
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn twoboot_refuses_missing_image() {
        let root = tmp_root("missing");
        let writer = fake_writer_run(&root, b"bytes");
        preserve_image(&writer, &fake_pristine(&root)).expect("preserve");
        fs::remove_file(writer.join(PRESERVED_DISK)).unwrap();

        match verify_source(&writer, &fake_pristine(&root)) {
            Err(TwoBootRefusal::NotOwnedRegularFile { .. }) => {}
            other => panic!("expected NotOwnedRegularFile refusal, got {other:?}"),
        }
        fs::remove_dir_all(&root).ok();
    }
}
