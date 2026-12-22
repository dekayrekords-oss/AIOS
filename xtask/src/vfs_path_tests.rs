//! Real path storage and the tier's real parse-error policy.
use aios_vfs::{Path, VfsError};

#[path = "../../storage/vfs/src/path_parse.rs"]
mod path_parse;

#[path = "../../kernel/src/storage/boot_alloc.rs"]
mod boot_alloc;

mod tier_path {
    use aios_vfs::{Path, VfsError};
    include!(concat!(env!("OUT_DIR"), "/tier_path.rs"));

    #[test]
    fn tier_lookup_keys_borrow_the_normalized_path_storage() {
        for text in ["/", "file", "/data/file", "//data//sub/file/"] {
            let path = Path::parse(text).unwrap();
            let key = key_of(&path);
            assert_eq!(key, path.as_display());
            assert_eq!(key.as_ptr(), path.as_display().as_ptr());
            assert_eq!(key.len(), path.as_display().len());
        }
    }

    #[test]
    fn tier_parent_checks_refuse_storage_errors_without_reparenting_entries() {
        for dir in ["", "data"] {
            assert_eq!(cached_parent_matches(Err(VfsError::AllocationRefused), dir),
                Err(VfsError::AllocationRefused));
        }
        // Preserve the pre-existing invalid-key fallback and normal parents.
        assert_eq!(cached_parent_matches(Err(VfsError::InvalidPath), ""), Ok(true));
        assert_eq!(cached_parent_matches(Err(VfsError::InvalidPath), "data"), Ok(false));
        for (path, parent) in [("/file", ""), ("/data/file", "data"), ("/data/sub/file", "data/sub")] {
            assert_eq!(cached_parent_matches(Path::parse(path), parent), Ok(true));
            assert_eq!(cached_parent_matches(Path::parse(path), "elsewhere"), Ok(false));
        }
    }
}

#[test]
fn path_parse_preserves_normalization_and_reserved_output_capacity() {
    for (input, expected) in [
        ("", ""), ("/", ""), ("//a//b/", "a/b"), ("/a/./b", "a/b"),
        ("a/b", "a/b"), ("/a/../", ""), ("/a/../b", "b"),
        ("//α/./β/../leaf", "α/leaf"),
    ] {
        let mut output_capacity = 0;
        let output = path_parse::parse_with_reserve(input,
            |parts, additional| parts.try_reserve(additional).map_err(|_| ()),
            |text, additional| {
                assert!(text.is_empty());
                assert_eq!(additional, expected.len());
                text.try_reserve_exact(additional).map_err(|_| ())?;
                output_capacity = text.capacity();
                Ok(())
            },
        ).unwrap();
        assert_eq!(output, expected);
        assert_eq!(output.capacity(), output_capacity, "no growth after the output reservation");
        assert_eq!(Path::parse(input).unwrap().as_display(), expected);
    }
    let long = "component/".repeat(100);
    assert_eq!(Path::parse(&long).unwrap().as_display(), long.trim_end_matches('/'));
}

#[test]
fn path_parse_refuses_each_component_and_final_text_before_publication() {
    for refused in 1..=4 {
        let mut part_calls = 0;
        let mut text_calls = 0;
        let parsed = path_parse::parse_with_reserve("/one/two/three",
            |parts, additional| {
                part_calls += 1;
                assert_eq!(parts.len(), part_calls - 1);
                assert_eq!(additional, 1);
                if refused == part_calls { Err(()) }
                else { parts.try_reserve(additional).map_err(|_| ()) }
            },
            |text, additional| {
                text_calls += 1;
                assert!(text.is_empty());
                assert_eq!(additional, "one/two/three".len());
                assert_eq!(refused, 4);
                Err(())
            },
        );
        assert_eq!(parsed, Err(VfsError::AllocationRefused));
        assert_eq!(part_calls, refused.min(3));
        assert_eq!(text_calls, usize::from(refused == 4));
    }
}

#[test]
fn path_parse_empty_and_invalid_inputs_never_allocate_join_output() {
    for input in ["", "/", "//./."] {
        assert_eq!(path_parse::parse_with_reserve(input,
            |_, _| panic!("no real component"),
            |_, _| panic!("empty normalized path needs no buffer"),
        ), Ok(String::new()));
    }
    for input in ["/../", "../x", "a/../../"] {
        let result = path_parse::parse_with_reserve(input,
            |parts, additional| parts.try_reserve(additional).map_err(|_| ()),
            |_, _| panic!("invalid traversal must not build output"),
        );
        assert_eq!(result, Err(VfsError::InvalidPath));
        assert_eq!(Path::parse(input), Err(VfsError::InvalidPath));
    }
}

