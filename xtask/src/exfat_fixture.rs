//! Deterministic exFAT fixture for the on-device filesystem gate — the exFAT
//! twin of `fatfs_fixture.rs`.
//!
//! The image is built with the project's **own** exFAT implementation
//! (`aios-exfat` behind its `format` feature, over `aios_storage_block`), so
//! the bytes a real QEMU device carries are exactly the bytes the in-kernel
//! reader produces — and, since stage 2, the write path is exercised through
//! the public VFS API only, exactly like the FAT32 fixture does. The build is
//! deterministic: same source bytes in, same image out, asserted as a test.
//!
//! The boot sector's reserved bytes 113..120 carry [`FIXTURE_MARKER`]
//! (stamped by `aios_exfat::format::stamp_fixture_marker`, with both boot
//! checksums recomputed), so the guest's `fsprobe` can tell this fixture
//! apart from any other exFAT volume on LBA0 alone.
//!
//! Layout: 512-byte sectors, 8 sectors/cluster (4 KiB clusters), 2048
//! clusters (~8 MiB). Contents mirror the FAT32 fixture so the same gate
//! checks run unchanged:
//!   - `/README.TXT`           small file
//!   - `/DATA.BIN`             multi-cluster file (5000 bytes, 0..=255 pattern)
//!   - `/SCAT.TXT`             file whose clusters are deliberately sparse
//!   - `/M2STRM.BIN`           deterministic 2 MiB+ streaming/checksum fixture
//!   - `/M2_MICRO.GGUF`        generated 2 MiB micro-GGUF (guest path
//!                             `/data/M2_MICRO.GGUF`, M2-7)
//!   - `/DOCS/WIP/NOTES.TXT`   nested directory + file
//!
//! Names are written uppercase to match what the FAT32 fixture's 8.3 names
//! read back as, so the kernel gate's listing check is identical.

use aios_exfat::format::{format, layout, stamp_fixture_marker, FIXTURE_MARKER};
use aios_exfat::ExFatFilesystem;
use aios_storage_block::{BlockDevice, BlockInfo, MemoryBlock};
use aios_vfs::{FileSystem, Handle, OpenFlags, Path};
use std::sync::{Arc, Mutex};

/// Marker the kernel matches to recognise the exFAT fixture on the real
/// device. Mirrored in `kernel/src/storage/fsprobe.rs::EXFAT_FIXTURE_MARKER`.
pub const EXFAT_FIXTURE_MAGIC: &[u8; 7] = FIXTURE_MARKER;
/// Sector size of the fixture medium.
pub const SECTOR_SIZE: u32 = 512;
/// Bytes-per-sector shift (512 B sectors).
pub const BPS_SHIFT: u8 = 9;
/// Sectors-per-cluster shift (8 -> 4 KiB clusters).
pub const SPC_SHIFT: u8 = 3;
/// Data clusters in the fixture volume (~8 MiB, like the FAT32 fixture).
pub const CLUSTER_COUNT: u32 = 2048;
/// Volume serial, fixed for determinism.
pub const SERIAL: u32 = 0xEFA7_0001;

/// Expected fixture contents, mirrored from `fatfs_fixture.rs` so the kernel
/// gate checks the same bytes on either filesystem.
pub const README_EXPECTED: &[u8] = b"hello from the fixture\n";
pub const NOTES_EXPECTED: &[u8] = b"wip notes\n";
/// Known length of the two multi-cluster fixture files.
pub const FIXTURE_FILE_LEN: usize = 5000;
/// Large read-only streaming fixture length (see `fatfs_fixture::STREAM_LEN`).
pub const STREAM_LEN: usize = 2 * 1024 * 1024 + 137;
/// 2 MiB micro-GGUF length (see `fatfs_fixture::MICRO_GGUF_LEN`).
pub const MICRO_GGUF_LEN: usize = 2 * 1024 * 1024;

/// The fixture payload pattern: `pattern[i] == (i & 0xff)`, 5000 bytes.
pub const fn pattern_len() -> usize {
    FIXTURE_FILE_LEN
}

/// One deterministic payload byte of the streaming fixture (same function as
/// `fatfs_fixture::stream_byte`).
pub fn stream_byte(i: usize) -> u8 {
    (i.wrapping_mul(31).wrapping_add(i >> 8).wrapping_add(0x5a) & 0xff) as u8
}

fn stream_payload() -> Vec<u8> {
    (0..STREAM_LEN).map(stream_byte).collect()
}

fn scat_pattern() -> Vec<u8> {
    (0u8..=255u8).cycle().take(pattern_len()).collect()
}

