//! STORAGE-5: power-cut crash-consistency harness for the exFAT write path.
//!
//! A fault-injecting block device lets the first N sector writes land and
//! refuses every later one (the machine loses power at that point; reads
//! still see whatever landed, so a remount sees exactly the surviving
//! bytes). For every op — create+write+close, append-grow (write) on an
//! existing file, rename with atomic replace, remove — the harness runs
//! the op at EVERY cut point N = 0..=total_writes, then remounts on a clean
//! device over the same medium and checks the crash-consistency invariants:
//!
//!   (a) the volume still mounts;
//!   (b) every file is either its old or its new content — never torn
//!       (a length that matches neither, or unreadable bytes inside a
//!       named file), never orphaned (an in-use entry whose chain is gone);
//!   (c) no cluster is both free in the allocation bitmap and part of a
//!       live chain (bitmap vs FAT coherence), checked on the raw medium.
//!
//! The write path's rule is device-first ordering (metadata caches are
//! updated only after the device write lands), so every cut point must
//! leave one of the safe states. Anything else is a bug this test fails on.
//!
//! Run with `--nocapture` to see the ops x cut-points x outcome table.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use aios_exfat::format::{layout, write_volume, Layout};
use aios_exfat::{ExFatFilesystem, ExFatVol, FileInfo};
use aios_storage_block::{BlockDevice, BlockError, BlockInfo, SyncError};
use aios_vfs::{FileSystem, OpenFlags, Path, SeekFrom, VfsError};

const BPS: u8 = 9; // 512-byte sectors
const SPC: u8 = 3; // 8 sectors = 4 KiB clusters
const CLUSTERS: u32 = 256;
const FAT_EOC: u32 = 0xFFFF_FFFF;
const SERIAL: u32 = 0x1234_5678;

type Map = Arc<Mutex<BTreeMap<u64, Vec<u8>>>>;

/// Sparse sector map over shared memory, plus an optional write budget:
/// the first `budget` `write_sector` calls land, every later one is
/// refused with `WriteError` (the power cut). `budget < 0` means unlimited.
struct Dev {
    ss: u32,
    sectors: u64,
    map: Map,
    budget: Mutex<i64>,
    landed: Arc<Mutex<u64>>,
}

impl Dev {
    fn new(map: &Map, l: &Layout, budget: i64, landed: Arc<Mutex<u64>>) -> Dev {
        Dev {
            ss: l.ss as u32,
            sectors: l.volume_length,
            map: map.clone(),
            budget: Mutex::new(budget),
            landed,
        }
    }
}

impl BlockDevice for Dev {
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
        let mut b = self.budget.lock().unwrap();
        if *b == 0 {
            // Power is gone: the write is lost.
            return Err(BlockError::WriteError);
        }
        if *b > 0 {
            *b -= 1;
        }
        *self.landed.lock().unwrap() += 1;
        self.map.lock().unwrap().insert(lba, data.to_vec());
        Ok(())
    }
    fn flush(&mut self) -> Result<(), SyncError> {
        Ok(())
    }
}

fn fresh() -> (Map, Layout) {
    let l = layout(BPS, SPC, CLUSTERS);
    let map: Map = Arc::new(Mutex::new(BTreeMap::new()));
    let landed = Arc::new(Mutex::new(0u64));
    let mut d = Dev::new(&map, &l, -1, landed);
    write_volume(&mut d, &l, SERIAL).unwrap();
    (map, l)
}

fn pat(seed: u32, len: usize) -> Vec<u8> {
    (0..len as u32)
        .map(|i| ((i.wrapping_mul(seed).wrapping_add(7)) & 0xFF) as u8)
        .collect()
}

fn p(s: &str) -> Path {
    Path::parse(s).unwrap()
}

fn create_file(fs: &mut ExFatFilesystem, path: &str, payload: &[u8]) {
    let h = fs.open(&p(path), OpenFlags::CREATE).unwrap();
    assert_eq!(fs.write(h, payload).unwrap(), payload.len());
    fs.close(h).unwrap();
}

fn read_all(fs: &mut ExFatFilesystem, path: &str) -> Vec<u8> {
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Create,
    Append,
    RenameReplace,
    Remove,
    /// STORAGE-7: overwrite at offset 0 (touches the file's first cluster,
    /// across the cluster boundary) — copy-on-write, entry-switch commit.
    OverwriteStart,
    /// Overwrite mid-file across the cluster boundary (not the first
    /// cluster) — FAT-link switch commit.
    OverwriteMid,
    /// Overwrite inside a NoFatChain (contiguous) file — whole-allocation
    /// COW, entry switch also clears the NoFatChain bit.
    OverwriteNoChain,
    /// Overwrite at offset 0 of a file whose entry set STRADDLES a sector
    /// boundary (crafted to start at chain offset 4064 = sector 7 + 32B of
    /// an 8-sector cluster, so the checksum lands in one sector and
    /// FirstCluster in the next) — the entry commit must then be
    /// link-then-unlink (append new set + retire old), not an in-place
    /// rewrite.
    OverwriteStraddle,
    /// Overwrite mid-file NOT touching the first cluster (F.TXT 8192B,
    /// [5000,6000) — cluster index 1 only) — the commit is the
    /// predecessor's FAT link, not the entry.
    OverwriteTail,
    /// Overwrite at pos 0 of /D/S.TXT whose entry set straddles a sector
    /// boundary (crafted at chain offset 480 of the subdirectory D) AND
    /// whose directory's end marker sits at the grow slot E=4000, so the
    /// replacement append grows D past its published 4096 length (the set
    /// ends exactly on L; the new end marker is the first entry of the new
    /// cluster).
    SubStraddle4000,
    /// Same, with the end marker at E=4032 (the replacement set crosses the
    /// published length L=4096).
    SubStraddle4032,
    /// Same, with the end marker at E=4064 (replacement set crosses L).
    SubStraddle4064,
    /// Append-then-close on /D/S.TXT (entry set straddling at offset 480):
    /// the close republishes the set, and that commit must itself be
    /// crash-atomic (the straddling-close case).
    CloseStraddleSub,
    /// STORAGE-8: /D's OWN entry set straddles a sector boundary in the root
    /// (crafted at chain offset 480), and /D is padded to the grow slot
    /// E=4064. Creating /D/X.TXT grows /D, so dir_append_published must
    /// publish the new DataLength into /D's straddling entry — that publish
    /// must be crash-atomic (a torn publish deletes /D and its subtree).
    SubdirEntryStraddle,
    /// STORAGE-8: same straddling /D entry; rename /OLD.TXT -> /D/NEW.TXT
    /// appends into /D (growing it), so the rename's publish of /D's new
    /// length hits the same straddling entry.
    RenameIntoStraddleParent,
}

