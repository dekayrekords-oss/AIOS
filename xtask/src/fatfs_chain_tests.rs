//! Real FAT chain walks: whole-chain refusal before directory reads or writes.
use aios_fatfs::{encode_83, make_entry, FatFilesystem, FatVol, FAT_BAD, FAT_EOC};
use aios_storage_block::{BlockDevice, BlockError, BlockInfo, SyncError};
use aios_vfs::{FileSystem, Path, VfsError};
use std::sync::{Arc, Mutex};

const SECTOR: usize = 512;

struct State {
    bytes: Vec<u8>,
    reads: Vec<u64>,
    writes: Vec<u64>,
    fat_sectors: usize,
    data_start: usize,
    spc: usize,
}

struct Disk(Arc<Mutex<State>>);

impl BlockDevice for Disk {
    fn info(&self) -> BlockInfo {
        BlockInfo { sector_size: SECTOR as u32, sector_count: (self.0.lock().unwrap().bytes.len() / SECTOR) as u64 }
    }
    fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), BlockError> {
        if out.len() != SECTOR { return Err(BlockError::InvalidArg); }
        let mut state = self.0.lock().unwrap();
        state.reads.push(lba);
        let start = usize::try_from(lba).ok().and_then(|lba| lba.checked_mul(SECTOR))
            .ok_or(BlockError::OutOfBounds)?;
        out.copy_from_slice(state.bytes.get(start..start + SECTOR).ok_or(BlockError::OutOfBounds)?);
        Ok(())
    }
    fn write_sector(&mut self, lba: u64, data: &[u8]) -> Result<(), BlockError> {
        if data.len() != SECTOR { return Err(BlockError::InvalidArg); }
        let mut state = self.0.lock().unwrap();
        state.writes.push(lba);
        let start = usize::try_from(lba).ok().and_then(|lba| lba.checked_mul(SECTOR))
            .ok_or(BlockError::OutOfBounds)?;
        state.bytes.get_mut(start..start + SECTOR).ok_or(BlockError::OutOfBounds)?.copy_from_slice(data);
        Ok(())
    }
    fn flush(&mut self) -> Result<(), SyncError> { Ok(()) }
}

fn image(clusters: usize, spc: usize) -> Arc<Mutex<State>> {
    let fat_sectors = ((clusters + 2) * 4).div_ceil(SECTOR);
    let data_start = 1 + 2 * fat_sectors;
    let total = data_start + clusters * spc;
    let mut bytes = vec![0; total * SECTOR];
    bytes[11..13].copy_from_slice(&(SECTOR as u16).to_le_bytes());
    bytes[13] = spc as u8;
    bytes[14..16].copy_from_slice(&1u16.to_le_bytes());
    bytes[16] = 2;
    bytes[32..36].copy_from_slice(&(total as u32).to_le_bytes());
    bytes[36..40].copy_from_slice(&(fat_sectors as u32).to_le_bytes());
    bytes[44..48].copy_from_slice(&2u32.to_le_bytes());
    bytes[510..512].copy_from_slice(&[0x55, 0xaa]);
    let disk = Arc::new(Mutex::new(State { bytes, reads: Vec::new(), writes: Vec::new(), fat_sectors, data_start, spc }));
    for (cluster, value) in [(0, 0x0fff_fff8), (1, FAT_EOC), (2, FAT_EOC)] { set_fat(&disk, cluster, value); }
    disk
}

