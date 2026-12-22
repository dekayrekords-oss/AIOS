// Included inside the resolver tests: admission hooks execute the extracted,
// unmodified production methods; success also uses the public library API.
use aios_exfat::format::{layout, write_volume};
use aios_exfat::{ExFatFilesystem, ExFatVol};
use aios_storage_block::{BlockDevice, BlockError, BlockInfo, SyncError};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

#[derive(Default)]
struct DiskState {
    sectors: BTreeMap<u64, Vec<u8>>,
    reads: usize,
    writes: usize,
}

#[derive(Clone)]
struct RecordingDev {
    sector_count: u64,
    state: Arc<Mutex<DiskState>>,
}

impl RecordingDev {
    fn counts(&self) -> (usize, usize) {
        let state = self.state.lock().unwrap();
        (state.reads, state.writes)
    }

    fn snapshot(&self) -> BTreeMap<u64, Vec<u8>> {
        self.state.lock().unwrap().sectors.clone()
    }
}

impl BlockDevice for RecordingDev {
    fn info(&self) -> BlockInfo {
        BlockInfo {
            sector_size: 512,
            sector_count: self.sector_count,
        }
    }

    fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), BlockError> {
        if out.len() != 512 {
            return Err(BlockError::InvalidArg);
        }
        if lba >= self.sector_count {
            return Err(BlockError::OutOfBounds);
        }
        let mut state = self.state.lock().unwrap();
        state.reads += 1;
        match state.sectors.get(&lba) {
            Some(bytes) => out.copy_from_slice(bytes),
            None => out.fill(0),
        }
        Ok(())
    }

    fn write_sector(&mut self, lba: u64, bytes: &[u8]) -> Result<(), BlockError> {
        if bytes.len() != 512 {
            return Err(BlockError::InvalidArg);
        }
        if lba >= self.sector_count {
            return Err(BlockError::OutOfBounds);
        }
        let mut state = self.state.lock().unwrap();
        state.writes += 1;
        state.sectors.insert(lba, bytes.to_vec());
        Ok(())
    }

    fn flush(&mut self) -> Result<(), SyncError> {
        // This test device has no volatile cache.
        Ok(())
    }
}

fn repairable_disk() -> RecordingDev {
    let geometry = layout(9, 0, 2048);
    let mut dev = RecordingDev {
        sector_count: geometry.volume_length,
        state: Arc::new(Mutex::new(DiskState::default())),
    };
    write_volume(&mut dev, &geometry, 0xEFA7_0464).unwrap();
    // Allocate and persist a cluster without a directory reference. The real
    // filesystem constructor must repair this leak on the successful path.
    let mut volume = ExFatVol::open(Box::new(dev.clone())).unwrap();
    volume.alloc_cluster().unwrap();
    volume.flush().unwrap();
    drop(volume);
    {
        let mut state = dev.state.lock().unwrap();
        state.reads = 0;
        state.writes = 0;
    }
    dev
}

#[test]
fn reservation_refusals_and_under_reservation_never_open_or_write_exfat() {
    // Key failure, insufficient key capacity, slot failure, insufficient slot
    // capacity, and real close-route exhaustion all stop before the open closure.
    for refused in 0..5 {
        let mut mounts = MountTable::new();
        let point = Path::parse("/data").unwrap();
        let dev = repairable_disk();
        let before = dev.snapshot();
        let opens = Cell::new(0);
        let slot_calls = Cell::new(0);
        let route_calls = Cell::new(0);
        let exhausted = AtomicU64::new(u64::MAX);
        let result = mounts.prepare_mount_with_admission(
            &point,
            |key, n| match refused {
                0 => Err(VfsError::AllocationRefused),
                1 => {
                    assert_eq!(key.capacity(), 0);
                    Ok(())
                }
                _ => key
                    .try_reserve_exact(n)
                    .map_err(|_| VfsError::AllocationRefused),
            },
            |slots, n| {
                slot_calls.set(slot_calls.get() + 1);
                match refused {
                    2 => Err(VfsError::AllocationRefused),
                    3 => {
                        assert_eq!(slots.capacity(), 0);
                        Ok(())
                    }
                    _ => slots
                        .try_reserve(n)
                        .map_err(|_| VfsError::AllocationRefused),
                }
            },
            || {
                route_calls.set(route_calls.get() + 1);
                CloseRoute::try_new_with_counter(&exhausted)
            },
        );
        let error = match result {
            Err(error) => error,
            Ok(reservation) => {
                let device: Box<dyn BlockDevice> = Box::new(dev.clone());
                let fs = super::super::boot_alloc::try_box_construct(|| {
                    opens.set(opens.get() + 1);
                    ExFatFilesystem::open(device)
                })
                .unwrap();
                reservation.publish(fs);
                panic!("refused admission reached a repair-capable open");
            }
        };
        assert_eq!(error, VfsError::AllocationRefused);
        assert_eq!(slot_calls.get(), usize::from(refused >= 2));
        assert_eq!(route_calls.get(), usize::from(refused == 4));
        assert_eq!(exhausted.load(Ordering::Relaxed), u64::MAX);
        assert_eq!(opens.get(), 0);
        assert_eq!(dev.counts(), (0, 0));
        assert_eq!(dev.snapshot(), before);
        assert_eq!(mounts.mounts_len(), 0);
    }
}

