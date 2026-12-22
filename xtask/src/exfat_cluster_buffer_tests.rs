//! Host tests for fallible `ExFatVol::{read_cluster, dir_grow}` cluster-buffer
//! preparation (A25-418).
//!
//! Exercises the real `ExFatVol` read and directory-growth paths over a
//! recording in-memory `BlockDevice`, plus the production `cluster_buffer`
//! module directly for controlled reservation refusal without leaking bitmap
//! or FAT state.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use aios_exfat::format::{layout, write_volume, Layout};
use aios_exfat::ExFatVol;
use aios_storage_block::{BlockDevice, BlockError, BlockInfo, SyncError};
use aios_vfs::VfsError;

#[path = "../../storage/exfat/src/cluster_buffer.rs"]
mod cluster_buffer;

const SERIAL: u32 = 0xC105_7E47;
const FAT_EOC: u32 = 0xFFFF_FFFF;

type Map = Arc<Mutex<BTreeMap<u64, Vec<u8>>>>;

struct RecordingDev {
    ss: u32,
    sectors: u64,
    map: Map,
    read_ops: Arc<Mutex<Vec<(u64, usize)>>>,
    write_ops: Arc<Mutex<Vec<(u64, usize)>>>,
    fail_read_lba: Arc<Mutex<Option<u64>>>,
}

struct DevHandles {
    read_ops: Arc<Mutex<Vec<(u64, usize)>>>,
    write_ops: Arc<Mutex<Vec<(u64, usize)>>>,
    fail_read_lba: Arc<Mutex<Option<u64>>>,
}

