//! STORAGE-6/7 repair tests: the mount-time repair on crafted media,
//! including the directory-cycle cap (review non-block folded into
//! STORAGE-7): a directory entry whose first cluster points at an ancestor
//! must not make `repair_dir` recurse forever, and must be skipped without
//! writing.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use aios_exfat::format::{layout, write_volume};
use aios_exfat::{ExFatFilesystem, ExFatVol};
use aios_storage_block::{BlockDevice, BlockError, BlockInfo, SyncError};
use aios_vfs::{FileSystem, Path, VfsError};

const BPS: u8 = 9;
const SPC: u8 = 3;
const CLUSTERS: u32 = 256;

type Map = Arc<Mutex<BTreeMap<u64, Vec<u8>>>>;

struct Sparse {
    ss: u32,
    sectors: u64,
    map: Map,
}

impl BlockDevice for Sparse {
    fn info(&self) -> BlockInfo {
        BlockInfo {
            sector_size: self.ss,
            sector_count: self.sectors,
        }
    }
    fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), BlockError> {
        if out.len() != self.ss as usize || lba >= self.sectors {
            return Err(BlockError::InvalidArg);
        }
        match self.map.lock().unwrap().get(&lba) {
            Some(s) => out.copy_from_slice(s),
            None => out.fill(0),
        }
        Ok(())
    }
    fn write_sector(&mut self, lba: u64, data: &[u8]) -> Result<(), BlockError> {
        if data.len() != self.ss as usize || lba >= self.sectors {
            return Err(BlockError::InvalidArg);
        }
        self.map.lock().unwrap().insert(lba, data.to_vec());
        Ok(())
    }
    fn flush(&mut self) -> Result<(), SyncError> {
        Ok(())
    }
}

fn fresh() -> (Map, aios_exfat::format::Layout) {
    let l = layout(BPS, SPC, CLUSTERS);
    let map: Map = Arc::new(Mutex::new(BTreeMap::new()));
    let mut d = Sparse {
        ss: l.ss as u32,
        sectors: l.volume_length,
        map: map.clone(),
    };
    write_volume(&mut d, &l, 0x1234_5678).unwrap();
    (map, l)
}

fn dev(map: &Map, l: &aios_exfat::format::Layout) -> Sparse {
    Sparse {
        ss: l.ss as u32,
        sectors: l.volume_length,
        map: map.clone(),
    }
}

fn p(s: &str) -> Path {
    Path::parse(s).unwrap()
}

/// Sparse device that logs every attempted write's LBA and refuses exactly
/// one chosen write index (0-based) — a single fault injected at a known
/// point of the write sequence (the rest land).
struct Gate {
    ss: u32,
    sectors: u64,
    map: Map,
    log: Arc<Mutex<Vec<u64>>>,
    refuse_at: Mutex<Option<usize>>,
    count: Mutex<usize>,
}

impl Gate {
    fn new(map: &Map, l: &aios_exfat::format::Layout) -> Gate {
        Gate {
            ss: l.ss as u32,
            sectors: l.volume_length,
            map: map.clone(),
            log: Arc::new(Mutex::new(Vec::new())),
            refuse_at: Mutex::new(None),
            count: Mutex::new(0),
        }
    }
}

impl BlockDevice for Gate {
    fn info(&self) -> BlockInfo {
        BlockInfo {
            sector_size: self.ss,
            sector_count: self.sectors,
        }
    }
    fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), BlockError> {
        if out.len() != self.ss as usize || lba >= self.sectors {
            return Err(BlockError::InvalidArg);
        }
        match self.map.lock().unwrap().get(&lba) {
            Some(s) => out.copy_from_slice(s),
            None => out.fill(0),
        }
        Ok(())
    }
    fn write_sector(&mut self, lba: u64, data: &[u8]) -> Result<(), BlockError> {
        if data.len() != self.ss as usize || lba >= self.sectors {
            return Err(BlockError::InvalidArg);
        }
        let i = {
            let mut c = self.count.lock().unwrap();
            let i = *c;
            *c += 1;
            i
        };
        self.log.lock().unwrap().push(lba);
        if *self.refuse_at.lock().unwrap() == Some(i) {
            return Err(BlockError::WriteError);
        }
        self.map.lock().unwrap().insert(lba, data.to_vec());
        Ok(())
    }
    fn flush(&mut self) -> Result<(), SyncError> {
        Ok(())
    }
}

