//! The failed-write contract for the FAT32 write path, and the truncate path
//! that shares its mechanism.
//!
//! `FatFilesystem::write` does three things in order: it runs `write_file_at`
//! (which writes file data and may grow the cluster chain), it records the new
//! cursor and size **in the handle**, and only then does it call
//! `set_file_size` (which publishes the length into the directory entry). That
//! last call is fallible, and it is the one that decides whether the write
//! happened at all from the API's point of view — a file whose size never
//! published reads back as short or empty, because FAT32 reads are bounded by
//! the declared size.
//!
//! So there is a window in which the caller has been told nothing yet, the
//! medium has already changed, and the operation can still fail. These tests
//! put a deterministic fault in that window and pin what the handle, the
//! medium, and a subsequent retry each do.
//!
//! ## The neighbouring paths
//!
//! The same question was asked of the grow and truncate paths. Grow is covered
//! by the growing-write cases below. Truncate is section 6: it turned out to be
//! **already correct** — the fallible `set_file_size` runs before any handle is
//! inserted, and `?` returns before the insert — so there is no repair there.
//! Those tests exist to pin that ordering against a future refactor, and both
//! were checked against a mutation that breaks it (see section 6's comment).
//! The one real window in that path, a `CREATE`-implies-`TRUNCATE` open that
//! leaves an empty file behind when the second directory write fails, is
//! measured rather than argued.
//!
//! ## The fault, and why it is not a synthetic one
//!
//! The injection refuses `write_sector` for the sectors of the **root
//! directory cluster**, and nothing else. That models the ordinary failure a
//! metadata write has on a real medium — the data sectors are written, and the
//! directory sector that would publish the length is refused — without
//! pretending the whole device went away. It is armed only after the create has
//! succeeded, because `append_dir_entry` writes the same sector and arming
//! earlier would make the create fault and prove nothing about write. Where a
//! case needs the fault aimed at the *second* write into that sector rather
//! than the first, `arm_after(1)` skips one.
//!
//! This mirrors the existing `RefuseOne` device in `fatfs_fixture.rs`; it is
//! repeated here rather than shared because that one is private to its test
//! module and refuses exactly one LBA, and these tests need a range plus a
//! count of how many refusals actually fired (a fault that never fires would
//! make every assertion below vacuous).
//!
//! ## What is deliberately *not* asserted as fixable
//!
//! FAT32 has no rollback: `write_file_at` writes into clusters in place. Once
//! it has run, the bytes are on the medium and no later failure can remove
//! them. A test that demanded "a failed write leaves the medium byte-identical"
//! would be demanding something the filesystem cannot provide. What *is*
//! demanded here is that the failure is **reported coherently**: the handle
//! must not claim progress it did not commit, and a retry must not corrupt the
//! allocation.

#![cfg(test)]

use aios_fatfs::{FatFilesystem, FAT_EOC};
use aios_storage_block::{BlockDevice, BlockError, BlockInfo, MemoryBlock, SyncError};
use aios_vfs::{FileSystem, Handle, OpenFlags, Path, SeekFrom, VfsError};
use std::sync::{Arc, Mutex};

// ---------------------------------------------------------------------------
// Volume geometry — superfloppy FAT32, 512-byte sectors, 1 KiB clusters.
// Mirrors `format()` in `storage/fatfs/src/lib.rs` tests and
// `format_bytes_with` in `xtask/src/fatfs_fixture.rs`.
// ---------------------------------------------------------------------------

const SS: u32 = 512;
const SPC: u8 = 2;
const CLUSTERS: u32 = 64;
const RESERVED: u16 = 1;
const NUM_FATS: u8 = 2;
const ROOT_CLUSTER: u32 = 2;

fn fat_size() -> u32 {
    (CLUSTERS * 4).div_ceil(SS)
}

fn data_start() -> u32 {
    u32::from(RESERVED) + u32::from(NUM_FATS) * fat_size()
}

fn total_sectors() -> u64 {
    u64::from(data_start()) + u64::from(CLUSTERS) * u64::from(SPC)
}

/// The LBAs of the root directory cluster. `set_file_size` publishes the length
/// by rewriting the sector that holds the entry, so this is the range the
/// fault must cover.
fn root_dir_lbas() -> (u64, u64) {
    let lo = u64::from(data_start());
    (lo, lo + u64::from(SPC))
}

fn bytes_per_cluster() -> usize {
    SS as usize * SPC as usize
}

fn cluster_lba(c: u32) -> u64 {
    u64::from(data_start()) + u64::from(c - ROOT_CLUSTER) * u64::from(SPC)
}

fn path(s: &str) -> Path {
    Path::parse(s).expect("test path is a constant")
}

