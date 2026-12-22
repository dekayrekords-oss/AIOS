// The kernel transaction below is emitted verbatim by build.rs. Only its lock
// primitive is adapted to the host. Mount admission and device opens are real.
use super::super::super::boot_alloc;
use std::marker::PhantomData;

struct KernelLock;
struct DiagSpinLock<T, S> {
    inner: Mutex<T>,
    source: PhantomData<S>,
}

impl<T, S> DiagSpinLock<T, S> {
    const fn new_named(_name: &'static str, value: T) -> Self {
        Self {
            inner: Mutex::new(value),
            source: PhantomData,
        }
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, T> {
        self.inner.lock().unwrap()
    }
    fn try_lock(&self) -> Option<std::sync::MutexGuard<'_, T>> {
        self.inner.try_lock().ok()
    }
}

include!(concat!(env!("OUT_DIR"), "/fileio_mount_admission.rs"));

static TEST_SERIAL: Mutex<()> = Mutex::new(());
static REFUSED: AtomicUsize = AtomicUsize::new(0);
static ADMISSION_TRACE: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());

fn reset() {
    let mut state = FS.lock();
    assert!(!state.mount_leased);
    state.mount = None;
    state.open = [const { None }; MAX_OPEN_FILES];
}

struct Cleanup;
impl Drop for Cleanup {
    fn drop(&mut self) {
        reset();
    }
}

struct Original {
    drops: Arc<AtomicUsize>,
    closes: Arc<AtomicUsize>,
    data_route: CloseRoute,
    xdata_route: CloseRoute,
}

fn install_original() -> Original {
    let drops = Arc::new(AtomicUsize::new(0));
    let closes = Arc::new(AtomicUsize::new(0));
    let mut mounts = MountTable::new();
    mounts
        .mount(&Path::parse("/data").unwrap(), mount_fs(3, &drops, &closes))
        .unwrap();
    mounts
        .mount(
            &Path::parse("/xdata").unwrap(),
            mount_fs(7, &drops, &closes),
        )
        .unwrap();
    let data_route = mounts
        .resolve(&Path::parse("/data/file").unwrap())
        .unwrap()
        .close_route;
    let xdata_route = mounts
        .resolve(&Path::parse("/xdata/file").unwrap())
        .unwrap()
        .close_route;
    // Slot under-reservation must encounter a full vector, not spare allocator
    // capacity. Boxed-slice round trip guarantees capacity == length.
    mounts.mounts = core::mem::take(&mut mounts.mounts)
        .into_boxed_slice()
        .into_vec();
    assert_eq!(mounts.mounts.len(), mounts.mounts.capacity());
    install_mount(mounts).unwrap();
    Original {
        drops,
        closes,
        data_route,
        xdata_route,
    }
}

fn assert_original(original: &Original) {
    let mut state = FS.lock();
    assert!(!state.mount_leased);
    let table = state.mount_mut().unwrap();
    assert_eq!(table.mounts_len(), 2);
    for (text, len, route) in [
        ("/data/file", 3, &original.data_route),
        ("/xdata/file", 7, &original.xdata_route),
    ] {
        let resolved = table.resolve(&Path::parse(text).unwrap()).unwrap();
        assert!(resolved.close_route == *route);
        assert_eq!(resolved.fs.stat(&resolved.sub).unwrap().len, len);
    }
    assert_eq!(original.drops.load(Ordering::SeqCst), 0);
}

fn occupy_file_slot() -> OpenEntry {
    let mut state = FS.lock();
    let resolved = state
        .mount_mut()
        .unwrap()
        .resolve(&Path::parse("/data/file").unwrap())
        .unwrap();
    let handle = resolved.fs.open(&resolved.sub, OpenFlags::READ).unwrap();
    let route = resolved.close_route;
    let mut path_buf = [0; MAX_STORED_PATH];
    path_buf[..9].copy_from_slice(b"data/file");
    let entry = OpenEntry {
        vfs_handle: handle,
        close_route: route,
        path_buf,
        path_len: 9,
    };
    state.open[0] = Some(entry.clone());
    entry
}