#[test]
fn root_fallback_keeps_invalid_paths_but_propagates_reservation_refusal() {
    let refused = path_parse::parse_with_reserve("/data", |_, _| Err(()),
        |_, _| panic!("component refusal stops before output"));
    assert_eq!(path_parse::root_on_invalid(refused,
        || panic!("a storage refusal must never become root")),
        Err(VfsError::AllocationRefused));
    assert_eq!(path_parse::root_on_invalid(Err(VfsError::InvalidPath), String::new),
        Ok(String::new()));
    for error in [VfsError::Io, VfsError::NotFound] {
        assert_eq!(path_parse::root_on_invalid(Err(error), String::new), Ok(String::new()));
    }
    let valid = path_parse::parse("/data");
    assert_eq!(path_parse::root_on_invalid(valid,
        || panic!("valid path must be preserved")), Ok(String::from("data")));
}

mod resolver {
    use super::path_parse;
    use aios_vfs::{FileSystem, FileType, Handle, OpenFlags, Path, SeekFrom, Stat, VfsError};
    use std::sync::{Arc, Mutex};

    include!(concat!(env!("OUT_DIR"), "/mount_resolve.rs"));

    struct ProbeFs {
        name: &'static str,
        stats: Arc<Mutex<Vec<(&'static str, String)>>>,
    }

    impl FileSystem for ProbeFs {
        fn stat(&mut self, path: &Path) -> Result<Stat, VfsError> {
            self.stats.lock().unwrap().push((self.name, path.as_display().into()));
            Ok(Stat { len: 0, file_type: FileType::Dir })
        }
        fn open(&mut self, _: &Path, _: OpenFlags) -> Result<Handle, VfsError> {
            panic!("resolution must not open a handle")
        }
        fn read(&mut self, _: Handle, _: &mut [u8]) -> Result<usize, VfsError> {
            panic!("resolution must not read")
        }
        fn write(&mut self, _: Handle, _: &[u8]) -> Result<usize, VfsError> {
            panic!("resolution must not write")
        }
        fn seek(&mut self, _: Handle, _: SeekFrom) -> Result<u64, VfsError> {
            panic!("resolution must not seek")
        }
        fn close(&mut self, _: Handle) -> Result<(), VfsError> {
            panic!("resolution must not close")
        }
        fn create_dir(&mut self, _: &Path) -> Result<(), VfsError> {
            panic!("resolution must not create a directory")
        }
        fn read_dir(&mut self, _: &Path) -> Result<Vec<aios_vfs::DirEntry>, VfsError> {
            panic!("resolution must not list")
        }
        fn remove(&mut self, _: &Path) -> Result<(), VfsError> {
            panic!("resolution must not remove")
        }
    }

    #[test]
    fn resolve_propagates_candidate_and_subpath_reservation_refusal_instead_of_root() {
        for refused_text in ["data", "/item"] {
            for refuse_components in [true, false] {
                let stats = Arc::new(Mutex::new(Vec::new()));
                let mut mounts = MountTable::new();
                mounts.mount(&Path::root(), Box::new(ProbeFs { name: "root", stats: stats.clone() })).unwrap();
                mounts.mount(&Path::parse("/data").unwrap(),
                    Box::new(ProbeFs { name: "data", stats: stats.clone() })).unwrap();
                let path = Path::parse("/data/item").unwrap();
                let mut refused = false;
                let result = mounts.resolve_with_parse(&path, |text| {
                    if text != refused_text {
                        return Path::parse(text);
                    }
                    assert!(!refused, "stop after the failed parse");
                    refused = true;
                    path_parse::parse_with_reserve(text,
                        |parts, additional| {
                            if refuse_components { Err(()) }
                            else { parts.try_reserve(additional).map_err(|_| ()) }
                        },
                        |_, _| Err(()),
                    ).map(|_| panic!("the injected reservation must refuse"))
                });
                match result {
                    Err(error) => assert_eq!(error, VfsError::AllocationRefused),
                    Ok(_) => panic!("a refused parse must never resolve as root"),
                }
                assert!(refused);
                assert!(stats.lock().unwrap().is_empty(), "no root or other filesystem probe after refusal");
                // The same public resolver still succeeds on retry, with the
                // original deepest-first lookup and no leaked handle/state.
                let resolved = mounts.resolve(&path).unwrap();
                assert_eq!(resolved.sub.as_display(), "item");
                drop(resolved);
                assert_eq!(*stats.lock().unwrap(), vec![("data", String::from("item"))]);
            }
        }
    }

