//! Mount and read a REAL exFAT volume made by this Mac's independent tools
//! (`newfs_exfat` via an hdiutil ExFAT image, populated through `mount_exfat`):
//! `storage/exfat/testdata/newfs-exfat-8m.img`.
//!
//! The volume (8 MiB, 512 B sectors, 8 sectors/cluster, FAT at sector 128,
//! cluster heap at 256, 2015 clusters, root cluster 5) contains:
//!   /README.TXT            55 bytes of fixed text
//!   /BIG.BIN               2 MiB,  byte[i] = ((i * 2654435761) >> 24) & 0xFF
//!   /data/M2_MICRO.GGUF    1 MiB,  byte[i] = ((i * 2246822519) >> 24) & 0xFF
//! (macOS also drops `._*` AppleDouble files and `.fseventsd/` in the root;
//! the assertions below check our files, not the exact listing.)

use aios_exfat::ExFatFilesystem;
use aios_storage_block::MemoryBlock;
use aios_vfs::{FileSystem, OpenFlags, Path};

const IMG: &[u8] = include_bytes!("../testdata/newfs-exfat-8m.img");
const README: &[u8] = b"exFAT fixture made by macOS newfs_exfat + mount_exfat.\n";

fn pat_big(i: u64) -> u8 {
    ((i.wrapping_mul(2654435761) >> 24) & 0xFF) as u8
}
fn pat_gguf(i: u64) -> u8 {
    ((i.wrapping_mul(2246822519) >> 24) & 0xFF) as u8
}

fn open_fs() -> ExFatFilesystem {
    let dev = MemoryBlock::new(IMG.to_vec(), 512);
    ExFatFilesystem::open(Box::new(dev)).expect("mount the newfs_exfat image")
}

fn read_all(fs: &mut ExFatFilesystem, path: &str) -> Vec<u8> {
    let p = Path::parse(path).unwrap();
    let h = fs.open(&p, OpenFlags::READ).unwrap();
    let mut out = Vec::new();
    let mut buf = [0u8; 4096]; // the guest's file_read chunk size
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
fn mounts_and_lists_root() {
    let mut fs = open_fs();
    let root = Path::root();
    let entries = fs.read_dir(&root).unwrap();
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    assert!(names.contains(&"README.TXT"), "{names:?}");
    assert!(names.contains(&"BIG.BIN"), "{names:?}");
    assert!(names.contains(&"data"), "{names:?}");
    let data = entries.iter().find(|e| e.name == "data").unwrap();
    assert_eq!(data.file_type, aios_vfs::FileType::Dir);
}

#[test]
fn reads_readme_txt_in_full() {
    let mut fs = open_fs();
    let got = read_all(&mut fs, "/README.TXT");
    assert_eq!(got, README);
    let st = fs.stat(&Path::parse("/README.TXT").unwrap()).unwrap();
    assert_eq!(st.len, README.len() as u64);
    assert_eq!(st.file_type, aios_vfs::FileType::File);
}

#[test]
fn reads_2mib_big_bin_in_full_4kib_chunks() {
    let mut fs = open_fs();
    let got = read_all(&mut fs, "/BIG.BIN");
    assert_eq!(got.len(), 2 * 1024 * 1024);
    for (i, &b) in got.iter().enumerate() {
        assert_eq!(b, pat_big(i as u64), "byte {i}");
    }
}

#[test]
fn reads_m2_micro_gguf_through_subdirectory() {
    let mut fs = open_fs();
    let got = read_all(&mut fs, "/data/M2_MICRO.GGUF");
    assert_eq!(got.len(), 1024 * 1024);
    for (i, &b) in got.iter().enumerate() {
        assert_eq!(b, pat_gguf(i as u64), "byte {i}");
    }
}

#[test]
fn lookup_is_upcase_insensitive_and_seek_works() {
    let mut fs = open_fs();
    // Names compare up-cased per the spec: "big.bin" must find BIG.BIN.
    let h = fs
        .open(&Path::parse("/big.bin").unwrap(), OpenFlags::READ)
        .unwrap();
    // Seek to 1 MiB and read 4 KiB: content must match the pattern at that
    // file offset (the file is NoFatChain-contiguous on the real volume).
    let pos = fs.seek(h, aios_vfs::SeekFrom::Start(1024 * 1024)).unwrap();
    assert_eq!(pos, 1024 * 1024);
    let mut buf = [0u8; 4096];
    let n = fs.read(h, &mut buf).unwrap();
    assert_eq!(n, 4096);
    for (i, &b) in buf.iter().enumerate() {
        assert_eq!(b, pat_big(1024 * 1024 + i as u64), "byte {i} past 1 MiB");
    }
    // End-relative seek lands at EOF; a read there answers 0.
    let pos = fs.seek(h, aios_vfs::SeekFrom::End(0)).unwrap();
    assert_eq!(pos, 2 * 1024 * 1024);
    assert_eq!(fs.read(h, &mut buf).unwrap(), 0);
    fs.close(h).unwrap();
}

#[test]
fn missing_paths_report_not_found_and_dirs_refuse_open() {
    let mut fs = open_fs();
    assert_eq!(
        fs.open(&Path::parse("/NOPE.BIN").unwrap(), OpenFlags::READ),
        Err(aios_vfs::VfsError::NotFound)
    );
    assert_eq!(
        fs.open(&Path::parse("/data").unwrap(), OpenFlags::READ),
        Err(aios_vfs::VfsError::IsDir)
    );
    // Stage 2: the write path is live on a real volume too. Truncating
    // README.TXT (a NoFatChain file on the real image) frees its contiguous
    // run and zeroes the length; remove then unnames it.
    let h = fs
        .open(&Path::parse("/README.TXT").unwrap(), OpenFlags::TRUNCATE)
        .unwrap();
    fs.close(h).unwrap();
    let st = fs.stat(&Path::parse("/README.TXT").unwrap()).unwrap();
    assert_eq!(st.len, 0);
    fs.remove(&Path::parse("/README.TXT").unwrap()).unwrap();
    assert_eq!(
        fs.stat(&Path::parse("/README.TXT").unwrap()),
        Err(aios_vfs::VfsError::NotFound)
    );
}

#[test]
fn growing_a_nofat_chain_file_is_refused_not_corrupted() {
    let mut fs = open_fs();
    // BIG.BIN is NoFatChain-contiguous on the real volume; growing it would
    // need a contiguous span, which this writer never promises, so the write
    // is refused with Unsupported instead of corrupting the FAT view.
    let h = fs
        .open(&Path::parse("/BIG.BIN").unwrap(), OpenFlags::WRITE)
        .unwrap();
    fs.seek(h, aios_vfs::SeekFrom::End(0)).unwrap();
    assert_eq!(
        fs.write(h, &[0x55]).unwrap_err(),
        aios_vfs::VfsError::Unsupported
    );
    fs.close(h).unwrap();
    // The file is untouched: full length, full content.
    assert_eq!(
        fs.stat(&Path::parse("/BIG.BIN").unwrap()).unwrap().len,
        2 * 1024 * 1024
    );
    assert_eq!(read_all(&mut fs, "/BIG.BIN").len(), 2 * 1024 * 1024);
}