const OPS: [Op; 15] = [
    Op::Create,
    Op::Append,
    Op::RenameReplace,
    Op::Remove,
    Op::OverwriteStart,
    Op::OverwriteMid,
    Op::OverwriteNoChain,
    Op::OverwriteStraddle,
    Op::OverwriteTail,
    Op::SubStraddle4000,
    Op::SubStraddle4032,
    Op::SubStraddle4064,
    Op::CloseStraddleSub,
    Op::SubdirEntryStraddle,
    Op::RenameIntoStraddleParent,
];

fn payloads(op: Op) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    // (old, new, extra) per op; names are fixed below.
    match op {
        Op::Create => (vec![], pat(11, 5000), vec![]),          // NEW.TXT: absent -> 5000B
        Op::Append => (pat(3, 100), pat(3, 100), pat(5, 5000)),  // A.TXT: 100B -> 100B+5000B
        Op::RenameReplace => (pat(13, 300), pat(11, 5000), vec![]), // OLD.TXT: 300B -> replaced by NEW.TXT's 5000B
        Op::Remove => (pat(17, 5000), vec![], vec![]),           // DEL.TXT: 5000B -> gone
        Op::OverwriteStart => (pat(21, 5000), pat(22, 5000), vec![]), // F.TXT: 5000B -> 5000B at pos 0
        Op::OverwriteMid => {
            // F.TXT: 8192B (2 clusters); overwrite [3000, 5000) — crosses the
            // 4096 boundary, mid-file.
            let old = pat(23, 8192);
            let mut new = old.clone();
            new[3000..5000].copy_from_slice(&pat(24, 2000));
            (old, new, pat(24, 2000))
        }
        Op::OverwriteNoChain => {
            // N.TXT: NoFatChain contiguous 8192B; overwrite [500, 1500).
            let old = pat(25, 8192);
            let mut new = old.clone();
            new[500..1500].copy_from_slice(&pat(26, 1000));
            (old, new, pat(26, 1000))
        }
        Op::OverwriteStraddle => (pat(29, 5000), pat(30, 5000), vec![]), // S.TXT: 5000B -> 5000B at pos 0, straddling entry set
        Op::OverwriteTail => {
            // F.TXT: 8192B (2 clusters); overwrite [5000, 6000) — cluster 1
            // only, first cluster untouched (predecessor FAT-link switch).
            let old = pat(31, 8192);
            let mut new = old.clone();
            new[5000..6000].copy_from_slice(&pat(32, 1000));
            (old, new, pat(32, 1000))
        }
        Op::SubStraddle4000 | Op::SubStraddle4032 | Op::SubStraddle4064 => {
            (pat(41, 5000), pat(42, 5000), vec![])
        }
        Op::CloseStraddleSub => {
            let old = pat(43, 5000);
            let extra = pat(44, 100);
            let mut new = old.clone();
            new.extend_from_slice(&extra);
            (old, new, extra)
        }
        // old = KEEP.TXT payload (must persist), new = the op's payload.
        Op::SubdirEntryStraddle => (pat(51, 300), pat(52, 100), vec![]),
        Op::RenameIntoStraddleParent => (pat(53, 300), pat(53, 300), vec![]),
    }
}

/// Allowed contents per path for an op: old or new (None = may be absent).
/// A create cut between the entry append and the first data write leaves a
/// valid *empty* file — not torn, not orphaned — so `empty` is allowed too.
fn expectations(op: Op) -> Vec<(&'static str, Vec<Option<Vec<u8>>>)> {
    let (old, new, extra) = payloads(op);
    match op {
        Op::Create => vec![("/NEW.TXT", vec![None, Some(vec![]), Some(new)])],
        Op::Append => {
            let mut full = old.clone();
            full.extend_from_slice(&extra);
            vec![("/A.TXT", vec![Some(old), Some(full)])]
        }
        Op::RenameReplace => vec![
            ("/OLD.TXT", vec![Some(old), Some(new.clone())]),
            ("/NEW.TXT", vec![Some(new), None]),
        ],
        Op::Remove => vec![("/DEL.TXT", vec![Some(old), None])],
        Op::OverwriteStart | Op::OverwriteMid | Op::OverwriteTail => {
            vec![("/F.TXT", vec![Some(old), Some(new)])]
        }
        Op::OverwriteNoChain => vec![("/N.TXT", vec![Some(old), Some(new)])],
        Op::OverwriteStraddle => vec![("/S.TXT", vec![Some(old), Some(new)])],
        Op::SubStraddle4000 | Op::SubStraddle4032 | Op::SubStraddle4064 | Op::CloseStraddleSub => {
            vec![("/D/S.TXT", vec![Some(old), Some(new)])]
        }
        Op::SubdirEntryStraddle => vec![
            ("/D/KEEP.TXT", vec![Some(old)]),
            ("/D/X.TXT", vec![None, Some(vec![]), Some(new)]),
        ],
        Op::RenameIntoStraddleParent => vec![
            ("/D/KEEP.TXT", vec![Some(old)]),
            ("/OLD.TXT", vec![Some(new.clone()), None]),
            ("/D/NEW.TXT", vec![None, Some(new)]),
        ],
    }
}

