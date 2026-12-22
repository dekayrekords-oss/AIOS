//! Host tests for fallible `ExFatVol::{read_chain_bytes, read_raw_dir}`
//! directory buffer growth, `NoFatChain` allocation, `MAX_DIR_BYTES` capping,
//! corrupt-chain rejection, and reservation refusal (A25-424).

use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use aios_exfat::format::{layout, write_volume, Layout};
use aios_exfat::ExFatVol;
use aios_storage_block::{BlockDevice, BlockError, BlockInfo, SyncError};
use aios_vfs::VfsError;

#[path = "../../storage/exfat/src/cluster_buffer.rs"]
mod cluster_buffer;

const SERIAL: u32 = 0xD14C_4A1A;
const FAT_BAD: u32 = 0xFFFF_FFF7;
const MAX_DIR_BYTES: usize = 4 * 1024 * 1024;

type Map = Arc<Mutex<BTreeMap<u64, Vec<u8>>>>;

struct RecordingDev {
    ss: u32,
    sectors: u64,
    map: Map,
    read_ops: Arc<Mutex<Vec<(u64, usize)>>>,
    fail_read_lba: Arc<Mutex<Option<u64>>>,
}

struct DevHandles {
    read_ops: Arc<Mutex<Vec<(u64, usize)>>>,
    fail_read_lba: Arc<Mutex<Option<u64>>>,
}

