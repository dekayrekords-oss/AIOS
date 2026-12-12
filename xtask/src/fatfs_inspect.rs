//! Host-side inspection of an interrupted writable FAT volume (C4).
//!
//! After an interrupted write the harness preserves the volume bytes and needs
//! an honest, agent-owned read of what actually survived — independent of the
//! guest. This module opens a preserved `scratch-fatfs-rw.img` with the
//! project's own FAT32 reader (`aios_fatfs` over a file-backed block device)
//! and reports, for a file that `write_slowly` was building:
//!
//! * presence (`/SLOW.TXT` at the volume root — the guest mounts the volume at
//!   `/wdata`, so the file lives at the volume's root),
//! * observed length,
//! * the extent of content that matches the deterministic write pattern
//!   (byte `k` of the file is `k & 0xff`), i.e. verified content extent,
//! * the first offset where the pattern breaks, if any.
//!
//! All reads go through public FS APIs (`stat`/`open`/`read`), never by
//! guessing cluster offsets, so the record is what the reader actually saw.
//! The writer (whether the guest or a host test) and the inspector are
//! decoupled: the classification never assumes the write completed.

use aios_fatfs::FatFilesystem;
use aios_storage_block::{BlockDevice, BlockError, BlockInfo, SyncError};
use aios_vfs::{FileSystem, OpenFlags, Path};
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path as FsPath;

/// The slow-write file name inside the volume (the guest mounts the volume at
/// `/wdata`, so the volume-relative path is `/SLOW.TXT`).
pub const SLOW_FILE: &str = "/SLOW.TXT";

/// Chunk the guest's `write_slowly` writes, in bytes.
pub const SLOW_WRITE_CHUNK: usize = 512;
/// Chunk count of the kernel `interrupt.slow_write_probe` battery.
pub const SLOW_WRITE_COUNT: usize = 40;
/// The full uninterrupted file length, in bytes.
pub const SLOW_WRITE_EXPECTED: usize = SLOW_WRITE_CHUNK * SLOW_WRITE_COUNT;

/// The deterministic payload rule of `write_slowly`: file byte at offset `k`
/// is `(k as u8) & 0xff`.
pub fn slow_pattern_byte(k: usize) -> u8 {
    (k & 0xff) as u8
}

/// A file-backed block device for host-side FAT reads. Writes are refused:
/// inspection never mutates the preserved evidence.
pub struct FileBlock {
    file: File,
    info: BlockInfo,
}

impl FileBlock {
    pub fn open(path: &FsPath) -> io::Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        let info = BlockInfo {
            sector_size: aios_storage_block::DEFAULT_SECTOR_SIZE,
            sector_count: len / u64::from(aios_storage_block::DEFAULT_SECTOR_SIZE),
        };
        Ok(Self { file, info })
    }
}

impl BlockDevice for FileBlock {
    fn info(&self) -> BlockInfo {
        self.info
    }

    fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), BlockError> {
        let sz = u64::from(self.info.sector_size);
        if lba + (out.len() as u64 / sz) > self.info.sector_count
            || !out.len().is_multiple_of(sz as usize)
        {
            return Err(BlockError::OutOfBounds);
        }
        self.file
            .read_exact_at(out, lba * sz)
            .map_err(|_| BlockError::ReadError)
    }

    fn write_sector(&mut self, _lba: u64, _data: &[u8]) -> Result<(), BlockError> {
        Err(BlockError::WriteError)
    }

    fn flush(&mut self) -> Result<(), SyncError> {
        // A host file read through `File::read_exact_at` has no volatile
        // cache in front of it, and this adapter is read-only anyway: there
        // is nothing to synchronize.
        Ok(())
    }
}

/// What the host-side read of a preserved volume found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InspectOutcome {
    /// The volume could not be opened by the reader at all (BPB/FAT damage that
    /// prevents a mount): content evidence is indeterminate, never "missing".
    Unreadable { reason: String },
    /// The host never read the volume at all (an experiment that ended before
    /// an interruption could be inserted): nothing was observed, so no absence
    /// claim is admissible and content evidence is `Indeterminate`, exactly as
    /// for [`Self::Unreadable`].
    NotInspected { reason: String },
    /// No such file on the volume: the interrupted write produced no entry.
    Missing { path: String },
    /// The file was read and its pattern-extent measured.
    Data {
        /// Bytes read from the file (observed length).
        length: usize,
        /// Leading bytes that exactly match `k & 0xff`.
        verified_extent: usize,
        /// First offset where the pattern broke, if any (`None` = the whole
        /// observed length matched).
        mismatch_at: Option<usize>,
    },
}

