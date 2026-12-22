//! Host tests for allocation-free `ExFatVol::{fat_entry, set_fat_entry}`
//! sector cache reuse, FAT mirror coherence and failure invalidation, and
//! pre-`dir_grow` fallible directory-append tail buffers (A25-434).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use aios_exfat::format::{layout, write_volume, Layout};
use aios_exfat::ExFatVol;
use aios_storage_block::{BlockDevice, BlockError, BlockInfo, SyncError};
use aios_vfs::VfsError;

const SERIAL: u32 = 0xFA70_0434;
const FAT_EOC: u32 = 0xFFFF_FFFF;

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
        for i in 0..count {
            if fail == Some(start + i) {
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
    let map: Map = Arc::new(Mutex::new(BTreeMap::new()));
    let (mut dev, _handles) = RecordingDev::new(&map, &l);
    write_volume(&mut dev, &l, SERIAL).unwrap();
    (map, l)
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

/// Build a spec-valid 2-FAT exFAT volume with `active_fat` in `0..=1`.
fn fresh_two_fat_volume(
    bps_shift: u8,
    spc_shift: u8,
    cluster_count: u32,
    active_fat: u8,
) -> (Map, Layout) {
    let mut l = layout(bps_shift, spc_shift, cluster_count);
    l.heap = l.fat_offset + 2 * l.fat_length;
    l.volume_length = l.heap + l.cluster_count as u64 * l.spc;
    let map: Map = Arc::new(Mutex::new(BTreeMap::new()));
    let (mut dev, _handles) = RecordingDev::new(&map, &l);
    write_volume(&mut dev, &l, SERIAL).unwrap();

    let ss = l.ss as usize;
    let mut m = map.lock().unwrap();
    for i in 0..l.fat_length {
        let src = m
            .get(&(l.fat_offset + i))
            .cloned()
            .unwrap_or_else(|| vec![0u8; ss]);
        m.insert(l.fat_offset + l.fat_length + i, src);
    }
    for base in [0u64, 12] {
        let mut region = vec![0u8; 11 * ss];
        for i in 0..11u64 {
            if let Some(sec) = m.get(&(base + i)) {
                region[i as usize * ss..(i as usize + 1) * ss].copy_from_slice(sec);
            }
        }
        region[106..108].copy_from_slice(&(active_fat as u16).to_le_bytes());
        region[110] = 2; // NumberOfFats
        let ck = boot_checksum_11(&region);
        m.insert(base, region[..ss].to_vec());
        let mut cks = vec![0u8; ss];
        for i in 0..ss / 4 {
            cks[4 * i..4 * i + 4].copy_from_slice(&ck.to_le_bytes());
        }
        m.insert(base + 11, cks);
    }
    drop(m);
    (map, l)
}

fn read_le32_cell(map: &Map, lba: u64, off: usize) -> u32 {
    let m = map.lock().unwrap();
    let sec = m.get(&lba).unwrap();
    u32::from_le_bytes(sec[off..off + 4].try_into().unwrap())
}

fn dir_names(vol: &mut ExFatVol, first: u32, no_chain: bool, data_len: Option<u64>) -> Vec<String> {
    vol.list_dir(first, no_chain, data_len)
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect()
}

#[test]
fn fat_cache_reuses_sector_across_boundaries_and_invalidates_on_failed_write_or_read() {
    // 1) 512 B sectors, 2048 clusters -> 17 FAT sectors (128 cells per sector).
    let (map, l) = fresh_volume(9, 0, 2048);
    let (dev, handles) = RecordingDev::new(&map, &l);
    let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
    let (sec0_lba, _) = l.fat_cell(5);
    let (sec1_lba, _) = l.fat_cell(140);
    assert_eq!(sec0_lba, l.fat_offset);
    assert_eq!(sec1_lba, l.fat_offset + 1);

    // Warm sector 0, update cluster 5 (cache hit), confirm cached read.
    assert_eq!(vol.fat_entry(5).unwrap(), 0);
    handles.read_ops.lock().unwrap().clear();
    handles.write_ops.lock().unwrap().clear();
    vol.set_fat_entry(5, 6).unwrap();
    assert!(handles.read_ops.lock().unwrap().is_empty());
    assert_eq!(*handles.write_ops.lock().unwrap(), vec![(sec0_lba, 512)]);
    assert_eq!(vol.fat_entry(5).unwrap(), 6);
    assert!(handles.read_ops.lock().unwrap().is_empty());

    // Switch to sector 1 (cluster 140), update and verify cache hit.
    handles.read_ops.lock().unwrap().clear();
    handles.write_ops.lock().unwrap().clear();
    vol.set_fat_entry(140, 141).unwrap();
    assert_eq!(*handles.read_ops.lock().unwrap(), vec![(sec1_lba, 512)]);
    assert_eq!(*handles.write_ops.lock().unwrap(), vec![(sec1_lba, 512)]);
    handles.read_ops.lock().unwrap().clear();
    assert_eq!(vol.fat_entry(140).unwrap(), 141);
    assert!(handles.read_ops.lock().unwrap().is_empty());

    // Failed FAT write must return Io and invalidate the cache so the next
    // fat_entry re-reads the unchanged on-disk value from the device.
    *handles.fail_write_lba.lock().unwrap() = Some(sec1_lba);
    assert_eq!(vol.set_fat_entry(140, FAT_EOC).unwrap_err(), VfsError::Io);
    *handles.fail_write_lba.lock().unwrap() = None;
    handles.read_ops.lock().unwrap().clear();
    assert_eq!(vol.fat_entry(140).unwrap(), 141);
    assert_eq!(*handles.read_ops.lock().unwrap(), vec![(sec1_lba, 512)]);

    // Failed FAT sector reload must also invalidate the previous cached tag
    // rather than leaving it pointing at overwritten bytes.
    *handles.fail_read_lba.lock().unwrap() = Some(sec0_lba);
    assert_eq!(vol.fat_entry(5).unwrap_err(), VfsError::Io);
    *handles.fail_read_lba.lock().unwrap() = None;
    handles.read_ops.lock().unwrap().clear();
    assert_eq!(vol.fat_entry(140).unwrap(), 141);
    assert_eq!(*handles.read_ops.lock().unwrap(), vec![(sec1_lba, 512)]);

    // Out-of-heap cells fail before any I/O and leave the valid cache intact.
    handles.read_ops.lock().unwrap().clear();
    handles.write_ops.lock().unwrap().clear();
    assert_eq!(vol.fat_entry(1).unwrap_err(), VfsError::Io);
    assert_eq!(vol.set_fat_entry(1, 0).unwrap_err(), VfsError::Io);
    assert_eq!(
        vol.set_fat_entry(l.cluster_count + 2, 0).unwrap_err(),
        VfsError::Io
    );
    assert!(handles.read_ops.lock().unwrap().is_empty());
    assert!(handles.write_ops.lock().unwrap().is_empty());
    assert_eq!(vol.fat_entry(140).unwrap(), 141);
    assert!(handles.read_ops.lock().unwrap().is_empty());

    // 2) 4096 B sectors (max supported sector size): write + failure re-read.
    let (map4k, l4k) = fresh_volume(12, 0, 300);
    let (dev4k, handles4k) = RecordingDev::new(&map4k, &l4k);
    let mut vol4k = ExFatVol::open(Box::new(dev4k)).unwrap();
    let (fat4k_lba, _) = l4k.fat_cell(5);
    vol4k.set_fat_entry(5, 7).unwrap();
    assert_eq!(vol4k.fat_entry(5).unwrap(), 7);
    *handles4k.fail_write_lba.lock().unwrap() = Some(fat4k_lba);
    assert_eq!(vol4k.set_fat_entry(5, FAT_EOC).unwrap_err(), VfsError::Io);
    *handles4k.fail_write_lba.lock().unwrap() = None;
    handles4k.read_ops.lock().unwrap().clear();
    assert_eq!(vol4k.fat_entry(5).unwrap(), 7);
    assert_eq!(
        *handles4k.read_ops.lock().unwrap(),
        vec![(fat4k_lba, 4096)]
    );
}

#[test]
fn set_fat_entry_keeps_both_fat_mirrors_equal_and_invalidates_on_mirror_failure() {
    // 1) ActiveFat = 0, NumberOfFats = 2.
    {
        let (map, l) = fresh_two_fat_volume(9, 3, 256, 0);
        let (dev, handles) = RecordingDev::new(&map, &l);
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        let c = vol.alloc_cluster().unwrap();
        let (fat0_lba, cell_off) = l.fat_cell(c);
        let fat1_lba = fat0_lba + l.fat_length;

        // Write succeeds in exact mirror order (FAT 0 then FAT 1), keeping mirrors equal.
        handles.write_ops.lock().unwrap().clear();
        vol.set_fat_entry(c, 9).unwrap();
        assert_eq!(
            *handles.write_ops.lock().unwrap(),
            vec![(fat0_lba, 512), (fat1_lba, 512)]
        );
        {
            let m = map.lock().unwrap();
            assert_eq!(m.get(&fat0_lba).unwrap(), m.get(&fat1_lba).unwrap());
        }
        assert_eq!(read_le32_cell(&map, fat0_lba, cell_off), 9);
        assert_eq!(read_le32_cell(&map, fat1_lba, cell_off), 9);

        // Failure on FAT 0 stops before writing FAT 1, keeps mirrors equal,
        // and invalidates the cache.
        *handles.fail_write_lba.lock().unwrap() = Some(fat0_lba);
        handles.write_ops.lock().unwrap().clear();
        assert_eq!(vol.set_fat_entry(c, 10).unwrap_err(), VfsError::Io);
        *handles.fail_write_lba.lock().unwrap() = None;
        assert_eq!(*handles.write_ops.lock().unwrap(), vec![(fat0_lba, 512)]);
        {
            let m = map.lock().unwrap();
            assert_eq!(m.get(&fat0_lba).unwrap(), m.get(&fat1_lba).unwrap());
        }
        handles.read_ops.lock().unwrap().clear();
        assert_eq!(vol.fat_entry(c).unwrap(), 9);
        assert_eq!(*handles.read_ops.lock().unwrap(), vec![(fat0_lba, 512)]);

        // Failure on FAT 1 (mirror) still invalidates the cache so the next
        // fat_entry re-reads from disk rather than trusting stale cache state.
        *handles.fail_write_lba.lock().unwrap() = Some(fat1_lba);
        handles.write_ops.lock().unwrap().clear();
        assert_eq!(vol.set_fat_entry(c, 11).unwrap_err(), VfsError::Io);
        *handles.fail_write_lba.lock().unwrap() = None;
        assert_eq!(
            *handles.write_ops.lock().unwrap(),
            vec![(fat0_lba, 512), (fat1_lba, 512)]
        );
        handles.read_ops.lock().unwrap().clear();
        assert_eq!(vol.fat_entry(c).unwrap(), 11);
        assert_eq!(*handles.read_ops.lock().unwrap(), vec![(fat0_lba, 512)]);
    }

    // 2) ActiveFat = 1, NumberOfFats = 2: mirror-1 failure must leave fat_entry
    // reading the unchanged ActiveFat (FAT 1), not the unwritten candidate.
    {
        let (map, l) = fresh_two_fat_volume(9, 3, 256, 1);
        let (dev, handles) = RecordingDev::new(&map, &l);
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        let c = 5u32;
        let (fat0_lba, cell_off) = l.fat_cell(c);
        let fat1_lba = fat0_lba + l.fat_length;

        vol.set_fat_entry(c, 12).unwrap();
        assert_eq!(read_le32_cell(&map, fat0_lba, cell_off), 12);
        assert_eq!(read_le32_cell(&map, fat1_lba, cell_off), 12);

        *handles.fail_write_lba.lock().unwrap() = Some(fat1_lba);
        assert_eq!(vol.set_fat_entry(c, 13).unwrap_err(), VfsError::Io);
        *handles.fail_write_lba.lock().unwrap() = None;

        handles.read_ops.lock().unwrap().clear();
        assert_eq!(vol.fat_entry(c).unwrap(), 12);
        assert_eq!(*handles.read_ops.lock().unwrap(), vec![(fat1_lba, 512)]);

        // Subsequent clean update restores mirror equality.
        vol.set_fat_entry(c, 14).unwrap();
        {
            let m = map.lock().unwrap();
            assert_eq!(m.get(&fat0_lba).unwrap(), m.get(&fat1_lba).unwrap());
        }
        assert_eq!(read_le32_cell(&map, fat0_lba, cell_off), 14);
        assert_eq!(read_le32_cell(&map, fat1_lba, cell_off), 14);
    }
}

#[test]
fn refused_cached_append_tail_leaves_directory_bitmap_and_fat_unchanged() {
    let (map, l) = fresh_volume(9, 0, 2048); // 512 B clusters
    let (dev, handles) = RecordingDev::new(&map, &l);
    let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
    let cb = vol.cluster_bytes() as usize;
    assert_eq!(cb, 512);

    // Fill 5 three-entry sets (480 B) into cluster 0 so ET_END sits at 480;
    // the 6th entry set (96 B) requires dir_grow (need = 608 > 512).
    let dir_c = vol.alloc_cluster().unwrap();
    vol.write_cluster(dir_c, &vec![0u8; cb]).unwrap();
    let mut dir_len = Some(cb as u64);
    for i in 0..5 {
        let set = vol
            .build_file_set(&format!("F{i:02}.TXT"), false, 0, 0, 0, false)
            .unwrap();
        vol.dir_append_set(dir_c, false, &mut dir_len, &set).unwrap();
    }
    assert_eq!(dir_len, Some(cb as u64));
    assert_eq!(vol.fat_entry(dir_c).unwrap(), FAT_EOC);

    let set5 = vol.build_file_set("F05.TXT", false, 0, 0, 0, false).unwrap();
    let before = map.lock().unwrap().clone();
    handles.read_ops.lock().unwrap().clear();
    handles.write_ops.lock().unwrap().clear();

    // Refused tail reservation fails BEFORE dir_grow: zero I/O, unchanged
    // directory, bitmap, FAT, dir_len, and existing dir_cache entry.
    assert_eq!(
        vol.dir_append_set_with_reserve(dir_c, false, &mut dir_len, &set5, |data, additional| {
            assert!(data.is_empty());
            assert_eq!(additional, set5.len() + 32);
            Err(VfsError::Io)
        })
        .unwrap_err(),
        VfsError::Io
    );
    assert_eq!(dir_len, Some(cb as u64));
    assert!(handles.read_ops.lock().unwrap().is_empty());
    assert!(handles.write_ops.lock().unwrap().is_empty());
    assert_eq!(*map.lock().unwrap(), before);
    assert_eq!(vol.fat_entry(dir_c).unwrap(), FAT_EOC);

    // Under-reserving callback is also rejected before dir_grow.
    handles.read_ops.lock().unwrap().clear();
    assert_eq!(
        vol.dir_append_set_with_reserve(dir_c, false, &mut dir_len, &set5, |_, _| Ok(()))
            .unwrap_err(),
        VfsError::Io
    );
    assert_eq!(dir_len, Some(cb as u64));
    assert!(handles.read_ops.lock().unwrap().is_empty());
    assert!(handles.write_ops.lock().unwrap().is_empty());
    assert_eq!(*map.lock().unwrap(), before);

    // Pre-existing dir_cache entry stayed intact (list_dir hits cache with zero reads).
    handles.read_ops.lock().unwrap().clear();
    assert_eq!(
        dir_names(&mut vol, dir_c, false, dir_len),
        vec!["F00.TXT", "F01.TXT", "F02.TXT", "F03.TXT", "F04.TXT"]
    );
    assert!(handles.read_ops.lock().unwrap().is_empty());

    // Fresh remount sees the exact 5 original files.
    let (dev_check, _h_check) = RecordingDev::new(&map, &l);
    let mut vol_check = ExFatVol::open(Box::new(dev_check)).unwrap();
    assert_eq!(
        dir_names(&mut vol_check, dir_c, false, dir_len),
        vec!["F00.TXT", "F01.TXT", "F02.TXT", "F03.TXT", "F04.TXT"]
    );

    // Subsequent normal append succeeds cleanly, growing to exact cluster dir_c + 1.
    let off = vol.dir_append_set(dir_c, false, &mut dir_len, &set5).unwrap();
    assert_eq!(off, 480);
    assert_eq!(dir_len, Some(2 * cb as u64));
    assert_eq!(vol.fat_entry(dir_c).unwrap(), dir_c + 1);
    assert_eq!(vol.fat_entry(dir_c + 1).unwrap(), FAT_EOC);

    let (dev2, _h2) = RecordingDev::new(&map, &l);
    let mut vol2 = ExFatVol::open(Box::new(dev2)).unwrap();
    assert_eq!(
        dir_names(&mut vol2, dir_c, false, dir_len),
        vec!["F00.TXT", "F01.TXT", "F02.TXT", "F03.TXT", "F04.TXT", "F05.TXT"]
    );
}

#[test]
fn refused_raw_append_tail_and_growth_leave_directory_bitmap_and_fat_unchanged() {
    // 4 KiB sectors, 256 KiB clusters, 24 clusters (21 free clusters: 5..=25).
    // A 2-cluster directory is 512 KiB > MAX_CACHED_DIR_BYTES (256 KiB), so
    // dir_append_set always takes the uncached dir_append_set_raw path.
    let (map, l) = fresh_volume(12, 6, 24);
    let (dev, handles) = RecordingDev::new(&map, &l);
    let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
    let cb = vol.cluster_bytes() as usize;
    assert_eq!(cb, 262_144);

    let big_dir = vol.alloc_chain(2).unwrap();
    let keep_set = vol.build_file_set("KEEP.TXT", false, 0, 0, 0, false).unwrap();
    let grow_set = vol.build_file_set("GROW.TXT", false, 0, 0, 0, false).unwrap();

    let mut unused = vec![0u8; cb];
    for off in (0..cb).step_by(32) {
        unused[off] = 0x05;
    }
    let mut c0 = unused.clone();
    c0[..keep_set.len()].copy_from_slice(&keep_set);
    let mut c1 = unused.clone();
    c1[cb - 32..cb].fill(0); // ET_END at offset 2*cb - 32 -> append requires dir_grow
    vol.write_cluster(big_dir, &c0).unwrap();
    vol.write_cluster(big_dir + 1, &c1).unwrap();
    let mut big_len = Some(2 * cb as u64);

    // 1) Refused append tail on raw path fails BEFORE read_raw_dir and dir_grow:
    // zero reads, zero writes, directory/bitmap/FAT byte-for-byte unchanged.
    let before = map.lock().unwrap().clone();
    handles.read_ops.lock().unwrap().clear();
    handles.write_ops.lock().unwrap().clear();
    assert_eq!(
        vol.dir_append_set_with_reserve(big_dir, false, &mut big_len, &grow_set, |_, additional| {
            assert_eq!(additional, grow_set.len() + 32);
            Err(VfsError::Io)
        })
        .unwrap_err(),
        VfsError::Io
    );
    assert_eq!(big_len, Some(2 * cb as u64));
    assert!(handles.read_ops.lock().unwrap().is_empty());
    assert!(handles.write_ops.lock().unwrap().is_empty());
    assert_eq!(*map.lock().unwrap(), before);
    assert_eq!(vol.fat_entry(big_dir + 1).unwrap(), FAT_EOC);

    let (dev_before, _h_before) = RecordingDev::new(&map, &l);
    let mut vol_before = ExFatVol::open(Box::new(dev_before)).unwrap();
    assert_eq!(
        dir_names(&mut vol_before, big_dir, false, big_len),
        vec!["KEEP.TXT"]
    );

    // 2) Normal raw append grows without re-reading the directory after dir_grow
    // (only dir_cache_load + initial raw scan read big_dir: 2 reads, not 3).
    handles.read_ops.lock().unwrap().clear();
    handles.write_ops.lock().unwrap().clear();
    let off = vol
        .dir_append_set(big_dir, false, &mut big_len, &grow_set)
        .unwrap();
    assert_eq!(off, (2 * cb - 32) as u64);
    assert_eq!(big_len, Some(3 * cb as u64));
    assert_eq!(vol.fat_entry(big_dir + 1).unwrap(), big_dir + 2);
    assert_eq!(vol.fat_entry(big_dir + 2).unwrap(), FAT_EOC);
    let big_dir_reads = handles
        .read_ops
        .lock()
        .unwrap()
        .iter()
        .filter(|&&(lba, _)| lba == l.cluster_lba(big_dir))
        .count();
    assert_eq!(big_dir_reads, 2);

    let (dev_after, _h_after) = RecordingDev::new(&map, &l);
    let mut vol_after = ExFatVol::open(Box::new(dev_after)).unwrap();
    assert_eq!(
        dir_names(&mut vol_after, big_dir, false, big_len),
        vec!["KEEP.TXT", "GROW.TXT"]
    );

    // 3) Full NoFatChain directory preserves Unsupported on normal append and
    // leaves disk untouched on refused append tail.
    let nfc_dir = vol.alloc_cluster().unwrap();
    vol.write_cluster(nfc_dir, &c1).unwrap();
    let before_nfc = map.lock().unwrap().clone();
    handles.write_ops.lock().unwrap().clear();
    assert_eq!(
        vol.dir_append_set(nfc_dir, true, &mut Some(cb as u64), &grow_set)
            .unwrap_err(),
        VfsError::Unsupported
    );
    assert_eq!(
        vol.dir_append_set_with_reserve(
            nfc_dir,
            true,
            &mut Some(cb as u64),
            &grow_set,
            |_, _| Err(VfsError::Io),
        )
        .unwrap_err(),
        VfsError::Io
    );
    assert!(handles.write_ops.lock().unwrap().is_empty());
    assert_eq!(*map.lock().unwrap(), before_nfc);

    // 4) Chained directory at MAX_DIR_BYTES (16 * 256 KiB = 4 MiB) refuses
    // growth BEFORE dir_grow, leaving the last free cluster unallocated.
    let cap_dir = vol.alloc_chain(16).unwrap();
    for ci in 0..15u32 {
        vol.write_cluster(cap_dir + ci, &unused).unwrap();
    }
    vol.write_cluster(cap_dir + 15, &c1).unwrap();
    let before_cap = map.lock().unwrap().clone();
    handles.write_ops.lock().unwrap().clear();
    assert_eq!(
        vol.dir_append_set(cap_dir, false, &mut None, &grow_set)
            .unwrap_err(),
        VfsError::Io
    );
    assert!(handles.write_ops.lock().unwrap().is_empty());
    assert_eq!(*map.lock().unwrap(), before_cap);
}

#[test]
fn refused_append_tail_on_uncached_cacheable_dir_keeps_dir_cache_absent() {
    let (map, l) = fresh_volume(9, 0, 2048); // 512 B clusters
    let (dev_setup, _h_setup) = RecordingDev::new(&map, &l);
    let mut vol_setup = ExFatVol::open(Box::new(dev_setup)).unwrap();
    let cb = vol_setup.cluster_bytes() as usize;
    assert_eq!(cb, 512);

    // Build a small, cacheable 1-cluster subdirectory (512 B <= 256 KiB, valid
    // ET_END at offset 480) where appending F05.TXT would also require dir_grow.
    let dir_c = vol_setup.alloc_cluster().unwrap();
    vol_setup.write_cluster(dir_c, &vec![0u8; cb]).unwrap();
    let mut dir_len = Some(cb as u64);
    for i in 0..5 {
        let set = vol_setup
            .build_file_set(&format!("F{i:02}.TXT"), false, 0, 0, 0, false)
            .unwrap();
        vol_setup
            .dir_append_set(dir_c, false, &mut dir_len, &set)
            .unwrap();
    }
    let set5 = vol_setup
        .build_file_set("F05.TXT", false, 0, 0, 0, false)
        .unwrap();

    // Fresh mount: only root_cluster is cached during open; dir_c is uncached.
    let (dev_fresh, handles_fresh) = RecordingDev::new(&map, &l);
    let mut vol_fresh = ExFatVol::open(Box::new(dev_fresh)).unwrap();
    let before = map.lock().unwrap().clone();
    handles_fresh.read_ops.lock().unwrap().clear();
    handles_fresh.write_ops.lock().unwrap().clear();

    // Both refusal and under-reserving callbacks fail BEFORE dir_cache_load:
    // zero reads, zero writes, unchanged disk and dir_len.
    assert_eq!(
        vol_fresh
            .dir_append_set_with_reserve(dir_c, false, &mut dir_len, &set5, |data, additional| {
                assert!(data.is_empty());
                assert_eq!(additional, set5.len() + 32);
                Err(VfsError::Io)
            })
            .unwrap_err(),
        VfsError::Io
    );
    assert_eq!(dir_len, Some(cb as u64));
    assert!(handles_fresh.read_ops.lock().unwrap().is_empty());
    assert!(handles_fresh.write_ops.lock().unwrap().is_empty());
    assert_eq!(*map.lock().unwrap(), before);

    assert_eq!(
        vol_fresh
            .dir_append_set_with_reserve(dir_c, false, &mut dir_len, &set5, |_, _| Ok(()))
            .unwrap_err(),
        VfsError::Io
    );
    assert_eq!(dir_len, Some(cb as u64));
    assert!(handles_fresh.read_ops.lock().unwrap().is_empty());
    assert!(handles_fresh.write_ops.lock().unwrap().is_empty());
    assert_eq!(*map.lock().unwrap(), before);

    // Observable proof that dir_cache is STILL absent for dir_c after refusal:
    // the first list_dir must read dir_c from the device, whereas a second
    // list_dir hits the newly loaded dir_cache with zero device reads.
    handles_fresh.read_ops.lock().unwrap().clear();
    assert_eq!(
        dir_names(&mut vol_fresh, dir_c, false, dir_len),
        vec!["F00.TXT", "F01.TXT", "F02.TXT", "F03.TXT", "F04.TXT"]
    );
    assert!(handles_fresh
        .read_ops
        .lock()
        .unwrap()
        .contains(&(l.cluster_lba(dir_c), cb)));

    handles_fresh.read_ops.lock().unwrap().clear();
    assert_eq!(
        dir_names(&mut vol_fresh, dir_c, false, dir_len),
        vec!["F00.TXT", "F01.TXT", "F02.TXT", "F03.TXT", "F04.TXT"]
    );
    assert!(handles_fresh.read_ops.lock().unwrap().is_empty());

    // Normal append now succeeds cleanly without any leaked cluster.
    let off = vol_fresh
        .dir_append_set(dir_c, false, &mut dir_len, &set5)
        .unwrap();
    assert_eq!(off, 480);
    assert_eq!(dir_len, Some(2 * cb as u64));
    assert_eq!(vol_fresh.fat_entry(dir_c).unwrap(), dir_c + 1);
    assert_eq!(vol_fresh.fat_entry(dir_c + 1).unwrap(), FAT_EOC);

    let (dev_check, _h_check) = RecordingDev::new(&map, &l);
    let mut vol_check = ExFatVol::open(Box::new(dev_check)).unwrap();
    assert_eq!(
        dir_names(&mut vol_check, dir_c, false, dir_len),
        vec!["F00.TXT", "F01.TXT", "F02.TXT", "F03.TXT", "F04.TXT", "F05.TXT"]
    );
}

#[test]
fn list_refusal_never_publishes_an_uncached_directory() {
    let (map, l) = fresh_volume(9, 0, 2048);
    let (dev, _) = RecordingDev::new(&map, &l);
    let mut setup = ExFatVol::open(Box::new(dev)).unwrap();
    let cb = setup.cluster_bytes() as usize;
    let dir = setup.alloc_cluster().unwrap();
    setup.write_cluster(dir, &vec![0; cb]).unwrap();
    let mut len = Some(cb as u64);
    let set = setup.build_file_set("ONE.TXT", false, 0, 0, 0, false).unwrap();
    setup.dir_append_set(dir, false, &mut len, &set).unwrap();
    let before = map.lock().unwrap().clone();
    let mut refused = 0;
    for fail_at in 0..64 {
        let (dev, handles) = RecordingDev::new(&map, &l);
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        handles.read_ops.lock().unwrap().clear();
        handles.write_ops.lock().unwrap().clear();
        let mut n = 0;
        let result = vol.list_dir_with_reservation_hook(dir, false, len, || {
            let fail = n == fail_at;
            n += 1;
            if fail { Err(VfsError::AllocationRefused) } else { Ok(()) }
        });
        match result {
            Err(VfsError::AllocationRefused) => {
                refused += 1;
                assert!(handles.write_ops.lock().unwrap().is_empty());
                assert_eq!(*map.lock().unwrap(), before);
                handles.read_ops.lock().unwrap().clear();
                assert_eq!(dir_names(&mut vol, dir, false, len), vec!["ONE.TXT"]);
                assert!(handles.read_ops.lock().unwrap().iter().any(|&(lba, _)| lba == l.cluster_lba(dir)));
                handles.read_ops.lock().unwrap().clear();
                assert_eq!(dir_names(&mut vol, dir, false, len), vec!["ONE.TXT"]);
                assert!(handles.read_ops.lock().unwrap().is_empty());
            }
            Ok(entries) => {
                assert_eq!(entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), vec!["ONE.TXT"]);
                break;
            }
            Err(e) => panic!("unexpected listing error: {e:?}"),
        }
    }
    assert!(refused >= 5);
}

#[test]
fn interpreter_refusal_after_append_invalidates_cache_and_keeps_the_write() {
    let (map, l) = fresh_volume(9, 0, 2048);
    let (dev, handles) = RecordingDev::new(&map, &l);
    let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
    let cb = vol.cluster_bytes() as usize;
    let dir = vol.alloc_cluster().unwrap();
    vol.write_cluster(dir, &vec![0; cb]).unwrap();
    let mut len = Some(cb as u64);
    let set = vol.build_file_set("NEW.TXT", false, 0, 0, 0, false).unwrap();
    // Prime this directory's cache before the write, then reject the first
    // reservation in the shared interpreter after its device write succeeds.
    assert!(dir_names(&mut vol, dir, false, len).is_empty());
    handles.write_ops.lock().unwrap().clear();
    let mut called = 0;
    let off = vol.dir_append_set_with_parser_hook(dir, false, &mut len, &set,
        |buf, n| buf.try_reserve_exact(n).map_err(|_| VfsError::Io),
        || { called += 1; Err(VfsError::AllocationRefused) }).unwrap();
    assert_eq!(called, 1);
    assert_eq!(off, 0);
    assert!(!handles.write_ops.lock().unwrap().is_empty());
    handles.read_ops.lock().unwrap().clear();
    assert_eq!(dir_names(&mut vol, dir, false, len), vec!["NEW.TXT"]);
    assert!(handles.read_ops.lock().unwrap().iter().any(|&(lba, _)| lba == l.cluster_lba(dir)));
    let (dev, _) = RecordingDev::new(&map, &l);
    let mut remounted = ExFatVol::open(Box::new(dev)).unwrap();
    assert_eq!(dir_names(&mut remounted, dir, false, len), vec!["NEW.TXT"]);
}

#[test]
fn raw_directory_refuses_each_set_name_and_output_reservation() {
    let (map, l) = fresh_volume(9, 0, 2048);
    let (dev, handles) = RecordingDev::new(&map, &l);
    let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
    let cb = vol.cluster_bytes() as usize;
    let dir = vol.alloc_cluster().unwrap();
    let set = vol.build_file_set("RAW.TXT", false, 0, 0, 0, false).unwrap();
    let mut bytes = vec![0; cb];
    bytes[..set.len()].copy_from_slice(&set);
    vol.write_cluster(dir, &bytes).unwrap();
    let before = map.lock().unwrap().clone();
    let mut refused = 0;
    for fail_at in 0..64 {
        let mut n = 0;
        handles.write_ops.lock().unwrap().clear();
        let result = vol.list_dir_with_reservation_hook(dir, true, Some(cb as u64), || {
            let fail = n == fail_at;
            n += 1;
            if fail { Err(VfsError::AllocationRefused) } else { Ok(()) }
        });
        match result {
            Err(VfsError::AllocationRefused) => {
                refused += 1;
                assert!(handles.write_ops.lock().unwrap().is_empty());
                assert_eq!(*map.lock().unwrap(), before);
            }
            Ok(entries) => {
                assert_eq!(entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), vec!["RAW.TXT"]);
                break;
            }
            Err(e) => panic!("unexpected listing error: {e:?}"),
        }
    }
    assert!(refused >= 6);
}