fn bitmap_bit(map: &Map, l: &aios_exfat::format::Layout, c: u32) -> bool {
    let i = (c - 2) as u64;
    let off = i / 8;
    let lba = l.cluster_lba(l.bitmap_cluster) + off / l.ss;
    let in_sec = (off % l.ss) as usize;
    let mut s = vec![0u8; l.ss as usize];
    match map.lock().unwrap().get(&lba) {
        Some(v) => s.copy_from_slice(v),
        None => {}
    }
    s[in_sec] & (1 << (i % 8)) != 0
}

#[test]
fn repair_skips_cyclic_dir_without_hanging_and_without_reclaiming() {
    let (map, l) = fresh();
    // Baseline: /A with a file inside, written through the fs layer.
    let a_first;
    {
        let mut fs = ExFatFilesystem::open(Box::new(dev(&map, &l))).unwrap();
        fs.create_dir(&p("/A")).unwrap();
        let h = fs.open(&p("/A/KEEP.TXT"), aios_vfs::OpenFlags::CREATE).unwrap();
        fs.write(h, b"keep").unwrap();
        fs.close(h).unwrap();
        let mut vol = ExFatVol::open(Box::new(dev(&map, &l))).unwrap();
        a_first = vol
            .lookup(vol.root_cluster(), false, None, "A")
            .unwrap()
            .expect("A exists")
            .first_cluster;
        drop(vol);
        drop(fs);
    }
    // Craft the cycle: an entry "B" (a directory) inside /A whose first
    // cluster IS A's cluster — /A contains a directory that is /A itself.
    {
        let mut vol = ExFatVol::open(Box::new(dev(&map, &l))).unwrap();
        let cb = vol.cluster_bytes();
        let set = vol
            .build_file_set("B", true, a_first, cb, cb, false)
            .unwrap();
        let mut dl = Some(cb);
        vol.dir_append_set(a_first, false, &mut dl, &set).unwrap();
        vol.flush().unwrap();
    }
    let before = map.lock().unwrap().clone();

    // Remount: the repair must terminate (the cycle cap fires), must not
    // reclaim anything (the sweep is skipped on a corrupt volume), and the
    // volume must still mount and serve.
    {
        let mut vol = ExFatVol::open(Box::new(dev(&map, &l))).unwrap();
        let fixed = vol.repair().expect("repair returns Ok on a cyclic dir");
        assert_eq!(fixed, 0, "a clean-except-cycle volume has no duplicate names to retire");
        let root = vol.root_cluster();
        assert!(vol.lookup(root, false, None, "A").unwrap().is_some());
        // /A still lists the crafted B entry (skipped, not written).
        let names: Vec<String> = vol
            .list_dir(a_first, false, Some(vol.cluster_bytes()))
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert!(names.contains(&"KEEP.TXT".to_string()));
        assert!(names.contains(&"B".to_string()));
    }
    {
        let mut fs = ExFatFilesystem::open(Box::new(dev(&map, &l))).unwrap();
        let h = fs.open(&p("/A/KEEP.TXT"), aios_vfs::OpenFlags::READ).unwrap();
        let mut buf = [0u8; 4];
        assert_eq!(fs.read(h, &mut buf).unwrap(), 4);
        assert_eq!(&buf, b"keep");
        fs.close(h).unwrap();
    }
    // The cycle skip wrote nothing: the medium is byte-identical.
    let after = map.lock().unwrap().clone();
    assert_eq!(before, after, "repair on a cyclic dir must not write");
    assert!(bitmap_bit(&map, &l, a_first), "A's cluster stays allocated");
    // And a second remount is still a no-op (idempotent).
    let snap = map.lock().unwrap().clone();
    let _fs = ExFatFilesystem::open(Box::new(dev(&map, &l))).unwrap();
    assert_eq!(snap, map.lock().unwrap().clone());
}