/// Read the volume and measure the slow-write file.
///
/// `volume_relative` is the file path inside the FAT volume (default
/// [`SLOW_FILE`]).
pub fn inspect_fat_image(image: &FsPath, volume_relative: &str) -> InspectOutcome {
    let dev = match FileBlock::open(image) {
        Ok(d) => d,
        Err(e) => {
            return InspectOutcome::Unreadable {
                reason: format!("open: {e}"),
            }
        }
    };
    let mut fs = match FatFilesystem::open(Box::new(dev)) {
        Ok(f) => f,
        Err(e) => {
            return InspectOutcome::Unreadable {
                reason: format!("FAT mount: {e:?}"),
            }
        }
    };
    let path = match Path::parse(volume_relative) {
        Ok(p) => p,
        Err(e) => {
            return InspectOutcome::Unreadable {
                reason: format!("path: {e:?}"),
            }
        }
    };
    let stats = match fs.stat(&path) {
        Ok(s) => s,
        Err(_) => {
            return InspectOutcome::Missing {
                path: volume_relative.to_string(),
            }
        }
    };
    let handle = match fs.open(&path, OpenFlags::READ) {
        Ok(h) => h,
        Err(e) => {
            return InspectOutcome::Unreadable {
                reason: format!("open file: {e:?}"),
            }
        }
    };

    let mut faulted = false;
    let mut data = Vec::with_capacity(stats.len as usize);
    let mut buf = vec![0u8; SLOW_WRITE_CHUNK];
    loop {
        match fs.read(handle, &mut buf) {
            Ok(0) => break,
            Ok(n) => data.extend_from_slice(&buf[..n]),
            Err(_) if !data.is_empty() => {
                // Partial data then a read fault: a mid-stream corruption must
                // never be read as a clean shorter file. Record the fault as a
                // boundary mismatch (offset == length) so the classifier flags
                // it as corruption.
                faulted = true;
                break;
            }
            Err(e) => {
                return InspectOutcome::Unreadable {
                    reason: format!("read fault with zero bytes: {e:?}"),
                };
            }
        }
    }
    if faulted {
        fs.close(handle)
            .expect("inspector: a close fault means the reader dirtied the volume");
        return InspectOutcome::Data {
            length: data.len(),
            verified_extent: measure_pattern(&data).0,
            mismatch_at: Some(data.len()),
        };
    }
    fs.close(handle)
        .expect("inspector: a close fault means the reader dirtied the volume");

    let (verified, mismatch) = measure_pattern(&data);
    InspectOutcome::Data {
        length: data.len(),
        verified_extent: verified,
        mismatch_at: mismatch,
    }
}

