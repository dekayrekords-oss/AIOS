//! Real path storage and the tier's real parse-error policy.
use aios_vfs::{Path, VfsError};

#[path = "../../storage/vfs/src/path_parse.rs"]
mod path_parse;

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
                mounts.mount(&Path::root(), Box::new(ProbeFs { name: "root", stats: stats.clone() }));
                mounts.mount(&Path::parse("/data").unwrap(),
                    Box::new(ProbeFs { name: "data", stats: stats.clone() }));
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
                    Box::new(ProbeFs { name, stats: stats.clone() }));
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
                Box::new(ProbeFs { name: "unused", stats: stats.clone() }));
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
                }));
            }
            let expected_index = match first_serving { Some(1) => 1, Some(2) => 0, _ => 2 };
            let expected_route = mounts.mounts[expected_index].2.0.clone();
            let path = Path::parse("/a/b/item").unwrap();
            let resolved = mounts.resolve(&path).unwrap();
            let sub = match first_serving { Some(1) => "b/item", Some(2) => "a/b/item", _ => "item" };
            assert_eq!(resolved.sub.as_display(), sub);
            assert!(Arc::ptr_eq(&resolved.close_route.0, &expected_route));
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
            mounts.mount(&Path::root(), Box::new(ProbeFs { name: "root", stats: stats.clone() }));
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
        mounts.mount(&Path::root(), Box::new(ProbeFs { name: "root", stats: stats.clone() }));
        let path = Path::root();
        let resolved = mounts.resolve(&path).unwrap();
        assert!(resolved.sub.is_root());
        drop(resolved);
        assert_eq!(*stats.lock().unwrap(), vec![("root", String::new())]);
    }
}
