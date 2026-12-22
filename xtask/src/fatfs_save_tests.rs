//! Save metadata and directory growth against the real FAT volume and admission helpers.
use aios_fatfs::{encode_83, make_entry, FatFilesystem, FatVol, FAT_EOC};
use aios_storage_block::{BlockDevice, BlockError, BlockInfo, SyncError};
use aios_vfs::{FileSystem, OpenFlags, Path, VfsError};
use std::cell::Cell;
use std::sync::{Arc, Mutex};

#[path = "../../storage/fatfs/src/save_alloc.rs"]
mod save_alloc;

const SECTOR: usize = 512;
const DATA_START: usize = 3;

#[derive(Clone, Copy)]
enum Refuse {
    Link(usize),
    Blank,
    Entry,
}

struct State {
    bytes: Vec<u8>,
    writes: Vec<u64>,
    refuse: Option<Refuse>,
    refused: usize,
}

struct Disk(Arc<Mutex<State>>);

impl BlockDevice for Disk {
    fn info(&self) -> BlockInfo {
        BlockInfo { sector_size: SECTOR as u32, sector_count: (self.0.lock().unwrap().bytes.len() / SECTOR) as u64 }
    }

    fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), BlockError> {
        if out.len() != SECTOR { return Err(BlockError::InvalidArg); }
        let state = self.0.lock().unwrap();
        let start = usize::try_from(lba).ok().and_then(|lba| lba.checked_mul(SECTOR))
            .ok_or(BlockError::OutOfBounds)?;
        let source = state.bytes.get(start..start + SECTOR).ok_or(BlockError::OutOfBounds)?;
        out.copy_from_slice(source);
        Ok(())
    }

    fn write_sector(&mut self, lba: u64, data: &[u8]) -> Result<(), BlockError> {
        if data.len() != SECTOR { return Err(BlockError::InvalidArg); }
        let mut state = self.0.lock().unwrap();
        state.writes.push(lba);
        let spc = usize::from(state.bytes[13]);
        let new_lba = (DATA_START + spc) as u64; // First free cluster, 3.
        let fail = match state.refuse {
            Some(Refuse::Link(copy)) => lba == (1 + copy) as u64
                && u32::from_le_bytes(data[8..12].try_into().unwrap()) == 3,
            Some(Refuse::Blank) => lba == new_lba && data.iter().all(|byte| *byte == 0),
            Some(Refuse::Entry) => lba == new_lba && data[0] == b'N',
            None => false,
        };
        if fail {
            state.refuse = None; // Permit the real unlink/free rollback.
            state.refused += 1;
            return Err(BlockError::WriteError);
        }
        let start = usize::try_from(lba).ok().and_then(|lba| lba.checked_mul(SECTOR))
            .ok_or(BlockError::OutOfBounds)?;
        state.bytes.get_mut(start..start + SECTOR).ok_or(BlockError::OutOfBounds)?
            .copy_from_slice(data);
        Ok(())
    }

    fn flush(&mut self) -> Result<(), SyncError> { Ok(()) }
}