/// Lay out a fresh superfloppy FAT32 volume, root cluster marked end-of-chain
/// in both FATs. Identical to the formatter the fatfs unit tests use, so a
/// failure here is a failure of the filesystem and not of a bespoke layout.
fn format_volume() -> MemoryBlock {
    let ss = SS as usize;
    let mut dev = MemoryBlock::sized(total_sectors(), SS);
    {
        let b = dev.bytes_mut();
        b[0] = 0xeb;
        b[1] = 0x3c;
        b[2] = 0x90;
        b[11..13].copy_from_slice(&512u16.to_le_bytes());
        b[13] = SPC;
        b[14..16].copy_from_slice(&RESERVED.to_le_bytes());
        b[16] = NUM_FATS;
        b[17..19].copy_from_slice(&0u16.to_le_bytes());
        b[19..21].copy_from_slice(&0u16.to_le_bytes());
        b[32..36].copy_from_slice(&(total_sectors() as u32).to_le_bytes());
        b[36..40].copy_from_slice(&fat_size().to_le_bytes());
        b[40..42].copy_from_slice(&0u16.to_le_bytes());
        b[42..44].copy_from_slice(&0u16.to_le_bytes());
        b[44..48].copy_from_slice(&ROOT_CLUSTER.to_le_bytes());
        b[48..50].copy_from_slice(&1u16.to_le_bytes());
        b[50..52].copy_from_slice(&0u16.to_le_bytes());
        b[64] = 0x80;
        b[82..90].copy_from_slice(b"FAT32   ");
        b[510] = 0x55;
        b[511] = 0xaa;
        let f = ss;
        b[f..f + 4].copy_from_slice(&0x41615252u32.to_le_bytes());
        b[f + 484..f + 488].copy_from_slice(&0x61417272u32.to_le_bytes());
        b[f + 488..f + 492].copy_from_slice(&(CLUSTERS - 1).to_le_bytes()); // FSI_Free_Count
        b[f + 492..f + 496].copy_from_slice(&(ROOT_CLUSTER + 1).to_le_bytes()); // FSI_Nxt_Free
        b[f + 508..f + 512].copy_from_slice(&0xaa550000u32.to_le_bytes());
    }
    // Root cluster is end-of-chain in both FATs.
    for fat in 0..u32::from(NUM_FATS) {
        let base = (u64::from(RESERVED) + u64::from(fat) * u64::from(fat_size())) * u64::from(SS);
        let off = base as usize + ROOT_CLUSTER as usize * 4;
        dev.bytes_mut()[off..off + 4].copy_from_slice(&FAT_EOC.to_le_bytes());
    }
    dev
}

// ---------------------------------------------------------------------------
// The fault device
// ---------------------------------------------------------------------------

/// A medium that refuses `write_sector` for any LBA in `refuse`, and counts how
/// many writes it refused. Reads and flushes pass through untouched, so the
/// only thing the fault can break is a write.
///
/// `skip` lets the fault be aimed at the *n*-th write into the range rather
/// than the first. That matters for `open(create, truncate)`, which writes the
/// same directory sector twice in one call — once to append the new entry, once
/// to publish the truncated length. Refusing the first would fail the *create*
/// and prove nothing about truncate; refusing the second is the window under
/// test.
#[derive(Clone)]
struct FaultDevice {
    inner: Arc<Mutex<MemoryBlock>>,
    refuse: Arc<Mutex<Option<(u64, u64)>>>,
    skip: Arc<Mutex<usize>>,
    refused: Arc<Mutex<u64>>,
    last_refused: Arc<Mutex<Option<u64>>>,
}

impl BlockDevice for FaultDevice {
    fn info(&self) -> BlockInfo {
        self.inner.lock().expect("device lock").info()
    }

    fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), BlockError> {
        self.inner
            .lock()
            .expect("device lock")
            .read_sector(lba, out)
    }

    fn write_sector(&mut self, lba: u64, data: &[u8]) -> Result<(), BlockError> {
        if let Some((lo, hi)) = *self.refuse.lock().expect("fault lock") {
            if lba >= lo && lba < hi {
                let mut skip = self.skip.lock().expect("skip lock");
                if *skip > 0 {
                    *skip -= 1;
                } else {
                    *self.refused.lock().expect("count lock") += 1;
                    *self.last_refused.lock().expect("lba lock") = Some(lba);
                    return Err(BlockError::WriteError);
                }
            }
        }
        self.inner
            .lock()
            .expect("device lock")
            .write_sector(lba, data)
    }

    fn flush(&mut self) -> Result<(), SyncError> {
        self.inner.lock().expect("device lock").flush()
    }
}

/// One mounted volume, its fault, and the raw image behind it so a test can
/// look at what actually reached the medium rather than only at what the API
/// says.
struct Scenario {
    fs: FatFilesystem,
    inner: Arc<Mutex<MemoryBlock>>,
    refuse: Arc<Mutex<Option<(u64, u64)>>>,
    skip: Arc<Mutex<usize>>,
    refused: Arc<Mutex<u64>>,
    last_refused: Arc<Mutex<Option<u64>>>,
}

impl Scenario {
    fn new() -> Self {
        let inner = Arc::new(Mutex::new(format_volume()));
        let refuse = Arc::new(Mutex::new(None));
        let skip = Arc::new(Mutex::new(0));
        let refused = Arc::new(Mutex::new(0));
        let last_refused = Arc::new(Mutex::new(None));
        let fs = FatFilesystem::open(Box::new(FaultDevice {
            inner: inner.clone(),
            refuse: refuse.clone(),
            skip: skip.clone(),
            refused: refused.clone(),
            last_refused: last_refused.clone(),
        }))
        .expect("formatted volume opens");
        Self {
            fs,
            inner,
            refuse,
            skip,
            refused,
            last_refused,
        }
    }

