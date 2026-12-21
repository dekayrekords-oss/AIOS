//! Actual FatVol reads plus its production fallible buffer preparation.
use aios_fatfs::FatVol;
use aios_storage_block::{BlockDevice, BlockError, BlockInfo, SyncError};
use aios_vfs::VfsError;
use std::cell::Cell;
use std::sync::{Arc, Mutex};

#[path = "../../storage/fatfs/src/read_buffer.rs"]
mod read_buffer;

struct DiskState {
    bytes: Vec<u8>,
    reads: Vec<(u64, usize)>,
    fail_at: Option<u64>,
}

struct Disk(Arc<Mutex<DiskState>>);

impl BlockDevice for Disk {
    fn info(&self) -> BlockInfo {
        BlockInfo { sector_size: 512, sector_count: (self.0.lock().unwrap().bytes.len() / 512) as u64 }
    }
    fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), BlockError> {
        let mut state = self.0.lock().unwrap();
        assert!(out.iter().all(|byte| *byte == 0), "every fresh read buffer is zeroed");
        state.reads.push((lba, out.len()));
        if state.fail_at == Some(lba) { return Err(BlockError::ReadError); }
        let start = usize::try_from(lba).ok().and_then(|lba| lba.checked_mul(512))
            .ok_or(BlockError::OutOfBounds)?;
        let end = start.checked_add(out.len()).ok_or(BlockError::OutOfBounds)?;
        if out.len() != 512 { return Err(BlockError::InvalidArg); }
        let src = state.bytes.get(start..end).ok_or(BlockError::OutOfBounds)?;
        out.copy_from_slice(src);
        Ok(())
    }
    fn write_sector(&mut self, _: u64, _: &[u8]) -> Result<(), BlockError> {
        panic!("read paths must not write")
    }
    fn flush(&mut self) -> Result<(), SyncError> {
        panic!("read paths must not flush")
    }
}

fn volume(sectors_per_cluster: u8) -> (FatVol, Arc<Mutex<DiskState>>) {
    // A small valid superfloppy: one reserved sector, one FAT sector,
    // 64 data clusters. FSInfo is absent, so open performs only the BPB read.
    let total = 2 + 64 * usize::from(sectors_per_cluster);
    let mut bytes: Vec<u8> = (0..total * 512).map(|i| (i.wrapping_mul(31) ^ (i >> 8)) as u8).collect();
    bytes[..512].fill(0);
    bytes[11..13].copy_from_slice(&512u16.to_le_bytes());
    bytes[13] = sectors_per_cluster;
    bytes[14..16].copy_from_slice(&1u16.to_le_bytes());
    bytes[16] = 1;
    bytes[32..36].copy_from_slice(&(total as u32).to_le_bytes());
    bytes[36..40].copy_from_slice(&1u32.to_le_bytes());
    bytes[44..48].copy_from_slice(&2u32.to_le_bytes());
    bytes[510] = 0x55;
    bytes[511] = 0xaa;
    let state = Arc::new(Mutex::new(DiskState { bytes, reads: Vec::new(), fail_at: None }));
    let vol = FatVol::open(Box::new(Disk(state.clone()))).unwrap();
    assert_eq!(state.lock().unwrap().reads, vec![(0, 512)]);
    state.lock().unwrap().reads.clear();
    (vol, state)
}

#[test]
fn fatvol_sector_and_cluster_reads_keep_bytes_lengths_and_device_order() {
    for sectors_per_cluster in [1, 2, 8, 64] {
        let (mut vol, disk) = volume(sectors_per_cluster);
        let sector = vol.read_raw_sector(3).unwrap();
        assert_eq!(sector.len(), 512);
        assert_eq!(sector, disk.lock().unwrap().bytes[3 * 512..4 * 512]);
        assert_eq!(disk.lock().unwrap().reads, vec![(3, 512)]);
        disk.lock().unwrap().reads.clear();
        let cluster = vol.read_cluster(2).unwrap();
        let len = usize::from(sectors_per_cluster) * 512;
        assert_eq!(cluster.len(), len);
        assert_eq!(cluster, disk.lock().unwrap().bytes[2 * 512..2 * 512 + len]);
        let expected: Vec<_> = (2..2 + u64::from(sectors_per_cluster)).map(|lba| (lba, 512)).collect();
        assert_eq!(disk.lock().unwrap().reads, expected);
    }
}

#[test]
fn fatvol_read_errors_still_refuse_invalid_clusters_and_partial_device_reads() {
    let (mut vol, disk) = volume(2);
    for invalid in [0, 1, 66, 0x0fff_fff0] {
        assert_eq!(vol.read_cluster(invalid), Err(VfsError::Io));
        assert!(disk.lock().unwrap().reads.is_empty(), "invalid cluster must not read");
    }
    disk.lock().unwrap().fail_at = Some(3);
    assert_eq!(vol.read_raw_sector(3), Err(VfsError::Io));
    assert_eq!(disk.lock().unwrap().reads, vec![(3, 512)]);
    disk.lock().unwrap().reads.clear();
    assert_eq!(vol.read_cluster(2), Err(VfsError::Io));
    assert_eq!(disk.lock().unwrap().reads, vec![(2, 512), (3, 512)], "stop on failed sector");
    disk.lock().unwrap().reads.clear();
    disk.lock().unwrap().fail_at = None;
    assert_eq!(vol.read_cluster(2).unwrap(), disk.lock().unwrap().bytes[1024..2048]);
    let total = disk.lock().unwrap().bytes.len() as u64 / 512;
    assert_eq!(vol.read_raw_sector(total), Err(VfsError::Io));
}

#[test]
fn read_buffer_reservation_refusal_prevents_io_and_capacity_overflow_returns_error() {
    for len in [512, 1024, 4096, 32768] {
        let called = Cell::new(false);
        let result = read_buffer::with_reserve(len, |data, bytes| {
            assert!(data.is_empty());
            assert_eq!(bytes, len);
            Err(VfsError::Io)
        }, |_| { called.set(true); Ok(()) });
        assert_eq!(result, Err(VfsError::Io));
        assert!(!called.get(), "no device callback after reservation refusal");
    }
    assert_eq!(read_buffer::read(usize::MAX, |_| panic!("capacity overflow must precede I/O")),
        Err(VfsError::Io));
}

#[test]
fn read_buffer_zeroes_without_growth_and_discards_device_failure() {
    for len in [512, 1024, 4096, 32768] {
        let reserved_capacity = Cell::new(0);
        let result = read_buffer::with_reserve(len, |data, bytes| {
            data.try_reserve_exact(bytes).map_err(|_| VfsError::Io)?;
            reserved_capacity.set(data.capacity());
            Ok(())
        }, |data| {
            assert_eq!(data.len(), len);
            assert!(data.iter().all(|byte| *byte == 0));
            for (i, byte) in data.iter_mut().enumerate() { *byte = (i * 17) as u8; }
            Ok(())
        }).unwrap();
        assert_eq!(result.capacity(), reserved_capacity.get(), "zeroing/read must not grow Vec");
        assert!(result.iter().enumerate().all(|(i, byte)| *byte == (i * 17) as u8));
    }
    assert_eq!(read_buffer::read(512, |data| {
        data[0] = 0xff;
        Err(VfsError::Io)
    }), Err(VfsError::Io), "partially filled bytes are not published");
}
