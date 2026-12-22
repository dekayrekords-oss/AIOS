//! Process teardown storage and clean helper-stop tests against production code.

#[path = "../../kernel/src/reap_storage.rs"]
mod reap_storage;
#[path = "../../kernel/src/desktop/llm_bridge/stop.rs"]
mod bridge_stop;

use std::cell::{Cell, RefCell};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};

#[test]
fn reap_handle_snapshot_keeps_all_entries_including_duplicates() {
    let ids: [u64; 64] = core::array::from_fn(|i| (i % 7) as u64);
    let snapshot = reap_storage::snapshot_ids::<64>(ids.into_iter());
    assert_eq!(snapshot.iter().collect::<Vec<_>>(), ids);
    let empty = reap_storage::snapshot_ids::<64>(core::iter::empty());
    assert_eq!(empty.iter().count(), 0);
}

#[test]
fn reap_run_storage_refuses_before_building_any_record() {
    let made = Cell::new(0);
    let result = reap_storage::prepare_runs(
        &[(0x1000, 0x8000, 2)], (0x4000, 0xb000, 3),
        |v, p, n| { made.set(made.get() + 1); (v, p, n) },
        |runs, count| {
            assert!(runs.is_empty());
            assert_eq!(count, 2);
            Err(())
        },
    );
    assert_eq!(result, Err("process reap bookkeeping allocation failed"));
    assert_eq!(made.get(), 0);
}

#[test]
fn reap_run_storage_keeps_image_then_usable_stack_without_growth() {
    let reserved = Cell::new(0);
    let regions = [(0x1000, 0x8000, 2), (0x3000, 0xa000, 0), (0x5000, 0xc000, 1)];
    let runs = reap_storage::prepare_runs(
        &regions, (0x9000, 0x21000, 4), |v, p, n| (v, p, n),
        |runs, count| {
            assert_eq!(count, 4);
            runs.try_reserve_exact(count).map_err(|_| ())?;
            reserved.set(runs.capacity());
            Ok(())
        },
    ).unwrap();
    assert_eq!(runs, [(0x1000, 0x8000, 2), (0x5000, 0xc000, 1), (0x9000, 0x21000, 4)]);
    assert_eq!(runs.capacity(), reserved.get());
    let empty = reap_storage::prepare_runs::<(u64, u64, u64)>(
        &[], (0, 0, 0), |v, p, n| (v, p, n),
        |runs, count| {
            assert_eq!(count, 0);
            runs.try_reserve_exact(count).map_err(|_| ())
        },
    ).unwrap();
    assert_eq!(empty.capacity(), 0);
}

#[test]
fn refused_reap_restores_identical_storage_and_success_consumes_it_once() {
    let original = vec![(0x1000_u64, 0x8000_u64, 2_u64), (0x9000, 0x21000, 4)];
    let pointer = original.as_ptr();
    let capacity = original.capacity();
    let slot = RefCell::new(original);
    let restores = Cell::new(0);
    for _ in 0..3 {
        let runs = core::mem::take(&mut *slot.borrow_mut());
        let taken = reap_storage::TakenRuns::new(runs, |runs| {
            restores.set(restores.get() + 1);
            *slot.borrow_mut() = runs;
        });
        assert_eq!(taken.as_slice(), &[(0x1000, 0x8000, 2), (0x9000, 0x21000, 4)]);
        assert_eq!(taken.as_slice().as_ptr(), pointer);
        drop(taken); // The actual production refusal guard, not a copied rollback.
        assert_eq!(slot.borrow().as_ptr(), pointer);
        assert_eq!(slot.borrow().capacity(), capacity);
    }
    assert_eq!(restores.get(), 3);
    let taken = reap_storage::TakenRuns::new(
        core::mem::take(&mut *slot.borrow_mut()),
        |runs| { restores.set(restores.get() + 1); *slot.borrow_mut() = runs; },
    );
    assert_eq!(taken.as_slice().as_ptr(), pointer);
    taken.commit();
    assert_eq!(restores.get(), 3, "a successful reap cannot restore or release the list twice");
    assert!(slot.borrow().is_empty());
}

#[test]
fn helper_clean_stop_unmaps_the_bridge_handle_before_returning() {
    let events = RefCell::new(Vec::new());
    let code = bridge_stop::stop_bridge(
        73,
        |handle| { events.borrow_mut().push(format!("unmap:{handle}")); true },
        |message| events.borrow_mut().push(message.to_owned()),
    );
    assert_eq!(code, 0);
    assert_eq!(*events.borrow(), ["llm_bridge: stop\n", "unmap:73"]);
}

#[test]
fn helper_stop_reports_unmap_refusal_and_returns_failure() {
    let events = RefCell::new(Vec::new());
    let code = bridge_stop::stop_bridge(
        91,
        |handle| { events.borrow_mut().push(format!("unmap:{handle}")); false },
        |message| events.borrow_mut().push(message.to_owned()),
    );
    assert_eq!(code, 7);
    assert_eq!(*events.borrow(), [
        "llm_bridge: stop\n", "unmap:91", "llm_bridge: bridge unmap refused\n",
    ]);
}