    /// Arm the refusal over the root directory cluster, from the **first**
    /// write into it.
    fn arm(&self) {
        self.arm_after(0);
    }

    /// Arm the refusal over the root directory cluster, but let the first `n`
    /// writes into it through. Used to aim at the *second* directory-sector
    /// write of `open(create, truncate)` — the length publication — instead of
    /// the first, which is the entry append.
    fn arm_after(&self, n: usize) {
        *self.skip.lock().expect("skip lock") = n;
        *self.refuse.lock().expect("fault lock") = Some(root_dir_lbas());
    }

    fn disarm(&self) {
        *self.refuse.lock().expect("fault lock") = None;
        *self.skip.lock().expect("skip lock") = 0;
    }

    fn refusals(&self) -> u64 {
        *self.refused.lock().expect("count lock")
    }

    fn last_refused_lba(&self) -> u64 {
        self.last_refused
            .lock()
            .expect("lba lock")
            .expect("a write was refused")
    }

    fn image(&self) -> Vec<u8> {
        self.inner.lock().expect("device lock").bytes().to_vec()
    }

    fn fat_entry(&self, c: u32) -> u32 {
        let img = self.image();
        let off = (u64::from(RESERVED) * u64::from(SS)) as usize + c as usize * 4;
        u32::from_le_bytes(img[off..off + 4].try_into().unwrap())
    }

    /// Clusters the FAT still considers free. The volume's baseline is
    /// `CLUSTERS` minus the root cluster; anything allocated shows up as a drop.
    fn free_clusters(&self) -> u32 {
        (ROOT_CLUSTER..CLUSTERS)
            .filter(|c| self.fat_entry(*c) == 0)
            .count() as u32
    }

    fn cluster_bytes(&self, c: u32) -> Vec<u8> {
        let img = self.image();
        let start = cluster_lba(c) as usize * SS as usize;
        img[start..start + bytes_per_cluster()].to_vec()
    }

    /// The first cluster recorded in the directory entry for `name`.
    fn entry_first_cluster(&self, name: &str) -> u32 {
        let (lba, off) = self.find_entry(name);
        let img = self.image();
        let base = lba as usize * SS as usize + off;
        let lo = u32::from(u16::from_le_bytes(
            img[base + 26..base + 28].try_into().unwrap(),
        ));
        let hi = u32::from(u16::from_le_bytes(
            img[base + 20..base + 22].try_into().unwrap(),
        ));
        (hi << 16) | lo
    }

    /// The size recorded in the directory entry for `name`.
    fn entry_size(&self, name: &str) -> u32 {
        let (lba, off) = self.find_entry(name);
        let img = self.image();
        let base = lba as usize * SS as usize + off;
        u32::from_le_bytes(img[base + 28..base + 32].try_into().unwrap())
    }

    /// Locate `name`'s 32-byte entry: returns its LBA and byte offset in that
    /// sector. Panics if absent — every test here creates the file first.
    fn find_entry(&self, name: &str) -> (u64, usize) {
        let want = name83(name);
        let img = self.image();
        let (lo, hi) = root_dir_lbas();
        for lba in lo..hi {
            let base = lba as usize * SS as usize;
            for e in 0..(SS as usize / 32) {
                let o = base + e * 32;
                if img[o] == 0x00 || img[o] == 0xe5 {
                    continue;
                }
                if img[o..o + 11] == want {
                    return (lba, e * 32);
                }
            }
        }
        panic!("no directory entry for {name}");
    }

    /// Rewrite `name`'s entry to record **no** first cluster and no length —
    /// the state a formatter that does not pre-allocate leaves an empty file
    /// in. `make_new_file` never produces this, but a foreign FAT32 volume can,
    /// and the write path must not corrupt itself when it meets one.
    fn zero_the_entry_cluster(&self, name: &str) {
        let (lba, off) = self.find_entry(name);
        let mut img = self.inner.lock().expect("device lock");
        let base = lba as usize * SS as usize + off;
        let b = img.bytes_mut();
        b[base + 20..base + 22].copy_from_slice(&0u16.to_le_bytes());
        b[base + 26..base + 28].copy_from_slice(&0u16.to_le_bytes());
        b[base + 28..base + 32].copy_from_slice(&0u32.to_le_bytes());
    }
}

const CONTRACT: &str = "CONTRACT.TXT";
const PAYLOAD: &[u8] = b"0123456789ABCDEF"; // 16 bytes, well inside one cluster

/// The 8.3 name bytes a directory entry carries. Derived from the filesystem's
/// own encoder rather than written out by hand: a hand-written constant is a
/// second implementation of the padding rule, and getting it wrong makes the
/// entry scan silently find nothing.
fn name83(s: &str) -> [u8; 11] {
    aios_fatfs::encode_83(s).expect("test path is a valid 8.3 name")
}

/// Open the contract file with `CREATE` and return its handle. Nothing is
/// written yet, so the entry exists with a first cluster and length 0.
fn create_contract_file(s: &mut Scenario) -> Handle {
    s.fs.open(&path("/CONTRACT.TXT"), OpenFlags::CREATE)
        .expect("create")
}