fn retire_file_slot(entry: &OpenEntry) {
    let mut state = FS.lock();
    let retained = state.open[0].as_ref().unwrap();
    assert_eq!(retained.vfs_handle, entry.vfs_handle);
    assert!(retained.close_route == entry.close_route);
    assert_eq!(retained.path_buf, entry.path_buf);
    assert_eq!(retained.path_len, entry.path_len);
    state
        .mount_mut()
        .unwrap()
        .close_routed(&entry.close_route, entry.vfs_handle)
        .unwrap();
    state.open[0] = None;
}

fn parse_refused(text: &str) -> Result<Path, VfsError> {
    ADMISSION_TRACE.lock().unwrap().push("path");
    let refused = REFUSED.load(Ordering::SeqCst);
    match refused {
        3 | 4 => super::super::super::path_parse::parse_with_reserve(
            text,
            |parts, n| {
                ADMISSION_TRACE.lock().unwrap().push("path parts");
                if refused == 3 {
                    Err(())
                } else {
                    parts.try_reserve(n).map_err(|_| ())
                }
            },
            |_, _| {
                ADMISSION_TRACE.lock().unwrap().push("path text");
                Err(())
            },
        )
        .map(|_| panic!("real path reservation must refuse")),
        5 => Path::parse("/../xdata"),
        _ => Path::parse(text),
    }
}

fn prepare_refused<'a>(
    table: &'a mut MountTable,
    point: &Path,
) -> Result<MountReservation<'a>, VfsError> {
    let refused = REFUSED.load(Ordering::SeqCst);
    assert!((6..11).contains(&refused));
    let exhausted = AtomicU64::new(u64::MAX);
    table.prepare_mount_with_admission(
        point,
        |key, n| {
            ADMISSION_TRACE.lock().unwrap().push("key");
            match refused {
                6 => Err(VfsError::AllocationRefused),
                7 => Ok(()),
                _ => key
                    .try_reserve_exact(n)
                    .map_err(|_| VfsError::AllocationRefused),
            }
        },
        |slots, n| {
            ADMISSION_TRACE.lock().unwrap().push("slot");
            match refused {
                8 => Err(VfsError::AllocationRefused),
                9 => Ok(()),
                _ => slots
                    .try_reserve(n)
                    .map_err(|_| VfsError::AllocationRefused),
            }
        },
        || {
            ADMISSION_TRACE.lock().unwrap().push("route");
            CloseRoute::try_new_with_counter(&exhausted)
        },
    )
}

fn open_boxed(
    dev: RecordingDev,
    refuse_box: bool,
) -> Result<Box<dyn FileSystem>, boot_alloc::ConstructError<VfsError>> {
    let device: Box<dyn BlockDevice> = Box::new(dev);
    boot_alloc::try_box_construct_with(
        || if refuse_box { Err(()) } else { Ok(()) },
        || ExFatFilesystem::open(device),
    )
    .map(|fs| fs as Box<dyn FileSystem>)
}