#[test]
fn cold_cache_load_refusals_precede_directory_append_and_leave_cache_absent() {
    let (map, l) = fresh_volume(9, 0, 2048);
    let (dev, _) = RecordingDev::new(&map, &l);
    let mut setup = ExFatVol::open(Box::new(dev)).unwrap();
    let cb = setup.cluster_bytes() as usize;
    let dir = setup.alloc_cluster().unwrap();
    setup.write_cluster(dir, &vec![0; cb]).unwrap();
    let mut len = Some(cb as u64);
    let one = setup.build_file_set("ONE.TXT", false, 0, 0, 0, false).unwrap();
    let two = setup.build_file_set("TWO.TXT", false, 0, 0, 0, false).unwrap();
    setup.dir_append_set(dir, false, &mut len, &one).unwrap();
    let before = map.lock().unwrap().clone();
    // Seven hooks cover the set copy, the real interpreter's three
    // reservations, the uppercase key, cache-entry vector and cache index.
    for fail_at in 0..7 {
        let (dev, handles) = RecordingDev::new(&map, &l);
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        handles.write_ops.lock().unwrap().clear();
        let mut calls = 0;
        let mut dl = len;
        assert_eq!(vol.dir_append_set_with_cache_hooks(dir, false, &mut dl, &two,
            |buf, n| buf.try_reserve_exact(n).map_err(|_| VfsError::Io),
            || Ok(()), || {
                let fail = calls == fail_at;
                calls += 1;
                if fail { Err(VfsError::AllocationRefused) } else { Ok(()) }
            }).unwrap_err(), VfsError::AllocationRefused);
        assert_eq!(calls, fail_at + 1);
        assert_eq!(dl, len);
        assert!(handles.write_ops.lock().unwrap().is_empty());
        assert_eq!(*map.lock().unwrap(), before);
        handles.read_ops.lock().unwrap().clear();
        assert_eq!(dir_names(&mut vol, dir, false, len), vec!["ONE.TXT"]);
        assert!(handles.read_ops.lock().unwrap().iter().any(|&(lba, _)| lba == l.cluster_lba(dir)));
    }
}