// ---------------------------------------------------------------------------
// 1. The contract: a failed write must not claim progress
// ---------------------------------------------------------------------------

/// **The regression.** `set_file_size` is what publishes the write; if it
/// fails, the write did not commit, and the handle must not have moved. The
/// handle is the caller's only model of where the file is, and a cursor that
/// advances on an error turns a retry into an append.
#[test]
fn a_failed_size_publication_does_not_move_the_cursor() {
    let mut s = Scenario::new();
    let h = create_contract_file(&mut s);
    assert_eq!(s.fs.seek(h, SeekFrom::Current(0)).unwrap(), 0);

    s.arm();
    let err = s.fs.write(h, PAYLOAD).unwrap_err();
    assert_eq!(err, VfsError::Io);
    assert_eq!(
        s.refusals(),
        1,
        "the injected refusal must actually fire, or this test proves nothing"
    );

    assert_eq!(
        s.fs.seek(h, SeekFrom::Current(0)).unwrap(),
        0,
        "a write that reported failure moved the handle's cursor; a caller that \
         retries the same buffer would now append it instead of rewriting it"
    );
}

/// The other half of the same contract: because the write did not commit, the
/// handle must not report a size either. `seek(End)` is the observable form.
#[test]
fn a_failed_write_does_not_publish_a_size_to_the_handle() {
    let mut s = Scenario::new();
    let h = create_contract_file(&mut s);
    s.arm();
    let _ = s.fs.write(h, PAYLOAD).unwrap_err();
    assert_eq!(s.refusals(), 1);

    assert_eq!(
        s.fs.seek(h, SeekFrom::End(0)).unwrap(),
        0,
        "the handle reports a length for a write that never published one"
    );
}

// ---------------------------------------------------------------------------
// 2. What the medium really holds — the partial effect, stated not hidden
// ---------------------------------------------------------------------------

/// FAT32 writes file data in place and has no rollback, so a failed write
/// **does** leave its bytes in the cluster. This is asserted rather than
/// glossed: it is the reason the contract is "the write did not commit"
/// rather than "nothing happened", and it is the limitation the contract
/// document has to carry.
#[test]
fn a_failed_write_still_leaves_its_bytes_in_the_cluster() {
    let mut s = Scenario::new();
    let h = create_contract_file(&mut s);
    let cluster = s.entry_first_cluster(CONTRACT);
    assert!(cluster >= ROOT_CLUSTER, "create must have allocated");

    s.arm();
    let _ = s.fs.write(h, PAYLOAD).unwrap_err();
    assert_eq!(s.refusals(), 1);

    let bytes = s.cluster_bytes(cluster);
    assert_eq!(
        &bytes[..PAYLOAD.len()],
        PAYLOAD,
        "the data write runs before the size publication, so its bytes are on \
         the medium even though the write reported failure"
    );
}

/// ...and because the length never published, the filesystem cannot see those
/// bytes. A reopened handle reads the file as it was, which is the coherent
/// half of the same fact.
#[test]
fn a_reopen_after_a_failed_write_sees_the_previous_length() {
    let mut s = Scenario::new();
    let h = create_contract_file(&mut s);
    s.arm();
    let _ = s.fs.write(h, PAYLOAD).unwrap_err();
    assert_eq!(s.refusals(), 1);
    s.disarm();

    assert_eq!(
        s.entry_size(CONTRACT),
        0,
        "the on-disk length must not publish"
    );

    let h2 =
        s.fs.open(&path("/CONTRACT.TXT"), OpenFlags::READ)
            .expect("reopen");
    let mut buf = [0u8; 32];
    assert_eq!(
        s.fs.read(h2, &mut buf).unwrap(),
        0,
        "a file whose length never published reads back empty"
    );
    assert_eq!(s.fs.stat(&path("/CONTRACT.TXT")).unwrap().len, 0);
}

// ---------------------------------------------------------------------------
// 3. Recovery: retry, growth, and reclamation
// ---------------------------------------------------------------------------

/// A retry after the fault clears must commit the write exactly once: the same
/// bytes, the right length, and no second cluster. This is the test that would
/// fail if the failure left the handle's chain identity unpublished, because
/// the retry would allocate a fresh chain beside the orphaned one.
#[test]
fn a_retry_after_the_fault_clears_commits_exactly_once() {
    let mut s = Scenario::new();
    let h = create_contract_file(&mut s);
    let cluster = s.entry_first_cluster(CONTRACT);
    let free_before = s.free_clusters();

    s.arm();
    let _ = s.fs.write(h, PAYLOAD).unwrap_err();
    assert_eq!(s.refusals(), 1);
    s.disarm();

    assert_eq!(
        s.fs.write(h, PAYLOAD)
            .expect("retry must succeed once the fault clears"),
        PAYLOAD.len()
    );
    assert_eq!(s.entry_size(CONTRACT), PAYLOAD.len() as u32);
    assert_eq!(
        s.entry_first_cluster(CONTRACT),
        cluster,
        "the retry must land in the same chain, not allocate a second one"
    );
    assert_eq!(
        s.free_clusters(),
        free_before,
        "a retry must not consume a second cluster"
    );

    let mut buf = [0u8; 32];
    let h2 =
        s.fs.open(&path("/CONTRACT.TXT"), OpenFlags::READ)
            .expect("reopen");
    let n = s.fs.read(h2, &mut buf).unwrap();
    assert_eq!(&buf[..n], PAYLOAD, "the retry must publish the right bytes");
}

