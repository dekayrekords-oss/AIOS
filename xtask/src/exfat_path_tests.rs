//! Exercise the real exFAT path traversal and output/name reservation paths.
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicUsize, Ordering};

use aios_exfat::format::{layout, write_volume, Layout};
use aios_exfat::ExFatFilesystem;
use aios_storage_block::{BlockDevice, BlockError, BlockInfo, SyncError};
use aios_vfs::{FileSystem, FileType, OpenFlags, Path, SeekFrom, VfsError};

type Map = Arc<Mutex<BTreeMap<u64, Vec<u8>>>>;
struct Dev {
    ss: u32,
    sectors: u64,
    map: Map,
    writes: Arc<AtomicUsize>,
}
impl BlockDevice for Dev {
    fn info(&self) -> BlockInfo {
        BlockInfo { sector_size: self.ss, sector_count: self.sectors }
    }
    fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), BlockError> {
        if out.len() != self.ss as usize { return Err(BlockError::InvalidArg); }
        if lba >= self.sectors { return Err(BlockError::OutOfBounds); }
        match self.map.lock().unwrap().get(&lba) {
            Some(bytes) => out.copy_from_slice(bytes),
            None => out.fill(0),
        }
        Ok(())
    }
    fn write_sector(&mut self, lba: u64, data: &[u8]) -> Result<(), BlockError> {
        if data.len() != self.ss as usize { return Err(BlockError::InvalidArg); }
        if lba >= self.sectors { return Err(BlockError::OutOfBounds); }
        self.map.lock().unwrap().insert(lba, data.to_vec());
        self.writes.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
    fn flush(&mut self) -> Result<(), SyncError> { Ok(()) }
}
fn device(map: &Map, l: &Layout, writes: &Arc<AtomicUsize>) -> Dev {
    Dev { ss: l.ss as u32, sectors: l.volume_length, map: map.clone(), writes: writes.clone() }
}
fn fixture(spc: u8) -> (ExFatFilesystem, Map, Arc<AtomicUsize>, Layout) {
    // One-sector clusters also need the minimum one-MiB volume.
    let clusters = if spc == 0 { 2048 } else { 256 };
    let l = layout(9, spc, clusters);
    assert!(l.volume_length >= (1u64 << 20) / l.ss);
    let map = Arc::new(Mutex::new(BTreeMap::new()));
    let writes = Arc::new(AtomicUsize::new(0));
    write_volume(&mut device(&map, &l, &writes), &l, 0x12345678).unwrap();
    let fs = ExFatFilesystem::open(Box::new(device(&map, &l, &writes))).unwrap();
    (fs, map, writes, l)
}
fn p(text: &str) -> Path { Path::parse(text).unwrap() }
fn save(fs: &mut ExFatFilesystem, text: &str, bytes: &[u8]) {
    let h = FileSystem::open(fs, &p(text), OpenFlags::CREATE).unwrap();
    assert_eq!(fs.write(h, bytes).unwrap(), bytes.len());
    fs.close(h).unwrap();
}
fn read(fs: &mut ExFatFilesystem, text: &str) -> Vec<u8> {
    let h = FileSystem::open(fs, &p(text), OpenFlags::READ).unwrap();
    let mut bytes = [0u8; 32];
    let n = fs.read(h, &mut bytes).unwrap();
    fs.close(h).unwrap();
    bytes[..n].to_vec()
}