fn image(spc: u8) -> Arc<Mutex<State>> {
    // Two FAT copies and 64 data clusters. No FSInfo sector is declared.
    let total = DATA_START + 64 * usize::from(spc);
    let mut bytes = vec![0; total * SECTOR];
    bytes[11..13].copy_from_slice(&(SECTOR as u16).to_le_bytes());
    bytes[13] = spc;
    bytes[14..16].copy_from_slice(&1u16.to_le_bytes());
    bytes[16] = 2;
    bytes[32..36].copy_from_slice(&(total as u32).to_le_bytes());
    bytes[36..40].copy_from_slice(&1u32.to_le_bytes());
    bytes[44..48].copy_from_slice(&2u32.to_le_bytes());
    bytes[510..512].copy_from_slice(&[0x55, 0xaa]);
    for copy in 0..2 {
        for (cluster, value) in [0x0fff_fff8u32, FAT_EOC, FAT_EOC].into_iter().enumerate() {
            let offset = (1 + copy) * SECTOR + cluster * 4;
            bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
    }
    Arc::new(Mutex::new(State { bytes, writes: Vec::new(), refuse: None, refused: 0 }))
}

fn vol(disk: &Arc<Mutex<State>>) -> FatVol {
    FatVol::open(Box::new(Disk(disk.clone()))).unwrap()
}

fn fat(disk: &Arc<Mutex<State>>, copy: usize, cluster: usize) -> u32 {
    let state = disk.lock().unwrap();
    let offset = (1 + copy) * SECTOR + cluster * 4;
    u32::from_le_bytes(state.bytes[offset..offset + 4].try_into().unwrap()) & 0x0fff_ffff
}

fn set_fat(disk: &Arc<Mutex<State>>, cluster: usize, value: u32) {
    let mut state = disk.lock().unwrap();
    for copy in 0..2 {
        let offset = (1 + copy) * SECTOR + cluster * 4;
        state.bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
}

fn cluster_bytes(disk: &Arc<Mutex<State>>, cluster: usize) -> Vec<u8> {
    let state = disk.lock().unwrap();
    let bytes = usize::from(state.bytes[13]) * SECTOR;
    let offset = DATA_START * SECTOR + (cluster - 2) * bytes;
    state.bytes[offset..offset + bytes].to_vec()
}

fn put_entry(disk: &Arc<Mutex<State>>, cluster: usize, slot: usize, entry: &[u8; 32]) {
    let mut state = disk.lock().unwrap();
    let bytes = usize::from(state.bytes[13]) * SECTOR;
    let offset = DATA_START * SECTOR + (cluster - 2) * bytes + slot * 32;
    state.bytes[offset..offset + 32].copy_from_slice(entry);
}

fn full_directory(spc: u8) -> Arc<Mutex<State>> {
    let disk = image(spc);
    for slot in 0..usize::from(spc) * 16 {
        let name = encode_83(&format!("F{slot:05}.TXT")).unwrap();
        put_entry(&disk, 2, slot, &make_entry(&name, 0x20, 0, 0));
    }
    // Unallocated storage is deliberately dirty: an unzeroed link is detectable.
    let mut state = disk.lock().unwrap();
    let start = (DATA_START + usize::from(spc)) * SECTOR;
    state.bytes[start..start + usize::from(spc) * SECTOR].fill(0xa5);
    drop(state);
    disk
}

#[test]
fn save_chunks_publish_each_size_and_truncate_reopen_clears_it() {
    let disk = image(2);
    let mut fs = FatFilesystem::open(Box::new(Disk(disk))).unwrap();
    let path = Path::parse("/SAVE.TXT").unwrap();
    let handle = fs.open(&path, OpenFlags::CREATE).unwrap();
    for chunk in 1..=3 {
        assert_eq!(fs.write(handle, &[b'x'; SECTOR]).unwrap(), SECTOR);
        assert_eq!(fs.stat(&path).unwrap().len, (chunk * SECTOR) as u64);
    }
    fs.close(handle).unwrap();
    let handle = fs.open(&path, OpenFlags::READ).unwrap();
    let mut data = [0; SECTOR * 3];
    assert_eq!(fs.read(handle, &mut data).unwrap(), data.len());
    assert!(data.iter().all(|byte| *byte == b'x'));
    fs.close(handle).unwrap();
    let handle = fs.open(&path, OpenFlags::TRUNCATE).unwrap();
    assert_eq!(fs.stat(&path).unwrap().len, 0);
    fs.close(handle).unwrap();
}

#[test]
fn size_walk_preserves_depth_first_choice_cycles_and_missing_target_error() {
    let disk = image(2);
    for cluster in [3, 4, 5] { set_fat(&disk, cluster, FAT_EOC); }
    put_entry(&disk, 2, 0, &make_entry(&encode_83("A").unwrap(), 0x10, 3, 0));
    put_entry(&disk, 2, 1, &make_entry(&encode_83("B").unwrap(), 0x10, 4, 0));
    for (directory, size) in [(3, 11), (4, 22)] {
        put_entry(&disk, directory, 0, &make_entry(b"PARENT     ", 0x10, 2, 0));
        put_entry(&disk, directory, 1, &make_entry(&encode_83("SAVE.TXT").unwrap(), 0x20, 5, size));
    }
    let mut volume = vol(&disk);
    volume.set_file_size(5, 1536).unwrap();
    assert_eq!(volume.find_in_dir(3, &encode_83("SAVE.TXT").unwrap()).unwrap().2, 11);
    assert_eq!(volume.find_in_dir(4, &encode_83("SAVE.TXT").unwrap()).unwrap().2, 1536);
    let before = disk.lock().unwrap().bytes.clone();
    assert_eq!(volume.set_file_size(6, 99), Err(VfsError::Io));
    assert_eq!(volume.set_file_size(0, 99), Ok(()));
    assert_eq!(disk.lock().unwrap().bytes, before);
}

#[test]
fn save_walk_refuses_each_growth_and_keeps_lifo_and_visited_rules() {
    for fail_at in 1..=4 {
        let calls = Cell::new(0);
        let result = (|| {
            let mut walk = save_alloc::Walk::new(2, |data: &mut Vec<u32>, additional| {
                calls.set(calls.get() + 1);
                assert_eq!(additional, 1);
                assert_eq!(data.len(), data.capacity(), "refuse only a real capacity growth");
                if calls.get() == fail_at { return Err(VfsError::AllocationRefused); }
                data.try_reserve_exact(additional).map_err(|_| VfsError::AllocationRefused)
            })?;
            assert_eq!(walk.next()?, Some(2));
            walk.queue(3)?;
            walk.queue(4)?;
            walk.next()
        })();
        assert_eq!(result, Err(VfsError::AllocationRefused));
        assert_eq!(calls.get(), fail_at, "stop at the refused reservation");
    }
    let mut walk = save_alloc::Walk::new(2, save_alloc::reserve_walk).unwrap();
    assert_eq!(walk.next().unwrap(), Some(2));
    walk.queue(3).unwrap();
    walk.queue(4).unwrap();
    assert_eq!(walk.next().unwrap(), Some(4));
    walk.queue(2).unwrap();
    assert_eq!(walk.next().unwrap(), Some(3));
    assert_eq!(walk.next().unwrap(), None, "visited root is not repeated");
    assert_eq!(save_alloc::reserve_walk(&mut Vec::new(), usize::MAX), Err(VfsError::AllocationRefused));
}

#[test]
fn directory_growth_preserves_entries_and_zeroes_dirty_new_space() {
    for spc in [1, 2, 8] {
        let disk = full_directory(spc);
        let old_root = cluster_bytes(&disk, 2);
        let entry = make_entry(&encode_83("NEW.TXT").unwrap(), 0x20, 0, 0);
        let mut volume = vol(&disk);
        assert_eq!(volume.append_dir_entry(2, &entry).unwrap(), usize::from(spc) * 16);
        assert_eq!(volume.chain_len(2).unwrap(), 2);
        assert_eq!(cluster_bytes(&disk, 2), old_root);
        let extension = cluster_bytes(&disk, 3);
        assert_eq!(&extension[..32], &entry);
        assert!(extension[32..].iter().all(|byte| *byte == 0));
        for copy in 0..2 {
            assert_eq!(fat(&disk, copy, 2), 3);
            assert_eq!(fat(&disk, copy, 3), FAT_EOC);
        }
        assert!(volume.find_in_dir(2, &encode_83("NEW.TXT").unwrap()).is_ok());
    }
}

#[test]
fn directory_buffer_refusal_writes_nothing_and_can_retry() {
    let disk = full_directory(2);
    let before = disk.lock().unwrap().bytes.clone();
    let entry = make_entry(&encode_83("NEW.TXT").unwrap(), 0x20, 0, 0);
    let mut volume = vol(&disk);
    let result = save_alloc::grow_directory_with_reserve(&mut volume, 2, 2, 32, &entry, |data, bytes| {
        assert!(data.is_empty());
        assert_eq!(bytes, 1024);
        Err(VfsError::AllocationRefused)
    });
    assert_eq!(result, Err(VfsError::AllocationRefused));
    assert!(disk.lock().unwrap().writes.is_empty());
    assert_eq!(disk.lock().unwrap().bytes, before, "no allocation, link, or unzeroed extension");
    assert_eq!(volume.chain_len(2).unwrap(), 1);
    assert_eq!(save_alloc::grow_directory(&mut volume, 2, 2, 32, &entry).unwrap(), 32);
}

#[test]
fn directory_io_refusals_keep_unlink_before_free_rollback() {
    for refuse in [Refuse::Link(0), Refuse::Link(1), Refuse::Blank, Refuse::Entry] {
        let disk = full_directory(2);
        let old_root = cluster_bytes(&disk, 2);
        let entry = make_entry(&encode_83("NEW.TXT").unwrap(), 0x20, 0, 0);
        let mut volume = vol(&disk);
        let free_before = volume.free_clusters().unwrap();
        disk.lock().unwrap().refuse = Some(refuse);
        assert_eq!(volume.append_dir_entry(2, &entry), Err(VfsError::Io));
        assert_eq!(disk.lock().unwrap().refused, 1, "the intended real write must fail");
        assert_eq!(cluster_bytes(&disk, 2), old_root);
        assert_eq!(volume.chain_len(2).unwrap(), 1);
        for copy in 0..2 {
            assert_eq!(fat(&disk, copy, 2), FAT_EOC);
            assert_eq!(fat(&disk, copy, 3), 0);
        }
        assert_eq!(volume.free_clusters().unwrap(), free_before);
        assert!(volume.find_in_dir(2, &encode_83("NEW.TXT").unwrap()).is_err());
    }
}

#[test]
fn handle_slot_refusal_precedes_create_and_truncate() {
    for flags in [OpenFlags::READ, OpenFlags::TRUNCATE, OpenFlags::CREATE] {
        let disk = image(1);
        set_fat(&disk, 3, FAT_EOC);
        let old = make_entry(&encode_83("OLD.TXT").unwrap(), 0x20, 3, 4);
        put_entry(&disk, 2, 0, &old);
        {
            let mut state = disk.lock().unwrap();
            let data = (DATA_START + 1) * SECTOR;
            state.bytes[data..data + 4].copy_from_slice(b"old!");
            state.writes.clear();
        }
        let mut fs = FatFilesystem::open(Box::new(Disk(disk.clone()))).unwrap();
        let target = Path::parse(if flags == OpenFlags::CREATE { "/NEW.TXT" } else { "/OLD.TXT" }).unwrap();
        let before = disk.lock().unwrap().bytes.clone();
        let mut calls = 0;
        assert_eq!(fs.open_with_handle_reserve(&target, flags, || {
            calls += 1;
            Err(())
        }).unwrap_err(), VfsError::AllocationRefused);
        assert_eq!(calls, 1);
        assert_eq!(disk.lock().unwrap().bytes, before);
        assert!(disk.lock().unwrap().writes.is_empty());
        assert_eq!(fs.stat(&Path::parse("/NEW.TXT").unwrap()).unwrap_err(), VfsError::NotFound);
        let h = FileSystem::open(&mut fs, &Path::parse("/OLD.TXT").unwrap(), OpenFlags::READ).unwrap();
        assert_eq!(h.0, 1);
        let mut data = [0; 4];
        assert_eq!(fs.read(h, &mut data).unwrap(), 4);
        assert_eq!(&data, b"old!");
        let h2 = FileSystem::open(&mut fs, &Path::parse("/OLD.TXT").unwrap(), OpenFlags::READ).unwrap();
        assert_eq!(h2.0, 2);
        fs.close(h).unwrap();
        let mut again = [0; 4];
        assert_eq!(fs.read(h2, &mut again).unwrap(), 4);
        assert_eq!(&again, b"old!");
        fs.close(h2).unwrap();
        let h = FileSystem::open(&mut fs, &target, flags).unwrap();
        fs.close(h).unwrap();
        let mut check = FatFilesystem::open(Box::new(Disk(disk.clone()))).unwrap();
        let target_stat = check.stat(&target).unwrap();
        if flags == OpenFlags::READ { assert_eq!(target_stat.len, 4); }
        if flags == OpenFlags::TRUNCATE || flags == OpenFlags::CREATE { assert_eq!(target_stat.len, 0); }
    }
}

#[test]
fn mkdir_buffer_refusal_precedes_cluster_allocation_and_retry_succeeds() {
    for under_reserve in [false, true] {
        let disk = image(2);
        let mut fs = FatFilesystem::open(Box::new(Disk(disk.clone()))).unwrap();
        let target = Path::parse("/NEWDIR").unwrap();
        let before = disk.lock().unwrap().bytes.clone();
        let mut calls = 0;
        assert_eq!(fs.create_dir_with_buffer_reserve(&target, |buffer, bytes| {
            calls += 1;
            assert!(buffer.is_empty());
            assert_eq!(bytes, 2 * SECTOR);
            if under_reserve { Ok(()) } else { Err(()) }
        }), Err(VfsError::AllocationRefused));
        assert_eq!(calls, 1);
        assert_eq!(disk.lock().unwrap().bytes, before);
        assert!(disk.lock().unwrap().writes.is_empty());
        assert_eq!(fat(&disk, 0, 3), 0);
        assert_eq!(fat(&disk, 1, 3), 0);
        assert_eq!(fs.stat(&target).unwrap_err(), VfsError::NotFound);

        fs.create_dir(&target).unwrap();
        assert_ne!(fat(&disk, 0, 3), 0);
        assert_eq!(fat(&disk, 0, 3), fat(&disk, 1, 3));
        let new_dir = cluster_bytes(&disk, 3);
        assert_eq!(new_dir[0], b'.');
        assert_eq!(&new_dir[32..34], b"..");
        assert_eq!(new_dir[64], 0);
        let mut remounted = FatFilesystem::open(Box::new(Disk(disk.clone()))).unwrap();
        assert!(remounted.stat(&target).is_ok());
    }
}
