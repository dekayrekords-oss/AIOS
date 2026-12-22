//! Host tests for bounded fallible exFAT copy-on-write overwrite preparation
//! and mid-operation rollback on contiguous (NoFatChain) and chained files
//! (A25-441).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use aios_exfat::format::{layout, write_volume, Layout};
use aios_exfat::{CowOldRun, ExFatFilesystem, ExFatVol};
use aios_storage_block::{BlockDevice, BlockError, BlockInfo, SyncError};
use aios_vfs::{FileSystem, OpenFlags, Path, SeekFrom, VfsError};

const SERIAL: u32 = 0xC007_0441;
const FAT_BAD: u32 = 0xFFFF_FFF7;
const FAT_EOC: u32 = 0xFFFF_FFFF;

type Map = Arc<Mutex<BTreeMap<u64, Vec<u8>>>>;

#[derive(Clone, Default)]
struct FaultCtrl {
    read_ops: Arc<Mutex<Vec<(u64, usize)>>>,
    write_ops: Arc<Mutex<Vec<(u64, usize)>>>,
    fail_read_lba: Arc<Mutex<Option<u64>>>,
    fail_write_lba: Arc<Mutex<Option<u64>>>,
    fail_write_lba_once: Arc<Mutex<Option<u64>>>,
}

impl FaultCtrl {
    fn clear_ops(&self) {
        self.read_ops.lock().unwrap().clear();
        self.write_ops.lock().unwrap().clear();
    }

    fn set_fail_read(&self, lba: Option<u64>) {
        *self.fail_read_lba.lock().unwrap() = lba;
    }

    fn set_fail_write(&self, lba: Option<u64>) {
        *self.fail_write_lba.lock().unwrap() = lba;
    }

    fn set_fail_write_once(&self, lba: Option<u64>) {
        *self.fail_write_lba_once.lock().unwrap() = lba;
    }
}

struct FaultDev {
    ss: u32,
    sectors: u64,
    map: Map,
    ctrl: FaultCtrl,
}

impl FaultDev {
    fn new(map: &Map, l: &Layout) -> (Self, FaultCtrl) {
        let ctrl = FaultCtrl::default();
        (
            FaultDev {
                ss: l.ss as u32,
                sectors: l.volume_length,
                map: map.clone(),
                ctrl: ctrl.clone(),
            },
            ctrl,
        )
    }
}