#[test]
fn normalized_nested_resolution_keeps_root_final_type_and_parent_error_precedence() {
    for spc in [0, 3] {
        let (mut fs, _, _, _) = fixture(spc);
        assert_eq!(fs.stat(&p("/")).unwrap().file_type, FileType::Dir);
        assert!(fs.read_dir(&p("/")).unwrap().is_empty());
        assert_eq!(fs.open_with_name_reserve(&p("/"), OpenFlags::READ,
            |_, _| panic!("root has no final name")).unwrap_err(), VfsError::InvalidPath);
        fs.create_dir(&p("/Outer")).unwrap();
        fs.create_dir(&p("/Outer/Inner")).unwrap();
        save(&mut fs, "/Outer/Inner/File.txt", b"nested");
        for text in ["Outer/Inner/File.txt", "//outer//INNER/./File.txt/",
            "/Outer/Inner/../Inner/File.txt"] {
            assert_eq!(fs.stat(&p(text)).unwrap().len, 6);
            assert_eq!(read(&mut fs, text), b"nested");
        }
        assert_eq!(fs.read_dir(&p("/Outer/Inner/File.txt/")).unwrap_err(), VfsError::NotDir);
        assert_eq!(fs.stat(&p("/Outer/Inner/File.txt/child")).unwrap_err(), VfsError::NotDir);
        for (text, flags, expected) in [
            ("/Outer/Inner/", OpenFlags::READ, VfsError::IsDir),
            ("/Outer/Inner/", OpenFlags::CREATE, VfsError::AlreadyExists),
            ("/Outer/Missing", OpenFlags::READ, VfsError::NotFound),
            ("/Missing/child", OpenFlags::CREATE, VfsError::NotFound),
            ("/Outer/Inner/File.txt/child", OpenFlags::CREATE, VfsError::NotDir),
        ] {
            assert_eq!(fs.open_with_name_reserve(&p(text), flags,
                |_, _| panic!("lookup/type errors must precede handle ownership")).unwrap_err(), expected);
        }
        assert_eq!(fs.remove(&p("/")).unwrap_err(), VfsError::InvalidPath);
        assert_eq!(fs.remove(&p("/Outer/Inner/")).unwrap_err(), VfsError::IsDir);
    }
}

#[test]
fn open_name_refusal_prevents_truncate_create_and_handle_publication() {
    for spc in [0, 3] {
        for flags in [OpenFlags::READ, OpenFlags::TRUNCATE, OpenFlags::CREATE] {
            for under_reserve in [false, true] {
                let (mut fs, map, writes, l) = fixture(spc);
                fs.create_dir(&p("/Sub")).unwrap();
                save(&mut fs, "/Sub/Old.txt", b"old image"); // handle 1, now closed
                let target = if flags == OpenFlags::CREATE { p("/Sub/New.txt") } else { p("/Sub/Old.txt") };
                let before = map.lock().unwrap().clone();
                writes.store(0, Ordering::Relaxed);
                let mut calls = 0;
                assert_eq!(fs.open_with_name_reserve(&target, flags, |name, additional| {
                    calls += 1;
                    assert!(name.is_empty());
                    assert_eq!(additional, 7); // Old.txt and New.txt are both seven bytes
                    if under_reserve { Ok(()) } else { Err(()) }
                }).unwrap_err(), VfsError::AllocationRefused);
                assert_eq!(calls, 1);
                assert_eq!(writes.load(Ordering::Relaxed), 0);
                assert_eq!(*map.lock().unwrap(), before);
                let h = FileSystem::open(&mut fs, &p("/Sub/Old.txt"), OpenFlags::READ).unwrap();
                assert_eq!(h.0, 2, "refusal must not consume a handle ID");
                assert_eq!(fs.seek(h, SeekFrom::Current(0)).unwrap(), 0);
                let mut bytes = [0u8; 9];
                assert_eq!(fs.read(h, &mut bytes).unwrap(), 9);
                assert_eq!(&bytes, b"old image");
                fs.close(h).unwrap();
                assert_eq!(fs.stat(&p("/Sub/New.txt")).unwrap_err(), VfsError::NotFound);
                let mut remount = ExFatFilesystem::open(Box::new(device(&map, &l, &writes))).unwrap();
                assert_eq!(read(&mut remount, "/Sub/Old.txt"), b"old image");
                // The same operation retries normally after refusal.
                let h = FileSystem::open(&mut fs, &target, flags).unwrap();
                fs.close(h).unwrap();
                if flags.truncate || flags.create {
                    assert_eq!(fs.stat(&target).unwrap().len, 0);
                }
            }
        }
    }
}

