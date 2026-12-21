//! Behavioral tests for `aios_exfat::TieredFs` fallible reservations,
//! non-slurping truncating opens, and clone-free atomic write-back (A25-411).
//!
//! Every test drives the real `TieredFs` and `ExFatFilesystem` over an
//! in-memory `BlockDevice` formatted with `aios_exfat::format`.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use aios_exfat::format::{layout, write_volume, Layout};
use aios_exfat::{ExFatFilesystem, TieredFs};
use aios_storage_block::{BlockDevice, BlockError, BlockInfo, SyncError};
use aios_vfs::{FileSystem, OpenFlags, Path, SeekFrom, VfsError};

const BPS: u8 = 9; // 512-byte sectors
const SPC: u8 = 3; // 8 sectors = 4 KiB clusters
const CLUSTERS: u32 = 256;
const SERIAL: u32 = 0x1234_5678;
const TEST_BUDGET: usize = 512 * 1024;

type Map = Arc<Mutex<BTreeMap<u64, Vec<u8>>>>;

struct Dev {
    ss: u32,
    sectors: u64,
    map: Map,
    budget: Arc<Mutex<i64>>,
    landed: Arc<Mutex<u64>>,
    reads: Arc<Mutex<u64>>,
    ro: bool,
    reads_ok: Arc<Mutex<bool>>,
}

impl Dev {
    fn new(
        map: &Map,
        l: &Layout,
        budget: Arc<Mutex<i64>>,
        landed: Arc<Mutex<u64>>,
        reads: Arc<Mutex<u64>>,
        reads_ok: Arc<Mutex<bool>>,
    ) -> Dev {
        Dev {
            ss: l.ss as u32,
            sectors: l.volume_length,
            map: map.clone(),
            budget,
            landed,
            reads,
            ro: false,
            reads_ok,
        }
    }

    fn read_only(map: &Map, l: &Layout) -> Dev {
        let mut d = Self::new(
            map,
            l,
            Arc::new(Mutex::new(-1)),
            Arc::new(Mutex::new(0)),
            Arc::new(Mutex::new(0)),
            Arc::new(Mutex::new(true)),
        );
        d.ro = true;
        d
    }
}

