//! Stage 2 write-path tests: create / write / grow / seek-overwrite /
//! truncate / remove / create_dir on formatter-made volumes, a NoSpace
//! exhaustion case, and a >4 GiB file on a sparse device (remounted to
//! prove the length survives as u64 on disk).
//!
//! Run the fs_bench table (vs the FAT32 rows from
//! `cargo test -p aios-fatfs --release -- --ignored fs_bench`) with:
//!   cargo test -p aios-exfat --release -- --ignored fs_bench --nocapture
//!
//! 2026-12-10 rows, pre-STORAGE-3 (16 MiB volume, 4 KiB chunks, wall-clock
//! ms): seq write 4 MiB ~7-9 ms, seq read 4 MiB ~3 ms, create+write 1000
//! small files ~303 ms, read_dir of 1001 entries ~0.4 ms. The create cost
//! was the per-lookup full-directory re-parse (per-set heap buffers).
//!
//! 2026-12-10 rows, post-STORAGE-3 dir cache (vol.rs `dir_cache`: parsed
//! entry sets cached per directory, NameHash pre-filter, device-first
//! updates): create+write 1000 small files ~8 ms, read_dir of 1001 entries
//! ~0.016 ms, seq write ~8 ms, seq read ~2.6 ms. FAT32 on the same host in
//! the same session (median of 5, ns/op): 1000 small files
//! (create+write+close+stat+remove) 1743 ns/op ~= 1.7 ms per 1000 files --
//! exFAT's row is create+write+close only, so the two are in the same
//! range now.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use aios_exfat::format::{format, layout, write_volume};
use aios_exfat::ExFatFilesystem;
use aios_storage_block::{BlockDevice, BlockError, BlockInfo, SyncError};
use aios_vfs::{FileSystem, Handle, OpenFlags, Path, SeekFrom, VfsError};

