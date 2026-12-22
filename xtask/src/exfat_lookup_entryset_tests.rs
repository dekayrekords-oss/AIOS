//! Host tests for fallible and zero-allocation exFAT name lookup, up-case
//! helpers, entry-set lookup, and entry-set construction (A25-436).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use aios_exfat::format::{file_entry_set, layout, write_volume, Layout};
use aios_exfat::{ExFatFilesystem, ExFatVol};
use aios_storage_block::{BlockDevice, BlockError, BlockInfo, SyncError};
use aios_vfs::{FileSystem, OpenFlags, Path, VfsError};

const SERIAL: u32 = 0xEFA7_0436;
const ET_END: u8 = 0x00;
const ET_BITMAP: u8 = 0x81;
const ET_UPCASE: u8 = 0x82;
const ET_VOLLABEL: u8 = 0x83;
const ET_FILE: u8 = 0x85;
const ET_STREAM: u8 = 0xC0;
const ET_NAME: u8 = 0xC1;

type Map = Arc<Mutex<BTreeMap<u64, Vec<u8>>>>;

struct RecordingDev {
    ss: u32,
    sectors: u64,
    map: Map,
    read_ops: Arc<Mutex<Vec<(u64, usize)>>>,
    write_ops: Arc<Mutex<Vec<(u64, usize)>>>,
}

struct DevHandles {
    read_ops: Arc<Mutex<Vec<(u64, usize)>>>,
    write_ops: Arc<Mutex<Vec<(u64, usize)>>>,
}

