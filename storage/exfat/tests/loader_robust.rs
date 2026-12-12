//! Regression tests for the STORAGE-3 review MUST (Dwight, conv-f67642) and
//! god's follow-ups (conv-2ec3f8).
//!
//! MUST: `dir_cache_load` used to read `le16(set, 36)` (the stream NameHash
//! slot) for every checksum-valid set. A primary with SecondaryCount 0 makes
//! the set exactly 32 bytes, so that offset does not exist and `le16` indexes
//! without a bounds check. `ExFatVol::open` primes the root cache through
//! that loader, so one such benign entry aborted the whole mount. The fix
//! reads the hash only for a set `interpret_file_set` accepts (>= 96 bytes),
//! the same rule the append path already used; the raw parser never read
//! offset 36 on a short set, which is why only the cached loader had the bug.
//!
//! Residual: a directory with no end-of-directory marker must not be served
//! from the cache with `end_off == raw.len()` (an append would write past the
//! buffer); leaving it uncached makes the raw append path return Io.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use aios_exfat::format::{layout, write_volume};
use aios_exfat::{ExFatFilesystem, ExFatVol};
use aios_storage_block::{BlockDevice, BlockError, BlockInfo, SyncError};
use aios_vfs::{FileSystem, OpenFlags, Path, VfsError};

/// A sparse block device over a shared sector map: unwritten sectors read as
/// zeroes. The map is shared, so a test can mount, mutate the medium behind
/// the driver's back, and remount (same shape as write_path.rs's `Sparse`).
struct Sparse {
    ss: u32,
    sectors: u64,
    map: Arc<Mutex<BTreeMap<u64, Vec<u8>>>>,
}

impl BlockDevice for Sparse {
    fn info(&self) -> BlockInfo {
        BlockInfo {
            sector_size: self.ss,
            sector_count: self.sectors,
        }
    }
    fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), BlockError> {
        if out.len() != self.ss as usize {
            return Err(BlockError::InvalidArg);
        }
        if lba >= self.sectors {
            return Err(BlockError::OutOfBounds);
        }
        match self.map.lock().unwrap().get(&lba) {
            Some(s) => out.copy_from_slice(s),
            None => out.fill(0),
        }
        Ok(())
    }
    fn write_sector(&mut self, lba: u64, data: &[u8]) -> Result<(), BlockError> {
        if data.len() != self.ss as usize {
            return Err(BlockError::InvalidArg);
        }
        if lba >= self.sectors {
            return Err(BlockError::OutOfBounds);
        }
        self.map.lock().unwrap().insert(lba, data.to_vec());
        Ok(())
    }
    fn flush(&mut self) -> Result<(), SyncError> {
        Ok(())
    }
}

/// Set checksum (spec Figure 2) over one 32-byte entry, skipping the
/// SetChecksum field (bytes 2..4). `ondisk` is crate-private, so the test
/// carries the four-line algorithm itself.
fn set_checksum_32(entry: &[u8; 32]) -> u16 {
    let mut c: u16 = 0;
    for (i, &b) in entry.iter().enumerate() {
        if i == 2 || i == 3 {
            continue;
        }
        c = c.rotate_right(1).wrapping_add(b as u16);
    }
    c
}

fn rw_create() -> OpenFlags {
    OpenFlags {
        read: true,
        write: true,
        create: true,
        truncate: false,
    }
}

/// Read the root directory cluster of `l` out of the shared medium.
fn read_root(map: &Arc<Mutex<BTreeMap<u64, Vec<u8>>>>, l: &aios_exfat::format::Layout) -> Vec<u8> {
    let ss = l.ss as usize;
    let mut root = vec![0u8; l.cluster_bytes as usize];
    let mut dev = Sparse {
        ss: ss as u32,
        sectors: l.volume_length,
        map: map.clone(),
    };
    for i in 0..l.spc {
        dev.read_sector(l.cluster_lba(l.root_cluster) + i, &mut root[i as usize * ss..(i as usize + 1) * ss])
            .unwrap();
    }
    root
}

/// Write the root directory cluster back to the shared medium.
fn write_root(map: &Arc<Mutex<BTreeMap<u64, Vec<u8>>>>, l: &aios_exfat::format::Layout, root: &[u8]) {
    let ss = l.ss as usize;
    let mut dev = Sparse {
        ss: ss as u32,
        sectors: l.volume_length,
        map: map.clone(),
    };
    for i in 0..l.spc {
        dev.write_sector(
            l.cluster_lba(l.root_cluster) + i,
            &root[i as usize * ss..(i as usize + 1) * ss],
        )
        .unwrap();
    }
}

