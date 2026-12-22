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



#[test]
fn dirty_eviction_path_refusal_keeps_selected_image_handle_and_disk_untouched() {
    for nested in [false, true] {
        let (map, l) = fresh();
        {
            let mut raw = open_raw(&map, &l);
            if nested { raw.create_dir(&p("/Sub")).unwrap(); }
            create_file(&mut raw, "/BIG.TXT", b"xxxx");
        }
        let mut rig = open_tier(&map, &l, 4, 4, -1);
        let path = p(if nested { "/Sub/D.TXT" } else { "/D.TXT" });
        let dirty = rig.tier.open(&path, OpenFlags::CREATE).unwrap();
        rig.tier.write(dirty, b"DIRT").unwrap();
        let before = map.lock().unwrap().clone();
        for under_reserve in [false, true] {
            let mut calls = 0;
            assert_eq!(rig.tier.open_with_key_reserve(&p("/BIG.TXT"), OpenFlags::READ, |text, n| {
                calls += 1;
                assert!(text.is_empty());
                if calls == 3 {
                    // Cache key, handle key, then the selected victim's
                    // complete temporary pathname before any write-back.
                    assert!(n > path.as_display().len());
                    return if under_reserve { Ok(()) } else { Err(()) };
                }
                text.try_reserve_exact(n).map_err(|_| ())
            }).unwrap_err(), VfsError::AllocationRefused);
            assert_eq!(calls, 3);
            assert_eq!(*map.lock().unwrap(), before);
            assert_eq!(*rig.landed.lock().unwrap(), 0);
            assert_eq!(rig.tier.cached_bytes(), 4);
            assert!(rig.tier.is_cached(&path));
            assert!(!rig.tier.is_cached(&p("/BIG.TXT")));
            assert_eq!(rig.tier.seek(dirty, SeekFrom::Current(0)).unwrap(), 4);
            rig.tier.seek(dirty, SeekFrom::Start(0)).unwrap();
            let mut bytes = [0u8; 4];
            assert_eq!(rig.tier.read(dirty, &mut bytes).unwrap(), 4);
            assert_eq!(&bytes, b"DIRT");
        }
        let loaded = rig.tier.open(&p("/BIG.TXT"), OpenFlags::READ).unwrap();
        assert_eq!(loaded.0, 2, "refused cold opens must not publish a handle");
        let mut bytes = [0u8; 4];
        assert_eq!(rig.tier.read(loaded, &mut bytes).unwrap(), 4);
        assert_eq!(&bytes, b"xxxx");
        rig.tier.close(loaded).unwrap();
        rig.tier.close(dirty).unwrap();
        assert_eq!(read_all(&mut open_raw(&map, &l), path.as_display()), b"DIRT");
    }
}

#[test]
fn later_dirty_path_refusal_keeps_prior_evictions_and_preserves_unfinished_victim() {
    let mut committed_prefix = None;
    for control in [true, false] {
        let (map, l) = fresh();
        {
            let mut raw = open_raw(&map, &l);
            for (name, bytes) in [("/CLEAN.TXT", &b"cccc"[..]),
                ("/MID.TXT", &b"mmmmmmmm"[..]), ("/BIG.TXT", &b"xxxxxxxxxxxx"[..])] {
                create_file(&mut raw, name, bytes);
            }
        }
        let mut rig = open_tier(&map, &l, 12, 12, -1);
        assert_eq!(read_all(&mut rig.tier, "/CLEAN.TXT"), b"cccc"); // handle 1, closed
        let a = rig.tier.open(&p("/A.TXT"), OpenFlags::CREATE).unwrap();
        rig.tier.write(a, b"aaaa").unwrap();
        let b = rig.tier.open(&p("/B.TXT"), OpenFlags::CREATE).unwrap();
        rig.tier.write(b, b"bbbb").unwrap();
        let before = map.lock().unwrap().clone();
        if control {
            // An 8-byte admission evicts exactly CLEAN and dirty A, then
            // stops. Its complete disk image is the required failure prefix.
            assert_eq!(read_all(&mut rig.tier, "/MID.TXT"), b"mmmmmmmm");
            assert!(!rig.tier.is_cached(&p("/CLEAN.TXT")));
            assert!(!rig.tier.is_cached(&p("/A.TXT")));
            assert!(rig.tier.is_cached(&p("/B.TXT")));
            committed_prefix = Some(map.lock().unwrap().clone());
            continue;
        }
        let mut calls = 0;
        assert_eq!(rig.tier.open_with_key_reserve(&p("/BIG.TXT"), OpenFlags::READ, |text, n| {
            calls += 1;
            assert!(text.is_empty());
            if calls == 4 { return Err(()); } // B, after A's path and commit
            text.try_reserve_exact(n).map_err(|_| ())
        }).unwrap_err(), VfsError::AllocationRefused);
        assert_eq!(calls, 4);
        assert_eq!(&*map.lock().unwrap(), committed_prefix.as_ref().unwrap());
        assert_ne!(*map.lock().unwrap(), before, "earlier evictions are not rolled back");
        assert!(!rig.tier.is_cached(&p("/CLEAN.TXT")));
        assert!(!rig.tier.is_cached(&p("/A.TXT")));
        assert!(rig.tier.is_cached(&p("/B.TXT")));
        assert!(!rig.tier.is_cached(&p("/BIG.TXT")));
        assert_eq!(rig.tier.cached_bytes(), 4);
        assert_eq!(rig.tier.seek(a, SeekFrom::Current(0)).unwrap_err(), VfsError::NotFound);
        assert_eq!(rig.tier.seek(b, SeekFrom::Current(0)).unwrap(), 4);
        rig.tier.seek(b, SeekFrom::Start(0)).unwrap();
        let mut bytes = [0u8; 4];
        assert_eq!(rig.tier.read(b, &mut bytes).unwrap(), 4);
        assert_eq!(&bytes, b"bbbb");
        let mut raw = open_raw(&map, &l);
        assert_eq!(read_all(&mut raw, "/A.TXT"), b"aaaa");
        assert_eq!(raw.stat(&p("/B.TXT")).unwrap_err(), VfsError::NotFound);
        rig.tier.close(a).unwrap();
        let loaded = rig.tier.open(&p("/BIG.TXT"), OpenFlags::READ).unwrap();
        assert_eq!(loaded.0, 4, "failed admission does not consume the next ID");
        rig.tier.close(loaded).unwrap();
        rig.tier.close(b).unwrap();
        assert_eq!(read_all(&mut open_raw(&map, &l), "/B.TXT"), b"bbbb");
    }
}