fn micro_gguf_payload() -> Vec<u8> {
    let mut buf = vec![0u8; MICRO_GGUF_LEN];
    aios_gguf::tiny_padded_gguf(&mut buf, MICRO_GGUF_LEN).expect("micro GGUF fixture fits");
    buf
}

fn path(s: &str) -> Path {
    Path::parse(s).unwrap()
}

/// A shareable handle onto one in-memory medium, so the fixture can be
/// populated through the public `FileSystem` API and then read back raw.
#[derive(Clone)]
struct MutexBlock(Arc<Mutex<MemoryBlock>>);

impl BlockDevice for MutexBlock {
    fn info(&self) -> BlockInfo {
        self.0.lock().expect("fixture lock").info()
    }
    fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), aios_storage_block::BlockError> {
        self.0.lock().expect("fixture lock").read_sector(lba, out)
    }
    fn write_sector(&mut self, lba: u64, data: &[u8]) -> Result<(), aios_storage_block::BlockError> {
        self.0.lock().expect("fixture lock").write_sector(lba, data)
    }
    fn flush(&mut self) -> Result<(), aios_storage_block::SyncError> {
        // Host-side MemoryBlock: no device cache to drain, honestly a no-op.
        Ok(())
    }
}

/// Close a handle and surface the flush fault rather than drop it.
fn close_flush(fs: &mut ExFatFilesystem, h: Handle) {
    fs.close(h).expect("fixture: close must flush the volume");
}

/// Build the fixture image: fresh stamped volume, deterministic contents,
/// return the raw medium bytes. The caller (the harness) writes these to a
/// disposable QEMU drive for every run.
pub fn build_fixture() -> Vec<u8> {
    let l = layout(BPS_SHIFT, SPC_SHIFT, CLUSTER_COUNT);
    let mut dev = MemoryBlock::sized(l.volume_length, SECTOR_SIZE);
    aios_exfat::format::write_volume(&mut dev, &l, SERIAL).expect("fresh volume formats");
    stamp_fixture_marker(&mut dev, &l).expect("marker stamp cannot fail on a fresh volume");
    let shared = MutexBlock(Arc::new(Mutex::new(dev)));
    {
        let mut fs =
            ExFatFilesystem::open(Box::new(shared.clone())).expect("fresh fixture volume opens");

        let h = fs.open(&path("/DATA.BIN"), OpenFlags::CREATE).unwrap();
        fs.write(h, &scat_pattern()).unwrap();
        close_flush(&mut fs, h);

        fs.create_dir(&path("/DOCS")).unwrap();
        fs.create_dir(&path("/DOCS/WIP")).unwrap();
        let h = fs.open(&path("/DOCS/WIP/NOTES.TXT"), OpenFlags::CREATE).unwrap();
        fs.write(h, NOTES_EXPECTED).unwrap();
        close_flush(&mut fs, h);

        let h = fs.open(&path("/README.TXT"), OpenFlags::CREATE).unwrap();
        fs.write(h, README_EXPECTED).unwrap();
        close_flush(&mut fs, h);

        // Sparse-cluster control, same trick as the FAT32 fixture: fill a run
        // of single-cluster files, drop every other one, then write a
        // multi-cluster file so the allocator reuses the freed gaps.
        for i in 1..=5u32 {
            let h = fs
                .open(&path(&format!("/SCATF{:02}.TMP", i)), OpenFlags::CREATE)
                .unwrap();
            fs.write(h, b"fill").unwrap();
            close_flush(&mut fs, h);
        }
        for i in (2..=4u32).step_by(2) {
            fs.remove(&path(&format!("/SCATF{:02}.TMP", i))).unwrap();
        }
        let h = fs.open(&path("/SCAT.TXT"), OpenFlags::CREATE).unwrap();
        fs.write(h, &scat_pattern()).unwrap();
        close_flush(&mut fs, h);

        let h = fs.open(&path("/M2STRM.BIN"), OpenFlags::CREATE).unwrap();
        fs.write(h, &stream_payload()).unwrap();
        close_flush(&mut fs, h);

        // M2-7: the micro-GGUF the BestEffort worker streams from disk,
        // generated here (never embedded).
        let h = fs.open(&path("/M2_MICRO.GGUF"), OpenFlags::CREATE).unwrap();
        fs.write(h, &micro_gguf_payload()).unwrap();
        close_flush(&mut fs, h);
    }
    let out = {
        let guard = shared.0.lock().expect("fixture lock");
        guard.bytes().to_vec()
    };
    out
}

/// Volume geometry of the fixture, for tests that place expectations on the
/// image layout.
pub fn fixture_layout() -> aios_exfat::format::Layout {
    layout(BPS_SHIFT, SPC_SHIFT, CLUSTER_COUNT)
}