#[test]
fn cached_append_reservation_refusals_keep_disk_write_and_drop_cache() {
    // A fresh, empty cached directory guarantees the entry vector has no
    // capacity, so each of the three injected calls is a real reservation.
    for fail_at in 0..3 {
        let (map, l) = fresh_volume(9, 0, 2048);
        let (dev, handles) = RecordingDev::new(&map, &l);
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        let cb = vol.cluster_bytes() as usize;
        let dir = vol.alloc_cluster().unwrap();
        vol.write_cluster(dir, &vec![0; cb]).unwrap();
        let mut len = Some(cb as u64);
        assert!(dir_names(&mut vol, dir, false, len).is_empty());
        let set = vol.build_file_set("NEW.TXT", false, 0, 0, 0, false).unwrap();
        handles.write_ops.lock().unwrap().clear();
        let mut calls = 0;
        let off = vol.dir_append_set_with_cache_hooks(dir, false, &mut len, &set,
            |buf, n| buf.try_reserve_exact(n).map_err(|_| VfsError::Io),
            || Ok(()), || {
                let fail = calls == fail_at;
                calls += 1;
                if fail { Err(VfsError::AllocationRefused) } else { Ok(()) }
            }).unwrap();
        assert_eq!(calls, fail_at + 1);
        assert_eq!(off, 0);
        assert!(!handles.write_ops.lock().unwrap().is_empty());
        handles.read_ops.lock().unwrap().clear();
        assert_eq!(dir_names(&mut vol, dir, false, len), vec!["NEW.TXT"]);
        assert!(handles.read_ops.lock().unwrap().iter().any(|&(lba, _)| lba == l.cluster_lba(dir)));
        handles.read_ops.lock().unwrap().clear();
        assert_eq!(dir_names(&mut vol, dir, false, len), vec!["NEW.TXT"]);
        assert!(handles.read_ops.lock().unwrap().is_empty());
        let (dev, _) = RecordingDev::new(&map, &l);
        let mut remount = ExFatVol::open(Box::new(dev)).unwrap();
        assert_eq!(dir_names(&mut remount, dir, false, len), vec!["NEW.TXT"]);
    }
}