#[test]
fn rename_with_spare_handle_capacity_only_reserves_the_new_cache_key() {
    let (map, l) = fresh();
    let mut rig = open_tier(&map, &l, TEST_BUDGET, TEST_BUDGET, -1);
    let from = p("/A.TXT");
    let to = p("/DESTINATION-LONG.TXT");
    let mut reserve = |key: &mut String, n: usize| {
        key.try_reserve_exact(n + to.as_display().len()).map_err(|_| ())?;
        assert!(key.capacity() >= to.as_display().len());
        Ok(())
    };
    let a = rig.tier.open_with_key_reserve(&from, OpenFlags::CREATE, &mut reserve).unwrap();
    rig.tier.write(a, b"DATA").unwrap();
    let b = rig.tier.open_with_key_reserve(&from, OpenFlags::READ, &mut reserve).unwrap();
    let before = map.lock().unwrap().clone();
    let mut calls = 0;
    rig.tier.rename_with_key_reserve(&from, &to, |key, n| {
        calls += 1;
        assert!(key.is_empty(), "no retarget reservation needed for either handle");
        assert_eq!(n, to.as_display().len());
        key.try_reserve_exact(n).map_err(|_| ())
    }).unwrap();
    assert_eq!(calls, 1);
    assert_eq!(*map.lock().unwrap(), before);
    assert_eq!(rig.tier.seek(a, SeekFrom::Current(0)).unwrap(), 4);
    assert_eq!(rig.tier.seek(b, SeekFrom::Current(0)).unwrap(), 0);
    let mut bytes = [0u8; 4];
    assert_eq!(rig.tier.read(b, &mut bytes).unwrap(), 4);
    assert_eq!(&bytes, b"DATA");
    rig.tier.close(a).unwrap();
    rig.tier.close(b).unwrap();
    let mut raw = open_raw(&map, &l);
    assert_eq!(raw.stat(&from).unwrap_err(), VfsError::NotFound);
    assert_eq!(read_all(&mut raw, "/DESTINATION-LONG.TXT"), b"DATA");
}

#[test]
fn borrowed_key_lookups_preserve_normalized_paths_and_handle_cursors() {
    let (map, l) = fresh();
    let mut rig = open_tier(&map, &l, TEST_BUDGET, TEST_BUDGET, -1);
    let path = p("//A.TXT/");
    let h = rig.tier.open(&path, OpenFlags::CREATE).unwrap();
    assert_eq!(rig.tier.write(h, b"abcde").unwrap(), 5);
    assert!(rig.tier.is_cached(&p("A.TXT")));
    assert_eq!(rig.tier.stat(&p("/A.TXT")).unwrap().len, 5);
    assert_eq!(rig.tier.seek(h, SeekFrom::Start(1)).unwrap(), 1);
    let mut out = [0u8; 2];
    assert_eq!(rig.tier.read(h, &mut out).unwrap(), 2);
    assert_eq!(&out, b"bc");
    assert_eq!(rig.tier.seek(h, SeekFrom::Current(0)).unwrap(), 3);
    rig.tier.close(h).unwrap();
    assert_eq!(read_all(&mut open_raw(&map, &l), "/A.TXT"), b"abcde");
    rig.tier.remove(&p("A.TXT")).unwrap();
    assert!(!rig.tier.is_cached(&path));
    assert_eq!(rig.tier.stat(&path).unwrap_err(), VfsError::NotFound);
    assert_eq!(rig.tier.cached_bytes(), 0);

    // A passthrough handle owns no string key, even when the provider refuses.
    create_file(&mut open_raw(&map, &l), "/B.TXT", b"disk");
    let mut pass = open_tier(&map, &l, 0, 0, -1);
    let h = pass.tier.open_with_key_reserve(&p("/B.TXT"), OpenFlags::READ,
        |_, _| panic!("passthrough lookup must not reserve a key")).unwrap();
    let mut out = [0u8; 4];
    assert_eq!(pass.tier.read(h, &mut out).unwrap(), 4);
    assert_eq!(&out, b"disk");
    pass.tier.close(h).unwrap();
}

#[test]
fn open_key_refusals_precede_eviction_truncation_and_handle_publication() {
    // Cold read, cold truncate, RAM-only create, and warm truncate: refuse
    // each actual owner, including the second (handle) owner after cache key.
    for mode in 0..4 {
        let owners = if mode == 3 { 1 } else { 2 };
        for fail_at in 1..=owners {
            let (map, l) = fresh();
            {
                let mut raw = open_raw(&map, &l);
                create_file(&mut raw, "/KEEP.TXT", b"0123456789abcdef");
                create_file(&mut raw, "/OLD.TXT", b"old disk");
            }
            let mut rig = open_tier(&map, &l, 16, 16, -1);
            assert_eq!(read_all(&mut rig.tier, "/KEEP.TXT"), b"0123456789abcdef");
            let (path, flags) = match mode {
                0 => (p("/OLD.TXT"), OpenFlags::READ),
                1 => (p("/OLD.TXT"), OpenFlags::TRUNCATE),
                2 => (p("/NEW.TXT"), OpenFlags::CREATE),
                _ => (p("/KEEP.TXT"), OpenFlags::TRUNCATE),
            };
            let before = map.lock().unwrap().clone();
            let mut calls = 0;
            assert_eq!(rig.tier.open_with_key_reserve(&path, flags, |key, n| {
                calls += 1;
                if calls == fail_at { return Err(()); }
                key.try_reserve_exact(n).map_err(|_| ())
            }).unwrap_err(), VfsError::AllocationRefused);
            assert_eq!(calls, fail_at);
            assert_eq!(*map.lock().unwrap(), before);
            assert_eq!(rig.tier.cached_entries(), 1);
            assert_eq!(rig.tier.cached_bytes(), 16);
            assert!(rig.tier.is_cached(&p("/KEEP.TXT")));
            let h = rig.tier.open(&p("/KEEP.TXT"), OpenFlags::READ).unwrap();
            assert_eq!(h.0, 2, "a refused open must not consume a handle ID");
            let mut out = [0u8; 16];
            assert_eq!(rig.tier.read(h, &mut out).unwrap(), 16);
            assert_eq!(&out, b"0123456789abcdef");
            rig.tier.close(h).unwrap();
            assert_eq!(read_all(&mut open_raw(&map, &l), "/OLD.TXT"), b"old disk");
        }
    }
    let (map, l) = fresh();
    let mut rig = open_tier(&map, &l, TEST_BUDGET, TEST_BUDGET, -1);
    assert_eq!(rig.tier.open_with_key_reserve(&p("/A.TXT"), OpenFlags::CREATE,
        |_, _| Ok(())).unwrap_err(), VfsError::AllocationRefused);
    assert_eq!(rig.tier.cached_entries(), 0, "under-reservation is a refusal too");
}

