//! Host tests for stack-staged `ExFatVol::{read_dev_range, write_dev_range}`
//! across unaligned sector boundaries on 512-byte and 4096-byte sector volumes
//! (A25-416).
//!
//! Every test drives the real `ExFatVol` and `ExFatFilesystem` over a strict
//! sector-aligned in-memory `BlockDevice` formatted with `aios_exfat::format`.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use aios_exfat::format::{layout, write_volume, Layout};
use aios_exfat::{ExFatFilesystem, ExFatVol};
use aios_storage_block::{BlockDevice, BlockError, BlockInfo, SyncError};
use aios_vfs::{FileSystem, OpenFlags, Path, SeekFrom, VfsError};

const SERIAL: u32 = 0x51A7_4096;

type Map = Arc<Mutex<BTreeMap<u64, Vec<u8>>>>;

struct RecordingDev {
    ss: u32,
    sectors: u64,
    map: Map,
    read_ops: Arc<Mutex<Vec<(u64, usize)>>>,
    write_ops: Arc<Mutex<Vec<(u64, usize)>>>,
    fail_read_lba: Arc<Mutex<Option<u64>>>,
    fail_write_lba: Arc<Mutex<Option<u64>>>,
}

struct DevHandles {
    read_ops: Arc<Mutex<Vec<(u64, usize)>>>,
    write_ops: Arc<Mutex<Vec<(u64, usize)>>>,
    fail_read_lba: Arc<Mutex<Option<u64>>>,
    fail_write_lba: Arc<Mutex<Option<u64>>>,
}

impl RecordingDev {
    fn new(map: &Map, l: &Layout) -> (Self, DevHandles) {
        let read_ops = Arc::new(Mutex::new(Vec::new()));
        let write_ops = Arc::new(Mutex::new(Vec::new()));
        let fail_read_lba = Arc::new(Mutex::new(None));
        let fail_write_lba = Arc::new(Mutex::new(None));
        let dev = RecordingDev {
            ss: l.ss as u32,
            sectors: l.volume_length,
            map: map.clone(),
            read_ops: read_ops.clone(),
            write_ops: write_ops.clone(),
            fail_read_lba: fail_read_lba.clone(),
            fail_write_lba: fail_write_lba.clone(),
        };
        let handles = DevHandles {
            read_ops,
            write_ops,
            fail_read_lba,
            fail_write_lba,
        };
        (dev, handles)
    }
}

impl BlockDevice for RecordingDev {
    fn info(&self) -> BlockInfo {
        BlockInfo {
            sector_size: self.ss,
            sector_count: self.sectors,
        }
    }

    fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), BlockError> {
        self.read(lba, out)
    }

    fn write_sector(&mut self, lba: u64, data: &[u8]) -> Result<(), BlockError> {
        self.write(lba, data)
    }

    fn read(&mut self, start: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        let ss = self.ss as usize;
        if buf.is_empty() {
            return Ok(());
        }
        if buf.len() % ss != 0 {
            return Err(BlockError::InvalidArg);
        }
        let count = (buf.len() / ss) as u64;
        if start.checked_add(count).is_none_or(|end| end > self.sectors) {
            return Err(BlockError::OutOfBounds);
        }
        self.read_ops.lock().unwrap().push((start, buf.len()));
        let fail = *self.fail_read_lba.lock().unwrap();
        let map = self.map.lock().unwrap();
        for i in 0..count {
            let lba = start + i;
            if fail == Some(lba) {
                return Err(BlockError::ReadError);
            }
            let off = i as usize * ss;
            match map.get(&lba) {
                Some(sec) => buf[off..off + ss].copy_from_slice(sec),
                None => buf[off..off + ss].fill(0),
            }
        }
        Ok(())
    }

    fn write(&mut self, start: u64, buf: &[u8]) -> Result<(), BlockError> {
        let ss = self.ss as usize;
        if buf.is_empty() {
            return Ok(());
        }
        if buf.len() % ss != 0 {
            return Err(BlockError::InvalidArg);
        }
        let count = (buf.len() / ss) as u64;
        if start.checked_add(count).is_none_or(|end| end > self.sectors) {
            return Err(BlockError::OutOfBounds);
        }
        self.write_ops.lock().unwrap().push((start, buf.len()));
        let fail = *self.fail_write_lba.lock().unwrap();
        let mut map = self.map.lock().unwrap();
        for i in 0..count {
            let lba = start + i;
            if fail == Some(lba) {
                return Err(BlockError::WriteError);
            }
            let off = i as usize * ss;
            map.insert(lba, buf[off..off + ss].to_vec());
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), SyncError> {
        Ok(())
    }
}