/// Run the op once on a fresh volume with the given write budget.
/// Returns (map, landed writes, op error).
/// Append `short` 96-byte and `long` 128-byte empty-file entry sets to the
/// directory at `first` (all retired afterwards, so tree walks don't see
/// them), tagged with `tag` to keep names unique.
fn pad_dir(
    vol: &mut ExFatVol,
    first: u32,
    no_chain: bool,
    dl: &mut Option<u64>,
    short: usize,
    long: usize,
    tag: &str,
) {
    let mut names: Vec<String> = Vec::new();
    for i in 0..short {
        let name = format!("{tag}{i:03}"); // <= 15 chars -> 96B set
        let set = vol.build_file_set(&name, false, 0, 0, 0, false).unwrap();
        assert_eq!(set.len(), 96);
        vol.dir_append_set(first, no_chain, dl, &set).unwrap();
        names.push(name);
    }
    for i in 0..long {
        let name = format!("{tag}L{i:014}"); // 16 chars -> 128B set
        let set = vol.build_file_set(&name, false, 0, 0, 0, false).unwrap();
        assert_eq!(set.len(), 128);
        vol.dir_append_set(first, no_chain, dl, &set).unwrap();
        names.push(name);
    }
    for name in &names {
        vol.dir_remove_set(first, no_chain, *dl, name).unwrap();
    }
}

/// Baseline for the subdirectory straddle ops: /D (published length one
/// cluster, 4096) holds S.TXT whose entry set starts at chain offset 480
/// (straddling: checksum in sector 0, FirstCluster in sector 1), with the
/// directory end marker at `e` (4000/4032/4064 — the three grow slots where
/// appending the 96-byte replacement set crosses or ends on the published
/// length).
fn sub_straddle_baseline(map: &Map, l: &Layout, e: usize, data: &[u8]) {
    {
        let landed = Arc::new(Mutex::new(0u64));
        let mut fs = ExFatFilesystem::open(Box::new(Dev::new(map, l, -1, landed))).unwrap();
        fs.create_dir(&p("/D")).unwrap();
        drop(fs);
    }
    let landed = Arc::new(Mutex::new(0u64));
    let mut vol = ExFatVol::open(Box::new(Dev::new(map, l, -1, landed))).unwrap();
    let d = vol
        .lookup(vol.root_cluster(), false, None, "D")
        .unwrap()
        .expect("/D exists");
    let (d_first, d_no_chain) = (d.first_cluster, d.no_chain);
    let mut dl = Some(d.data_len);
    assert_eq!(dl, Some(l.cluster_bytes));
    // Pad to offset 480 (5 x 96B), then S.TXT's set lands at 480.
    pad_dir(&mut vol, d_first, d_no_chain, &mut dl, 5, 0, "A");
    let cb = l.cluster_bytes as usize;
    let c1 = vol.alloc_cluster().unwrap();
    let c2 = vol.alloc_cluster().unwrap();
    vol.set_fat_entry(c1, c2).unwrap();
    vol.set_fat_entry(c2, FAT_EOC).unwrap();
    vol.write_cluster(c1, &data[..cb]).unwrap();
    let mut tail = vec![0u8; cb];
    tail[..data.len() - cb].copy_from_slice(&data[cb..]);
    vol.write_cluster(c2, &tail).unwrap();
    let set = vol
        .build_file_set("S.TXT", false, c1, data.len() as u64, data.len() as u64, false)
        .unwrap();
    vol.dir_append_set(d_first, d_no_chain, &mut dl, &set).unwrap();
    // Pad from 576 up to the end-marker slot e.
    match e {
        4000 => pad_dir(&mut vol, d_first, d_no_chain, &mut dl, 33, 2, "B"), // 3424B
        4032 => pad_dir(&mut vol, d_first, d_no_chain, &mut dl, 36, 0, "B"), // 3456B
        4064 => pad_dir(&mut vol, d_first, d_no_chain, &mut dl, 35, 1, "B"), // 3488B
        _ => unreachable!("grow slot"),
    }
    vol.flush().unwrap();
    // Sanity: S.TXT's set really straddles a sector boundary.
    let (off, bytes, _) = vol.dir_find_set(d_first, d_no_chain, dl, "S.TXT").unwrap();
    assert_eq!(off, 480, "S.TXT set must start at offset 480");
    assert_eq!(bytes.len(), 96);
    assert_ne!(off / 512, (off + 96 - 1) / 512, "set must straddle a sector");
    assert_ne!(
        (off + 2) / 512,
        (off + 52) / 512,
        "checksum and FirstCluster in different sectors"
    );
}