#[test]
fn directory_output_reserves_once_and_preserves_order_names_types_and_capacity() {
    for spc in [0, 3] {
        let (mut fs, _, _, _) = fixture(spc);
        save(&mut fs, "/B.txt", b"bbb");
        fs.create_dir(&p("/Sub")).unwrap();
        save(&mut fs, "/Empty", b"");
        save(&mut fs, "/caf\u{e9}.txt", b"coffee");
        let mut calls = 0;
        let mut storage = None;
        let entries = fs.read_dir_with_reserve(&p("/"), |out, additional| {
            calls += 1;
            assert!(out.is_empty());
            assert_eq!(additional, 4);
            out.try_reserve_exact(additional).map_err(|_| ())?;
            storage = Some((out.as_ptr(), out.capacity()));
            Ok(())
        }).unwrap();
        assert_eq!(calls, 1);
        assert_eq!(storage, Some((entries.as_ptr(), entries.capacity())));
        let names: Vec<_> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, vec!["B.txt", "Sub", "Empty", "caf\u{e9}.txt"]);
        assert_eq!(entries.iter().map(|entry| entry.len).collect::<Vec<_>>(), vec![3, 0, 0, 6]);
        assert_eq!(entries.iter().map(|entry| entry.file_type).collect::<Vec<_>>(),
            vec![FileType::File, FileType::Dir, FileType::File, FileType::File]);
        let empty = fs.read_dir_with_reserve(&p("/Sub/"), |_, _| panic!("empty listing needs no reserve")).unwrap();
        assert!(empty.is_empty());
        assert_eq!(empty.capacity(), 0);
    }
}

#[test]
fn directory_output_refusal_returns_no_partial_listing_or_device_mutation() {
    for spc in [0, 3] {
        let (mut fs, map, writes, _) = fixture(spc);
        for name in ["/A", "/B", "/C"] { save(&mut fs, name, b"abc"); }
        let before = map.lock().unwrap().clone();
        writes.store(0, Ordering::Relaxed);
        for under_reserve in [false, true] {
            let mut calls = 0;
            assert_eq!(fs.read_dir_with_reserve(&p("/"), |out, n| {
                calls += 1;
                assert!(out.is_empty());
                assert_eq!(n, 3);
                if under_reserve { Ok(()) } else { Err(()) }
            }).unwrap_err(), VfsError::AllocationRefused);
            assert_eq!(calls, 1);
            assert_eq!(*map.lock().unwrap(), before);
            assert_eq!(writes.load(Ordering::Relaxed), 0);
        }
        let names: Vec<_> = fs.read_dir(&p("/")).unwrap().into_iter().map(|entry| entry.name).collect();
        assert_eq!(names, vec!["A", "B", "C"]);
        for name in ["/A", "/B", "/C"] { assert_eq!(read(&mut fs, name), b"abc"); }
    }
}

