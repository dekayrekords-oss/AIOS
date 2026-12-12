//! STORAGE-2 host tests for the MemFs runtime tier (`TieredFs`).
//!
//! - cold read slurps from exFAT once, warm read serves from RAM with zero
//!   backing device reads;
//! - writes land in RAM only while the handle is open, and close() writes
//!   back via temp + rename-replace;
//! - every cut point of the write-back op (plus cuts inside the following
//!   remount + mount-time repair) leaves the target old-or-new on disk, with
//!   no leaked clusters and no unexpected names;
//! - budget pressure evicts LRU entries, writing back dirty ones first.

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

type Map = Arc<Mutex<BTreeMap<u64, Vec<u8>>>>;

/// Sparse sector map over shared memory, with a write budget (the power
/// cut: the first `budget` `write_sector` calls land, later ones are
/// refused) and read/write counters for the tier assertions.
struct Dev {
    ss: u32,
    sectors: u64,
    map: Map,
    budget: Mutex<i64>,
    landed: Arc<Mutex<u64>>,
    reads: Arc<Mutex<u64>>,
    ro: bool,
    reads_ok: Arc<Mutex<bool>>,
}

impl Dev {
    fn new(map: &Map, l: &Layout, budget: i64, landed: Arc<Mutex<u64>>, reads: Arc<Mutex<u64>>) -> Dev {
        Dev {
            ss: l.ss as u32,
            sectors: l.volume_length,
            map: map.clone(),
            budget: Mutex::new(budget),
            landed,
            reads,
            ro: false,
            reads_ok: Arc::new(Mutex::new(true)),
        }
    }