fn fresh_volume(bps_shift: u8, spc_shift: u8) -> (Map, Layout) {
    let l = layout(bps_shift, spc_shift, 256);
    let map: Map = Arc::new(Mutex::new(BTreeMap::new()));
    let (mut dev, _handles) = RecordingDev::new(&map, &l);
    write_volume(&mut dev, &l, SERIAL).unwrap();
    (map, l)
}

fn pattern(seed: u32, len: usize) -> Vec<u8> {
    (0..len as u32)
        .map(|i| ((i.wrapping_mul(seed).wrapping_add(29)) & 0xFF) as u8)
        .collect()
}

fn p(s: &str) -> Path {
    Path::parse(s).unwrap()
}

fn read_all_fs(fs: &mut ExFatFilesystem, path: &str) -> Vec<u8> {
    let h = fs.open(&p(path), OpenFlags::READ).unwrap();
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
fn unaligned_read_and_write_cross_sector_boundary_on_512_and_4096_sectors() {
    for (bps_shift, spc_shift, expected_ss) in [(9u8, 3u8, 512usize), (12u8, 1u8, 4096usize)] {
        let (map, l) = fresh_volume(bps_shift, spc_shift);
        let (dev, handles) = RecordingDev::new(&map, &l);
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        assert_eq!(vol.bytes_per_sector() as usize, expected_ss);

        // Allocate three contiguous clusters so both NoFatChain and chained
        // paths exercise multi-sector boundaries cleanly.
        let first = vol.alloc_chain(3).unwrap();
        assert_eq!(vol.fat_entry(first).unwrap(), first + 1);
        assert_eq!(vol.fat_entry(first + 1).unwrap(), first + 2);

        let cb = vol.cluster_bytes() as usize;
        let span_len = 3 * cb;
        let mut expected = pattern(17, span_len);
        vol.write_stream(first, true, span_len as u64, 0, &expected)
            .unwrap();

        // 1) Unaligned write crossing a single sector boundary (ss - 17 .. ss + 36).
        let off1 = expected_ss - 17;
        let patch1 = pattern(31, 53);
        handles.read_ops.lock().unwrap().clear();
        handles.write_ops.lock().unwrap().clear();
        vol.write_stream(first, true, span_len as u64, off1 as u64, &patch1)
            .unwrap();
        expected[off1..off1 + patch1.len()].copy_from_slice(&patch1);

        let base_lba = l.cluster_lba(first);
        assert_eq!(
            *handles.read_ops.lock().unwrap(),
            vec![(base_lba, expected_ss), (base_lba + 1, expected_ss)],
            "ss={expected_ss}: RMW must stage exact device sector size"
        );
        assert_eq!(
            *handles.write_ops.lock().unwrap(),
            vec![(base_lba, expected_ss), (base_lba + 1, expected_ss)]
        );

        // Unaligned read crossing that same sector boundary.
        let roff1 = expected_ss - 29;
        let mut got1 = vec![0u8; 89];
        handles.read_ops.lock().unwrap().clear();
        assert_eq!(
            vol.read_stream(
                first,
                true,
                span_len as u64,
                span_len as u64,
                roff1 as u64,
                &mut got1
            )
            .unwrap(),
            got1.len()
        );
        assert_eq!(got1, expected[roff1..roff1 + got1.len()]);
        assert_eq!(
            *handles.read_ops.lock().unwrap(),
            vec![(base_lba, expected_ss), (base_lba + 1, expected_ss)]
        );

        // 2) Unaligned write spanning head + full middle sector + tail (3 sectors).
        let off2 = expected_ss - 13;
        let patch2 = pattern(53, expected_ss + 41);
        vol.write_stream(first, true, span_len as u64, off2 as u64, &patch2)
            .unwrap();
        expected[off2..off2 + patch2.len()].copy_from_slice(&patch2);

        let roff2 = expected_ss - 25;
        let mut got2 = vec![0u8; expected_ss + 65];
        assert_eq!(
            vol.read_stream(
                first,
                true,
                span_len as u64,
                span_len as u64,
                roff2 as u64,
                &mut got2
            )
            .unwrap(),
            got2.len()
        );
        assert_eq!(got2, expected[roff2..roff2 + got2.len()]);

        // 3) Unaligned head followed by a sector-aligned remainder (fast path).
        let off3 = expected_ss + 19;
        let patch3 = pattern(71, (expected_ss - 19) + expected_ss);
        handles.read_ops.lock().unwrap().clear();
        handles.write_ops.lock().unwrap().clear();
        vol.write_stream(first, true, span_len as u64, off3 as u64, &patch3)
            .unwrap();
        expected[off3..off3 + patch3.len()].copy_from_slice(&patch3);
        assert_eq!(
            *handles.read_ops.lock().unwrap(),
            vec![(base_lba + 1, expected_ss)],
            "ss={expected_ss}: aligned tail must skip RMW read"
        );
        assert_eq!(
            *handles.write_ops.lock().unwrap(),
            vec![(base_lba + 1, expected_ss), (base_lba + 2, expected_ss)]
        );

        let mut got3 = vec![0u8; patch3.len()];
        assert_eq!(
            vol.read_stream(
                first,
                true,
                span_len as u64,
                span_len as u64,
                off3 as u64,
                &mut got3
            )
            .unwrap(),
            got3.len()
        );
        assert_eq!(got3, patch3);

        // 4) Chained unaligned write crossing a sector boundary in cluster 1.
        let off4 = cb + expected_ss - 11;
        let patch4 = pattern(89, 37);
        vol.write_stream(first, false, span_len as u64, off4 as u64, &patch4)
            .unwrap();
        expected[off4..off4 + patch4.len()].copy_from_slice(&patch4);

        // Full span readback verifies no untouched neighbor bytes changed.
        let mut full = vec![0u8; span_len];
        assert_eq!(
            vol.read_stream(first, false, span_len as u64, span_len as u64, 0, &mut full)
                .unwrap(),
            span_len
        );
        assert_eq!(full, expected);
    }
}

#[test]
fn filesystem_save_and_rm_unaligned_mutations_on_512_and_4096_sectors() {
    for (bps_shift, spc_shift, expected_ss, dir_files) in [
        (9u8, 3u8, 512usize, 10usize),
        (12u8, 1u8, 4096usize, 46usize),
    ] {
        let (map, l) = fresh_volume(bps_shift, spc_shift);
        let (dev, _handles) = RecordingDev::new(&map, &l);
        let mut fs = ExFatFilesystem::open(Box::new(dev)).unwrap();

        // Populate enough entries so directory writes and lookups cross a
        // sector boundary in the root directory on both 512 and 4096 volumes.
        for i in 0..dir_files {
            let name = format!("/F{i:02}.TXT");
            let h = fs.open(&p(&name), OpenFlags::CREATE).unwrap();
            let body = pattern(100 + i as u32, 31);
            assert_eq!(fs.write(h, &body).unwrap(), body.len());
            fs.close(h).unwrap();
        }

        // Write a file in unaligned chunks crossing multiple sector boundaries.
        let mut expected = pattern(211, 2 * expected_ss + 137);
        let h = fs.open(&p("/TARGET.BIN"), OpenFlags::CREATE).unwrap();
        let mut off = 0usize;
        while off < expected.len() {
            let step = (expected.len() - off).min(313);
            assert_eq!(fs.write(h, &expected[off..off + step]).unwrap(), step);
            off += step;
        }
        fs.close(h).unwrap();

        // Unaligned overwrite across a sector boundary inside the existing file.
        let patch_off = expected_ss - 23;
        let patch = pattern(223, 67);
        let h = fs.open(&p("/TARGET.BIN"), OpenFlags::READ_WRITE).unwrap();
        assert_eq!(
            fs.seek(h, SeekFrom::Start(patch_off as u64)).unwrap(),
            patch_off as u64
        );
        assert_eq!(fs.write(h, &patch).unwrap(), patch.len());
        fs.close(h).unwrap();
        expected[patch_off..patch_off + patch.len()].copy_from_slice(&patch);

        // Remove entries and recreate a file to exercise bitmap_set and dir
        // removal/append through write_dev_range / read_dev_range.
        fs.remove(&p("/F00.TXT")).unwrap();
        fs.remove(&p(&format!("/F{:02}.TXT", dir_files - 1)))
            .unwrap();
        let repl = pattern(233, expected_ss + 59);
        let h = fs.open(&p("/REPL.BIN"), OpenFlags::CREATE).unwrap();
        assert_eq!(fs.write(h, &repl).unwrap(), repl.len());
        fs.close(h).unwrap();

        // Fresh remount validates on-disk consistency end-to-end.
        let (dev2, _handles2) = RecordingDev::new(&map, &l);
        let mut fs2 = ExFatFilesystem::open(Box::new(dev2)).unwrap();
        assert_eq!(read_all_fs(&mut fs2, "/TARGET.BIN"), expected);
        assert_eq!(read_all_fs(&mut fs2, "/REPL.BIN"), repl);
        assert_eq!(fs2.stat(&p("/F00.TXT")).unwrap_err(), VfsError::NotFound);
        assert_eq!(
            fs2.stat(&p(&format!("/F{:02}.TXT", dir_files - 1)))
                .unwrap_err(),
            VfsError::NotFound
        );
        assert_eq!(read_all_fs(&mut fs2, "/F01.TXT"), pattern(101, 31));
    }
}

#[test]
fn dev_range_propagates_read_and_write_errors_without_corrupting_neighbors() {
    for (bps_shift, spc_shift, expected_ss) in [(9u8, 3u8, 512usize), (12u8, 1u8, 4096usize)] {
        let (map, l) = fresh_volume(bps_shift, spc_shift);
        let (dev, handles) = RecordingDev::new(&map, &l);
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();

        let first = vol.alloc_chain(2).unwrap();
        assert_eq!(vol.fat_entry(first).unwrap(), first + 1);
        let span_len = 2 * vol.cluster_bytes() as usize;
        let orig = pattern(41, span_len);
        vol.write_stream(first, true, span_len as u64, 0, &orig)
            .unwrap();

        let base_lba = l.cluster_lba(first);
        let off = expected_ss - 17;
        let patch = pattern(97, 53);

        // Read fault on the second sector of a cross-boundary read_dev_range.
        *handles.fail_read_lba.lock().unwrap() = Some(base_lba + 1);
        let mut buf = vec![0u8; patch.len()];
        assert_eq!(
            vol.read_stream(
                first,
                true,
                span_len as u64,
                span_len as u64,
                off as u64,
                &mut buf
            )
            .unwrap_err(),
            VfsError::Io
        );
        *handles.fail_read_lba.lock().unwrap() = None;

        // Write fault on the second sector of a cross-boundary write_dev_range.
        *handles.fail_write_lba.lock().unwrap() = Some(base_lba + 1);
        assert_eq!(
            vol.write_stream(first, true, span_len as u64, off as u64, &patch)
                .unwrap_err(),
            VfsError::Io
        );
        *handles.fail_write_lba.lock().unwrap() = None;

        // Untouched prefix of sector 0 and all of sector 1 remain intact.
        let mut sec0_and_1 = vec![0u8; 2 * expected_ss];
        assert_eq!(
            vol.read_stream(
                first,
                true,
                span_len as u64,
                span_len as u64,
                0,
                &mut sec0_and_1
            )
            .unwrap(),
            sec0_and_1.len()
        );
        assert_eq!(&sec0_and_1[..off], &orig[..off]);
        assert_eq!(&sec0_and_1[expected_ss..], &orig[expected_ss..2 * expected_ss]);

        // Retrying the cross-boundary write succeeds cleanly.
        vol.write_stream(first, true, span_len as u64, off as u64, &patch)
            .unwrap();
        let mut expected = orig;
        expected[off..off + patch.len()].copy_from_slice(&patch);
        let mut full = vec![0u8; span_len];
        assert_eq!(
            vol.read_stream(first, true, span_len as u64, span_len as u64, 0, &mut full)
                .unwrap(),
            span_len
        );
        assert_eq!(full, expected);
    }
}