#[test]
fn keyless_eviction_keeps_clean_first_lru_and_commits_dirty_before_removal() {
    let (map, l) = fresh();
    {
        let mut raw = open_raw(&map, &l);
        for (name, bytes) in [("/A.TXT", &b"aaaa"[..]), ("/B.TXT", &b"bbbb"[..]),
            ("/C.TXT", &b"cccc"[..]), ("/BIG.TXT", &b"xxxxxxxxxxxx"[..])] {
            create_file(&mut raw, name, bytes);
        }
    }
    let mut rig = open_tier(&map, &l, 12, 12, -1);
    let dirty = rig.tier.open(&p("/D.TXT"), OpenFlags::CREATE).unwrap();
    rig.tier.write(dirty, b"dddd").unwrap();
    assert_eq!(read_all(&mut rig.tier, "/A.TXT"), b"aaaa");
    assert_eq!(read_all(&mut rig.tier, "/B.TXT"), b"bbbb");
    // Refresh A: B is now the clean LRU, despite A sorting first.
    assert_eq!(read_all(&mut rig.tier, "/A.TXT"), b"aaaa");
    // Exactly B must leave; older dirty D and refreshed clean A stay.
    assert_eq!(read_all(&mut rig.tier, "/C.TXT"), b"cccc");
    assert!(rig.tier.is_cached(&p("/A.TXT")));
    assert!(!rig.tier.is_cached(&p("/B.TXT")));
    assert!(rig.tier.is_cached(&p("/D.TXT")));
    assert_eq!(rig.tier.disk_stat(&p("/D.TXT")).unwrap_err(), VfsError::NotFound);
    // A, then C, then D must leave to fit BIG; dirty D is durable before its drop.
    assert_eq!(read_all(&mut rig.tier, "/BIG.TXT"), b"xxxxxxxxxxxx");
    assert_eq!(rig.tier.cached_bytes(), 12);
    assert_eq!(rig.tier.cached_entries(), 1);
    assert!(!rig.tier.is_cached(&p("/D.TXT")));
    assert_eq!(read_all(&mut open_raw(&map, &l), "/D.TXT"), b"dddd");
    rig.tier.close(dirty).unwrap();

    // Dirty write-back refusal must leave the selected entry and its handle
    // intact; the existing open policy falls back to the disk for the miss.
    let (map, l) = fresh();
    create_file(&mut open_raw(&map, &l), "/A.TXT", b"aaaa");
    let mut rig = open_tier(&map, &l, 4, 4, -1);
    let dirty = rig.tier.open(&p("/D.TXT"), OpenFlags::CREATE).unwrap();
    rig.tier.write(dirty, b"dddd").unwrap();
    *rig.budget.lock().unwrap() = 0;
    assert_eq!(read_all(&mut rig.tier, "/A.TXT"), b"aaaa");
    assert!(rig.tier.is_cached(&p("/D.TXT")));
    assert!(!rig.tier.is_cached(&p("/A.TXT")));
    assert_eq!(rig.tier.cached_bytes(), 4);
    rig.tier.seek(dirty, SeekFrom::Start(0)).unwrap();
    let mut bytes = [0u8; 4];
    assert_eq!(rig.tier.read(dirty, &mut bytes).unwrap(), 4);
    assert_eq!(&bytes, b"dddd");
    *rig.budget.lock().unwrap() = -1;
    rig.tier.close(dirty).unwrap();
    assert_eq!(read_all(&mut open_raw(&map, &l), "/D.TXT"), b"dddd");
}

#[test]
fn rename_key_refusals_precede_dirty_writeback_and_every_handle_retarget() {
    for fail_at in 1usize..=3 {
        let (map, l) = fresh();
        {
            let mut raw = open_raw(&map, &l);
            create_file(&mut raw, "/A.TXT", b"old");
            create_file(&mut raw, "/DESTINATION-LONG.TXT", b"stale target");
        }
        let mut rig = open_tier(&map, &l, TEST_BUDGET, TEST_BUDGET, -1);
        assert_eq!(read_all(&mut rig.tier, "/DESTINATION-LONG.TXT"), b"stale target");
        let from = p("/A.TXT");
        let to = p("/DESTINATION-LONG.TXT");
        let mut h1_capacity = 0;
        let h1 = rig.tier.open_with_key_reserve(&from, OpenFlags::TRUNCATE, |key, n| {
            key.try_reserve_exact(n).map_err(|_| ())?;
            h1_capacity = key.capacity(); // last owner is the handle
            Ok(())
        }).unwrap();
        rig.tier.write(h1, b"NEW!").unwrap();
        rig.tier.seek(h1, SeekFrom::Start(1)).unwrap();
        let mut h2_capacity = 0;
        let h2 = rig.tier.open_with_key_reserve(&from, OpenFlags::READ, |key, n| {
            key.try_reserve_exact(n).map_err(|_| ())?;
            h2_capacity = key.capacity();
            Ok(())
        }).unwrap();
        // Allocators may return extra capacity. Inject at each reservation
        // that can actually occur; a handle already large enough cannot
        // have a reservation failure at this rename.
        let reachable = 1 + usize::from(h1_capacity < to.as_display().len())
            + usize::from(h2_capacity < to.as_display().len());
        let fail_at = fail_at.min(reachable);
        rig.tier.seek(h2, SeekFrom::Start(2)).unwrap();
        let before = map.lock().unwrap().clone();
        let mut calls = 0;
        assert_eq!(rig.tier.rename_with_key_reserve(&from, &to, |key, n| {
            calls += 1;
            if calls == fail_at { return Err(()); }
            key.try_reserve_exact(n).map_err(|_| ())
        }).unwrap_err(), VfsError::AllocationRefused);
        assert_eq!(calls, fail_at);
        assert_eq!(*map.lock().unwrap(), before, "no write-back or rename before all keys fit");
        assert_eq!(rig.tier.cached_bytes(), 4 + b"stale target".len());
        for (h, pos, expected) in [(h1, 1, b'E'), (h2, 2, b'W')] {
            assert_eq!(rig.tier.seek(h, SeekFrom::Current(0)).unwrap(), pos);
            let mut byte = [0u8; 1];
            assert_eq!(rig.tier.read(h, &mut byte).unwrap(), 1);
            assert_eq!(byte[0], expected);
        }
        rig.tier.rename(&from, &to).unwrap();
        assert!(!rig.tier.is_cached(&from));
        assert!(rig.tier.is_cached(&to));
        assert_eq!(rig.tier.cached_bytes(), 4, "stale destination is subtracted exactly once");
        for h in [h1, h2] {
            rig.tier.seek(h, SeekFrom::Start(0)).unwrap();
            let mut bytes = [0u8; 4];
            assert_eq!(rig.tier.read(h, &mut bytes).unwrap(), 4);
            assert_eq!(&bytes, b"NEW!");
            rig.tier.close(h).unwrap();
        }
        let mut raw = open_raw(&map, &l);
        assert_eq!(raw.stat(&from).unwrap_err(), VfsError::NotFound);
        assert_eq!(read_all(&mut raw, "/DESTINATION-LONG.TXT"), b"NEW!");
    }
}