impl BlockDevice for FaultDev {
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
        self.ctrl.read_ops.lock().unwrap().push((start, buf.len()));
        let fail = *self.ctrl.fail_read_lba.lock().unwrap();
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
        self.ctrl.write_ops.lock().unwrap().push((start, buf.len()));
        let fail_sticky = *self.ctrl.fail_write_lba.lock().unwrap();
        let fail_once = *self.ctrl.fail_write_lba_once.lock().unwrap();
        for i in 0..count {
            let lba = start + i;
            if fail_sticky == Some(lba) {
                return Err(BlockError::WriteError);
            }
            if fail_once == Some(lba) {
                *self.ctrl.fail_write_lba_once.lock().unwrap() = None;
                return Err(BlockError::WriteError);
            }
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
    let map = Arc::new(Mutex::new(BTreeMap::new()));
    let (mut dev, _ctrl) = FaultDev::new(&map, &l);
    write_volume(&mut dev, &l, SERIAL).unwrap();
    (map, l)
}

fn p(text: &str) -> Path {
    Path::parse(text).unwrap()
}

/// Read the exact set of bitmap-allocated clusters straight from the on-disk
/// bitmap cluster (valid when bitmap fits in 1 cluster, e.g., 2048 clusters =
/// 256 bytes <= 512 B cluster).
fn used_clusters(map: &Map, l: &Layout) -> BTreeSet<u32> {
    assert!((l.cluster_count as u64).div_ceil(8) <= l.cluster_bytes);
    let bm_lba = l.cluster_lba(l.bitmap_cluster);
    let guard = map.lock().unwrap();
    let sec = guard.get(&bm_lba).expect("bitmap sector exists");
    let mut used = BTreeSet::new();
    for c in 2..=l.cluster_count + 1 {
        let bit_idx = (c - 2) as usize;
        if sec[bit_idx / 8] & (1u8 << (bit_idx % 8)) != 0 {
            used.insert(c);
        }
    }
    used
}

fn read_fat_cell(map: &Map, l: &Layout, c: u32) -> u32 {
    let (lba, off) = l.fat_cell(c);
    let guard = map.lock().unwrap();
    match guard.get(&lba) {
        Some(sec) => u32::from_le_bytes(sec[off..off + 4].try_into().unwrap()),
        None => 0,
    }
}

fn write_fat_cell(map: &Map, l: &Layout, c: u32, val: u32) {
    let (lba, off) = l.fat_cell(c);
    let mut guard = map.lock().unwrap();
    let sec = guard.entry(lba).or_insert_with(|| vec![0u8; l.ss as usize]);
    sec[off..off + 4].copy_from_slice(&val.to_le_bytes());
}

fn set_bitmap_bit(map: &Map, l: &Layout, c: u32, used: bool) {
    assert!((l.cluster_count as u64).div_ceil(8) <= l.cluster_bytes);
    let bm_lba = l.cluster_lba(l.bitmap_cluster);
    let bit_idx = (c - 2) as usize;
    let mut guard = map.lock().unwrap();
    let sec = guard
        .entry(bm_lba)
        .or_insert_with(|| vec![0u8; l.ss as usize]);
    if used {
        sec[bit_idx / 8] |= 1u8 << (bit_idx % 8);
    } else {
        sec[bit_idx / 8] &= !(1u8 << (bit_idx % 8));
    }
}

/// Mark every currently-free cluster used EXCEPT `leave_free` lowest free
/// clusters, returning the list of those remaining free clusters.
fn leave_only_free_clusters(map: &Map, l: &Layout, leave_free: usize) -> Vec<u32> {
    let already = used_clusters(map, l);
    let mut kept = Vec::new();
    for c in 2..=l.cluster_count + 1 {
        if already.contains(&c) {
            continue;
        }
        if kept.len() < leave_free {
            kept.push(c);
        } else {
            set_bitmap_bit(map, l, c, true);
        }
    }
    assert_eq!(kept.len(), leave_free);
    kept
}

/// Create a 3-cluster (1536 B) NoFatChain contiguous file `/CONTIG.BIN` with
/// distinct bytes (`0x11` in cluster 0, `0x22` in cluster 1, `0x33` in
/// cluster 2), returning `(first_cluster, original_bytes)`.
fn seed_contiguous_file(map: &Map, l: &Layout) -> (u32, Vec<u8>) {
    let cb = l.cluster_bytes as usize;
    assert_eq!(cb, 512);
    let (dev, _ctrl) = FaultDev::new(map, l);
    let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
    let c0 = vol.alloc_cluster().unwrap();
    let c1 = vol.alloc_cluster().unwrap();
    let c2 = vol.alloc_cluster().unwrap();
    assert_eq!(c1, c0 + 1);
    assert_eq!(c2, c0 + 2);
    // Clear FAT cells (don't-care on NoFatChain) so tests catch any accidental
    // FAT-chain walk on a NoFatChain file.
    vol.set_fat_entry(c0, 0).unwrap();
    vol.set_fat_entry(c1, 0).unwrap();
    vol.set_fat_entry(c2, 0).unwrap();
    let mut orig = vec![0x11u8; cb];
    orig.resize(2 * cb, 0x22);
    orig.resize(3 * cb, 0x33);
    vol.write_cluster(c0, &orig[0..cb]).unwrap();
    vol.write_cluster(c1, &orig[cb..2 * cb]).unwrap();
    vol.write_cluster(c2, &orig[2 * cb..3 * cb]).unwrap();
    let set = vol
        .build_file_set("CONTIG.BIN", false, c0, (3 * cb) as u64, (3 * cb) as u64, true)
        .unwrap();
    let root = vol.root_cluster();
    let mut root_len = None;
    vol.dir_append_set(root, false, &mut root_len, &set)
        .unwrap();
    vol.flush().unwrap();
    (c0, orig)
}

fn read_all(fs: &mut ExFatFilesystem, path: &str, expected_len: usize) -> Vec<u8> {
    let h = FileSystem::open(fs, &p(path), OpenFlags::READ).unwrap();
    let mut out = vec![0u8; expected_len];
    let n = fs.read(h, &mut out).unwrap();
    fs.close(h).unwrap();
    out.truncate(n);
    out
}

#[test]
fn cow_contiguous_buffer_refusal_mutates_no_disk_and_validates_first() {
    let (map, l) = fresh_volume(9, 0, 2048); // 512 B clusters
    let cb = l.cluster_bytes as usize;
    let (c0, orig) = seed_contiguous_file(&map, &l);

    let (dev, ctrl) = FaultDev::new(&map, &l);
    let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
    let before = map.lock().unwrap().clone();
    let used_before = used_clusters(&map, &l);
    ctrl.clear_ops();

    // Argument and geometry errors precede buffer reservation.
    assert_eq!(
        vol.cow_prepare_with_reserve(c0, true, orig.len() as u64, 0, b"", |_, _| {
            panic!("empty buf must fail before reserve")
        })
        .unwrap_err(),
        VfsError::OutOfRange
    );
    assert_eq!(
        vol.cow_prepare_with_reserve(c0, true, orig.len() as u64, orig.len() as u64, b"x", |_, _| {
            panic!("past-EOF overwrite must fail before reserve")
        })
        .unwrap_err(),
        VfsError::OutOfRange
    );
    assert_eq!(
        vol.cow_prepare_with_reserve(l.cluster_count + 5, true, cb as u64, 0, b"x", |_, _| {
            panic!("out-of-heap first cluster must fail before reserve")
        })
        .unwrap_err(),
        VfsError::Io
    );

    // Refusal, under-reservation, and non-empty buffer tampering fail closed
    // with exact single-cluster size `cb` (512 B, NOT 3 * 512 = 1536 B) and
    // zero disk I/O.
    assert_eq!(
        vol.cow_prepare_with_reserve(c0, true, orig.len() as u64, 400, &[0xAA; 700], |buf, additional| {
            assert!(buf.is_empty());
            assert_eq!(additional, cb);
            Err(VfsError::AllocationRefused)
        })
        .unwrap_err(),
        VfsError::AllocationRefused
    );
    assert_eq!(
        vol.cow_prepare_with_reserve(c0, true, orig.len() as u64, 400, &[0xAA; 700], |_, _| Ok(()))
            .unwrap_err(),
        VfsError::AllocationRefused
    );
    assert_eq!(
        vol.cow_prepare_with_reserve(c0, true, orig.len() as u64, 400, &[0xAA; 700], |buf, additional| {
            buf.try_reserve_exact(additional)
                .map_err(|_| VfsError::AllocationRefused)?;
            buf.push(0);
            Ok(())
        })
        .unwrap_err(),
        VfsError::AllocationRefused
    );
    assert!(ctrl.read_ops.lock().unwrap().is_empty());
    assert!(ctrl.write_ops.lock().unwrap().is_empty());
    assert_eq!(*map.lock().unwrap(), before);
    assert_eq!(used_clusters(&map, &l), used_before);

    // ExFatFilesystem::write_with_cow_reserve checks Unsupported (growing
    // NoFatChain) before reservation, refuses overwrite with zero disk writes
    // and unchanged handle state, and skips reservation on pure appends.
    let (fs_dev, fs_ctrl) = FaultDev::new(&map, &l);
    let mut fs = ExFatFilesystem::open(Box::new(fs_dev)).unwrap();
    let h = FileSystem::open(&mut fs, &p("/CONTIG.BIN"), OpenFlags::READ_WRITE).unwrap();
    fs.seek(h, SeekFrom::Start(orig.len() as u64)).unwrap();
    assert_eq!(
        fs.write_with_cow_reserve(h, b"grow", |_, _| {
            panic!("NoFatChain growth must fail Unsupported before reserve")
        })
        .unwrap_err(),
        VfsError::Unsupported
    );
    fs.seek(h, SeekFrom::Start(400)).unwrap();
    fs_ctrl.clear_ops();
    assert_eq!(
        fs.write_with_cow_reserve(h, &[0xBB; 300], |buf, additional| {
            assert!(buf.is_empty());
            assert_eq!(additional, cb);
            Err(VfsError::AllocationRefused)
        })
        .unwrap_err(),
        VfsError::AllocationRefused
    );
    assert!(fs_ctrl.write_ops.lock().unwrap().is_empty());
    assert_eq!(*map.lock().unwrap(), before);
    assert_eq!(fs.seek(h, SeekFrom::Current(0)).unwrap(), 400);
    fs.close(h).unwrap();
    assert_eq!(read_all(&mut fs, "/CONTIG.BIN", orig.len()), orig);

    // Pure append on a new chained file does not invoke the COW reserve hook.
    let ah = FileSystem::open(&mut fs, &p("/APPEND.TXT"), OpenFlags::CREATE).unwrap();
    assert_eq!(
        fs.write_with_cow_reserve(ah, b"hello", |_, _| {
            panic!("pure append must not reserve COW scratch")
        })
        .unwrap(),
        5
    );
    fs.close(ah).unwrap();
    assert_eq!(read_all(&mut fs, "/APPEND.TXT", 5), b"hello");
}

#[test]
fn cow_contiguous_mid_allocation_and_io_failures_rollback_all_new_clusters() {
    let cb = 512usize;

    // 1. NoSpace on cluster 2 of 3 rolls back newly allocated clusters 0 and 1.
    {
        let (map, l) = fresh_volume(9, 0, 2048);
        let (c0, orig) = seed_contiguous_file(&map, &l);
        let free2 = leave_only_free_clusters(&map, &l, 2);
        let used_before = used_clusters(&map, &l);

        let (dev, _ctrl) = FaultDev::new(&map, &l);
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        assert_eq!(
            vol.cow_prepare(c0, true, orig.len() as u64, 400, &[0xAA; 700])
                .unwrap_err(),
            VfsError::NoSpace
        );
        assert_eq!(used_clusters(&map, &l), used_before);
        for c in free2 {
            assert_eq!(read_fat_cell(&map, &l, c), 0);
        }
    }

    // 2. Read failure on old cluster 1 (after new cluster 0 was allocated and
    // written) rolls back new cluster 0.
    {
        let (map, l) = fresh_volume(9, 0, 2048);
        let (c0, orig) = seed_contiguous_file(&map, &l);
        let used_before = used_clusters(&map, &l);
        let next_free = (2..=l.cluster_count + 1)
            .find(|c| !used_before.contains(c))
            .unwrap();

        let (dev, ctrl) = FaultDev::new(&map, &l);
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        ctrl.set_fail_read(Some(l.cluster_lba(c0 + 1)));
        assert_eq!(
            vol.cow_prepare(c0, true, orig.len() as u64, 400, &[0xAA; 700])
                .unwrap_err(),
            VfsError::Io
        );
        ctrl.set_fail_read(None);
        assert_eq!(used_clusters(&map, &l), used_before);
        assert_eq!(read_fat_cell(&map, &l, next_free), 0);
    }

    // 3. Write failure on new cluster 1 (after new cluster 0 was allocated and
    // written and new cluster 1 was allocated) rolls back BOTH new clusters.
    {
        let (map, l) = fresh_volume(9, 0, 2048);
        let (c0, orig) = seed_contiguous_file(&map, &l);
        let used_before = used_clusters(&map, &l);
        let free_list: Vec<u32> = (2..=l.cluster_count + 1)
            .filter(|c| !used_before.contains(c))
            .take(2)
            .collect();

        let (dev, ctrl) = FaultDev::new(&map, &l);
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        ctrl.set_fail_write(Some(l.cluster_lba(free_list[1])));
        assert_eq!(
            vol.cow_prepare(c0, true, orig.len() as u64, 400, &[0xAA; 700])
                .unwrap_err(),
            VfsError::Io
        );
        ctrl.set_fail_write(None);
        assert_eq!(used_clusters(&map, &l), used_before);
        for c in free_list {
            assert_eq!(read_fat_cell(&map, &l, c), 0);
        }
    }

    // 4. Fail the link write `FAT[new0] = new1` (3rd write to FAT sector when
    // new0 and new1 share FAT sector 0) and verify rollback frees both new0
    // and new1 with zero leaks.
    {
        let (map, l) = fresh_volume(9, 0, 2048);
        let (c0, orig) = seed_contiguous_file(&map, &l);
        let used_before = used_clusters(&map, &l);
        let free_list: Vec<u32> = (2..=l.cluster_count + 1)
            .filter(|c| !used_before.contains(c))
            .take(2)
            .collect();
        let (fat_lba, _) = l.fat_cell(free_list[0]);
        assert_eq!(l.fat_cell(free_list[1]).0, fat_lba);

        struct NthLbaWriteFail {
            inner: FaultDev,
            target_lba: u64,
            fail_on: usize,
            seen: usize,
        }
        impl BlockDevice for NthLbaWriteFail {
            fn info(&self) -> BlockInfo {
                self.inner.info()
            }
            fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), BlockError> {
                self.inner.read_sector(lba, out)
            }
            fn write_sector(&mut self, lba: u64, data: &[u8]) -> Result<(), BlockError> {
                self.write(lba, data)
            }
            fn read(&mut self, start: u64, buf: &mut [u8]) -> Result<(), BlockError> {
                self.inner.read(start, buf)
            }
            fn write(&mut self, start: u64, buf: &[u8]) -> Result<(), BlockError> {
                let ss = self.inner.ss as usize;
                let count = (buf.len() / ss) as u64;
                if self.target_lba >= start && self.target_lba < start + count {
                    self.seen += 1;
                    if self.seen == self.fail_on {
                        return Err(BlockError::WriteError);
                    }
                }
                self.inner.write(start, buf)
            }
            fn flush(&mut self) -> Result<(), SyncError> {
                self.inner.flush()
            }
        }

        let (base_dev, _ctrl) = FaultDev::new(&map, &l);
        let dev = NthLbaWriteFail {
            inner: base_dev,
            target_lba: fat_lba,
            // Write 1: FAT[new0] = EOC; Write 2: FAT[new1] = EOC;
            // Write 3: FAT[new0] = new1 (link step!).
            fail_on: 3,
            seen: 0,
        };
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        assert_eq!(
            vol.cow_prepare(c0, true, orig.len() as u64, 400, &[0xAA; 700])
                .unwrap_err(),
            VfsError::Io
        );
        assert_eq!(used_clusters(&map, &l), used_before);
        for c in free_list {
            assert_eq!(read_fat_cell(&map, &l, c), 0);
        }

        // 5. Normal overwrite across all 3 clusters succeeds through
        // ExFatFilesystem, clears NoFatChain, frees old contiguous clusters,
        // and leaves zero leaks on remount repair.
        let (fs_dev, _fs_ctrl) = FaultDev::new(&map, &l);
        let mut fs = ExFatFilesystem::open(Box::new(fs_dev)).unwrap();
        let h = FileSystem::open(&mut fs, &p("/CONTIG.BIN"), OpenFlags::READ_WRITE).unwrap();
        fs.seek(h, SeekFrom::Start(400)).unwrap();
        let patch = vec![0xAAu8; 700];
        assert_eq!(fs.write(h, &patch).unwrap(), patch.len());
        fs.close(h).unwrap();

        let mut expected = orig;
        expected[400..1100].copy_from_slice(&patch);
        assert_eq!(read_all(&mut fs, "/CONTIG.BIN", 3 * cb), expected);
        assert_eq!(used_clusters(&map, &l).len(), used_before.len());
        for old_c in c0..c0 + 3 {
            assert!(!used_clusters(&map, &l).contains(&old_c));
            assert_eq!(read_fat_cell(&map, &l, old_c), 0);
        }

        let (vdev, _vctrl) = FaultDev::new(&map, &l);
        let mut check_vol = ExFatVol::open(Box::new(vdev)).unwrap();
        let info = check_vol
            .lookup(check_vol.root_cluster(), false, None, "CONTIG.BIN")
            .unwrap()
            .unwrap();
        assert!(!info.no_chain);
        assert_eq!(check_vol.repair().unwrap(), 0);
    }
}

