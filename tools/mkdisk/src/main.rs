use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::Path;

use fatfs::{FileSystem, FormatVolumeOptions, FsOptions};

/// The one size this tool writes, and it is small enough to decide the FAT
/// type: `format_volume` derives it from the cluster count, and FAT32 starts at
/// 65525 clusters, so this volume is FAT16. `tests/reproducible_image.rs` reads
/// the header back, so enlarging this past the threshold fails the suite until
/// the label in the message at the end of `main` moves with it.
const IMG_SIZE: u64 = 48 * 1024 * 1024;
/// Fixed volume serial, so the image does not carry a build timestamp.
const AIOS_VOLUME_ID: u32 = 0x4149_4f53; // "AIOS"

/// R9: a `TimeProvider` that always reports the DOS epoch (1980-01-01
/// 00:00:00). fatfs' own default calls `chrono::Local::now()` for every
/// directory entry it writes, which is what kept the image from being
/// reproducible. `DefaultTimeProvider` is `pub(crate)` upstream, so we
/// supply our own.
#[derive(Debug)]
struct FixedTimeProvider;

static FIXED_TIME: FixedTimeProvider = FixedTimeProvider;

impl fatfs::TimeProvider for FixedTimeProvider {
    fn get_current_date(&self) -> fatfs::Date {
        fatfs::Date {
            year: 1980,
            month: 1,
            day: 1,
        }
    }

    fn get_current_date_time(&self) -> fatfs::DateTime {
        fatfs::DateTime {
            date: self.get_current_date(),
            time: fatfs::Time {
                hour: 0,
                min: 0,
                sec: 0,
                millis: 0,
            },
        }
    }
}

const SECTOR_SIZE: u64 = 512;

fn usage() -> ! {
    eprintln!("usage: mkdisk <output.img> <kernel.efi>");
    std::process::exit(1)
}

fn main() {
    let mut args = std::env::args().skip(1);
    let out = match args.next() {
        Some(o) => o,
        None => usage(),
    };
    let efi = match args.next() {
        Some(e) => e,
        None => usage(),
    };

    let path = Path::new(&out);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap_or(());
    }

    let f = File::create(&out).expect("create image");
    f.set_len(IMG_SIZE).expect("size image");
    drop(f);

    let disk = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&out)
        .expect("open image");

    let mut disk = disk;
    // R9: the image must be reproducible. fatfs derives a volume serial from
    // the wall clock when one is not supplied, and stamps every directory
    // entry with the current time, so two builds of an identical kernel
    // produced three different disk_sha256 values. Pin both.
    let opts = FormatVolumeOptions::new()
        .bytes_per_sector(SECTOR_SIZE as u16)
        .volume_id(AIOS_VOLUME_ID);
    fatfs::format_volume(&mut disk, opts).expect("format volume as FAT16");

    let fs = FileSystem::new(&mut disk, FsOptions::new().time_provider(&FIXED_TIME))
        .expect("open filesystem");
    let root = fs.root_dir();

    let efi_dir = root.create_dir("EFI").expect("create /EFI");
    let boot_dir = efi_dir.create_dir("BOOT").expect("create /EFI/BOOT");

    let mut src = File::open(&efi).expect("open kernel.efi");
    let mut dst = boot_dir
        .create_file("BOOTX64.EFI")
        .expect("create BOOTX64.EFI");
    std::io::copy(&mut src, &mut dst).expect("copy kernel.efi");
    dst.flush().expect("flush boot file");

    let _ = write!(dst, "");
    println!(
        "wrote {} <- {} (FAT16, {} MiB)",
        out,
        efi,
        IMG_SIZE / 1024 / 1024
    );
}