impl RecordingDev {
    fn new(map: &Map, l: &Layout) -> (Self, DevHandles) {
        let read_ops = Arc::new(Mutex::new(Vec::new()));
        let write_ops = Arc::new(Mutex::new(Vec::new()));
        let fail_read_lba = Arc::new(Mutex::new(None));
        let dev = RecordingDev {
            ss: l.ss as u32,
            sectors: l.volume_length,
            map: map.clone(),
            read_ops: read_ops.clone(),
            write_ops: write_ops.clone(),
            fail_read_lba: fail_read_lba.clone(),
        };
        let handles = DevHandles {
            read_ops,
            write_ops,
            fail_read_lba,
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
        let mut map = self.map.lock().unwrap();
        for i in 0..count {
            let lba = start + i;
            let off = i as usize * ss;
            map.insert(lba, buf[off..off + ss].to_vec());
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), SyncError> {
        Ok(())
    }
}

fn fresh_volume(bps_shift: u8, spc_shift: u8, cluster_count: u32) -> (Map, Layout) {
    let l = layout(bps_shift, spc_shift, cluster_count);
    let map: Map = Arc::new(Mutex::new(BTreeMap::new()));
    let (mut dev, _handles) = RecordingDev::new(&map, &l);
    write_volume(&mut dev, &l, SERIAL).unwrap();
    (map, l)
}

fn pattern(seed: u32, len: usize) -> Vec<u8> {
    (0..len as u32)
        .map(|i| ((i.wrapping_mul(seed).wrapping_add(19)) & 0xFF) as u8)
        .collect()
}

fn snapshot_bitmap_and_fat(map: &Map, l: &Layout) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let ss = l.ss as usize;
    let m = map.lock().unwrap();
    let bm_start = l.cluster_lba(l.bitmap_cluster);
    let bitmap: Vec<Vec<u8>> = (bm_start..bm_start + l.spc)
        .map(|lba| m.get(&lba).cloned().unwrap_or_else(|| vec![0u8; ss]))
        .collect();
    let fat: Vec<Vec<u8>> = (l.fat_offset..l.fat_offset + l.fat_length)
        .map(|lba| m.get(&lba).cloned().unwrap_or_else(|| vec![0u8; ss]))
        .collect();
    (bitmap, fat)
}

#[test]
fn exfat_read_cluster_paths_preserve_bytes_and_propagate_device_errors() {
    for (bps_shift, spc_shift, cluster_count) in [(9u8, 0u8, 2048u32), (9, 3, 256), (9, 6, 32)] {
        let (map, l) = fresh_volume(bps_shift, spc_shift, cluster_count);
        let (dev, handles) = RecordingDev::new(&map, &l);
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        let cb = vol.cluster_bytes() as usize;

        let c0 = vol.alloc_chain(2).unwrap();
        let c1 = vol.fat_entry(c0).unwrap();
        let data0 = pattern(11, cb);
        let data1 = pattern(23, cb);
        vol.write_cluster(c0, &data0).unwrap();
        vol.write_cluster(c1, &data1).unwrap();

        let mut joined = data0;
        joined.extend_from_slice(&data1);

        // Unaligned chained read crossing cluster c0 -> c1 hits `read_cluster`
        // for both partial head and partial tail clusters.
        let off = cb - 37;
        let len = 91;
        handles.read_ops.lock().unwrap().clear();
        let mut got = vec![0u8; len];
        assert_eq!(
            vol.read_stream(c0, false, (2 * cb) as u64, (2 * cb) as u64, off as u64, &mut got)
                .unwrap(),
            len
        );
        assert_eq!(got, joined[off..off + len]);
        let reads = handles.read_ops.lock().unwrap().clone();
        assert!(reads.contains(&(l.cluster_lba(c0), cb)));
        assert!(reads.contains(&(l.cluster_lba(c1), cb)));

        // Backing read failure on cluster c1 propagates as Io and retry succeeds.
        *handles.fail_read_lba.lock().unwrap() = Some(l.cluster_lba(c1));
        let mut fail_buf = vec![0u8; len];
        assert_eq!(
            vol.read_stream(
                c0,
                false,
                (2 * cb) as u64,
                (2 * cb) as u64,
                off as u64,
                &mut fail_buf
            )
            .unwrap_err(),
            VfsError::Io
        );
        *handles.fail_read_lba.lock().unwrap() = None;
        let mut retry_buf = vec![0u8; len];
        assert_eq!(
            vol.read_stream(
                c0,
                false,
                (2 * cb) as u64,
                (2 * cb) as u64,
                off as u64,
                &mut retry_buf
            )
            .unwrap(),
            len
        );
        assert_eq!(retry_buf, joined[off..off + len]);
    }
}

#[test]
fn dir_grow_appends_zeroed_cluster_and_refuses_no_fat_chain_or_full_volume() {
    // 1) Normal root-directory growth on both 512 B and 4 KiB cluster volumes.
    for (bps_shift, spc_shift, cluster_count, files_to_grow) in
        [(9u8, 0u8, 2048u32, 6usize), (9, 3, 256, 43)]
    {
        let (map, l) = fresh_volume(bps_shift, spc_shift, cluster_count);
        let root_c = l.root_cluster;
        let expected_new_c = root_c + 1;
        // Pre-fill the next free cluster with non-zero bytes so the test proves
        // `dir_grow` writes a fully zeroed cluster to disk before linking it.
        {
            let mut m = map.lock().unwrap();
            let base = l.cluster_lba(expected_new_c);
            for i in 0..l.spc {
                m.insert(base + i, vec![0xA5u8; l.ss as usize]);
            }
        }

        let (dev, _handles) = RecordingDev::new(&map, &l);
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        assert_eq!(vol.fat_entry(root_c).unwrap(), FAT_EOC);

        for i in 0..files_to_grow {
            let name = format!("F{i:02}.TXT");
            let set = vol.build_file_set(&name, false, 0, 0, 0, false).unwrap();
            vol.dir_append_set(root_c, false, &mut None, &set).unwrap();
        }

        let next_c = vol.fat_entry(root_c).unwrap();
        assert_eq!(next_c, expected_new_c);
        assert_eq!(vol.fat_entry(next_c).unwrap(), FAT_EOC);

        // Verify the tail of the newly linked cluster past the appended entries
        // was zeroed (no 0xA5 pre-fill bytes survived).
        {
            let m = map.lock().unwrap();
            let last_lba = l.cluster_lba(next_c) + l.spc - 1;
            let last_sec = m.get(&last_lba).unwrap();
            assert!(
                last_sec[last_sec.len() - 64..].iter().all(|&b| b == 0),
                "dir_grow must zero the new cluster before linking"
            );
        }

        // Fresh remount lists every appended entry intact.
        let (dev2, _handles2) = RecordingDev::new(&map, &l);
        let mut vol2 = ExFatVol::open(Box::new(dev2)).unwrap();
        let names: Vec<String> = vol2
            .list_dir(root_c, false, None)
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names.len(), files_to_grow);
        assert_eq!(names[0], "F00.TXT");
        assert_eq!(names[files_to_grow - 1], format!("F{:02}.TXT", files_to_grow - 1));
    }