#[test]
fn mount_buffer_refusals_leave_media_unchanged_and_retry_preserves_upcase() {
    for (bps, spc, clusters) in [(9, 0, 2048), (12, 1, 256)] {
        let (map, l) = fresh_volume(bps, spc, clusters);
        assert!(l.volume_length * l.ss >= 1 << 20);
        let before = map.lock().unwrap().clone();
        // Main boot region, FAT-sector cache, then the 65,536-entry map.
        for fail_at in 0..3 {
            let (dev, handles) = RecordingDev::new(&map, &l);
            let mut calls = 0;
            let result = ExFatVol::open_with_mount_reservation_hook(Box::new(dev), || {
                let refuse = calls == fail_at;
                calls += 1;
                if refuse { Err(VfsError::AllocationRefused) } else { Ok(()) }
            });
            assert!(matches!(result, Err(VfsError::AllocationRefused)));
            assert_eq!(calls, fail_at + 1);
            assert!(handles.write_ops.lock().unwrap().is_empty());
            assert_eq!(*map.lock().unwrap(), before);
            if fail_at == 0 {
                assert_eq!(*handles.read_ops.lock().unwrap(), vec![(0, l.ss as usize)]);
            }
        }
        let (dev, handles) = RecordingDev::new(&map, &l);
        let mut calls = 0;
        let vol = ExFatVol::open_with_mount_reservation_hook(Box::new(dev), || {
            calls += 1;
            Ok(())
        }).unwrap();
        assert_eq!(calls, 3);
        assert_eq!(vol.bytes_per_sector(), l.ss);
        assert_eq!(vol.cluster_bytes(), l.cluster_bytes);
        assert_eq!(vol.root_cluster(), l.root_cluster);
        // Compressed identity runs, ASCII/Latin-1 mappings, the last map
        // entry and a supplementary character's two surrogate code units.
        assert_eq!(vol.try_upcase_name("aAzZéøÿΩ\u{ffff}\u{10000}").unwrap(),
            vec![0x41, 0x41, 0x5a, 0x5a, 0xc9, 0xd8, 0xff, 0x3a9, 0xffff, 0xd800, 0xdc00]);
        assert!(vol.upcase_eq("résumé", "RÉSUMÉ"));
        assert!(handles.write_ops.lock().unwrap().is_empty());
        assert_eq!(*map.lock().unwrap(), before);
        let (dev, handles) = RecordingDev::new(&map, &l);
        assert!(ExFatVol::open(Box::new(dev)).is_ok());
        assert!(handles.write_ops.lock().unwrap().is_empty());
    }
}