#[test]
fn cow_chained_buffer_refusal_and_corrupt_chain_precede_allocation() {
    let (map, l) = fresh_volume(9, 0, 2048); // 512 B clusters
    let cb = l.cluster_bytes as usize;
    let mut orig = vec![0x10u8; cb];
    orig.resize(2 * cb, 0x20);
    orig.resize(3 * cb, 0x30);
    orig.resize(4 * cb, 0x40);

    let (fs_dev, fs_ctrl) = FaultDev::new(&map, &l);
    let mut fs = ExFatFilesystem::open(Box::new(fs_dev)).unwrap();
    let h = FileSystem::open(&mut fs, &p("/CHAIN.BIN"), OpenFlags::CREATE).unwrap();
    assert_eq!(fs.write(h, &orig).unwrap(), orig.len());
    fs.close(h).unwrap();

    let before = map.lock().unwrap().clone();
    let used_before = used_clusters(&map, &l);

    // 1. ExFatFilesystem::write_with_cow_reserve refusal at head overwrite,
    // mid-file multi-cluster overwrite, AND overwrite+grow (proving reserve
    // fails BEFORE grow_stream allocates any tail cluster!).
    let h = FileSystem::open(&mut fs, &p("/CHAIN.BIN"), OpenFlags::READ_WRITE).unwrap();
    for (pos, len) in [(0u64, 100usize), (600, 900), (1800, 600)] {
        fs.seek(h, SeekFrom::Start(pos)).unwrap();
        fs_ctrl.clear_ops();
        assert_eq!(
            fs.write_with_cow_reserve(h, &vec![0xEE; len], |buf, additional| {
                assert!(buf.is_empty());
                assert_eq!(additional, cb);
                Err(VfsError::AllocationRefused)
            })
            .unwrap_err(),
            VfsError::AllocationRefused
        );
        assert!(fs_ctrl.write_ops.lock().unwrap().is_empty());
        assert_eq!(*map.lock().unwrap(), before);
        assert_eq!(used_clusters(&map, &l), used_before);
        assert_eq!(fs.seek(h, SeekFrom::Current(0)).unwrap(), pos);

        // Under-reservation also fails cleanly with zero writes.
        assert_eq!(
            fs.write_with_cow_reserve(h, &vec![0xEE; len], |_, _| Ok(()))
                .unwrap_err(),
            VfsError::AllocationRefused
        );
        assert!(fs_ctrl.write_ops.lock().unwrap().is_empty());
        assert_eq!(*map.lock().unwrap(), before);
    }
    fs.close(h).unwrap();
    assert_eq!(read_all(&mut fs, "/CHAIN.BIN", orig.len()), orig);

    // 2. Corrupt mid-chain link (FAT_BAD) fails during pre-validation BEFORE
    // allocating any cluster.
    let (vdev, _vctrl) = FaultDev::new(&map, &l);
    let mut vol = ExFatVol::open(Box::new(vdev)).unwrap();
    let info = vol
        .lookup(vol.root_cluster(), false, None, "CHAIN.BIN")
        .unwrap()
        .unwrap();
    let c0 = info.first_cluster;
    let c1 = read_fat_cell(&map, &l, c0);
    write_fat_cell(&map, &l, c1, FAT_BAD);
    let corrupt_before = map.lock().unwrap().clone();
    // Reopen vol so its 1-sector FAT cache reloads the corrupted FAT sector.
    let (vdev2, vctrl2) = FaultDev::new(&map, &l);
    let mut vol2 = ExFatVol::open(Box::new(vdev2)).unwrap();
    vctrl2.clear_ops();
    assert_eq!(
        vol2.cow_prepare(c0, false, orig.len() as u64, 600, &[0xAA; 900])
            .unwrap_err(),
        VfsError::Io
    );
    assert!(vctrl2.write_ops.lock().unwrap().is_empty());
    assert_eq!(*map.lock().unwrap(), corrupt_before);
}