impl RecordingDev {
    fn new(map: &Map, l: &Layout) -> (Self, DevHandles) {
        let read_ops = Arc::new(Mutex::new(Vec::new()));
        let write_ops = Arc::new(Mutex::new(Vec::new()));
        let dev = RecordingDev {
            ss: l.ss as u32,
            sectors: l.volume_length,
            map: map.clone(),
            read_ops: read_ops.clone(),
            write_ops: write_ops.clone(),
        };
        (
            dev,
            DevHandles {
                read_ops,
                write_ops,
            },
        )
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
    let map = Arc::new(Mutex::new(BTreeMap::new()));
    let (mut dev, _handles) = RecordingDev::new(&map, &l);
    write_volume(&mut dev, &l, SERIAL).unwrap();
    (map, l)
}

fn write_raw_sectors(map: &Map, l: &Layout, start_lba: u64, data: &[u8]) {
    let ss = l.ss as usize;
    assert_eq!(data.len() % ss, 0);
    let mut guard = map.lock().unwrap();
    for (i, chunk) in data.chunks_exact(ss).enumerate() {
        guard.insert(start_lba + i as u64, chunk.to_vec());
    }
}

fn fig4_name_hash(up: &[u16]) -> u16 {
    let mut h = 0u16;
    for &u in up {
        for b in u.to_le_bytes() {
            h = ((h & 1 != 0) as u16)
                .wrapping_mul(0x8000)
                .wrapping_add(h >> 1)
                .wrapping_add(b as u16);
        }
    }
    h
}

fn fig2_set_checksum(set: &[u8]) -> u16 {
    let mut c = 0u16;
    for (i, &b) in set.iter().enumerate() {
        if i == 2 || i == 3 {
            continue;
        }
        c = ((c & 1 != 0) as u16)
            .wrapping_mul(0x8000)
            .wrapping_add(c >> 1)
            .wrapping_add(b as u16);
    }
    c
}

fn recompute_set_checksum(set: &mut [u8]) {
    let ck = fig2_set_checksum(set);
    set[2..4].copy_from_slice(&ck.to_le_bytes());
}

fn push_raw(raw: &mut [u8], pos: &mut usize, bytes: &[u8]) -> usize {
    let off = *pos;
    raw[off..off + bytes.len()].copy_from_slice(bytes);
    *pos += bytes.len();
    off
}

fn ok_vec_reserve(buf: &mut Vec<u8>, additional: usize) -> Result<(), VfsError> {
    buf.try_reserve_exact(additional)
        .map_err(|_| VfsError::AllocationRefused)
}

fn ok_str_reserve(buf: &mut String, additional: usize) -> Result<(), VfsError> {
    buf.try_reserve_exact(additional)
        .map_err(|_| VfsError::AllocationRefused)
}

#[test]
fn upcase_helpers_match_table_and_propagate_refusal() {
    let (map, l) = fresh_volume(9, 3, 256);
    let (dev, _handles) = RecordingDev::new(&map, &l);
    let vol = ExFatVol::open(Box::new(dev)).unwrap();

    for sample in [
        "",
        "README.TXT",
        "readme.txt",
        "caf\u{00E9}.txt",
        "CAF\u{00C9}.TXT",
        "a\u{1F600}b",
        "A\u{1F600}B",
    ] {
        let legacy = vol.upcase_name(sample);
        let fallible = vol.try_upcase_name(sample).unwrap();
        assert_eq!(fallible, legacy);
        assert_eq!(vol.upcase_name_hash(sample), fig4_name_hash(&legacy));
    }

    assert!(vol.upcase_eq("", ""));
    assert!(vol.upcase_eq("Readme.txt", "README.TXT"));
    assert!(vol.upcase_eq("caf\u{00E9}.txt", "CAF\u{00C9}.TXT"));
    assert!(vol.upcase_eq("a\u{1F600}b", "A\u{1F600}B"));
    assert!(!vol.upcase_eq("abc", "abcd"));
    assert!(!vol.upcase_eq("abcd", "abc"));
    assert!(!vol.upcase_eq("caf\u{00E9}.txt", "cafe.txt"));

    // Empty input does not invoke the reservation provider.
    assert!(vol
        .try_upcase_name_with_reserve("", |_, _| panic!("empty string must not reserve"))
        .unwrap()
        .is_empty());

    // Exact UTF-16 unit count passed to reserve; refusal, under-reserve, and
    // non-empty buffer tampering all fail with AllocationRefused.
    assert_eq!(
        vol.try_upcase_name_with_reserve("a\u{1F600}b", |buf, additional| {
            assert!(buf.is_empty());
            assert_eq!(additional, 4);
            Err(VfsError::AllocationRefused)
        })
        .unwrap_err(),
        VfsError::AllocationRefused
    );
    assert_eq!(
        vol.try_upcase_name_with_reserve("caf\u{00E9}.txt", |_, additional| {
            assert_eq!(additional, 8);
            Ok(())
        })
        .unwrap_err(),
        VfsError::AllocationRefused
    );
    assert_eq!(
        vol.try_upcase_name_with_reserve("ab", |buf, additional| {
            buf.try_reserve_exact(additional)
                .map_err(|_| VfsError::AllocationRefused)?;
            buf.push(0);
            Ok(())
        })
        .unwrap_err(),
        VfsError::AllocationRefused
    );
}

#[test]
fn build_file_set_validates_before_reserve_and_preserves_layout() {
    let (map, l) = fresh_volume(9, 3, 256);
    let (dev, _handles) = RecordingDev::new(&map, &l);
    let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
    let root = vol.root_cluster();

    // InvalidPath (0 units, 256 ASCII units, 128 supplementary chars = 256 UTF-16
    // units) must be reported BEFORE the reservation provider runs.
    let too_long_ascii = "a".repeat(256);
    let too_long_surrogates = "\u{1F600}".repeat(128);
    for invalid in ["", too_long_ascii.as_str(), too_long_surrogates.as_str()] {
        assert_eq!(
            vol.build_file_set_with_reserve(invalid, false, 0, 0, 0, false, |_, _| {
                panic!("InvalidPath must precede buffer reservation")
            })
            .unwrap_err(),
            VfsError::InvalidPath
        );
    }

    // Refusal, under-reservation, and non-empty buffer tampering fail closed
    // with exact byte size `(2 + ceil(name_len / 15)) * 32`.
    let max_name = "m".repeat(255);
    for (sample, expected_bytes) in [
        ("A", 96usize),
        ("sixteen_char.txt", 128usize),
        ("thirty_one_character_file_n.txt", 160usize),
        (max_name.as_str(), 608usize),
    ] {
        assert_eq!(
            vol.build_file_set_with_reserve(sample, false, 0, 0, 0, false, |buf, additional| {
                assert!(buf.is_empty());
                assert_eq!(additional, expected_bytes);
                Err(VfsError::AllocationRefused)
            })
            .unwrap_err(),
            VfsError::AllocationRefused
        );
        assert_eq!(
            vol.build_file_set_with_reserve(sample, false, 0, 0, 0, false, |_, _| Ok(()))
                .unwrap_err(),
            VfsError::AllocationRefused
        );
        assert_eq!(
            vol.build_file_set_with_reserve(sample, false, 0, 0, 0, false, |buf, additional| {
                buf.try_reserve_exact(additional)
                    .map_err(|_| VfsError::AllocationRefused)?;
                buf.push(0);
                Ok(())
            })
            .unwrap_err(),
            VfsError::AllocationRefused
        );
    }

    // Output is byte-for-byte identical to the host formatter oracle across
    // boundary name lengths (1, 14, 15, 16, 31, 255), Latin-1 up-casing, and
    // surrogate pairs, and round-trips through append + lookup.
    let len14 = "fourteen_c.txt";
    let len15 = "fifteen_ch.txt1";
    let len16 = "sixteen_char.txt";
    let len31 = "thirty_one_character_file_n.txt";
    let mut root_len = None;
    for (name, is_dir, first, data_len, no_chain) in [
        ("A", false, 0u32, 0u64, false),
        (len14, false, 0, 0, false),
        (len15, true, root + 20, 4096, false),
        (len16, false, 0, 0, false),
        (len31, false, root + 21, 123, true),
        (max_name.as_str(), false, 0, 0, false),
        ("caf\u{00E9}.txt", false, 0, 0, false),
        ("a\u{1F600}b", false, 0, 0, false),
    ] {
        let built = vol
            .build_file_set(name, is_dir, first, data_len, data_len, no_chain)
            .unwrap();
        let oracle = file_entry_set(name, is_dir, first, data_len, no_chain);
        assert_eq!(built, oracle, "layout mismatch for {name:?}");
        vol.dir_append_set(root, false, &mut root_len, &built)
            .unwrap();
        let found = vol
            .lookup(root, false, None, &name.to_uppercase())
            .unwrap()
            .expect("appended set must resolve");
        assert_eq!(found.name, name);
        assert_eq!(found.is_dir, is_dir);
        assert_eq!(found.first_cluster, first);
        assert_eq!(found.data_len, data_len);
        assert_eq!(found.no_chain, no_chain);
    }
}

#[test]
fn lookup_cached_and_uncached_refusal_keeps_disk_and_cache_unchanged() {
    let (map, l) = fresh_volume(9, 0, 2048); // 512 B clusters
    let (dev_setup, _h_setup) = RecordingDev::new(&map, &l);
    let mut vol_setup = ExFatVol::open(Box::new(dev_setup)).unwrap();
    let root = vol_setup.root_cluster();
    let cb = vol_setup.cluster_bytes() as usize;
    assert_eq!(cb, 512);

    // Populate root with two entries sharing an up-cased name (distinct
    // clusters) so first-match ordering is verified.
    let c1 = vol_setup.alloc_cluster().unwrap();
    let c2 = vol_setup.alloc_cluster().unwrap();
    let mut root_len = None;
    let first_alpha = vol_setup
        .build_file_set("Alpha.txt", false, c1, 17, 17, false)
        .unwrap();
    let second_alpha = vol_setup
        .build_file_set("ALPHA.TXT", false, c2, 99, 99, false)
        .unwrap();
    vol_setup
        .dir_append_set(root, false, &mut root_len, &first_alpha)
        .unwrap();
    vol_setup
        .dir_append_set(root, false, &mut root_len, &second_alpha)
        .unwrap();

    // Create a cacheable 1-cluster subdirectory (not cached after fresh mount).
    let sub_c = vol_setup.alloc_cluster().unwrap();
    vol_setup.write_cluster(sub_c, &vec![0u8; cb]).unwrap();
    let mut sub_len = Some(cb as u64);
    let nested_set = vol_setup
        .build_file_set("caf\u{00E9}.txt", false, 0, 0, 0, false)
        .unwrap();
    vol_setup
        .dir_append_set(sub_c, false, &mut sub_len, &nested_set)
        .unwrap();

    // Create an uncached NoFatChain directory directly on disk.
    let raw_c = l.root_cluster + 12;
    let raw_set = vol_setup
        .build_file_set("RawHit.txt", false, 0, 0, 0, false)
        .unwrap();
    let mut raw_buf = vec![0u8; cb];
    raw_buf[..raw_set.len()].copy_from_slice(&raw_set);
    raw_buf[raw_set.len()] = ET_END;
    write_raw_sectors(&map, &l, l.cluster_lba(raw_c), &raw_buf);

    // Fresh mount: root is cached, sub_c is uncached, raw_c is NoFatChain.
    let (dev, handles) = RecordingDev::new(&map, &l);
    let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
    let before = map.lock().unwrap().clone();
    handles.read_ops.lock().unwrap().clear();
    handles.write_ops.lock().unwrap().clear();

    // 1. Cached root: miss must not invoke reserve_name and does zero I/O.
    assert!(vol
        .lookup_with_reserve(root, false, None, "Missing.txt", |_, _| {
            panic!("lookup miss must not reserve")
        })
        .unwrap()
        .is_none());
    assert!(handles.read_ops.lock().unwrap().is_empty());
    assert!(handles.write_ops.lock().unwrap().is_empty());

    // Cached root refusal and under-reserve fail with zero I/O.
    assert_eq!(
        vol.lookup_with_reserve(root, false, None, "alpha.txt", |buf, additional| {
            assert!(buf.is_empty());
            assert_eq!(additional, "Alpha.txt".len());
            Err(VfsError::AllocationRefused)
        })
        .unwrap_err(),
        VfsError::AllocationRefused
    );
    assert_eq!(
        vol.lookup_with_reserve(root, false, None, "alpha.txt", |_, _| Ok(()))
            .unwrap_err(),
        VfsError::AllocationRefused
    );
    assert!(handles.read_ops.lock().unwrap().is_empty());
    assert!(handles.write_ops.lock().unwrap().is_empty());

    // Normal lookup hits cache (0 reads) and returns the FIRST match.
    let hit = vol.lookup(root, false, None, "alpha.txt").unwrap().unwrap();
    assert_eq!(hit.name, "Alpha.txt");
    assert_eq!(hit.first_cluster, c1);
    assert_eq!(hit.data_len, 17);
    assert!(handles.read_ops.lock().unwrap().is_empty());

    // 2. Uncached cacheable subdir: refusal checks exact UTF-8 byte count
    // (9 bytes for "café.txt", not 8 UTF-16 units) and keeps dir_cache absent.
    assert_eq!(
        vol.lookup_with_reserve(sub_c, false, sub_len, "CAF\u{00C9}.TXT", |buf, additional| {
            assert!(buf.is_empty());
            assert_eq!(additional, "caf\u{00E9}.txt".len());
            Err(VfsError::AllocationRefused)
        })
        .unwrap_err(),
        VfsError::AllocationRefused
    );
    assert_eq!(
        vol.lookup_with_reserve(sub_c, false, sub_len, "CAF\u{00C9}.TXT", |_, _| Ok(()))
            .unwrap_err(),
        VfsError::AllocationRefused
    );
    assert!(handles.write_ops.lock().unwrap().is_empty());
    assert_eq!(*map.lock().unwrap(), before);

    // Observable cache proof: the first successful lookup reads sub_c from
    // disk, and the second hits the newly loaded dir_cache with zero reads.
    handles.read_ops.lock().unwrap().clear();
    let nested = vol
        .lookup(sub_c, false, sub_len, "CAF\u{00C9}.TXT")
        .unwrap()
        .unwrap();
    assert_eq!(nested.name, "caf\u{00E9}.txt");
    assert!(handles
        .read_ops
        .lock()
        .unwrap()
        .contains(&(l.cluster_lba(sub_c), cb)));

    handles.read_ops.lock().unwrap().clear();
    assert_eq!(
        vol.lookup(sub_c, false, sub_len, "CAF\u{00C9}.TXT")
            .unwrap()
            .unwrap()
            .name,
        "caf\u{00E9}.txt"
    );
    assert!(handles.read_ops.lock().unwrap().is_empty());

    // 3. Uncached NoFatChain dir: miss does not reserve; refusal & under-reserve
    // propagate AllocationRefused; normal lookup succeeds.
    assert!(vol
        .lookup_with_reserve(raw_c, true, Some(cb as u64), "nope.txt", |_, _| {
            panic!("raw lookup miss must not reserve")
        })
        .unwrap()
        .is_none());
    assert_eq!(
        vol.lookup_with_reserve(raw_c, true, Some(cb as u64), "rawhit.txt", |_, additional| {
            assert_eq!(additional, "RawHit.txt".len());
            Err(VfsError::AllocationRefused)
        })
        .unwrap_err(),
        VfsError::AllocationRefused
    );
    assert_eq!(
        vol.lookup_with_reserve(raw_c, true, Some(cb as u64), "rawhit.txt", |_, _| Ok(()))
            .unwrap_err(),
        VfsError::AllocationRefused
    );
    assert_eq!(
        vol.lookup(raw_c, true, Some(cb as u64), "rawhit.txt")
            .unwrap()
            .unwrap()
            .name,
        "RawHit.txt"
    );
    assert!(handles.write_ops.lock().unwrap().is_empty());
    assert_eq!(*map.lock().unwrap(), before);
}

#[test]
fn dir_find_set_refusal_precedes_device_read_and_preserves_cache() {
    let (map, l) = fresh_volume(9, 0, 2048);
    let (dev_setup, _h_setup) = RecordingDev::new(&map, &l);
    let mut vol_setup = ExFatVol::open(Box::new(dev_setup)).unwrap();
    let root = vol_setup.root_cluster();
    let cb = vol_setup.cluster_bytes() as usize;

    let mut root_len = None;
    let target_set = vol_setup
        .build_file_set("Target.txt", false, 0, 0, 0, false)
        .unwrap();
    let target_off = vol_setup
        .dir_append_set(root, false, &mut root_len, &target_set)
        .unwrap() as usize;

    let sub_c = vol_setup.alloc_cluster().unwrap();
    vol_setup.write_cluster(sub_c, &vec![0u8; cb]).unwrap();
    let mut sub_len = Some(cb as u64);
    let sub_set = vol_setup
        .build_file_set("SubFile.txt", false, 0, 0, 0, false)
        .unwrap();
    vol_setup
        .dir_append_set(sub_c, false, &mut sub_len, &sub_set)
        .unwrap();

    let raw_c = l.root_cluster + 14;
    let raw_set = vol_setup
        .build_file_set("RawSet.txt", false, 0, 0, 0, false)
        .unwrap();
    let mut raw_buf = vec![0u8; cb];
    raw_buf[..raw_set.len()].copy_from_slice(&raw_set);
    raw_buf[raw_set.len()] = ET_END;
    write_raw_sectors(&map, &l, l.cluster_lba(raw_c), &raw_buf);

    let (dev, handles) = RecordingDev::new(&map, &l);
    let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
    let before = map.lock().unwrap().clone();
    handles.read_ops.lock().unwrap().clear();
    handles.write_ops.lock().unwrap().clear();

    // Cached root: NotFound precedes both reservations with zero I/O.
    assert_eq!(
        vol.dir_find_set_with_reserve(
            root,
            false,
            None,
            "Absent.txt",
            |_, _| panic!("NotFound must not reserve bytes"),
            |_, _| panic!("NotFound must not reserve name"),
        )
        .unwrap_err(),
        VfsError::NotFound
    );
    assert!(handles.read_ops.lock().unwrap().is_empty());

    // Cached root: bytes refusal skips name reserve and skips read_chain_range.
    assert_eq!(
        vol.dir_find_set_with_reserve(
            root,
            false,
            None,
            "target.txt",
            |buf, additional| {
                assert!(buf.is_empty());
                assert_eq!(additional, target_set.len());
                Err(VfsError::AllocationRefused)
            },
            |_, _| panic!("name reserve must not run after bytes refusal"),
        )
        .unwrap_err(),
        VfsError::AllocationRefused
    );
    assert!(handles.read_ops.lock().unwrap().is_empty());

    // Cached root: name refusal after bytes reserve STILL skips read_chain_range.
    assert_eq!(
        vol.dir_find_set_with_reserve(
            root,
            false,
            None,
            "target.txt",
            ok_vec_reserve,
            |buf, additional| {
                assert!(buf.is_empty());
                assert_eq!(additional, "Target.txt".len());
                Err(VfsError::AllocationRefused)
            },
        )
        .unwrap_err(),
        VfsError::AllocationRefused
    );
    assert!(handles.read_ops.lock().unwrap().is_empty());

    // Cached root: under-reserving either buffer fails with zero reads.
    assert_eq!(
        vol.dir_find_set_with_reserve(root, false, None, "target.txt", |_, _| Ok(()), ok_str_reserve)
            .unwrap_err(),
        VfsError::AllocationRefused
    );
    assert_eq!(
        vol.dir_find_set_with_reserve(root, false, None, "target.txt", ok_vec_reserve, |_, _| Ok(()))
            .unwrap_err(),
        VfsError::AllocationRefused
    );
    assert!(handles.read_ops.lock().unwrap().is_empty());

    // Normal cached find reads the matched set and returns exact bytes + info.
    let (off, bytes, info) = vol.dir_find_set(root, false, None, "target.txt").unwrap();
    assert_eq!(off, target_off);
    assert_eq!(bytes, target_set);
    assert_eq!(info.name, "Target.txt");

    // Uncached cacheable subdir: bytes refusal and name refusal both keep
    // dir_cache absent (follow-up lookup reads sub_c from the device).
    assert_eq!(
        vol.dir_find_set_with_reserve(
            sub_c,
            false,
            sub_len,
            "subfile.txt",
            |_, _| Err(VfsError::AllocationRefused),
            |_, _| panic!("name reserve must not run after bytes refusal"),
        )
        .unwrap_err(),
        VfsError::AllocationRefused
    );
    assert_eq!(
        vol.dir_find_set_with_reserve(
            sub_c,
            false,
            sub_len,
            "subfile.txt",
            ok_vec_reserve,
            |_, _| Err(VfsError::AllocationRefused),
        )
        .unwrap_err(),
        VfsError::AllocationRefused
    );
    handles.read_ops.lock().unwrap().clear();
    assert_eq!(
        vol.lookup(sub_c, false, sub_len, "subfile.txt")
            .unwrap()
            .unwrap()
            .name,
        "SubFile.txt"
    );
    assert!(handles
        .read_ops
        .lock()
        .unwrap()
        .contains(&(l.cluster_lba(sub_c), cb)));

    // Uncached NoFatChain dir: NotFound precedes reservations, refusal fails
    // cleanly on both buffers, and normal find succeeds.
    assert_eq!(
        vol.dir_find_set_with_reserve(
            raw_c,
            true,
            Some(cb as u64),
            "Missing.txt",
            |_, _| panic!("raw NotFound must not reserve bytes"),
            |_, _| panic!("raw NotFound must not reserve name"),
        )
        .unwrap_err(),
        VfsError::NotFound
    );
    assert_eq!(
        vol.dir_find_set_with_reserve(
            raw_c,
            true,
            Some(cb as u64),
            "rawset.txt",
            |_, _| Err(VfsError::AllocationRefused),
            |_, _| panic!("raw name reserve must not run after bytes refusal"),
        )
        .unwrap_err(),
        VfsError::AllocationRefused
    );
    assert_eq!(
        vol.dir_find_set_with_reserve(
            raw_c,
            true,
            Some(cb as u64),
            "rawset.txt",
            ok_vec_reserve,
            |_, _| Err(VfsError::AllocationRefused),
        )
        .unwrap_err(),
        VfsError::AllocationRefused
    );
    let (raw_off, got_bytes, got_info) = vol
        .dir_find_set(raw_c, true, Some(cb as u64), "rawset.txt")
        .unwrap();
    assert_eq!(raw_off, 0);
    assert_eq!(got_bytes, raw_set);
    assert_eq!(got_info.name, "RawSet.txt");
    assert!(handles.write_ops.lock().unwrap().is_empty());
    assert_eq!(*map.lock().unwrap(), before);
}

#[test]
fn dir_remove_and_update_stream_refusal_mutates_neither_disk_nor_cache() {
    let (map, l) = fresh_volume(9, 0, 2048);
    let (dev_setup, _h_setup) = RecordingDev::new(&map, &l);
    let mut vol_setup = ExFatVol::open(Box::new(dev_setup)).unwrap();
    let root = vol_setup.root_cluster();
    let cb = vol_setup.cluster_bytes() as usize;

    let data_c = vol_setup.alloc_cluster().unwrap();
    let mut root_len = None;
    let live_set = vol_setup
        .build_file_set("Live.txt", false, data_c, 512, 123, false)
        .unwrap();
    vol_setup
        .dir_append_set(root, false, &mut root_len, &live_set)
        .unwrap();

    // Uncached cacheable subdir with one file to verify cache stays absent on
    // refused dir_update_stream and dir_remove_set too.
    let sub_c = vol_setup.alloc_cluster().unwrap();
    vol_setup.write_cluster(sub_c, &vec![0u8; cb]).unwrap();
    let mut sub_len = Some(cb as u64);
    let sub_data_c = vol_setup.alloc_cluster().unwrap();
    let sub_set = vol_setup
        .build_file_set("Keep.txt", false, sub_data_c, 512, 64, false)
        .unwrap();
    vol_setup
        .dir_append_set(sub_c, false, &mut sub_len, &sub_set)
        .unwrap();

    let (dev, handles) = RecordingDev::new(&map, &l);
    let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
    let before = map.lock().unwrap().clone();
    handles.read_ops.lock().unwrap().clear();
    handles.write_ops.lock().unwrap().clear();

    // Refused dir_remove_set (bytes refusal, name refusal, under-reserve) and
    // missing name on cached root perform zero reads and zero writes.
    assert_eq!(
        vol.dir_remove_set_with_reserve(
            root,
            false,
            None,
            "live.txt",
            |_, _| Err(VfsError::AllocationRefused),
            |_, _| panic!("name reserve must not run after bytes refusal"),
        )
        .unwrap_err(),
        VfsError::AllocationRefused
    );
    assert_eq!(
        vol.dir_remove_set_with_reserve(
            root,
            false,
            None,
            "live.txt",
            ok_vec_reserve,
            |_, _| Err(VfsError::AllocationRefused),
        )
        .unwrap_err(),
        VfsError::AllocationRefused
    );
    assert_eq!(
        vol.dir_remove_set_with_reserve(root, false, None, "live.txt", |_, _| Ok(()), ok_str_reserve)
            .unwrap_err(),
        VfsError::AllocationRefused
    );
    assert_eq!(
        vol.dir_remove_set_with_reserve(
            root,
            false,
            None,
            "none.txt",
            |_, _| panic!("NotFound must not reserve bytes"),
            |_, _| panic!("NotFound must not reserve name"),
        )
        .unwrap_err(),
        VfsError::NotFound
    );

    // Refused dir_update_stream (refusal and under-reserve) and missing name
    // on cached root perform zero reads and zero writes.
    assert_eq!(
        vol.dir_update_stream_with_reserve(
            root,
            false,
            None,
            "live.txt",
            data_c,
            256,
            false,
            512,
            |buf, additional| {
                assert!(buf.is_empty());
                assert_eq!(additional, live_set.len());
                Err(VfsError::AllocationRefused)
            },
        )
        .unwrap_err(),
        VfsError::AllocationRefused
    );
    assert_eq!(
        vol.dir_update_stream_with_reserve(
            root,
            false,
            None,
            "live.txt",
            data_c,
            256,
            false,
            512,
            |_, _| Ok(()),
        )
        .unwrap_err(),
        VfsError::AllocationRefused
    );
    assert_eq!(
        vol.dir_update_stream_with_reserve(
            root,
            false,
            None,
            "none.txt",
            data_c,
            256,
            false,
            512,
            |_, _| panic!("NotFound must not reserve bytes"),
        )
        .unwrap_err(),
        VfsError::NotFound
    );
    assert!(handles.read_ops.lock().unwrap().is_empty());
    assert!(handles.write_ops.lock().unwrap().is_empty());
    assert_eq!(*map.lock().unwrap(), before);

    // Cached entry is completely unchanged (0 reads on follow-up lookup).
    let intact = vol.lookup(root, false, None, "live.txt").unwrap().unwrap();
    assert_eq!(intact.first_cluster, data_c);
    assert_eq!(intact.data_len, 512);
    assert_eq!(intact.valid_len, 123);
    assert!(handles.read_ops.lock().unwrap().is_empty());

    // Refused dir_update_stream on uncached subdir leaves both disk and
    // dir_cache untouched.
    assert_eq!(
        vol.dir_update_stream_with_reserve(
            sub_c,
            false,
            sub_len,
            "keep.txt",
            sub_data_c,
            128,
            false,
            512,
            |_, _| Err(VfsError::AllocationRefused),
        )
        .unwrap_err(),
        VfsError::AllocationRefused
    );
    assert!(handles.write_ops.lock().unwrap().is_empty());
    assert_eq!(*map.lock().unwrap(), before);
    handles.read_ops.lock().unwrap().clear();
    let keep = vol.lookup(sub_c, false, sub_len, "keep.txt").unwrap().unwrap();
    assert_eq!(keep.valid_len, 64);
    assert!(handles
        .read_ops
        .lock()
        .unwrap()
        .contains(&(l.cluster_lba(sub_c), cb)));

    // Normal update and remove now succeed cleanly on both cache and disk.
    vol.dir_update_stream(root, false, None, "live.txt", data_c, 256, false, 512)
        .unwrap();
    assert_eq!(
        vol.lookup(root, false, None, "live.txt")
            .unwrap()
            .unwrap()
            .valid_len,
        256
    );
    let removed = vol.dir_remove_set(root, false, None, "live.txt").unwrap();
    assert_eq!(removed.name, "Live.txt");
    assert_eq!(removed.valid_len, 256);
    assert!(vol.lookup(root, false, None, "live.txt").unwrap().is_none());

    let (dev_check, _h_check) = RecordingDev::new(&map, &l);
    let mut vol_check = ExFatVol::open(Box::new(dev_check)).unwrap();
    assert!(vol_check
        .lookup(root, false, None, "live.txt")
        .unwrap()
        .is_none());
}

#[test]
fn raw_lookup_and_find_preserve_ordering_and_malformed_entry_rules() {
    let (map, l) = fresh_volume(9, 0, 2048); // 512 B clusters
    let (dev_setup, _h_setup) = RecordingDev::new(&map, &l);
    let mut vol_setup = ExFatVol::open(Box::new(dev_setup)).unwrap();
    let cb = vol_setup.cluster_bytes() as usize;
    let c1 = vol_setup.alloc_cluster().unwrap();
    let c2 = vol_setup.alloc_cluster().unwrap();

    // Hand-craft a 3-cluster (1536 B) NoFatChain directory exercising every
    // malformed-entry, skip, duplicate-ordering, surrogate, and ET_END rule.
    let raw_c = l.root_cluster + 20;
    let dir_bytes = 3 * cb;
    let mut raw = vec![0u8; dir_bytes];
    let mut pos = 0usize;

    // 1. Deleted file entry set (InUse bit cleared) -> skipped.
    let mut deleted = file_entry_set("GHOST.TXT", false, 0, 0, false);
    for e in 0..=(deleted[1] as usize) {
        deleted[e * 32] &= !0x80;
    }
    push_raw(&mut raw, &mut pos, &deleted);

    // 2. Single-entry system/label primaries (0x83, 0x81, 0x82) -> skipped.
    for et in [ET_VOLLABEL, ET_BITMAP, ET_UPCASE] {
        let mut entry = [0u8; 32];
        entry[0] = et;
        push_raw(&mut raw, &mut pos, &entry);
    }

    // 3. Bad set checksum -> skipped.
    let mut bad_ck = file_entry_set("BADCK.TXT", false, 0, 0, false);
    bad_ck[2] ^= 0xFF;
    push_raw(&mut raw, &mut pos, &bad_ck);

    // 4. Valid set checksum, bad NameHash -> skipped.
    let mut bad_hash = file_entry_set("BADHASH.TXT", false, 0, 0, false);
    bad_hash[36] ^= 0x01;
    recompute_set_checksum(&mut bad_hash);
    push_raw(&mut raw, &mut pos, &bad_hash);

    // 5. Valid set checksum, invalid first == 0 && data_len != 0 -> skipped.
    let zero_start = file_entry_set("ZEROSTART.TXT", false, 0, 64, false);
    push_raw(&mut raw, &mut pos, &zero_start);

    // 6. Valid set checksum, bad stream entry type -> skipped.
    let mut bad_stream = file_entry_set("BADSTREAM.TXT", false, 0, 0, false);
    bad_stream[32] = 0xC2;
    recompute_set_checksum(&mut bad_stream);
    push_raw(&mut raw, &mut pos, &bad_stream);

    // 7. Duplicate name entries: first match (c1, len 11) must win over second (c2, len 22).
    let dup1 = file_entry_set("Dup.txt", false, c1, 11, false);
    let dup1_off = push_raw(&mut raw, &mut pos, &dup1);
    let dup2 = file_entry_set("DUP.TXT", false, c2, 22, false);
    push_raw(&mut raw, &mut pos, &dup2);

    // 8. Supplementary-plane UTF-16 name ("a😀b") and unpaired surrogate (0xD800).
    let emoji = file_entry_set("a\u{1F600}b", false, 0, 0, false);
    push_raw(&mut raw, &mut pos, &emoji);
    let mut unpaired = vec![0u8; 96];
    unpaired[0] = ET_FILE;
    unpaired[1] = 2;
    unpaired[4..6].copy_from_slice(&0x0020u16.to_le_bytes());
    unpaired[32] = ET_STREAM;
    unpaired[33] = 0x01;
    unpaired[35] = 1; // name_len = 1
    let surr_hash = fig4_name_hash(&[0xD800u16]);
    unpaired[36..38].copy_from_slice(&surr_hash.to_le_bytes());
    unpaired[64] = ET_NAME;
    unpaired[66..68].copy_from_slice(&0xD800u16.to_le_bytes());
    recompute_set_checksum(&mut unpaired);
    let unpaired_off = push_raw(&mut raw, &mut pos, &unpaired);

    // 9. ET_END stops scanning even when a valid set follows it.
    let end_entry = [ET_END; 32];
    push_raw(&mut raw, &mut pos, &end_entry);
    let after_end = file_entry_set("AFTEREND.TXT", false, 0, 0, false);
    assert!(pos + after_end.len() <= dir_bytes);
    push_raw(&mut raw, &mut pos, &after_end);

    write_raw_sectors(&map, &l, l.cluster_lba(raw_c), &raw);

    // Also craft a 1-cluster chained directory WITHOUT ET_END and with a
    // truncated trailing set at the end of the cluster (dir_cache_load leaves
    // it uncached, forcing the raw path on a chained directory).
    let trunc_c = vol_setup.alloc_cluster().unwrap();
    let mut trunc_buf = vec![0x01u8; cb]; // non-zero, bit 7 clear => unused entries
    let before_trunc = file_entry_set("BEFORE.TXT", false, 0, 0, false);
    trunc_buf[..before_trunc.len()].copy_from_slice(&before_trunc);
    // Trailing entry at offset 480 claiming SecondaryCount = 2 (needs 96 B, only 32 B left).
    trunc_buf[cb - 32] = ET_FILE;
    trunc_buf[cb - 31] = 2;
    vol_setup.write_cluster(trunc_c, &trunc_buf).unwrap();

    let (dev, _handles) = RecordingDev::new(&map, &l);
    let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
    let raw_len = Some(dir_bytes as u64);

    // Every malformed, deleted, or post-ET_END entry must not match and must
    // not invoke the reservation provider.
    for absent in [
        "GHOST.TXT",
        "BADCK.TXT",
        "BADHASH.TXT",
        "ZEROSTART.TXT",
        "BADSTREAM.TXT",
        "AFTEREND.TXT",
    ] {
        assert!(vol
            .lookup_with_reserve(raw_c, true, raw_len, absent, |_, _| {
                panic!("skipped/malformed entry {absent} must not reserve")
            })
            .unwrap()
            .is_none());
        assert_eq!(
            vol.dir_find_set_with_reserve(
                raw_c,
                true,
                raw_len,
                absent,
                |_, _| panic!("skipped/malformed entry {absent} must not reserve bytes"),
                |_, _| panic!("skipped/malformed entry {absent} must not reserve name"),
            )
            .unwrap_err(),
            VfsError::NotFound
        );
    }

    // First-match duplicate ordering holds for both lookup and dir_find_set.
    let got_dup = vol.lookup(raw_c, true, raw_len, "dup.txt").unwrap().unwrap();
    assert_eq!(got_dup.name, "Dup.txt");
    assert_eq!(got_dup.first_cluster, c1);
    assert_eq!(got_dup.data_len, 11);
    let (got_off, got_bytes, got_info) = vol.dir_find_set(raw_c, true, raw_len, "dup.txt").unwrap();
    assert_eq!(got_off, dup1_off);
    assert_eq!(got_bytes, dup1);
    assert_eq!(got_info.first_cluster, c1);

    // Supplementary-plane UTF-16 and unpaired surrogate (lossy U+FFFD) match
    // list_dir's interpret_file_set behavior identically.
    let got_emoji = vol
        .lookup(raw_c, true, raw_len, "A\u{1F600}B")
        .unwrap()
        .unwrap();
    assert_eq!(got_emoji.name, "a\u{1F600}b");
    let (surr_off, surr_bytes, surr_info) = vol
        .dir_find_set(raw_c, true, raw_len, "\u{FFFD}")
        .unwrap();
    assert_eq!(surr_off, unpaired_off);
    assert_eq!(surr_bytes, unpaired);
    assert_eq!(surr_info.name, "\u{FFFD}");

    let listed: Vec<String> = vol
        .list_dir(raw_c, true, raw_len)
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(listed, vec!["Dup.txt", "DUP.TXT", "a\u{1F600}b", "\u{FFFD}"]);

    // Truncated trailing entry in a no-ET_END chained directory stops cleanly
    // while still resolving the valid entry before it.
    let got_before = vol
        .lookup(trunc_c, false, Some(cb as u64), "before.txt")
        .unwrap()
        .unwrap();
    assert_eq!(got_before.name, "BEFORE.TXT");
    assert!(vol
        .lookup(trunc_c, false, Some(cb as u64), "MISSING.TXT")
        .unwrap()
        .is_none());
}


// Hand-encode the exFAT entry structure independently of the formatter and
// production filename-offset calculation; each name entry carries 15 units.
fn spec_file_set(name: &str) -> Vec<u8> {
    assert!(name.chars().all(|c| c.is_ascii_uppercase() || c == '😀' || c == 'Á'));
    let units: Vec<u16> = name.encode_utf16().collect();
    let count = units.len().div_ceil(15);
    let mut set = vec![0u8; (2 + count) * 32];
    set[0] = ET_FILE;
    set[1] = (1 + count) as u8;
    set[4..6].copy_from_slice(&0x20u16.to_le_bytes());
    set[32] = ET_STREAM;
    set[33] = 1;
    set[35] = units.len() as u8;
    set[36..38].copy_from_slice(&fig4_name_hash(&units).to_le_bytes());
    for (index, chunk) in units.chunks(15).enumerate() {
        let entry = &mut set[(2 + index) * 32..(3 + index) * 32];
        entry[0] = ET_NAME;
        for (slot, unit) in chunk.iter().enumerate() {
            entry[2 + 2 * slot..4 + 2 * slot].copy_from_slice(&unit.to_le_bytes());
        }
    }
    recompute_set_checksum(&mut set);
    set
}

#[test]
fn spec_filename_entry_boundaries_match_writer_and_cached_and_raw_readers() {
    let (map, l) = fresh_volume(9, 3, 256);
    let (dev, _) = RecordingDev::new(&map, &l);
    let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
    let root = vol.root_cluster();
    let cb = vol.cluster_bytes() as usize;
    let mut root_len = None;
    let mut names: Vec<String> = [15usize, 16, 30, 31, 255]
        .into_iter().map(|len| "A".repeat(len)).collect();
    names.push(format!("{}😀B", "A".repeat(14)));
    for name in names {
        let len = name.encode_utf16().count();
        let fixture = spec_file_set(&name);
        for index in 0..len.div_ceil(15) {
            assert_eq!(fixture[64 + index * 32], ET_NAME);
            assert_eq!(fixture[65 + index * 32], 0);
        }
        assert_eq!(vol.build_file_set(&name, false, 0, 0, 0, false).unwrap(), fixture);
        assert_eq!(file_entry_set(&name, false, 0, 0, false), fixture);

        // Feed independently encoded bytes through uncached and cached paths.
        let cluster = vol.alloc_cluster().unwrap();
        let mut raw = vec![0u8; cb];
        raw[..fixture.len()].copy_from_slice(&fixture);
        vol.write_cluster(cluster, &raw).unwrap();
        assert_eq!(vol.lookup(cluster, true, Some(cb as u64), &name).unwrap().unwrap().name, name);
        assert_eq!(vol.list_dir(cluster, true, Some(cb as u64)).unwrap()[0].name, name);
        vol.dir_append_set(root, false, &mut root_len, &fixture).unwrap();
        assert_eq!(vol.lookup(root, false, None, &name).unwrap().unwrap().name, name);
        assert_eq!(vol.dir_find_set(root, false, None, &name).unwrap().1, fixture);
    }
}


// Recreate the old writer's byte layout independently: name units and
// zero padding are contiguous even across later name-entry headers.
fn legacy_file_set(name: &str, first: u32, len: u64) -> Vec<u8> {
    let mut set = spec_file_set(name);
    let units: Vec<u16> = name.encode_utf16().collect();
    let entries = units.len().div_ceil(15);
    set[40..48].copy_from_slice(&len.to_le_bytes());
    set[52..56].copy_from_slice(&first.to_le_bytes());
    set[56..64].copy_from_slice(&len.to_le_bytes());
    set[64..].fill(0);
    for entry in 0..entries { set[64 + entry * 32] = ET_NAME; }
    for j in 0..entries * 15 {
        let unit = units.get(j).copied().unwrap_or(0);
        set[66 + j * 2..68 + j * 2].copy_from_slice(&unit.to_le_bytes());
    }
    recompute_set_checksum(&mut set);
    set
}

#[test]
fn legacy_long_names_survive_mount_repair_and_remain_readable() {
    let (map, l) = fresh_volume(9, 3, 256);
    let (dev, _) = RecordingDev::new(&map, &l);
    let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
    let root = vol.root_cluster();
    let cb = vol.cluster_bytes() as usize;
    let mut root_len = None;
    let mut fixtures = Vec::new();
    for name in ["A".repeat(16), "B".repeat(31), format!("{}Á", "A".repeat(15))] {
        let cluster = vol.alloc_cluster().unwrap();
        let mut data = vec![0u8; cb];
        data[..4].copy_from_slice(b"data");
        vol.write_cluster(cluster, &data).unwrap();
        let set = legacy_file_set(&name, cluster, 4);
        if name.ends_with('Á') {
            // Legacy unit 16 resembles a standard entry header.
            assert_eq!(&set[96..98], &[ET_NAME, 0]);
            assert_eq!(&set[98..100], &[0, 0]);
        } else {
            assert_ne!(set[96], ET_NAME);
        }
        let raw_cluster = vol.alloc_cluster().unwrap();
        let mut raw = vec![0u8; cb];
        raw[..set.len()].copy_from_slice(&set);
        vol.write_cluster(raw_cluster, &raw).unwrap();
        assert_eq!(vol.lookup(raw_cluster, true, Some(cb as u64), &name).unwrap().unwrap().name, name);
        assert_eq!(vol.dir_find_set(raw_cluster, true, Some(cb as u64), &name).unwrap().1, set);
        assert_eq!(vol.list_dir(raw_cluster, true, Some(cb as u64)).unwrap()[0].name, name);
        vol.dir_append_set(root, false, &mut root_len, &set).unwrap();
        fixtures.push((name, cluster));
    }
    drop(vol);
    let (dev, _) = RecordingDev::new(&map, &l);
    let mut fs = ExFatFilesystem::open(Box::new(dev)).unwrap(); // includes repair
    for (name, _) in &fixtures {
        let path = Path::parse(&format!("/{name}")).unwrap();
        let handle = fs.open(&path, OpenFlags::READ).unwrap();
        let mut bytes = [0u8; 4];
        assert_eq!(fs.read(handle, &mut bytes).unwrap(), 4);
        assert_eq!(&bytes, b"data");
        fs.close(handle).unwrap();
    }
    drop(fs);
    let (dev, _) = RecordingDev::new(&map, &l);
    let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
    for (name, cluster) in &fixtures {
        assert_ne!(vol.fat_entry(*cluster).unwrap(), 0);
        vol.dir_update_stream(root, false, None, name, *cluster, 4, false, 4).unwrap();
        let (_, migrated, info) = vol.dir_find_set(root, false, None, name).unwrap();
        assert_eq!(info.first_cluster, *cluster);
        for entry in 0..name.encode_utf16().count().div_ceil(15) {
            assert_eq!(migrated[64 + entry * 32], ET_NAME);
            assert_eq!(migrated[65 + entry * 32], 0);
        }
    }
    drop(vol);
    let (dev, _) = RecordingDev::new(&map, &l);
    let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
    for (name, cluster) in &fixtures {
        let (_, migrated, info) = vol.dir_find_set(root, false, None, name).unwrap();
        assert_eq!(info.first_cluster, *cluster);
        for entry in 0..name.encode_utf16().count().div_ceil(15) {
            assert_eq!(&migrated[64 + entry * 32..66 + entry * 32], &[ET_NAME, 0]);
        }
    }
}

#[test]
fn repair_refuses_all_writes_when_a_checksum_valid_stream_has_no_decodable_name() {
    let (map, l) = fresh_volume(9, 3, 256);
    let (dev, _) = RecordingDev::new(&map, &l);
    let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
    let root = vol.root_cluster();
    let cluster = vol.alloc_cluster().unwrap();
    let child = vol.alloc_cluster().unwrap();
    let old_duplicate = vol.alloc_cluster().unwrap();
    let new_duplicate = vol.alloc_cluster().unwrap();
    let _unreferenced = vol.alloc_cluster().unwrap(); // would be swept without the guard
    let cb = vol.cluster_bytes() as usize;
    let child_set = legacy_file_set("CHILD", child, 4);
    let mut directory = vec![0u8; cb];
    directory[..child_set.len()].copy_from_slice(&child_set);
    vol.write_cluster(cluster, &directory).unwrap();
    let mut set = spec_file_set("A");
    set[4..6].copy_from_slice(&0x10u16.to_le_bytes()); // unknown directory
    set[40..48].copy_from_slice(&(cb as u64).to_le_bytes());
    set[52..56].copy_from_slice(&cluster.to_le_bytes());
    set[56..64].copy_from_slice(&(cb as u64).to_le_bytes());
    set[64] = 0; // stream remains readable, name entry is invalid
    recompute_set_checksum(&mut set);
    let mut root_len = None;
    // An earlier duplicate would otherwise be retired before reaching the
    // unknown directory. The preflight must stop every write globally.
    for c in [old_duplicate, new_duplicate] {
        vol.dir_append_set(root, false, &mut root_len, &legacy_file_set("DUP", c, 4)).unwrap();
    }
    vol.dir_append_set(root, false, &mut root_len, &set).unwrap();
    drop(vol);
    let before = map.lock().unwrap().clone();
    let (dev, handles) = RecordingDev::new(&map, &l);
    let _fs = ExFatFilesystem::open(Box::new(dev)).unwrap();
    assert!(handles.write_ops.lock().unwrap().is_empty());
    assert_eq!(*map.lock().unwrap(), before);
}


#[test]
fn repair_does_not_free_a_duplicate_chain_still_owned_by_another_name() {
    let (map, l) = fresh_volume(9, 3, 256);
    let (dev, _) = RecordingDev::new(&map, &l);
    let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
    let root = vol.root_cluster();
    let cb = vol.cluster_bytes() as usize;
    let shared = vol.alloc_cluster().unwrap();
    let replacement = vol.alloc_cluster().unwrap();
    let mut data = vec![0u8; cb];
    data[..4].copy_from_slice(b"keep");
    vol.write_cluster(shared, &data).unwrap();
    let mut len = None;
    for (name, cluster) in [("DUP", shared), ("DUP", replacement), ("KEEP", shared)] {
        vol.dir_append_set(root, false, &mut len, &legacy_file_set(name, cluster, 4)).unwrap();
    }
    drop(vol);
    let (dev, _) = RecordingDev::new(&map, &l);
    let mut fs = ExFatFilesystem::open(Box::new(dev)).unwrap();
    let h = fs.open(&Path::parse("/KEEP").unwrap(), OpenFlags::READ).unwrap();
    let mut bytes = [0u8; 4];
    assert_eq!(fs.read(h, &mut bytes).unwrap(), 4);
    assert_eq!(&bytes, b"keep");
    fs.close(h).unwrap();
    drop(fs);
    let (dev, _) = RecordingDev::new(&map, &l);
    let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
    assert_ne!(vol.fat_entry(shared).unwrap(), 0);
}

// A directory read fault may occur after an earlier duplicate was observed.
// Refuse the child sector only, keeping mount's root reads intact.
struct FailChildRead {
    inner: RecordingDev,
    child_lba: u64,
}
impl BlockDevice for FailChildRead {
    fn info(&self) -> BlockInfo { self.inner.info() }
    fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), BlockError> {
        self.read(lba, out)
    }
    fn write_sector(&mut self, lba: u64, data: &[u8]) -> Result<(), BlockError> {
        self.inner.write_sector(lba, data)
    }
    fn read(&mut self, start: u64, out: &mut [u8]) -> Result<(), BlockError> {
        let sectors = out.len() as u64 / self.inner.ss as u64;
        if start <= self.child_lba && self.child_lba - start < sectors {
            return Err(BlockError::ReadError);
        }
        self.inner.read(start, out)
    }
    fn write(&mut self, start: u64, data: &[u8]) -> Result<(), BlockError> {
        self.inner.write(start, data)
    }
    fn flush(&mut self) -> Result<(), SyncError> { self.inner.flush() }
}

