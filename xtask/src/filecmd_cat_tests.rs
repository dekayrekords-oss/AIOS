//! The production cat code, compiled against scripted file I/O.
use aios_vfs::VfsError;
use std::cell::RefCell;

include!(concat!(env!("OUT_DIR"), "/filecmd_cat.rs"));

struct FakeFile {
    mounted: bool,
    data: Vec<u8>,
    position: usize,
    opens: usize,
    reads: usize,
    closes: usize,
    active: bool,
    close_confirmed: bool,
    open_error: Option<VfsError>,
    read_error_on: Option<usize>,
    read_error: VfsError,
}

impl FakeFile {
    fn new(data: Vec<u8>) -> Self {
        Self {
            mounted: true, data, position: 0, opens: 0, reads: 0, closes: 0,
            active: false, close_confirmed: true, open_error: None, read_error_on: None,
            read_error: VfsError::Io,
        }
    }
}

std::thread_local! {
    static FILE: RefCell<FakeFile> = RefCell::new(FakeFile::new(Vec::new()));
}

mod fileio {
    use super::{VfsError, FILE};

    pub fn mount_installed() -> bool {
        FILE.with(|file| file.borrow().mounted)
    }

    pub fn open_for_read(path: &[u8]) -> Result<u64, VfsError> {
        assert_eq!(path, b"/data/example");
        FILE.with(|file| {
            let mut file = file.borrow_mut();
            assert!(!file.active);
            file.opens += 1;
            if let Some(error) = file.open_error.take() {
                return Err(error);
            }
            file.active = true;
            Ok(7)
        })
    }

    pub fn read(slot: u64, into: &mut [u8]) -> Result<usize, VfsError> {
        assert_eq!(slot, 7);
        FILE.with(|file| {
            let mut file = file.borrow_mut();
            assert!(file.active, "read only while the file is open");
            file.reads += 1;
            if file.read_error_on == Some(file.reads) {
                return Err(file.read_error);
            }
            let n = into.len().min(file.data.len() - file.position);
            into[..n].copy_from_slice(&file.data[file.position..file.position + n]);
            file.position += n;
            Ok(n)
        })
    }

    pub fn close(slot: u64) -> bool {
        assert_eq!(slot, 7);
        FILE.with(|file| {
            let mut file = file.borrow_mut();
            assert!(file.active, "exactly one close after a successful open");
            assert_eq!(file.closes, 0);
            file.closes += 1;
            file.active = false;
            file.close_confirmed
        })
    }
}

#[test]
fn cat_reservation_refusal_closes_once_and_names_the_error() {
    for refused_call in [1, 3] {
        for close_confirmed in [true, false] {
            FILE.with(|file| {
                let mut fake = FakeFile::new(vec![b'x'; CHUNK * 4]);
                fake.close_confirmed = close_confirmed;
                *file.borrow_mut() = fake;
            });
            let mut reservations = 0;
            let result = cat_with_reserve("/data/example", |bytes, additional| {
                reservations += 1;
                assert_eq!(bytes.len(), (reservations - 1) * CHUNK);
                assert_eq!(additional, CHUNK);
                if reservations == refused_call {
                    Err(())
                } else {
                    bytes.try_reserve(additional).map_err(|_| ())
                }
            });
            assert!(matches!(result, Err(FileCmdError::ReadBufferRefused)));
            assert_eq!(FileCmdError::ReadBufferRefused.describe(),
                "cat result buffer allocation was refused");
            assert_eq!(reservations, refused_call);
            FILE.with(|file| {
                let file = file.borrow();
                assert_eq!((file.opens, file.reads, file.closes), (1, refused_call, 1));
                assert!(!file.active);
            });
        }
    }
}

#[test]
fn cat_preserves_empty_exact_cap_and_truncation_results() {
    for size in [0, 1, CHUNK - 1, CHUNK, MAX_CAT_BYTES, MAX_CAT_BYTES + 1, MAX_CAT_BYTES + CHUNK * 2] {
        for close_confirmed in [true, false] {
            let expected: Vec<_> = (0..size).map(|i| (i % 251) as u8).collect();
            FILE.with(|file| {
                let mut fake = FakeFile::new(expected.clone());
                fake.close_confirmed = close_confirmed;
                *file.borrow_mut() = fake;
            });
            let out = cat("/data/example").unwrap();
            assert_eq!(out.bytes.as_slice(), &expected[..size.min(MAX_CAT_BYTES)]);
            assert_eq!(out.truncated, size > MAX_CAT_BYTES);
            assert_eq!(out.close_confirmed, close_confirmed);
            FILE.with(|file| {
                let file = file.borrow();
                assert_eq!((file.opens, file.closes), (1, 1));
                assert!(!file.active);
                assert!(file.position <= MAX_CAT_BYTES + CHUNK);
            });
        }
    }
}