#[test]
fn public_reservation_admits_before_real_exfat_repair_and_publishes_once() {
    let mut mounts = aios_vfs::MountTable::new();
    let point = Path::parse("/data").unwrap();
    let file = Path::parse("/data/file").unwrap();
    let drops = Arc::new(AtomicUsize::new(0));
    let closes = Arc::new(AtomicUsize::new(0));
    mounts.mount(&point, mount_fs(3, &drops, &closes)).unwrap();
    let (handle, old_route) = {
        let resolved = mounts.resolve(&file).unwrap();
        (
            resolved.fs.open(&resolved.sub, OpenFlags::READ).unwrap(),
            resolved.close_route,
        )
    };
    let dev = repairable_disk();
    let before = dev.snapshot();
    let reservation = mounts.prepare_mount(&point).unwrap();
    assert_eq!(drops.load(Ordering::SeqCst), 0);
    assert_eq!(dev.counts(), (0, 0));
    let device: Box<dyn BlockDevice> = Box::new(dev.clone());
    // Use the kernel's real constructor-slot admission too: no filesystem Box
    // allocation is deferred until after the repair-capable open.
    let fs = super::super::boot_alloc::try_box_construct(|| ExFatFilesystem::open(device)).unwrap();
    assert!(fs.is_writable());
    let after_open = dev.counts();
    assert!(after_open.0 > 0);
    assert!(
        after_open.1 > 0,
        "positive control: open must repair the orphan"
    );
    assert_ne!(dev.snapshot(), before);
    assert_eq!(
        drops.load(Ordering::SeqCst),
        0,
        "preparation must not publish"
    );
    reservation.publish(fs);
    assert_eq!(
        dev.counts(),
        after_open,
        "publication performs no device I/O"
    );
    assert_eq!(mounts.mounts_len(), 1);
    assert_eq!(drops.load(Ordering::SeqCst), 1, "replace exactly once");
    assert_eq!(
        mounts.close_routed(&old_route, handle),
        Err(VfsError::NotFound)
    );
    assert_eq!(closes.load(Ordering::SeqCst), 0);
    let resolved = mounts.resolve(&point).unwrap();
    assert!(resolved.close_route != old_route);
    assert_eq!(
        resolved.fs.stat(&resolved.sub).unwrap().file_type,
        FileType::Dir
    );
    // The reservation was consumed; the type has no Clone/Copy or second publish.
}