/// Baseline for the STORAGE-8 subdir-entry ops: the root is padded so that
/// /D's OWN entry set starts at chain offset 480 (straddling: checksum in
/// sector 0, FirstCluster in sector 1), /D holds KEEP.TXT (must persist),
/// and /D is padded to the grow slot E=4064 so the next append into /D
/// grows it and forces dir_append_published to publish the new DataLength
/// into /D's straddling entry. When `with_old`, /OLD.TXT exists in the root.
fn straddle_dir_baseline(map: &Map, l: &Layout, with_old: bool, keep: &[u8], old: &[u8]) {
    // Pad the root from offset 64 to 480 with retired sets (3x96 + 1x128).
    {
        let landed = Arc::new(Mutex::new(0u64));
        let mut vol = ExFatVol::open(Box::new(Dev::new(map, l, -1, landed))).unwrap();
        let root = vol.root_cluster();
        let mut dl: Option<u64> = None;
        pad_dir(&mut vol, root, false, &mut dl, 3, 1, "A");
        vol.flush().unwrap();
    }
    {
        let landed = Arc::new(Mutex::new(0u64));
        let mut fs = ExFatFilesystem::open(Box::new(Dev::new(map, l, -1, landed))).unwrap();
        fs.create_dir(&p("/D")).unwrap(); // /D's entry lands at root offset 480
        create_file(&mut fs, "/D/KEEP.TXT", keep);
        if with_old {
            create_file(&mut fs, "/OLD.TXT", old);
        }
        drop(fs);
    }
    // Pad /D from offset 96 (after KEEP.TXT's set) to the grow slot 4064.
    {
        let landed = Arc::new(Mutex::new(0u64));
        let mut vol = ExFatVol::open(Box::new(Dev::new(map, l, -1, landed))).unwrap();
        let root = vol.root_cluster();
        let d = vol.lookup(root, false, None, "D").unwrap().expect("/D exists");
        let mut dl = Some(d.data_len);
        pad_dir(&mut vol, d.first_cluster, d.no_chain, &mut dl, 40, 1, "B"); // 3968B
        vol.flush().unwrap();
        // Sanity: /D's own entry straddles a sector boundary in the root.
        let (off, bytes, _) = vol.dir_find_set(root, false, None, "D").unwrap();
        assert_eq!(off, 480, "/D entry must start at root offset 480");
        assert_eq!(bytes.len(), 96);
        assert_ne!(off / 512, (off + 96 - 1) / 512, "set must straddle a sector");
        assert_ne!(
            (off + 2) / 512,
            (off + 52) / 512,
            "checksum and FirstCluster in different sectors"
        );
    }
}