#[test]
fn repair_preflight_repeated_directory_and_late_read_error_never_write() {
    for repeated in [true, false] {
        let (map, l) = fresh_volume(9, 3, 256);
        let (dev, _) = RecordingDev::new(&map, &l);
        let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
        let root = vol.root_cluster();
        let cb = vol.cluster_bytes();
        let child = vol.alloc_cluster().unwrap();
        vol.write_cluster(child, &vec![0; cb as usize]).unwrap();
        let old = vol.alloc_cluster().unwrap();
        let new = vol.alloc_cluster().unwrap();
        let mut len = None;
        for cluster in [old, new] {
            let set = vol.build_file_set("DUP", false, cluster, 4, 4, false).unwrap();
            vol.dir_append_set(root, false, &mut len, &set).unwrap();
        }
        let names: &[&str] = if repeated { &["DIRONE", "DIRTWO"] } else { &["DIRONE"] };
        for name in names {
            let set = vol.build_file_set(name, true, child, cb, cb, false).unwrap();
            vol.dir_append_set(root, false, &mut len, &set).unwrap();
        }
        drop(vol);
        let before = map.lock().unwrap().clone();
        let (dev, handles) = RecordingDev::new(&map, &l);
        if repeated {
            let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
            assert_eq!(vol.repair().unwrap(), 0);
        } else {
            let mut vol = ExFatVol::open(Box::new(FailChildRead {
                inner: dev,
                child_lba: l.cluster_lba(child),
            })).unwrap();
            assert_eq!(vol.repair().unwrap_err(), VfsError::Io);
        }
        assert!(handles.write_ops.lock().unwrap().is_empty());
        assert_eq!(*map.lock().unwrap(), before);
    }
}