    #[test]
    fn candidate_storage_refusal_precedes_probes_and_preserves_retry() {
        for fail_at in 1..=3 {
            let stats = Arc::new(Mutex::new(Vec::new()));
            let mut mounts = MountTable::new();
            for (point, name) in [("/", "root"), ("/data", "data"), ("/data/sub", "sub")] {
                mounts.mount(&Path::parse(point).unwrap(),
                    Box::new(ProbeFs { name, stats: stats.clone() })).unwrap();
            }
            let path = Path::parse("/data/sub/item").unwrap();
            let mut calls = 0;
            let result = mounts.resolve_with_storage(&path, Path::parse, |indices, additional| {
                calls += 1;
                assert_eq!(indices.len(), calls - 1);
                assert_eq!(additional, 1);
                if calls == fail_at { Err(VfsError::AllocationRefused) }
                else { indices.try_reserve(additional).map_err(|_| VfsError::AllocationRefused) }
            });
            match result {
                Err(error) => assert_eq!(error, VfsError::AllocationRefused),
                Ok(_) => panic!("candidate storage refusal must not resolve"),
            }
            assert_eq!(calls, fail_at, "no reservation after refusal");
            assert!(stats.lock().unwrap().is_empty(), "no stat or open before candidate storage succeeds");
            assert_eq!(mounts.mounts_len(), 3);
            let resolved = mounts.resolve(&path).unwrap();
            assert_eq!(resolved.sub.as_display(), "item");
            drop(resolved);
            assert_eq!(*stats.lock().unwrap(), vec![("sub", String::from("item"))]);
        }
    }

    #[test]
    fn candidate_indices_keep_stable_depth_order_without_growth_after_reserve() {
        let stats = Arc::new(Mutex::new(Vec::new()));
        let mut mounts = MountTable::new();
        for point in ["/a", "/", "/a/b", "/else", "/a/bc"] {
            mounts.mount(&Path::parse(point).unwrap(),
                Box::new(ProbeFs { name: "unused", stats: stats.clone() })).unwrap();
        }
        let path = Path::parse("/a/b/item").unwrap();
        let mut capacity_after_reserve = 0;
        let indices = mounts.candidates(&path, &mut Path::parse, &mut |indices, additional| {
            if !indices.is_empty() {
                assert_eq!(indices.capacity(), capacity_after_reserve, "push did not grow storage");
            }
            indices.try_reserve_exact(additional).map_err(|_| VfsError::AllocationRefused)?;
            capacity_after_reserve = indices.capacity();
            Ok(())
        }).unwrap();
        assert_eq!(indices, vec![2, 0, 1], "deepest first; /a/bc is not a prefix of /a/b/item");
        assert_eq!(indices.capacity(), capacity_after_reserve, "final push and sort do not grow storage");
        assert!(stats.lock().unwrap().is_empty());

        // Retain the legacy invalid-key fallback too. All normalized mount
        // prefixes here become root, so equal raw key lengths exercise ties.
        let order = mounts.candidates(&path, &mut |_| Err(VfsError::InvalidPath),
            &mut |indices, additional| indices.try_reserve(additional)
                .map_err(|_| VfsError::AllocationRefused)).unwrap();
        assert_eq!(order, vec![3, 4, 2, 0, 1], "equal lengths retain table index order");

        let empty = MountTable::new().candidates(&path, &mut Path::parse,
            &mut |_, _| panic!("no candidate requires no storage")).unwrap();
        assert!(empty.is_empty());
        let missing = MountTable::new().resolve(&path).err();
        assert_eq!(missing, Some(VfsError::NotFound));
    }

    struct StatPolicyFs {
        probe: ProbeFs,
        serves: bool,
    }