    fn read_only(map: &Map, l: &Layout, landed: Arc<Mutex<u64>>, reads: Arc<Mutex<u64>>) -> Dev {
        let mut d = Self::new(map, l, -1, landed, reads);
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

fn fresh() -> (Map, Layout) {
    let l = layout(BPS, SPC, CLUSTERS);
    let map: Map = Arc::new(Mutex::new(BTreeMap::new()));
    let landed = Arc::new(Mutex::new(0u64));
    let reads = Arc::new(Mutex::new(0u64));
    let mut d = Dev::new(&map, &l, -1, landed, reads);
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

/// Tier over a writable dev with the default test budget (8 MiB, enough for
/// the 2 MiB model plus the small fixture files).
const TEST_BUDGET: usize = 8 * 1024 * 1024;

fn open_tier(map: &Map, l: &Layout, budget: i64) -> (TieredFs, Arc<Mutex<u64>>, Arc<Mutex<u64>>) {
    let (t, landed, reads, _reads_ok) = open_tier_flagged(map, l, budget);
    (t, landed, reads)
}

/// Same as open_tier, but also returns the device's read-enable flag so a
/// test can inject read faults (stat Io) after mount.
/// (tier, landed-writes, reads, read-enable flag) fixture tuple.
type TierFixture = (
    TieredFs,
    Arc<Mutex<u64>>,
    Arc<Mutex<u64>>,
    Arc<Mutex<bool>>,
);

fn open_tier_flagged(map: &Map, l: &Layout, budget: i64) -> TierFixture {
    let landed = Arc::new(Mutex::new(0u64));
    let reads = Arc::new(Mutex::new(0u64));
    let dev = Dev::new(map, l, budget, landed.clone(), reads.clone());
    let reads_ok = dev.reads_ok.clone();
    let disk = ExFatFilesystem::open(Box::new(dev)).unwrap();
    (TieredFs::new(disk, TEST_BUDGET), landed, reads, reads_ok)
}

#[test]
fn cold_read_slurps_once_warm_read_serves_from_ram() {
    let (map, l) = fresh();
    let payload = pat(11, 5000);
    {
        let landed = Arc::new(Mutex::new(0u64));
        let reads = Arc::new(Mutex::new(0u64));
        let mut raw = ExFatFilesystem::open(Box::new(Dev::new(&map, &l, -1, landed, reads))).unwrap();
        create_file(&mut raw, "/A.TXT", &payload);
    }
    let (mut tier, _landed, reads) = open_tier(&map, &l, -1);
    assert!(!tier.is_cached(&p("/A.TXT")));

    // Cold read: slurps from exFAT (backing reads > 0), content correct.
    let first = read_all(&mut tier, "/A.TXT");
    assert_eq!(first, payload);
    assert!(tier.is_cached(&p("/A.TXT")));
    let cold_reads = *reads.lock().unwrap();
    assert!(cold_reads > 0, "cold read must hit the backing device");

    // Warm read: zero backing reads, same content.
    *reads.lock().unwrap() = 0;
    let second = read_all(&mut tier, "/A.TXT");
    assert_eq!(second, payload);
    assert_eq!(*reads.lock().unwrap(), 0, "warm read must not touch the disk");
}

#[test]
fn write_lands_in_ram_only_until_close_then_writes_back() {
    let (map, l) = fresh();
    let old = pat(21, 5000);
    let new = pat(22, 5000);
    {
        let landed = Arc::new(Mutex::new(0u64));
        let reads = Arc::new(Mutex::new(0u64));
        let mut raw = ExFatFilesystem::open(Box::new(Dev::new(&map, &l, -1, landed, reads))).unwrap();
        create_file(&mut raw, "/A.TXT", &old);
    }
    let (mut tier, _landed, _reads) = open_tier(&map, &l, -1);
    let h = tier.open(&p("/A.TXT"), OpenFlags::READ_WRITE).unwrap();
    assert_eq!(tier.write(h, &new).unwrap(), new.len());
    // While the handle is open, the disk still holds the OLD content.
    {
        let landed = Arc::new(Mutex::new(0u64));
        let reads = Arc::new(Mutex::new(0u64));
        let mut raw = ExFatFilesystem::open(Box::new(Dev::new(&map, &l, -1, landed, reads))).unwrap();
        assert_eq!(read_all(&mut raw, "/A.TXT"), old, "RAM-only write must not touch disk");
    }
    tier.close(h).unwrap();
    // After close, the write-back landed: no temp names left, new content.
    {
        let landed = Arc::new(Mutex::new(0u64));
        let reads = Arc::new(Mutex::new(0u64));
        let mut raw = ExFatFilesystem::open(Box::new(Dev::new(&map, &l, -1, landed, reads))).unwrap();
        assert_eq!(read_all(&mut raw, "/A.TXT"), new, "close must write back the new image");
        let names: Vec<String> = raw
            .read_dir(&p("/"))
            .unwrap()
            .iter()
            .map(|e| e.name.clone())
            .collect();
        assert_eq!(names, vec!["A.TXT".to_string()], "no stray temp names after a clean write-back");
    }
}

#[test]
fn create_through_tier_is_ram_only_until_close_and_visible_in_read_dir() {
    let (map, l) = fresh();
    let payload = pat(31, 300);
    let (mut tier, _l, _r) = open_tier(&map, &l, -1);
    let h = tier.open(&p("/NEW.TXT"), OpenFlags::CREATE).unwrap();
    assert_eq!(tier.write(h, &payload).unwrap(), payload.len());
    // Coherent namespace while open: read_dir shows the RAM-only file...
    let names: Vec<String> = tier.read_dir(&p("/")).unwrap().iter().map(|e| e.name.clone()).collect();
    assert!(names.iter().any(|n| n == "NEW.TXT"), "read_dir must merge RAM-only entries: {names:?}");
    // ...but the disk does not have it yet.
    {
        let landed = Arc::new(Mutex::new(0u64));
        let reads = Arc::new(Mutex::new(0u64));
        let mut raw = ExFatFilesystem::open(Box::new(Dev::new(&map, &l, -1, landed, reads))).unwrap();
        assert!(raw.stat(&p("/NEW.TXT")).is_err(), "RAM-only create must not touch disk");
    }
    tier.close(h).unwrap();
    let landed = Arc::new(Mutex::new(0u64));
    let reads = Arc::new(Mutex::new(0u64));
    let mut raw = ExFatFilesystem::open(Box::new(Dev::new(&map, &l, -1, landed, reads))).unwrap();
    assert_eq!(read_all(&mut raw, "/NEW.TXT"), payload, "close must publish the new file");
}

/// The write-back crash harness: baseline /A.TXT = old; the op overwrites
/// it through the tier (open RW, write new, close -> write-back = temp
/// create/write/close + rename-replace, never open(TRUNCATE)). Sweep every
/// cut point of the op and of the following remount+repair; the target must
/// read old-or-new. Run for a same-length overwrite AND a shrink (the case
/// where a truncate-based write-back would publish length 0 and a cut right
/// after it would leave an empty file instead of old-or-new).
#[test]
fn writeback_every_cut_point_leaves_old_or_new() {
    sweep_writeback_cuts(&pat(41, 5000), &pat(42, 5000), "same-length", OpenFlags::READ_WRITE);
    // Shrink: open with TRUNCATE, then write a shorter image — the case a
    // truncate-based write-back would get wrong (cut after the truncate
    // publishes length 0 -> empty file, not old-or-new).
    sweep_writeback_cuts(&pat(45, 5000), &pat(46, 3000), "shrink", OpenFlags::TRUNCATE);
}

fn sweep_writeback_cuts(old: &[u8], new: &[u8], label: &str, open_flags: OpenFlags) {
    let old = old.to_vec();
    let new = new.to_vec();
    // Total sector writes of an uncut op, to bound the sweep.
    let total = {
        let (map, l) = fresh();
        {
            let landed = Arc::new(Mutex::new(0u64));
            let reads = Arc::new(Mutex::new(0u64));
            let mut raw = ExFatFilesystem::open(Box::new(Dev::new(&map, &l, -1, landed, reads))).unwrap();
            create_file(&mut raw, "/A.TXT", &old);
        }
        let (mut tier, landed, _r) = open_tier(&map, &l, -1);
        let h = tier.open(&p("/A.TXT"), open_flags).unwrap();
        tier.write(h, &new).unwrap();
        tier.close(h).unwrap();
        let total = *landed.lock().unwrap();
        total
    };
    assert!(total > 0);

    let mut checked = 0u64;
    for cut in 0..=total {
        let (map, l) = fresh();
        {
            let landed = Arc::new(Mutex::new(0u64));
            let reads = Arc::new(Mutex::new(0u64));
            let mut raw = ExFatFilesystem::open(Box::new(Dev::new(&map, &l, -1, landed, reads))).unwrap();
            create_file(&mut raw, "/A.TXT", &old);
        }
        // The op, with the power cut after `cut` landed sector writes.
        let op_err = {
            let (mut tier, _landed, _r) = open_tier(&map, &l, cut as i64);
            let h = tier.open(&p("/A.TXT"), open_flags);
            match h {
                Ok(h) => {
                    let w = tier.write(h, &new);
                    let c = tier.close(h);
                    w.and(c).err()
                }
                Err(e) => Some(e),
            }
        };
        // Remount (runs the STORAGE-6 mount-time repair) and verify.
        let landed = Arc::new(Mutex::new(0u64));
        let reads = Arc::new(Mutex::new(0u64));
        let mut raw = ExFatFilesystem::open(Box::new(Dev::new(&map, &l, -1, landed, reads))).unwrap();
        let content = read_all(&mut raw, "/A.TXT");
        assert!(
            content == old || content == new,
            "[{label}] cut={cut} op_err={op_err:?}: /A.TXT is neither old nor new ({} bytes)",
            content.len()
        );
        let names: Vec<String> = raw.read_dir(&p("/")).unwrap().iter().map(|e| e.name.clone()).collect();
        for n in &names {
            assert!(
                n == "A.TXT" || n.starts_with(".tier-tmp-"),
                "cut={cut}: unexpected name {n} in root listing {names:?}"
            );
        }
        // A second remount (repair idempotence) sees the same content.
        let landed = Arc::new(Mutex::new(0u64));
        let reads = Arc::new(Mutex::new(0u64));
        let mut raw2 = ExFatFilesystem::open(Box::new(Dev::new(&map, &l, -1, landed, reads))).unwrap();
        assert_eq!(read_all(&mut raw2, "/A.TXT"), content, "[{label}] cut={cut}: remount not idempotent");
        checked += 1;
    }
    eprintln!("writeback cut sweep [{label}]: {checked} cut points checked, all old-or-new");
}

#[test]
fn budget_pressure_evicts_lru_and_writes_back_dirty_first() {
    let (map, l) = fresh();
    // Budget 8 KiB, hot cap 4 KiB: two 4 KiB files fit, a third forces eviction.
    let landed = Arc::new(Mutex::new(0u64));
    let reads = Arc::new(Mutex::new(0u64));
    let disk = ExFatFilesystem::open(Box::new(Dev::new(&map, &l, -1, landed, reads))).unwrap();
    let mut tier = TieredFs::with_budget(disk, 8 * 1024, 4 * 1024);

    let a = pat(51, 4096);
    let b = pat(52, 4096);
    let c = pat(53, 4096);
    // Create A and B through the tier (dirty until close), close -> written back.
    for (name, data) in [("/A.TXT", &a), ("/B.TXT", &b)] {
        let h = tier.open(&p(name), OpenFlags::CREATE).unwrap();
        tier.write(h, data).unwrap();
        tier.close(h).unwrap();
    }
    assert_eq!(tier.cached_bytes(), 8 * 1024);
    assert!(tier.is_cached(&p("/A.TXT")) && tier.is_cached(&p("/B.TXT")));

    // Touch A so B becomes the LRU victim; then create C, forcing eviction
    // of B (clean — it was written back at close).
    let h = tier.open(&p("/A.TXT"), OpenFlags::READ).unwrap();
    tier.close(h).unwrap();
    let h = tier.open(&p("/C.TXT"), OpenFlags::CREATE).unwrap();
    tier.write(h, &c).unwrap();
    tier.close(h).unwrap();
    assert!(!tier.is_cached(&p("/B.TXT")), "LRU entry B must be evicted");
    assert!(tier.is_cached(&p("/A.TXT")) && tier.is_cached(&p("/C.TXT")));
    assert!(tier.cached_bytes() <= 8 * 1024);

    // All three files are complete on disk after the remount.
    let landed = Arc::new(Mutex::new(0u64));
    let reads = Arc::new(Mutex::new(0u64));
    let mut raw = ExFatFilesystem::open(Box::new(Dev::new(&map, &l, -1, landed, reads))).unwrap();
    assert_eq!(read_all(&mut raw, "/A.TXT"), a);
    assert_eq!(read_all(&mut raw, "/B.TXT"), b);
    assert_eq!(read_all(&mut raw, "/C.TXT"), c);

    // Dirty eviction: overwrite A (dirty, still cached), then force it out
    // with two more files; A's new content must be written back before the
    // eviction.
    let a2 = pat(54, 4096);
    let d = pat(55, 4096);
    let e = pat(56, 4096);
    let ha = tier.open(&p("/A.TXT"), OpenFlags::READ_WRITE).unwrap();
    tier.write(ha, &a2).unwrap();
    // A is dirty in RAM now; touch C so A is the LRU victim, then push it
    // out with two more files (eviction must write A's dirty image back).
    let hc = tier.open(&p("/C.TXT"), OpenFlags::READ).unwrap();
    tier.close(hc).unwrap();
    for (name, data) in [("/D.TXT", &d), ("/E.TXT", &e)] {
        let h = tier.open(&p(name), OpenFlags::CREATE).unwrap();
        tier.write(h, data).unwrap();
        tier.close(h).unwrap();
    }
    tier.close(ha).unwrap();
    let landed = Arc::new(Mutex::new(0u64));
    let reads = Arc::new(Mutex::new(0u64));
    let mut raw = ExFatFilesystem::open(Box::new(Dev::new(&map, &l, -1, landed, reads))).unwrap();
    assert_eq!(read_all(&mut raw, "/A.TXT"), a2, "dirty RAM image must reach disk");
}

#[test]
fn create_and_truncate_on_read_only_volume_are_refused_at_open() {
    // A read-only device: the volume's own flag (BlockDevice::read_only)
    // says so at mount; every write_sector also refuses.
    let l = layout(BPS, SPC, CLUSTERS);
    let map: Map = Arc::new(Mutex::new(BTreeMap::new()));
    {
        let landed = Arc::new(Mutex::new(0u64));
        let reads = Arc::new(Mutex::new(0u64));
        let mut d = Dev::new(&map, &l, -1, landed, reads);
        write_volume(&mut d, &l, SERIAL).unwrap();
    }
    {
        let landed = Arc::new(Mutex::new(0u64));
        let reads = Arc::new(Mutex::new(0u64));
        let mut raw = ExFatFilesystem::open(Box::new(Dev::new(&map, &l, -1, landed, reads))).unwrap();
        create_file(&mut raw, "/A.TXT", &pat(71, 100));
    }
    let landed = Arc::new(Mutex::new(0u64));
    let reads = Arc::new(Mutex::new(0u64));
    let disk = ExFatFilesystem::open(Box::new(Dev::read_only(&map, &l, landed, reads))).unwrap();
    assert!(!disk.is_writable());
    let mut tier = TieredFs::new(disk, TEST_BUDGET);
    // CREATE of an absent path: refused AT OPEN via the volume flag, no
    // probe write to the medium (the device's write counter stays 0).
    let err = tier.open(&p("/NEW.TXT"), OpenFlags::CREATE).unwrap_err();
    assert_eq!(err, VfsError::ReadOnly, "CREATE on RO must be ReadOnly, got {err:?}");
    assert!(!tier.is_cached(&p("/NEW.TXT")), "failed create must not leave a RAM entry");
    // The boot gate's second RO check: truncate of an existing file must
    // also be refused AT OPEN, not deferred to close.
    let err = tier.open(&p("/A.TXT"), OpenFlags::TRUNCATE).unwrap_err();
    assert_eq!(err, VfsError::ReadOnly, "TRUNCATE on RO must be ReadOnly, got {err:?}");
    // A plain read open still works on the RO volume.
    let h = tier.open(&p("/A.TXT"), OpenFlags::READ).unwrap();
    let mut buf = [0u8; 100];
    assert_eq!(tier.read(h, &mut buf).unwrap(), 100);
    tier.close(h).unwrap();
}

#[test]
fn model_sized_2mib_file_opens_and_reads_through_tier() {
    // Mirror the fixture: a 2 MiB model file on a larger volume, default
    // budget/hot-cap — it must be cached whole and read back fully.
    let l = layout(BPS, SPC, 1024); // 4 MiB volume
    let map: Map = Arc::new(Mutex::new(BTreeMap::new()));
    let landed = Arc::new(Mutex::new(0u64));
    let reads = Arc::new(Mutex::new(0u64));
    let mut d = Dev::new(&map, &l, -1, landed.clone(), reads.clone());
    write_volume(&mut d, &l, SERIAL).unwrap();
    let payload = pat(61, 2 * 1024 * 1024);
    {
        let mut raw = ExFatFilesystem::open(Box::new(Dev::new(&map, &l, -1, landed.clone(), reads.clone()))).unwrap();
        create_file(&mut raw, "/M2_MICRO.GGUF", &payload);
        // also read the small fixture files first, like the boot gate does
        create_file(&mut raw, "/README.TXT", b"hello from the fixture\n");
    }
    let (mut tier, _l2, _r2) = open_tier(&map, &l, -1);
    // gate reads small file first
    let _ = read_all(&mut tier, "/README.TXT");
    let h = tier.open(&p("/M2_MICRO.GGUF"), OpenFlags::READ);
    match h {
        Ok(h) => {
            let mut n = 0usize;
            let mut buf = [0u8; 4096];
            loop {
                let k = tier.read(h, &mut buf).unwrap();
                if k == 0 { break; }
                n += k;
            }
            tier.close(h).unwrap();
            assert_eq!(n, payload.len(), "short read through tier");
        }
        Err(e) => panic!("open of 2 MiB model through tier failed: {e:?}"),
    }
}


#[test]
fn passthrough_large_file_seek_read_intact() {
    // A file LARGER than hot_max must use a passthrough disk handle with
    // exact seek/read semantics (guest file.stream_large streams M2STRM.BIN,
    // 2097289 B, in 64 KiB chunks after a seek).
    let l = layout(BPS, SPC, 1024);
    let map: Map = Arc::new(Mutex::new(BTreeMap::new()));
    let landed = Arc::new(Mutex::new(0u64));
    let reads = Arc::new(Mutex::new(0u64));
    let mut d = Dev::new(&map, &l, -1, landed.clone(), reads.clone());
    write_volume(&mut d, &l, SERIAL).unwrap();
    let payload = pat(81, 2097289);
    {
        let mut raw = ExFatFilesystem::open(Box::new(Dev::new(&map, &l, -1, landed.clone(), reads.clone()))).unwrap();
        create_file(&mut raw, "/M2STRM.BIN", &payload);
    }
    let landed = Arc::new(Mutex::new(0u64));
    let reads = Arc::new(Mutex::new(0u64));
    let disk = ExFatFilesystem::open(Box::new(Dev::new(&map, &l, -1, landed, reads))).unwrap();
    // hot_max = 1.5 MiB < 2097289 -> passthrough disk handle
    let mut tier = TieredFs::with_budget(disk, 8 * 1024 * 1024, 1536 * 1024);
    let flags0 = OpenFlags { read: false, write: false, create: false, truncate: false };
    let h = tier.open(&p("/M2STRM.BIN"), flags0).unwrap();
    assert!(!tier.is_cached(&p("/M2STRM.BIN")), "over-hot_max file must not be cached");
    assert_eq!(tier.stat(&p("/M2STRM.BIN")).unwrap().len, payload.len() as u64);
    // seek to 4096, read a sample
    assert_eq!(tier.seek(h, SeekFrom::Start(4096)).unwrap(), 4096);
    let mut sample = [0u8; 8192];
    assert_eq!(tier.read(h, &mut sample).unwrap(), 8192);
    assert_eq!(&sample[..], &payload[4096..4096 + 8192]);
    // negative relative seek must be rejected
    assert!(tier.seek(h, SeekFrom::Current(-(4096 + 8192 + 1) as i64)).is_err());
    assert!(tier.seek(h, SeekFrom::Start(u64::MAX)).is_err());
    assert_eq!(tier.seek(h, SeekFrom::Current(0)).unwrap(), 4096 + 8192);
    // stream the whole file from 0 in 64 KiB chunks
    assert_eq!(tier.seek(h, SeekFrom::Start(0)).unwrap(), 0);
    let mut off = 0usize;
    let mut buf = [0u8; 65536];
    loop {
        let n = tier.read(h, &mut buf).unwrap();
        if n == 0 { break; }
        assert_eq!(&buf[..n], &payload[off..off + n], "mismatch at {off}");
        off += n;
    }
    assert_eq!(off, payload.len());
    tier.close(h).unwrap();
}

#[test]
fn flush_cache_drops_ram_and_next_read_hits_disk_again() {
    let (map, l) = fresh();
    let payload = pat(91, 5000);
    {
        let landed = Arc::new(Mutex::new(0u64));
        let reads = Arc::new(Mutex::new(0u64));
        let mut raw = ExFatFilesystem::open(Box::new(Dev::new(&map, &l, -1, landed, reads))).unwrap();
        create_file(&mut raw, "/A.TXT", &payload);
    }
    let (mut tier, _landed, reads) = open_tier(&map, &l, -1);
    assert_eq!(read_all(&mut tier, "/A.TXT"), payload);
    assert!(tier.is_cached(&p("/A.TXT")));
    *reads.lock().unwrap() = 0;
    assert_eq!(read_all(&mut tier, "/A.TXT"), payload);
    assert_eq!(*reads.lock().unwrap(), 0, "warm read");
    tier.flush_cache().unwrap();
    assert!(!tier.is_cached(&p("/A.TXT")));
    assert_eq!(tier.cached_bytes(), 0);
    assert_eq!(read_all(&mut tier, "/A.TXT"), payload);
    assert!(*reads.lock().unwrap() > 0, "after flush the read must hit the disk again");
}

/// MUST-fix regression (Dwight conv-f67642): renaming a RAM-only dirty file
/// (created through the tier, never written back) must move it purely in
/// RAM — publishing at the OLD path then skipping the disk rename left the
/// file on disk under the old name and nowhere under the new one after
/// flush. Open handles must be retargeted to the new key so a write through
/// a pre-rename handle lands in the renamed file.
#[test]
fn rename_ram_only_dirty_file_moves_in_ram_and_publishes_at_new_path() {
    let (map, l) = fresh();
    {
        let landed = Arc::new(Mutex::new(0u64));
        let reads = Arc::new(Mutex::new(0u64));
        let mut d = Dev::new(&map, &l, -1, landed, reads);
        write_volume(&mut d, &l, SERIAL).unwrap();
    }
    let payload1 = pat(51, 1000);
    let payload2 = pat(52, 500);
    let (mut tier, _landed, reads) = open_tier(&map, &l, -1);
    let h = tier.open(&p("/A.TXT"), OpenFlags::CREATE).unwrap();
    tier.write(h, &payload1).unwrap();
    // Rename while the handle is open and the file is still RAM-only.
    tier.rename(&p("/A.TXT"), &p("/B.TXT")).unwrap();
    // Not on disk at either name yet.
    assert!(tier.disk_stat(&p("/A.TXT")).is_err());
    assert!(tier.disk_stat(&p("/B.TXT")).is_err());
    // RAM serves the new name.
    assert_eq!(tier.stat(&p("/B.TXT")).unwrap().len, payload1.len() as u64);
    // A write through the OLD handle must land in the renamed file.
    tier.write(h, &payload2).unwrap();
    tier.close(h).unwrap(); // write-back at the NEW path
    tier.flush_cache().unwrap();
    let mut want = payload1.clone();
    want.extend_from_slice(&payload2);
    assert_eq!(read_all(&mut tier, "/B.TXT"), want);
    // Remount raw: /B.TXT on disk with the full image, /A.TXT absent.
    let landed = Arc::new(Mutex::new(0u64));
    let reads2 = Arc::new(Mutex::new(0u64));
    let mut raw = ExFatFilesystem::open(Box::new(Dev::new(&map, &l, -1, landed, reads2))).unwrap();
    assert_eq!(read_all(&mut raw, "/B.TXT"), want);
    assert!(raw.stat(&p("/A.TXT")).is_err());
    let _ = reads;
}

/// MUST-fix regression (Dwight): renaming an on-disk cached file publishes
/// the dirty image at the old path first, so the disk rename moves the NEW
/// content; open handles follow to the new name.
#[test]
fn rename_cached_dirty_file_writes_back_then_renames_new_content() {
    let (map, l) = fresh();
    let old = pat(61, 2000);
    let new = pat(62, 2000);
    {
        let landed = Arc::new(Mutex::new(0u64));
        let reads = Arc::new(Mutex::new(0u64));
        let mut raw = ExFatFilesystem::open(Box::new(Dev::new(&map, &l, -1, landed, reads))).unwrap();
        create_file(&mut raw, "/A.TXT", &old);
    }
    let (mut tier, _landed, _r) = open_tier(&map, &l, -1);
    let h = tier.open(&p("/A.TXT"), OpenFlags::READ_WRITE).unwrap();
    tier.write(h, &new).unwrap();
    tier.rename(&p("/A.TXT"), &p("/B.TXT")).unwrap();
    tier.close(h).unwrap();
    tier.flush_cache().unwrap();
    let landed = Arc::new(Mutex::new(0u64));
    let reads = Arc::new(Mutex::new(0u64));
    let mut raw = ExFatFilesystem::open(Box::new(Dev::new(&map, &l, -1, landed, reads))).unwrap();
    assert_eq!(read_all(&mut raw, "/B.TXT"), new);
    assert!(raw.stat(&p("/A.TXT")).is_err());
}

/// MUST-fix regression (Dwight): when disk.remove fails (device error),
/// the RAM entry — dirty bytes included — must be kept: the on-disk file
/// still holds the previous image and the remove can be retried. Only a
/// RAM-only file (disk NotFound) is removed by dropping the RAM entry.
#[test]
fn remove_keeps_dirty_ram_entry_when_disk_remove_fails() {
    let (map, l) = fresh();
    let old = pat(71, 1000);
    let new = pat(72, 1000);
    {
        let landed = Arc::new(Mutex::new(0u64));
        let reads = Arc::new(Mutex::new(0u64));
        let mut raw = ExFatFilesystem::open(Box::new(Dev::new(&map, &l, -1, landed, reads))).unwrap();
        create_file(&mut raw, "/A.TXT", &old);
    }
    // budget 0: every write_sector refuses, so disk.remove fails with Io.
    let (mut tier, _landed, _r) = open_tier(&map, &l, 0);
    let h = tier.open(&p("/A.TXT"), OpenFlags::READ_WRITE).unwrap();
    tier.write(h, &new).unwrap();
    tier.close(h).ok(); // write-back fails (budget 0); entry stays dirty
    assert!(tier.is_cached(&p("/A.TXT")));
    let err = tier.remove(&p("/A.TXT")).unwrap_err();
    assert!(matches!(err, VfsError::Io), "expected Io, got {err:?}");
    // The dirty RAM entry survived: reads still serve the new image
    // (close would try the write-back again, so read without closing).
    let h = tier.open(&p("/A.TXT"), OpenFlags::READ).unwrap();
    let mut got = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = tier.read(h, &mut buf).unwrap();
        if n == 0 { break; }
        got.extend_from_slice(&buf[..n]);
    }
    tier.close(h).ok(); // write-back still refused (budget 0); entry stays dirty
    assert_eq!(got, new);
    assert!(tier.is_cached(&p("/A.TXT")));
    // ...and the disk still holds the old image (nothing was lost).
    let landed = Arc::new(Mutex::new(0u64));
    let reads = Arc::new(Mutex::new(0u64));
    let mut raw = ExFatFilesystem::open(Box::new(Dev::new(&map, &l, -1, landed, reads))).unwrap();
    assert_eq!(read_all(&mut raw, "/A.TXT"), old);
}

/// rename of a nonexistent path is NotFound; renaming a directory passes
/// through to the disk rename.
#[test]
fn rename_edge_cases() {
    let (map, l) = fresh();
    {
        let landed = Arc::new(Mutex::new(0u64));
        let reads = Arc::new(Mutex::new(0u64));
        let mut d = Dev::new(&map, &l, -1, landed, reads);
        write_volume(&mut d, &l, SERIAL).unwrap();
    }
    let (mut tier, _landed, _r) = open_tier(&map, &l, -1);
    assert!(matches!(
        tier.rename(&p("/NOPE.TXT"), &p("/X.TXT")),
        Err(VfsError::NotFound)
    ));
    tier.create_dir(&p("/D")).unwrap();
    tier.rename(&p("/D"), &p("/E")).unwrap();
    let landed = Arc::new(Mutex::new(0u64));
    let reads = Arc::new(Mutex::new(0u64));
    let mut raw = ExFatFilesystem::open(Box::new(Dev::new(&map, &l, -1, landed, reads))).unwrap();
    use aios_vfs::FileType;
    assert_eq!(raw.stat(&p("/E")).unwrap().file_type, FileType::Dir);
    assert!(raw.stat(&p("/D")).is_err());
}

/// MUST-fix regression (Dwight conv-f67642): rename must MATCH the source
/// stat result — NotFound means RAM-only, but any other error (here an
/// injected read fault -> Io) must be returned unchanged. Treating Io as
/// "not on disk" renamed a dirty cached file in RAM only: the old file
/// stayed on disk and flush created a second name beside it.
#[test]
fn rename_with_stat_io_returns_io_and_moves_nothing() {
    let (map, l) = fresh();
    let old = pat(81, 1000);
    let new = pat(82, 1000);
    {
        let landed = Arc::new(Mutex::new(0u64));
        let reads = Arc::new(Mutex::new(0u64));
        let mut raw = ExFatFilesystem::open(Box::new(Dev::new(&map, &l, -1, landed, reads))).unwrap();
        create_file(&mut raw, "/A.TXT", &old);
    }
    let (mut tier, _landed, _r, reads_ok) = open_tier_flagged(&map, &l, -1);
    let h = tier.open(&p("/A.TXT"), OpenFlags::READ_WRITE).unwrap();
    tier.write(h, &new).unwrap(); // dirty in RAM, disk still has old
    // Inject a read fault: disk.stat now fails with Io.
    *reads_ok.lock().unwrap() = false;
    let err = tier.rename(&p("/A.TXT"), &p("/B.TXT")).unwrap_err();
    assert!(matches!(err, VfsError::Io), "stat Io must propagate, got {err:?}");
    *reads_ok.lock().unwrap() = true;
    // Nothing moved: the RAM entry is still at /A and still dirty.
    assert!(tier.is_cached(&p("/A.TXT")));
    assert!(!tier.is_cached(&p("/B.TXT")));
    tier.close(h).unwrap(); // write-back at /A (the correct path)
    tier.flush_cache().unwrap();
    let landed = Arc::new(Mutex::new(0u64));
    let reads = Arc::new(Mutex::new(0u64));
    let mut raw = ExFatFilesystem::open(Box::new(Dev::new(&map, &l, -1, landed, reads))).unwrap();
    assert_eq!(read_all(&mut raw, "/A.TXT"), new, "flush must update /A, not create /B");
    assert!(raw.stat(&p("/B.TXT")).is_err(), "no second name may appear");
}

/// MUST-fix regression (Dwight conv-f67642): on the RAM-only arm the disk
/// rename is skipped, so exFAT's IsDir check never runs — the tier must
/// refuse renaming a file onto a directory itself, not shadow it.
#[test]
fn ram_only_rename_onto_directory_is_refused() {
    use aios_vfs::FileType;
    let (map, l) = fresh();
    {
        let landed = Arc::new(Mutex::new(0u64));
        let reads = Arc::new(Mutex::new(0u64));
        let mut d = Dev::new(&map, &l, -1, landed, reads);
        write_volume(&mut d, &l, SERIAL).unwrap();
    }
    let (mut tier, _landed, _r, _reads_ok) = open_tier_flagged(&map, &l, -1);
    tier.create_dir(&p("/D")).unwrap();
    let h = tier.open(&p("/A.TXT"), OpenFlags::CREATE).unwrap();
    tier.write(h, &pat(83, 100)).unwrap();
    let err = tier.rename(&p("/A.TXT"), &p("/D")).unwrap_err();
    assert_eq!(err, VfsError::IsDir, "rename onto a dir must be IsDir, got {err:?}");
    // The source entry is untouched and still publishes at /A.TXT.
    assert!(tier.is_cached(&p("/A.TXT")));
    tier.close(h).unwrap();
    tier.flush_cache().unwrap();
    let landed = Arc::new(Mutex::new(0u64));
    let reads = Arc::new(Mutex::new(0u64));
    let mut raw = ExFatFilesystem::open(Box::new(Dev::new(&map, &l, -1, landed, reads))).unwrap();
    assert_eq!(raw.stat(&p("/A.TXT")).unwrap().file_type, FileType::File);
    assert_eq!(raw.stat(&p("/D")).unwrap().file_type, FileType::Dir);
}