#[test]
fn rename_borrowed_subtree_comparison_preserves_length_case_and_error_order() {
    for spc in [0, 3] {
        let (mut fs, map, _, l) = fixture(spc);
        fs.create_dir(&p("/Src")).unwrap();
        fs.create_dir(&p("/Src/Sub")).unwrap();
        fs.create_dir(&p("/Src2")).unwrap();
        fs.create_dir(&p("/Blocked")).unwrap();
        save(&mut fs, "/Src/Sub/Child.txt", b"child");
        save(&mut fs, "/File.txt", b"old");
        let before = map.lock().unwrap().clone();
        assert_eq!(fs.rename(&p("/SRC/"), &p("/src/Sub/../Sub/New/")).unwrap_err(), VfsError::InvalidInput);
        assert_eq!(*map.lock().unwrap(), before);
        // Case-only no-op wins before both subtree and live-handle checks.
        fs.rename(&p("/SRC"), &p("/sRc/")).unwrap();
        assert_eq!(*map.lock().unwrap(), before);
        let h = FileSystem::open(&mut fs, &p("/File.txt"), OpenFlags::READ).unwrap();
        assert_eq!(fs.rename(&p("/File.txt"), &p("/Blocked")).unwrap_err(), VfsError::Busy);
        fs.rename(&p("/File.txt"), &p("/FILE.TXT")).unwrap();
        fs.close(h).unwrap();
        assert_eq!(fs.rename(&p("/File.txt"), &p("/Blocked")).unwrap_err(), VfsError::IsDir);
        assert_eq!(fs.rename(&p("/"), &p("/Missing")).unwrap_err(), VfsError::InvalidPath);
        assert_eq!(*map.lock().unwrap(), before);
        // Shared spelling prefix is not a component prefix.
        fs.rename(&p("/Src"), &p("/Src2/Moved")).unwrap();
        assert_eq!(read(&mut fs, "/Src2/Moved/Sub/Child.txt"), b"child");
        // A shorter destination must not be treated as a subtree either.
        fs.rename(&p("/Src2/Moved/Sub"), &p("/Short")).unwrap();
        assert_eq!(read(&mut fs, "/Short/Child.txt"), b"child");
        fs.rename(&p("/Short/Child.txt"), &p("/File.txt")).unwrap();
        let mut remount = ExFatFilesystem::open(Box::new(device(&map, &l, &Arc::new(AtomicUsize::new(0))))).unwrap();
        assert_eq!(read(&mut remount, "/File.txt"), b"child");
        assert_eq!(remount.stat(&p("/Short/Child.txt")).unwrap_err(), VfsError::NotFound);
    }
}


#[test]
fn nested_directory_growth_publishes_lengths_through_borrowed_parents() {
    for spc in [0, 3] {
        let (mut fs, map, writes, l) = fixture(spc);
        fs.create_dir(&p("/Outer")).unwrap();
        // Put Inner's original entry across a sector boundary. Publishing
        // its later growth must append-then-remove in Outer, not tear it.
        let padding = ((l.cluster_bytes - 32) / 96) as usize;
        for i in 0..padding { save(&mut fs, &format!("/Outer/P{i:03}"), b""); }
        fs.create_dir(&p("/Outer/Inner")).unwrap();
        let mut disk = aios_exfat::ExFatVol::open(Box::new(device(&map, &l, &writes))).unwrap();
        let outer = disk.lookup(l.root_cluster, false, None, "Outer").unwrap().unwrap();
        let (off, set, _) = disk.dir_find_set(outer.first_cluster, outer.no_chain,
            Some(outer.data_len), "Inner").unwrap();
        assert_ne!(off as u64 / l.ss, (off as u64 + set.len() as u64 - 1) / l.ss);
        let children = (l.cluster_bytes / 96) as usize + 2;
        for i in 0..children { save(&mut fs, &format!("/Outer/Inner/F{i:03}"), b"ok"); }
        // Inspect the published stream lengths before a repair-capable
        // filesystem remount could conceal an unpublished growth.
        let mut disk = aios_exfat::ExFatVol::open(Box::new(device(&map, &l, &writes))).unwrap();
        let outer = disk.lookup(l.root_cluster, false, None, "Outer").unwrap().unwrap();
        assert!(outer.data_len > l.cluster_bytes);
        let inner = disk.lookup(outer.first_cluster, outer.no_chain,
            Some(outer.data_len), "Inner").unwrap().unwrap();
        assert!(inner.data_len > l.cluster_bytes);
        assert_eq!(inner.valid_len, inner.data_len);
        assert_eq!(inner.data_len % l.cluster_bytes, 0);
        assert!(disk.lookup(inner.first_cluster, inner.no_chain, Some(inner.data_len),
            &format!("F{:03}", children - 1)).unwrap().is_some());
        let entries = fs.read_dir(&p("/Outer/Inner")).unwrap();
        assert_eq!(entries.len(), children);
        for (i, entry) in entries.iter().enumerate() { assert_eq!(entry.name, format!("F{i:03}")); }
        let mut remount = ExFatFilesystem::open(Box::new(device(&map, &l, &writes))).unwrap();
        for i in 0..children {
            assert_eq!(read(&mut remount, &format!("/Outer/Inner/F{i:03}")), b"ok");
        }
        remount.create_dir(&p("/Outer/Inner/Child")).unwrap();
        assert!(remount.read_dir(&p("/Outer/Inner/Child")).unwrap().is_empty());
    }
}