/// The same contract across a cluster boundary: the write has to grow the
/// chain, so the failure lands after allocation as well as after data.
#[test]
fn a_failed_growing_write_does_not_move_the_cursor() {
    let mut s = Scenario::new();
    let h = create_contract_file(&mut s);
    // 1 KiB clusters: 3000 bytes needs three of them.
    let big: Vec<u8> = (0..3000u32).map(|i| (i & 0xff) as u8).collect();

    s.arm();
    let err = s.fs.write(h, &big).unwrap_err();
    assert_eq!(err, VfsError::Io);
    assert_eq!(s.refusals(), 1);
    assert_eq!(
        s.fs.seek(h, SeekFrom::Current(0)).unwrap(),
        0,
        "growth must not move the cursor on a write that did not commit"
    );

    s.disarm();
    assert_eq!(s.fs.write(h, &big).expect("retry"), big.len());
    assert_eq!(s.entry_size(CONTRACT), big.len() as u32);

    let mut buf = vec![0u8; big.len()];
    let h2 =
        s.fs.open(&path("/CONTRACT.TXT"), OpenFlags::READ)
            .expect("reopen");
    assert_eq!(s.fs.read(h2, &mut buf).unwrap(), big.len());
    assert_eq!(buf, big, "the retried bytes must be exactly what was asked");
}

/// An overwrite that does not grow the file still calls `set_file_size`, so it
/// hits the same window — and it is the case that shows the contract's limit
/// most sharply. The length was already correct, but the bytes were rewritten
/// **in place**, so a failed overwrite can leave content the caller was told did
/// not land. No contract can undo that; what the contract does guarantee is that
/// the caller can retry safely, because the cursor stayed put and the retry
/// therefore rewrites the same range instead of shifting it.
#[test]
fn a_failed_overwrite_keeps_the_previous_length_and_recovers() {
    let mut s = Scenario::new();
    let h = create_contract_file(&mut s);
    let first = b"first version of the file"; // 25 bytes
    assert_eq!(s.fs.write(h, first).unwrap(), first.len());
    assert_eq!(s.entry_size(CONTRACT), first.len() as u32);
    s.fs.seek(h, SeekFrom::Start(0)).unwrap();

    s.arm();
    let _ = s.fs.write(h, b"second").unwrap_err();
    assert_eq!(s.refusals(), 1);
    assert_eq!(
        s.fs.seek(h, SeekFrom::Current(0)).unwrap(),
        0,
        "the failed overwrite must leave the cursor where it was"
    );
    assert_eq!(
        s.entry_size(CONTRACT),
        first.len() as u32,
        "an in-place overwrite does not shrink the file, so the length is \
         unchanged and must not be published as anything else"
    );

    // The in-place bytes are the part no contract can undo, asserted rather
    // than glossed: the medium holds content the caller was told did not land.
    let cluster = s.entry_first_cluster(CONTRACT);
    assert_eq!(&s.cluster_bytes(cluster)[..6], b"second");

    s.disarm();
    // The retry rewrites the same range, because the cursor did not move. Had
    // it advanced, this would have written at offset 6 and corrupted the tail.
    assert_eq!(s.fs.write(h, b"second").unwrap(), 6);
    assert_eq!(s.entry_size(CONTRACT), first.len() as u32);

    let mut buf = vec![0u8; first.len()];
    let h2 =
        s.fs.open(&path("/CONTRACT.TXT"), OpenFlags::READ)
            .expect("reopen");
    assert_eq!(s.fs.read(h2, &mut buf).unwrap(), first.len());
    assert_eq!(&buf[..6], b"second");
    assert_eq!(
        &buf[6..],
        &first[6..],
        "the retry must not have shifted the untouched tail"
    );
}

/// A failed write must not leak. Everything the attempt allocated is linked
/// into the file's chain, so removing the file returns the volume to its
/// baseline free count.
#[test]
fn removing_a_file_after_a_failed_write_reclaims_everything() {
    let mut s = Scenario::new();
    let free_before = s.free_clusters();
    let h = create_contract_file(&mut s);

    s.arm();
    let _ = s.fs.write(h, PAYLOAD).unwrap_err();
    assert_eq!(s.refusals(), 1);
    s.disarm();

    s.fs.close(h).expect("close");
    s.fs.remove(&path("/CONTRACT.TXT")).expect("remove");

    assert_eq!(
        s.free_clusters(),
        free_before,
        "the clusters the failed write allocated must be reclaimed by remove, \
         not leaked"
    );
}