struct CloseFs {
    id: u8,
    forbid_lookup: Arc<AtomicBool>,
    closed: Arc<Mutex<Vec<(u8, u64)>>>,
    close_result: Result<(), aios_vfs::VfsError>,
}

impl aios_vfs::FileSystem for CloseFs {
    fn stat(&mut self, _: &aios_vfs::Path) -> Result<aios_vfs::Stat, aios_vfs::VfsError> {
        assert!(!self.forbid_lookup.load(Ordering::SeqCst), "close must not probe metadata");
        Ok(aios_vfs::Stat { len: 0, file_type: aios_vfs::FileType::File })
    }
    fn open(&mut self, _: &aios_vfs::Path, _: aios_vfs::OpenFlags)
        -> Result<aios_vfs::Handle, aios_vfs::VfsError> { Ok(aios_vfs::Handle(7)) }
    fn read(&mut self, _: aios_vfs::Handle, _: &mut [u8])
        -> Result<usize, aios_vfs::VfsError> { Err(aios_vfs::VfsError::Unsupported) }
    fn write(&mut self, _: aios_vfs::Handle, _: &[u8])
        -> Result<usize, aios_vfs::VfsError> { Err(aios_vfs::VfsError::Unsupported) }
    fn seek(&mut self, _: aios_vfs::Handle, _: aios_vfs::SeekFrom)
        -> Result<u64, aios_vfs::VfsError> { Err(aios_vfs::VfsError::Unsupported) }
    fn close(&mut self, handle: aios_vfs::Handle) -> Result<(), aios_vfs::VfsError> {
        self.closed.lock().unwrap().push((self.id, handle.0));
        self.close_result
    }
    fn create_dir(&mut self, _: &aios_vfs::Path) -> Result<(), aios_vfs::VfsError> {
        Err(aios_vfs::VfsError::Unsupported)
    }
    fn read_dir(&mut self, _: &aios_vfs::Path) -> Result<Vec<aios_vfs::DirEntry>, aios_vfs::VfsError> {
        Err(aios_vfs::VfsError::Unsupported)
    }
    fn remove(&mut self, _: &aios_vfs::Path) -> Result<(), aios_vfs::VfsError> {
        Err(aios_vfs::VfsError::Unsupported)
    }
}

#[test]
fn file_close_route_uses_minting_filesystem_without_path_or_stat() {
    use aios_vfs::{MountTable, OpenFlags, Path, VfsError};
    let forbid_lookup = Arc::new(AtomicBool::new(false));
    let closed = Arc::new(Mutex::new(Vec::new()));
    let mut mounts = MountTable::new();
    let data = Path::parse("/data").unwrap();
    let other = Path::parse("/other").unwrap();
    for (id, path, close_result) in [(1, &data, Ok(())), (2, &other, Err(VfsError::Unsupported))] {
        mounts.mount(path, Box::new(CloseFs {
            id, forbid_lookup: forbid_lookup.clone(), closed: closed.clone(), close_result,
        })).unwrap();
    }
    let (first, first_route) = {
        let resolved = mounts.resolve(&Path::parse("/data/file").unwrap()).unwrap();
        (resolved.fs.open(&resolved.sub, OpenFlags::READ).unwrap(), resolved.close_route)
    };
    let (second, second_route) = {
        let resolved = mounts.resolve(&Path::parse("/other/file").unwrap()).unwrap();
        (resolved.fs.open(&resolved.sub, OpenFlags::READ).unwrap(), resolved.close_route)
    };
    assert_eq!(first, second, "filesystem-local handle IDs may collide");
    forbid_lookup.store(true, Ordering::SeqCst);
    assert_eq!(mounts.close_routed(&first_route, first), Ok(()));
    assert_eq!(mounts.close_routed(&second_route, second), Err(VfsError::Unsupported));
    assert_eq!(*closed.lock().unwrap(), [(1, 7), (2, 7)]);
}

#[test]
fn stale_file_close_route_never_targets_a_replacement_mount_or_table() {
    use aios_vfs::{MountTable, OpenFlags, Path, VfsError};
    let forbid_lookup = Arc::new(AtomicBool::new(false));
    let closed = Arc::new(Mutex::new(Vec::new()));
    let mut mounts = MountTable::new();
    let path = Path::parse("/data").unwrap();
    let make_fs = |id| Box::new(CloseFs {
        id, forbid_lookup: forbid_lookup.clone(), closed: closed.clone(), close_result: Ok(()),
    });
    mounts.mount(&path, make_fs(1)).unwrap();
    let (handle, route) = {
        let resolved = mounts.resolve(&path).unwrap();
        (resolved.fs.open(&resolved.sub, OpenFlags::READ).unwrap(), resolved.close_route)
    };
    mounts.mount(&path, make_fs(2)).unwrap();
    assert_eq!(mounts.close_routed(&route, handle), Err(VfsError::NotFound));
    let mut replacement = MountTable::new();
    replacement.mount(&path, make_fs(3)).unwrap();
    assert_eq!(replacement.close_routed(&route, handle), Err(VfsError::NotFound));
    assert!(closed.lock().unwrap().is_empty());
}