#[test]
fn directory_cluster_reserve_refusal_keeps_bitmap_fat_entries_and_handle_ids() {
    for spc in [0, 3] {
        let (mut fs, map, writes, l) = fixture(spc);
        fs.create_dir(&p("/Parent")).unwrap();
        save(&mut fs, "/Keep", b"keep"); // handle 1
        let h = FileSystem::open(&mut fs, &p("/Keep"), OpenFlags::READ).unwrap();
        assert_eq!(h.0, 2);
        fs.seek(h, SeekFrom::Start(2)).unwrap();
        for target in ["/New", "/Parent/New"] {
            let path = p(target);
            for under_reserve in [false, true] {
                let before = map.lock().unwrap().clone();
                writes.store(0, Ordering::Relaxed);
                let mut calls = 0;
                assert_eq!(fs.create_dir_with_cluster_reserve(&path, |data, additional| {
                    calls += 1;
                    assert!(data.is_empty());
                    assert_eq!(additional, l.cluster_bytes as usize);
                    if under_reserve { Ok(()) } else { Err(()) }
                }).unwrap_err(), VfsError::AllocationRefused);
                assert_eq!(calls, 1);
                assert_eq!(writes.load(Ordering::Relaxed), 0);
                // Full device equality includes every bitmap, FAT and
                // directory sector, not just the visible name listing.
                assert_eq!(*map.lock().unwrap(), before);
                assert_eq!(fs.stat(&path).unwrap_err(), VfsError::NotFound);
                assert_eq!(fs.seek(h, SeekFrom::Current(0)).unwrap(), 2);
                let mut bytes = [0u8; 2];
                assert_eq!(fs.read(h, &mut bytes).unwrap(), 2);
                assert_eq!(&bytes, b"ep");
                fs.seek(h, SeekFrom::Start(2)).unwrap();
            }
        }
        let next = FileSystem::open(&mut fs, &p("/Keep"), OpenFlags::READ).unwrap();
        assert_eq!(next.0, 3);
        fs.close(next).unwrap();
        fs.close(h).unwrap();
        fs.create_dir(&p("/Parent/New")).unwrap();
        let mut remount = ExFatFilesystem::open(Box::new(device(&map, &l, &writes))).unwrap();
        assert!(remount.read_dir(&p("/Parent/New")).unwrap().is_empty());
        assert_eq!(read(&mut remount, "/Keep"), b"keep");
    }
}