/// Closing and reopening after a failed write must leave a usable file: the
/// handle's failure is not allowed to poison the volume.
#[test]
fn a_close_and_reopen_after_a_failed_write_still_works() {
    let mut s = Scenario::new();
    let h = create_contract_file(&mut s);
    s.arm();
    let _ = s.fs.write(h, PAYLOAD).unwrap_err();
    assert_eq!(s.refusals(), 1);
    s.disarm();

    s.fs.close(h).expect("close must still flush");
    let h2 =
        s.fs.open(&path("/CONTRACT.TXT"), OpenFlags::WRITE)
            .expect("reopen");
    assert_eq!(s.fs.write(h2, PAYLOAD).unwrap(), PAYLOAD.len());
    assert_eq!(s.entry_size(CONTRACT), PAYLOAD.len() as u32);
}

// ---------------------------------------------------------------------------
// 4. The zero-first-cluster file — where a leak is real
// ---------------------------------------------------------------------------

/// A file whose entry records no first cluster cannot have its length
/// published: `set_file_size` finds the entry *by first cluster*, and the entry
/// it is looking for says zero. Every write therefore fails after the chain has
/// been allocated.
///
/// That makes this the case where the handle's chain identity matters. The
/// cluster has to be recorded in the handle **before** the fallible call: if it
/// is not, each retry allocates a **new** one and abandons the last, and the
/// abandoned cluster is marked end-of-chain in the FAT with nothing pointing at
/// it, so `remove` (which frees the chain rooted at the entry's first cluster,
/// zero) can never reclaim it. That is an orphaned allocation, not reclaimable
/// slack.
///
/// The unfixed code already publishes the cluster before `set_file_size`, so
/// this test passes before the repair as well. It is here as a **guard**: the
/// natural way to write the repair is to move the whole handle update after the
/// fallible call, and that would introduce the orphan this test catches.
#[test]
fn repeated_failed_writes_to_a_zero_cluster_file_do_not_orphan_clusters() {
    let mut s = Scenario::new();
    let h = create_contract_file(&mut s);
    s.fs.close(h).expect("close");
    s.zero_the_entry_cluster(CONTRACT);
    assert_eq!(s.entry_first_cluster(CONTRACT), 0);

    let free_before = s.free_clusters();
    let h =
        s.fs.open(&path("/CONTRACT.TXT"), OpenFlags::WRITE)
            .expect("reopen the zero-cluster file");

    // Three attempts. The fault is *not* armed: these fail on their own,
    // because the length cannot be published for an entry with no cluster.
    for attempt in 1..=3 {
        let err = s.fs.write(h, PAYLOAD).unwrap_err();
        assert_eq!(err, VfsError::Io, "attempt {attempt}");
    }

    let allocated = free_before - s.free_clusters();
    assert_eq!(
        allocated, 1,
        "three failed writes allocated {allocated} clusters; only one is \
         reachable from the handle, so the rest are orphaned with nothing \
         pointing at them"
    );
}

/// The zero-cluster file is a genuine, documented limitation, not something
/// these tests fix: `remove` cannot reclaim the cluster, because it frees the
/// chain rooted at the entry's first cluster and the entry says zero. Recorded
/// so the claim "a failed write does not leak" is not read as covering it.
#[test]
fn a_zero_cluster_file_cannot_reclaim_its_allocation() {
    let mut s = Scenario::new();
    let h = create_contract_file(&mut s);
    s.fs.close(h).expect("close");
    s.zero_the_entry_cluster(CONTRACT);

    let free_before = s.free_clusters();
    let h =
        s.fs.open(&path("/CONTRACT.TXT"), OpenFlags::WRITE)
            .expect("reopen");
    let _ = s.fs.write(h, PAYLOAD).unwrap_err();
    assert_eq!(free_before - s.free_clusters(), 1, "one cluster allocated");

    s.fs.close(h).expect("close");
    s.fs.remove(&path("/CONTRACT.TXT")).expect("remove");
    assert_eq!(
        free_before - s.free_clusters(),
        1,
        "remove cannot reach a cluster no entry points at; this is the known \
         limitation, asserted so it is not mistaken for a regression"
    );
}

// ---------------------------------------------------------------------------
// 5. The fault must not contaminate anything
// ---------------------------------------------------------------------------

/// A disarmed fault is inert: ordinary writes are unaffected, which is what
/// makes the armed cases above attributable to the injection rather than to
/// the scenario.
#[test]
fn a_disarmed_fault_changes_nothing() {
    let mut s = Scenario::new();
    let h = create_contract_file(&mut s);
    assert_eq!(s.fs.write(h, PAYLOAD).unwrap(), PAYLOAD.len());
    assert_eq!(s.refusals(), 0);
    assert_eq!(s.entry_size(CONTRACT), PAYLOAD.len() as u32);
    assert_eq!(
        s.fs.seek(h, SeekFrom::Current(0)).unwrap(),
        PAYLOAD.len() as u64
    );
}

