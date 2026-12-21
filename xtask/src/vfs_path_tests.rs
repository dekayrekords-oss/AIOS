//! Real path storage and the tier's real parse-error policy.
use aios_vfs::{Path, VfsError};

#[path = "../../storage/vfs/src/path_parse.rs"]
mod path_parse;

mod tier_path {
    use aios_vfs::{Path, VfsError};
    include!(concat!(env!("OUT_DIR"), "/tier_path.rs"));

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
}
