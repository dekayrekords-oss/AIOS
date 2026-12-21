//! Real FatVol I/O plus the same optional cache admission and cell transaction.
#[path = "../../storage/fatfs/src/fat_cache.rs"]
mod fat_cache;

use aios_fatfs::{FatVol, FAT_EOC};
use aios_storage_block::{BlockDevice, BlockError, BlockInfo, SyncError};
use aios_vfs::VfsError;
use std::cell::Cell;
use std::sync::{Arc, Mutex};

struct State {
    bytes: Vec<u8>,
    reads: Vec<u64>,
    writes: Vec<u64>,
    fail_write: Option<u64>,
    flushes: usize,
}
struct Disk(Arc<Mutex<State>>);
impl BlockDevice for Disk {
    fn info(&self) -> BlockInfo {
        BlockInfo { sector_size: 512, sector_count: self.0.lock().unwrap().bytes.len() as u64 / 512 }
    }
    fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), BlockError> {
        let mut state = self.0.lock().unwrap();
        state.reads.push(lba);
        let start = lba as usize * 512;
        let data = state.bytes.get(start..start + out.len()).ok_or(BlockError::OutOfBounds)?;
        out.copy_from_slice(data);
        Ok(())
    }
    fn write_sector(&mut self, lba: u64, data: &[u8]) -> Result<(), BlockError> {
        let mut state = self.0.lock().unwrap();
        state.writes.push(lba);
        if state.fail_write == Some(lba) { return Err(BlockError::WriteError); }
        assert_eq!(data.len(), 512);
        let start = lba as usize * 512;
        state.bytes.get_mut(start..start + 512).ok_or(BlockError::OutOfBounds)?.copy_from_slice(data);
        Ok(())
    }
    fn flush(&mut self) -> Result<(), SyncError> {
        self.0.lock().unwrap().flushes += 1;
        Ok(())
    }
}

