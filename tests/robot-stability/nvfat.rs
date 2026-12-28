//! Add only fixed upstream licensing and driver metadata to the already
//! formatted volume. Use the same fixed time provider as AIOS mkdisk.
use std::{fs, io::Write, path::Path};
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


fn main() {
    let args = std::env::args_os().skip(1).collect::<Vec<_>>();
    assert_eq!(args.len(), 9);
    let f = fs::OpenOptions::new().read(true).write(true).open(&args[0]).unwrap();
    assert_eq!(f.metadata().unwrap().len(), 48 * 1024 * 1024);
    let fs = fatfs::FileSystem::new(f, fatfs::FsOptions::new().time_provider(&FIXED_TIME)).unwrap();
    {
        let root = fs.root_dir();
        assert!(root.open_dir("NVDRIVER").is_err());
        let dest = root.create_dir("NVDRIVER").unwrap();
        for (name, path) in ["DRIVER.TXT", "LICENSE", "NOTICE.txt", "gsp-booter-tu10x-mit.txt",
                             "gsp-rm-boot-620-mit.txt", "gsp-rm-boot-ga102-mit.txt",
                             "gsp-rm-boot-tu10x-mit.txt", "supported-gpus.txt"].iter().zip(&args[1..]) {
            assert_eq!(Path::new(path).file_name().unwrap(), *name);
            let bytes = fs::read(path).unwrap();
            assert!(!bytes.is_empty() && bytes.len() < 128 * 1024);
            let mut file = dest.create_file(name).unwrap();
            file.write_all(&bytes).unwrap();
            file.flush().unwrap();
        }
    }
    fs.unmount().unwrap();
}