fn run(op: Op, budget: i64) -> (Map, u64, Option<VfsError>) {
    let (map, l) = fresh();
    // Baseline state, written on an unlimited device.
    {
        let landed = Arc::new(Mutex::new(0u64));
        let mut fs = ExFatFilesystem::open(Box::new(Dev::new(&map, &l, -1, landed))).unwrap();
        match op {
            Op::Create => {}
            Op::Append => create_file(&mut fs, "/A.TXT", &payloads(op).0),
            Op::RenameReplace => {
                create_file(&mut fs, "/OLD.TXT", &payloads(op).0);
                create_file(&mut fs, "/NEW.TXT", &payloads(op).1);
            }
            Op::Remove => create_file(&mut fs, "/DEL.TXT", &payloads(op).0),
            Op::OverwriteStart | Op::OverwriteMid | Op::OverwriteTail => {
                create_file(&mut fs, "/F.TXT", &payloads(op).0)
            }
            Op::OverwriteNoChain | Op::OverwriteStraddle => {}
            Op::SubStraddle4000 | Op::SubStraddle4032 | Op::SubStraddle4064
            | Op::CloseStraddleSub | Op::SubdirEntryStraddle | Op::RenameIntoStraddleParent => {}
        }
        drop(fs);
        match op {
            Op::SubStraddle4000 => sub_straddle_baseline(&map, &l, 4000, &payloads(op).0),
            Op::SubStraddle4032 => sub_straddle_baseline(&map, &l, 4032, &payloads(op).0),
            Op::SubStraddle4064 => sub_straddle_baseline(&map, &l, 4064, &payloads(op).0),
            Op::CloseStraddleSub => sub_straddle_baseline(&map, &l, 4064, &payloads(op).0),
            Op::SubdirEntryStraddle => {
                straddle_dir_baseline(&map, &l, false, &payloads(op).0, &payloads(op).1)
            }
            Op::RenameIntoStraddleParent => {
                straddle_dir_baseline(&map, &l, true, &payloads(op).0, &payloads(op).1)
            }
            _ => {}
        }
        if op == Op::OverwriteStraddle {
            // Pad the root directory so that S.TXT's entry set starts at
            // chain offset 480 (480 % 512 == 480): the 96-byte set spans
            // sector 0 (file entry + checksum at +2) and sector 1 (stream
            // entry + FirstCluster at +52) of the root chain — Dwight's
            // straddling case. The root's bitmap + up-case entries take the
            // first 64B, so padding must total 480 - 64 = 416B:
            // 3 short-name sets (96B each) + one 16-char-name set (128B).
            // All padding entries are retired afterwards so the tree walk
            // only sees S.TXT.
            let landed = Arc::new(Mutex::new(0u64));
            {
                let mut vol =
                    ExFatVol::open(Box::new(Dev::new(&map, &l, -1, landed.clone()))).unwrap();
                let root = vol.root_cluster();
                let mut dl: Option<u64> = None;
                let mut pad_names: Vec<String> = Vec::new();
                for i in 0..3u32 {
                    let name = format!("P{i}");
                    let set = vol.build_file_set(&name, false, 0, 0, 0, false).unwrap();
                    assert_eq!(set.len(), 96);
                    vol.dir_append_set(root, false, &mut dl, &set).unwrap();
                    pad_names.push(name);
                }
                let long = "PADDING-PAD-1234"; // 16 chars -> 2 name entries -> 128B set
                let set = vol.build_file_set(long, false, 0, 0, 0, false).unwrap();
                assert_eq!(set.len(), 128);
                vol.dir_append_set(root, false, &mut dl, &set).unwrap();
                pad_names.push(long.to_string());
                // 64 (bitmap+upcase) + 3*96 + 128 = 480: S.TXT lands at 480.
                for name in &pad_names {
                    vol.dir_remove_set(root, false, dl, name).unwrap();
                }
                vol.flush().unwrap();
            }
            // Create S.TXT at the vol layer so its entry set lands exactly at
            // the end marker, chain offset 480 (an fs-level create+close
            // would itself go through the commit logic and move the set).
            {
                let landed = Arc::new(Mutex::new(0u64));
                let mut vol =
                    ExFatVol::open(Box::new(Dev::new(&map, &l, -1, landed))).unwrap();
                let root = vol.root_cluster();
                let mut dl: Option<u64> = None;
                let data = payloads(op).0;
                let cb = l.cluster_bytes as usize;
                let c1 = vol.alloc_cluster().unwrap();
                let c2 = vol.alloc_cluster().unwrap();
                vol.set_fat_entry(c1, c2).unwrap();
                vol.set_fat_entry(c2, FAT_EOC).unwrap();
                vol.write_cluster(c1, &data[..cb]).unwrap();
                let mut tail = vec![0u8; cb];
                tail[..data.len() - cb].copy_from_slice(&data[cb..]);
                vol.write_cluster(c2, &tail).unwrap();
                let set = vol
                    .build_file_set("S.TXT", false, c1, data.len() as u64, data.len() as u64, false)
                    .unwrap();
                vol.dir_append_set(root, false, &mut dl, &set).unwrap();
                vol.flush().unwrap();
            }
            // Sanity: the set really straddles (checksum and FirstCluster in
            // different sectors of the root chain).
            let mut vol = ExFatVol::open(Box::new(Dev::new(&map, &l, -1, Arc::new(Mutex::new(0u64))))).unwrap();
            let (off, bytes, _) = vol.dir_find_set(vol.root_cluster(), false, None, "S.TXT").unwrap();
            assert_eq!(off, 480, "S.TXT set must start at offset 480");
            assert_eq!(bytes.len(), 96);
            assert_ne!(off / 512, (off + 96 - 1) / 512, "set must straddle a sector");
            assert_ne!((off + 2) / 512, (off + 52) / 512, "checksum and FirstCluster in different sectors");
        }
        if op == Op::OverwriteNoChain {
            // Craft a NoFatChain (contiguous) file at the vol layer: two
            // contiguous clusters (first-fit on a fresh volume), data
            // written, entry set with the NoFatChain bit.
            let landed = Arc::new(Mutex::new(0u64));
            let mut vol = ExFatVol::open(Box::new(Dev::new(&map, &l, -1, landed))).unwrap();
            let c1 = vol.alloc_cluster().unwrap();
            let c2 = vol.alloc_cluster().unwrap();
            assert_eq!(c2, c1 + 1, "fresh volume allocates contiguously");
            let data = payloads(op).0;
            let cb = l.cluster_bytes as usize;
            vol.write_cluster(c1, &data[..cb]).unwrap();
            vol.write_cluster(c2, &data[cb..]).unwrap();
            let set = vol
                .build_file_set("N.TXT", false, c1, data.len() as u64, data.len() as u64, true)
                .unwrap();
            let root = vol.root_cluster();
            let mut dl: Option<u64> = None;
            vol.dir_append_set(root, false, &mut dl, &set).unwrap();
            vol.flush().unwrap();
        }
    }
    // The op under test, on the cutting device.
    let landed = Arc::new(Mutex::new(0u64));
    let mut fs = ExFatFilesystem::open(Box::new(Dev::new(&map, &l, budget, landed.clone())))
        .expect("volume mounts before the op");
    let err = match op {
        Op::Create => (|| {
            let h = fs.open(&p("/NEW.TXT"), OpenFlags::CREATE)?;
            fs.write(h, &payloads(op).1)?;
            fs.close(h)
        })()
        .err(),
        Op::Append => (|| {
            let h = fs.open(&p("/A.TXT"), OpenFlags::READ_WRITE)?;
            fs.seek(h, SeekFrom::End(0))?;
            fs.write(h, &payloads(op).2)?;
            fs.close(h)
        })()
        .err(),
        Op::RenameReplace => fs.rename(&p("/NEW.TXT"), &p("/OLD.TXT")).err(),
        Op::Remove => fs.remove(&p("/DEL.TXT")).err(),
        Op::OverwriteStart => (|| {
            let h = fs.open(&p("/F.TXT"), OpenFlags::READ_WRITE)?;
            fs.seek(h, SeekFrom::Start(0))?;
            fs.write(h, &payloads(op).1)?;
            fs.close(h)
        })()
        .err(),
        Op::OverwriteMid => (|| {
            let h = fs.open(&p("/F.TXT"), OpenFlags::READ_WRITE)?;
            fs.seek(h, SeekFrom::Start(3000))?;
            fs.write(h, &payloads(op).2)?;
            fs.close(h)
        })()
        .err(),
        Op::OverwriteNoChain => (|| {
            let h = fs.open(&p("/N.TXT"), OpenFlags::READ_WRITE)?;
            fs.seek(h, SeekFrom::Start(500))?;
            fs.write(h, &payloads(op).2)?;
            fs.close(h)
        })()
        .err(),
        Op::OverwriteStraddle => (|| {
            let h = fs.open(&p("/S.TXT"), OpenFlags::READ_WRITE)?;
            fs.seek(h, SeekFrom::Start(0))?;
            fs.write(h, &payloads(op).1)?;
            fs.close(h)
        })()
        .err(),
        Op::OverwriteTail => (|| {
            let h = fs.open(&p("/F.TXT"), OpenFlags::READ_WRITE)?;
            fs.seek(h, SeekFrom::Start(5000))?;
            fs.write(h, &payloads(op).2)?;
            fs.close(h)
        })()
        .err(),
        Op::SubStraddle4000 | Op::SubStraddle4032 | Op::SubStraddle4064 => (|| {
            let h = fs.open(&p("/D/S.TXT"), OpenFlags::READ_WRITE)?;
            fs.seek(h, SeekFrom::Start(0))?;
            fs.write(h, &payloads(op).1)?;
            fs.close(h)
        })()
        .err(),
        Op::CloseStraddleSub => (|| {
            let h = fs.open(&p("/D/S.TXT"), OpenFlags::READ_WRITE)?;
            fs.seek(h, SeekFrom::End(0))?;
            fs.write(h, &payloads(op).2)?;
            fs.close(h)
        })()
        .err(),
        Op::SubdirEntryStraddle => (|| {
            let h = fs.open(&p("/D/X.TXT"), OpenFlags::CREATE)?;
            fs.write(h, &payloads(op).1)?;
            fs.close(h)
        })()
        .err(),
        Op::RenameIntoStraddleParent => fs.rename(&p("/OLD.TXT"), &p("/D/NEW.TXT")).err(),
    };
    drop(fs); // power cut: no further writes, no orderly teardown
    let n = *landed.lock().unwrap();
    (map, n, err)
}