#[test]
fn backup_mount_buffer_refusals_preserve_retry_and_upcase_checksum_order() {
    for (bps, spc, clusters) in [(9, 0, 2048), (12, 1, 256)] {
        let (map, l) = fresh_volume(bps, spc, clusters);
        assert!(l.volume_length * l.ss >= 1 << 20);
        // Keep sector zero parseable, but make its checksum sector invalid.
        map.lock().unwrap().get_mut(&11).unwrap()[0] ^= 1;
        let before = map.lock().unwrap().clone();
        // The backup boot-region attempt adds one real reservation.
        for fail_at in 0..4 {
            let (dev, handles) = RecordingDev::new(&map, &l);
            let mut calls = 0;
            let result = ExFatVol::open_with_mount_reservation_hook(Box::new(dev), || {
                let refuse = calls == fail_at;
                calls += 1;
                if refuse { Err(VfsError::AllocationRefused) } else { Ok(()) }
            });
            assert!(matches!(result, Err(VfsError::AllocationRefused)));
            assert_eq!(calls, fail_at + 1);
            assert!(handles.write_ops.lock().unwrap().is_empty());
            assert_eq!(*map.lock().unwrap(), before);
            let backup_read = handles.read_ops.lock().unwrap().contains(&(12, 12 * l.ss as usize));
            assert_eq!(backup_read, fail_at >= 2);
        }
        let (dev, handles) = RecordingDev::new(&map, &l);
        let mut calls = 0;
        let vol = ExFatVol::open_with_mount_reservation_hook(Box::new(dev), || {
            calls += 1;
            Ok(())
        }).unwrap();
        assert_eq!(calls, 4);
        assert_eq!(vol.root_cluster(), l.root_cluster);
        assert!(vol.upcase_eq("résumé", "RÉSUMÉ"));
        assert!(handles.write_ops.lock().unwrap().is_empty());
        assert_eq!(*map.lock().unwrap(), before);
        // The up-case checksum is checked before admitting its expanded map.
        map.lock().unwrap().get_mut(&l.cluster_lba(l.upcase_first)).unwrap()[0] ^= 1;
        let corrupt = map.lock().unwrap().clone();
        let (dev, handles) = RecordingDev::new(&map, &l);
        let mut calls = 0;
        let result = ExFatVol::open_with_mount_reservation_hook(Box::new(dev), || {
            calls += 1;
            Ok(())
        });
        assert!(matches!(result, Err(VfsError::Io)));
        assert_eq!(calls, 3);
        assert!(handles.write_ops.lock().unwrap().is_empty());
        assert_eq!(*map.lock().unwrap(), corrupt);
    }
}