#[test]
fn duplicate_directory_preflight_follows_the_last_same_name_entry() {
    let (map, l) = fresh_volume(9, 3, 256);
    let (dev, _) = RecordingDev::new(&map, &l);
    let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
    let root = vol.root_cluster();
    let cb = vol.cluster_bytes();
    let child = vol.alloc_cluster().unwrap();
    vol.write_cluster(child, &vec![0; cb as usize]).unwrap();
    let mut len = None;
    for name in ["SUBDIR", "subdir"] {
        let set = vol.build_file_set(name, true, child, cb, cb, false).unwrap();
        vol.dir_append_set(root, false, &mut len, &set).unwrap();
    }
    assert_eq!(vol.repair().unwrap(), 1);
    drop(vol);
    let (dev, _) = RecordingDev::new(&map, &l);
    let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
    let entries = vol.list_dir(root, false, None).unwrap();
    assert_eq!(entries.iter().filter(|e| e.name.eq_ignore_ascii_case("subdir")).count(), 1);
    assert_ne!(vol.fat_entry(child).unwrap(), 0);
}

#[test]
fn raw_append_skips_legacy_internal_end_and_remove_preserves_later_entry() {
    let (map, l) = fresh_volume(9, 3, 256);
    let (dev, _) = RecordingDev::new(&map, &l);
    let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
    let cb = vol.cluster_bytes() as usize;
    let directory = vol.alloc_cluster().unwrap();
    let old_name = "L".repeat(31);
    let old = legacy_file_set(&old_name, 0, 0);
    assert_eq!(old[128], ET_END);
    let mut raw = vec![0; cb];
    raw[..old.len()].copy_from_slice(&old);
    vol.write_cluster(directory, &raw).unwrap();
    let later = spec_file_set("LATER");
    let mut len = Some(cb as u64);
    assert_eq!(vol.dir_append_set(directory, true, &mut len, &later).unwrap(), old.len() as u64);
    assert!(vol.lookup(directory, true, len, &old_name).unwrap().is_some());
    vol.dir_remove_set(directory, true, len, &old_name).unwrap();
    assert!(vol.lookup(directory, true, len, "LATER").unwrap().is_some());
    drop(vol);
    let (dev, _) = RecordingDev::new(&map, &l);
    let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
    assert!(vol.lookup(directory, true, len, "LATER").unwrap().is_some());
}