fn set_fat(disk: &Arc<Mutex<State>>, cluster: u32, value: u32) {
    let mut state = disk.lock().unwrap();
    for copy in 0..2 {
        let offset = (1 + copy * state.fat_sectors) * SECTOR + cluster as usize * 4;
        state.bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
}

fn chain(disk: &Arc<Mutex<State>>, clusters: &[u32]) {
    for pair in clusters.windows(2) { set_fat(disk, pair[0], pair[1]); }
    set_fat(disk, *clusters.last().unwrap(), FAT_EOC);
}

fn put(disk: &Arc<Mutex<State>>, cluster: u32, slot: usize, entry: &[u8; 32]) {
    let mut state = disk.lock().unwrap();
    let offset = (state.data_start + (cluster as usize - 2) * state.spc) * SECTOR + slot * 32;
    state.bytes[offset..offset + 32].copy_from_slice(entry);
}

fn deleted_cluster(disk: &Arc<Mutex<State>>, cluster: u32) {
    let count = disk.lock().unwrap().spc * 16;
    let mut deleted = [0; 32];
    deleted[0] = 0xe5;
    for slot in 0..count { put(disk, cluster, slot, &deleted); }
}

fn volume(disk: &Arc<Mutex<State>>) -> FatVol {
    FatVol::open(Box::new(Disk(disk.clone()))).unwrap()
}

fn reset_log(disk: &Arc<Mutex<State>>) {
    let mut state = disk.lock().unwrap();
    state.reads.clear();
    state.writes.clear();
}

#[test]
fn long_sparse_chain_counts_and_last_slot_match_the_public_list() {
    for spc in [1, 2, 8] {
        let disk = image(1024, spc);
        let clusters: Vec<u32> = (0..256).map(|i| 2 + i * 4).collect();
        chain(&disk, &clusters);
        let last = *clusters.last().unwrap();
        let entry = make_entry(&encode_83("LAST.TXT").unwrap(), 0x20, 5, 123);
        put(&disk, last, spc * 16 - 1, &entry);
        let mut vol = volume(&disk);
        let lbas = vol.cluster_lbas(2).unwrap();
        assert_eq!(vol.chain_len(2).unwrap() as usize, clusters.len());
        let state = disk.lock().unwrap();
        let expected: Vec<u64> = clusters.iter().map(|cluster| (state.data_start + (*cluster as usize - 2) * spc) as u64).collect();
        drop(state);
        assert_eq!(lbas, expected);
        let index = clusters.len() * spc * 16 - 1;
        assert_eq!(vol.read_dir_entry_at(2, index).unwrap(), entry);
        let changed = make_entry(&encode_83("LAST.TXT").unwrap(), 0x20, 5, 321);
        vol.write_dir_entry_at(2, index, &changed).unwrap();
        assert_eq!(vol.read_dir_entry_at(2, index).unwrap(), changed);
        assert_eq!(vol.cluster_lbas(2).unwrap(), lbas);
    }
}

#[test]
fn directory_lookup_slot_append_and_listing_keep_geometry_and_order() {
    for spc in [1, 2, 8] {
        let disk = image(64, spc);
        let clusters = [2, 7, 4];
        chain(&disk, &clusters);
        for cluster in clusters { deleted_cluster(&disk, cluster); }
        let per_cluster = spc * 16;
        let entries = [(0, "FIRST.TXT"), (per_cluster - 1, "EDGE.TXT"),
            (per_cluster, "AFTER.TXT"), (per_cluster + 16, "LATE.TXT")];
        for (index, name) in entries {
            put(&disk, clusters[index / per_cluster], index % per_cluster,
                &make_entry(&encode_83(name).unwrap(), 0x20, 10, index as u32));
        }
        put(&disk, 4, 1, &[0; 32]); // End marker in the third cluster.
        put(&disk, 4, per_cluster - 1, &make_entry(&encode_83("HIDDEN.TXT").unwrap(), 0x20, 10, 999));
        let mut vol = volume(&disk);
        for (index, name) in entries {
            let found = vol.find_in_dir(2, &encode_83(name).unwrap()).unwrap();
            assert_eq!((found.0, found.2), (index, index as u32));
            assert_eq!(&vol.read_dir_entry_at(2, index).unwrap()[..11], &encode_83(name).unwrap());
        }
        assert_eq!(vol.find_in_dir(2, &encode_83("HIDDEN.TXT").unwrap()), Err(VfsError::NotFound));
        let replacement = make_entry(&encode_83("AFTER.TXT").unwrap(), 0x20, 10, 4321);
        vol.write_dir_entry_at(2, per_cluster, &replacement).unwrap();
        assert_eq!(vol.find_in_dir(2, &encode_83("AFTER.TXT").unwrap()).unwrap().2, 4321);
        let appended = make_entry(&encode_83("ADDED.TXT").unwrap(), 0x20, 10, 17);
        assert_eq!(vol.append_dir_entry(2, &appended).unwrap(), 1, "first deleted slot, no growth");
        assert_eq!(vol.chain_len(2).unwrap(), 3);
        let mut fs = FatFilesystem::open(Box::new(Disk(disk))).unwrap();
        let listed = fs.read_dir(&Path::parse("/").unwrap()).unwrap();
        let names: Vec<_> = listed.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, ["FIRST.TXT", "ADDED.TXT", "EDGE.TXT", "AFTER.TXT", "LATE.TXT"]);
        assert_eq!(listed[3].len, 4321);
    }
}