#[test]
fn directory_cluster_preflight_keeps_error_order_and_publishes_zeroed_cluster() {
    for spc in [0, 3] {
        let (mut fs, map, writes, l) = fixture(spc);
        fs.create_dir(&p("/Parent")).unwrap();
        save(&mut fs, "/File", b"file");
        for (text, error) in [("/", VfsError::InvalidPath), ("/Missing/New", VfsError::NotFound),
            ("/File/New", VfsError::NotDir), ("/File", VfsError::AlreadyExists),
            ("/Parent", VfsError::AlreadyExists)] {
            let before = map.lock().unwrap().clone();
            assert_eq!(fs.create_dir_with_cluster_reserve(&p(text), |_, _|
                panic!("lookup/type errors precede buffer ownership")).unwrap_err(), error);
            assert_eq!(*map.lock().unwrap(), before);
        }
        let mut calls = 0;
        fs.create_dir_with_cluster_reserve(&p("/Parent/New"), |data, additional| {
            calls += 1;
            assert!(data.is_empty());
            assert_eq!(additional, l.cluster_bytes as usize);
            data.try_reserve_exact(additional).map_err(|_| ())
        }).unwrap();
        assert_eq!(calls, 1);
        let mut disk = aios_exfat::ExFatVol::open(Box::new(device(&map, &l, &writes))).unwrap();
        let parent = disk.lookup(l.root_cluster, false, None, "Parent").unwrap().unwrap();
        let child = disk.lookup(parent.first_cluster, parent.no_chain, Some(parent.data_len),
            "New").unwrap().unwrap();
        assert!(child.is_dir);
        assert!(!child.no_chain);
        assert_eq!((child.data_len, child.valid_len), (l.cluster_bytes, l.cluster_bytes));
        for sector in l.cluster_lba(child.first_cluster)..l.cluster_lba(child.first_cluster) + l.spc {
            assert!(map.lock().unwrap().get(&sector).unwrap().iter().all(|byte| *byte == 0));
        }
        assert!(fs.read_dir(&p("/Parent/New")).unwrap().is_empty());
    }
}

struct RefusePublishWrites {
    inner: Dev,
    refuse: Arc<std::sync::atomic::AtomicBool>,
    attempts: Arc<AtomicUsize>,
}
impl BlockDevice for RefusePublishWrites {
    fn info(&self) -> BlockInfo { self.inner.info() }
    fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), BlockError> {
        self.inner.read_sector(lba, out)
    }
    fn write_sector(&mut self, lba: u64, bytes: &[u8]) -> Result<(), BlockError> {
        self.attempts.fetch_add(1, Ordering::Relaxed);
        if self.refuse.load(Ordering::Relaxed) { return Err(BlockError::WriteError); }
        self.inner.write_sector(lba, bytes)
    }
    fn flush(&mut self) -> Result<(), SyncError> { self.inner.flush() }
}

#[test]
fn overwrite_refusal_keeps_file_and_handle_then_retries_straddling_commit() {
    for spc in [0, 3] {
        for grows in [false, true] {
            let (mut seed, map, writes, l) = fixture(spc);
            save(&mut seed, "/Seed", b"old content");
            seed.create_dir(&p("/Sub")).unwrap();
            for i in 0..5 { save(&mut seed, &format!("/Sub/P{i}"), b""); }
            // Rename a closed file to place its existing stream entry at
            // offset 480. Its next COW must take the straddling commit arm.
            seed.rename(&p("/Seed"), &p("/Sub/Target")).unwrap();
            let mut disk = aios_exfat::ExFatVol::open(Box::new(device(&map, &l, &writes))).unwrap();
            let dir = disk.lookup(l.root_cluster, false, None, "Sub").unwrap().unwrap();
            let (off, set, _) = disk.dir_find_set(dir.first_cluster, dir.no_chain,
                Some(dir.data_len), "Target").unwrap();
            assert_eq!(off, 480);
            assert_ne!(off as u64 / l.ss, (off as u64 + set.len() as u64 - 1) / l.ss);
            let refuse = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let attempts = Arc::new(AtomicUsize::new(0));
            let mut fs = ExFatFilesystem::open(Box::new(RefusePublishWrites {
                inner: device(&map, &l, &writes), refuse: refuse.clone(), attempts: attempts.clone(),
            })).unwrap();
            let path = p("/Sub/Target");
            let h = FileSystem::open(&mut fs, &path, OpenFlags::READ_WRITE).unwrap();
            let payload = if grows { vec![b'N'; l.cluster_bytes as usize + 17] } else { b"NEW".to_vec() };
            let before = map.lock().unwrap().clone();
            attempts.store(0, Ordering::Relaxed);
            refuse.store(true, Ordering::Relaxed);
            assert_eq!(fs.write(h, &payload).unwrap_err(), VfsError::Io);
            assert!(attempts.load(Ordering::Relaxed) > 0);
            assert_eq!(*map.lock().unwrap(), before);
            assert_eq!(fs.seek(h, SeekFrom::Current(0)).unwrap(), 0);
            assert_eq!(fs.stat(&path).unwrap().len, 11);
            let mut old = [0u8; 11];
            assert_eq!(fs.read(h, &mut old).unwrap(), 11);
            assert_eq!(&old, b"old content");
            fs.seek(h, SeekFrom::Start(0)).unwrap();
            refuse.store(false, Ordering::Relaxed);
            assert_eq!(fs.write(h, &payload).unwrap(), payload.len());
            assert_eq!(fs.seek(h, SeekFrom::Current(0)).unwrap(), payload.len() as u64);
            let expected = if grows { payload } else { b"NEW content".to_vec() };
            fs.seek(h, SeekFrom::Start(0)).unwrap();
            let mut actual = vec![0u8; expected.len()];
            assert_eq!(fs.read(h, &mut actual).unwrap(), expected.len());
            assert_eq!(actual, expected);
            fs.close(h).unwrap();
            let mut remount = ExFatFilesystem::open(Box::new(device(&map, &l, &writes))).unwrap();
            let h = FileSystem::open(&mut remount, &path, OpenFlags::READ).unwrap();
            let mut actual = vec![0u8; expected.len()];
            assert_eq!(remount.read(h, &mut actual).unwrap(), expected.len());
            assert_eq!(actual, expected);
            remount.close(h).unwrap();
        }
    }
}