#[test]
fn unused_reservation_drop_keeps_mount_and_close_route_and_retry_replaces_once() {
    let mut mounts = MountTable::new();
    let point = Path::parse("/data").unwrap();
    let file = Path::parse("/data/file").unwrap();
    let old_drops = Arc::new(AtomicUsize::new(0));
    let old_closes = Arc::new(AtomicUsize::new(0));
    let new_drops = Arc::new(AtomicUsize::new(0));
    let new_closes = Arc::new(AtomicUsize::new(0));
    mounts
        .mount(&point, mount_fs(3, &old_drops, &old_closes))
        .unwrap();
    let (handle, old_route) = {
        let resolved = mounts.resolve(&file).unwrap();
        (
            resolved.fs.open(&resolved.sub, OpenFlags::READ).unwrap(),
            resolved.close_route,
        )
    };
    let dev = repairable_disk();
    let before = dev.snapshot();
    let reservation = mounts.prepare_mount(&point).unwrap();
    let cancelled_route = reservation.route.clone();
    assert_eq!(reservation.table.mounts_len(), 1);
    assert_eq!(old_drops.load(Ordering::SeqCst), 0);
    drop(reservation);
    assert_eq!(mounts.mounts_len(), 1);
    assert_eq!(dev.counts(), (0, 0));
    assert_eq!(dev.snapshot(), before);
    {
        let resolved = mounts.resolve(&file).unwrap();
        assert!(resolved.close_route == old_route);
        assert_eq!(resolved.fs.stat(&resolved.sub).unwrap().len, 3);
    }
    assert_eq!(mounts.close_routed(&old_route, handle), Ok(()));
    assert_eq!(old_closes.load(Ordering::SeqCst), 1);
    assert_eq!(old_drops.load(Ordering::SeqCst), 0);
    let reservation = mounts.prepare_mount(&point).unwrap();
    let admitted_route = reservation.route.clone();
    assert!(admitted_route != cancelled_route);
    assert!(admitted_route != old_route);
    let key_ptr = reservation.key.as_ptr();
    let slots = reservation.table.mounts.capacity();
    reservation.publish(mount_fs(11, &new_drops, &new_closes));
    assert_eq!(mounts.mounts_len(), 1);
    assert_eq!(mounts.mounts.capacity(), slots);
    assert_eq!(mounts.mounts[0].0.as_ptr(), key_ptr);
    assert!(mounts.mounts[0].2 == admitted_route);
    assert_eq!(old_drops.load(Ordering::SeqCst), 1);
    assert_eq!(new_drops.load(Ordering::SeqCst), 0);
    assert_eq!(
        mounts.close_routed(&old_route, handle),
        Err(VfsError::NotFound)
    );
    assert_eq!(
        mounts
            .resolve(&file)
            .unwrap()
            .fs
            .stat(&Path::parse("/file").unwrap())
            .unwrap()
            .len,
        11
    );
    drop(mounts);
    assert_eq!(new_drops.load(Ordering::SeqCst), 1);
    assert_eq!(new_closes.load(Ordering::SeqCst), 0);
}

#[test]
fn filesystem_box_refusal_or_open_error_cancels_reservation_without_replacement() {
    for refuse_box in [true, false] {
        let mut mounts = aios_vfs::MountTable::new();
        let point = Path::parse("/data").unwrap();
        let file = Path::parse("/data/file").unwrap();
        let drops = Arc::new(AtomicUsize::new(0));
        let closes = Arc::new(AtomicUsize::new(0));
        mounts.mount(&point, mount_fs(3, &drops, &closes)).unwrap();
        let (handle, old_route) = {
            let resolved = mounts.resolve(&file).unwrap();
            (
                resolved.fs.open(&resolved.sub, OpenFlags::READ).unwrap(),
                resolved.close_route,
            )
        };
        // Unformatted writable media forces a real constructor read error;
        // refusing its destination slot must prevent even that first read.
        let dev = RecordingDev {
            sector_count: 4096,
            state: Arc::new(Mutex::new(DiskState::default())),
        };
        let reservation = mounts.prepare_mount(&point).unwrap();
        let device: Box<dyn BlockDevice> = Box::new(dev.clone());
        let opens = Cell::new(0);
        let result = super::super::boot_alloc::try_box_construct_with(
            || if refuse_box { Err(()) } else { Ok(()) },
            || {
                opens.set(opens.get() + 1);
                ExFatFilesystem::open(device)
            },
        );
        use super::super::boot_alloc::ConstructError;
        match result {
            Err(ConstructError::AllocationRefused) => assert!(refuse_box),
            Err(ConstructError::Open(_)) => assert!(!refuse_box),
            Ok(_) => panic!("unformatted media cannot open"),
        }
        drop(reservation);
        assert_eq!(opens.get(), usize::from(!refuse_box));
        assert_eq!(dev.counts().1, 0);
        assert_eq!(dev.counts().0 > 0, !refuse_box);
        assert!(dev.snapshot().is_empty());
        assert_eq!(mounts.mounts_len(), 1);
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        let resolved = mounts.resolve(&file).unwrap();
        assert!(resolved.close_route == old_route);
        assert_eq!(resolved.fs.stat(&resolved.sub).unwrap().len, 3);
        assert_eq!(mounts.close_routed(&old_route, handle), Ok(()));
        assert_eq!(closes.load(Ordering::SeqCst), 1);
    }
}

mod persistent_transfer {
    use super::*;
    include!("xdata_transfer_admission_tests.rs");
}
