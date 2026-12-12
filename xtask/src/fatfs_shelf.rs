//! Born-in-harness identity for the writable FAT volume (C3).
//!
//! The clean-persistence handoff (`cargo xtask acceptance`, persistence stage)
//! has the same shape as the disk two-boot shelf in [`crate::twoboot`], applied
//! to `scratch-fatfs-rw.img` instead of `disk.img`:
//!
//! ```text
//!   writer run -> scratch-fatfs-rw.img (PERSIST.TXT ESTABLISHED)
//!                 + fatfs-shelf-identity.txt  <- identity marker
//!   verifier run: AIOS_FATFS_RW_REUSE = writer shelf image
//! ```
//!
//! The marker is written **by this harness, into the writer's own run
//! directory**, at the handoff moment — never by the guest, never by a
//! regenerated empty volume. It records the *captured bytes* (`preserved_sha256`,
//! `size`) and the *same-run binding* (`writer_run_id`). That seals the image:
//!
//! * an unmarked directory is not a writable-volume shelf;
//! * a malformed marker is not a handoff record;
//! * bytes that no longer match the marker (copied, tampered, or **regenerated**
//!   — swapped for a fresh [`crate::fatfs_fixture::build_empty_writable`] volume)
//!   are refused;
//! * a device node (possibly reached through a symlink) is never a disposable
//!   boot image;
//! * the marker records which run produced the bytes, so a verifier cannot
//!   silently boot some *other* run's volume.
//!
//! It is an *identity* record for the handoff subject, not a statement about
//! the verifier's post-boot bytes: the verifier legitimately mutates its own
//! copy during the recovery/verify boot, so no pre/post byte-equality is ever
//! assumed here (see [`crate::interrupted_write`] for that distinct category).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Name of the identity marker that certifies a writable-volume shelf.
pub const FATFS_SHELF_IDENTITY: &str = "fatfs-shelf-identity.txt";

/// The preserved volume file, by name, inside the shelf (writer run) directory.
pub const SCRATCH_IMAGE: &str = "scratch-fatfs-rw.img";

/// Why a writable-volume shelf cannot be trusted. A refusal is a hard error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FatfsShelfRefusal {
    /// The path is not a directory at all.
    NotAShelf { path: PathBuf },
    /// No `fatfs-shelf-identity.txt`: the volume was not produced by this
    /// harness's writable-volume handoff.
    Unmarked { path: PathBuf },
    /// The marker exists but is malformed (missing `preserved_sha256`/`size`).
    MalformedMarker { path: PathBuf, detail: String },
    /// The volume bytes no longer match the marker (`mixup`/tamper/regeneration).
    BytesChanged {
        shelf: PathBuf,
        marker_sha256: String,
        current_sha256: String,
    },
    /// A device node (possibly through a symlink) is never a boot image.
    PhysicalTarget { path: PathBuf },
    /// The volume is not an owned regular file inside its own shelf.
    NotOwnedRegularFile { path: PathBuf },
    /// Filesystem-level error.
    Io { path: PathBuf, detail: String },
}

impl std::fmt::Display for FatfsShelfRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAShelf { path } => {
                write!(f, "not a writable-volume shelf: {}", path.display())
            }
            Self::Unmarked { path } => write!(
                f,
                "refusing ambiguous volume: {} has no {} marker \
                 (writable-volume handoffs are born in the harness, never regenerated)",
                path.display(),
                FATFS_SHELF_IDENTITY
            ),
            Self::MalformedMarker { path, detail } => write!(
                f,
                "refusing {}: writable-volume identity marker is malformed ({detail})",
                path.display()
            ),
            Self::BytesChanged {
                shelf,
                marker_sha256,
                current_sha256,
            } => write!(
                f,
                "writable-volume shelf {} fails verification: marker records \
                 {marker_sha256} but the volume is now {current_sha256}",
                shelf.display()
            ),
            Self::PhysicalTarget { path } => write!(
                f,
                "refusing {}: a physical device is never a disposable writable-volume image",
                path.display()
            ),
            Self::NotOwnedRegularFile { path } => write!(
                f,
                "refusing {}: not a regular file owned by its own shelf directory",
                path.display()
            ),
            Self::Io { path, detail } => {
                write!(f, "I/O error on {}: {detail}", path.display())
            }
        }
    }
}