    impl FileSystem for StatPolicyFs {
        fn stat(&mut self, path: &Path) -> Result<Stat, VfsError> {
            let stat = self.probe.stat(path)?;
            if self.serves { Ok(stat) } else { Err(VfsError::NotFound) }
        }
        fn open(&mut self, path: &Path, flags: OpenFlags) -> Result<Handle, VfsError> {
            self.probe.open(path, flags)
        }
        fn read(&mut self, handle: Handle, buf: &mut [u8]) -> Result<usize, VfsError> {
            self.probe.read(handle, buf)
        }
        fn write(&mut self, handle: Handle, buf: &[u8]) -> Result<usize, VfsError> {
            self.probe.write(handle, buf)
        }
        fn seek(&mut self, handle: Handle, pos: SeekFrom) -> Result<u64, VfsError> {
            self.probe.seek(handle, pos)
        }
        fn close(&mut self, handle: Handle) -> Result<(), VfsError> {
            self.probe.close(handle)
        }
        fn create_dir(&mut self, path: &Path) -> Result<(), VfsError> {
            self.probe.create_dir(path)
        }
        fn read_dir(&mut self, path: &Path) -> Result<Vec<aios_vfs::DirEntry>, VfsError> {
            self.probe.read_dir(path)
        }
        fn remove(&mut self, path: &Path) -> Result<(), VfsError> {
            self.probe.remove(path)
        }
    }

    #[test]
    fn resolve_keeps_probe_fallback_order_and_deepest_create_route() {
        for first_serving in [Some(0), Some(1), Some(2), None] {
            let stats = Arc::new(Mutex::new(Vec::new()));
            let mut mounts = MountTable::new();
            // Deliberately mount shallow before deep: storage order is not
            // resolution order, and a root fallback must rebuild the full path.
            for (point, name, depth_order) in [("/", "root", 2), ("/a", "a", 1), ("/a/b", "b", 0)] {
                mounts.mount(&Path::parse(point).unwrap(), Box::new(StatPolicyFs {
                    probe: ProbeFs { name, stats: stats.clone() },
                    serves: first_serving == Some(depth_order),
                })).unwrap();
            }
            let expected_index = match first_serving { Some(1) => 1, Some(2) => 0, _ => 2 };
            let expected_route = mounts.mounts[expected_index].2.clone();
            let path = Path::parse("/a/b/item").unwrap();
            let resolved = mounts.resolve(&path).unwrap();
            let sub = match first_serving { Some(1) => "b/item", Some(2) => "a/b/item", _ => "item" };
            assert_eq!(resolved.sub.as_display(), sub);
            assert!(resolved.close_route == expected_route);
            drop(resolved);
            let all = vec![("b", String::from("item")), ("a", String::from("b/item")),
                ("root", String::from("a/b/item"))];
            let count = first_serving.map_or(3, |index| index + 1);
            assert_eq!(*stats.lock().unwrap(), all[..count]);
        }
    }

    #[test]
    fn root_subpath_storage_refusal_is_fallible_before_stat_and_can_retry() {
        for refuse_components in [true, false] {
            let stats = Arc::new(Mutex::new(Vec::new()));
            let mut mounts = MountTable::new();
            mounts.mount(&Path::root(), Box::new(ProbeFs { name: "root", stats: stats.clone() })).unwrap();
            let path = Path::parse("/a/item").unwrap();
            let mut refused = false;
            let result = mounts.resolve_with_parse(&path, |text| {
                if text != path.as_display() { return Path::parse(text); }
                assert!(!refused);
                refused = true;
                path_parse::parse_with_reserve(text,
                    |parts, additional| {
                        if refuse_components { Err(()) }
                        else { parts.try_reserve(additional).map_err(|_| ()) }
                    }, |_, _| Err(())
                ).map(|_| panic!("the real root subpath reservation must refuse"))
            });
            match result {
                Err(error) => assert_eq!(error, VfsError::AllocationRefused),
                Ok(_) => panic!("root subpath must not clone infallibly"),
            }
            assert!(refused);
            assert!(stats.lock().unwrap().is_empty());
            let resolved = mounts.resolve(&path).unwrap();
            assert_eq!(resolved.sub, path);
            drop(resolved);
            assert_eq!(*stats.lock().unwrap(), vec![("root", String::from("a/item"))]);
        }
        let stats = Arc::new(Mutex::new(Vec::new()));
        let mut mounts = MountTable::new();
        mounts.mount(&Path::root(), Box::new(ProbeFs { name: "root", stats: stats.clone() })).unwrap();
        let path = Path::root();
        let resolved = mounts.resolve(&path).unwrap();
        assert!(resolved.sub.is_root());
        drop(resolved);
        assert_eq!(*stats.lock().unwrap(), vec![("root", String::new())]);
    }