impl RecordingDev {
    fn new(map: &Map, l: &Layout) -> (Self, DevHandles) {
        let read_ops = Arc::new(Mutex::new(Vec::new()));
        let fail_read_lba = Arc::new(Mutex::new(None));
        let dev = RecordingDev {
            ss: l.ss as u32,
            sectors: l.volume_length,
            map: map.clone(),
            read_ops: read_ops.clone(),
            fail_read_lba: fail_read_lba.clone(),
        };
        let handles = DevHandles {
            read_ops,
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

fn dir_names(vol: &mut ExFatVol, first: u32, no_chain: bool, data_len: Option<u64>) -> Vec<String> {
    vol.list_dir(first, no_chain, data_len)
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect()
}

#[test]
fn chained_directory_reads_multi_cluster_entries_and_rejects_corrupt_links() {
    let (map, l) = fresh_volume(9, 0, 2048); // 512 B clusters
    let (dev, _handles) = RecordingDev::new(&map, &l);
    let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
    let cb = vol.cluster_bytes() as usize;
    assert_eq!(cb, 512);

    // Build a 3-cluster chained directory holding 12 file entry sets.
    let dir_c = vol.alloc_cluster().unwrap();
    vol.write_cluster(dir_c, &vec![0u8; cb]).unwrap();
    let mut dir_len = Some(cb as u64);
    for i in 0..12 {
        let set = vol
            .build_file_set(&format!("F{i:02}.TXT"), false, 0, 0, 0, false)
            .unwrap();
        vol.dir_append_set(dir_c, false, &mut dir_len, &set).unwrap();
    }
    assert_eq!(dir_len, Some(3 * cb as u64));
    let c1 = vol.fat_entry(dir_c).unwrap();
    let c2 = vol.fat_entry(c1).unwrap();

    // Fresh mount reads all 12 entries across all 3 clusters (including sets
    // straddling cluster boundaries at offsets 480 and 960).
    let (dev2, _handles2) = RecordingDev::new(&map, &l);
    let mut vol2 = ExFatVol::open(Box::new(dev2)).unwrap();
    let expected: Vec<String> = (0..12).map(|i| format!("F{i:02}.TXT")).collect();
    assert_eq!(dir_names(&mut vol2, dir_c, false, dir_len), expected);

    // Fresh mount with a 1-cluster data_len cap reads only cluster 0 (5 sets).
    let (dev3, handles3) = RecordingDev::new(&map, &l);
    let mut vol3 = ExFatVol::open(Box::new(dev3)).unwrap();
    handles3.read_ops.lock().unwrap().clear();
    let capped = dir_names(&mut vol3, dir_c, false, Some(cb as u64));
    assert_eq!(capped, expected[..5]);
    assert!(!handles3
        .read_ops
        .lock()
        .unwrap()
        .iter()
        .any(|&(lba, _)| lba == l.cluster_lba(c1) || lba == l.cluster_lba(c2)));

    // First cluster 0 is an empty directory; out-of-heap first fails without I/O.
    handles3.read_ops.lock().unwrap().clear();
    assert!(vol3.list_dir(0, false, None).unwrap().is_empty());
    assert_eq!(vol3.list_dir(1, false, None).unwrap_err(), VfsError::Io);
    assert_eq!(
        vol3.list_dir(l.cluster_count + 2, false, None).unwrap_err(),
        VfsError::Io
    );
    assert!(handles3.read_ops.lock().unwrap().is_empty());

    // Backing read fault on cluster 1 returns Io (no partial listing).
    let (dev4, handles4) = RecordingDev::new(&map, &l);
    let mut vol4 = ExFatVol::open(Box::new(dev4)).unwrap();
    *handles4.fail_read_lba.lock().unwrap() = Some(l.cluster_lba(c1));
    assert_eq!(vol4.list_dir(dir_c, false, dir_len).unwrap_err(), VfsError::Io);
    *handles4.fail_read_lba.lock().unwrap() = None;

    // Corrupt FAT link (FAT_BAD and out-of-heap) returns Io on fresh mount for
    // both explicit multi-cluster length and uncapped (None) reads.
    for bad_link in [FAT_BAD, 0u32, l.cluster_count + 2] {
        vol2.set_fat_entry(dir_c, bad_link).unwrap();
        let (dev_bad, _h) = RecordingDev::new(&map, &l);
        let mut vol_bad = ExFatVol::open(Box::new(dev_bad)).unwrap();
        assert_eq!(
            vol_bad.list_dir(dir_c, false, dir_len).unwrap_err(),
            VfsError::Io
        );
        assert_eq!(
            vol_bad.list_dir(dir_c, false, None).unwrap_err(),
            VfsError::Io
        );
    }
}

#[test]
fn no_fat_chain_directory_reads_contiguous_span_and_validates_bounds() {
    let (map, l) = fresh_volume(9, 3, 256); // 4 KiB clusters
    let (dev, handles) = RecordingDev::new(&map, &l);
    let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
    let cb = vol.cluster_bytes() as usize;

    let first = vol.alloc_chain(3).unwrap();
    assert_eq!(vol.fat_entry(first).unwrap(), first + 1);
    assert_eq!(vol.fat_entry(first + 1).unwrap(), first + 2);
    // Clear the FAT link to prove NoFatChain reads contiguously without FAT.
    vol.set_fat_entry(first, 0).unwrap();

    // Populate a 3-cluster contiguous directory with unused-entry (0x05)
    // padding so parsing walks all 3 clusters when uncapped.
    let s0 = vol.build_file_set("FIRST.TXT", false, 0, 0, 0, false).unwrap();
    let s1 = vol.build_file_set("MID.TXT", false, 0, 0, 0, false).unwrap();
    let s2 = vol.build_file_set("LAST.TXT", false, 0, 0, 0, false).unwrap();
    let mut c0 = vec![0u8; cb];
    c0[..s0.len()].copy_from_slice(&s0);
    for off in (s0.len()..cb).step_by(32) {
        c0[off] = 0x05;
    }
    let mut c1 = vec![0u8; cb];
    c1[..s1.len()].copy_from_slice(&s1);
    for off in (s1.len()..cb).step_by(32) {
        c1[off] = 0x05;
    }
    let mut c2 = vec![0u8; cb];
    c2[..s2.len()].copy_from_slice(&s2);
    vol.write_cluster(first, &c0).unwrap();
    vol.write_cluster(first + 1, &c1).unwrap();
    vol.write_cluster(first + 2, &c2).unwrap();

    // Full 3-cluster NoFatChain read returns all 3 names in one batched read.
    handles.read_ops.lock().unwrap().clear();
    assert_eq!(
        dir_names(&mut vol, first, true, Some(3 * cb as u64)),
        vec!["FIRST.TXT", "MID.TXT", "LAST.TXT"]
    );
    assert_eq!(
        *handles.read_ops.lock().unwrap(),
        vec![(l.cluster_lba(first), 3 * cb)]
    );

    // Sub-cluster data_len truncates cleanly at the requested length.
    let partial_len = (cb + s1.len()) as u64;
    assert_eq!(
        dir_names(&mut vol, first, true, Some(partial_len)),
        vec!["FIRST.TXT", "MID.TXT"]
    );

    // Zero data_len and bounds/missing-length errors do no device reads.
    handles.read_ops.lock().unwrap().clear();
    assert!(vol.list_dir(first, true, Some(0)).unwrap().is_empty());
    assert_eq!(vol.list_dir(first, true, None).unwrap_err(), VfsError::Io);
    assert_eq!(
        vol.list_dir(1, true, Some(cb as u64)).unwrap_err(),
        VfsError::Io
    );
    let past_end = (l.cluster_count as u64 + 3 - first as u64) * cb as u64;
    assert_eq!(
        vol.list_dir(first, true, Some(past_end)).unwrap_err(),
        VfsError::Io
    );
    assert!(handles.read_ops.lock().unwrap().is_empty());

    // Backing read error inside the span propagates as Io.
    *handles.fail_read_lba.lock().unwrap() = Some(l.cluster_lba(first + 1));
    assert_eq!(
        vol.list_dir(first, true, Some(3 * cb as u64)).unwrap_err(),
        VfsError::Io
    );
    *handles.fail_read_lba.lock().unwrap() = None;
}

#[test]
fn dir_reads_enforce_max_dir_bytes_cap_for_chained_and_no_fat_chain() {
    // 4 KiB sectors, 256 KiB clusters, 24 clusters (~6 MiB):
    // MAX_DIR_BYTES (4 MiB) = 16 clusters.
    let (map, l) = fresh_volume(12, 6, 24);
    let (dev, handles) = RecordingDev::new(&map, &l);
    let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
    let cb = vol.cluster_bytes() as usize;
    assert_eq!(cb, 262_144);

    // Allocate 18 contiguous clusters (4.5 MiB > MAX_DIR_BYTES). Fill clusters
    // 0..16 with unused-entry (0x05) markers so parsing walks the full 4 MiB
    // span rather than stopping early on ET_END.
    let first = vol.alloc_chain(18).unwrap();
    let inside = vol
        .build_file_set("INSIDE.TXT", false, 0, 0, 0, false)
        .unwrap();
    let at_cap = vol
        .build_file_set("AT_CAP.TXT", false, 0, 0, 0, false)
        .unwrap();
    let beyond = vol
        .build_file_set("BEYOND.TXT", false, 0, 0, 0, false)
        .unwrap();
    let mut unused_cluster = vec![0u8; cb];
    for off in (0..cb).step_by(32) {
        unused_cluster[off] = 0x05;
    }
    let mut c0 = unused_cluster.clone();
    c0[..inside.len()].copy_from_slice(&inside);
    let mut c15 = unused_cluster.clone();
    c15[..at_cap.len()].copy_from_slice(&at_cap);
    let mut c16 = vec![0u8; cb];
    c16[..beyond.len()].copy_from_slice(&beyond);

    vol.write_cluster(first, &c0).unwrap();
    for ci in 1..15u32 {
        vol.write_cluster(first + ci, &unused_cluster).unwrap();
    }
    vol.write_cluster(first + 15, &c15).unwrap();
    vol.write_cluster(first + 16, &c16).unwrap();

    // 1) Chained directory (data_len = None): walks all 16 clusters up to the
    // 4 MiB cap and never reads clusters 16 or 17.
    handles.read_ops.lock().unwrap().clear();
    let chained = dir_names(&mut vol, first, false, None);
    assert_eq!(chained, vec!["INSIDE.TXT", "AT_CAP.TXT"]);
    let reads = handles.read_ops.lock().unwrap().clone();
    assert!(reads.contains(&(l.cluster_lba(first + 15), cb)));
    assert!(!reads
        .iter()
        .any(|&(lba, _)| lba == l.cluster_lba(first + 16) || lba == l.cluster_lba(first + 17)));

    // 2) NoFatChain directory (data_len = 18 clusters > 4 MiB): validates the
    // full span, then caps the single read buffer at exactly MAX_DIR_BYTES.
    handles.read_ops.lock().unwrap().clear();
    let nfc = dir_names(&mut vol, first, true, Some(18 * cb as u64));
    assert_eq!(nfc, vec!["INSIDE.TXT", "AT_CAP.TXT"]);
    assert_eq!(
        *handles.read_ops.lock().unwrap(),
        vec![(l.cluster_lba(first), MAX_DIR_BYTES)]
    );

    // Full-span validation against data_len still runs before capping.
    handles.read_ops.lock().unwrap().clear();
    assert_eq!(
        vol.list_dir(first, true, Some(24 * cb as u64)).unwrap_err(),
        VfsError::Io
    );
    assert!(handles.read_ops.lock().unwrap().is_empty());
}

#[test]
fn chain_extend_and_no_fat_chain_refusals_discard_partial_state() {
    // Chained extension refusal keeps prior bytes untouched and never aborts.
    let mut out = Vec::new();
    out.try_reserve_exact(4096).unwrap();
    out.resize(4096, 0x3C);
    let chunk = vec![0x7Au8; 4096];

    assert_eq!(
        cluster_buffer::extend_with_reserve(&mut out, &chunk, |data, additional| {
            assert_eq!(data.len(), 4096);
            assert_eq!(additional, 4096);
            Err(VfsError::Io)
        }),
        Err(VfsError::Io)
    );
    assert_eq!(out.len(), 4096);
    assert!(out.iter().all(|&b| b == 0x3C));

    // Under-reserving callback is rejected before extend_from_slice can grow.
    assert_eq!(
        cluster_buffer::extend_with_reserve(&mut out, &chunk, |_, _| Ok(())),
        Err(VfsError::Io)
    );
    assert_eq!(out.len(), 4096);

    // Production extend grows fallibly across multiple clusters; writes within
    // existing headroom and empty chunks do not invoke reserve.
    cluster_buffer::extend(&mut out, &chunk).unwrap();
    assert_eq!(out.len(), 8192);
    cluster_buffer::extend(&mut out, &chunk).unwrap();
    assert_eq!(out.len(), 12288);
    assert_eq!(&out[..4096], &vec![0x3Cu8; 4096][..]);
    assert_eq!(&out[4096..8192], &chunk[..]);
    assert_eq!(&out[8192..12288], &chunk[..]);
    cluster_buffer::extend_with_reserve(&mut out, &[], |_, _| {
        panic!("empty chunk must not reserve")
    })
    .unwrap();
    let mut headroom = Vec::with_capacity(64);
    headroom.extend_from_slice(&[0x11u8; 32]);
    cluster_buffer::extend_with_reserve(&mut headroom, &[0x22u8; 32], |_, _| {
        panic!("chunk fitting in reserved headroom must not reserve")
    })
    .unwrap();
    assert_eq!(&headroom[..32], &[0x11u8; 32]);
    assert_eq!(&headroom[32..64], &[0x22u8; 32]);

    // NoFatChain cap-sized (MAX_DIR_BYTES) reservation refusal prevents device I/O.
    let reader_called = Cell::new(false);
    assert_eq!(
        cluster_buffer::read_with_reserve(
            MAX_DIR_BYTES,
            |data, additional| {
                assert!(data.is_empty());
                assert_eq!(additional, MAX_DIR_BYTES);
                Err(VfsError::Io)
            },
            |_| {
                reader_called.set(true);
                Ok(())
            },
        ),
        Err(VfsError::Io)
    );
    assert!(!reader_called.get());
    assert_eq!(
        cluster_buffer::read(usize::MAX, |_| panic!("overflow must precede reader")),
        Err(VfsError::Io)
    );
}