#[test]
fn cow_chained_mid_failures_rollback_without_touching_live_successor() {
    let cb = 512usize;
    let mut orig = vec![0x10u8; cb];
    orig.resize(2 * cb, 0x20);
    orig.resize(3 * cb, 0x30);
    orig.resize(4 * cb, 0x40);

    let make_chained = || -> (Map, Layout, [u32; 4]) {
        let (map, l) = fresh_volume(9, 0, 2048);
        let (fs_dev, _ctrl) = FaultDev::new(&map, &l);
        let mut fs = ExFatFilesystem::open(Box::new(fs_dev)).unwrap();
        let h = FileSystem::open(&mut fs, &p("/CHAIN.BIN"), OpenFlags::CREATE).unwrap();
        assert_eq!(fs.write(h, &orig).unwrap(), orig.len());
        fs.close(h).unwrap();
        let (vdev, _vctrl) = FaultDev::new(&map, &l);
        let mut vol = ExFatVol::open(Box::new(vdev)).unwrap();
        let info = vol
            .lookup(vol.root_cluster(), false, None, "CHAIN.BIN")
            .unwrap()
            .unwrap();
        let c0 = info.first_cluster;
        let c1 = read_fat_cell(&map, &l, c0);
        let c2 = read_fat_cell(&map, &l, c1);
        let c3 = read_fat_cell(&map, &l, c2);
        assert_eq!(read_fat_cell(&map, &l, c3), FAT_EOC);
        (map, l, [c0, c1, c2, c3])
    };

    // Overwrite spans middle clusters C1 and C2 (pos = 512..1536), keeping C0
    // (pred) and C3 (old_succ) live.
    let patch = vec![0x77u8; 2 * cb];

    // 1. NoSpace on 2nd replacement cluster rolls back 1st replacement cluster.
    {
        let (map, l, chain) = make_chained();
        let free1 = leave_only_free_clusters(&map, &l, 1);
        let used_before = used_clusters(&map, &l);

        let (dev, _ctrl) = FaultDev::new(&map, &l);
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        assert_eq!(
            vol.cow_prepare(chain[0], false, orig.len() as u64, cb as u64, &patch)
                .unwrap_err(),
            VfsError::NoSpace
        );
        assert_eq!(used_clusters(&map, &l), used_before);
        assert_eq!(read_fat_cell(&map, &l, free1[0]), 0);
        assert_eq!(read_fat_cell(&map, &l, chain[0]), chain[1]);
        assert_eq!(read_fat_cell(&map, &l, chain[3]), FAT_EOC);
    }

    // 2. Write failure on 2nd replacement data cluster rolls back both new
    // clusters cleanly.
    {
        let (map, l, chain) = make_chained();
        let used_before = used_clusters(&map, &l);
        let free2: Vec<u32> = (2..=l.cluster_count + 1)
            .filter(|c| !used_before.contains(c))
            .take(2)
            .collect();

        let (dev, ctrl) = FaultDev::new(&map, &l);
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        ctrl.set_fail_write(Some(l.cluster_lba(free2[1])));
        assert_eq!(
            vol.cow_prepare(chain[0], false, orig.len() as u64, cb as u64, &patch)
                .unwrap_err(),
            VfsError::Io
        );
        ctrl.set_fail_write(None);
        assert_eq!(used_clusters(&map, &l), used_before);
        for c in free2 {
            assert_eq!(read_fat_cell(&map, &l, c), 0);
        }
    }

    // 3. Fail `set_fat_entry(new1, old_succ)` (FAT write #4, provably BEFORE
    // the predecessor switch): only new0 and new1 are rolled back, leaving
    // live successor C3 allocated with FAT[C3] == FAT_EOC and untouched bytes.
    // 4. Fail `set_fat_entry(pred, new0)` (FAT write #5, AT the publishing
    // switch): conservatively retain new0 and new1 as allocated leaks (never
    // freeing on an ambiguous publishing write), keep C0->C1->C2->C3 intact,
    // and confirm mount-time repair reclaims new0 and new1 cleanly.
    struct NthFatWriteFail {
        inner: FaultDev,
        fat_lba: u64,
        fail_on: usize,
        seen: usize,
    }
    impl BlockDevice for NthFatWriteFail {
        fn info(&self) -> BlockInfo {
            self.inner.info()
        }
        fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), BlockError> {
            self.inner.read_sector(lba, out)
        }
        fn write_sector(&mut self, lba: u64, data: &[u8]) -> Result<(), BlockError> {
            self.write(lba, data)
        }
        fn read(&mut self, start: u64, buf: &mut [u8]) -> Result<(), BlockError> {
            self.inner.read(start, buf)
        }
        fn write(&mut self, start: u64, buf: &[u8]) -> Result<(), BlockError> {
            let ss = self.inner.ss as usize;
            let count = (buf.len() / ss) as u64;
            if self.fat_lba >= start && self.fat_lba < start + count {
                self.seen += 1;
                if self.seen == self.fail_on {
                    return Err(BlockError::WriteError);
                }
            }
            self.inner.write(start, buf)
        }
        fn flush(&mut self) -> Result<(), SyncError> {
            self.inner.flush()
        }
    }

    // FAT writes during 2-cluster mid-file COW (all clusters < 128 share FAT
    // sector 0):
    //   1: FAT[new0] = EOC
    //   2: FAT[new1] = EOC
    //   3: FAT[new0] = new1
    //   4: FAT[new1] = old_succ (C3)
    //   5: FAT[pred (C0)] = new0 (the publishing switch!)
    for fail_on in [4usize, 5usize] {
        let (map, l, chain) = make_chained();
        let used_before = used_clusters(&map, &l);
        let free2: Vec<u32> = (2..=l.cluster_count + 1)
            .filter(|c| !used_before.contains(c))
            .take(2)
            .collect();
        let (fat_lba, _) = l.fat_cell(chain[0]);
        assert_eq!(l.fat_cell(free2[0]).0, fat_lba);
        assert_eq!(l.fat_cell(free2[1]).0, fat_lba);

        let (base_dev, _ctrl) = FaultDev::new(&map, &l);
        let dev = NthFatWriteFail {
            inner: base_dev,
            fat_lba,
            fail_on,
            seen: 0,
        };
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        assert_eq!(
            vol.cow_prepare(chain[0], false, orig.len() as u64, cb as u64, &patch)
                .unwrap_err(),
            VfsError::Io
        );
        if fail_on == 4 {
            assert_eq!(used_clusters(&map, &l), used_before);
            for &c in &free2 {
                assert_eq!(read_fat_cell(&map, &l, c), 0);
            }
        } else {
            // Publishing-write failure is ambiguous: keep new0 and new1
            // allocated until repair reclaims them.
            let used_after = used_clusters(&map, &l);
            for &c in &free2 {
                assert!(used_after.contains(&c));
            }
            assert_eq!(read_fat_cell(&map, &l, free2[0]), free2[1]);
            assert_eq!(read_fat_cell(&map, &l, free2[1]), chain[3]);
        }
        // Live successor C3 and original chain C0 -> C1 -> C2 -> C3 -> EOC
        // must be 100% intact!
        assert!(used_clusters(&map, &l).contains(&chain[3]));
        assert_eq!(read_fat_cell(&map, &l, chain[0]), chain[1]);
        assert_eq!(read_fat_cell(&map, &l, chain[1]), chain[2]);
        assert_eq!(read_fat_cell(&map, &l, chain[2]), chain[3]);
        assert_eq!(read_fat_cell(&map, &l, chain[3]), FAT_EOC);
        let (fs_dev, _fs_ctrl) = FaultDev::new(&map, &l);
        let mut fs = ExFatFilesystem::open(Box::new(fs_dev)).unwrap();
        assert_eq!(read_all(&mut fs, "/CHAIN.BIN", orig.len()), orig);
        // After mount-time repair, zero leaks remain in both cases.
        assert_eq!(used_clusters(&map, &l), used_before);
        for &c in &free2 {
            assert_eq!(read_fat_cell(&map, &l, c), 0);
        }
    }

    // 5. Normal mid-file COW succeeds, frees only C1 and C2, preserves C0 and
    // C3, and passes remount repair with zero leaks.
    {
        let (map, l, chain) = make_chained();
        let used_before = used_clusters(&map, &l);
        let (dev, _ctrl) = FaultDev::new(&map, &l);
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        let prepared = vol
            .cow_prepare(chain[0], false, orig.len() as u64, cb as u64, &patch)
            .unwrap();
        assert_eq!(prepared.new_first, chain[0]);
        assert!(!prepared.entry_switch);
        assert_eq!(prepared.new_count, 2);
        assert_eq!(
            prepared.old,
            CowOldRun::Chained {
                first: chain[1],
                count: 2
            }
        );
        vol.free_cow_old(prepared.old).unwrap();
        vol.flush().unwrap();

        let used_after = used_clusters(&map, &l);
        assert_eq!(used_after.len(), used_before.len());
        assert!(used_after.contains(&chain[0]));
        assert!(!used_after.contains(&chain[1]));
        assert!(!used_after.contains(&chain[2]));
        assert!(used_after.contains(&chain[3]));
        assert_eq!(read_fat_cell(&map, &l, chain[3]), FAT_EOC);
        assert_eq!(vol.repair().unwrap(), 0);

        let mut expected = orig;
        expected[cb..3 * cb].copy_from_slice(&patch);
        let (fs_dev, _fs_ctrl) = FaultDev::new(&map, &l);
        let mut fs = ExFatFilesystem::open(Box::new(fs_dev)).unwrap();
        assert_eq!(read_all(&mut fs, "/CHAIN.BIN", expected.len()), expected);
    }
}