#[test]
fn handle_slot_refusal_preserves_existing_and_uncreated_files() {
    for flags in [OpenFlags::READ, OpenFlags::TRUNCATE, OpenFlags::CREATE] {
        let (mut setup, map, writes, l) = fixture(3);
        save(&mut setup, "/OLD.TXT", b"old bytes");
        drop(setup);
        // A fresh mount starts with an empty, unallocated handle table.
        let mut fs = ExFatFilesystem::open(Box::new(device(&map, &l, &writes))).unwrap();
        let target = if flags == OpenFlags::CREATE { p("/NEW.TXT") } else { p("/OLD.TXT") };
        let before = map.lock().unwrap().clone();
        writes.store(0, Ordering::Relaxed);
        let mut calls = 0;
        assert_eq!(fs.open_with_handle_reserve(&target, flags, || {
            calls += 1;
            Err(())
        }).unwrap_err(), VfsError::AllocationRefused);
        assert_eq!(calls, 1);
        assert_eq!(writes.load(Ordering::Relaxed), 0);
        assert_eq!(*map.lock().unwrap(), before);
        assert_eq!(fs.stat(&p("/NEW.TXT")).unwrap_err(), VfsError::NotFound);
        let h = FileSystem::open(&mut fs, &p("/OLD.TXT"), OpenFlags::READ).unwrap();
        assert_eq!(h.0, 1);
        let mut data = [0; 9];
        assert_eq!(fs.read(h, &mut data).unwrap(), 9);
        assert_eq!(&data, b"old bytes");
        let h2 = FileSystem::open(&mut fs, &p("/OLD.TXT"), OpenFlags::READ).unwrap();
        assert_eq!(h2.0, 2);
        fs.close(h).unwrap();
        let mut again = [0; 9];
        assert_eq!(fs.read(h2, &mut again).unwrap(), 9);
        assert_eq!(&again, b"old bytes");
        fs.close(h2).unwrap();
        let h = FileSystem::open(&mut fs, &target, flags).unwrap();
        fs.close(h).unwrap();
        let mut check = ExFatFilesystem::open(Box::new(device(&map, &l, &writes))).unwrap();
        if flags == OpenFlags::READ { assert_eq!(read(&mut check, "/OLD.TXT"), b"old bytes"); }
        if flags == OpenFlags::TRUNCATE { assert!(read(&mut check, "/OLD.TXT").is_empty()); }
        if flags == OpenFlags::CREATE { assert!(read(&mut check, "/NEW.TXT").is_empty()); }
    }
}