// ------------------------------------------------------------ raw-medium readers

fn sector(map: &Map, l: &Layout, lba: u64) -> Vec<u8> {
    let mut s = vec![0u8; l.ss as usize];
    match map.lock().unwrap().get(&lba) {
        Some(v) => s.copy_from_slice(v),
        None => {}
    }
    s
}

fn fat_cell(map: &Map, l: &Layout, c: u32) -> u32 {
    let (lba, off) = l.fat_cell(c);
    let s = sector(map, l, lba);
    u32::from_le_bytes(s[off..off + 4].try_into().unwrap())
}

/// nth cluster of a FAT chain, read straight off the medium.
fn nth_cluster(map: &Map, l: &Layout, first: u32, mut n: u64) -> Option<u32> {
    let mut cl = first;
    while n > 0 {
        let next = fat_cell(map, l, cl);
        if next == FAT_EOC || next == 0 {
            return None;
        }
        cl = next;
        n -= 1;
    }
    Some(cl)
}

fn bitmap_bit(map: &Map, l: &Layout, c: u32) -> bool {
    let i = (c - 2) as u64;
    let off = i / 8;
    let ci = off / l.cluster_bytes;
    let cl = nth_cluster(map, l, l.bitmap_cluster, ci).expect("bitmap chain intact");
    let lba = l.cluster_lba(cl) + (off % l.cluster_bytes) / l.ss;
    let in_sec = ((off % l.cluster_bytes) % l.ss) as usize;
    sector(map, l, lba)[in_sec] & (1 << (i % 8)) != 0
}

/// All clusters of one chain (or NoFatChain run), walked on the raw medium.
fn chain_clusters(map: &Map, l: &Layout, first: u32, no_chain: bool, data_len: u64) -> Result<BTreeSet<u32>, String> {
    let mut out = BTreeSet::new();
    if first == 0 {
        return Ok(out);
    }
    if no_chain {
        let n = data_len.div_ceil(l.cluster_bytes) as u32;
        for c in first..first + n {
            out.insert(c);
        }
        return Ok(out);
    }
    let mut cl = first;
    loop {
        if !out.insert(cl) {
            return Err(format!("FAT loop at cluster {cl}"));
        }
        if out.len() > l.cluster_count as usize + 2 {
            return Err("FAT chain longer than the heap".to_string());
        }
        let next = fat_cell(map, l, cl);
        if next == FAT_EOC {
            break;
        }
        if next == 0 || next < 2 || next > l.cluster_count + 1 {
            return Err(format!("broken FAT link {cl} -> {next:#x}"));
        }
        cl = next;
    }
    Ok(out)
}

// ------------------------------------------------------------ the verifier

struct WalkOut {
    files: Vec<(String, FileInfo)>,
    dirs: Vec<(u32, bool, u64)>,
    seen: BTreeSet<(String, Vec<u16>)>,
}