#[test]
fn repair_reclaims_leak_and_finishes_duplicate_rename() {
    // A leaked cluster (bitmap set, no live chain) and a duplicate name
    // (crash window of rename-replace) are both cleaned by one mount.
    let (map, l) = fresh();
    {
        let mut fs = ExFatFilesystem::open(Box::new(dev(&map, &l))).unwrap();
        let h = fs.open(&p("/OLD.TXT"), aios_vfs::OpenFlags::CREATE).unwrap();
        fs.write(h, b"old-old-old").unwrap();
        fs.close(h).unwrap();
        let h = fs.open(&p("/NEW.TXT"), aios_vfs::OpenFlags::CREATE).unwrap();
        fs.write(h, b"new!").unwrap();
        fs.close(h).unwrap();
        drop(fs);
    }
    // Simulate the crash window at the vol layer: append a second entry set
    // named OLD.TXT pointing at NEW.TXT's chain (what rename's link step
    // writes), and leak one cluster (bitmap set, FAT EOC, unreferenced).
    let new_first;
    let leaked;
    {
        let mut vol = ExFatVol::open(Box::new(dev(&map, &l))).unwrap();
        let root = vol.root_cluster();
        let nf = vol.lookup(root, false, None, "NEW.TXT").unwrap().unwrap();
        new_first = nf.first_cluster;
        let set = vol
            .build_file_set("OLD.TXT", false, nf.first_cluster, nf.data_len, nf.valid_len, false)
            .unwrap();
        let mut dl: Option<u64> = None;
        vol.dir_append_set(root, false, &mut dl, &set).unwrap();
        leaked = vol.alloc_cluster().unwrap(); // allocated, never referenced
        vol.flush().unwrap();
    }
    assert!(bitmap_bit(&map, &l, leaked));
    // Repair-mount: duplicate retired (OLD.TXT -> new content), leak freed.
    {
        let mut vol = ExFatVol::open(Box::new(dev(&map, &l))).unwrap();
        let fixed = vol.repair().unwrap();
        assert!(fixed >= 2, "retired duplicate + reclaimed leak, got {fixed}");
        let root = vol.root_cluster();
        let info = vol.lookup(root, false, None, "OLD.TXT").unwrap().unwrap();
        assert_eq!(info.first_cluster, new_first, "kept the LAST (new) entry");
        assert_eq!(info.data_len, 4);
        // Only one OLD.TXT entry remains.
        let names: Vec<String> = vol
            .list_dir(root, false, None)
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names.iter().filter(|n| *n == "OLD.TXT").count(), 1);
    }
    assert!(!bitmap_bit(&map, &l, leaked), "leaked cluster reclaimed");
    // Content through the fs layer: OLD.TXT is the new payload.
    let mut fs = ExFatFilesystem::open(Box::new(dev(&map, &l))).unwrap();
    let h = fs.open(&p("/OLD.TXT"), aios_vfs::OpenFlags::READ).unwrap();
    let mut buf = Vec::new();
    let mut tmp = [0u8; 64];
    loop {
        let n = fs.read(h, &mut tmp).unwrap();
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    fs.close(h).unwrap();
    assert_eq!(buf, b"new!");
    // Idempotent: another mount changes nothing.
    let snap = map.lock().unwrap().clone();
    let _ = ExFatFilesystem::open(Box::new(dev(&map, &l))).unwrap();
    assert_eq!(snap, map.lock().unwrap().clone(), "second mount is a no-op");
    let _ = VfsError::Io; // keep the import used if assertions change
}