#[test]
fn ram_only_rename_key_refusals_preserve_dirty_file_and_publish_only_new_name() {
    for fail_at in 1usize..=3 {
        let (map, l) = fresh();
        let mut rig = open_tier(&map, &l, TEST_BUDGET, TEST_BUDGET, -1);
        let from = p("/A.TXT");
        let to = p("/RAM-DESTINATION-LONG.TXT");
        let mut h1_capacity = 0;
        let h1 = rig.tier.open_with_key_reserve(&from, OpenFlags::CREATE, |key, n| {
            key.try_reserve_exact(n).map_err(|_| ())?;
            h1_capacity = key.capacity(); // last owner is the handle
            Ok(())
        }).unwrap();
        rig.tier.write(h1, b"RAM!").unwrap();
        let mut h2_capacity = 0;
        let h2 = rig.tier.open_with_key_reserve(&from, OpenFlags::READ, |key, n| {
            key.try_reserve_exact(n).map_err(|_| ())?;
            h2_capacity = key.capacity();
            Ok(())
        }).unwrap();
        // Allocators may return extra capacity. Inject at each reservation
        // that can actually occur; a handle already large enough cannot
        // have a reservation failure at this rename.
        let reachable = 1 + usize::from(h1_capacity < to.as_display().len())
            + usize::from(h2_capacity < to.as_display().len());
        let fail_at = fail_at.min(reachable);
        let before = map.lock().unwrap().clone();
        let mut calls = 0;
        assert_eq!(rig.tier.rename_with_key_reserve(&from, &to, |key, n| {
            calls += 1;
            if calls == fail_at { return Err(()); }
            key.try_reserve_exact(n).map_err(|_| ())
        }).unwrap_err(), VfsError::AllocationRefused);
        assert_eq!(calls, fail_at);
        assert_eq!(*map.lock().unwrap(), before);
        assert!(rig.tier.is_cached(&from));
        assert!(!rig.tier.is_cached(&to));
        assert_eq!(rig.tier.seek(h1, SeekFrom::Current(0)).unwrap(), 4);
        assert_eq!(rig.tier.seek(h2, SeekFrom::Current(0)).unwrap(), 0);
        rig.tier.rename(&from, &to).unwrap();
        assert_eq!(*map.lock().unwrap(), before, "RAM-only rename must not publish at old path");
        let mut bytes = [0u8; 4];
        assert_eq!(rig.tier.read(h2, &mut bytes).unwrap(), 4);
        assert_eq!(&bytes, b"RAM!");
        rig.tier.close(h1).unwrap();
        rig.tier.close(h2).unwrap();
        let mut raw = open_raw(&map, &l);
        assert_eq!(raw.stat(&from).unwrap_err(), VfsError::NotFound);
        assert_eq!(read_all(&mut raw, "/RAM-DESTINATION-LONG.TXT"), b"RAM!");
    }
}

#[test]
fn rename_writeback_refusal_retains_old_key_dirty_data_and_open_handle() {
    let (map, l) = fresh();
    create_file(&mut open_raw(&map, &l), "/A.TXT", b"old");
    let mut rig = open_tier(&map, &l, TEST_BUDGET, TEST_BUDGET, -1);
    let from = p("/A.TXT");
    let to = p("/LONG-NEW-NAME.TXT");
    let h = rig.tier.open(&from, OpenFlags::TRUNCATE).unwrap();
    rig.tier.write(h, b"NEW!").unwrap();
    *rig.budget.lock().unwrap() = 0;
    assert_eq!(rig.tier.rename(&from, &to).unwrap_err(), VfsError::Io);
    assert!(rig.tier.is_cached(&from));
    assert!(!rig.tier.is_cached(&to));
    assert_eq!(rig.tier.seek(h, SeekFrom::Current(0)).unwrap(), 4);
    rig.tier.seek(h, SeekFrom::Start(0)).unwrap();
    let mut bytes = [0u8; 4];
    assert_eq!(rig.tier.read(h, &mut bytes).unwrap(), 4);
    assert_eq!(&bytes, b"NEW!");
    assert_eq!(read_all(&mut open_raw(&map, &l), "/A.TXT"), b"old");
    *rig.budget.lock().unwrap() = -1;
    rig.tier.rename(&from, &to).unwrap();
    rig.tier.close(h).unwrap();
    let mut raw = open_raw(&map, &l);
    assert_eq!(raw.stat(&from).unwrap_err(), VfsError::NotFound);
    assert_eq!(read_all(&mut raw, "/LONG-NEW-NAME.TXT"), b"NEW!");

    // Calibrate the exact writes of write_back alone using the same image.
    // Refuse the following outer rename's first write, after the new bytes
    // have already been made durable under the old name.
    let writes_to_close = {
        let (map, l) = fresh();
        create_file(&mut open_raw(&map, &l), "/A.TXT", b"old");
        let mut rig = open_tier(&map, &l, TEST_BUDGET, TEST_BUDGET, -1);
        let h = rig.tier.open(&p("/A.TXT"), OpenFlags::TRUNCATE).unwrap();
        rig.tier.write(h, b"NEW!").unwrap();
        rig.tier.close(h).unwrap();
        let n = *rig.landed.lock().unwrap();
        n
    };
    assert!(writes_to_close > 0);
    let (map, l) = fresh();
    create_file(&mut open_raw(&map, &l), "/A.TXT", b"old");
    let mut rig = open_tier(&map, &l, TEST_BUDGET, TEST_BUDGET, -1);
    let h = rig.tier.open(&from, OpenFlags::TRUNCATE).unwrap();
    rig.tier.write(h, b"NEW!").unwrap();
    *rig.budget.lock().unwrap() = writes_to_close as i64;
    assert_eq!(rig.tier.rename(&from, &to).unwrap_err(), VfsError::Io);
    assert_eq!(*rig.landed.lock().unwrap(), writes_to_close);
    assert!(rig.tier.is_cached(&from));
    assert!(!rig.tier.is_cached(&to));
    assert_eq!(rig.tier.seek(h, SeekFrom::Current(0)).unwrap(), 4);
    let mut raw = open_raw(&map, &l);
    assert_eq!(read_all(&mut raw, "/A.TXT"), b"NEW!");
    assert_eq!(raw.stat(&to).unwrap_err(), VfsError::NotFound);
    *rig.budget.lock().unwrap() = -1;
    rig.tier.rename(&from, &to).unwrap();
    rig.tier.seek(h, SeekFrom::Start(0)).unwrap();
    let mut bytes = [0u8; 4];
    assert_eq!(rig.tier.read(h, &mut bytes).unwrap(), 4);
    assert_eq!(&bytes, b"NEW!");
    rig.tier.close(h).unwrap();
    assert_eq!(read_all(&mut open_raw(&map, &l), "/LONG-NEW-NAME.TXT"), b"NEW!");
}