/// The refusal is confined to the directory range it was armed for: data
/// writes and FAT updates are untouched. Without this, "the write failed"
/// could be explained by a device that had stopped working entirely, which
/// would prove nothing about the ordering under test.
#[test]
fn the_fault_refuses_only_the_directory_sector() {
    let mut s = Scenario::new();
    let h = create_contract_file(&mut s);
    let (lo, hi) = root_dir_lbas();
    s.arm();

    let _ = s.fs.write(h, PAYLOAD).unwrap_err();
    assert_eq!(s.refusals(), 1, "exactly one sector write was refused");

    // The refusal landed on the directory sector, which is the write that
    // publishes the length -- not on a data or FAT sector.
    let refused_lba = s.last_refused_lba();
    assert!(
        refused_lba >= lo && refused_lba < hi,
        "the refused sector {refused_lba} is outside the directory range {lo}..{hi}"
    );

    // ...and the data reached its cluster anyway, which is only possible if
    // the data-sector writes were allowed through.
    let cluster = s.entry_first_cluster(CONTRACT);
    assert_eq!(&s.cluster_bytes(cluster)[..PAYLOAD.len()], PAYLOAD);

    // And the file's chain was still grown and linked, so the FAT write went
    // through too.
    assert!(s.fat_entry(cluster) != 0, "the chain must still be linked");
}

// ---------------------------------------------------------------------------
// 6. The truncate path — the same mechanism, checked rather than assumed
// ---------------------------------------------------------------------------
//
// The assignment asks for the neighbouring grow/truncate paths to be checked
// for the same ordering hazard as `write`. There is no `FileSystem::truncate`:
// truncation is reachable only through `open(path, OpenFlags::TRUNCATE)`.
//
// Reading that path shows the fallible call is **already** ahead of any handle
// state:
//
//     if flags.truncate {
//         size = 0;
//         self.vol.set_file_size(cluster, 0)?;   // <-- `?` returns here
//     }
//     let h = self.next_handle;
//     self.next_handle += 1;
//     self.open.insert(h, (cluster, size, 0));   // <-- never reached on Err
//
// So there is no repair to make here. These tests exist to **pin that**, so a
// later refactor that moves the handle insertion above the fallible call is
// caught, and to measure the one window the code does have (below). A path
// that is only reviewed is not a path that is known to work.

/// Three clusters' worth of bytes, so "the chain is intact" is a claim about
/// more than one cluster.
const LONG_PAYLOAD: &[u8] = &[0x5a; 3000];

/// **The contract for a failed truncate.** `set_file_size(cluster, 0)` is what
/// publishes the truncation; if it fails, the file did not shrink, the open
/// returns `Err`, and no handle is handed out. The caller's model of the file
/// and the medium must agree.
#[test]
fn a_failed_truncate_leaves_the_previous_length_and_the_chain() {
    let mut s = Scenario::new();
    let h = create_contract_file(&mut s);
    assert_eq!(s.fs.write(h, LONG_PAYLOAD).unwrap(), LONG_PAYLOAD.len());
    s.fs.close(h).expect("close");

    let first_cluster = s.entry_first_cluster(CONTRACT);
    let size_before = s.entry_size(CONTRACT);
    let free_before = s.free_clusters();
    assert_eq!(size_before, LONG_PAYLOAD.len() as u32);
    assert!(free_before < CLUSTERS - 1, "the payload occupies clusters");

    s.arm();
    let err =
        s.fs.open(&path("/CONTRACT.TXT"), OpenFlags::TRUNCATE)
            .expect_err("the truncation's size write was refused");
    assert!(matches!(err, VfsError::Io), "got {err:?}");
    assert!(s.refusals() > 0, "the fault must actually have fired");

    // The length did not move: the truncate did not happen.
    assert_eq!(
        s.entry_size(CONTRACT),
        size_before,
        "a refused truncate must not publish a shorter length"
    );
    // The chain did not move either -- no cluster was freed and none was
    // orphaned. A truncate that freed the tail *before* publishing the length
    // would leave a file claiming {size_before} bytes over a shorter chain,
    // which is silent data loss.
    assert_eq!(
        s.entry_first_cluster(CONTRACT),
        first_cluster,
        "the entry's first cluster must be unchanged"
    );
    assert_eq!(
        s.free_clusters(),
        free_before,
        "a failed truncate must neither free nor leak clusters"
    );
}

/// A failed truncate is retryable: once the medium recovers, the same call
/// succeeds and actually truncates. Without this, "the file is intact" could
/// be satisfied by a filesystem that had wedged.
#[test]
fn a_failed_truncate_can_be_retried_and_then_commits() {
    let mut s = Scenario::new();
    let h = create_contract_file(&mut s);
    assert_eq!(s.fs.write(h, LONG_PAYLOAD).unwrap(), LONG_PAYLOAD.len());
    s.fs.close(h).expect("close");

    s.arm();
    assert!(s
        .fs
        .open(&path("/CONTRACT.TXT"), OpenFlags::TRUNCATE)
        .is_err());
    assert_eq!(s.entry_size(CONTRACT), LONG_PAYLOAD.len() as u32);

    s.disarm();
    let h =
        s.fs.open(&path("/CONTRACT.TXT"), OpenFlags::TRUNCATE)
            .expect("the retry succeeds once the medium recovers");
    assert_eq!(
        s.entry_size(CONTRACT),
        0,
        "the retry must actually commit the truncation"
    );

    // And the truncated file reads back empty through the handle, so the
    // in-memory size and the published size agree.
    let mut buf = [0u8; 8];
    assert_eq!(s.fs.read(h, &mut buf).unwrap(), 0);
    s.fs.close(h).expect("close");
}