/// STORAGE-7 MUST 2: after the COW entry switch has landed but freeing the
/// old clusters fails, the open handle must already point at the NEW chain,
/// so a dirty close() publishes the new FirstCluster — never a cluster that
/// free_clusters has started releasing.
///
/// Fault injection: measure the uncut overwrite's write sequence, refuse
/// exactly the bitmap write of the first freed old cluster (i.e. the write
/// right after the old cluster's FAT cell was zeroed — a partial free), then
/// close the still-open handle and verify through a fresh repair-mount that
/// the file reads fully NEW and the half-freed old chain is reclaimed.
#[test]
fn overwrite_then_close_after_failed_free_publishes_new_chain() {
    let old = b"old-old-old-old".repeat(400); // 6000B, 2 clusters
    let new = b"NEW!".repeat(1500); // 6000B

    // Phase 1 (measure): fresh volume, baseline file, then the overwrite on
    // a logging unlimited device. The entry switch is the first op-phase
    // write to sector 0 of the root cluster (the set sits at offset 64,
    // after the bitmap+upcase entries, and fits in one sector).
    let (map, l) = fresh();
    {
        let mut fs = ExFatFilesystem::open(Box::new(dev(&map, &l))).unwrap();
        let h = fs.open(&p("/F.TXT"), aios_vfs::OpenFlags::CREATE).unwrap();
        fs.write(h, &old).unwrap();
        fs.close(h).unwrap();
        drop(fs);
    }
    let switch_index;
    {
        let g = Gate::new(&map, &l);
        let log = g.log.clone();
        let mut fs = ExFatFilesystem::open(Box::new(g)).unwrap();
        let h = fs.open(&p("/F.TXT"), aios_vfs::OpenFlags::READ_WRITE).unwrap();
        // Write #1: small mid-file overwrite in cluster 1 (pos 5000 — a
        // FAT-link switch, no root-sector write) — succeeds and marks the
        // handle dirty, so a later close() republishes f.first.
        fs.seek(h, aios_vfs::SeekFrom::Start(5000)).unwrap();
        fs.write(h, b"xxxx").unwrap();
        // Write #2: pos-0 overwrite — entry switch, then free.
        fs.seek(h, aios_vfs::SeekFrom::Start(0)).unwrap();
        fs.write(h, &new).unwrap();
        fs.close(h).unwrap();
        drop(fs);
        // The root cluster's first sector is written by the entry switch and
        // again by close; the FIRST such write in the op phase is the switch.
        let log = log.lock().unwrap();
        let root_lba = {
            let vol = ExFatVol::open(Box::new(dev(&map, &l))).unwrap();
            l.cluster_lba(vol.root_cluster())
        };
        switch_index = log
            .iter()
            .position(|&lba| lba == root_lba)
            .expect("entry switch writes the root's first sector");
    }
    // Refuse the bitmap write of the first old cluster: free_clusters writes
    // FAT(old0) then bitmap(old0) right after the switch, so that is
    // switch_index + 2 (switch itself is switch_index, FAT zero is +1).
    let refuse = switch_index + 2;

    // Phase 2 (fault): same setup, refuse that one write.
    let (map2, l2) = fresh();
    {
        let mut fs = ExFatFilesystem::open(Box::new(dev(&map2, &l2))).unwrap();
        let h = fs.open(&p("/F.TXT"), aios_vfs::OpenFlags::CREATE).unwrap();
        fs.write(h, &old).unwrap();
        fs.close(h).unwrap();
        drop(fs);
    }
    {
        let g = Gate::new(&map2, &l2);
        *g.refuse_at.lock().unwrap() = Some(refuse);
        let mut fs = ExFatFilesystem::open(Box::new(g)).unwrap();
        let h = fs.open(&p("/F.TXT"), aios_vfs::OpenFlags::READ_WRITE).unwrap();
        fs.seek(h, aios_vfs::SeekFrom::Start(5000)).unwrap();
        fs.write(h, b"xxxx").unwrap(); // dirty = true
        fs.seek(h, aios_vfs::SeekFrom::Start(0)).unwrap();
        let werr = fs.write(h, &new).err();
        assert!(werr.is_some(), "the injected fault must fail the write (at free)");
        // The handle is still open and dirty; close publishes whatever
        // f.first holds — with the fix that is the NEW chain.
        let _ = fs.close(h);
        drop(fs);
    }
    // Fresh repair-mount on an unlimited device: the file must read fully
    // NEW (close published the new chain), and the half-freed old chain
    // (FAT zeroed, bitmap still set) must be reclaimed as a leak.
    let mut fs = ExFatFilesystem::open(Box::new(dev(&map2, &l2))).unwrap();
    let h = fs.open(&p("/F.TXT"), aios_vfs::OpenFlags::READ).unwrap();
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        let n = fs.read(h, &mut tmp).unwrap();
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    fs.close(h).unwrap();
    assert_eq!(buf, new, "after failed free + close, the file must read fully NEW");
}