#[test]
fn merged_listing_key_refusals_preserve_order_duplicates_and_all_ram_images() {
    let (map, l) = fresh();
    {
        let mut raw = open_raw(&map, &l);
        create_file(&mut raw, "/Z.TXT", b"disk z");
        create_file(&mut raw, "/SHARED.TXT", b"old");
    }
    let mut rig = open_tier(&map, &l, TEST_BUDGET, TEST_BUDGET, -1);
    let mut handles = Vec::new();
    for (name, bytes) in [("/B.TXT", &b"bb"[..]), ("/A.TXT", &b"a"[..]),
        ("/SHARED.TXT", &b"updated"[..])] {
        let flags = if name == "/SHARED.TXT" { OpenFlags::TRUNCATE } else { OpenFlags::CREATE };
        let h = rig.tier.open(&p(name), flags).unwrap();
        rig.tier.write(h, bytes).unwrap();
        handles.push(h);
    }
    let before = map.lock().unwrap().clone();
    for fail_at in 1..=2 {
        let mut calls = 0;
        assert_eq!(rig.tier.read_dir_with_key_reserve(&p("/"), |key, n| {
            calls += 1;
            if calls == fail_at { return Err(()); }
            key.try_reserve_exact(n).map_err(|_| ())
        }).unwrap_err(), VfsError::AllocationRefused);
        assert_eq!(calls, fail_at);
        assert_eq!(*map.lock().unwrap(), before);
        assert_eq!(rig.tier.cached_entries(), 3);
        assert_eq!(rig.tier.cached_bytes(), 10);
    }
    let mut calls = 0;
    let entries = rig.tier.read_dir_with_key_reserve(&p("/"), |key, n| {
        assert!(key.is_empty());
        calls += 1;
        key.try_reserve_exact(n).map_err(|_| ())
    }).unwrap();
    assert_eq!(calls, 2, "disk duplicates need no owned key");
    let names: Vec<_> = entries.iter().map(|entry| entry.name.as_str()).collect();
    assert_eq!(names, vec!["Z.TXT", "SHARED.TXT", "A.TXT", "B.TXT"]);
    assert_eq!(entries.iter().map(|entry| entry.len).collect::<Vec<_>>(), vec![6, 3, 1, 2]);
    assert_eq!(*map.lock().unwrap(), before);
    for h in handles { rig.tier.close(h).unwrap(); }
    let mut raw = open_raw(&map, &l);
    assert_eq!(read_all(&mut raw, "/A.TXT"), b"a");
    assert_eq!(read_all(&mut raw, "/B.TXT"), b"bb");
    assert_eq!(read_all(&mut raw, "/SHARED.TXT"), b"updated");
}


#[test]
fn in_place_ram_handles_survive_missing_entries_and_rebind_at_the_old_cursor() {
    let (map, l) = fresh();
    let mut rig = open_tier(&map, &l, TEST_BUDGET, TEST_BUDGET, -1);
    let path = p("/A.TXT");
    let h = rig.tier.open(&path, OpenFlags::CREATE).unwrap();
    rig.tier.write(h, b"abcdef").unwrap();
    rig.tier.seek(h, SeekFrom::Start(2)).unwrap();
    // Existing policy allows removing a RAM-only entry with an open handle.
    rig.tier.remove(&path).unwrap();
    assert_eq!(rig.tier.cached_bytes(), 0);
    let mut bytes = [0xcc; 2];
    for _ in 0..2 {
        assert_eq!(rig.tier.read(h, &mut bytes).unwrap_err(), VfsError::NotFound);
        assert_eq!(bytes, [0xcc; 2]);
        assert_eq!(rig.tier.seek(h, SeekFrom::Current(-3)).unwrap_err(), VfsError::NotFound);
        assert_eq!(rig.tier.write_with_reserve(h, b"x",
            |_, _| panic!("missing entry must precede reservation")).unwrap_err(), VfsError::NotFound);
    }
    // Reusing the same key makes the old handle's surviving cursor observable.
    let replacement = rig.tier.open(&path, OpenFlags::CREATE).unwrap();
    rig.tier.write(replacement, b"uvwxyz").unwrap();
    assert_eq!(rig.tier.seek(h, SeekFrom::Current(0)).unwrap(), 2);
    assert_eq!(rig.tier.read(h, &mut bytes).unwrap(), 2);
    assert_eq!(&bytes, b"wx");
    assert_eq!(rig.tier.seek(h, SeekFrom::Current(0)).unwrap(), 4);
    rig.tier.close(replacement).unwrap();
    rig.tier.close(h).unwrap();
    assert_eq!(rig.tier.read(h, &mut bytes).unwrap_err(), VfsError::InvalidPath);
    let absent = aios_vfs::Handle(u64::MAX);
    assert_eq!(rig.tier.read(absent, &mut bytes).unwrap_err(), VfsError::InvalidPath);
    assert_eq!(rig.tier.seek(absent, SeekFrom::Start(0)).unwrap_err(), VfsError::InvalidPath);
    assert_eq!(rig.tier.write(absent, b"x").unwrap_err(), VfsError::InvalidPath);
}