#[test]
fn cow_write_rolls_back_growth_and_unpublished_entry_switch_failures() {
    let cb = 512usize;

    // 1. Overwrite + grow where grow_stream claims the single free cluster and
    // cow_prepare then hits NoSpace: write rolls back the grown tail and
    // restores FAT[old_tail] = FAT_EOC so a later retry succeeds once space
    // is freed.
    {
        let (map, l) = fresh_volume(9, 0, 2048);
        let (fs_dev, _ctrl) = FaultDev::new(&map, &l);
        let mut fs = ExFatFilesystem::open(Box::new(fs_dev)).unwrap();
        let h1 = FileSystem::open(&mut fs, &p("/ONE.BIN"), OpenFlags::CREATE).unwrap();
        let orig = vec![0x33u8; cb];
        assert_eq!(fs.write(h1, &orig).unwrap(), cb);
        fs.close(h1).unwrap();
        // Second 1-cluster file we can later delete to free a cluster.
        let h2 = FileSystem::open(&mut fs, &p("/SPARE.BIN"), OpenFlags::CREATE).unwrap();
        assert_eq!(fs.write(h2, &[0x44u8; 512]).unwrap(), cb);
        fs.close(h2).unwrap();
        drop(fs);

        // Claim every remaining free cluster EXCEPT the lowest one via a real
        // live NoFatChain file `/FILLER.BIN` so ExFatFilesystem::open's
        // mount-time repair keeps them live and leaves exactly 1 free cluster.
        let (vdev, _vctrl) = FaultDev::new(&map, &l);
        let mut vol = ExFatVol::open(Box::new(vdev)).unwrap();
        let root = vol.root_cluster();
        let orig_first = vol
            .lookup(root, false, None, "ONE.BIN")
            .unwrap()
            .unwrap()
            .first_cluster;
        let used_now = used_clusters(&map, &l);
        let only_free = (2..=l.cluster_count + 1)
            .find(|c| !used_now.contains(c))
            .unwrap();
        let filler_first = only_free + 1;
        let top = l.cluster_count + 1;
        assert!(filler_first <= top);
        let filler_count = (top - filler_first + 1) as u64;
        for c in filler_first..=top {
            assert!(!used_now.contains(&c));
            set_bitmap_bit(&map, &l, c, true);
        }
        let filler_len = filler_count * cb as u64;
        let filler_set = vol
            .build_file_set("FILLER.BIN", false, filler_first, filler_len, filler_len, true)
            .unwrap();
        let mut root_len = None;
        vol.dir_append_set(root, false, &mut root_len, &filler_set)
            .unwrap();
        vol.flush().unwrap();
        drop(vol);

        let used_before = used_clusters(&map, &l);
        assert_eq!(used_before.len(), l.cluster_count as usize - 1);
        assert!(!used_before.contains(&only_free));

        let (fs_dev2, _ctrl2) = FaultDev::new(&map, &l);
        let mut fs2 = ExFatFilesystem::open(Box::new(fs_dev2)).unwrap();
        assert_eq!(used_clusters(&map, &l), used_before);

        let h = FileSystem::open(&mut fs2, &p("/ONE.BIN"), OpenFlags::READ_WRITE).unwrap();
        let big = vec![0x99u8; cb + 100];
        assert_eq!(fs2.write(h, &big).unwrap_err(), VfsError::NoSpace);
        assert_eq!(used_clusters(&map, &l), used_before);
        assert_eq!(read_fat_cell(&map, &l, only_free), 0);
        assert_eq!(read_fat_cell(&map, &l, orig_first), FAT_EOC);
        assert_eq!(fs2.seek(h, SeekFrom::Current(0)).unwrap(), 0);
        assert_eq!(read_all(&mut fs2, "/ONE.BIN", cb), orig);

        // Free SPARE.BIN (now 2 free clusters exist) and retry the same write.
        fs2.remove(&p("/SPARE.BIN")).unwrap();
        assert_eq!(fs2.write(h, &big).unwrap(), big.len());
        fs2.close(h).unwrap();
        assert_eq!(read_all(&mut fs2, "/ONE.BIN", big.len()), big);

        let (vdev_end, _vctrl_end) = FaultDev::new(&map, &l);
        let mut check_vol = ExFatVol::open(Box::new(vdev_end)).unwrap();
        assert_eq!(check_vol.repair().unwrap(), 0);
    }

    // 2. Provably unpublished entry-switch failure (read error on root during
    // `dir_find_set`, before any directory write is attempted) rolls back all
    // newly allocated COW clusters for BOTH chained and NoFatChain files,
    // leaving zero leaks and allowing a clean retry once the fault clears.
    for contiguous in [false, true] {
        let (map, l) = fresh_volume(9, 0, 2048);
        let (orig, name) = if contiguous {
            let (_c0, bytes) = seed_contiguous_file(&map, &l);
            (bytes, "/CONTIG.BIN")
        } else {
            let (fs_dev, _ctrl) = FaultDev::new(&map, &l);
            let mut fs = ExFatFilesystem::open(Box::new(fs_dev)).unwrap();
            let h = FileSystem::open(&mut fs, &p("/CHAIN2.BIN"), OpenFlags::CREATE).unwrap();
            let bytes = vec![0x55u8; 2 * cb];
            assert_eq!(fs.write(h, &bytes).unwrap(), bytes.len());
            fs.close(h).unwrap();
            (bytes, "/CHAIN2.BIN")
        };

        let used_before = used_clusters(&map, &l);
        let root_lba = l.cluster_lba(l.root_cluster);
        let (dev, ctrl) = FaultDev::new(&map, &l);
        let mut fs = ExFatFilesystem::open(Box::new(dev)).unwrap();
        let h = FileSystem::open(&mut fs, &p(name), OpenFlags::READ_WRITE).unwrap();

        // Fail the directory read in `dir_find_set` before any publishing
        // directory write is attempted.
        ctrl.set_fail_read(Some(root_lba));
        let patch = vec![0xCCu8; orig.len()];
        assert_eq!(fs.write(h, &patch).unwrap_err(), VfsError::Io);
        ctrl.set_fail_read(None);
        assert_eq!(used_clusters(&map, &l), used_before);
        assert_eq!(fs.seek(h, SeekFrom::Current(0)).unwrap(), 0);
        assert_eq!(read_all(&mut fs, name, orig.len()), orig);

        // An ambiguous write failure on the single-sector `dir_update_stream`
        // conservatively keeps the new clusters allocated until repair
        // reclaims them, without corrupting the file.
        ctrl.set_fail_write_once(Some(root_lba));
        assert_eq!(fs.write(h, &patch).unwrap_err(), VfsError::Io);
        assert!(used_clusters(&map, &l).len() > used_before.len());
        assert_eq!(read_all(&mut fs, name, orig.len()), orig);
        drop(fs);
        {
            let (rdev, _rctrl) = FaultDev::new(&map, &l);
            let mut rvol = ExFatVol::open(Box::new(rdev)).unwrap();
            assert!(rvol.repair().unwrap() >= (orig.len() / cb) as u64);
            assert_eq!(used_clusters(&map, &l), used_before);
        }

        // Retry with fault cleared succeeds with zero leaks on remount repair.
        let (dev2, _ctrl2) = FaultDev::new(&map, &l);
        let mut fs2 = ExFatFilesystem::open(Box::new(dev2)).unwrap();
        let h2 = FileSystem::open(&mut fs2, &p(name), OpenFlags::READ_WRITE).unwrap();
        assert_eq!(fs2.write(h2, &patch).unwrap(), patch.len());
        fs2.close(h2).unwrap();
        assert_eq!(read_all(&mut fs2, name, patch.len()), patch);
        assert_eq!(used_clusters(&map, &l).len(), used_before.len());

        let (vdev, _vctrl) = FaultDev::new(&map, &l);
        let mut check_vol = ExFatVol::open(Box::new(vdev)).unwrap();
        assert_eq!(check_vol.repair().unwrap(), 0);
    }
}

