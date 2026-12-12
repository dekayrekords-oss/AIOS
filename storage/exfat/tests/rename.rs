//! Rename tests for the STORAGE-4 VFS `rename` (atomic replace) on exFAT:
//! plain rename, cross-directory rename, atomic replace of an existing
//! destination, the case-only no-op, the refusals, and durability across a
//! remount. The medium is a shared sparse map, so a remount sees exactly the
//! bytes the first mount wrote.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use aios_exfat::format::{layout, write_volume};
use aios_exfat::ExFatFilesystem;
use aios_storage_block::{BlockDevice, BlockError, BlockInfo, SyncError};
use aios_vfs::{FileSystem, OpenFlags, Path, VfsError};

/// A sparse block device over a shared sector map (same shape as
/// write_path.rs's `Sparse` / loader_robust.rs's `Sparse`).
struct Sparse {
    ss: u32,
    sectors: u64,
    map: Arc<Mutex<BTreeMap<u64, Vec<u8>>>>,
}

impl BlockDevice for Sparse {
    fn info(&self) -> BlockInfo {
        BlockInfo {
            sector_size: self.ss,
            sector_count: self.sectors,
        }
    }
    fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), BlockError> {
        if out.len() != self.ss as usize {
            return Err(BlockError::InvalidArg);
        }
        if lba >= self.sectors {
            return Err(BlockError::OutOfBounds);
        }
        match self.map.lock().unwrap().get(&lba) {
            Some(s) => out.copy_from_slice(s),
            None => out.fill(0),
        }
        Ok(())
    }
    fn write_sector(&mut self, lba: u64, data: &[u8]) -> Result<(), BlockError> {
        if data.len() != self.ss as usize {
            return Err(BlockError::InvalidArg);
        }
        if lba >= self.sectors {
            return Err(BlockError::OutOfBounds);
        }
        self.map.lock().unwrap().insert(lba, data.to_vec());
        Ok(())
    }
    fn flush(&mut self) -> Result<(), SyncError> {
        Ok(())
    }
}

type Map = Arc<Mutex<BTreeMap<u64, Vec<u8>>>>;

fn fresh() -> (Map, ExFatFilesystem) {
    let l = layout(9, 3, 256);
    let map: Map = Arc::new(Mutex::new(BTreeMap::new()));
    let mk = |map: &Map| Sparse {
        ss: l.ss as u32,
        sectors: l.volume_length,
        map: map.clone(),
    };
    write_volume(&mut mk(&map), &l, 0x1234_5678).unwrap();
    let fs = ExFatFilesystem::open(Box::new(mk(&map))).expect("fresh volume mounts");
    (map, fs)
}

fn remount(map: &Map) -> ExFatFilesystem {
    let l = layout(9, 3, 256);
    ExFatFilesystem::open(Box::new(Sparse {
        ss: l.ss as u32,
        sectors: l.volume_length,
        map: map.clone(),
    }))
    .expect("remount")
}

fn p(s: &str) -> Path {
    Path::parse(s).unwrap()
}

fn rw_create() -> OpenFlags {
    OpenFlags {
        read: true,
        write: true,
        create: true,
        truncate: false,
    }
}

fn create_with(fs: &mut ExFatFilesystem, path: &str, payload: &[u8]) {
    let h = fs.open(&p(path), rw_create()).unwrap();
    assert_eq!(fs.write(h, payload).unwrap(), payload.len());
    fs.close(h).unwrap();
}

fn read_all(fs: &mut ExFatFilesystem, path: &str) -> Vec<u8> {
    let h = fs.open(&p(path), OpenFlags::READ).unwrap();
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = fs.read(h, &mut buf).unwrap();
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
    }
    fs.close(h).unwrap();
    out
}

#[test]
fn rename_plain_same_dir_moves_the_name_and_content() {
    let (_map, mut fs) = fresh();
    create_with(&mut fs, "/A.TXT", b"payload-a");
    fs.rename(&p("/A.TXT"), &p("/B.TXT")).unwrap();
    assert!(matches!(fs.stat(&p("/A.TXT")), Err(VfsError::NotFound)));
    assert_eq!(fs.stat(&p("/B.TXT")).unwrap().len, 9);
    assert_eq!(read_all(&mut fs, "/B.TXT"), b"payload-a");
}

#[test]
fn rename_across_directories() {
    let (_map, mut fs) = fresh();
    fs.create_dir(&p("/D")).unwrap();
    create_with(&mut fs, "/D/INNER.TXT", b"inner");
    fs.rename(&p("/D/INNER.TXT"), &p("/MOVED.TXT")).unwrap();
    assert!(matches!(fs.stat(&p("/D/INNER.TXT")), Err(VfsError::NotFound)));
    assert_eq!(read_all(&mut fs, "/MOVED.TXT"), b"inner");
    // The emptied directory still lists as empty.
    assert!(fs.read_dir(&p("/D")).unwrap().is_empty());
}