#[test]
fn in_place_ram_seek_and_growth_refusals_leave_cursor_bytes_and_accounting_unchanged() {
    let (map, l) = fresh();
    let mut rig = open_tier(&map, &l, TEST_BUDGET, TEST_BUDGET, -1);
    let path = p("/A.TXT");
    let h = rig.tier.open(&path, OpenFlags::CREATE).unwrap();
    rig.tier.write(h, b"abcdef").unwrap();
    rig.tier.seek(h, SeekFrom::Start(2)).unwrap();
    for pos in [SeekFrom::Start(u64::MAX), SeekFrom::Current(-3), SeekFrom::End(-7)] {
        assert_eq!(rig.tier.seek(h, pos).unwrap_err(), VfsError::OutOfRange);
        assert_eq!(rig.tier.seek(h, SeekFrom::Current(0)).unwrap(), 2);
        assert_eq!(rig.tier.cached_bytes(), 6);
    }
    rig.tier.seek(h, SeekFrom::End(0)).unwrap();
    let mut calls = 0;
    assert_eq!(rig.tier.write_with_reserve(h, b"XY", |data, additional| {
        calls += 1;
        assert_eq!(data.as_slice(), b"abcdef");
        assert_eq!(additional, 2);
        Err(())
    }).unwrap_err(), VfsError::Io);
    assert_eq!(calls, 1);
    assert_eq!(rig.tier.seek(h, SeekFrom::Current(0)).unwrap(), 6);
    assert_eq!(rig.tier.cached_bytes(), 6);
    assert_eq!(rig.tier.stat(&path).unwrap().len, 6);
    rig.tier.seek(h, SeekFrom::Start(0)).unwrap();
    let mut bytes = [0u8; 6];
    assert_eq!(rig.tier.read(h, &mut bytes).unwrap(), 6);
    assert_eq!(&bytes, b"abcdef");
    assert_eq!(rig.tier.write(h, b"XY").unwrap(), 2);
    assert_eq!(rig.tier.seek(h, SeekFrom::Current(0)).unwrap(), 8);
    assert_eq!(rig.tier.cached_bytes(), 8);
    rig.tier.close(h).unwrap();
    assert_eq!(read_all(&mut open_raw(&map, &l), "/A.TXT"), b"abcdefXY");
}

#[test]
fn in_place_write_advances_before_failed_eviction_and_keeps_both_handles() {
    let (map, l) = fresh();
    let mut rig = open_tier(&map, &l, 8, 8, -1);
    let a = rig.tier.open(&p("/A.TXT"), OpenFlags::CREATE).unwrap();
    rig.tier.write(a, b"aaaa").unwrap();
    let b = rig.tier.open(&p("/B.TXT"), OpenFlags::CREATE).unwrap();
    rig.tier.write(b, b"bbbb").unwrap();
    *rig.budget.lock().unwrap() = 0;
    // The RAM write commits before the older dirty victim's write-back fails.
    assert_eq!(rig.tier.write(b, b"cccc").unwrap_err(), VfsError::Io);
    assert_eq!(rig.tier.seek(b, SeekFrom::Current(0)).unwrap(), 8);
    assert_eq!(rig.tier.cached_bytes(), 12);
    assert!(rig.tier.is_cached(&p("/A.TXT")));
    assert!(rig.tier.is_cached(&p("/B.TXT")));
    rig.tier.seek(a, SeekFrom::Start(0)).unwrap();
    let mut first = [0u8; 4];
    assert_eq!(rig.tier.read(a, &mut first).unwrap(), 4);
    assert_eq!(&first, b"aaaa");
    rig.tier.seek(b, SeekFrom::Start(0)).unwrap();
    let mut second = [0u8; 8];
    assert_eq!(rig.tier.read(b, &mut second).unwrap(), 8);
    assert_eq!(&second, b"bbbbcccc");
    *rig.budget.lock().unwrap() = -1;
    // Retry eviction without changing bytes or moving the write cursor.
    assert_eq!(rig.tier.write_with_reserve(b, b"",
        |_, _| panic!("empty write within length needs no growth")).unwrap(), 0);
    assert_eq!(rig.tier.seek(b, SeekFrom::Current(0)).unwrap(), 8);
    assert_eq!(rig.tier.cached_bytes(), 8);
    assert!(!rig.tier.is_cached(&p("/A.TXT")));
    assert_eq!(rig.tier.read(a, &mut first).unwrap_err(), VfsError::NotFound);
    rig.tier.close(a).unwrap();
    assert_eq!(read_all(&mut open_raw(&map, &l), "/A.TXT"), b"aaaa");

    // Close deliberately retains its existing consume-even-on-error contract.
    *rig.budget.lock().unwrap() = 0;
    assert_eq!(rig.tier.close(b).unwrap_err(), VfsError::Io);
    assert_eq!(rig.tier.read(b, &mut second).unwrap_err(), VfsError::InvalidPath);
    assert!(rig.tier.is_cached(&p("/B.TXT")), "dirty bytes remain recoverable via flush");
    *rig.budget.lock().unwrap() = -1;
    rig.tier.flush_cache().unwrap();
    assert_eq!(rig.tier.cached_bytes(), 0);
    assert_eq!(read_all(&mut open_raw(&map, &l), "/B.TXT"), b"bbbbcccc");
}