fn walk(
    vol: &mut ExFatVol,
    first: u32,
    no_chain: bool,
    len: Option<u64>,
    prefix: &str,
    out: &mut WalkOut,
    check_dups: bool,
) -> Result<(), String> {
    let entries = vol
        .list_dir(first, no_chain, len)
        .map_err(|e| format!("list_dir({prefix}) failed: {e:?}"))?;
    for e in entries {
        let path = format!("{prefix}/{}", e.name);
        if check_dups {
            let up = vol.upcase_name(&e.name);
            if !out.seen.insert((prefix.to_string(), up)) {
                return Err(format!("duplicate name {} in {prefix}", e.name));
            }
        }
        if e.is_dir {
            out.dirs.push((e.first_cluster, e.no_chain, e.data_len));
            walk(vol, e.first_cluster, e.no_chain, Some(e.data_len), &path, out, check_dups)?;
        } else {
            out.files.push((path, e));
        }
    }
    Ok(())
}

/// Check the medium after a cut. `post` = after a repair-mount: additionally
/// require zero leaks and no duplicate names. Returns a one-line outcome
/// summary, or the first invariant violation. Inspection is vol-only (an
/// `ExFatFilesystem::open` would itself run the repair); in `post` mode the
/// fs layer is cross-checked too, when its open is a no-op.
fn verify(map: &Map, l: &Layout, op: Op, post: bool) -> Result<String, String> {
    let expect = expectations(op);

    // (a) the volume mounts.
    let landed = Arc::new(Mutex::new(0u64));
    let mut vol = ExFatVol::open(Box::new(Dev::new(map, l, -1, landed)))
        .map_err(|e| format!("(a) vol mount failed after cut: {e:?}"))?;

    // (b) walk the whole tree; every file must be old-or-new, readable.
    let mut out = WalkOut { files: Vec::new(), dirs: Vec::new(), seen: BTreeSet::new() };
    let root = vol.root_cluster();
    walk(&mut vol, root, false, None, "", &mut out, post)
        .map_err(|e| format!("(b) {e}"))?;
    let WalkOut { files, dirs, .. } = out;
    let mut file_summary = Vec::new();
    let mut contents: Vec<(&str, &FileInfo, Vec<u8>)> = Vec::new();
    for (path, info) in &files {
        let exp = expect
            .iter()
            .find(|(n, _)| *n == path.as_str())
            .ok_or_else(|| format!("(b) unexpected entry {path} after cut"))?;
        if info.data_len > 0 && info.first_cluster == 0 {
            return Err(format!("(b) {path} is orphaned: len {} but first_cluster 0", info.data_len));
        }
        let mut content = vec![0u8; info.data_len as usize];
        if info.data_len > 0 {
            let mut got = 0usize;
            while got < content.len() {
                let n = vol
                    .read_stream(info.first_cluster, info.no_chain, info.data_len, info.valid_len, got as u64, &mut content[got..])
                    .map_err(|e| format!("(b) {path} unreadable (torn chain): {e:?}"))?;
                if n == 0 {
                    return Err(format!("(b) {path} short read: {} of {} bytes", got, info.data_len));
                }
                got += n;
            }
        }
        let allowed: Vec<Option<Vec<u8>>> = exp.1.clone();
        let ok = allowed.iter().any(|a| match a {
            None => false,
            Some(want) => *want == content,
        });
        if !ok {
            return Err(format!(
                "(b) {path} is torn: len {} matches neither old nor new (allowed lens {:?})",
                info.data_len,
                allowed.iter().filter_map(|a| a.as_ref().map(|v| v.len())).collect::<Vec<_>>()
            ));
        }
        let state = if content.is_empty() { "empty".to_string() } else { format!("{}B", content.len()) };
        file_summary.push(format!("{path}={state}"));
        contents.push((path.as_str(), info, content));
    }
    // Expected-but-absent names must be allowed absent.
    for (name, allowed) in &expect {
        if !files.iter().any(|(p, _)| p == name) && !allowed.iter().any(|a| a.is_none()) {
            return Err(format!("(b) {name} vanished entirely (orphaned) after cut"));
        }
    }
    // Cross-check through the VFS layer: name lookup resolves the FIRST
    // in-use entry (a crash window may leave a duplicate name behind), so
    // the fs read must agree with the first on-disk entry of that name.
    // Only in post-repair mode — there the fs open is a no-op repair.
    if post {
        let landed2 = Arc::new(Mutex::new(0u64));
        let mut fs = ExFatFilesystem::open(Box::new(Dev::new(map, l, -1, landed2)))
            .map_err(|e| format!("(a) FileSystem mount failed after repair: {e:?}"))?;
        for (path, _info, content) in &contents {
            let first = contents.iter().find(|(p, _, _)| *p == *path).unwrap();
            if first.2 != *content {
                continue; // a later duplicate entry; fs resolves the first
            }
            let via_fs = read_all(&mut fs, path);
            if via_fs != *content {
                return Err(format!(
                    "(b) {path}: VFS read {} bytes, on-disk entry says {} (torn entry at the fs layer)",
                    via_fs.len(),
                    content.len()
                ));
            }
        }
    }

    // (c) bitmap vs FAT coherence on the raw medium.
    let mut live = BTreeSet::new();
    live.extend(chain_clusters(map, l, root, false, 0).map_err(|e| format!("(c) root chain: {e}"))?);
    live.extend(chain_clusters(map, l, l.bitmap_cluster, false, 0).map_err(|e| format!("(c) bitmap chain: {e}"))?);
    for i in 0..l.upcase_clusters as u64 {
        if let Some(c) = nth_cluster(map, l, l.upcase_first, i) {
            live.insert(c);
        }
    }
    for (first, no_chain, dlen) in &dirs {
        live.extend(chain_clusters(map, l, *first, *no_chain, *dlen).map_err(|e| format!("(c) dir chain: {e}"))?);
    }
    for (_, info) in &files {
        live.extend(chain_clusters(map, l, info.first_cluster, info.no_chain, info.data_len).map_err(|e| format!("(c) file chain for {}: {e}", info.name))?);
    }
    let top = l.cluster_count + 1;
    let mut leaks = 0usize;
    for c in 2..=top {
        let bm = bitmap_bit(map, l, c);
        let fat = fat_cell(map, l, c);
        let in_live = live.contains(&c);
        if in_live && !bm {
            return Err(format!("(c) cluster {c} is in a live chain but FREE in the bitmap (fat={fat:#x})"));
        }
        if !bm && fat != 0 {
            return Err(format!("(c) cluster {c} is bitmap-free but its FAT cell is {fat:#x}"));
        }
        if bm && !in_live {
            leaks += 1; // allocated but referenced by nothing: a crash-window leak, not corruption
        }
    }
    if post && leaks != 0 {
        return Err(format!("post-repair: {leaks} leaked clusters remain"));
    }

    Ok(format!(
        "mounted; files=[{}]; leaks={leaks}; bitmap/fat coherent{}",
        file_summary.join(", "),
        if post { "; post-repair clean" } else { "" }
    ))
}