#[test]
fn every_persistent_transfer_refusal_prevents_open_and_writes_and_restores_primary() {
    let _serial = TEST_SERIAL.lock().unwrap();
    reset();
    let _cleanup = Cleanup;
    for refused in 0..11 {
        reset();
        REFUSED.store(refused, Ordering::SeqCst);
        ADMISSION_TRACE.lock().unwrap().clear();
        let original = if refused == 0 {
            None
        } else {
            Some(install_original())
        };
        let occupied_lease = if refused == 1 {
            Some(PersistentMountLease::take().unwrap())
        } else {
            None
        };
        let occupied_file = if refused == 2 {
            Some(occupy_file_slot())
        } else {
            None
        };
        let dev = repairable_disk();
        let before = dev.snapshot();
        let builds = Cell::new(0);
        let result = add_mount_with_admission(
            "/xdata",
            || {
                builds.set(builds.get() + 1);
                open_boxed(dev.clone(), false)
            },
            parse_refused,
            prepare_refused,
        );
        let expected = match refused {
            0 => "no primary mount installed yet",
            1 => "mount table is busy",
            2 => "open files prevent a mount-table lease",
            3 | 4 => "mount path allocation was refused",
            5 => "invalid mount point",
            _ => "mount allocation was refused",
        };
        assert_eq!(result, Err(AddMountError::Admission(expected)));
        assert_eq!(builds.get(), 0);
        assert_eq!(dev.counts(), (0, 0));
        assert_eq!(dev.snapshot(), before);
        let expected_trace: &[&str] = match refused {
            0..=2 => &[],
            3 => &["path", "path parts"],
            4 => &["path", "path parts", "path text"],
            5 => &["path"],
            6..=7 => &["path", "key"],
            8..=9 => &["path", "key", "slot"],
            _ => &["path", "key", "slot", "route"],
        };
        assert_eq!(*ADMISSION_TRACE.lock().unwrap(), expected_trace);
        drop(occupied_lease);
        if let Some(original) = original {
            assert_original(&original);
            if let Some(entry) = occupied_file {
                retire_file_slot(&entry);
                assert_eq!(original.closes.load(Ordering::SeqCst), 1);
            }
        } else {
            assert!(!mount_installed());
            assert!(!FS.lock().mount_leased);
        }
    }
}

#[test]
fn admitted_transfer_keeps_fs_unlocked_through_two_real_opens_and_publishes_once() {
    let _serial = TEST_SERIAL.lock().unwrap();
    reset();
    let _cleanup = Cleanup;
    let original = install_original();
    let dev = repairable_disk();
    let before = dev.snapshot();
    let builds = Cell::new(0);
    let after_open = Cell::new((0, 0));
    add_mount_with("/xdata", || {
        builds.set(builds.get() + 1);
        {
            let mut state = FS
                .try_lock()
                .expect("file lock must be released before builder");
            assert!(state.mount_leased);
            assert!(state.mount.is_none());
            assert!(matches!(state.mount_mut(), Err(VfsError::Busy)));
            assert!(state.open.iter().all(Option::is_none));
        }
        assert!(mount_installed());
        assert_eq!(install_mount(MountTable::new()), Err(VfsError::Busy));
        assert_eq!(
            add_mount("/other", Box::new(aios_vfs::MemFs::new())),
            Err("mount table is busy")
        );
        let nested: Result<(), AddMountError<()>> =
            add_mount_with("/other", || panic!("nested lease must refuse"));
        assert_eq!(nested, Err(AddMountError::Admission("mount table is busy")));
        assert_eq!(original.drops.load(Ordering::SeqCst), 0);
        assert_eq!(dev.counts(), (0, 0));
        let transfer_point = Path::parse("/data").unwrap();
        let mut local = MountTable::new();
        let local_reservation = local.prepare_mount(&transfer_point).unwrap();
        let first = open_boxed(dev.clone(), false)?;
        local_reservation.publish(first);
        assert!(
            dev.counts().1 > 0,
            "positive control: first open repairs orphan"
        );
        assert_ne!(dev.snapshot(), before);
        let writes = dev.counts().1;
        drop(local);
        // Mirrors the diagnostic's full close/remount while retaining the same
        // persistent reservation. Reattachment can acquire FS independently.
        assert!(FS.try_lock().is_some());
        let mut remount = MountTable::new();
        let local_reservation = remount.prepare_mount(&transfer_point).unwrap();
        let second = open_boxed(dev.clone(), false)?;
        local_reservation.publish(second);
        assert_eq!(dev.counts().1, writes, "second repair is idempotent");
        assert_eq!(original.drops.load(Ordering::SeqCst), 0);
        after_open.set(dev.counts());
        let fs = remount
            .take(&transfer_point)
            .expect("verified local mount transfers");
        assert_eq!(remount.mounts_len(), 0);
        assert_eq!(dev.counts(), after_open.get());
        Ok::<_, boot_alloc::ConstructError<VfsError>>(fs)
    })
    .unwrap();
    assert_eq!(builds.get(), 1);
    assert_eq!(
        dev.counts(),
        after_open.get(),
        "publication/restoration add no device writes"
    );
    assert_eq!(original.drops.load(Ordering::SeqCst), 1);
    let mut state = FS.lock();
    assert!(!state.mount_leased);
    let table = state.mount_mut().unwrap();
    assert_eq!(table.mounts_len(), 2);
    let data = table.resolve(&Path::parse("/data/file").unwrap()).unwrap();
    assert!(data.close_route == original.data_route);
    assert_eq!(data.fs.stat(&data.sub).unwrap().len, 3);
    let xdata = table.resolve(&Path::parse("/xdata").unwrap()).unwrap();
    assert!(xdata.close_route != original.xdata_route);
    assert_eq!(xdata.fs.stat(&xdata.sub).unwrap().file_type, FileType::Dir);
    assert_eq!(
        table.close_routed(&original.xdata_route, Handle(1)),
        Err(VfsError::NotFound)
    );
    assert_eq!(original.closes.load(Ordering::SeqCst), 0);
}