#[test]
fn repair_retiring_legacy_duplicate_preserves_survivor_and_later_file() {
    let (map, l) = fresh_volume(9, 3, 256);
    let (dev, _) = RecordingDev::new(&map, &l);
    let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
    let root = vol.root_cluster();
    let name = "D".repeat(31);
    let mut len = None;
    let old = legacy_file_set(&name, 0, 0);
    assert_eq!(old[128], ET_END);
    for set in [old, spec_file_set(&name), spec_file_set("AFTER")] {
        vol.dir_append_set(root, false, &mut len, &set).unwrap();
    }
    assert_eq!(vol.repair().unwrap(), 1);
    drop(vol);
    let (dev, _) = RecordingDev::new(&map, &l);
    let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
    assert!(vol.lookup(root, false, None, &name).unwrap().is_some());
    assert!(vol.lookup(root, false, None, "AFTER").unwrap().is_some());
}

#[test]
fn name_entry_flag_refusals_cover_raw_cached_and_repair_paths() {
    // Legacy's first flags byte is intact; later header positions may be
    // payload. Standard entries must keep BOTH real header flags clear.
    for (legacy, flag_offset) in [(true, 65usize), (false, 65), (false, 97)] {
        for flag in [1u8, 2, 0x80, 0xff] {
            let name = if legacy { format!("{}Á", "A".repeat(15)) } else { "A".repeat(16) };
            let (map, l) = fresh_volume(9, 3, 256);
            let (dev, handles) = RecordingDev::new(&map, &l);
            let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
            let root = vol.root_cluster();
            let cb = vol.cluster_bytes() as usize;
            let child_dir = vol.alloc_cluster().unwrap();
            let child_data = vol.alloc_cluster().unwrap();
            let old_dup = vol.alloc_cluster().unwrap();
            let new_dup = vol.alloc_cluster().unwrap();
            let probe = vol.alloc_cluster().unwrap();
            let leak = vol.alloc_cluster().unwrap();
            for (c, payload) in [(child_data, b"keep"), (old_dup, b"old!"), (new_dup, b"new!")] {
                let mut bytes = vec![0u8; cb];
                bytes[..4].copy_from_slice(payload);
                vol.write_cluster(c, &bytes).unwrap();
            }
            let child = legacy_file_set("CHILD", child_data, 4);
            let mut directory = vec![0u8; cb];
            directory[..child.len()].copy_from_slice(&child);
            vol.write_cluster(child_dir, &directory).unwrap();
            let mut good = if legacy {
                legacy_file_set(&name, child_dir, cb as u64)
            } else { spec_file_set(&name) };
            good[4..6].copy_from_slice(&0x10u16.to_le_bytes());
            good[40..48].copy_from_slice(&(cb as u64).to_le_bytes());
            good[52..56].copy_from_slice(&child_dir.to_le_bytes());
            good[56..64].copy_from_slice(&(cb as u64).to_le_bytes());
            recompute_set_checksum(&mut good);
            let after = spec_file_set("AFTER");
            let mut raw = vec![0u8; cb];
            raw[..good.len()].copy_from_slice(&good);
            raw[good.len()..good.len() + after.len()].copy_from_slice(&after);
            vol.write_cluster(probe, &raw).unwrap();
            // The unmodified control, including A*15+Á's header-lookalike
            // legacy unit, is visible through the same uncached reader.
            assert_eq!(vol.lookup(probe, true, Some(cb as u64), &name).unwrap().unwrap().name, name);

            let mut bad = good;
            bad[flag_offset] = flag;
            recompute_set_checksum(&mut bad);
            if flag_offset == 97 {
                // This malformed STANDARD entry is not independently valid
                // legacy data; changing its later flags must not hide a
                // legitimate compatibility fallback in this negative case.
                let mut legacy_units = vec![b'A' as u16; 15];
                legacy_units.push(u16::from_le_bytes([ET_NAME, flag]));
                assert_ne!(fig4_name_hash(&legacy_units), u16::from_le_bytes([bad[36], bad[37]]));
            }
            raw[..bad.len()].copy_from_slice(&bad);
            vol.write_cluster(probe, &raw).unwrap();
            let mut len = None;
            for c in [old_dup, new_dup] {
                vol.dir_append_set(root, false, &mut len, &legacy_file_set("DUP", c, 4)).unwrap();
            }
            vol.dir_append_set(root, false, &mut len, &bad).unwrap();
            vol.dir_append_set(root, false, &mut len, &after).unwrap();
            let before = map.lock().unwrap().clone();
            handles.write_ops.lock().unwrap().clear();
            for (first, no_chain, dir_len) in [(probe, true, Some(cb as u64)), (root, false, None)] {
                assert!(vol.lookup(first, no_chain, dir_len, &name).unwrap().is_none());
                assert_eq!(vol.dir_find_set(first, no_chain, dir_len, &name).unwrap_err(), VfsError::NotFound);
                let entries = vol.list_dir(first, no_chain, dir_len).unwrap();
                assert!(!entries.iter().any(|e| e.name == name));
                assert!(entries.iter().any(|e| e.name == "AFTER"));
                assert_eq!(vol.dir_update_stream(first, no_chain, dir_len, &name,
                    child_dir, cb as u64, false, cb as u64).unwrap_err(), VfsError::NotFound);
                assert_eq!(vol.dir_remove_set(first, no_chain, dir_len, &name).unwrap_err(), VfsError::NotFound);
            }
            assert_eq!(vol.repair().unwrap(), 0);
            assert!(handles.write_ops.lock().unwrap().is_empty());
            assert_eq!(*map.lock().unwrap(), before);
            for c in [child_dir, child_data, old_dup, new_dup, probe, leak] {
                assert_ne!(vol.fat_entry(c).unwrap(), 0);
            }
            drop(vol);
            // Mount-time preflight must also refuse all writes despite the
            // earlier duplicate and orphan allocations; normal reads survive.
            let (dev, handles) = RecordingDev::new(&map, &l);
            let mut fs = ExFatFilesystem::open(Box::new(dev)).unwrap();
            assert!(handles.write_ops.lock().unwrap().is_empty());
            assert_eq!(*map.lock().unwrap(), before);
            assert_eq!(fs.open(&Path::parse(&format!("/{name}")).unwrap(), OpenFlags::READ).unwrap_err(), VfsError::NotFound);
            let handle = fs.open(&Path::parse("/DUP").unwrap(), OpenFlags::READ).unwrap();
            let mut bytes = [0u8; 4];
            assert_eq!(fs.read(handle, &mut bytes).unwrap(), 4);
            assert_eq!(&bytes, b"old!");
            fs.close(handle).unwrap();
            assert!(handles.write_ops.lock().unwrap().is_empty());
            assert_eq!(*map.lock().unwrap(), before);
        }
    }
}