fn boot_checksum_11(region: &[u8]) -> u32 {
    let mut c: u32 = 0;
    for (i, &b) in region.iter().enumerate() {
        if i == 106 || i == 107 || i == 112 {
            continue;
        }
        c = ((c & 1 != 0) as u32)
            .wrapping_mul(0x8000_0000)
            .wrapping_add(c >> 1)
            .wrapping_add(b as u32);
    }
    c
}

/// Build a spec-valid 2-FAT exFAT volume (`NumberOfFats = 2`, `ActiveFat = 0`)
/// by expanding the formatter's 1-FAT image with a second FAT mirror copy and
/// shifting the cluster heap by `fat_length` sectors.
fn fresh_two_fat_volume(bps_shift: u8, spc_shift: u8, cluster_count: u32) -> (Map, Layout) {
    let (map1, l1) = fresh_volume(bps_shift, spc_shift, cluster_count);
    let ss = l1.ss as usize;
    let heap2 = l1.fat_offset + 2 * l1.fat_length;
    let l2 = Layout {
        heap: heap2,
        volume_length: heap2 + l1.cluster_count as u64 * l1.spc,
        ..l1
    };
    let map2: Map = Arc::new(Mutex::new(BTreeMap::new()));
    {
        let src = map1.lock().unwrap();
        let mut dst = map2.lock().unwrap();

        // Rebuild boot region (11 sectors + sector 11 checksum) for main 0..12
        // and backup 12..24 with NumberOfFats = 2, updated heap & length.
        let mut region = vec![0u8; 11 * ss];
        for s in 0..11u64 {
            if let Some(sec) = src.get(&s) {
                region[s as usize * ss..(s as usize + 1) * ss].copy_from_slice(sec);
            }
        }
        region[72..80].copy_from_slice(&l2.volume_length.to_le_bytes());
        region[88..92].copy_from_slice(&(l2.heap as u32).to_le_bytes());
        region[110] = 2; // NumberOfFats = 2
        let ck = boot_checksum_11(&region);
        let mut ck_sec = vec![0u8; ss];
        for i in 0..ss / 4 {
            ck_sec[4 * i..4 * i + 4].copy_from_slice(&ck.to_le_bytes());
        }
        for base in [0u64, 12] {
            for s in 0..11u64 {
                dst.insert(
                    base + s,
                    region[s as usize * ss..(s as usize + 1) * ss].to_vec(),
                );
            }
            dst.insert(base + 11, ck_sec.clone());
        }

        // Duplicate FAT 0 into FAT 1 (mirror copy).
        for s in 0..l1.fat_length {
            if let Some(sec) = src.get(&(l1.fat_offset + s)) {
                dst.insert(l2.fat_offset + s, sec.clone());
                dst.insert(l2.fat_offset + l2.fat_length + s, sec.clone());
            }
        }

        // Shift every cluster-heap sector by `l2.heap - l1.heap`.
        for (&lba, sec) in src.iter() {
            if lba >= l1.heap {
                dst.insert(lba - l1.heap + l2.heap, sec.clone());
            }
        }
    }
    (map2, l2)
}

fn read_fat_cell_copy(map: &Map, l: &Layout, copy: u64, c: u32) -> u32 {
    let cell = c as usize * 4;
    let ss = l.ss as usize;
    let lba = l.fat_offset + copy * l.fat_length + (cell / ss) as u64;
    let off = cell % ss;
    let guard = map.lock().unwrap();
    match guard.get(&lba) {
        Some(sec) => u32::from_le_bytes(sec[off..off + 4].try_into().unwrap()),
        None => 0,
    }
}