#[test]
fn mount_survives_a_checksum_valid_32_byte_primary_in_root() {
    let l = layout(9, 3, 256);
    let map: Arc<Mutex<BTreeMap<u64, Vec<u8>>>> = Arc::new(Mutex::new(BTreeMap::new()));
    let mk = |map: &Arc<Mutex<BTreeMap<u64, Vec<u8>>>>| Sparse {
        ss: l.ss as u32,
        sectors: l.volume_length,
        map: map.clone(),
    };
    write_volume(&mut mk(&map), &l, 0x1234_5678).unwrap();

    // Two real files first, so the root holds real entry sets behind the
    // bitmap (0x81) and up-case (0x82) entries.
    {
        let mut fs = ExFatFilesystem::open(Box::new(mk(&map))).unwrap();
        for name in ["A.TXT", "B.TXT"] {
            let h = fs
                .open(&Path::parse(&format!("/{name}")).unwrap(), rw_create())
                .unwrap();
            let data = format!("hello {name}");
            assert_eq!(fs.write(h, data.as_bytes()).unwrap(), data.len());
            fs.close(h).unwrap();
        }
    }

    // Overwrite the root's end-of-directory marker with a benign in-use
    // primary: EntryType 0x85, SecondaryCount 0, valid set checksum -- a set
    // of exactly 32 bytes, the shape that used to panic the loader at mount.
    let mut root = read_root(&map, &l);
    let cb = l.cluster_bytes as usize;
    let mut marker = None;
    let mut i = 64;
    while i + 32 <= cb {
        if root[i] == 0 {
            marker = Some(i);
            break;
        }
        i += 32;
    }
    let marker = marker.expect("a written root ends with an end-of-directory marker");
    let mut entry = [0u8; 32];
    entry[0] = 0x85; // ET_FILE with the InUse bit set
    entry[1] = 0; // SecondaryCount 0 -> the set is exactly these 32 bytes
    let ck = set_checksum_32(&entry);
    entry[2..4].copy_from_slice(&ck.to_le_bytes());
    root[marker..marker + 32].copy_from_slice(&entry);
    write_root(&map, &l, &root);

    // Remount: must not panic; the short set is skipped and the two real
    // files are still listed, found and stat-able.
    let mut fs = ExFatFilesystem::open(Box::new(mk(&map)))
        .expect("mount with a checksum-valid 32-byte primary must not panic");
    let mut names: Vec<String> = fs
        .read_dir(&Path::root())
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    names.sort();
    assert_eq!(names, ["A.TXT", "B.TXT"]);
    assert!(fs.stat(&Path::parse("/A.TXT").unwrap()).is_ok());
    assert!(fs.stat(&Path::parse("/C.TXT").unwrap()).is_err());

    // Same at the ExFatVol layer: open() primes the same root loader.
    let mut vol = ExFatVol::open(Box::new(mk(&map)))
        .expect("vol mount with a checksum-valid 32-byte primary must not panic");
    let root_cluster = l.root_cluster;
    assert!(vol.lookup(root_cluster, false, None, "A.TXT").unwrap().is_some());
    assert!(vol.lookup(root_cluster, false, None, "C.TXT").unwrap().is_none());
    assert_eq!(vol.list_dir(root_cluster, false, None).unwrap().len(), 2);
}

#[test]
fn dir_without_end_marker_refuses_append_instead_of_appending_past_the_buffer() {
    let l = layout(9, 3, 256);
    let map: Arc<Mutex<BTreeMap<u64, Vec<u8>>>> = Arc::new(Mutex::new(BTreeMap::new()));
    let mk = |map: &Arc<Mutex<BTreeMap<u64, Vec<u8>>>>| Sparse {
        ss: l.ss as u32,
        sectors: l.volume_length,
        map: map.clone(),
    };
    write_volume(&mut mk(&map), &l, 0x1234_5678).unwrap();

    // Trash everything behind the bitmap/up-case entries with 0xFF: every
    // "entry" is in-use with SecondaryCount 0xFF, so no end marker exists.
    let mut root = read_root(&map, &l);
    for b in root[64..].iter_mut() {
        *b = 0xFF;
    }
    write_root(&map, &l, &root);

    let mut vol = ExFatVol::open(Box::new(mk(&map))).expect("markerless root still mounts");
    // A dummy 96-byte file set: content is irrelevant, the append must fail
    // before any write. On the cached path this used to mean appending at
    // raw.len() (past the buffer, after growing); it must be Io like the
    // raw path.
    let set = vec![0x85u8; 96];
    let mut dir_len = None;
    let r = vol.dir_append_set(l.root_cluster, false, &mut dir_len, &set);
    assert_eq!(r.unwrap_err(), VfsError::Io);
}