#[test]
fn in_place_disk_handles_survive_read_write_seek_and_read_only_errors() {
    let (map, l) = fresh();
    create_file(&mut open_raw(&map, &l), "/A.TXT", b"abc");
    let mut rig = open_tier(&map, &l, 0, 0, -1);
    let h = rig.tier.open(&p("/A.TXT"), OpenFlags::READ_WRITE).unwrap();
    assert_eq!(rig.tier.cached_entries(), 0, "positive-length file must use disk handle");
    rig.tier.seek(h, SeekFrom::Start(1)).unwrap();
    *rig.reads_ok.lock().unwrap() = false;
    let mut byte = [0xcc; 1];
    assert_eq!(rig.tier.read(h, &mut byte).unwrap_err(), VfsError::Io);
    assert_eq!(byte, [0xcc]);
    *rig.reads_ok.lock().unwrap() = true;
    assert_eq!(rig.tier.seek(h, SeekFrom::Current(0)).unwrap(), 1);
    assert_eq!(rig.tier.read(h, &mut byte).unwrap(), 1);
    assert_eq!(&byte, b"b");
    for pos in [SeekFrom::Start(u64::MAX), SeekFrom::End(-4)] {
        assert_eq!(rig.tier.seek(h, pos).unwrap_err(), VfsError::OutOfRange);
        assert_eq!(rig.tier.seek(h, SeekFrom::Current(0)).unwrap(), 2);
    }
    rig.tier.seek(h, SeekFrom::End(0)).unwrap();
    *rig.budget.lock().unwrap() = 0;
    assert_eq!(rig.tier.write(h, b"!").unwrap_err(), VfsError::Io);
    assert_eq!(rig.tier.seek(h, SeekFrom::Current(0)).unwrap(), 3);
    rig.tier.seek(h, SeekFrom::Start(0)).unwrap();
    let mut bytes = [0u8; 3];
    assert_eq!(rig.tier.read(h, &mut bytes).unwrap(), 3);
    assert_eq!(&bytes, b"abc");
    *rig.budget.lock().unwrap() = -1;
    assert_eq!(rig.tier.write(h, b"!").unwrap(), 1);
    assert_eq!(rig.tier.seek(h, SeekFrom::Current(0)).unwrap(), 4);
    rig.tier.close(h).unwrap();
    assert_eq!(rig.tier.read(h, &mut byte).unwrap_err(), VfsError::InvalidPath);

    let ro = rig.tier.open(&p("/A.TXT"), OpenFlags::READ).unwrap();
    assert_eq!(rig.tier.write(ro, b"x").unwrap_err(), VfsError::ReadOnly);
    assert_eq!(rig.tier.seek(ro, SeekFrom::Current(0)).unwrap(), 0);
    assert_eq!(rig.tier.read(ro, &mut byte).unwrap(), 1);
    assert_eq!(&byte, b"a");
    rig.tier.close(ro).unwrap();
    assert_eq!(read_all(&mut open_raw(&map, &l), "/A.TXT"), b"abc!");
}


#[test]
fn open_table_refusals_preserve_create_truncate_and_cold_cache() {
    for flags in [OpenFlags::READ, OpenFlags::TRUNCATE, OpenFlags::CREATE] {
        for refused_kind in ["handle", "cache"] {
            for under_reserve in [false, true] {
                let (map, l) = fresh();
                assert!(l.volume_length >= (1u64 << 20) / l.ss);
                create_file(&mut open_raw(&map, &l), "/Old", b"original");
                let mut rig = open_tier(&map, &l, TEST_BUDGET, TEST_BUDGET, -1);
                let path = if flags.create { p("/New") } else { p("/Old") };
                let before = map.lock().unwrap().clone();
                let mut refused = 0;
                assert_eq!(rig.tier.open_with_entry_reserve(&path, flags, |kind, allocate| {
                    if kind == refused_kind {
                        refused += 1;
                        if under_reserve { Ok(()) } else { Err(()) }
                    } else { allocate() }
                }).unwrap_err(), VfsError::AllocationRefused);
                assert_eq!(refused, 1);
                assert_eq!(rig.tier.cached_bytes(), 0);
                assert_eq!(rig.tier.cached_entries(), 0);
                assert_eq!(*map.lock().unwrap(), before);
                assert_eq!(*rig.landed.lock().unwrap(), 0);
                assert_eq!(rig.tier.stat(&p("/Old")).unwrap().len, 8);
                assert_eq!(rig.tier.stat(&p("/New")).unwrap_err(), VfsError::NotFound);
                let h = rig.tier.open(&p("/Old"), OpenFlags::READ).unwrap();
                assert_eq!(h.0, 1, "refusal must not publish or consume a handle");
                let mut bytes = [0u8; 8];
                assert_eq!(rig.tier.read(h, &mut bytes).unwrap(), bytes.len());
                assert_eq!(&bytes, b"original");
                rig.tier.close(h).unwrap();
                let retry = rig.tier.open(&path, flags).unwrap();
                rig.tier.close(retry).unwrap();
                if flags.truncate || flags.create {
                    assert_eq!(rig.tier.stat(&path).unwrap().len, 0);
                }
            }
        }
    }
}

#[test]
fn warm_handle_table_refusal_keeps_cached_bytes_and_live_cursors() {
    let (map, l) = fresh();
    let mut rig = open_tier(&map, &l, TEST_BUDGET, TEST_BUDGET, -1);
    let path = p("/Warm");
    let original = rig.tier.open(&path, OpenFlags::CREATE).unwrap();
    rig.tier.write(original, b"abc").unwrap();
    rig.tier.seek(original, SeekFrom::Start(1)).unwrap();
    let mut held = vec![original];
    let mut full = false;
    for _ in 0..1024 {
        let before = map.lock().unwrap().clone();
        let mut refused = 0;
        let result = rig.tier.open_with_entry_reserve(&path, OpenFlags::READ, |kind, _| {
            assert_eq!(kind, "handle");
            refused += 1;
            Err(())
        });
        match result {
            Ok(h) => {
                assert_eq!(refused, 0, "spare capacity must not call the provider");
                assert_eq!(h.0, held.last().unwrap().0 + 1);
                held.push(h);
            }
            Err(error) => {
                assert_eq!(error, VfsError::AllocationRefused);
                assert_eq!(refused, 1);
                assert_eq!(*map.lock().unwrap(), before);
                full = true;
                break;
            }
        }
    }
    assert!(full, "bounded fill must reach a real handle-table growth request");
    for under_reserve in [false, true] {
        let before = map.lock().unwrap().clone();
        let mut calls = 0;
        assert_eq!(rig.tier.open_with_entry_reserve(&path, OpenFlags::TRUNCATE, |kind, _| {
            assert_eq!(kind, "handle");
            calls += 1;
            if under_reserve { Ok(()) } else { Err(()) }
        }).unwrap_err(), VfsError::AllocationRefused);
        assert_eq!(calls, 1);
        assert_eq!(*map.lock().unwrap(), before);
        assert_eq!(rig.tier.cached_entries(), 1);
        assert_eq!(rig.tier.cached_bytes(), 3);
        assert_eq!(rig.tier.stat(&path).unwrap().len, 3);
        assert_eq!(rig.tier.seek(original, SeekFrom::Current(0)).unwrap(), 1);
        for h in &held[1..] { assert_eq!(rig.tier.seek(*h, SeekFrom::Current(0)).unwrap(), 0); }
    }
    let mut bytes = [0u8; 2];
    assert_eq!(rig.tier.read(original, &mut bytes).unwrap(), 2);
    assert_eq!(&bytes, b"bc");
    let next = rig.tier.open(&path, OpenFlags::READ).unwrap();
    assert_eq!(next.0, held.last().unwrap().0 + 1);
    rig.tier.close(next).unwrap();
    for h in held { rig.tier.close(h).unwrap(); }
    assert_eq!(read_all(&mut open_raw(&map, &l), "/Warm"), b"abc");
}

