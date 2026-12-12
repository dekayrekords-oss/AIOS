//! Why `make test` runs this crate's suite at all.
//!
//! `aios-mkdisk` turns a kernel binary into a FAT boot image. R9 in
//! `docs/MASTER_PLAN.md` is the defect it used to carry: fatfs derived the
//! volume serial from the wall clock and stamped every directory entry with
//! the current time, so two builds of an identical kernel produced three
//! different images. `src/main.rs` pins both. These tests are the proof that
//! the pinning holds, and they are also the reason a run of
//! `cargo test --release -p aios-mkdisk` no longer exits 0 having executed
//! nothing.
//!
//! Scratch goes under the workspace `target/`, not `std::env::temp_dir()`.
//! A test that fails leaves its directory in place, because the two images it
//! was comparing are the thing worth looking at.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

use fatfs::{FileSystem, FsOptions};

/// `src/main.rs`: IMG_SIZE, the one size the tool writes.
const IMG_LEN: u64 = 48 * 1024 * 1024;
/// `src/main.rs`: AIOS_VOLUME_ID, the pinned volume serial.
const AIOS_VOLUME_ID: u32 = 0x4149_4F53;

fn mkdisk() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_aios-mkdisk"))
}

fn scratch(who: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/mkdisk-tests")
        .join(format!("{who}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create the scratch directory");
    dir
}

/// Build one image from a stand-in kernel, and return it with its payload.
///
/// The tool copies bytes without inspecting them, so the payload does not
/// have to be a PE image -- and keeping it small keeps each image sparse.
fn build(dir: &Path, name: &str, payload: &[u8]) -> PathBuf {
    let efi = dir.join(format!("{name}.efi"));
    std::fs::write(&efi, payload).expect("write the stand-in kernel");
    let img = dir.join(format!("{name}.img"));
    let out = Command::new(mkdisk())
        .arg(&img)
        .arg(&efi)
        .output()
        .expect("run mkdisk");
    assert!(
        out.status.success(),
        "mkdisk exited {} with {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        img.metadata().expect("image metadata").len(),
        IMG_LEN,
        "the image is not the size main.rs promises"
    );
    img
}

fn fill(reader: &mut impl Read, buf: &mut [u8]) -> usize {
    let mut n = 0;
    while n < buf.len() {
        match reader.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) => panic!("read failed: {e}"),
        }
    }
    n
}

/// The offset of the first byte where the two images differ, or `None`.
fn first_difference(a: &Path, b: &Path) -> Option<usize> {
    let mut fa = std::fs::File::open(a).expect("open the first image");
    let mut fb = std::fs::File::open(b).expect("open the second image");
    let mut ca = [0u8; 1 << 16];
    let mut cb = [0u8; 1 << 16];
    let mut off = 0usize;
    loop {
        let na = fill(&mut fa, &mut ca);
        let nb = fill(&mut fb, &mut cb);
        if na != nb {
            return Some(off + na.min(nb));
        }
        if na == 0 {
            return None;
        }
        if let Some(k) = (0..na).find(|&k| ca[k] != cb[k]) {
            return Some(off + k);
        }
        off += na;
    }
}

fn boot_sector(img: &Path) -> [u8; 512] {
    let mut f = std::fs::File::open(img).expect("open the image");
    let mut sec = [0u8; 512];
    assert_eq!(fill(&mut f, &mut sec), 512, "no first sector");
    sec
}

/// The R9 claim, directly: the same kernel in, the same bytes out.
#[test]
fn the_same_input_produces_the_same_image() {
    let dir = scratch("same-input");
    let payload: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
    let a = build(&dir, "a", &payload);
    let b = build(&dir, "b", &payload);
    assert_eq!(
        first_difference(&a, &b),
        None,
        "two runs of one input differ, so the image is not reproducible"
    );
    std::fs::remove_dir_all(&dir).expect("clean up the scratch directory");
}