#[test]
fn both_valid_filename_layouts_choose_spec_for_reads_repair_and_rewrite() {
    let legacy_name = format!("{}Á", "A".repeat(15));
    let spec_name = format!("{}\u{01bf}", "A".repeat(15));
    let legacy_units: Vec<u16> = legacy_name.encode_utf16().collect();
    let spec_units: Vec<u16> = spec_name.encode_utf16().collect();
    assert_ne!(legacy_units, spec_units);
    // These distinct names share this filesystem NameHash. With name_len16,
    // legacy reads unit16 at96 (C1/00); spec reads it at98 (BF/01).
    assert_eq!(fig4_name_hash(&legacy_units), 0xaaea);
    assert_eq!(fig4_name_hash(&spec_units), 0xaaea);
    let (map, l) = fresh_volume(9, 3, 256);
    let (dev, handles) = RecordingDev::new(&map, &l);
    let mut vol = ExFatVol::open(Box::new(dev)).unwrap();
    assert_eq!(vol.try_upcase_name(&legacy_name).unwrap(), legacy_units);
    assert_eq!(vol.try_upcase_name(&spec_name).unwrap(), spec_units);
    let cb = vol.cluster_bytes() as usize;
    let root = vol.root_cluster();
    let payload = vol.alloc_cluster().unwrap();
    let raw_dir = vol.alloc_cluster().unwrap();
    let mut data = vec![0u8; cb];
    data[..4].copy_from_slice(b"dual");
    vol.write_cluster(payload, &data).unwrap();
    let mut both = legacy_file_set(&legacy_name, payload, 4);
    both[98..100].copy_from_slice(&0x01bfu16.to_le_bytes());
    recompute_set_checksum(&mut both);
    assert_eq!(&both[96..100], &[ET_NAME, 0, 0xbf, 1]);
    for offset in [64, 96] { assert_eq!(&both[offset..offset + 2], &[ET_NAME, 0]); }
    assert_eq!(u16::from_le_bytes([both[36], both[37]]), fig4_name_hash(&legacy_units));
    assert_eq!(u16::from_le_bytes([both[36], both[37]]), fig4_name_hash(&spec_units));
    let mut raw = vec![0u8; cb];
    // Also prove the legacy interpretation through the real fallback with
    // only the spec payload changed to a hash mismatch; its headers remain.
    let mut legacy_only = both.clone();
    legacy_only[98..100].fill(0);
    recompute_set_checksum(&mut legacy_only);
    raw[..legacy_only.len()].copy_from_slice(&legacy_only);
    vol.write_cluster(raw_dir, &raw).unwrap();
    assert_eq!(vol.lookup(raw_dir, true, Some(cb as u64), &legacy_name).unwrap().unwrap().name, legacy_name);
    assert!(vol.lookup(raw_dir, true, Some(cb as u64), &spec_name).unwrap().is_none());
    raw[..both.len()].copy_from_slice(&both);
    vol.write_cluster(raw_dir, &raw).unwrap();
    let mut len = None;
    vol.dir_append_set(root, false, &mut len, &both).unwrap();
    // Publish the raw fixture directory too: healthy repair must preserve
    // both paths and their shared payload, with no fixture-only orphan.
    let dir = vol.build_file_set("RAW", true, raw_dir, cb as u64, cb as u64, true).unwrap();
    vol.dir_append_set(root, false, &mut len, &dir).unwrap();
    for (first, no_chain, dir_len) in [(raw_dir, true, Some(cb as u64)), (root, false, None)] {
        assert_eq!(vol.lookup(first, no_chain, dir_len, &spec_name).unwrap().unwrap().name, spec_name);
        assert!(vol.lookup(first, no_chain, dir_len, &legacy_name).unwrap().is_none());
        assert_eq!(vol.dir_find_set(first, no_chain, dir_len, &spec_name).unwrap().1, both);
        assert_eq!(vol.dir_find_set(first, no_chain, dir_len, &legacy_name).unwrap_err(), VfsError::NotFound);
        let entries = vol.list_dir(first, no_chain, dir_len).unwrap();
        assert!(entries.iter().any(|e| e.name == spec_name));
        assert!(!entries.iter().any(|e| e.name == legacy_name));
    }
    handles.write_ops.lock().unwrap().clear();
    let before = map.lock().unwrap().clone();
    assert_eq!(vol.repair().unwrap(), 0);
    assert!(handles.write_ops.lock().unwrap().is_empty());
    assert_eq!(*map.lock().unwrap(), before);
    // A real stream update must preserve the spec name bytes, rather than
    // migrate the alternative legacy interpretation into a different name.
    vol.dir_update_stream(root, false, None, &spec_name, payload, 4, false, 4).unwrap();
    assert!(!handles.write_ops.lock().unwrap().is_empty());
    let rewritten = vol.dir_find_set(root, false, None, &spec_name).unwrap().1;
    assert_eq!(&rewritten[64..], &both[64..]);
    let spec_writer = vol.build_file_set(&spec_name, false, payload, 4, 4, false).unwrap();
    assert_eq!(&rewritten[64..], &spec_writer[64..]);
    drop(vol);
    let (dev, handles) = RecordingDev::new(&map, &l);
    let mut fs = ExFatFilesystem::open(Box::new(dev)).unwrap();
    assert!(handles.write_ops.lock().unwrap().is_empty());
    for prefix in ["", "RAW/"] {
        let path = Path::parse(&format!("/{prefix}{spec_name}")).unwrap();
        let handle = fs.open(&path, OpenFlags::READ).unwrap();
        let mut bytes = [0u8; 4];
        assert_eq!(fs.read(handle, &mut bytes).unwrap(), 4);
        assert_eq!(&bytes, b"dual");
        fs.close(handle).unwrap();
        let alternative = Path::parse(&format!("/{prefix}{legacy_name}")).unwrap();
        assert_eq!(fs.open(&alternative, OpenFlags::READ).unwrap_err(), VfsError::NotFound);
    }
    drop(fs);
    let (dev, handles) = RecordingDev::new(&map, &l);
    let mut remount = ExFatVol::open(Box::new(dev)).unwrap();
    assert_eq!(remount.repair().unwrap(), 0);
    assert!(handles.write_ops.lock().unwrap().is_empty());
    assert_eq!(remount.dir_find_set(root, false, None, &spec_name).unwrap().1[64..], rewritten[64..]);
    assert!(remount.lookup(root, false, None, &legacy_name).unwrap().is_none());
}