#[test]
fn constructor_refusal_open_error_and_post_repair_builder_error_restore_original_mounts() {
    let _serial = TEST_SERIAL.lock().unwrap();
    reset();
    let _cleanup = Cleanup;
    for failed in 0..3 {
        reset();
        let original = install_original();
        let dev = if failed == 1 {
            RecordingDev {
                sector_count: 4096,
                state: Arc::new(Mutex::new(DiskState::default())),
            }
        } else {
            repairable_disk()
        };
        let before = dev.snapshot();
        let builds = Cell::new(0);
        let result = add_mount_with("/xdata", || {
            builds.set(builds.get() + 1);
            let fs = open_boxed(dev.clone(), failed == 0)?;
            drop(fs);
            Err(boot_alloc::ConstructError::Open(VfsError::Io))
        });
        match result {
            Err(AddMountError::Build(boot_alloc::ConstructError::AllocationRefused)) => {
                assert_eq!(failed, 0)
            }
            Err(AddMountError::Build(boot_alloc::ConstructError::Open(_))) => assert_ne!(failed, 0),
            _ => panic!("builder failure must never publish"),
        }
        assert_eq!(builds.get(), 1);
        if failed == 0 {
            assert_eq!(dev.counts(), (0, 0));
        } else {
            assert!(dev.counts().0 > 0);
        }
        if failed < 2 {
            assert_eq!(dev.counts().1, 0);
            assert_eq!(dev.snapshot(), before);
        } else {
            assert!(
                dev.counts().1 > 0,
                "admitted builder can repair then fail a diagnostic"
            );
            assert_ne!(dev.snapshot(), before);
        }
        assert_original(&original);
        // Restoration released the exclusive lease, allowing an immediate retry.
        let retry = PersistentMountLease::take().unwrap();
        drop(retry);
        assert_original(&original);
    }
}

#[test]
fn legacy_add_mount_preserves_active_handles_while_boot_builder_refuses_them() {
    let _serial = TEST_SERIAL.lock().unwrap();
    reset();
    let _cleanup = Cleanup;
    let original = install_original();
    let entry = occupy_file_slot();
    let result: Result<(), AddMountError<()>> = add_mount_with("/xdata", || {
        panic!("active handles must refuse before builder")
    });
    assert_eq!(
        result,
        Err(AddMountError::Admission(
            "open files prevent a mount-table lease"
        ))
    );
    assert_original(&original);
    add_mount("/other", Box::new(aios_vfs::MemFs::new())).unwrap();
    assert_eq!(FS.lock().mount_mut().unwrap().mounts_len(), 3);
    retire_file_slot(&entry);
    assert_eq!(original.closes.load(Ordering::SeqCst), 1);
    assert_eq!(original.drops.load(Ordering::SeqCst), 0);
}