    struct MountFs {
        inner: aios_vfs::MemFs,
        drops: Arc<std::sync::atomic::AtomicUsize>,
        closes: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Drop for MountFs {
        fn drop(&mut self) { self.drops.fetch_add(1, std::sync::atomic::Ordering::SeqCst); }
    }

    impl FileSystem for MountFs {
        fn stat(&mut self, p: &Path) -> Result<Stat, VfsError> { self.inner.stat(p) }
        fn open(&mut self, p: &Path, f: OpenFlags) -> Result<Handle, VfsError> { self.inner.open(p, f) }
        fn read(&mut self, h: Handle, b: &mut [u8]) -> Result<usize, VfsError> { self.inner.read(h, b) }
        fn write(&mut self, h: Handle, b: &[u8]) -> Result<usize, VfsError> { self.inner.write(h, b) }
        fn seek(&mut self, h: Handle, p: SeekFrom) -> Result<u64, VfsError> { self.inner.seek(h, p) }
        fn close(&mut self, h: Handle) -> Result<(), VfsError> {
            self.closes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.close(h)
        }
        fn create_dir(&mut self, p: &Path) -> Result<(), VfsError> { self.inner.create_dir(p) }
        fn read_dir(&mut self, p: &Path) -> Result<Vec<aios_vfs::DirEntry>, VfsError> { self.inner.read_dir(p) }
        fn remove(&mut self, p: &Path) -> Result<(), VfsError> { self.inner.remove(p) }
    }

    fn mount_fs(
        len: usize,
        drops: &Arc<std::sync::atomic::AtomicUsize>,
        closes: &Arc<std::sync::atomic::AtomicUsize>,
    ) -> Box<dyn FileSystem> {
        let mut inner = aios_vfs::MemFs::new();
        let file = Path::parse("/file").unwrap();
        let handle = inner.open(&file, OpenFlags::CREATE).unwrap();
        inner.write(handle, &vec![b'x'; len]).unwrap();
        inner.close(handle).unwrap();
        Box::new(MountFs { inner, drops: drops.clone(), closes: closes.clone() })
    }