    // 2) NoFatChain full directory refuses `dir_grow` with Unsupported and
    // leaves bitmap and FAT untouched.
    {
        let (map, l) = fresh_volume(9, 3, 256);
        let (dev, handles) = RecordingDev::new(&map, &l);
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        let cb = vol.cluster_bytes() as usize;
        let nfc_dir = vol.alloc_cluster().unwrap();
        let mut raw = vec![0u8; cb];
        for off in (0..cb - 32).step_by(32) {
            raw[off] = 0x05; // deleted entry marker so ET_END sits at cb - 32
        }
        vol.write_cluster(nfc_dir, &raw).unwrap();

        let before = snapshot_bitmap_and_fat(&map, &l);
        handles.write_ops.lock().unwrap().clear();
        let set = vol.build_file_set("OVER.TXT", false, 0, 0, 0, false).unwrap();
        assert_eq!(
            vol.dir_append_set(nfc_dir, true, &mut Some(cb as u64), &set)
                .unwrap_err(),
            VfsError::Unsupported
        );
        assert!(handles.write_ops.lock().unwrap().is_empty());
        assert_eq!(snapshot_bitmap_and_fat(&map, &l), before);
    }

    // 3) Full volume refuses `dir_grow` with NoSpace and leaves bitmap/FAT untouched.
    {
        let (map, l) = fresh_volume(9, 3, 256);
        let (dev, handles) = RecordingDev::new(&map, &l);
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        let root_c = vol.root_cluster();
        // Fill the single root cluster to its last free slot (41 three-entry sets).
        for i in 0..41 {
            let set = vol
                .build_file_set(&format!("N{i:02}.TXT"), false, 0, 0, 0, false)
                .unwrap();
            vol.dir_append_set(root_c, false, &mut None, &set).unwrap();
        }
        assert_eq!(vol.fat_entry(root_c).unwrap(), FAT_EOC);
        // Exhaust every remaining free cluster on the volume.
        while vol.alloc_cluster().is_ok() {}

        let before = snapshot_bitmap_and_fat(&map, &l);
        handles.write_ops.lock().unwrap().clear();
        let set = vol.build_file_set("FULL.TXT", false, 0, 0, 0, false).unwrap();
        assert_eq!(
            vol.dir_append_set(root_c, false, &mut None, &set).unwrap_err(),
            VfsError::NoSpace
        );
        assert!(handles.write_ops.lock().unwrap().is_empty());
        assert_eq!(snapshot_bitmap_and_fat(&map, &l), before);
    }
}

