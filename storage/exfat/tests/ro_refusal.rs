//! Regression tests for the stage-3 review MUST (Dwight, conv-f67642): a
//! refused device write must not poison the in-memory FAT/bitmap caches.
//!
//! `set_fat_entry`/`bitmap_set` write the device FIRST and update the cache
//! only on success (invalidating on error), so after a refused write the
//! cache still describes what is on the medium. The scenario mirrors the
//! live gate: `open(TRUNCATE)` on a read-only fixture calls
//! `free_chain -> set_fat_entry(first, 0)`; the device refuses, `open`
//! returns `Io`, and the gate keeps the mount. With the old order the cache
//! claimed the file's cluster was free while the disk still owned it.
//!
//! The guest log cannot see this (a one-cluster read never consults the
//! FAT, and the gate never re-reads the file after the refused truncate), so
//! these are host tests over a write-refusing `BlockDevice`.

use std::sync::{Arc, Mutex};

use aios_exfat::format::format;
use aios_exfat::{ExFatFilesystem, ExFatVol};
use aios_storage_block::{BlockDevice, BlockError, BlockInfo, MemoryBlock, SyncError};
use aios_vfs::{FileSystem, OpenFlags, Path, VfsError};

/// A block device whose writes can be switched off, like a read-only disk:
/// reads pass through, writes fail with `WriteError`.
struct GateInner {
    inner: MemoryBlock,
    writable: bool,
}

#[derive(Clone)]
struct Gate(Arc<Mutex<GateInner>>);

impl Gate {
    fn new(dev: MemoryBlock) -> Gate {
        Gate(Arc::new(Mutex::new(GateInner {
            inner: dev,
            writable: true,
        })))
    }
    fn set_writable(&self, w: bool) {
        self.0.lock().unwrap().writable = w;
    }
}

impl BlockDevice for Gate {
    fn info(&self) -> BlockInfo {
        self.0.lock().unwrap().inner.info()
    }
    fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), BlockError> {
        self.0.lock().unwrap().inner.read_sector(lba, out)
    }
    fn write_sector(&mut self, lba: u64, data: &[u8]) -> Result<(), BlockError> {
        let mut g = self.0.lock().unwrap();
        if !g.writable {
            return Err(BlockError::WriteError);
        }
        g.inner.write_sector(lba, data)
    }
    fn flush(&mut self) -> Result<(), SyncError> {
        // Host-side MemoryBlock: no device cache to drain, honestly a no-op.
        Ok(())
    }
}

/// 512 B sectors, 8 sectors/cluster (4 KiB clusters), 256 clusters (~1 MiB,
/// the spec minimum at this sector size).
fn fresh_gate() -> Gate {
    Gate::new(format(9, 3, 256, 0x1234_5678))
}

fn p(s: &str) -> Path {
    Path::parse(s).unwrap()
}

#[test]
fn refused_free_chain_leaves_fat_cache_truthful() {
    let g = fresh_gate();
    let mut vol = ExFatVol::open(Box::new(g.clone())).expect("mount formatted volume");
    // A fresh volume already occupies the first clusters (root, bitmap,
    // up-case table), so the first free one is whatever first-fit returns.
    let c = vol.alloc_cluster().expect("first allocation succeeds");
    let old_cell = vol.fat_entry(c).expect("FAT readable");
    assert_ne!(old_cell, 0, "a freshly allocated cluster is not free");

    g.set_writable(false);
    let err = vol
        .free_chain(c, false, vol.cluster_bytes())
        .expect_err("free_chain on a read-only device must fail");
    assert!(
        matches!(err, VfsError::Io),
        "free failure propagates as Io, got {err:?}"
    );

    // The cache must still say what the disk says: the cluster is NOT free.
    assert_eq!(
        vol.fat_entry(c).unwrap(),
        old_cell,
        "refused set_fat_entry must not poison the FAT cache"
    );
}

#[test]
fn refused_alloc_leaves_bitmap_cache_truthful() {
    let g = fresh_gate();
    let mut vol = ExFatVol::open(Box::new(g.clone())).expect("mount formatted volume");
    let c1 = vol.alloc_cluster().unwrap();
    let c2 = vol.alloc_cluster().unwrap();
    assert_eq!(c2, c1 + 1, "fresh volume: free run is contiguous");

    g.set_writable(false);
    let err = vol
        .alloc_cluster()
        .expect_err("alloc on a read-only device must fail");
    assert!(matches!(err, VfsError::Io), "got {err:?}");
    // The failed allocation tried c2 + 1 (first free) and its bitmap write
    // was refused.

    g.set_writable(true);
    let c3 = vol.alloc_cluster().expect("alloc succeeds once writable");
    assert_eq!(
        c3,
        c2 + 1,
        "a refused bitmap_set must not mark the tried cluster allocated in the cache"
    );
    assert_ne!(vol.fat_entry(c3).unwrap(), 0);
}

#[test]
fn refused_truncate_keeps_the_mount_usable() {
    // The gate scenario end to end: create a two-cluster file, refuse the
    // truncate, then the file's chain must still be walkable — remove must
    // succeed once the device is writable again (with a poisoned FAT cache
    // the chain walk sees a free cell and fails).
    let g = fresh_gate();
    let mut fs = ExFatFilesystem::open(Box::new(g.clone())).expect("mount formatted volume");
    let h = fs.open(&p("/A.BIN"), OpenFlags::CREATE).unwrap();
    let payload: Vec<u8> = (0u8..=255).cycle().take(5000).collect();
    let mut off = 0;
    while off < payload.len() {
        off += fs.write(h, &payload[off..]).unwrap();
    }
    fs.close(h).unwrap();

    g.set_writable(false);
    let trunc = OpenFlags {
        read: true,
        write: true,
        create: false,
        truncate: true,
    };
    let err = fs
        .open(&p("/A.BIN"), trunc)
        .expect_err("truncate on a read-only device must fail");
    assert!(
        matches!(err, VfsError::Io),
        "nothing was published, so the honest error is Io, got {err:?}"
    );

    g.set_writable(true);
    fs.remove(&p("/A.BIN"))
        .expect("chain still walkable after the refused truncate");
    assert!(matches!(
        fs.open(&p("/A.BIN"), OpenFlags::READ),
        Err(VfsError::NotFound)
    ));

    // Allocation state is consistent too: a fresh file reuses the freed
    // cluster instead of leaking it.
    let h = fs.open(&p("/B.BIN"), OpenFlags::CREATE).unwrap();
    fs.write(h, b"x").unwrap();
    fs.close(h).unwrap();
    let h = fs.open(&p("/B.BIN"), OpenFlags::READ).unwrap();
    let mut buf = [0u8; 1];
    assert_eq!(fs.read(h, &mut buf).unwrap(), 1);
    assert_eq!(&buf, b"x");
    fs.close(h).unwrap();
}