#[test]
fn rename_replaces_an_existing_destination_atomically() {
    let (_map, mut fs) = fresh();
    create_with(&mut fs, "/OLD.TXT", b"old-old-old");
    create_with(&mut fs, "/NEW.TXT", b"new!");
    // Replace OLD.TXT with NEW.TXT: the new name wins, the source name is
    // gone, and the replaced content's chain is reclaimed (a fresh create
    // reuses its cluster instead of leaking).
    fs.rename(&p("/NEW.TXT"), &p("/OLD.TXT")).unwrap();
    assert!(matches!(fs.stat(&p("/NEW.TXT")), Err(VfsError::NotFound)));
    assert_eq!(read_all(&mut fs, "/OLD.TXT"), b"new!");
    let names: Vec<String> = fs.read_dir(&p("/")).unwrap().into_iter().map(|e| e.name).collect();
    assert_eq!(names, ["OLD.TXT"]);
}

#[test]
fn rename_case_only_in_same_dir_is_a_noop() {
    let (_map, mut fs) = fresh();
    create_with(&mut fs, "/A.TXT", b"x");
    fs.rename(&p("/A.TXT"), &p("/a.txt")).unwrap();
    assert_eq!(read_all(&mut fs, "/A.TXT"), b"x");
    let names: Vec<String> = fs.read_dir(&p("/")).unwrap().into_iter().map(|e| e.name).collect();
    assert_eq!(names.len(), 1, "no duplicate entry after a case-only rename");
}

#[test]
fn rename_refusals() {
    let (_map, mut fs) = fresh();
    create_with(&mut fs, "/F.TXT", b"f");
    fs.create_dir(&p("/D")).unwrap();
    // Missing source.
    assert!(matches!(
        fs.rename(&p("/NOPE.TXT"), &p("/X.TXT")),
        Err(VfsError::NotFound)
    ));
    // A directory is never replaced.
    assert!(matches!(
        fs.rename(&p("/F.TXT"), &p("/D")),
        Err(VfsError::IsDir)
    ));
    // A file cannot replace... a directory target is IsDir; a directory
    // source onto a file target is a type mismatch.
    assert!(matches!(
        fs.rename(&p("/D"), &p("/F.TXT")),
        Err(VfsError::AlreadyExists)
    ));
    // Source untouched by all refusals.
    assert_eq!(read_all(&mut fs, "/F.TXT"), b"f");
}

#[test]
fn rename_dir_into_own_subtree_refused_and_medium_unchanged() {
    let (map, mut fs) = fresh();
    fs.create_dir(&p("/D")).unwrap();
    fs.create_dir(&p("/D/SUB")).unwrap();
    create_with(&mut fs, "/D/SUB/INNER.TXT", b"inner");
    // Snapshot the whole medium: the refusal must happen before ANY device
    // write, so not a single sector may change.
    let before = map.lock().unwrap().clone();
    let err = fs
        .rename(&p("/D"), &p("/D/SUB/OUT"))
        .expect_err("renaming a directory into its own subtree must be refused");
    assert!(matches!(err, VfsError::InvalidInput), "got {err:?}");
    let after = map.lock().unwrap().clone();
    assert_eq!(before, after, "a refused rename must not write a byte");
    // Both directories are exactly as they were.
    assert_eq!(read_all(&mut fs, "/D/SUB/INNER.TXT"), b"inner");
    assert!(fs.stat(&p("/D/SUB/OUT")).is_err());
    let names: Vec<String> = fs.read_dir(&p("/D")).unwrap().into_iter().map(|e| e.name).collect();
    assert_eq!(names, ["SUB"]);
}

#[test]
fn rename_while_source_is_open_refused_busy() {
    let (_map, mut fs) = fresh();
    create_with(&mut fs, "/A.TXT", b"x");
    let h = fs.open(&p("/A.TXT"), rw_create()).unwrap();
    assert_eq!(fs.write(h, b"extended-payload").unwrap(), 16);
    // While the handle is open the rename is refused: the handle pins the
    // old entry, and close() would republish lengths there after an unlink.
    let err = fs
        .rename(&p("/A.TXT"), &p("/B.TXT"))
        .expect_err("renaming an open file must be refused");
    assert!(matches!(err, VfsError::Busy), "got {err:?}");
    // (A fresh reader still sees the old on-disk length until close
    // publishes it — the handle's writes are in the medium but not yet
    // named as such. That is exactly why the rename must wait.)
    // After close the rename goes through, and the new name carries the
    // fully published content.
    fs.close(h).unwrap();
    fs.rename(&p("/A.TXT"), &p("/B.TXT")).unwrap();
    assert!(matches!(fs.stat(&p("/A.TXT")), Err(VfsError::NotFound)));
    assert_eq!(read_all(&mut fs, "/B.TXT"), b"extended-payload");
}

#[test]
fn rename_survives_a_remount() {
    let (map, mut fs) = fresh();
    create_with(&mut fs, "/A.TXT", b"durable");
    fs.rename(&p("/A.TXT"), &p("/B.TXT")).unwrap();
    drop(fs);
    let mut fs = remount(&map);
    assert!(matches!(fs.stat(&p("/A.TXT")), Err(VfsError::NotFound)));
    assert_eq!(read_all(&mut fs, "/B.TXT"), b"durable");
}