/// A disposable, empty, *writable* exFAT image for `virtio_exfat_rw` (the
/// writable-exFAT arm of the guest filesystem gate, STORAGE-4): a fresh
/// formatted volume — same geometry as the read-only fixture, but no
/// fixture marker and no files, so the guest's write gate starts from a
/// known-empty root. The guest sniffs it by the `EXFAT   ` OEM name on LBA0.
pub fn build_empty_writable() -> Vec<u8> {
    format(BPS_SHIFT, SPC_SHIFT, CLUSTER_COUNT, SERIAL)
        .bytes()
        .to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open_image(bytes: &[u8]) -> ExFatFilesystem {
        ExFatFilesystem::open(Box::new(MemoryBlock::new(bytes.to_vec(), SECTOR_SIZE)))
            .expect("fixture image mounts")
    }

    fn read_all(fs: &mut ExFatFilesystem, p: &str) -> Vec<u8> {
        let h = fs.open(&path(p), OpenFlags::READ).unwrap();
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let n = fs.read(h, &mut buf).unwrap();
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        fs.close(h).unwrap();
        out
    }

    #[test]
    fn build_is_deterministic() {
        let a = build_fixture();
        let b = build_fixture();
        assert_eq!(a, b, "same source bytes must give the same image");
    }

    #[test]
    fn marker_is_on_lba0_main_and_backup_and_survives_mount() {
        let img = build_fixture();
        assert_eq!(&img[113..120], EXFAT_FIXTURE_MAGIC);
        assert_eq!(&img[12 * 512 + 113..12 * 512 + 120], EXFAT_FIXTURE_MAGIC);
        // The mount itself re-verifies both boot checksums, so a successful
        // open proves the stamped checksums are right.
        let _fs = open_image(&img);
    }

    #[test]
    fn fixture_contents_read_back_through_the_public_api() {
        let img = build_fixture();
        let mut fs = open_image(&img);
        assert_eq!(read_all(&mut fs, "/README.TXT"), README_EXPECTED);
        assert_eq!(read_all(&mut fs, "/DOCS/WIP/NOTES.TXT"), NOTES_EXPECTED);
        let data = read_all(&mut fs, "/DATA.BIN");
        assert_eq!(data.len(), pattern_len());
        assert!(data.iter().enumerate().all(|(i, &b)| b == (i & 0xff) as u8));
        let scat = read_all(&mut fs, "/SCAT.TXT");
        assert_eq!(scat, data, "SCAT.TXT carries the same pattern");
        assert_eq!(read_all(&mut fs, "/M2STRM.BIN").len(), STREAM_LEN);
        assert_eq!(read_all(&mut fs, "/M2_MICRO.GGUF").len(), MICRO_GGUF_LEN);
        let root = fs.read_dir(&Path::root()).unwrap();
        let names: Vec<&str> = root.iter().map(|e| e.name.as_str()).collect();
        for want in ["README.TXT", "DATA.BIN", "SCAT.TXT", "DOCS", "M2STRM.BIN", "M2_MICRO.GGUF"] {
            assert!(names.contains(&want), "root listing missing {want}: {names:?}");
        }
    }

    #[test]
    fn scat_txt_chain_is_provably_non_contiguous() {
        let img = build_fixture();
        let mut vol = aios_exfat::ExFatVol::open(Box::new(MemoryBlock::new(img, SECTOR_SIZE)))
            .expect("mount");
        let root = vol.root_cluster();
        let scat = vol.lookup(root, false, None, "SCAT.TXT").unwrap().unwrap();
        assert!(!scat.no_chain, "fixture writer allocates chained files");
        let cb = vol.cluster_bytes();
        let n = scat.data_len.div_ceil(cb);
        let mut cl = scat.first_cluster;
        let mut links = Vec::new();
        for _ in 0..n {
            links.push(cl);
            let next = vol.fat_entry(cl).unwrap();
            if next == 0xFFFF_FFFF {
                break;
            }
            cl = next;
        }
        assert_eq!(links.len() as u64, n);
        let contiguous = links.windows(2).all(|w| w[1] == w[0] + 1);
        assert!(!contiguous, "SCAT.TXT chain must be sparse, got {links:?}");
    }

    #[test]
    fn micro_gguf_parses_from_the_read_only_disk() {
        let img = build_fixture();
        let mut fs = open_image(&img);
        let buf = read_all(&mut fs, "/M2_MICRO.GGUF");
        let gguf = aios_gguf::Gguf::parse(&buf).unwrap();
        let _cfg = gguf.config().unwrap();
    }
}
