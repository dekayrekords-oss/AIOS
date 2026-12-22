//! Host tests for fallible mount-time exFAT repair walk allocations
//! (A25-442 part 2): pre-write allocation refusal at every reservation point,
//! mid-write fault idempotence/conservatism, multi-cluster/STORAGE-8 straddle
//! directories, corrupt chains, cycle/undecodable guards, and UTF-16 decode
//! parity (supplementary characters and unpaired surrogates).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use aios_exfat::format::{layout, simple_upper, write_volume, Layout};
use aios_exfat::{ExFatFilesystem, ExFatVol};
use aios_storage_block::{BlockDevice, BlockError, BlockInfo, SyncError};
use aios_vfs::{FileSystem, OpenFlags, Path, VfsError};

const SERIAL: u32 = 0xEFA7_0442;
const FAT_EOC: u32 = 0xFFFF_FFFF;
const FAT_BAD: u32 = 0xFFFF_FFF7;
const ET_END: u8 = 0x00;
const ET_FILE: u8 = 0x85;
const ET_STREAM: u8 = 0xC0;
const ET_NAME: u8 = 0xC1;

type Map = Arc<Mutex<BTreeMap<u64, Vec<u8>>>>;

struct RecordingDev {
    ss: u32,
    sectors: u64,
    map: Map,
    write_ops: Arc<Mutex<Vec<(u64, usize)>>>,
    refuse_write_at: Arc<Mutex<Option<usize>>>,
    write_count: Arc<Mutex<usize>>,
}

struct DevHandles {
    write_ops: Arc<Mutex<Vec<(u64, usize)>>>,
    refuse_write_at: Arc<Mutex<Option<usize>>>,
}