/// The identity carried by a certified writable-volume shelf.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FatfsShelfInfo {
    /// Content hash of the preserved volume, as recorded by the marker.
    pub preserved_sha256: String,
    /// Size of the preserved volume in bytes.
    pub size: u64,
    /// The run that produced the volume, from the shelf's own directory name.
    pub writer_run_id: Option<String>,
    /// When the harness captured the volume.
    pub created_unix: u64,
}

fn marker_path(shelf: &Path) -> PathBuf {
    shelf.join(FATFS_SHELF_IDENTITY)
}

fn image_path(shelf: &Path) -> PathBuf {
    shelf.join(SCRATCH_IMAGE)
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Physical-target check that follows symlinks: a device node (or any path
/// resolving to one) is never an acceptable boot volume. Portable: any
/// non-regular file that resolves (devices are never regular files).
fn is_device(path: &Path) -> bool {
    fs::metadata(path).map(|m| !m.is_file()).unwrap_or(false)
}

/// Turn a writer run directory into a certified writable-volume shelf: write
/// the identity marker next to its `scratch-fatfs-rw.img` (the same-run
/// binding comes from the shelf directory's own name).
pub fn preserve_fatfs_shelf(writer_run_dir: &Path) -> Result<FatfsShelfInfo, FatfsShelfRefusal> {
    let shelf = writer_run_dir.to_path_buf();
    let image = image_path(&shelf);

    if is_device(&image) {
        return Err(FatfsShelfRefusal::PhysicalTarget { path: image });
    }
    if !image.is_file() {
        return Err(FatfsShelfRefusal::NotOwnedRegularFile { path: image });
    }
    let meta = fs::metadata(&image).map_err(|e| FatfsShelfRefusal::Io {
        path: image.clone(),
        detail: e.to_string(),
    })?;
    if !meta.is_file() {
        return Err(FatfsShelfRefusal::NotOwnedRegularFile { path: image });
    }
    let canonical = fs::canonicalize(&image).unwrap_or_else(|_| image.clone());
    let shelf_canonical = fs::canonicalize(&shelf).unwrap_or_else(|_| shelf.clone());
    if !canonical.starts_with(&shelf_canonical) {
        return Err(FatfsShelfRefusal::NotOwnedRegularFile { path: image });
    }

    let sha256 = crate::provenance::sha256_file(&canonical).map_err(|e| FatfsShelfRefusal::Io {
        path: canonical.clone(),
        detail: e.to_string(),
    })?;
    let size = meta.len();

    let info = FatfsShelfInfo {
        preserved_sha256: sha256.clone(),
        size,
        writer_run_id: shelf
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_string),
        created_unix: now_unix_secs(),
    };
    fs::write(marker_path(&shelf), render_identity(&info)).map_err(|e| FatfsShelfRefusal::Io {
        path: marker_path(&shelf),
        detail: e.to_string(),
    })?;
    Ok(info)
}

/// Verify a writable-volume shelf: marker present and parseable, volume is an
/// owned regular file inside the shelf, not a device, and the current bytes
/// still match what the marker sealed.
pub fn verify_fatfs_shelf(shelf: &Path) -> Result<FatfsShelfInfo, FatfsShelfRefusal> {
    let meta = fs::symlink_metadata(shelf).map_err(|e| FatfsShelfRefusal::Io {
        path: shelf.to_path_buf(),
        detail: e.to_string(),
    })?;
    if !meta.is_dir() {
        return Err(FatfsShelfRefusal::NotAShelf {
            path: shelf.to_path_buf(),
        });
    }

    let marker =
        fs::read_to_string(marker_path(shelf)).map_err(|_| FatfsShelfRefusal::Unmarked {
            path: shelf.to_path_buf(),
        })?;
    let record = parse_identity(&marker).ok_or_else(|| FatfsShelfRefusal::MalformedMarker {
        path: marker_path(shelf),
        detail: "missing required preserved_sha256/size".to_string(),
    })?;

    let image = image_path(shelf);
    if is_device(&image) {
        return Err(FatfsShelfRefusal::PhysicalTarget { path: image });
    }
    let meta = fs::symlink_metadata(&image).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            FatfsShelfRefusal::NotOwnedRegularFile {
                path: image.clone(),
            }
        } else {
            FatfsShelfRefusal::Io {
                path: image.clone(),
                detail: e.to_string(),
            }
        }
    })?;
    if !meta.is_file() {
        return Err(FatfsShelfRefusal::NotOwnedRegularFile { path: image });
    }
    let canonical = fs::canonicalize(&image).unwrap_or_else(|_| image.clone());
    let shelf_canonical = fs::canonicalize(shelf).unwrap_or_else(|_| shelf.to_path_buf());
    if !canonical.starts_with(&shelf_canonical) {
        return Err(FatfsShelfRefusal::NotOwnedRegularFile { path: image });
    }

    let sha256 = crate::provenance::sha256_file(&canonical).map_err(|e| FatfsShelfRefusal::Io {
        path: canonical.clone(),
        detail: e.to_string(),
    })?;
    if sha256 != record.preserved_sha256 {
        return Err(FatfsShelfRefusal::BytesChanged {
            shelf: shelf.to_path_buf(),
            marker_sha256: record.preserved_sha256.clone(),
            current_sha256: sha256,
        });
    }
    Ok(record)
}