/// Sector writes the mount-time repair performs on the state left by
/// `run(op, n)` (unlimited budget, so all of them land).
fn repair_writes(op: Op, n: u64) -> u64 {
    let (map, _, _) = run(op, n as i64);
    let l = layout(BPS, SPC, CLUSTERS);
    let landed = Arc::new(Mutex::new(0u64));
    let fs = ExFatFilesystem::open(Box::new(Dev::new(&map, &l, -1, landed.clone())))
        .expect("repair-mount mounts");
    drop(fs);
    let n = *landed.lock().unwrap();
    n
}

#[test]
fn crash_consistency_every_cut_point_of_every_op() {
    let mut rows = Vec::new();
    let mut violations = Vec::new();
    let l = layout(BPS, SPC, CLUSTERS);
    for op in OPS {
        // The op's total sector writes with no cut define the cut-point range.
        let total = run_total(op);
        for n in 0..=total {
            // Phase 1: the raw crash state (pre-repair) — invariants (a)(b)(c);
            // crash-window leaks and duplicate names are allowed here.
            let (map, landed, op_err) = run(op, n as i64);
            match verify(&map, &l, op, false) {
                Ok(summary) => rows.push(format!("{op:?}\tcut={n}\tlanded={landed}\top_err={}\tOK\t{summary}", op_err.is_some())),
                Err(v) => {
                    rows.push(format!("{op:?}\tcut={n}\tlanded={landed}\top_err={}\tVIOLATION\t{v}", op_err.is_some()));
                    violations.push(format!("{op:?} cut={n}: {v}"));
                }
            }
            // Phase 2 (STORAGE-6): the repair itself is cut at every point m —
            // repair-mount with budget m, then a clean remount must converge
            // (0 leaks, no duplicate names, files still old-or-new), and a
            // further remount must be a byte-for-byte no-op (idempotent).
            let r_total = repair_writes(op, n);
            for m in 0..=r_total {
                let (map, _, _) = run(op, n as i64);
                {
                    // repair-mount, possibly cut at m
                    let rl = Arc::new(Mutex::new(0u64));
                    let fs = ExFatFilesystem::open(Box::new(Dev::new(&map, &l, m as i64, rl)))
                        .expect("repair-mount mounts");
                    drop(fs);
                }
                {
                    // clean remount completes any partial repair
                    let rl = Arc::new(Mutex::new(0u64));
                    let fs = ExFatFilesystem::open(Box::new(Dev::new(&map, &l, -1, rl)))
                        .expect("clean remount mounts");
                    drop(fs);
                }
                match verify(&map, &l, op, true) {
                    Ok(summary) => rows.push(format!("{op:?}\tcut={n}\trepair_cut={m}\tOK\t{summary}")),
                    Err(v) => {
                        rows.push(format!("{op:?}\tcut={n}\trepair_cut={m}\tVIOLATION\t{v}"));
                        violations.push(format!("{op:?} cut={n} repair_cut={m}: {v}"));
                    }
                }
                // idempotence: one more remount must write nothing at all
                let before = map.lock().unwrap().clone();
                let rl = Arc::new(Mutex::new(0u64));
                let fs = ExFatFilesystem::open(Box::new(Dev::new(&map, &l, -1, rl.clone())))
                    .expect("second remount mounts");
                drop(fs);
                let after = map.lock().unwrap().clone();
                let w = *rl.lock().unwrap();
                if w != 0 || before != after {
                    let v = format!("second remount not a no-op: {w} sectors written, map changed={}", before != after);
                    rows.push(format!("{op:?}\tcut={n}\trepair_cut={m}\tVIOLATION\t{v}"));
                    violations.push(format!("{op:?} cut={n} repair_cut={m}: {v}"));
                }
            }
        }
    }
    println!("op\tcut\trepair_cut\tlanded\tresult\toutcome");
    for r in &rows {
        println!("{r}");
    }
    assert!(
        violations.is_empty(),
        "crash-consistency violations:\n{}",
        violations.join("\n")
    );
}

/// Total sector writes of an op with no cut (the harness's cut-point range).
fn run_total(op: Op) -> u64 {
    let (_, landed, err) = run(op, -1);
    assert!(err.is_none(), "op {op:?} failed even without a cut: {err:?}");
    landed
}