impl BlockDevice for Dev {
    fn read_only(&self) -> bool {
        self.ro
    }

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
        if !*self.reads_ok.lock().unwrap() {
            return Err(BlockError::ReadError);
        }
        *self.reads.lock().unwrap() += 1;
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

struct TierRig {
    tier: TieredFs,
    budget: Arc<Mutex<i64>>,
    landed: Arc<Mutex<u64>>,
    reads: Arc<Mutex<u64>>,
    reads_ok: Arc<Mutex<bool>>,
}

fn fresh() -> (Map, Layout) {
    let l = layout(BPS, SPC, CLUSTERS);
    let map: Map = Arc::new(Mutex::new(BTreeMap::new()));
    let mut d = Dev::new(
        &map,
        &l,
        Arc::new(Mutex::new(-1)),
        Arc::new(Mutex::new(0)),
        Arc::new(Mutex::new(0)),
        Arc::new(Mutex::new(true)),
    );
    write_volume(&mut d, &l, SERIAL).unwrap();
    (map, l)
}

fn open_raw(map: &Map, l: &Layout) -> ExFatFilesystem {
    let d = Dev::new(
        map,
        l,
        Arc::new(Mutex::new(-1)),
        Arc::new(Mutex::new(0)),
        Arc::new(Mutex::new(0)),
        Arc::new(Mutex::new(true)),
    );
    ExFatFilesystem::open(Box::new(d)).unwrap()
}

fn open_tier(map: &Map, l: &Layout, ram_budget: usize, hot_max: usize, write_budget: i64) -> TierRig {
    let budget = Arc::new(Mutex::new(write_budget));
    let landed = Arc::new(Mutex::new(0u64));
    let reads = Arc::new(Mutex::new(0u64));
    let reads_ok = Arc::new(Mutex::new(true));
    let d = Dev::new(
        map,
        l,
        budget.clone(),
        landed.clone(),
        reads.clone(),
        reads_ok.clone(),
    );
    let disk = ExFatFilesystem::open(Box::new(d)).unwrap();
    TierRig {
        tier: TieredFs::with_budget(disk, ram_budget, hot_max),
        budget,
        landed,
        reads,
        reads_ok,
    }
}

fn pat(seed: u32, len: usize) -> Vec<u8> {
    (0..len as u32)
        .map(|i| ((i.wrapping_mul(seed).wrapping_add(13)) & 0xFF) as u8)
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

fn read_all(fs: &mut impl FileSystem, path: &str) -> Vec<u8> {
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
fn truncating_open_skips_slurp_and_preserves_atomic_replace() {
    let (map, l) = fresh();
    let old = pat(11, 10_000);
    let keep = pat(12, 4_096);
    let empty_target = pat(13, 5_000);
    let new = pat(14, 3_000);
    {
        let mut raw = open_raw(&map, &l);
        create_file(&mut raw, "/OLD.TXT", &old);
        create_file(&mut raw, "/KEEP.TXT", &keep);
        create_file(&mut raw, "/EMPTY.TXT", &empty_target);
    }

    // Budget 12 KiB: /KEEP.TXT (4 KiB) + /OLD.TXT (10 KiB) would overflow if
    // truncating open tried to make room for or slurp /OLD.TXT's old bytes.
    let mut rig = open_tier(&map, &l, 12 * 1024, 12 * 1024, -1);
    assert_eq!(read_all(&mut rig.tier, "/KEEP.TXT"), keep);
    assert!(rig.tier.is_cached(&p("/KEEP.TXT")));
    assert_eq!(rig.tier.cached_bytes(), keep.len());

    // Warm the root directory cache without caching /OLD.TXT in RAM.
    assert_eq!(rig.tier.stat(&p("/OLD.TXT")).unwrap().len, old.len() as u64);
    assert!(!rig.tier.is_cached(&p("/OLD.TXT")));

    *rig.reads.lock().unwrap() = 0;
    let h = rig
        .tier
        .open_with_reserve(&p("/OLD.TXT"), OpenFlags::TRUNCATE, |_, _| {
            panic!("truncating open must not reserve a slurp buffer")
        })
        .unwrap();
    assert_eq!(
        *rig.reads.lock().unwrap(),
        0,
        "cold truncating open must not read old file sectors from disk"
    );
    assert!(
        rig.tier.is_cached(&p("/KEEP.TXT")),
        "truncating open must not evict cached neighbors for discarded bytes"
    );
    assert!(rig.tier.is_cached(&p("/OLD.TXT")));
    assert_eq!(rig.tier.stat(&p("/OLD.TXT")).unwrap().len, 0);
    assert_eq!(rig.tier.cached_bytes(), keep.len());
    // Old image remains intact on disk until close writes back atomically.
    assert_eq!(rig.tier.disk_stat(&p("/OLD.TXT")).unwrap().len, old.len() as u64);

    assert_eq!(rig.tier.write(h, &new).unwrap(), new.len());
    rig.tier.close(h).unwrap();

    // Truncate-then-close with no writes publishes an empty file atomically.
    let h_empty = rig
        .tier
        .open_with_reserve(&p("/EMPTY.TXT"), OpenFlags::TRUNCATE, |_, _| {
            panic!("truncating open must not reserve a slurp buffer")
        })
        .unwrap();
    rig.tier.close(h_empty).unwrap();

    let mut raw = open_raw(&map, &l);
    assert_eq!(read_all(&mut raw, "/OLD.TXT"), new);
    assert_eq!(read_all(&mut raw, "/EMPTY.TXT"), Vec::<u8>::new());
    let mut names: Vec<String> = raw
        .read_dir(&p("/"))
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    names.sort();
    assert_eq!(names, vec!["EMPTY.TXT", "KEEP.TXT", "OLD.TXT"]);

    // Read-only volumes still refuse truncating open up front without caching.
    let ro_disk = ExFatFilesystem::open(Box::new(Dev::read_only(&map, &l))).unwrap();
    let mut ro_tier = TieredFs::new(ro_disk, TEST_BUDGET);
    assert_eq!(
        ro_tier.open(&p("/OLD.TXT"), OpenFlags::TRUNCATE).unwrap_err(),
        VfsError::ReadOnly
    );
    assert!(!ro_tier.is_cached(&p("/OLD.TXT")));
}

#[test]
fn slurp_reservation_refusal_falls_back_to_disk_passthrough() {
    let (map, l) = fresh();
    let payload = pat(21, 12_000);
    let err_payload = pat(22, 5_000);
    {
        let mut raw = open_raw(&map, &l);
        create_file(&mut raw, "/COLD.BIN", &payload);
        create_file(&mut raw, "/ERR.BIN", &err_payload);
    }

    let mut rig = open_tier(&map, &l, TEST_BUDGET, TEST_BUDGET, -1);
    let mut attempts = Vec::new();
    let h = rig
        .tier
        .open_with_reserve(&p("/COLD.BIN"), OpenFlags::READ, |buf, additional| {
            attempts.push((buf.len(), additional));
            Err(())
        })
        .unwrap();
    assert_eq!(attempts, vec![(0, payload.len())]);
    assert!(!rig.tier.is_cached(&p("/COLD.BIN")));
    assert_eq!(rig.tier.cached_bytes(), 0);

    // Passthrough handle serves seek + full chunked read identically.
    assert_eq!(rig.tier.seek(h, SeekFrom::Start(4096)).unwrap(), 4096);
    let mut sample = [0u8; 1024];
    assert_eq!(rig.tier.read(h, &mut sample).unwrap(), sample.len());
    assert_eq!(&sample[..], &payload[4096..4096 + sample.len()]);

    assert_eq!(rig.tier.seek(h, SeekFrom::Start(0)).unwrap(), 0);
    let mut got = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = rig.tier.read(h, &mut chunk).unwrap();
        if n == 0 {
            break;
        }
        got.extend_from_slice(&chunk[..n]);
    }
    assert_eq!(got, payload);
    rig.tier.close(h).unwrap();

    // A later normal open succeeds, caches the file, and serves warm reads.
    assert_eq!(read_all(&mut rig.tier, "/COLD.BIN"), payload);
    assert!(rig.tier.is_cached(&p("/COLD.BIN")));
    *rig.reads.lock().unwrap() = 0;
    assert_eq!(read_all(&mut rig.tier, "/COLD.BIN"), payload);
    assert_eq!(*rig.reads.lock().unwrap(), 0);

    // A backing device I/O error during slurp must propagate as Io, not fall back.
    assert_eq!(
        rig.tier.stat(&p("/ERR.BIN")).unwrap().len,
        err_payload.len() as u64
    );
    *rig.reads_ok.lock().unwrap() = false;
    assert_eq!(
        rig.tier.open(&p("/ERR.BIN"), OpenFlags::READ).unwrap_err(),
        VfsError::Io
    );
    assert!(!rig.tier.is_cached(&p("/ERR.BIN")));
    *rig.reads_ok.lock().unwrap() = true;
    assert_eq!(read_all(&mut rig.tier, "/ERR.BIN"), err_payload);
}

#[test]
fn write_reservation_refusal_preserves_data_cursor_and_handle() {
    let (map, l) = fresh();
    let old = pat(31, 1_000);
    let extra = pat(32, 700);
    let chunk1 = pat(33, 600);
    let chunk2 = pat(34, 700);
    let patch = pat(35, 200);
    {
        let mut raw = open_raw(&map, &l);
        create_file(&mut raw, "/LOG.TXT", &old);
    }

    let mut rig = open_tier(&map, &l, TEST_BUDGET, TEST_BUDGET, -1);

    // Refused extending write on a clean cached file keeps bytes, cursor,
    // clean flag, cached_bytes, and handle intact.
    let h = rig.tier.open(&p("/LOG.TXT"), OpenFlags::READ_WRITE).unwrap();
    assert_eq!(
        rig.tier.seek(h, SeekFrom::Start(old.len() as u64)).unwrap(),
        old.len() as u64
    );
    let mut seen = Vec::new();
    assert_eq!(
        rig.tier
            .write_with_reserve(h, &extra, |buf, additional| {
                seen.push((buf.len(), additional));
                Err(())
            })
            .unwrap_err(),
        VfsError::Io
    );
    assert_eq!(seen, vec![(old.len(), extra.len())]);
    assert_eq!(
        rig.tier.seek(h, SeekFrom::Current(0)).unwrap(),
        old.len() as u64
    );
    assert_eq!(rig.tier.stat(&p("/LOG.TXT")).unwrap().len, old.len() as u64);
    assert_eq!(rig.tier.cached_bytes(), old.len());
    assert_eq!(rig.tier.seek(h, SeekFrom::Start(0)).unwrap(), 0);
    let mut verify = vec![0u8; old.len()];
    assert_eq!(rig.tier.read(h, &mut verify).unwrap(), old.len());
    assert_eq!(verify, old);
    *rig.landed.lock().unwrap() = 0;
    rig.tier.close(h).unwrap();
    assert_eq!(
        *rig.landed.lock().unwrap(),
        0,
        "refused write must not mark a clean cached file dirty"
    );

    // Production FileSystem::write refuses unreservable seek offsets via real
    // Vec::try_reserve without aborting or losing the handle.
    let h_cap = rig.tier.open(&p("/LOG.TXT"), OpenFlags::READ_WRITE).unwrap();
    let max_pos = isize::MAX as u64;
    assert_eq!(
        rig.tier.seek(h_cap, SeekFrom::Start(max_pos)).unwrap(),
        max_pos
    );
    assert_eq!(rig.tier.write(h_cap, b"x").unwrap_err(), VfsError::Io);
    assert_eq!(rig.tier.seek(h_cap, SeekFrom::Current(0)).unwrap(), max_pos);
    assert_eq!(rig.tier.stat(&p("/LOG.TXT")).unwrap().len, old.len() as u64);
    rig.tier.close(h_cap).unwrap();

    // Sequential create/save writes: refusal on chunk 2 preserves chunk 1 and
    // lets a retry complete and write back.
    let h_new = rig.tier.open(&p("/NEW.TXT"), OpenFlags::CREATE).unwrap();
    assert_eq!(rig.tier.write(h_new, &chunk1).unwrap(), chunk1.len());
    assert_eq!(
        rig.tier
            .write_with_reserve(h_new, &chunk2, |_, _| Err(()))
            .unwrap_err(),
        VfsError::Io
    );
    assert_eq!(
        rig.tier.seek(h_new, SeekFrom::Current(0)).unwrap(),
        chunk1.len() as u64
    );
    assert_eq!(
        rig.tier.stat(&p("/NEW.TXT")).unwrap().len,
        chunk1.len() as u64
    );
    assert_eq!(rig.tier.cached_bytes(), old.len() + chunk1.len());
    assert_eq!(rig.tier.write(h_new, &chunk2).unwrap(), chunk2.len());
    rig.tier.close(h_new).unwrap();

    // In-place overwrite within existing length never invokes reserve.
    let h_ov = rig.tier.open(&p("/NEW.TXT"), OpenFlags::READ_WRITE).unwrap();
    assert_eq!(
        rig.tier
            .write_with_reserve(h_ov, &patch, |_, _| {
                panic!("in-place write within existing length must not reserve")
            })
            .unwrap(),
        patch.len()
    );
    rig.tier.close(h_ov).unwrap();

    let mut expected = chunk1;
    expected.extend_from_slice(&chunk2);
    expected[..patch.len()].copy_from_slice(&patch);
    let mut raw = open_raw(&map, &l);
    assert_eq!(read_all(&mut raw, "/NEW.TXT"), expected);
}

#[test]
fn writeback_borrows_in_place_preserves_dirty_on_error_and_recovers() {
    let (map, l) = fresh();
    let old = pat(41, 5_000);
    let new = pat(42, 6_000);
    {
        let mut raw = open_raw(&map, &l);
        create_file(&mut raw, "/A.TXT", &old);
    }

    let mut rig = open_tier(&map, &l, TEST_BUDGET, TEST_BUDGET, -1);
    let h = rig.tier.open(&p("/A.TXT"), OpenFlags::TRUNCATE).unwrap();
    assert_eq!(rig.tier.write(h, &new).unwrap(), new.len());

    // Refuse disk writes during close: write_back must fail with Io while
    // keeping the dirty RAM image intact and the disk image untouched.
    *rig.budget.lock().unwrap() = 0;
    assert_eq!(rig.tier.close(h).unwrap_err(), VfsError::Io);
    assert!(rig.tier.is_cached(&p("/A.TXT")));
    assert_eq!(rig.tier.stat(&p("/A.TXT")).unwrap().len, new.len() as u64);
    {
        let h_read = rig.tier.open(&p("/A.TXT"), OpenFlags::READ).unwrap();
        let mut got = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let n = rig.tier.read(h_read, &mut buf).unwrap();
            if n == 0 {
                break;
            }
            got.extend_from_slice(&buf[..n]);
        }
        assert_eq!(got, new);
        assert_eq!(rig.tier.close(h_read).unwrap_err(), VfsError::Io);
    }
    {
        let mut raw = open_raw(&map, &l);
        assert_eq!(read_all(&mut raw, "/A.TXT"), old);
    }

    // Re-enable writes and flush: the retained dirty flag triggers write_back
    // and publishes the complete new image with no stray temp names.
    *rig.budget.lock().unwrap() = -1;
    rig.tier.flush_cache().unwrap();
    let mut raw = open_raw(&map, &l);
    assert_eq!(read_all(&mut raw, "/A.TXT"), new);
    let names: Vec<String> = raw
        .read_dir(&p("/"))
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(names, vec!["A.TXT"]);
}

#[test]
fn writeback_cut_sweep_after_truncating_open_leaves_old_or_new() {
    let old = pat(51, 5_000);
    let new = pat(52, 3_000);

    let total = {
        let (map, l) = fresh();
        {
            let mut raw = open_raw(&map, &l);
            create_file(&mut raw, "/A.TXT", &old);
        }
        let mut rig = open_tier(&map, &l, TEST_BUDGET, TEST_BUDGET, -1);
        let h = rig.tier.open(&p("/A.TXT"), OpenFlags::TRUNCATE).unwrap();
        assert_eq!(rig.tier.write(h, &new).unwrap(), new.len());
        rig.tier.close(h).unwrap();
        let landed = *rig.landed.lock().unwrap();
        landed
    };
    assert!(total > 0);

    for cut in 0..=total {
        let (map, l) = fresh();
        {
            let mut raw = open_raw(&map, &l);
            create_file(&mut raw, "/A.TXT", &old);
        }
        {
            let mut rig = open_tier(&map, &l, TEST_BUDGET, TEST_BUDGET, cut as i64);
            if let Ok(h) = rig.tier.open(&p("/A.TXT"), OpenFlags::TRUNCATE) {
                let _ = rig.tier.write(h, &new);
                let _ = rig.tier.close(h);
            }
        }
        let mut raw = open_raw(&map, &l);
        let content = read_all(&mut raw, "/A.TXT");
        assert!(
            content == old || content == new,
            "cut={cut}: /A.TXT is neither old nor new ({} bytes)",
            content.len()
        );
        for entry in raw.read_dir(&p("/")).unwrap() {
            assert!(
                entry.name == "A.TXT" || entry.name.starts_with(".tier-tmp-"),
                "cut={cut}: unexpected entry {}",
                entry.name
            );
        }
        let mut raw2 = open_raw(&map, &l);
        assert_eq!(
            read_all(&mut raw2, "/A.TXT"),
            content,
            "cut={cut}: remount repair must be idempotent"
        );
    }

    // Nested subdirectory atomic replace also uses stack-formatted sibling temp.
    let (map, l) = fresh();
    {
        let mut raw = open_raw(&map, &l);
        raw.create_dir(&p("/SUB")).unwrap();
        create_file(&mut raw, "/SUB/A.TXT", &old);
    }
    let mut rig = open_tier(&map, &l, TEST_BUDGET, TEST_BUDGET, -1);
    let h = rig.tier.open(&p("/SUB/A.TXT"), OpenFlags::TRUNCATE).unwrap();
    assert_eq!(rig.tier.write(h, &new).unwrap(), new.len());
    rig.tier.close(h).unwrap();
    let mut raw = open_raw(&map, &l);
    assert_eq!(read_all(&mut raw, "/SUB/A.TXT"), new);
    let names: Vec<String> = raw
        .read_dir(&p("/SUB"))
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(names, vec!["A.TXT"]);
}

#[test]
fn writeback_overlong_temp_name_fails_cleanly_without_losing_ram_image() {
    let (map, l) = fresh();
    let payload = pat(61, 256);
    let mut rig = open_tier(&map, &l, TEST_BUDGET, TEST_BUDGET, -1);

    // 240-byte ASCII name: ".tier-tmp-1-" (12 B) + 240 B = 252 <= 255 UTF-16
    // code units, so stack formatting and exFAT write-back both succeed.
    let ok_name = "a".repeat(240);
    let ok_path = p(&format!("/{ok_name}"));
    let h_ok = rig.tier.open(&ok_path, OpenFlags::CREATE).unwrap();
    assert_eq!(rig.tier.write(h_ok, &payload).unwrap(), payload.len());
    rig.tier.close(h_ok).unwrap();
    let mut raw = open_raw(&map, &l);
    assert_eq!(read_all(&mut raw, &format!("/{ok_name}")), payload);

    // 760-byte name: ".tier-tmp-2-" + 760 B exceeds the 765-byte exFAT UTF-8
    // ceiling; write_back refuses with InvalidPath while preserving RAM bytes.
    let too_long = "b".repeat(760);
    let too_long_path = p(&format!("/{too_long}"));
    let h_long = rig.tier.open(&too_long_path, OpenFlags::CREATE).unwrap();
    assert_eq!(rig.tier.write(h_long, &payload).unwrap(), payload.len());
    assert_eq!(rig.tier.close(h_long).unwrap_err(), VfsError::InvalidPath);
    assert!(rig.tier.is_cached(&too_long_path));
    assert_eq!(rig.tier.stat(&too_long_path).unwrap().len, payload.len() as u64);
    let h_read = rig.tier.open(&too_long_path, OpenFlags::READ).unwrap();
    let mut got = vec![0u8; payload.len()];
    assert_eq!(rig.tier.read(h_read, &mut got).unwrap(), payload.len());
    assert_eq!(got, payload);
    assert_eq!(rig.tier.close(h_read).unwrap_err(), VfsError::InvalidPath);
}