#[test]
fn cat_mount_open_and_read_failures_preserve_cleanup() {
    FILE.with(|file| {
        let mut fake = FakeFile::new(Vec::new());
        fake.mounted = false;
        *file.borrow_mut() = fake;
    });
    assert!(matches!(cat("/data/example"), Err(FileCmdError::NoMount)));
    FILE.with(|file| {
        let file = file.borrow();
        assert_eq!((file.opens, file.reads, file.closes), (0, 0, 0));
    });

    FILE.with(|file| {
        let mut fake = FakeFile::new(Vec::new());
        fake.open_error = Some(VfsError::NotFound);
        *file.borrow_mut() = fake;
    });
    assert!(matches!(cat("/data/example"), Err(FileCmdError::NotFound)));
    FILE.with(|file| {
        let file = file.borrow();
        assert_eq!((file.opens, file.reads, file.closes), (1, 0, 0));
    });

    FILE.with(|file| {
        let mut fake = FakeFile::new(vec![b'x'; CHUNK * 2]);
        fake.read_error_on = Some(2);
        *file.borrow_mut() = fake;
    });
    assert!(matches!(cat("/data/example"), Err(FileCmdError::ReadFailed)));
    FILE.with(|file| {
        let file = file.borrow();
        assert_eq!((file.opens, file.reads, file.closes), (1, 2, 1));
        assert!(!file.active);
    });
}

#[test]
fn cat_path_allocation_refusal_keeps_its_name_and_closes_only_live_handles() {
    FILE.with(|file| {
        let mut fake = FakeFile::new(Vec::new());
        fake.open_error = Some(VfsError::AllocationRefused);
        *file.borrow_mut() = fake;
    });
    assert!(matches!(cat("/data/example"), Err(FileCmdError::PathBufferRefused)));
    FILE.with(|file| {
        let file = file.borrow();
        assert_eq!((file.opens, file.reads, file.closes), (1, 0, 0));
        assert!(!file.active);
    });
    for close_confirmed in [true, false] {
        FILE.with(|file| {
            let mut fake = FakeFile::new(vec![b'x'; CHUNK * 2]);
            fake.read_error_on = Some(2);
            fake.read_error = VfsError::AllocationRefused;
            fake.close_confirmed = close_confirmed;
            *file.borrow_mut() = fake;
        });
        assert!(matches!(cat("/data/example"), Err(FileCmdError::PathBufferRefused)));
        FILE.with(|file| {
            let file = file.borrow();
            assert_eq!((file.opens, file.reads, file.closes), (1, 2, 1));
            assert!(!file.active);
        });
    }
}

#[test]
fn path_allocation_errors_remain_distinct_from_bad_paths_and_disk_errors() {
    for mapped in [
        map_open_error(VfsError::AllocationRefused),
        map_create_error(VfsError::AllocationRefused),
        map_remove_error(VfsError::AllocationRefused),
        map_io_error(VfsError::AllocationRefused, FileCmdError::ReadFailed),
        map_io_error(VfsError::AllocationRefused, FileCmdError::WriteFailed),
    ] {
        assert_eq!(mapped, FileCmdError::PathBufferRefused);
        assert_eq!(mapped.describe(), "filesystem path allocation was refused");
    }
    assert_eq!(map_open_error(VfsError::InvalidPath), FileCmdError::BadPath);
    assert_eq!(map_create_error(VfsError::NoSpace), FileCmdError::VolumeFull);
    assert_eq!(map_remove_error(VfsError::Io), FileCmdError::RemoveRefused);
    for error in [VfsError::Io, VfsError::InvalidPath, VfsError::NotFound] {
        assert_eq!(map_io_error(error, FileCmdError::ReadFailed), FileCmdError::ReadFailed);
        assert_eq!(map_io_error(error, FileCmdError::WriteFailed), FileCmdError::WriteFailed);
    }
}