/// 512 B sectors, 8 sectors/cluster (4 KiB clusters), 256 clusters (~1 MiB,
/// the spec's minimum volume size at this sector size).
fn fresh() -> ExFatFilesystem {
    let dev = format(9, 3, 256, 0x1234_5678);
    ExFatFilesystem::open(Box::new(dev)).expect("mount formatted volume")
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

fn write_all(fs: &mut ExFatFilesystem, h: Handle, data: &[u8]) {
    let mut off = 0;
    while off < data.len() {
        let n = fs.write(h, &data[off..]).unwrap();
        assert!(n > 0, "write made no progress");
        off += n;
    }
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

fn pat(i: u64) -> u8 {
    ((i.wrapping_mul(2654435761) >> 24) & 0xFF) as u8
}

#[test]
fn create_write_read_roundtrip() {
    let mut fs = fresh();
    let h = fs.open(&p("/hello.txt"), rw_create()).unwrap();
    write_all(&mut fs, h, b"hello exfat world");
    fs.close(h).unwrap();
    let st = fs.stat(&p("/hello.txt")).unwrap();
    assert_eq!(st.len, 17);
    assert_eq!(st.file_type, aios_vfs::FileType::File);
    assert_eq!(read_all(&mut fs, "/hello.txt"), b"hello exfat world");
    let entries = fs.read_dir(&Path::root()).unwrap();
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    assert!(names.contains(&"hello.txt"), "{names:?}");
    // Creating the same name again is idempotent (opens the existing file).
    let h = fs.open(&p("/hello.txt"), rw_create()).unwrap();
    fs.close(h).unwrap();
    assert_eq!(fs.stat(&p("/hello.txt")).unwrap().len, 17);
}

#[test]
fn appends_grow_across_clusters() {
    let mut fs = fresh();
    let h = fs.open(&p("/grow.bin"), rw_create()).unwrap();
    // 3 full 4 KiB clusters plus a tail: the chain must grow to 4 clusters.
    let mut data = Vec::new();
    for i in 0..(3 * 4096 + 100u64) {
        data.push(pat(i));
    }
    write_all(&mut fs, h, &data);
    fs.close(h).unwrap();
    assert_eq!(fs.stat(&p("/grow.bin")).unwrap().len, data.len() as u64);
    let got = read_all(&mut fs, "/grow.bin");
    assert_eq!(got, data);
}

#[test]
fn seek_overwrites_in_place() {
    let mut fs = fresh();
    let h = fs.open(&p("/ow.bin"), rw_create()).unwrap();
    let mut data: Vec<u8> = (0..8192u64).map(pat).collect();
    write_all(&mut fs, h, &data);
    assert_eq!(fs.seek(h, SeekFrom::Start(4096)).unwrap(), 4096);
    write_all(&mut fs, h, b"OVERWRITTEN!");
    fs.close(h).unwrap();
    data[4096..4096 + 12].copy_from_slice(b"OVERWRITTEN!");
    assert_eq!(read_all(&mut fs, "/ow.bin"), data);
    assert_eq!(fs.stat(&p("/ow.bin")).unwrap().len, 8192);
}

#[test]
fn truncate_empties_and_the_space_is_reusable() {
    let mut fs = fresh();
    let h = fs.open(&p("/tr.bin"), rw_create()).unwrap();
    write_all(&mut fs, h, &vec![7u8; 10 * 1024]);
    fs.close(h).unwrap();
    let h = fs.open(&p("/tr.bin"), OpenFlags::TRUNCATE).unwrap();
    fs.close(h).unwrap();
    assert_eq!(fs.stat(&p("/tr.bin")).unwrap().len, 0);
    assert_eq!(read_all(&mut fs, "/tr.bin"), Vec::<u8>::new());
    // The freed clusters are really free: writing again allocates them.
    let h = fs.open(&p("/tr.bin"), rw_create()).unwrap();
    write_all(&mut fs, h, b"reborn");
    fs.close(h).unwrap();
    assert_eq!(read_all(&mut fs, "/tr.bin"), b"reborn");
}

#[test]
fn remove_unpublishes_and_reclaims() {
    let mut fs = fresh();
    let h = fs.open(&p("/gone.bin"), rw_create()).unwrap();
    write_all(&mut fs, h, &vec![9u8; 8192]);
    fs.close(h).unwrap();
    fs.remove(&p("/gone.bin")).unwrap();
    assert_eq!(
        fs.stat(&p("/gone.bin")).unwrap_err(),
        VfsError::NotFound
    );
    let entries = fs.read_dir(&Path::root()).unwrap();
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    assert!(!names.contains(&"gone.bin"), "{names:?}");
    // Removing again reports NotFound, not a second success.
    assert_eq!(fs.remove(&p("/gone.bin")).unwrap_err(), VfsError::NotFound);
    // The name and the space both come back.
    let h = fs.open(&p("/gone.bin"), rw_create()).unwrap();
    write_all(&mut fs, h, b"back again");
    fs.close(h).unwrap();
    assert_eq!(read_all(&mut fs, "/gone.bin"), b"back again");
}

#[test]
fn directories_create_list_nest_and_refuse_remove() {
    let mut fs = fresh();
    fs.create_dir(&p("/sub")).unwrap();
    assert_eq!(
        fs.create_dir(&p("/sub")).unwrap_err(),
        VfsError::AlreadyExists
    );
    fs.create_dir(&p("/sub/deep")).unwrap();
    let h = fs.open(&p("/sub/deep/f.txt"), rw_create()).unwrap();
    write_all(&mut fs, h, b"nested");
    fs.close(h).unwrap();
    assert_eq!(read_all(&mut fs, "/sub/deep/f.txt"), b"nested");
    let entries = fs.read_dir(&p("/sub")).unwrap();
    let deep = entries.iter().find(|e| e.name == "deep").unwrap();
    assert_eq!(deep.file_type, aios_vfs::FileType::Dir);
    // Directories are not removable and not openable as files (fatfs's
    // surface, kept stable for the MemFs tier).
    assert_eq!(fs.remove(&p("/sub")).unwrap_err(), VfsError::IsDir);
    assert_eq!(
        fs.open(&p("/sub"), OpenFlags::READ).unwrap_err(),
        VfsError::IsDir
    );
    // A file name taken by a directory under create is AlreadyExists.
    assert_eq!(
        fs.open(&p("/sub"), rw_create()).unwrap_err(),
        VfsError::AlreadyExists
    );
}

#[test]
fn write_on_a_read_only_handle_is_refused() {
    let mut fs = fresh();
    let h = fs.open(&p("/ro.bin"), rw_create()).unwrap();
    write_all(&mut fs, h, b"data");
    fs.close(h).unwrap();
    let h = fs.open(&p("/ro.bin"), OpenFlags::READ).unwrap();
    assert_eq!(fs.write(h, &[1]).unwrap_err(), VfsError::ReadOnly);
    fs.close(h).unwrap();
}

#[test]
fn exhaustion_reports_no_space_not_io() {
    // 253 clusters is the smallest volume the spec's 1 MiB minimum allows at
    // 512 B sectors / 4 KiB clusters; after the bitmap/up-case/root clusters
    // only ~245 are free, so writing in 4 KiB chunks must run out -- and the
    // error must be NoSpace (positively established exhaustion), not Io.
    let dev = format(9, 3, 253, 0xABCD_EF01);
    let mut fs = ExFatFilesystem::open(Box::new(dev)).unwrap();
    let h = fs.open(&p("/big.bin"), rw_create()).unwrap();
    let chunk = [0u8; 4096];
    let mut written = 0usize;
    loop {
        match fs.write(h, &chunk) {
            Ok(n) => written += n,
            Err(e) => {
                assert_eq!(e, VfsError::NoSpace);
                break;
            }
        }
    }
    assert!(written > 0 && written < 253 * 4096);
    fs.close(h).unwrap();
}

/// A sparse block device: unwritten sectors read as zeroes, written sectors
/// are kept in a map. Lets a multi-GiB volume live in a few KiB of RAM.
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

#[test]
fn files_above_4gib_roundtrip_through_remount() {
    // 32 MiB clusters (spc_shift 16), 140 clusters: the heap is 4.375 GiB on
    // a sparse device, so a >4 GiB file costs a few hundred sector writes.
    let l = layout(9, 16, 140);
    let map: Arc<Mutex<BTreeMap<u64, Vec<u8>>>> = Arc::new(Mutex::new(BTreeMap::new()));
    let mk = |map: &Arc<Mutex<BTreeMap<u64, Vec<u8>>>>| Sparse {
        ss: l.ss as u32,
        sectors: l.volume_length,
        map: map.clone(),
    };
    write_volume(&mut mk(&map), &l, 0xDEAD_BEEF).unwrap();
    let big_len = 4u64 * 1024 * 1024 * 1024 + 1; // 4 GiB + 1 byte
    {
        let mut fs = ExFatFilesystem::open(Box::new(mk(&map))).unwrap();
        let h = fs.open(&p("/big.bin"), rw_create()).unwrap();
        fs.seek(h, SeekFrom::Start(4 * 1024 * 1024 * 1024)).unwrap();
        assert_eq!(fs.write(h, &[0xAB]).unwrap(), 1);
        fs.close(h).unwrap();
        assert_eq!(fs.stat(&p("/big.bin")).unwrap().len, big_len);
    }
    // Remount from the same medium: DataLength > u32::MAX must survive on
    // disk as a u64, and the byte at the far end must read back.
    let mut fs = ExFatFilesystem::open(Box::new(mk(&map))).unwrap();
    assert_eq!(fs.stat(&p("/big.bin")).unwrap().len, big_len);
    let h = fs.open(&p("/big.bin"), OpenFlags::READ).unwrap();
    fs.seek(h, SeekFrom::Start(4 * 1024 * 1024 * 1024)).unwrap();
    let mut b = [0u8; 1];
    assert_eq!(fs.read(h, &mut b).unwrap(), 1);
    assert_eq!(b[0], 0xAB);
    fs.close(h).unwrap();
    // And the file can still be removed, freeing all 129 clusters.
    fs.remove(&p("/big.bin")).unwrap();
    assert_eq!(fs.stat(&p("/big.bin")).unwrap_err(), VfsError::NotFound);
}

// ---------------------------------------------------------------- fs bench

fn bench_seq_write(fs: &mut ExFatFilesystem, size: usize) -> f64 {
    let h = fs
        .open(&p("/bench.bin"), rw_create())
        .unwrap();
    let chunk = vec![0xA5u8; 4096];
    let t = Instant::now();
    let mut off = 0;
    while off < size {
        let n = fs.write(h, &chunk).unwrap();
        off += n;
    }
    fs.close(h).unwrap();
    t.elapsed().as_secs_f64() * 1e3
}

fn bench_seq_read(fs: &mut ExFatFilesystem, size: usize) -> f64 {
    let h = fs.open(&p("/bench.bin"), OpenFlags::READ).unwrap();
    let mut buf = [0u8; 4096];
    let t = Instant::now();
    let mut off = 0;
    while off < size {
        let n = fs.read(h, &mut buf).unwrap();
        if n == 0 {
            break;
        }
        off += n;
    }
    fs.close(h).unwrap();
    t.elapsed().as_secs_f64() * 1e3
}

fn bench_small_files(fs: &mut ExFatFilesystem, count: usize) -> f64 {
    let t = Instant::now();
    for i in 0..count {
        let h = fs
            .open(&p(&format!("/F{i:04}.TMP")), rw_create())
            .unwrap();
        write_all(fs, h, b"tiny");
        fs.close(h).unwrap();
    }
    t.elapsed().as_secs_f64() * 1e3
}

fn bench_dir_listing(fs: &mut ExFatFilesystem, count: usize) -> f64 {
    let mut times = Vec::new();
    for _ in 0..5 {
        let t = Instant::now();
        let entries = fs.read_dir(&Path::root()).unwrap();
        assert_eq!(entries.len(), count + 1); // + bench.bin
        times.push(t.elapsed().as_secs_f64() * 1e3);
    }
    times.sort_by(|a, b| a.partial_cmp(b).unwrap());
    times[times.len() / 2]
}

#[test]
#[ignore = "host-only fs bench; run: cargo test -p aios-exfat --release -- --ignored fs_bench --nocapture"]
fn fs_bench_exfat() {
    // 4096 clusters x 4 KiB = 16 MiB volume: the 4 MiB seq file, 1000 small
    // files, and the root directory growth all have to fit.
    let dev = format(9, 3, 4096, 0x5EED_0001);
    let mut fs = ExFatFilesystem::open(Box::new(dev)).unwrap();
    const SIZE: usize = 4 * 1024 * 1024;
    const COUNT: usize = 1000;
    let w = bench_seq_write(&mut fs, SIZE);
    let r = bench_seq_read(&mut fs, SIZE);
    let s = bench_small_files(&mut fs, COUNT);
    let l = bench_dir_listing(&mut fs, COUNT);
    println!("\n# fs-bench: exFAT (host-only, 16 MiB volume, 4 KiB chunks; compare with the FAT32 rows from aios-fatfs fs_bench)");
    println!("| workload | ms |");
    println!("|---|---|");
    println!("| seq write 4 MiB | {w:.1} |");
    println!("| seq read 4 MiB | {r:.1} |");
    println!("| create+write {COUNT} small files | {s:.1} |");
    println!("| read_dir with {} entries | {l:.3} |\n", COUNT + 1);
}