#[test]
fn corrupt_chains_refuse_before_early_matches_free_slots_or_directory_reads() {
    let cases: &[(u32, &[(u32, u32)])] = &[
        (0, &[]), (1, &[]), (66, &[]), (0x0fff_fff0, &[]),
        (2, &[(2, 2)]), (2, &[(2, 3), (3, 2)]),
        (2, &[(2, FAT_BAD)]), (2, &[(2, 0)]), (2, &[(2, 1)]),
        (2, &[(2, 66)]), (2, &[(2, 0x0fff_fff0)]),
    ];
    for &(start, links) in cases {
        let disk = image(64, 2);
        for &(cluster, next) in links { set_fat(&disk, cluster, next); }
        let entry = make_entry(&encode_83("EARLY.TXT").unwrap(), 0x20, 5, 123);
        put(&disk, 2, 0, &entry); // Would match immediately if validation were lazy.
        let mut vol = volume(&disk);
        reset_log(&disk);
        assert_eq!(vol.cluster_lbas(start), Err(VfsError::Io));
        assert_eq!(vol.chain_len(start), Err(VfsError::Io));
        assert_eq!(vol.find_in_dir(start, &encode_83("EARLY.TXT").unwrap()), Err(VfsError::Io));
        assert_eq!(vol.read_dir_entry_at(start, 0), Err(VfsError::Io));
        assert_eq!(vol.write_dir_entry_at(start, 0, &entry), Err(VfsError::Io));
        assert_eq!(vol.append_dir_entry(start, &entry), Err(VfsError::Io));
        if start != 0 {
            let mut first = start;
            let mut size = 1024;
            assert_eq!(vol.write_file_at(&mut first, 0, b"x", &mut size), Err(VfsError::Io));
            assert_eq!((first, size), (start, 1024));
        }
        if start == 2 {
            let mut fs = FatFilesystem::open(Box::new(Disk(disk.clone()))).unwrap();
            assert_eq!(fs.read_dir(&Path::parse("/").unwrap()), Err(VfsError::Io));
        }
        let state = disk.lock().unwrap();
        assert!(state.reads.iter().all(|lba| *lba < state.data_start as u64), "no directory/data read before full chain admission");
        assert!(state.writes.is_empty(), "corruption must precede slot writes, file growth or allocation");
    }
}

#[test]
fn valid_chain_out_of_range_slots_keep_read_not_found_and_write_io() {
    let disk = image(64, 2);
    chain(&disk, &[2, 6]);
    let mut vol = volume(&disk);
    let entry = make_entry(&encode_83("NO.TXT").unwrap(), 0x20, 0, 0);
    reset_log(&disk);
    for index in [64, 65, usize::MAX] {
        assert_eq!(vol.read_dir_entry_at(2, index), Err(VfsError::NotFound));
        assert_eq!(vol.write_dir_entry_at(2, index, &entry), Err(VfsError::Io));
    }
    let state = disk.lock().unwrap();
    assert!(state.reads.iter().all(|lba| *lba < state.data_start as u64));
    assert!(state.writes.is_empty());
}

#[test]
fn file_growth_uses_chain_counts_without_changing_payload_or_zero_gap() {
    let disk = image(64, 2);
    let mut vol = volume(&disk);
    let mut first = 0;
    let mut size = 0;
    vol.write_file_at(&mut first, 0, &[7; 1536], &mut size).unwrap();
    assert_eq!(size, 1536);
    assert_eq!(vol.chain_len(first).unwrap(), 2);
    assert_eq!(vol.cluster_lbas(first).unwrap().len(), 2);
    let original_first = first;
    vol.write_file_at(&mut first, 2048, &[9; 512], &mut size).unwrap();
    assert_eq!((first, size), (original_first, 2560));
    assert_eq!(vol.chain_len(first).unwrap(), 3);
    let mut readback = [0; 2560];
    assert_eq!(vol.read_file(first, size, 0, &mut readback).unwrap(), readback.len());
    assert!(readback[..1536].iter().all(|byte| *byte == 7));
    assert!(readback[1536..2048].iter().all(|byte| *byte == 0));
    assert!(readback[2048..].iter().all(|byte| *byte == 9));
}