#[test]
fn passthrough_handle_table_refusal_precedes_backing_open() {
    let (map, l) = fresh();
    create_file(&mut open_raw(&map, &l), "/Disk", b"disk image");
    let mut rig = open_tier(&map, &l, 0, 0, -1);
    let path = p("/Disk");
    let mut held = vec![rig.tier.open(&path, OpenFlags::READ).unwrap()];
    let mut full = false;
    for _ in 0..1024 {
        let mut calls = 0;
        let result = rig.tier.open_with_entry_reserve(&path, OpenFlags::READ, |kind, _| {
            assert_eq!(kind, "handle");
            calls += 1;
            Err(())
        });
        match result {
            Err(error) => {
                assert_eq!(error, VfsError::AllocationRefused);
                assert_eq!(calls, 1);
                full = true;
                break;
            }
            Ok(h) => { assert_eq!(calls, 0); held.push(h); }
        }
    }
    assert!(full);
    rig.tier.seek(held[0], SeekFrom::Start(2)).unwrap();
    for flags in [OpenFlags::READ, OpenFlags::TRUNCATE] {
        for under_reserve in [false, true] {
            let before = map.lock().unwrap().clone();
            let landed_before = *rig.landed.lock().unwrap();
            let mut calls = 0;
            assert_eq!(rig.tier.open_with_entry_reserve(&path, flags, |kind, _| {
                assert_eq!(kind, "handle"); calls += 1;
                if under_reserve { Ok(()) } else { Err(()) }
            }).unwrap_err(), VfsError::AllocationRefused);
            assert_eq!(calls, 1);
            assert_eq!(*map.lock().unwrap(), before);
            assert_eq!(*rig.landed.lock().unwrap(), landed_before);
            assert_eq!(rig.tier.stat(&path).unwrap().len, 10);
            assert_eq!(rig.tier.cached_entries(), 0);
            assert_eq!(rig.tier.cached_bytes(), 0);
            assert_eq!(rig.tier.seek(held[0], SeekFrom::Current(0)).unwrap(), 2);
        }
    }
    let mut bytes = [0u8; 4];
    assert_eq!(rig.tier.read(held[0], &mut bytes).unwrap(), 4);
    assert_eq!(&bytes, b"sk i");
    let next = rig.tier.open(&path, OpenFlags::READ).unwrap();
    assert_eq!(next.0, held.last().unwrap().0 + 1);
    rig.tier.close(next).unwrap();
    for h in held { rig.tier.close(h).unwrap(); }
    assert_eq!(read_all(&mut open_raw(&map, &l), "/Disk"), b"disk image");
}

#[test]
fn cache_table_refusal_precedes_dirty_eviction_and_sorted_rename_reuses_slot() {
    let (map, l) = fresh();
    create_file(&mut open_raw(&map, &l), "/Cold", b"C");
    let mut rig = open_tier(&map, &l, 1, 1, -1);
    let writer = rig.tier.open(&p("/Z"), OpenFlags::CREATE).unwrap();
    rig.tier.write(writer, b"Z").unwrap();
    let mut fillers = Vec::new();
    let mut full = false;
    for i in 0..1024 {
        let path = p(&format!("/F{i:04}"));
        let count = rig.tier.cached_entries();
        let before = map.lock().unwrap().clone();
        let mut calls = 0;
        match rig.tier.open_with_entry_reserve(&path, OpenFlags::CREATE, |kind, allocate| {
            if kind == "cache" { calls += 1; Err(()) } else { allocate() }
        }) {
            Ok(h) => { assert_eq!(calls, 0); fillers.push(h); }
            Err(error) => {
                assert_eq!(error, VfsError::AllocationRefused);
                assert_eq!(calls, 1);
                assert_eq!(rig.tier.cached_entries(), count);
                assert_eq!(*map.lock().unwrap(), before);
                assert_eq!(rig.tier.stat(&path).unwrap_err(), VfsError::NotFound);
                full = true;
                break;
            }
        }
    }
    assert!(full, "bounded fill must reach a real cache-table growth request");
    let count = rig.tier.cached_entries();
    for under_reserve in [false, true] {
        let before = map.lock().unwrap().clone();
        let mut calls = 0;
        assert_eq!(rig.tier.open_with_entry_reserve(&p("/Cold"), OpenFlags::READ, |kind, allocate| {
            if kind == "cache" {
                calls += 1;
                if under_reserve { Ok(()) } else { Err(()) }
            } else { allocate() }
        }).unwrap_err(), VfsError::AllocationRefused);
        assert_eq!(calls, 1);
        assert_eq!(*map.lock().unwrap(), before, "dirty victim must not be written back");
        assert_eq!(rig.tier.cached_entries(), count);
        assert_eq!(rig.tier.cached_bytes(), 1);
        assert!(rig.tier.is_cached(&p("/Z")));
        assert!(!rig.tier.is_cached(&p("/Cold")));
        assert_eq!(rig.tier.seek(writer, SeekFrom::Current(0)).unwrap(), 1);
    }
    // The cache is full, but rename reuses the removed key's storage slot.
    // RAM-only entries must still merge in sorted key order, not insertion order.
    rig.tier.rename(&p("/Z"), &p("/A")).unwrap();
    assert_eq!(rig.tier.cached_entries(), count);
    assert_eq!(rig.tier.cached_bytes(), 1);
    assert!(!rig.tier.is_cached(&p("/Z")));
    assert!(rig.tier.is_cached(&p("/A")));
    let names: Vec<_> = rig.tier.read_dir(&p("/")).unwrap().into_iter().map(|e| e.name).collect();
    let mut expected = vec!["Cold".to_string(), "A".to_string()];
    expected.extend((0..fillers.len()).map(|i| format!("F{i:04}")));
    assert_eq!(names, expected);
    rig.tier.seek(writer, SeekFrom::Start(0)).unwrap();
    let mut byte = [0u8; 1];
    assert_eq!(rig.tier.read(writer, &mut byte).unwrap(), 1);
    assert_eq!(&byte, b"Z");
    rig.tier.close(writer).unwrap();
    for h in fillers { rig.tier.close(h).unwrap(); }
    assert_eq!(read_all(&mut open_raw(&map, &l), "/A"), b"Z");
}