/// Measure how much of `data` matches the `write_slowly` pattern, and where it
/// first breaks.
pub fn measure_pattern(data: &[u8]) -> (usize, Option<usize>) {
    let mut verified = 0usize;
    for (k, b) in data.iter().enumerate() {
        if *b == slow_pattern_byte(k) {
            verified += 1;
        } else {
            return (verified, Some(k));
        }
    }
    (verified, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aios_storage_block::MemoryBlock;
    use std::sync::{Arc, Mutex};

    #[derive(Clone)]
    struct MutexBlock(Arc<Mutex<MemoryBlock>>);

    impl BlockDevice for MutexBlock {
        fn info(&self) -> BlockInfo {
            self.0.lock().expect("lock").info()
        }
        fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), BlockError> {
            self.0.lock().expect("lock").read_sector(lba, out)
        }
        fn write_sector(&mut self, lba: u64, data: &[u8]) -> Result<(), BlockError> {
            self.0.lock().expect("lock").write_sector(lba, data)
        }
        fn flush(&mut self) -> Result<(), SyncError> {
            self.0.lock().expect("lock").flush()
        }
    }

    fn tmp_img(name: &str) -> std::path::PathBuf {
        let dir = crate::run::temp_base()
            .join(format!("aios-fatfs-inspect-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("tmp");
        dir.join("scratch-fatfs-rw.img")
    }

    fn slow_payload(chunks: usize) -> Vec<u8> {
        (0..chunks * SLOW_WRITE_CHUNK)
            .map(slow_pattern_byte)
            .collect()
    }

    fn write_file_on_image(empty_image: Vec<u8>, payload: &[u8]) -> Vec<u8> {
        let shared = MutexBlock(Arc::new(Mutex::new(MemoryBlock::new(empty_image, 512))));
        {
            let mut fs = FatFilesystem::open(Box::new(shared.clone())).expect("open");
            let h = fs
                .open(&Path::parse(SLOW_FILE).unwrap(), OpenFlags::CREATE)
                .unwrap();
            fs.write(h, payload).unwrap();
            fs.close(h).expect("test volume: close flushes");
        }
        let out = {
            let guard = shared.0.lock().expect("lock");
            guard.bytes().to_vec()
        };
        out
    }

    #[test]
    fn inspection_never_mutates_the_evidence_image() {
        // `FileBlock::write_sector` refuses, and the module promise
        // is that reading preserved evidence cannot touch it. An
        // inspector that edited its own subject would invalidate
        // every interrupted-write record the harness files, so the
        // promise is now a test rather than a comment.
        let img_path = tmp_img("untouched");
        let empty = crate::fatfs_fixture::build_empty_writable();
        std::fs::write(&img_path, &empty).unwrap();
        let out = inspect_fat_image(&img_path, SLOW_FILE);
        assert!(matches!(out, InspectOutcome::Missing { .. }), "{out:?}");
        assert_eq!(empty, std::fs::read(&img_path).unwrap());

        let full = write_file_on_image(empty, &slow_payload(SLOW_WRITE_COUNT));
        std::fs::write(&img_path, &full).unwrap();
        let out = inspect_fat_image(&img_path, SLOW_FILE);
        assert!(matches!(out, InspectOutcome::Data { .. }), "{out:?}");
        assert_eq!(full, std::fs::read(&img_path).unwrap());
        std::fs::remove_dir_all(img_path.parent().unwrap()).ok();
    }

    #[test]
    fn pristine_empty_volume_reports_missing() {
        let img_path = tmp_img("missing");
        std::fs::write(&img_path, crate::fatfs_fixture::build_empty_writable()).unwrap();
        let out = inspect_fat_image(&img_path, SLOW_FILE);
        assert!(matches!(out, InspectOutcome::Missing { .. }), "{out:?}");
        std::fs::remove_dir_all(img_path.parent().unwrap()).ok();
    }

    #[test]
    fn complete_write_reports_full_verified_extent() {
        let img_path = tmp_img("complete");
        let img = write_file_on_image(
            crate::fatfs_fixture::build_empty_writable(),
            &slow_payload(SLOW_WRITE_COUNT),
        );
        std::fs::write(&img_path, img).unwrap();
        match inspect_fat_image(&img_path, SLOW_FILE) {
            InspectOutcome::Data {
                length,
                verified_extent,
                mismatch_at,
            } => {
                assert_eq!(length, SLOW_WRITE_EXPECTED);
                assert_eq!(verified_extent, SLOW_WRITE_EXPECTED);
                assert_eq!(mismatch_at, None);
            }
            other => panic!("expected complete Data, got {other:?}"),
        }
        std::fs::remove_dir_all(img_path.parent().unwrap()).ok();
    }

    #[test]
    fn partial_write_reports_partial_verified_extent() {
        let img_path = tmp_img("partial");
        let img = write_file_on_image(
            crate::fatfs_fixture::build_empty_writable(),
            &slow_payload(11),
        );
        std::fs::write(&img_path, img).unwrap();
        match inspect_fat_image(&img_path, SLOW_FILE) {
            InspectOutcome::Data {
                length,
                verified_extent,
                mismatch_at,
            } => {
                assert_eq!(length, 11 * SLOW_WRITE_CHUNK);
                assert_eq!(verified_extent, length);
                assert_eq!(mismatch_at, None);
            }
            other => panic!("expected partial Data, got {other:?}"),
        }
        std::fs::remove_dir_all(img_path.parent().unwrap()).ok();
    }

    #[test]
    fn content_mismatch_reports_corruption_offset() {
        let img_path = tmp_img("corrupt");
        let mut payload = slow_payload(SLOW_WRITE_COUNT);
        payload[6000] ^= 0xff; // a genuine content corruption at offset 6000
        let img = write_file_on_image(crate::fatfs_fixture::build_empty_writable(), &payload);
        std::fs::write(&img_path, img).unwrap();
        match inspect_fat_image(&img_path, SLOW_FILE) {
            InspectOutcome::Data {
                length,
                verified_extent,
                mismatch_at,
            } => {
                assert_eq!(length, SLOW_WRITE_EXPECTED);
                assert_eq!(verified_extent, 6000);
                assert_eq!(mismatch_at, Some(6000));
            }
            other => panic!("expected data with mismatch, got {other:?}"),
        }
        std::fs::remove_dir_all(img_path.parent().unwrap()).ok();
    }

    #[test]
    fn garbage_volume_is_unreadable_not_missing() {
        let img_path = tmp_img("garbage");
        std::fs::write(&img_path, vec![0xffu8; 131072]).unwrap();
        let out = inspect_fat_image(&img_path, SLOW_FILE);
        assert!(matches!(out, InspectOutcome::Unreadable { .. }), "{out:?}");
        std::fs::remove_dir_all(img_path.parent().unwrap()).ok();
    }

    #[test]
    fn pattern_measure_is_exact() {
        assert_eq!(measure_pattern(&[]), (0, None));
        assert_eq!(
            measure_pattern(&slow_payload(3)),
            (3 * SLOW_WRITE_CHUNK, None)
        );
        let mut d = slow_payload(3);
        d[200] ^= 1;
        assert_eq!(measure_pattern(&d), (200, Some(200)));
    }
}
