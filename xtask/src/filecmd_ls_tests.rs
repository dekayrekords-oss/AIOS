//! The real listing code; only the file-operation boundary is scripted.
use aios_vfs::{DirEntry, FileType, VfsError};
use std::cell::RefCell;

include!(concat!(env!("OUT_DIR"), "/filecmd_ls.rs"));

struct Directory {
    mounted: bool,
    entries: Vec<DirEntry>,
    error: Option<VfsError>,
    calls: usize,
}

std::thread_local! {
    static DIRECTORY: RefCell<Directory> = RefCell::new(Directory {
        mounted: true, entries: Vec::new(), error: None, calls: 0,
    });
}

mod listing_io {
    use super::{DirEntry, VfsError, DIRECTORY};

    pub fn mount_installed() -> bool {
        DIRECTORY.with(|dir| dir.borrow().mounted)
    }

    pub fn list_dir(path: &[u8]) -> Result<Vec<DirEntry>, VfsError> {
        assert_eq!(path, b"/data");
        DIRECTORY.with(|dir| {
            let mut dir = dir.borrow_mut();
            dir.calls += 1;
            if let Some(error) = dir.error.take() {
                return Err(error);
            }
            Ok(core::mem::take(&mut dir.entries))
        })
    }
}

fn setup(entries: Vec<DirEntry>) {
    DIRECTORY.with(|dir| *dir.borrow_mut() = Directory {
        mounted: true, entries, error: None, calls: 0,
    });
}

fn sample_entries() -> Vec<DirEntry> {
    vec![
        DirEntry { name: "zeta".into(), file_type: FileType::File, len: 12 },
        DirEntry { name: "alpha".into(), file_type: FileType::Dir, len: 0 },
        DirEntry { name: "omega".into(), file_type: FileType::File, len: 34 },
    ]
}

#[test]
fn ls_reservation_refusal_names_each_stage_and_returns_no_partial_listing() {
    // 0 = vector, 1 = first name, 2 = second name, 3 = directory slash,
    // 4 = third name after two names were fully prepared.
    for refused_stage in 0..=4 {
        setup(sample_entries());
        let mut vector_calls = 0;
        let mut text_calls = 0;
        let result = ls_with_reserve("/data", |names, additional| {
            vector_calls += 1;
            assert_eq!(names.len(), 0);
            assert_eq!(additional, 3);
            if refused_stage == 0 {
                Err(())
            } else {
                names.try_reserve_exact(additional).map_err(|_| ())
            }
        }, |text, additional| {
            text_calls += 1;
            match text_calls {
                1 => { assert!(text.is_empty()); assert_eq!(additional, 4); }
                2 => { assert!(text.is_empty()); assert_eq!(additional, 5); }
                3 => { assert_eq!(text.as_str(), "alpha"); assert_eq!(additional, 1); }
                4 => { assert!(text.is_empty()); assert_eq!(additional, 5); }
                _ => panic!("no reservation after refusal"),
            }
            if text_calls == refused_stage {
                Err(())
            } else {
                text.try_reserve_exact(additional).map_err(|_| ())
            }
        });
        assert!(matches!(result, Err(FileCmdError::ListingBufferRefused)));
        assert_eq!(FileCmdError::ListingBufferRefused.describe(),
            "directory listing allocation was refused");
        assert_eq!(vector_calls, 1);
        assert_eq!(text_calls, refused_stage);
        DIRECTORY.with(|dir| {
            let dir = dir.borrow();
            assert_eq!(dir.calls, 1);
            assert!(dir.entries.is_empty(), "returned entries were owned by the real ls call");
        });
    }
}

#[test]
fn ls_preserves_order_cap_total_and_directory_slashes() {
    setup(sample_entries());
    let out = ls("/data").unwrap();
    assert_eq!(out.names, vec![String::from("zeta"), String::from("alpha/"), String::from("omega")]);
    assert_eq!(out.total, 3);
    assert!(!out.truncated());

    setup(Vec::new());
    let empty = ls_with_reserve("/data",
        |_, _| panic!("empty listing needs no vector reservation"),
        |_, _| panic!("empty listing needs no text reservation"),
    ).unwrap();
    assert!(empty.names.is_empty());
    assert_eq!(empty.total, 0);
    assert!(!empty.truncated());

    for total in [MAX_LS_ENTRIES, MAX_LS_ENTRIES + 1, MAX_LS_ENTRIES + 10] {
        let entries = (0..total).map(|i| DirEntry {
            name: format!("item-{}", total - i),
            file_type: if i % 2 == 0 { FileType::Dir } else { FileType::File },
            len: i as u64,
        }).collect();
        setup(entries);
        let out = ls("/data").unwrap();
        assert_eq!(out.total, total);
        assert_eq!(out.names.len(), MAX_LS_ENTRIES);
        assert_eq!(out.truncated(), total > MAX_LS_ENTRIES);
        for (i, name) in out.names.iter().enumerate() {
            let suffix = if i % 2 == 0 { "/" } else { "" };
            assert_eq!(name, &format!("item-{}{suffix}", total - i));
        }
    }
}

#[test]
fn ls_mount_and_directory_failures_keep_existing_error_mapping() {
    setup(Vec::new());
    DIRECTORY.with(|dir| dir.borrow_mut().mounted = false);
    assert!(matches!(ls("/data"), Err(FileCmdError::NoMount)));
    DIRECTORY.with(|dir| assert_eq!(dir.borrow().calls, 0));

    for (error, expected) in [
        (VfsError::InvalidPath, FileCmdError::BadPath),
        (VfsError::NotFound, FileCmdError::NotFound),
        (VfsError::NotDir, FileCmdError::NotADirectory),
        (VfsError::ReadOnly, FileCmdError::ReadOnlyMount),
        (VfsError::Unsupported, FileCmdError::QuotaExhausted),
        (VfsError::Io, FileCmdError::ReadFailed),
    ] {
        setup(Vec::new());
        DIRECTORY.with(|dir| dir.borrow_mut().error = Some(error));
        let result = ls_with_reserve("/data",
            |_, _| panic!("listing failure precedes vector reservation"),
            |_, _| panic!("listing failure precedes text reservation"),
        );
        assert!(matches!(result, Err(actual) if actual == expected));
        DIRECTORY.with(|dir| assert_eq!(dir.borrow().calls, 1));
    }
}

#[test]
fn ls_path_allocation_refusal_precedes_name_reservations_and_is_visible() {
    setup(Vec::new());
    DIRECTORY.with(|dir| dir.borrow_mut().error = Some(VfsError::AllocationRefused));
    let result = ls_with_reserve("/data",
        |_, _| panic!("path refusal precedes listing storage"),
        |_, _| panic!("path refusal precedes name copies"),
    );
    assert!(matches!(result, Err(FileCmdError::PathBufferRefused)));
    assert_eq!(FileCmdError::PathBufferRefused.describe(), "filesystem path allocation was refused");
    DIRECTORY.with(|dir| assert_eq!(dir.borrow().calls, 1));
}