#[test]
fn cluster_buffer_read_refusal_and_overflow_prevent_io_and_zero_without_growth() {
    for len in [512, 4096, 32768] {
        // Reservation refusal prevents any device read.
        let called = Cell::new(false);
        assert_eq!(
            cluster_buffer::read_with_reserve(
                len,
                |data, additional| {
                    assert!(data.is_empty());
                    assert_eq!(additional, len);
                    Err(VfsError::Io)
                },
                |_| {
                    called.set(true);
                    Ok(())
                },
            ),
            Err(VfsError::Io)
        );
        assert!(!called.get());

        // Under-reserving callback is rejected before `resize` can allocate.
        assert_eq!(
            cluster_buffer::read_with_reserve(len, |_, _| Ok(()), |_| {
                called.set(true);
                Ok(())
            }),
            Err(VfsError::Io)
        );
        assert!(!called.get());

        // Successful reserve zeroes without capacity growth and returns filled bytes.
        let reserved_cap = Cell::new(0);
        let out = cluster_buffer::read_with_reserve(
            len,
            |data, additional| {
                data.try_reserve_exact(additional).map_err(|_| VfsError::Io)?;
                reserved_cap.set(data.capacity());
                Ok(())
            },
            |buf| {
                assert_eq!(buf.len(), len);
                assert!(buf.iter().all(|&b| b == 0));
                for (i, b) in buf.iter_mut().enumerate() {
                    *b = (i.wrapping_mul(13) & 0xFF) as u8;
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(out.capacity(), reserved_cap.get());
        assert!(out
            .iter()
            .enumerate()
            .all(|(i, &b)| b == (i.wrapping_mul(13) & 0xFF) as u8));
    }

    // Real Vec::try_reserve_exact capacity overflow refuses before reader runs.
    assert_eq!(
        cluster_buffer::read(usize::MAX, |_| panic!("overflow must precede reader")),
        Err(VfsError::Io)
    );
    // Reader failure discards partially populated bytes.
    assert_eq!(
        cluster_buffer::read(512, |buf| {
            buf[0] = 0xFF;
            Err(VfsError::Io)
        }),
        Err(VfsError::Io)
    );
}

#[test]
fn dir_grow_buffer_refusal_leaves_exfat_bitmap_and_fat_unchanged() {
    for (bps_shift, spc_shift, cluster_count) in [(9u8, 0u8, 2048u32), (9, 3, 256)] {
        let (map, l) = fresh_volume(bps_shift, spc_shift, cluster_count);
        let (dev, handles) = RecordingDev::new(&map, &l);
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        let cb = vol.cluster_bytes() as usize;
        let expected_first_free = vol.root_cluster() + 1;

        let before = snapshot_bitmap_and_fat(&map, &l);
        handles.read_ops.lock().unwrap().clear();
        handles.write_ops.lock().unwrap().clear();

        // Refusing the zero-cluster reservation prevents `alloc_cluster` and
        // `write_cluster` from running, leaving bitmap and FAT byte-identical.
        let refused: Result<u32, VfsError> = cluster_buffer::zeroed_then_with_reserve(
            cb,
            |data, additional| {
                assert!(data.is_empty());
                assert_eq!(additional, cb);
                Err(VfsError::Io)
            },
            |zero| {
                let c = vol.alloc_cluster()?;
                vol.write_cluster(c, zero)?;
                Ok(c)
            },
        );
        assert_eq!(refused, Err(VfsError::Io));
        assert!(handles.read_ops.lock().unwrap().is_empty());
        assert!(handles.write_ops.lock().unwrap().is_empty());
        assert_eq!(snapshot_bitmap_and_fat(&map, &l), before);

        // Production `zeroed_then` also refuses capacity overflow before action.
        let overflow: Result<u32, VfsError> =
            cluster_buffer::zeroed_then(usize::MAX, |_| panic!("overflow must precede action"));
        assert_eq!(overflow, Err(VfsError::Io));
        assert_eq!(snapshot_bitmap_and_fat(&map, &l), before);

        // Successful reserve delivers a zeroed buffer without capacity growth
        // and claims the exact expected first free cluster (zero prior leak).
        let reserved_cap = Cell::new(0);
        let claimed = cluster_buffer::zeroed_then_with_reserve(
            cb,
            |data, additional| {
                data.try_reserve_exact(additional).map_err(|_| VfsError::Io)?;
                reserved_cap.set(data.capacity());
                Ok(())
            },
            |zero| {
                assert_eq!(zero.len(), cb);
                assert!(zero.iter().all(|&b| b == 0));
                assert!(reserved_cap.get() >= cb);
                let c = vol.alloc_cluster()?;
                vol.write_cluster(c, zero)?;
                Ok(c)
            },
        )
        .unwrap();
        assert_eq!(claimed, expected_first_free);
        assert_eq!(vol.fat_entry(claimed).unwrap(), FAT_EOC);
    }
}