/// Parse a writable-volume shelf identity marker.
pub fn parse_identity(text: &str) -> Option<FatfsShelfInfo> {
    let mut info = FatfsShelfInfo {
        preserved_sha256: String::new(),
        size: 0,
        writer_run_id: None,
        created_unix: 0,
    };
    for line in text.lines() {
        if line.starts_with('#') {
            continue;
        }
        let (key, value) = line.split_once('=')?;
        match key.trim() {
            "artifact" if value.trim() != "fatfs-two-boot" => return None,
            "preserved_sha256" => info.preserved_sha256 = value.trim().to_string(),
            "size" => info.size = value.trim().parse().ok()?,
            "writer_run_id" => info.writer_run_id = Some(value.trim().to_string()),
            "created_unix" => info.created_unix = value.trim().parse().ok()?,
            _ => {}
        }
    }
    if info.preserved_sha256.is_empty() || info.size == 0 {
        return None;
    }
    Some(info)
}

fn render_identity(info: &FatfsShelfInfo) -> String {
    let mut out = format!(
        "artifact=fatfs-two-boot\npreserved_sha256={}\nsize={}\n",
        info.preserved_sha256, info.size
    );
    if let Some(run) = &info.writer_run_id {
        out.push_str(&format!("writer_run_id={run}\n"));
    }
    out.push_str(&format!("created_unix={}\n", info.created_unix));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicU64, Ordering};

    static PROBE: AtomicU64 = AtomicU64::new(0);

    fn tmp_root(name: &str) -> PathBuf {
        let dir = crate::run::temp_base().join(format!(
            "aios-fatfs-shelf-{name}-{}-{}",
            std::process::id(),
            PROBE.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir_all(&dir).expect("create test root");
        dir
    }

    /// A fake "writer" run directory with a writable volume of known bytes.
    fn fake_writer(root: &Path, volume_bytes: &[u8]) -> PathBuf {
        let run = root.join("aios-run-writer-7");
        fs::create_dir_all(&run).expect("run dir");
        fs::write(run.join(SCRATCH_IMAGE), volume_bytes).expect("volume");
        run
    }

    #[test]
    fn writable_volume_handover_is_byte_locked() {
        // Labeled harness-level proof (orchestration, not guest semantics): an
        // established writable volume is preserved with a born-in-harness
        // identity and then verified as the byte-identical bytes a verifier
        // would boot via AIOS_FATFS_RW_REUSE.
        let root = tmp_root("handover");
        let writer = fake_writer(&root, b"AIOS-WRITABLE-VOLUME-\x00\x01\x02");
        let before = fs::read(writer.join(SCRATCH_IMAGE)).expect("volume");

        let info = preserve_fatfs_shelf(&writer).expect("preserve");
        let expected = crate::provenance::sha256_file(&writer.join(SCRATCH_IMAGE)).expect("sha");
        assert_eq!(info.preserved_sha256, expected);
        assert_eq!(info.writer_run_id.as_deref(), Some("aios-run-writer-7"));
        assert!(writer.join(FATFS_SHELF_IDENTITY).is_file());

        let verified = verify_fatfs_shelf(&writer).expect("verify");
        assert_eq!(verified.preserved_sha256, info.preserved_sha256);

        let after = fs::read(writer.join(SCRATCH_IMAGE)).expect("preserved volume");
        assert_eq!(after, before, "preservation must not alter the bytes");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn wrong_volume_substitution_is_refused() {
        // One valid handoff cannot be swapped for another run's volume.
        let root = tmp_root("wrongimg");
        let writer = fake_writer(&root, b"VOLUME-A-0123456789abcdef");
        preserve_fatfs_shelf(&writer).expect("preserve");
        fs::write(writer.join(SCRATCH_IMAGE), b"VOLUME-B-different-bytes").expect("swap");

        match verify_fatfs_shelf(&writer) {
            Err(FatfsShelfRefusal::BytesChanged { .. }) => {}
            other => panic!("expected BytesChanged, got {other:?}"),
        }
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn regenerated_empty_volume_is_refused() {
        // C3 regeneration-reject: the captured volume is swapped for a fresh,
        // empty, *regenerated* volume (what a harness that ignored reuse would
        // produce). The marker-sealed hash catches it before any boot.
        let root = tmp_root("regenerated");
        let writer = fake_writer(&root, b"AIOS-WRITER-ESTABLISHED-VOLUME-\xdd");
        preserve_fatfs_shelf(&writer).expect("preserve");

        let fresh_empty = crate::fatfs_fixture::build_empty_writable();
        assert!(
            fresh_empty.as_slice() != b"AIOS-WRITER-ESTABLISHED-VOLUME-\xdd",
            "regenerated template is a distinct byte string"
        );
        fs::write(writer.join(SCRATCH_IMAGE), &fresh_empty).expect("regenerate swap");

        match verify_fatfs_shelf(&writer) {
            Err(FatfsShelfRefusal::BytesChanged { current_sha256, .. }) => {
                assert_eq!(
                    current_sha256,
                    crate::provenance::sha256_file(&writer.join(SCRATCH_IMAGE)).expect("sha"),
                    "the reported hash must be the regenerated volume's"
                );
            }
            other => panic!("expected BytesChanged against regenerated volume, got {other:?}"),
        }
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn unmarked_directory_is_refused() {
        let root = tmp_root("unmarked");
        let writer = fake_writer(&root, b"nonce");
        // No marker written: this volume has no born-in-harness identity.
        match verify_fatfs_shelf(&writer) {
            Err(FatfsShelfRefusal::Unmarked { .. }) => {}
            other => panic!("expected Unmarked, got {other:?}"),
        }
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn malformed_marker_is_refused() {
        let root = tmp_root("malformed");
        let writer = fake_writer(&root, b"nonce");
        fs::write(
            writer.join(FATFS_SHELF_IDENTITY),
            "artifact=fatfs-two-boot\n",
        )
        .expect("marker");
        match verify_fatfs_shelf(&writer) {
            Err(FatfsShelfRefusal::MalformedMarker { .. }) => {}
            other => panic!("expected MalformedMarker, got {other:?}"),
        }
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn missing_volume_is_refused() {
        let root = tmp_root("missing");
        let writer = root.join("aios-run-writer-9");
        fs::create_dir_all(&writer).expect("run dir");
        match preserve_fatfs_shelf(&writer) {
            Err(FatfsShelfRefusal::NotOwnedRegularFile { .. }) => {}
            other => panic!("expected NotOwnedRegularFile, got {other:?}"),
        }
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn symlink_to_a_device_is_refused() {
        if !Path::new("/dev/zero").exists() {
            return;
        }
        let root = tmp_root("devlink");
        let writer = root.join("aios-run-writer-11");
        fs::create_dir_all(&writer).expect("run dir");
        symlink("/dev/zero", writer.join(SCRATCH_IMAGE)).expect("symlink");
        // Preservation refuses a device target before any marker is written.
        match preserve_fatfs_shelf(&writer) {
            Err(FatfsShelfRefusal::PhysicalTarget { .. }) => {}
            other => panic!("expected PhysicalTarget, got {other:?}"),
        }
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn markers_are_parseable_and_artifacts_checked() {
        let good =
            "artifact=fatfs-two-boot\npreserved_sha256=abc\nsize=131072\nwriter_run_id=r1\ncreated_unix=5\n";
        let info = parse_identity(good).expect("parse");
        assert_eq!(info.preserved_sha256, "abc");
        assert_eq!(info.size, 131072);
        assert_eq!(info.writer_run_id.as_deref(), Some("r1"));
        assert_eq!(info.created_unix, 5);

        assert!(
            parse_identity("artifact=disk-two-boot\npreserved_sha256=a\nsize=1\n").is_none(),
            "a disk two-boot marker is not a writable-volume marker"
        );
        assert!(
            parse_identity("preserved_sha256=a\n").is_none(),
            "size required"
        );
        assert!(parse_identity("size=1\n").is_none(), "sha required");
    }
}