#[test]
fn cow_two_fat_mirror_fault_at_switch_keeps_published_chain_intact() {
    let cb = 512usize;

    struct NthLbaFailOnce {
        inner: FaultDev,
        target_lba: u64,
        fail_on: usize,
        seen: usize,
    }
    impl BlockDevice for NthLbaFailOnce {
        fn info(&self) -> BlockInfo {
            self.inner.info()
        }
        fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), BlockError> {
            self.inner.read_sector(lba, out)
        }
        fn write_sector(&mut self, lba: u64, data: &[u8]) -> Result<(), BlockError> {
            self.write(lba, data)
        }
        fn read(&mut self, start: u64, buf: &mut [u8]) -> Result<(), BlockError> {
            self.inner.read(start, buf)
        }
        fn write(&mut self, start: u64, buf: &[u8]) -> Result<(), BlockError> {
            let ss = self.inner.ss as usize;
            let count = (buf.len() / ss) as u64;
            if self.target_lba >= start && self.target_lba < start + count {
                self.seen += 1;
                if self.seen == self.fail_on {
                    return Err(BlockError::WriteError);
                }
            }
            self.inner.write(start, buf)
        }
        fn flush(&mut self) -> Result<(), SyncError> {
            self.inner.flush()
        }
    }

    // 1. Mid-file COW on a 2-FAT volume: fail the 2nd FAT mirror write at the
    // predecessor switch AFTER primary FAT 0 already linked `C0 -> new0`.
    // Subsequent writes succeed, so any rollback would have cleared `new0` and
    // `new1` while FAT 0 already points to them. Verify `new0`/`new1` stay
    // allocated and the remounted volume serves the new chain cleanly.
    {
        let (map, l) = fresh_two_fat_volume(9, 0, 2048);
        let mut orig = vec![0x10u8; cb];
        orig.resize(2 * cb, 0x20);
        orig.resize(3 * cb, 0x30);
        orig.resize(4 * cb, 0x40);
        {
            let (dev, _ctrl) = FaultDev::new(&map, &l);
            let mut fs = ExFatFilesystem::open(Box::new(dev)).unwrap();
            let h = FileSystem::open(&mut fs, &p("/MIRROR.BIN"), OpenFlags::CREATE).unwrap();
            assert_eq!(fs.write(h, &orig).unwrap(), orig.len());
            fs.close(h).unwrap();
        }
        let c0 = {
            let (vdev, _vctrl) = FaultDev::new(&map, &l);
            let mut vol = ExFatVol::open(Box::new(vdev)).unwrap();
            vol.lookup(vol.root_cluster(), false, None, "MIRROR.BIN")
                .unwrap()
                .unwrap()
                .first_cluster
        };
        let c1 = read_fat_cell_copy(&map, &l, 0, c0);
        let c2 = read_fat_cell_copy(&map, &l, 0, c1);
        let c3 = read_fat_cell_copy(&map, &l, 0, c2);
        assert_eq!(read_fat_cell_copy(&map, &l, 0, c3), FAT_EOC);
        assert_eq!(read_fat_cell_copy(&map, &l, 1, c0), c1);

        let used_before = used_clusters(&map, &l);
        let free2: Vec<u32> = (2..=l.cluster_count + 1)
            .filter(|c| !used_before.contains(c))
            .take(2)
            .collect();
        let fat0_lba = l.fat_offset;
        let fat1_lba = l.fat_offset + l.fat_length;
        assert_eq!(l.fat_cell(c0).0, fat0_lba);
        assert_eq!(l.fat_cell(free2[0]).0, fat0_lba);
        assert_eq!(l.fat_cell(free2[1]).0, fat0_lba);

        let (base_dev, _ctrl) = FaultDev::new(&map, &l);
        // FAT 1 writes during 2-cluster mid-file COW:
        //   1: FAT1[new0]=EOC, 2: FAT1[new1]=EOC, 3: FAT1[new0]=new1,
        //   4: FAT1[new1]=C3, 5: FAT1[C0]=new0 (after FAT0[C0]=new0 landed!).
        let dev = NthLbaFailOnce {
            inner: base_dev,
            target_lba: fat1_lba,
            fail_on: 5,
            seen: 0,
        };
        let patch = vec![0x77u8; 2 * cb];
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        assert_eq!(
            vol.cow_prepare(c0, false, orig.len() as u64, cb as u64, &patch)
                .unwrap_err(),
            VfsError::Io
        );
        drop(vol);

        // Primary FAT 0 already points to new0 -> new1 -> C3; mirror FAT 1
        // failed at the switch; new0 and new1 MUST remain allocated!
        assert_eq!(read_fat_cell_copy(&map, &l, 0, c0), free2[0]);
        assert_eq!(read_fat_cell_copy(&map, &l, 1, c0), c1);
        assert_eq!(read_fat_cell_copy(&map, &l, 0, free2[0]), free2[1]);
        assert_eq!(read_fat_cell_copy(&map, &l, 0, free2[1]), c3);
        let used_after = used_clusters(&map, &l);
        assert!(used_after.contains(&free2[0]));
        assert!(used_after.contains(&free2[1]));
        assert!(used_after.contains(&c3));

        // Remount + repair preserves the live new chain and reclaims old C1/C2.
        let mut expected = orig;
        expected[cb..3 * cb].copy_from_slice(&patch);
        let (fs_dev, _fs_ctrl) = FaultDev::new(&map, &l);
        let mut fs = ExFatFilesystem::open(Box::new(fs_dev)).unwrap();
        assert_eq!(read_all(&mut fs, "/MIRROR.BIN", expected.len()), expected);
        let used_repaired = used_clusters(&map, &l);
        assert!(used_repaired.contains(&free2[0]));
        assert!(used_repaired.contains(&free2[1]));
        assert!(!used_repaired.contains(&c1));
        assert!(!used_repaired.contains(&c2));
        let (vdev2, _vctrl2) = FaultDev::new(&map, &l);
        let mut check_vol = ExFatVol::open(Box::new(vdev2)).unwrap();
        assert_eq!(check_vol.repair().unwrap(), 0);
    }

    // 2. Overwrite + grow mid-file COW on a 2-FAT volume: `grow_stream` links
    // `C1 -> C_added`, then COW of `C1` links `new0 -> C_added` and faults on
    // `FAT1[C0] = new0` after `FAT0[C0] = new0` lands. Neither `new0` nor
    // `C_added` may be freed by rollback.
    {
        let (map, l) = fresh_two_fat_volume(9, 0, 2048);
        let mut orig = vec![0x10u8; cb];
        orig.resize(2 * cb, 0x20);
        {
            let (dev, _ctrl) = FaultDev::new(&map, &l);
            let mut fs = ExFatFilesystem::open(Box::new(dev)).unwrap();
            let h = FileSystem::open(&mut fs, &p("/GROW2F.BIN"), OpenFlags::CREATE).unwrap();
            assert_eq!(fs.write(h, &orig).unwrap(), orig.len());
            fs.close(h).unwrap();
        }
        let c0 = {
            let (vdev, _vctrl) = FaultDev::new(&map, &l);
            let mut vol = ExFatVol::open(Box::new(vdev)).unwrap();
            vol.lookup(vol.root_cluster(), false, None, "GROW2F.BIN")
                .unwrap()
                .unwrap()
                .first_cluster
        };
        let used_before = used_clusters(&map, &l);
        let free2: Vec<u32> = (2..=l.cluster_count + 1)
            .filter(|c| !used_before.contains(c))
            .take(2)
            .collect();
        let c_added = free2[0];
        let new0 = free2[1];
        let fat1_lba = l.fat_offset + l.fat_length;
        assert_eq!(l.fat_cell(c0).0, l.fat_offset);
        assert_eq!(l.fat_cell(c_added).0, l.fat_offset);
        assert_eq!(l.fat_cell(new0).0, l.fat_offset);

        let (base_dev, _ctrl) = FaultDev::new(&map, &l);
        // FAT 1 writes during overwrite+grow (`pos = 512, len = 1024`):
        //   1: FAT1[c_added]=EOC, 2: FAT1[c1]=c_added, 3: FAT1[new0]=EOC,
        //   4: FAT1[new0]=c_added, 5: FAT1[c0]=new0 (after FAT0[c0]=new0!).
        let dev = NthLbaFailOnce {
            inner: base_dev,
            target_lba: fat1_lba,
            fail_on: 5,
            seen: 0,
        };
        let mut fs = ExFatFilesystem::open(Box::new(dev)).unwrap();
        let h = FileSystem::open(&mut fs, &p("/GROW2F.BIN"), OpenFlags::READ_WRITE).unwrap();
        fs.seek(h, SeekFrom::Start(cb as u64)).unwrap();
        assert_eq!(fs.write(h, &vec![0x88u8; 2 * cb]).unwrap_err(), VfsError::Io);
        drop(fs);

        assert_eq!(read_fat_cell_copy(&map, &l, 0, c0), new0);
        assert_eq!(read_fat_cell_copy(&map, &l, 0, new0), c_added);
        assert_eq!(read_fat_cell_copy(&map, &l, 0, c_added), FAT_EOC);
        let used_after = used_clusters(&map, &l);
        assert!(used_after.contains(&new0));
        assert!(used_after.contains(&c_added));

        // Remount + repair succeeds cleanly with intact chain and file data.
        let mut expected = vec![0x10u8; cb];
        expected.resize(2 * cb, 0x88);
        let (fs_dev2, _fs_ctrl2) = FaultDev::new(&map, &l);
        let mut fs2 = ExFatFilesystem::open(Box::new(fs_dev2)).unwrap();
        assert_eq!(read_all(&mut fs2, "/GROW2F.BIN", expected.len()), expected);
        let (vdev2, _vctrl2) = FaultDev::new(&map, &l);
        let mut check_vol = ExFatVol::open(Box::new(vdev2)).unwrap();
        assert_eq!(check_vol.repair().unwrap(), 0);
    }
}