    #[test]
    fn mount_admission_refusals_preserve_previous_filesystem_and_close_route() {
        use std::cell::Cell;
        use std::sync::atomic::AtomicU64;
        for refused in 0..3 {
            let mut mounts = MountTable::new();
            let point = Path::parse("/data").unwrap();
            let file = Path::parse("/data/file").unwrap();
            let old_drops = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let old_closes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let new_drops = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let new_closes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            mounts.mount(&point, mount_fs(3, &old_drops, &old_closes)).unwrap();
            let (handle, route) = {
                let resolved = mounts.resolve(&file).unwrap();
                (resolved.fs.open(&resolved.sub, OpenFlags::READ).unwrap(), resolved.close_route)
            };
            let identity_calls = Cell::new(0);
            let slot_calls = Cell::new(0);
            let exhausted = AtomicU64::new(u64::MAX);
            let result = mounts.mount_with_admission(
                &point, mount_fs(11, &new_drops, &new_closes),
                |key, n| {
                    if refused == 0 { Err(VfsError::AllocationRefused) }
                    else { key.try_reserve_exact(n).map_err(|_| VfsError::AllocationRefused) }
                },
                |slots, n| {
                    slot_calls.set(slot_calls.get() + 1);
                    if refused == 1 { Err(VfsError::AllocationRefused) }
                    else { slots.try_reserve(n).map_err(|_| VfsError::AllocationRefused) }
                },
                || {
                    identity_calls.set(identity_calls.get() + 1);
                    CloseRoute::try_new_with_counter(&exhausted)
                },
            );
            assert_eq!(result, Err(VfsError::AllocationRefused));
            assert_eq!(slot_calls.get(), usize::from(refused > 0));
            assert_eq!(identity_calls.get(), usize::from(refused == 2));
            assert_eq!(mounts.mounts_len(), 1);
            assert_eq!(old_drops.load(std::sync::atomic::Ordering::SeqCst), 0);
            assert_eq!(new_drops.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert_eq!(old_closes.load(std::sync::atomic::Ordering::SeqCst), 0);
            assert_eq!(new_closes.load(std::sync::atomic::Ordering::SeqCst), 0);
            {
                let resolved = mounts.resolve(&file).unwrap();
                assert_eq!(resolved.close_route.0, route.0);
                assert_eq!(resolved.fs.stat(&resolved.sub).unwrap().len, 3);
            }
            assert_eq!(mounts.close_routed(&route.clone(), handle), Ok(()));
            assert_eq!(old_closes.load(std::sync::atomic::Ordering::SeqCst), 1);
            mounts.mount(&point, mount_fs(11, &new_drops, &new_closes)).unwrap();
            assert_eq!(mounts.mounts_len(), 1);
            assert_eq!(old_drops.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert_eq!(mounts.close_routed(&route, handle), Err(VfsError::NotFound));
            let resolved = mounts.resolve(&file).unwrap();
            assert_ne!(resolved.close_route.0, route.0);
            assert_eq!(resolved.fs.stat(&resolved.sub).unwrap().len, 11);
            assert_eq!(new_closes.load(std::sync::atomic::Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn mount_admission_checks_actual_key_and_slot_capacity_before_publication() {
        use std::cell::Cell;
        for missing_key_capacity in [true, false] {
            let mut mounts = MountTable::new();
            let drops = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let closes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let slot_calls = Cell::new(0);
            let result = mounts.mount_with_admission(
                &Path::parse("/data").unwrap(), mount_fs(3, &drops, &closes),
                |key, n| {
                    assert_eq!(key.capacity(), 0);
                    if missing_key_capacity { Ok(()) }
                    else { key.try_reserve_exact(n).map_err(|_| VfsError::AllocationRefused) }
                },
                |slots, _| {
                    slot_calls.set(slot_calls.get() + 1);
                    assert_eq!(slots.capacity(), 0);
                    Ok(())
                },
                || panic!("under-reservation must stop before identity admission"),
            );
            assert_eq!(result, Err(VfsError::AllocationRefused));
            assert_eq!(slot_calls.get(), usize::from(!missing_key_capacity));
            assert_eq!(mounts.mounts_len(), 0);
            assert_eq!(drops.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert_eq!(closes.load(std::sync::atomic::Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn close_route_counter_exhaustion_never_wraps_or_reuses_a_cloned_identity() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let counter = AtomicU64::new(u64::MAX - 1);
        let last = CloseRoute::try_new_with_counter(&counter).unwrap();
        let cloned = last.clone();
        assert_eq!(last.0, u64::MAX - 1);
        assert_eq!(cloned.0, last.0);
        for _ in 0..2 {
            assert!(matches!(CloseRoute::try_new_with_counter(&counter), Err(VfsError::AllocationRefused)));
            assert_eq!(counter.load(Ordering::Relaxed), u64::MAX);
            assert_eq!(cloned.0, u64::MAX - 1);
        }
    }

    #[test]
    fn close_routes_differ_across_replacement_unmount_and_fresh_tables() {
        // Exercise the public library API as well as the extracted resolver.
        let mut mounts = aios_vfs::MountTable::new();
        let point = Path::parse("/data").unwrap();
        mounts.mount(&point, Box::new(aios_vfs::MemFs::new())).unwrap();
        let first = mounts.resolve(&point).unwrap().close_route;
        assert!(first == first.clone());
        mounts.mount(&point, Box::new(aios_vfs::MemFs::new())).unwrap();
        let replacement = mounts.resolve(&point).unwrap().close_route;
        assert!(first != replacement);
        assert!(mounts.unmount(&point));
        mounts.mount(&point, Box::new(aios_vfs::MemFs::new())).unwrap();
        let remount = mounts.resolve(&point).unwrap().close_route;
        assert!(remount != first);
        assert!(remount != replacement);
        let mut fresh = aios_vfs::MountTable::new();
        fresh.mount(&point, Box::new(aios_vfs::MemFs::new())).unwrap();
        let other_table = fresh.resolve(&point).unwrap().close_route;
        assert!(other_table != first);
        assert!(other_table != replacement);
        assert!(other_table != remount);
        for stale in [&first, &replacement] {
            assert_eq!(mounts.close_routed(stale, Handle(1)), Err(VfsError::NotFound));
        }
        assert_eq!(fresh.close_routed(&remount, Handle(1)), Err(VfsError::NotFound));
    }
    mod preadmission {
        use super::*;
        include!("vfs_mount_preadmission_tests.rs");
    }
}