fn volume(fat_sectors: usize) -> (FatVol, Arc<Mutex<State>>) {
    let total = 1 + fat_sectors * 2 + fat_sectors * 128;
    let mut bytes = vec![0; total * 512];
    bytes[11..13].copy_from_slice(&512u16.to_le_bytes());
    bytes[13] = 1;
    bytes[14..16].copy_from_slice(&1u16.to_le_bytes());
    bytes[16] = 2;
    bytes[32..36].copy_from_slice(&(total as u32).to_le_bytes());
    bytes[36..40].copy_from_slice(&(fat_sectors as u32).to_le_bytes());
    bytes[44..48].copy_from_slice(&2u32.to_le_bytes());
    bytes[510..512].copy_from_slice(&[0x55, 0xaa]);
    for copy in 0..2 {
        for (cluster, value) in [0x0fff_fff8u32, FAT_EOC, FAT_EOC].into_iter().enumerate() {
            let offset = (1 + copy * fat_sectors) * 512 + cluster * 4;
            bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
    }
    let state = Arc::new(Mutex::new(State {
        bytes, reads: Vec::new(), writes: Vec::new(), fail_write: None, flushes: 0,
    }));
    let vol = FatVol::open(Box::new(Disk(state.clone()))).unwrap();
    assert_eq!(state.lock().unwrap().reads, vec![0]);
    state.lock().unwrap().reads.clear();
    (vol, state)
}

#[test]
fn fatvol_cache_misses_hits_writes_and_raw_invalidation_stay_coherent() {
    let (mut vol, disk) = volume(1);
    let mut expected = disk.lock().unwrap().bytes[512..1024].to_vec();
    // Cold write reads each copy once, then admits the written copy-0 buffer.
    vol.set_fat_entry(5, 0xffff_ffff).unwrap();
    expected[20..24].copy_from_slice(&FAT_EOC.to_le_bytes());
    assert_eq!(disk.lock().unwrap().reads, vec![1, 2]);
    assert_eq!(disk.lock().unwrap().writes, vec![1, 2]);
    assert_eq!(vol.fat_entry(5), Ok(FAT_EOC));
    assert_eq!(disk.lock().unwrap().reads, vec![1, 2]);
    vol.flush().unwrap();
    assert_eq!(disk.lock().unwrap().flushes, 1);
    disk.lock().unwrap().reads.clear();
    disk.lock().unwrap().writes.clear();
    // Warm writes reuse copy 0; only the mirror needs a device read.
    vol.set_fat_entry(2, 5).unwrap();
    expected[8..12].copy_from_slice(&5u32.to_le_bytes());
    assert_eq!(disk.lock().unwrap().reads, vec![2]);
    assert_eq!(disk.lock().unwrap().writes, vec![1, 2]);
    assert_eq!(vol.fat_entry(2), Ok(5));
    assert_eq!(disk.lock().unwrap().reads, vec![2]);
    for copy in 0..2 {
        let state = disk.lock().unwrap();
        assert_eq!(&state.bytes[(1 + copy) * 512..(2 + copy) * 512], &expected);
    }
    vol.flush().unwrap();
    assert_eq!(disk.lock().unwrap().flushes, 2, "cached commits still owe a barrier");
    expected[8..12].copy_from_slice(&FAT_EOC.to_le_bytes());
    vol.write_raw_sector(1, &expected).unwrap();
    disk.lock().unwrap().reads.clear();
    assert_eq!(vol.fat_entry(2), Ok(FAT_EOC));
    assert_eq!(vol.fat_entry(2), Ok(FAT_EOC));
    assert_eq!(disk.lock().unwrap().reads, vec![1], "raw writes evict then re-admit once");
}

#[test]
fn fatvol_copy0_and_mirror_refusals_keep_cache_commits_and_flush_debt() {
    let (mut vol, disk) = volume(1);
    // Reserved high bits must survive a failed cached write, not just the low 28.
    let mut original = disk.lock().unwrap().bytes[512..1024].to_vec();
    original[8..12].copy_from_slice(&0xafff_ffffu32.to_le_bytes());
    vol.write_raw_sector(1, &original).unwrap();
    vol.flush().unwrap();
    assert_eq!(vol.fat_entry(2), Ok(FAT_EOC));
    disk.lock().unwrap().reads.clear();
    disk.lock().unwrap().writes.clear();
    disk.lock().unwrap().fail_write = Some(1);
    assert_eq!(vol.set_fat_entry(2, 7), Err(VfsError::Io));
    assert_eq!(vol.fat_entry(2), Ok(FAT_EOC));
    assert!(disk.lock().unwrap().reads.is_empty());
    assert_eq!(disk.lock().unwrap().writes, vec![1]);
    assert_eq!(&disk.lock().unwrap().bytes[512..1024], &original);
    vol.flush().unwrap();
    assert_eq!(disk.lock().unwrap().flushes, 1, "failed copy 0 creates no debt");
    disk.lock().unwrap().writes.clear();
    disk.lock().unwrap().fail_write = Some(2);
    assert_eq!(vol.set_fat_entry(2, 7), Err(VfsError::Io));
    assert_eq!(vol.fat_entry(2), Ok(7));
    assert_eq!(disk.lock().unwrap().reads, vec![2]);
    assert_eq!(disk.lock().unwrap().writes, vec![1, 2]);
    let mut committed = original.clone();
    committed[8..12].copy_from_slice(&7u32.to_le_bytes());
    assert_eq!(&disk.lock().unwrap().bytes[512..1024], &committed);
    assert_ne!(&disk.lock().unwrap().bytes[1024..1536], &committed);
    vol.flush().unwrap();
    assert_eq!(disk.lock().unwrap().flushes, 2, "copy 0 committed before the mirror error");
}

#[test]
fn full_fatvol_cache_skips_admission_and_still_reads_and_writes_the_device() {
    let (mut vol, disk) = volume(257);
    for region in 0..256u32 { assert_eq!(vol.fat_entry(region * 128 + 5), Ok(0)); }
    assert_eq!(disk.lock().unwrap().reads.len(), 256);
    disk.lock().unwrap().reads.clear();
    let cluster = 256 * 128 + 5;
    assert_eq!(vol.fat_entry(cluster), Ok(0));
    assert_eq!(vol.fat_entry(cluster), Ok(0));
    assert_eq!(disk.lock().unwrap().reads, vec![257, 257]);
    disk.lock().unwrap().reads.clear();
    vol.set_fat_entry(cluster, FAT_EOC).unwrap();
    assert_eq!(disk.lock().unwrap().reads, vec![257, 514]);
    assert_eq!(disk.lock().unwrap().writes, vec![257, 514]);
    assert_eq!(vol.fat_entry(cluster), Ok(FAT_EOC));
    assert_eq!(vol.fat_entry(cluster), Ok(FAT_EOC));
    assert_eq!(disk.lock().unwrap().reads, vec![257, 514, 257, 257]);
    let state = disk.lock().unwrap();
    for lba in [257, 514] {
        assert_eq!(&state.bytes[lba * 512 + 20..lba * 512 + 24], &FAT_EOC.to_le_bytes());
    }
}

#[test]
fn optional_cache_admission_refuses_index_growth_without_cloning_or_losing_hits() {
    let mut cache = fat_cache::Cache::new(256);
    let calls = Cell::new(0);
    assert!(!cache.admit_with_reserve(0, vec![1; 512], |_| { calls.set(1); false }));
    assert_eq!(calls.get(), 1);
    assert!(cache.get(&0).is_none());
    let buffer = vec![2; 512];
    let pointer = buffer.as_ptr();
    let admitted_capacity = Cell::new(0);
    assert!(cache.admit_with_reserve(9, buffer, |index| {
        index.try_reserve_exact(1).unwrap();
        admitted_capacity.set(index.capacity());
        true
    }));
    assert_eq!(cache.get(&9).unwrap().as_ptr(), pointer, "move, never clone the sector");
    // Fill the reported index capacity, then refuse the next actual growth.
    for region in 0..admitted_capacity.get() - 1 {
        assert!(cache.admit_with_reserve(20 + region as u64, vec![3; 512], |_| panic!("capacity available")));
    }
    assert!(!cache.admit_with_reserve(1, vec![4; 512], |_| { calls.set(calls.get() + 1); false }));
    assert_eq!(calls.get(), 2);
    assert!(cache.get(&1).is_none());
    assert_eq!(cache.get(&9).unwrap().as_ptr(), pointer);
    assert_eq!(cache.get(&9).unwrap().as_slice(), &[2; 512]);
    cache.admit(1, vec![5; 512]);
    assert_eq!(cache.get(&1).unwrap().as_slice(), &[5; 512]);
    assert_eq!(cache.remove(&1).unwrap(), vec![5; 512]);
    assert!(cache.get(&1).is_none());
    assert!(cache.remove(&1).is_none());
    let mut full = fat_cache::Cache::new(1);
    full.admit(8, vec![7; 512]);
    assert!(!full.admit_with_reserve(3, vec![8; 512], |_| panic!("full cache must not reserve")));
    assert!(!full.admit_with_reserve(8, vec![9; 512], |_| panic!("existing cache must not reserve")));
    assert_eq!(full.get(&8).unwrap().as_slice(), &[7; 512]);
}

#[test]
fn cached_cell_commit_keeps_capacity_and_restores_every_byte_on_write_refusal() {
    let mut cache = fat_cache::Cache::new(1);
    let mut original = vec![0xa5; 512];
    original[20..24].copy_from_slice(&0xb000_0000u32.to_le_bytes());
    cache.admit(4, original.clone());
    let pointer = cache.get(&4).unwrap().as_ptr();
    let capacity = cache.get(&4).unwrap().capacity();
    let mut expected = original.clone();
    expected[20..24].copy_from_slice(&FAT_EOC.to_le_bytes());
    let calls = Cell::new(0);
    assert_eq!(fat_cache::write_cell(cache.get_mut(&4).unwrap(), 20, FAT_EOC, |written| {
        calls.set(calls.get() + 1);
        assert_eq!(written, expected);
        Err(VfsError::Io)
    }), Err(VfsError::Io));
    assert_eq!(cache.get(&4).unwrap(), &original);
    assert_eq!(fat_cache::write_cell(cache.get_mut(&4).unwrap(), 20, FAT_EOC, |written| {
        calls.set(calls.get() + 1);
        assert_eq!(written, expected);
        Ok(())
    }), Ok(0));
    assert_eq!(calls.get(), 2);
    assert_eq!(cache.get(&4).unwrap(), &expected);
    assert_eq!(cache.get(&4).unwrap().as_ptr(), pointer);
    assert_eq!(cache.get(&4).unwrap().capacity(), capacity);
}