/// The guard against a vacuous pass: if the copy never landed, or the volume
/// header came from the clock, both images would still agree with each other.
#[test]
fn a_different_kernel_produces_a_different_image() {
    let dir = scratch("other-input");
    let one: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
    let mut other = one.clone();
    other[0] ^= 0xFF;
    let a = build(&dir, "a", &one);
    let b = build(&dir, "b", &other);
    assert!(
        first_difference(&a, &b).is_some(),
        "the tool wrote the same bytes for two different kernels"
    );
    std::fs::remove_dir_all(&dir).expect("clean up the scratch directory");
}

/// What the guest actually reads: the file at EFI/BOOT/BOOTX64.EFI, which is
/// the only path the firmware looks for, holding exactly the kernel given.
#[test]
fn the_image_boots_the_file_it_was_given() {
    let dir = scratch("round-trip");
    let payload: Vec<u8> = (0..(64 * 1024u32)).map(|i| (i ^ (i >> 8)) as u8).collect();
    let img = build(&dir, "kernel", &payload);

    let mut f = std::fs::File::open(&img).expect("open the image");
    let fs = FileSystem::new(&mut f, FsOptions::new()).expect("open the filesystem");
    let root = fs.root_dir();

    let top: Vec<String> = root
        .iter()
        .map(|e| e.expect("a root entry").file_name())
        .collect();
    assert_eq!(top, vec!["EFI".to_string()], "unexpected root listing");

    let mut got = Vec::new();
    root.open_file("EFI/BOOT/BOOTX64.EFI")
        .expect("the boot file is where the firmware looks")
        .read_to_end(&mut got)
        .expect("read the boot file");
    assert_eq!(got, payload, "the kernel in the image is not the input");

    std::fs::remove_dir_all(&dir).expect("clean up the scratch directory");
}

/// The two header facts R9 is about: the serial is the pinned constant rather
/// than a value derived from the clock, and the sector is a boot sector.
///
/// It also pins the type, because the type is not the choice anyone would
/// guess. fatfs derives it from the cluster count and FAT32 begins at 65525
/// clusters, so the one size `src/main.rs` writes formats as FAT16 -- which is
/// what a genuine FAT16 BPB has to look like: a non-zero root entry count where
/// FAT32 must keep zero, the serial after the 0x29 extended-boot signature, and
/// "FAT16" in FilSysType. The guest boots this image today, so the bytes are
/// right and only the old strings were not. Change IMG_SIZE and these fire.
#[test]
fn the_bpb_names_the_pinned_volume() {
    let dir = scratch("header");
    let payload = b"mkdisk header test payload".to_vec();
    let img = build(&dir, "kernel", &payload);
    let sec = boot_sector(&img);

    assert_eq!(&sec[510..512], &[0x55, 0xAA], "no boot signature");
    assert_eq!(
        u16::from_le_bytes([sec[11], sec[12]]),
        512,
        "bytes per sector is not the value main.rs passes"
    );
    assert_ne!(
        u16::from_le_bytes([sec[17], sec[18]]),
        0,
        "a FAT32 volume leaves the root entry count zero, so this is not one"
    );
    assert_eq!(sec[38], 0x29, "no extended boot signature at 38");
    assert_eq!(
        u32::from_le_bytes([sec[39], sec[40], sec[41], sec[42]]),
        AIOS_VOLUME_ID,
        "the volume serial is not the pinned AIOS constant"
    );
    assert_eq!(&sec[54..59], b"FAT16", "not the filesystem the tool claims");

    std::fs::remove_dir_all(&dir).expect("clean up the scratch directory");
}

/// The usage path, which is the only thing the tool does without writing.
#[test]
fn a_missing_argument_prints_usage_and_exits_one() {
    for args in [vec![], vec!["only-one.img".to_string()]] {
        let out = Command::new(mkdisk())
            .args(&args)
            .output()
            .expect("run mkdisk");
        assert_eq!(out.status.code(), Some(1), "args {args:?} did not exit 1");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("usage: mkdisk <output.img> <kernel.efi>"),
            "args {args:?} printed {err}"
        );
    }
}