/// The truncate path is reached through `open`, so a failed truncate must not
/// insert a handle. That is the property the code's ordering guarantees, and
/// it is observable from outside only one way: the handle **id**. `open`
/// allocates ids from a counter, so a failed open that had already inserted a
/// handle would burn an id, and the next successful open would return a
/// different one.
///
/// This is the test that discriminates. The medium assertions in the case
/// above are satisfied by an implementation that inserts the handle *before*
/// the fallible call — the medium is untouched either way — but that
/// implementation leaves a live handle naming a file it did not truncate, and
/// it cannot hide the consumed id.
#[test]
fn a_failed_truncate_does_not_consume_a_handle() {
    let mut s = Scenario::new();
    let h = create_contract_file(&mut s);
    assert_eq!(s.fs.write(h, LONG_PAYLOAD).unwrap(), LONG_PAYLOAD.len());
    s.fs.close(h).expect("close");

    // One successful open, to establish the id the counter hands out next. The
    // probe itself consumes `probe.0`, so the counter's next value is
    // `probe.0 + 1`.
    let probe =
        s.fs.open(&path("/CONTRACT.TXT"), OpenFlags::READ)
            .expect("open");
    let expected_next = probe.0 + 1;
    s.fs.close(probe).expect("close");

    s.arm();
    assert!(s
        .fs
        .open(&path("/CONTRACT.TXT"), OpenFlags::TRUNCATE)
        .is_err());
    s.disarm();

    // The failed truncate must not have consumed an id: the next open is the
    // one the counter would have handed out had the failure not happened.
    let after =
        s.fs.open(&path("/CONTRACT.TXT"), OpenFlags::READ)
            .expect("open after the failure");
    assert_eq!(
        after.0, expected_next,
        "a failed truncate consumed a handle id, which means it inserted a \
         handle for a file it never truncated"
    );
    assert_eq!(
        s.fs.seek(after, SeekFrom::End(0)).unwrap(),
        LONG_PAYLOAD.len() as u64,
        "the handle's size must match the medium"
    );
    s.fs.close(after).expect("close");
}

/// **The one real window in this path, measured.** `OpenFlags::TRUNCATE`
/// implies `create`, so `open` on an absent path writes the same directory
/// sector twice in one call: once to append the new entry (`make_new_file`),
/// once to publish the truncated length (`set_file_size`). If the *second*
/// write fails, the create has already succeeded, so the open returns `Err`
/// **and the name now exists** as an empty file.
//
// This is not a repair candidate here -- the file is empty, so nothing is
// lost, and a retry of the same `open` succeeds because the entry now
// resolves. It is recorded because "the open failed" and "the name is absent"
// are different facts, and a caller that assumes the second must know.
#[test]
fn a_failed_create_and_truncate_leaves_an_empty_file_behind() {
    let mut s = Scenario::new();
    // Measured, not computed: the root cluster is end-of-chain, so it is not
    // among the free ones `free_clusters` counts.
    let free_before = s.free_clusters();

    // Let the entry append through; refuse the length publication that
    // follows it in the same call.
    s.arm_after(1);
    let err =
        s.fs.open(&path("/CONTRACT.TXT"), OpenFlags::TRUNCATE)
            .expect_err("the length publication was refused");
    assert!(matches!(err, VfsError::Io), "got {err:?}");
    assert_eq!(s.refusals(), 1, "exactly the second write was refused");

    // The name exists, with a first cluster allocated and length 0.
    let cluster = s.entry_first_cluster(CONTRACT);
    assert!(cluster >= 2, "the created entry names a cluster");
    assert_eq!(s.entry_size(CONTRACT), 0, "and records no length");
    assert_eq!(
        s.free_clusters(),
        free_before - 1,
        "the created file's cluster is allocated"
    );

    // The retry succeeds -- the entry now resolves, so `make_new_file` is not
    // re-entered and only the (already-zero) length is published again.
    s.disarm();
    let h =
        s.fs.open(&path("/CONTRACT.TXT"), OpenFlags::TRUNCATE)
            .expect("the retry succeeds");
    assert_eq!(s.fs.seek(h, SeekFrom::End(0)).unwrap(), 0);
    s.fs.close(h).expect("close");
}

/// A guard, not evidence: with the fault disarmed, `TRUNCATE` behaves normally,
/// so the case above is attributable to the injection rather than to the flag.
/// This passes before *and* after any repair to the truncate path; it is here
/// to keep the combination covered.
#[test]
fn create_and_truncate_works_when_the_fault_is_disarmed() {
    let mut s = Scenario::new();
    let h = create_contract_file(&mut s);
    assert_eq!(s.fs.write(h, LONG_PAYLOAD).unwrap(), LONG_PAYLOAD.len());
    s.fs.close(h).expect("close");
    assert_eq!(s.entry_size(CONTRACT), LONG_PAYLOAD.len() as u32);

    let h =
        s.fs.open(&path("/CONTRACT.TXT"), OpenFlags::TRUNCATE)
            .expect("create+truncate on an existing file");
    assert_eq!(s.entry_size(CONTRACT), 0);
    assert_eq!(s.fs.seek(h, SeekFrom::End(0)).unwrap(), 0);
    assert_eq!(s.refusals(), 0);
    s.fs.close(h).expect("close");
}