impl RecordingDev {
    fn new(map: &Map, l: &Layout) -> (Self, DevHandles) {
        let write_ops = Arc::new(Mutex::new(Vec::new()));
        let refuse_write_at = Arc::new(Mutex::new(None));
        let write_count = Arc::new(Mutex::new(0));
        let dev = RecordingDev {
            ss: l.ss as u32,
            sectors: l.volume_length,
            map: map.clone(),
            write_ops: write_ops.clone(),
            refuse_write_at: refuse_write_at.clone(),
            write_count,
        };
        let handles = DevHandles {
            write_ops,
            refuse_write_at,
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
        let map = self.map.lock().unwrap();
        for i in 0..count {
            let lba = start + i;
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
        let refuse = *self.refuse_write_at.lock().unwrap();
        for i in 0..count {
            let lba = start + i;
            let idx = {
                let mut wc = self.write_count.lock().unwrap();
                let cur = *wc;
                *wc += 1;
                cur
            };
            self.write_ops.lock().unwrap().push((lba, ss));
            if refuse == Some(idx) {
                return Err(BlockError::WriteError);
            }
            let off = i as usize * ss;
            self.map
                .lock()
                .unwrap()
                .insert(lba, buf[off..off + ss].to_vec());
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), SyncError> {
        Ok(())
    }
}

fn fresh_volume(bps_shift: u8, spc_shift: u8, cluster_count: u32) -> (Map, Layout) {
    let l = layout(bps_shift, spc_shift, cluster_count);
    assert!(l.volume_length * l.ss >= 1 << 20);
    let map: Map = Arc::new(Mutex::new(BTreeMap::new()));
    let (mut dev, _) = RecordingDev::new(&map, &l);
    write_volume(&mut dev, &l, SERIAL).unwrap();
    (map, l)
}

fn clone_map(map: &Map) -> Map {
    Arc::new(Mutex::new(map.lock().unwrap().clone()))
}

fn bitmap_bit(map: &Map, l: &Layout, c: u32) -> bool {
    let i = (c - 2) as u64;
    let off = i / 8;
    let lba = l.cluster_lba(l.bitmap_cluster) + off / l.ss;
    let in_sec = (off % l.ss) as usize;
    let m = map.lock().unwrap();
    m.get(&lba)
        .map(|sec| sec[in_sec] & (1 << (i % 8)) != 0)
        .unwrap_or(false)
}

fn read_all(fs: &mut ExFatFilesystem, path: &str) -> Vec<u8> {
    let h = fs
        .open(&Path::parse(path).unwrap(), OpenFlags::READ)
        .unwrap();
    let mut out = Vec::new();
    let mut tmp = [0u8; 256];
    loop {
        let n = fs.read(h, &mut tmp).unwrap();
        if n == 0 {
            break;
        }
        out.extend_from_slice(&tmp[..n]);
    }
    fs.close(h).unwrap();
    out
}

fn alloc_file_cluster(vol: &mut ExFatVol, payload: &[u8]) -> u32 {
    let c = vol.alloc_cluster().unwrap();
    let cb = vol.cluster_bytes() as usize;
    let mut buf = vec![0u8; cb];
    buf[..payload.len()].copy_from_slice(payload);
    vol.write_cluster(c, &buf).unwrap();
    c
}

fn fig4_name_hash(units: &[u16]) -> u16 {
    let mut h = 0u16;
    for &u in units {
        for b in simple_upper(u).to_le_bytes() {
            h = ((h & 1 != 0) as u16)
                .wrapping_mul(0x8000)
                .wrapping_add(h >> 1)
                .wrapping_add(b as u16);
        }
    }
    h
}

fn recompute_set_checksum(set: &mut [u8]) {
    let mut ck = 0u16;
    for (i, &b) in set.iter().enumerate() {
        if i == 2 || i == 3 {
            continue;
        }
        ck = ((ck & 1 != 0) as u16)
            .wrapping_mul(0x8000)
            .wrapping_add(ck >> 1)
            .wrapping_add(b as u16);
    }
    set[2..4].copy_from_slice(&ck.to_le_bytes());
}

fn spec_set_from_units(units: &[u16], is_dir: bool, first: u32, len: u64, no_chain: bool) -> Vec<u8> {
    let count = units.len().div_ceil(15);
    let mut set = vec![0u8; (2 + count) * 32];
    set[0] = ET_FILE;
    set[1] = (1 + count) as u8;
    let attr: u16 = if is_dir { 0x10 } else { 0x20 };
    set[4..6].copy_from_slice(&attr.to_le_bytes());
    set[32] = ET_STREAM;
    set[33] = 0x01 | if no_chain { 0x02 } else { 0x00 };
    set[35] = units.len() as u8;
    set[36..38].copy_from_slice(&fig4_name_hash(units).to_le_bytes());
    set[40..48].copy_from_slice(&len.to_le_bytes());
    set[52..56].copy_from_slice(&first.to_le_bytes());
    set[56..64].copy_from_slice(&len.to_le_bytes());
    for (idx, chunk) in units.chunks(15).enumerate() {
        let entry = &mut set[(2 + idx) * 32..(3 + idx) * 32];
        entry[0] = ET_NAME;
        for (slot, &u) in chunk.iter().enumerate() {
            entry[2 + 2 * slot..4 + 2 * slot].copy_from_slice(&u.to_le_bytes());
        }
    }
    recompute_set_checksum(&mut set);
    set
}

fn legacy_file_set(name: &str, first: u32, len: u64) -> Vec<u8> {
    let units: Vec<u16> = name.encode_utf16().collect();
    let mut set = spec_set_from_units(&units, false, first, len, false);
    let entries = units.len().div_ceil(15);
    set[64..].fill(0);
    for e in 0..entries {
        set[64 + e * 32] = ET_NAME;
    }
    for j in 0..entries * 15 {
        let u = units.get(j).copied().unwrap_or(0);
        set[66 + j * 2..68 + j * 2].copy_from_slice(&u.to_le_bytes());
    }
    recompute_set_checksum(&mut set);
    set
}

#[test]
fn repair_walk_refusal_at_every_reservation_site_leaves_media_unchanged_and_retry_converges() {
    let (map, l) = fresh_volume(9, 3, 256);
    let legacy_name = "D".repeat(31);
    let (
        old_root_c,
        new_root_c,
        tri0_c,
        tri1_c,
        tri2_c,
        shared_c,
        shared_new_c,
        old_sub_c,
        new_sub_c,
        leaf_c,
        leaked1,
        leaked2,
    );
    {
        let (dev, _) = RecordingDev::new(&map, &l);
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        let root = vol.root_cluster();
        let cb = vol.cluster_bytes();
        let mut root_len = None;

        // 1) Root case-insensitive duplicate: DUP.TXT -> dup.txt.
        old_root_c = alloc_file_cluster(&mut vol, b"old-root");
        new_root_c = alloc_file_cluster(&mut vol, b"new-root");
        let s = vol.build_file_set("DUP.TXT", false, old_root_c, 8, 8, false).unwrap();
        vol.dir_append_set(root, false, &mut root_len, &s).unwrap();
        let s = vol.build_file_set("dup.txt", false, new_root_c, 8, 8, false).unwrap();
        vol.dir_append_set(root, false, &mut root_len, &s).unwrap();

        // 2) Three-way duplicate so retirements grow beyond initial capacity.
        tri0_c = alloc_file_cluster(&mut vol, b"tri0");
        tri1_c = alloc_file_cluster(&mut vol, b"tri1");
        tri2_c = alloc_file_cluster(&mut vol, b"tri2");
        for (nm, cl) in [("TRI.TXT", tri0_c), ("tri.txt", tri1_c), ("Tri.Txt", tri2_c)] {
            let s = vol.build_file_set(nm, false, cl, 4, 4, false).unwrap();
            vol.dir_append_set(root, false, &mut root_len, &s).unwrap();
        }

        // 3) Legacy 31-unit duplicate (internal ET_END at byte 128) + trailing file.
        let leg_old_c = alloc_file_cluster(&mut vol, b"leg0");
        let leg_new_c = alloc_file_cluster(&mut vol, b"leg1");
        let leg_old = legacy_file_set(&legacy_name, leg_old_c, 4);
        assert_eq!(leg_old[128], ET_END);
        vol.dir_append_set(root, false, &mut root_len, &leg_old).unwrap();
        let s = vol.build_file_set(&legacy_name, false, leg_new_c, 4, 4, false).unwrap();
        vol.dir_append_set(root, false, &mut root_len, &s).unwrap();
        let after_c = alloc_file_cluster(&mut vol, b"after");
        let s = vol.build_file_set("AFTER.TXT", false, after_c, 5, 5, false).unwrap();
        vol.dir_append_set(root, false, &mut root_len, &s).unwrap();

        // 4) Shared-chain duplicate: shared_c must survive retirement because KEEP.TXT owns it.
        shared_c = alloc_file_cluster(&mut vol, b"shared!");
        shared_new_c = alloc_file_cluster(&mut vol, b"shared-new");
        let s = vol.build_file_set("SHARED.TXT", false, shared_c, 7, 7, false).unwrap();
        vol.dir_append_set(root, false, &mut root_len, &s).unwrap();
        let s = vol.build_file_set("SHARED.TXT", false, shared_new_c, 10, 10, false).unwrap();
        vol.dir_append_set(root, false, &mut root_len, &s).unwrap();
        let s = vol.build_file_set("KEEP.TXT", false, shared_c, 7, 7, false).unwrap();
        vol.dir_append_set(root, false, &mut root_len, &s).unwrap();

        // 5) Nested directories /SUB (with its own duplicate) and /SUB/DEEP (with LEAF.TXT),
        //    pushing total tracked clusters > 12 so RepairClusters::grow fires twice (16 -> 32).
        let sub_c = vol.alloc_cluster().unwrap();
        vol.write_cluster(sub_c, &vec![0u8; cb as usize]).unwrap();
        let deep_c = vol.alloc_cluster().unwrap();
        vol.write_cluster(deep_c, &vec![0u8; cb as usize]).unwrap();
        old_sub_c = alloc_file_cluster(&mut vol, b"old-sub");
        new_sub_c = alloc_file_cluster(&mut vol, b"new-sub");
        leaf_c = alloc_file_cluster(&mut vol, b"leaf");

        let mut deep_len = Some(cb);
        let s = vol.build_file_set("LEAF.TXT", false, leaf_c, 4, 4, false).unwrap();
        vol.dir_append_set(deep_c, false, &mut deep_len, &s).unwrap();

        let mut sub_len = Some(cb);
        let s = vol.build_file_set("INNER.TXT", false, old_sub_c, 7, 7, false).unwrap();
        vol.dir_append_set(sub_c, false, &mut sub_len, &s).unwrap();
        let s = vol.build_file_set("inner.txt", false, new_sub_c, 7, 7, false).unwrap();
        vol.dir_append_set(sub_c, false, &mut sub_len, &s).unwrap();
        let s = vol.build_file_set("DEEP", true, deep_c, cb, cb, false).unwrap();
        vol.dir_append_set(sub_c, false, &mut sub_len, &s).unwrap();

        let s = vol.build_file_set("SUB", true, sub_c, cb, cb, false).unwrap();
        vol.dir_append_set(root, false, &mut root_len, &s).unwrap();

        // 6) Two leaked clusters (bitmap set, unreferenced).
        leaked1 = vol.alloc_cluster().unwrap();
        leaked2 = vol.alloc_cluster().unwrap();
        vol.flush().unwrap();
    }

    let before = map.lock().unwrap().clone();
    // Probe total reservation ordinals on an isolated clone.
    let total_calls = {
        let probe_map = clone_map(&map);
        let (dev, _) = RecordingDev::new(&probe_map, &l);
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        let mut calls = 0usize;
        let fixed = vol
            .repair_with_reservation_hook(|| {
                calls += 1;
                Ok(())
            })
            .unwrap();
        // 6 retired duplicates (DUP, 2xTRI, legacy D*31, SHARED, SUB/INNER) + 2 leaks = 8.
        assert_eq!(fixed, 8);
        calls
    };
    assert!(
        total_calls >= 10,
        "expected >= 10 reservation sites across table growth, dirs, bm_cache and scratch; got {total_calls}"
    );

    // Exhaustive pre-write refusal sweep at EVERY reservation ordinal.
    for fail_at in 0..total_calls {
        let (dev, handles) = RecordingDev::new(&map, &l);
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        let mut calls = 0usize;
        let err = vol
            .repair_with_reservation_hook(|| {
                let refuse = calls == fail_at;
                calls += 1;
                if refuse {
                    Err(VfsError::AllocationRefused)
                } else {
                    Ok(())
                }
            })
            .unwrap_err();
        assert_eq!(err, VfsError::AllocationRefused, "ordinal {fail_at}");
        assert_eq!(calls, fail_at + 1, "ordinal {fail_at}");
        assert!(
            handles.write_ops.lock().unwrap().is_empty(),
            "refusal at ordinal {fail_at} must not write disk"
        );
        assert_eq!(*map.lock().unwrap(), before, "ordinal {fail_at} altered disk");
    }

    // Retry on the SAME ExFatVol after a late refusal (right at the last
    // reservation site) converges cleanly with dir_cache cleared and intact data.
    let (dev, handles) = RecordingDev::new(&map, &l);
    let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
    let mut calls = 0usize;
    assert_eq!(
        vol.repair_with_reservation_hook(|| {
            let refuse = calls == total_calls - 1;
            calls += 1;
            if refuse {
                Err(VfsError::AllocationRefused)
            } else {
                Ok(())
            }
        })
        .unwrap_err(),
        VfsError::AllocationRefused
    );
    assert!(handles.write_ops.lock().unwrap().is_empty());
    assert_eq!(*map.lock().unwrap(), before);
    assert_eq!(vol.repair().unwrap(), 8);
    assert_ne!(vol.fat_entry(shared_c).unwrap(), 0);
    assert_eq!(vol.fat_entry(old_root_c).unwrap(), 0);
    assert_eq!(vol.fat_entry(tri0_c).unwrap(), 0);
    assert_eq!(vol.fat_entry(tri1_c).unwrap(), 0);
    assert_eq!(vol.fat_entry(old_sub_c).unwrap(), 0);
    assert_eq!(vol.fat_entry(leaked1).unwrap(), 0);
    assert_eq!(vol.fat_entry(leaked2).unwrap(), 0);
    assert!(!bitmap_bit(&map, &l, old_root_c));
    assert!(!bitmap_bit(&map, &l, old_sub_c));
    assert!(!bitmap_bit(&map, &l, leaked1));
    assert!(!bitmap_bit(&map, &l, leaked2));
    assert!(bitmap_bit(&map, &l, shared_c));
    assert!(bitmap_bit(&map, &l, new_root_c));
    assert!(bitmap_bit(&map, &l, tri2_c));
    assert!(bitmap_bit(&map, &l, shared_new_c));
    assert!(bitmap_bit(&map, &l, new_sub_c));
    assert!(bitmap_bit(&map, &l, leaf_c));
    drop(vol);

    // Remount through ExFatFilesystem: verify all surviving files & idempotence.
    let after = map.lock().unwrap().clone();
    let (dev, handles) = RecordingDev::new(&map, &l);
    let mut fs = ExFatFilesystem::open(Box::new(dev)).unwrap();
    assert!(handles.write_ops.lock().unwrap().is_empty());
    assert_eq!(*map.lock().unwrap(), after);
    assert_eq!(read_all(&mut fs, "/DUP.TXT"), b"new-root");
    assert_eq!(read_all(&mut fs, "/TRI.TXT"), b"tri2");
    assert_eq!(read_all(&mut fs, &format!("/{legacy_name}")), b"leg1");
    assert_eq!(read_all(&mut fs, "/AFTER.TXT"), b"after");
    assert_eq!(read_all(&mut fs, "/SHARED.TXT"), b"shared-new");
    assert_eq!(read_all(&mut fs, "/KEEP.TXT"), b"shared!");
    assert_eq!(read_all(&mut fs, "/SUB/INNER.TXT"), b"new-sub");
    assert_eq!(read_all(&mut fs, "/SUB/DEEP/LEAF.TXT"), b"leaf");
    drop(fs);

    let (dev, handles) = RecordingDev::new(&map, &l);
    let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
    assert_eq!(vol.repair().unwrap(), 0);
    assert!(handles.write_ops.lock().unwrap().is_empty());
}

#[test]
fn repair_walk_multi_cluster_directory_and_storage8_straddle_refusals_and_convergence() {
    // Exercise both a 2-cluster directory (read_chain_bytes_hook extend path)
    // and the STORAGE-8 same-name duplicate subdirectory shape:
    //   earlier (STRADDLE, d_first, 4096) + later (STRADDLE, d_first, 8192)
    // where TAIL.TXT lives in the second cluster of STRADDLE.
    let (map, l) = fresh_volume(9, 3, 256);
    let (d_first, d_second, tail_c, leaked_c);
    {
        let (dev, _) = RecordingDev::new(&map, &l);
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        let root = vol.root_cluster();
        let cb = vol.cluster_bytes();

        d_first = vol.alloc_cluster().unwrap();
        d_second = vol.alloc_cluster().unwrap();
        vol.set_fat_entry(d_first, d_second).unwrap();
        vol.set_fat_entry(d_second, FAT_EOC).unwrap();
        vol.write_cluster(d_first, &vec![0u8; cb as usize]).unwrap();
        vol.write_cluster(d_second, &vec![0u8; cb as usize]).unwrap();

        // Fill cluster 0 of STRADDLE with deleted 32-byte slots so the active
        // TAIL.TXT entry set lives in cluster 1 (offset cb).
        let mut cl0 = vec![0u8; cb as usize];
        for slot in (0..cb as usize).step_by(32) {
            cl0[slot] = ET_FILE & !0x80; // deleted marker (bit 7 clear, non-zero)
        }
        vol.write_cluster(d_first, &cl0).unwrap();

        tail_c = alloc_file_cluster(&mut vol, b"in-cluster-2");
        let tail_set = vol
            .build_file_set("TAIL.TXT", false, tail_c, 12, 12, false)
            .unwrap();
        let mut cl1 = vec![0u8; cb as usize];
        cl1[..tail_set.len()].copy_from_slice(&tail_set);
        vol.write_cluster(d_second, &cl1).unwrap();

        let mut root_len = None;
        let old_dir = vol
            .build_file_set("STRADDLE", true, d_first, cb, cb, false)
            .unwrap();
        let new_dir = vol
            .build_file_set("STRADDLE", true, d_first, 2 * cb, 2 * cb, false)
            .unwrap();
        vol.dir_append_set(root, false, &mut root_len, &old_dir).unwrap();
        vol.dir_append_set(root, false, &mut root_len, &new_dir).unwrap();
        leaked_c = vol.alloc_cluster().unwrap();
        vol.flush().unwrap();
    }

    let before = map.lock().unwrap().clone();
    let total_calls = {
        let probe_map = clone_map(&map);
        let (dev, _) = RecordingDev::new(&probe_map, &l);
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        let mut calls = 0usize;
        let fixed = vol
            .repair_with_reservation_hook(|| {
                calls += 1;
                Ok(())
            })
            .unwrap();
        assert_eq!(fixed, 2);
        calls
    };

    for fail_at in 0..total_calls {
        let (dev, handles) = RecordingDev::new(&map, &l);
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        let mut calls = 0usize;
        assert_eq!(
            vol.repair_with_reservation_hook(|| {
                let refuse = calls == fail_at;
                calls += 1;
                if refuse {
                    Err(VfsError::AllocationRefused)
                } else {
                    Ok(())
                }
            })
            .unwrap_err(),
            VfsError::AllocationRefused
        );
        assert!(handles.write_ops.lock().unwrap().is_empty());
        assert_eq!(*map.lock().unwrap(), before);
    }

    let (dev, _) = RecordingDev::new(&map, &l);
    let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
    assert_eq!(vol.repair().unwrap(), 2);
    assert_eq!(vol.fat_entry(d_first).unwrap(), d_second);
    assert_eq!(vol.fat_entry(d_second).unwrap(), FAT_EOC);
    assert_eq!(vol.fat_entry(leaked_c).unwrap(), 0);
    assert!(bitmap_bit(&map, &l, d_first));
    assert!(bitmap_bit(&map, &l, d_second));
    assert!(bitmap_bit(&map, &l, tail_c));
    assert!(!bitmap_bit(&map, &l, leaked_c));
    drop(vol);

    let (dev, handles) = RecordingDev::new(&map, &l);
    let mut fs = ExFatFilesystem::open(Box::new(dev)).unwrap();
    assert!(handles.write_ops.lock().unwrap().is_empty());
    assert_eq!(read_all(&mut fs, "/STRADDLE/TAIL.TXT"), b"in-cluster-2");
}

#[test]
fn repair_walk_mid_write_failure_preserves_prefix_skips_leak_sweep_and_converges_on_remount() {
    let (map, l) = fresh_volume(9, 3, 256);
    let (old_r, new_r, old_s, new_s, sub_c, sub_keep_c, shared_c, leaked_c);
    {
        let (dev, _) = RecordingDev::new(&map, &l);
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        let root = vol.root_cluster();
        let cb = vol.cluster_bytes();
        let mut root_len = None;

        old_r = alloc_file_cluster(&mut vol, b"old-r");
        new_r = alloc_file_cluster(&mut vol, b"new-r");
        let s = vol.build_file_set("R_DUP.TXT", false, old_r, 5, 5, false).unwrap();
        vol.dir_append_set(root, false, &mut root_len, &s).unwrap();
        let s = vol.build_file_set("R_DUP.TXT", false, new_r, 5, 5, false).unwrap();
        vol.dir_append_set(root, false, &mut root_len, &s).unwrap();

        shared_c = alloc_file_cluster(&mut vol, b"share");
        let shared_rep = alloc_file_cluster(&mut vol, b"other");
        let s = vol.build_file_set("S_REF.TXT", false, shared_c, 5, 5, false).unwrap();
        vol.dir_append_set(root, false, &mut root_len, &s).unwrap();
        let s = vol.build_file_set("S_REF.TXT", false, shared_rep, 5, 5, false).unwrap();
        vol.dir_append_set(root, false, &mut root_len, &s).unwrap();
        let s = vol.build_file_set("KEEP.TXT", false, shared_c, 5, 5, false).unwrap();
        vol.dir_append_set(root, false, &mut root_len, &s).unwrap();

        sub_c = vol.alloc_cluster().unwrap();
        vol.write_cluster(sub_c, &vec![0u8; cb as usize]).unwrap();
        old_s = alloc_file_cluster(&mut vol, b"old-s");
        new_s = alloc_file_cluster(&mut vol, b"new-s");
        sub_keep_c = alloc_file_cluster(&mut vol, b"stay!");
        let mut sub_len = Some(cb);
        let s = vol.build_file_set("S_DUP.TXT", false, old_s, 5, 5, false).unwrap();
        vol.dir_append_set(sub_c, false, &mut sub_len, &s).unwrap();
        let s = vol.build_file_set("S_DUP.TXT", false, new_s, 5, 5, false).unwrap();
        vol.dir_append_set(sub_c, false, &mut sub_len, &s).unwrap();
        let s = vol.build_file_set("STAY.TXT", false, sub_keep_c, 5, 5, false).unwrap();
        vol.dir_append_set(sub_c, false, &mut sub_len, &s).unwrap();

        let s = vol.build_file_set("SUB", true, sub_c, cb, cb, false).unwrap();
        vol.dir_append_set(root, false, &mut root_len, &s).unwrap();
        leaked_c = vol.alloc_cluster().unwrap();
        vol.flush().unwrap();
    }

    // Measure the uncut repair's total sector writes and find the first write
    // targeting /SUB's directory cluster.
    let (total_writes, sub_write_idx) = {
        let probe_map = clone_map(&map);
        let (dev, handles) = RecordingDev::new(&probe_map, &l);
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        assert_eq!(vol.repair().unwrap(), 4);
        let ops = handles.write_ops.lock().unwrap();
        let sub_lba = l.cluster_lba(sub_c);
        let idx = ops
            .iter()
            .position(|&(lba, _)| lba >= sub_lba && lba < sub_lba + l.spc)
            .expect("expected a write retiring /SUB/S_DUP.TXT");
        (ops.len(), idx)
    };
    assert!(sub_write_idx > 0, "root retirements must precede /SUB retirement");

    for cut in 0..total_writes {
        let cut_map = clone_map(&map);
        {
            let (dev, handles) = RecordingDev::new(&cut_map, &l);
            *handles.refuse_write_at.lock().unwrap() = Some(cut);
            let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
            assert_eq!(vol.repair().unwrap_err(), VfsError::Io, "cut {cut}");
        }
        // Live and shared clusters are NEVER freed on any interrupted path.
        for &c in &[new_r, new_s, sub_c, sub_keep_c, shared_c] {
            assert!(bitmap_bit(&cut_map, &l, c), "live cluster {c} freed at cut {cut}");
        }
        // When interrupted before/at /SUB's retirement (after root retirements
        // already landed), the leak sweep MUST have been skipped and root's
        // completed retirement must be preserved.
        if cut == sub_write_idx {
            assert!(
                bitmap_bit(&cut_map, &l, leaked_c),
                "leak sweep must be skipped after mid-repair failure"
            );
            assert!(
                !bitmap_bit(&cut_map, &l, old_r),
                "completed root retirement prefix must be preserved"
            );
        }

        // Clean remount converges completely and is idempotent thereafter.
        {
            let (dev, _) = RecordingDev::new(&cut_map, &l);
            let mut fs = ExFatFilesystem::open(Box::new(dev)).unwrap();
            assert_eq!(read_all(&mut fs, "/R_DUP.TXT"), b"new-r");
            assert_eq!(read_all(&mut fs, "/S_REF.TXT"), b"other");
            assert_eq!(read_all(&mut fs, "/KEEP.TXT"), b"share");
            assert_eq!(read_all(&mut fs, "/SUB/S_DUP.TXT"), b"new-s");
            assert_eq!(read_all(&mut fs, "/SUB/STAY.TXT"), b"stay!");
        }
        assert!(!bitmap_bit(&cut_map, &l, old_r));
        assert!(!bitmap_bit(&cut_map, &l, old_s));
        assert!(!bitmap_bit(&cut_map, &l, leaked_c));
        assert!(bitmap_bit(&cut_map, &l, shared_c));

        let snap = cut_map.lock().unwrap().clone();
        let (dev, handles) = RecordingDev::new(&cut_map, &l);
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        assert_eq!(vol.repair().unwrap(), 0, "idempotent after cut {cut}");
        assert!(handles.write_ops.lock().unwrap().is_empty());
        assert_eq!(*cut_map.lock().unwrap(), snap);
    }
}

#[test]
fn repair_walk_corrupt_chain_fails_with_io_and_without_writes() {
    for mode in 0..3u8 {
        let (map, l) = fresh_volume(9, 3, 256);
        {
            let (dev, _) = RecordingDev::new(&map, &l);
            let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
            let root = vol.root_cluster();
            let cb = vol.cluster_bytes();
            let mut root_len = None;

            // Earlier duplicate + leaked cluster that must remain untouched.
            let d0 = alloc_file_cluster(&mut vol, b"d0");
            let d1 = alloc_file_cluster(&mut vol, b"d1");
            for cl in [d0, d1] {
                let s = vol.build_file_set("DUP.TXT", false, cl, 2, 2, false).unwrap();
                vol.dir_append_set(root, false, &mut root_len, &s).unwrap();
            }
            let _leaked = vol.alloc_cluster().unwrap();

            match mode {
                0 => {
                    // FAT loop: a -> b -> a.
                    let a = vol.alloc_cluster().unwrap();
                    let b = vol.alloc_cluster().unwrap();
                    vol.set_fat_entry(a, b).unwrap();
                    vol.set_fat_entry(b, a).unwrap();
                    let s = vol.build_file_set("BAD.BIN", false, a, 2 * cb, 2 * cb, false).unwrap();
                    vol.dir_append_set(root, false, &mut root_len, &s).unwrap();
                }
                1 => {
                    // Broken link: a -> FAT_BAD.
                    let a = vol.alloc_cluster().unwrap();
                    vol.set_fat_entry(a, FAT_BAD).unwrap();
                    let s = vol.build_file_set("BAD.BIN", false, a, 2 * cb, 2 * cb, false).unwrap();
                    vol.dir_append_set(root, false, &mut root_len, &s).unwrap();
                }
                _ => {
                    // NoFatChain span overflowing heap end.
                    let first = l.cluster_count;
                    let too_big = 10 * cb;
                    let s = vol.build_file_set("BAD.BIN", false, first, too_big, too_big, true).unwrap();
                    vol.dir_append_set(root, false, &mut root_len, &s).unwrap();
                }
            }
            vol.flush().unwrap();
        }
        let before = map.lock().unwrap().clone();
        let (dev, handles) = RecordingDev::new(&map, &l);
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        assert_eq!(vol.repair().unwrap_err(), VfsError::Io, "mode {mode}");
        assert!(handles.write_ops.lock().unwrap().is_empty(), "mode {mode}");
        assert_eq!(*map.lock().unwrap(), before, "mode {mode}");
    }
}

#[test]
fn repair_walk_cycle_repeated_dir_and_undecodable_file_refuse_writes_and_honor_refusals() {
    for mode in 0..3u8 {
        let (map, l) = fresh_volume(9, 3, 256);
        {
            let (dev, _) = RecordingDev::new(&map, &l);
            let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
            let root = vol.root_cluster();
            let cb = vol.cluster_bytes();
            let mut root_len = None;

            // Earlier duplicate + leaked cluster that must remain untouched.
            let d0 = alloc_file_cluster(&mut vol, b"d0");
            let d1 = alloc_file_cluster(&mut vol, b"d1");
            for cl in [d0, d1] {
                let s = vol.build_file_set("DUP.TXT", false, cl, 2, 2, false).unwrap();
                vol.dir_append_set(root, false, &mut root_len, &s).unwrap();
            }
            let _leaked = vol.alloc_cluster().unwrap();

            match mode {
                0 => {
                    // Cycle: /A contains dir B pointing back to A.
                    let a = vol.alloc_cluster().unwrap();
                    vol.write_cluster(a, &vec![0u8; cb as usize]).unwrap();
                    let mut alen = Some(cb);
                    let b = vol.build_file_set("B", true, a, cb, cb, false).unwrap();
                    vol.dir_append_set(a, false, &mut alen, &b).unwrap();
                    let a_set = vol.build_file_set("A", true, a, cb, cb, false).unwrap();
                    vol.dir_append_set(root, false, &mut root_len, &a_set).unwrap();
                }
                1 => {
                    // Repeated directory cluster under two distinct surviving names.
                    let child = vol.alloc_cluster().unwrap();
                    vol.write_cluster(child, &vec![0u8; cb as usize]).unwrap();
                    for name in ["DIRONE", "DIRTWO"] {
                        let s = vol.build_file_set(name, true, child, cb, cb, false).unwrap();
                        vol.dir_append_set(root, false, &mut root_len, &s).unwrap();
                    }
                }
                _ => {
                    // Checksum-valid ET_FILE with invalid name entry byte.
                    let units: Vec<u16> = "BAD".encode_utf16().collect();
                    let mut bad = spec_set_from_units(&units, false, 0, 0, false);
                    bad[64] = 0;
                    recompute_set_checksum(&mut bad);
                    vol.dir_append_set(root, false, &mut root_len, &bad).unwrap();
                }
            }
            vol.flush().unwrap();
        }

        let before = map.lock().unwrap().clone();
        // Unrestricted repair observes the guard and returns Ok(0) with 0 writes.
        let (dev, handles) = RecordingDev::new(&map, &l);
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        let mut guard_calls = 0usize;
        assert_eq!(
            vol.repair_with_reservation_hook(|| {
                guard_calls += 1;
                Ok(())
            })
            .unwrap(),
            0,
            "mode {mode}"
        );
        assert!(handles.write_ops.lock().unwrap().is_empty(), "mode {mode}");
        assert_eq!(*map.lock().unwrap(), before, "mode {mode}");
        assert!(guard_calls > 0);

        // Refusing any reservation prior to hitting the guard returns AllocationRefused, 0 writes.
        for fail_at in 0..guard_calls {
            let (dev, handles) = RecordingDev::new(&map, &l);
            let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
            let mut calls = 0usize;
            assert_eq!(
                vol.repair_with_reservation_hook(|| {
                    let refuse = calls == fail_at;
                    calls += 1;
                    if refuse {
                        Err(VfsError::AllocationRefused)
                    } else {
                        Ok(())
                    }
                })
                .unwrap_err(),
                VfsError::AllocationRefused,
                "mode {mode} ordinal {fail_at}"
            );
            assert!(handles.write_ops.lock().unwrap().is_empty());
            assert_eq!(*map.lock().unwrap(), before);
        }
    }
}

#[test]
fn repair_walk_unpaired_surrogate_and_supplementary_name_matching_matches_utf16_decode() {
    let (map, l) = fresh_volume(9, 3, 256);
    let (old_emoji, new_emoji, old_surr, new_repl);
    {
        let (dev, _) = RecordingDev::new(&map, &l);
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        let root = vol.root_cluster();
        let mut root_len = None;

        // 1) Supplementary character (surrogate pair U+1F600) case-folded duplicate.
        old_emoji = alloc_file_cluster(&mut vol, b"oldE");
        new_emoji = alloc_file_cluster(&mut vol, b"newE");
        let s = vol.build_file_set("A😀b", false, old_emoji, 4, 4, false).unwrap();
        vol.dir_append_set(root, false, &mut root_len, &s).unwrap();
        let s = vol.build_file_set("a😀B", false, new_emoji, 4, 4, false).unwrap();
        vol.dir_append_set(root, false, &mut root_len, &s).unwrap();

        // 2) Unpaired surrogate [0xD800] followed by replacement char [0xFFFD]:
        //    both decode via decode_utf16 to "\u{FFFD}", so repair must retire
        //    the earlier unpaired-surrogate entry even though their raw stored
        //    stream NameHashes differ.
        old_surr = alloc_file_cluster(&mut vol, b"surr");
        new_repl = alloc_file_cluster(&mut vol, b"repl");
        let s_surr = spec_set_from_units(&[0xD800], false, old_surr, 4, false);
        let s_repl = spec_set_from_units(&[0xFFFD], false, new_repl, 4, false);
        vol.dir_append_set(root, false, &mut root_len, &s_surr).unwrap();
        vol.dir_append_set(root, false, &mut root_len, &s_repl).unwrap();
        vol.flush().unwrap();
    }

    let before = map.lock().unwrap().clone();
    let total_calls = {
        let probe_map = clone_map(&map);
        let (dev, _) = RecordingDev::new(&probe_map, &l);
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        let mut calls = 0usize;
        assert_eq!(
            vol.repair_with_reservation_hook(|| {
                calls += 1;
                Ok(())
            })
            .unwrap(),
            2
        );
        calls
    };

    for fail_at in 0..total_calls {
        let (dev, handles) = RecordingDev::new(&map, &l);
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        let mut calls = 0usize;
        assert_eq!(
            vol.repair_with_reservation_hook(|| {
                let refuse = calls == fail_at;
                calls += 1;
                if refuse {
                    Err(VfsError::AllocationRefused)
                } else {
                    Ok(())
                }
            })
            .unwrap_err(),
            VfsError::AllocationRefused
        );
        assert!(handles.write_ops.lock().unwrap().is_empty());
        assert_eq!(*map.lock().unwrap(), before);
    }

    let (dev, _) = RecordingDev::new(&map, &l);
    let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
    assert_eq!(vol.repair().unwrap(), 2);
    assert!(!bitmap_bit(&map, &l, old_emoji));
    assert!(bitmap_bit(&map, &l, new_emoji));
    assert!(!bitmap_bit(&map, &l, old_surr));
    assert!(bitmap_bit(&map, &l, new_repl));
    let root = vol.root_cluster();
    assert_eq!(
        vol.lookup(root, false, None, "A😀B").unwrap().unwrap().first_cluster,
        new_emoji
    );
    assert_eq!(
        vol.lookup(root, false, None, "\u{FFFD}").unwrap().unwrap().first_cluster,
        new_repl
    );
    assert_eq!(vol.repair().unwrap(), 0);
}

#[test]
fn repair_walk_4k_sector_and_no_fat_chain_dir_and_file_refusals_and_convergence() {
    let (map, l) = fresh_volume(12, 1, 256);
    let cb = l.cluster_bytes;
    let (nfc_old0, nfc_old1, nfc_new0, nfc_new1, nfc_dir_c, inside_c, leaked_c);
    {
        let (dev, _) = RecordingDev::new(&map, &l);
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        let root = vol.root_cluster();
        let mut root_len = None;

        // 1) Two-cluster NoFatChain duplicate file (retired) replaced by a
        //    two-cluster NoFatChain survivor.
        nfc_old0 = vol.alloc_cluster().unwrap();
        nfc_old1 = vol.alloc_cluster().unwrap();
        assert_eq!(nfc_old1, nfc_old0 + 1);
        vol.set_fat_entry(nfc_old0, 0).unwrap();
        vol.set_fat_entry(nfc_old1, 0).unwrap();

        nfc_new0 = vol.alloc_cluster().unwrap();
        nfc_new1 = vol.alloc_cluster().unwrap();
        assert_eq!(nfc_new1, nfc_new0 + 1);
        vol.set_fat_entry(nfc_new0, 0).unwrap();
        vol.set_fat_entry(nfc_new1, 0).unwrap();
        let mut b0 = vec![0u8; cb as usize];
        b0[..4].copy_from_slice(b"head");
        let mut b1 = vec![0u8; cb as usize];
        b1[..4].copy_from_slice(b"tail");
        vol.write_cluster(nfc_new0, &b0).unwrap();
        vol.write_cluster(nfc_new1, &b1).unwrap();

        let s_old = vol
            .build_file_set("NFC.BIN", false, nfc_old0, 2 * cb, 2 * cb, true)
            .unwrap();
        let s_new = vol
            .build_file_set("nfc.bin", false, nfc_new0, cb + 4, cb + 4, true)
            .unwrap();
        vol.dir_append_set(root, false, &mut root_len, &s_old).unwrap();
        vol.dir_append_set(root, false, &mut root_len, &s_new).unwrap();

        // 2) NoFatChain subdirectory (exercises read_raw_dir_hook's no_chain
        //    branch) containing INSIDE.TXT.
        nfc_dir_c = vol.alloc_cluster().unwrap();
        vol.set_fat_entry(nfc_dir_c, 0).unwrap();
        inside_c = alloc_file_cluster(&mut vol, b"nfc-dir");
        let inside_set = vol
            .build_file_set("INSIDE.TXT", false, inside_c, 7, 7, false)
            .unwrap();
        let mut dir_buf = vec![0u8; cb as usize];
        dir_buf[..inside_set.len()].copy_from_slice(&inside_set);
        vol.write_cluster(nfc_dir_c, &dir_buf).unwrap();
        let dir_set = vol
            .build_file_set("NFCDIR", true, nfc_dir_c, cb, cb, true)
            .unwrap();
        vol.dir_append_set(root, false, &mut root_len, &dir_set).unwrap();

        leaked_c = vol.alloc_cluster().unwrap();
        vol.flush().unwrap();
    }

    let before = map.lock().unwrap().clone();
    let total_calls = {
        let probe_map = clone_map(&map);
        let (dev, _) = RecordingDev::new(&probe_map, &l);
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        let mut calls = 0usize;
        assert_eq!(
            vol.repair_with_reservation_hook(|| {
                calls += 1;
                Ok(())
            })
            .unwrap(),
            2
        );
        calls
    };

    for fail_at in 0..total_calls {
        let (dev, handles) = RecordingDev::new(&map, &l);
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        let mut calls = 0usize;
        assert_eq!(
            vol.repair_with_reservation_hook(|| {
                let refuse = calls == fail_at;
                calls += 1;
                if refuse {
                    Err(VfsError::AllocationRefused)
                } else {
                    Ok(())
                }
            })
            .unwrap_err(),
            VfsError::AllocationRefused
        );
        assert!(handles.write_ops.lock().unwrap().is_empty());
        assert_eq!(*map.lock().unwrap(), before);
    }

    let (dev, _) = RecordingDev::new(&map, &l);
    let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
    assert_eq!(vol.repair().unwrap(), 2);
    assert!(!bitmap_bit(&map, &l, nfc_old0));
    assert!(!bitmap_bit(&map, &l, nfc_old1));
    assert!(bitmap_bit(&map, &l, nfc_new0));
    assert!(bitmap_bit(&map, &l, nfc_new1));
    assert!(bitmap_bit(&map, &l, nfc_dir_c));
    assert!(bitmap_bit(&map, &l, inside_c));
    assert!(!bitmap_bit(&map, &l, leaked_c));
    drop(vol);

    let (dev, handles) = RecordingDev::new(&map, &l);
    let mut fs = ExFatFilesystem::open(Box::new(dev)).unwrap();
    assert!(handles.write_ops.lock().unwrap().is_empty());
    assert_eq!(read_all(&mut fs, "/NFCDIR/INSIDE.TXT"), b"nfc-dir");
    let data = read_all(&mut fs, "/NFC.BIN");
    assert_eq!(data.len(), (cb + 4) as usize);
    assert_eq!(&data[..4], b"head");
    assert_eq!(&data[cb as usize..], b"tail");
    drop(fs);

    let (dev, handles) = RecordingDev::new(&map, &l);
    let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
    assert_eq!(vol.repair().unwrap(), 0);
    assert!(handles.write_ops.lock().unwrap().is_empty());
}

#[test]
fn repair_walk_multi_cluster_no_fat_chain_dir_second_cluster_duplicate_refusals_and_convergence() {
    for stale_fat_link in [false, true] {
        let (map, l) = fresh_volume(9, 0, 2048);
        let cb = l.cluster_bytes;
        let (dir0, dir1, first_c, old_dup_c, new_dup_c, after_c, decoy_c, leaked_c);
        let decoy_payload: Vec<u8>;
        {
            let (dev, _) = RecordingDev::new(&map, &l);
            let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
            let root = vol.root_cluster();
            let mut root_len = None;

            // Contiguous two-cluster NoFatChain subdirectory `/NFC2`.
            dir0 = vol.alloc_cluster().unwrap();
            dir1 = vol.alloc_cluster().unwrap();
            assert_eq!(dir1, dir0 + 1);

            first_c = alloc_file_cluster(&mut vol, b"first-c1");
            old_dup_c = alloc_file_cluster(&mut vol, b"old-c2-dup");
            new_dup_c = alloc_file_cluster(&mut vol, b"new-c2-dup");
            after_c = alloc_file_cluster(&mut vol, b"after-c2");

            let first_set = vol
                .build_file_set("FIRST.TXT", false, first_c, 8, 8, false)
                .unwrap();
            let old_dup_set = vol
                .build_file_set("DUP.TXT", false, old_dup_c, 10, 10, false)
                .unwrap();
            let new_dup_set = vol
                .build_file_set("dup.txt", false, new_dup_c, 10, 10, false)
                .unwrap();
            let after_set = vol
                .build_file_set("AFTER.TXT", false, after_c, 8, 8, false)
                .unwrap();

            // Live decoy file whose leading bytes mirror `old_dup_set`: if
            // retirement mistakenly followed a stale FAT link from `dir0`, it
            // would read and corrupt `decoy_c` instead of retiring in `dir1`.
            let mut decoy = old_dup_set.clone();
            decoy.extend_from_slice(b"DECOY-SENTINEL");
            decoy_c = alloc_file_cluster(&mut vol, &decoy);
            let decoy_set = vol
                .build_file_set("DECOY.TXT", false, decoy_c, decoy.len() as u64, decoy.len() as u64, false)
                .unwrap();
            vol.dir_append_set(root, false, &mut root_len, &decoy_set)
                .unwrap();
            decoy_payload = decoy;

            // Cluster 0 of `/NFC2`: `FIRST.TXT` followed by unused (0x05) slots
            // so the duplicate pair starts cleanly inside cluster 1 (`dir1`).
            let mut c0 = vec![0u8; cb as usize];
            c0[..first_set.len()].copy_from_slice(&first_set);
            for off in (first_set.len()..cb as usize).step_by(32) {
                c0[off] = ET_FILE & !0x80;
            }
            vol.write_cluster(dir0, &c0).unwrap();

            // Cluster 1 of `/NFC2`: duplicate `DUP.TXT` / `dup.txt`, `AFTER.TXT`,
            // then `ET_END`.
            let mut c1 = vec![0u8; cb as usize];
            let mut off = 0usize;
            c1[off..off + old_dup_set.len()].copy_from_slice(&old_dup_set);
            off += old_dup_set.len();
            c1[off..off + new_dup_set.len()].copy_from_slice(&new_dup_set);
            off += new_dup_set.len();
            c1[off..off + after_set.len()].copy_from_slice(&after_set);
            off += after_set.len();
            c1[off] = ET_END;
            vol.write_cluster(dir1, &c1).unwrap();

            // Populate FAT cells for the NoFatChain directory with either zero
            // (unlinked) or a stale FAT link pointing at live `decoy_c` plus
            // `FAT_BAD` on `dir1`.
            vol.set_fat_entry(dir0, if stale_fat_link { decoy_c } else { 0 })
                .unwrap();
            vol.set_fat_entry(dir1, if stale_fat_link { FAT_BAD } else { 0 })
                .unwrap();

            let dir_set = vol
                .build_file_set("NFC2", true, dir0, 2 * cb, 2 * cb, true)
                .unwrap();
            vol.dir_append_set(root, false, &mut root_len, &dir_set)
                .unwrap();

            leaked_c = vol.alloc_cluster().unwrap();
            vol.flush().unwrap();
        }

        let before = map.lock().unwrap().clone();
        let total_calls = {
            let probe_map = clone_map(&map);
            let (dev, _) = RecordingDev::new(&probe_map, &l);
            let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
            let mut calls = 0usize;
            assert_eq!(
                vol.repair_with_reservation_hook(|| {
                    calls += 1;
                    Ok(())
                })
                .unwrap(),
                2
            );
            calls
        };
        assert!(total_calls >= 6);

        // Every reservation ordinal must fail cleanly with zero device writes
        // and byte-identical media.
        for fail_at in 0..total_calls {
            let (dev, handles) = RecordingDev::new(&map, &l);
            let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
            let mut calls = 0usize;
            assert_eq!(
                vol.repair_with_reservation_hook(|| {
                    let refuse = calls == fail_at;
                    calls += 1;
                    if refuse {
                        Err(VfsError::AllocationRefused)
                    } else {
                        Ok(())
                    }
                })
                .unwrap_err(),
                VfsError::AllocationRefused
            );
            assert!(handles.write_ops.lock().unwrap().is_empty());
            assert_eq!(*map.lock().unwrap(), before);
        }

        // Full repair retires the duplicate directly in `dir1` without touching
        // `decoy_c`, frees `old_dup_c`, and reclaims `leaked_c`.
        let (dev, handles) = RecordingDev::new(&map, &l);
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        assert_eq!(vol.repair().unwrap(), 2);
        {
            let writes = handles.write_ops.lock().unwrap();
            assert!(
                writes.iter().any(|&(lba, _)| lba == l.cluster_lba(dir1)),
                "retirement write must target dir1"
            );
            assert!(
                !writes.iter().any(|&(lba, _)| lba == l.cluster_lba(decoy_c)),
                "retirement must never touch decoy_c through a stale FAT link"
            );
        }
        assert!(bitmap_bit(&map, &l, dir0));
        assert!(bitmap_bit(&map, &l, dir1));
        assert!(bitmap_bit(&map, &l, first_c));
        assert!(!bitmap_bit(&map, &l, old_dup_c));
        assert!(bitmap_bit(&map, &l, new_dup_c));
        assert!(bitmap_bit(&map, &l, after_c));
        assert!(bitmap_bit(&map, &l, decoy_c));
        assert!(!bitmap_bit(&map, &l, leaked_c));
        drop(vol);

        // Fresh mount sees converged `/NFC2` entries, intact `/DECOY.TXT`, and
        // zero writes on an idempotent second repair.
        let (dev, handles) = RecordingDev::new(&map, &l);
        let mut fs = ExFatFilesystem::open(Box::new(dev)).unwrap();
        assert!(handles.write_ops.lock().unwrap().is_empty());
        assert_eq!(read_all(&mut fs, "/NFC2/FIRST.TXT"), b"first-c1");
        assert_eq!(read_all(&mut fs, "/NFC2/DUP.TXT"), b"new-c2-dup");
        assert_eq!(read_all(&mut fs, "/NFC2/AFTER.TXT"), b"after-c2");
        assert_eq!(read_all(&mut fs, "/DECOY.TXT"), decoy_payload);
        drop(fs);

        let (dev, handles) = RecordingDev::new(&map, &l);
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        assert_eq!(vol.repair().unwrap(), 0);
        assert!(handles.write_ops.lock().unwrap().is_empty());
    }
}