#[test]
fn cow_partial_multisector_dir_append_fault_keeps_published_chain_intact() {
    // 512 B sectors, 4096 B clusters (8 sectors per root cluster).
    let (map, l) = fresh_volume(9, 3, 256);
    let cb = l.cluster_bytes as usize;
    assert_eq!(cb, 4096);
    let root_lba = l.cluster_lba(l.root_cluster);
    let orig = vec![0x33u8; cb];
    let orig_c;

    // Seed root so `/S.TXT` (96 B) starts at offset 480 (straddling sector 0
    // and sector 1 -> triggers straddle arm of `commit_stream_switch`) and
    // `end_off` sits at offset 928 (`928 + 96 == 1024`, exact sector 1/2
    // boundary). Appending the 128 B tail (96 B entry set + 32 B ET_END) then
    // writes the complete checksum-valid new entry set to `root_lba + 1` and
    // the ET_END marker to `root_lba + 2`.
    {
        let (dev, _ctrl) = FaultDev::new(&map, &l);
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        let root = vol.root_cluster();
        let mut dl: Option<u64> = None;

        // 64 (bitmap+upcase) + 3*96 + 1*128 = 480.
        let pre_pad = ["P0", "P1", "P2", "PADDING-PAD-1234"];
        for name in pre_pad {
            let set = vol.build_file_set(name, false, 0, 0, 0, false).unwrap();
            vol.dir_append_set(root, false, &mut dl, &set).unwrap();
        }
        for name in pre_pad {
            vol.dir_remove_set(root, false, dl, name).unwrap();
        }

        orig_c = vol.alloc_cluster().unwrap();
        vol.write_cluster(orig_c, &orig).unwrap();
        let s_set = vol
            .build_file_set("S.TXT", false, orig_c, cb as u64, cb as u64, false)
            .unwrap();
        assert_eq!(s_set.len(), 96);
        let s_off = vol.dir_append_set(root, false, &mut dl, &s_set).unwrap();
        assert_eq!(s_off, 480);

        // 576 + 1*96 + 2*128 = 928 (`928 + 96 == 1024`, sector 1/2 boundary).
        let post_pad = ["Q0", "Q-PAD-LONG-00001", "Q-PAD-LONG-00002"];
        for name in post_pad {
            let set = vol.build_file_set(name, false, 0, 0, 0, false).unwrap();
            vol.dir_append_set(root, false, &mut dl, &set).unwrap();
        }
        for name in post_pad {
            vol.dir_remove_set(root, false, dl, name).unwrap();
        }
        vol.flush().unwrap();
    }

    let used_before = used_clusters(&map, &l);
    let new_c = (2..=l.cluster_count + 1)
        .find(|c| !used_before.contains(c))
        .unwrap();

    let (dev, ctrl) = FaultDev::new(&map, &l);
    let mut fs = ExFatFilesystem::open(Box::new(dev)).unwrap();
    let h = FileSystem::open(&mut fs, &p("/S.TXT"), OpenFlags::READ_WRITE).unwrap();

    // Refuse ONLY `root_lba + 2` (the second sector of the multi-sector
    // append, holding the 32 B ET_END) once; `root_lba + 1` (holding the
    // complete 96 B replacement entry set) lands first, and every subsequent
    // write succeeds so any rollback would have freed `new_c`!
    ctrl.set_fail_write_once(Some(root_lba + 2));
    let patch = vec![0xDDu8; cb];
    assert_eq!(fs.write(h, &patch).unwrap_err(), VfsError::Io);
    drop(fs);

    // `new_c` MUST stay allocated (never freed on an ambiguous append error!),
    // and both `/S.TXT` entries (old at `orig_c`, landed new at `new_c`) must
    // be present on disk.
    assert!(used_clusters(&map, &l).contains(&new_c));
    assert_eq!(read_fat_cell(&map, &l, new_c), FAT_EOC);
    {
        let (vdev, _vctrl) = FaultDev::new(&map, &l);
        let mut vol = ExFatVol::open(Box::new(vdev)).unwrap();
        let entries = vol.list_dir(vol.root_cluster(), false, None).unwrap();
        let s_entries: Vec<u32> = entries
            .iter()
            .filter(|e| e.name == "S.TXT")
            .map(|e| e.first_cluster)
            .collect();
        assert_eq!(s_entries, vec![orig_c, new_c]);
    }

    // Mount-time repair converges to the landed replacement entry (`new_c`),
    // frees `orig_c`, and serves the complete new payload with zero leaks.
    let (fs_dev2, _fs_ctrl2) = FaultDev::new(&map, &l);
    let mut fs2 = ExFatFilesystem::open(Box::new(fs_dev2)).unwrap();
    assert_eq!(read_all(&mut fs2, "/S.TXT", cb), patch);
    let used_repaired = used_clusters(&map, &l);
    assert!(used_repaired.contains(&new_c));
    assert!(!used_repaired.contains(&orig_c));
    assert_eq!(read_fat_cell(&map, &l, orig_c), 0);
    let (vdev2, _vctrl2) = FaultDev::new(&map, &l);
    let mut check_vol = ExFatVol::open(Box::new(vdev2)).unwrap();
    assert_eq!(check_vol.repair().unwrap(), 0);
}
