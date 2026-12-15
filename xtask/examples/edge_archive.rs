//! Offline example for the AIOS VFS. stdin and stdout contain Edge1 text only.
//! The exFAT volume is created in memory. No file, mount or device argument.
#![cfg_attr(target_os = "none", no_std)]
#![forbid(unsafe_code)]

extern crate alloc;
#[path = "../../user/m1_rt_ctrl/src/timing.rs"]
pub mod timing;
#[path = "../../user/m1_rt_ctrl/src/trace.rs"]
pub mod trace;
#[path = "edge_replay/analysis.rs"]
pub mod analysis;
#[path = "edge_replay/archive.rs"]
pub mod archive;

#[cfg(not(target_os = "none"))]
fn main() {
    if let Err(error) = host::run() {
        eprintln!("edge-archive: {error}");
        std::process::exit(2);
    }
}

#[cfg(not(target_os = "none"))]
mod host {
    use super::archive;
    use aios_exfat::ExFatFilesystem;
    use aios_storage_block::{BlockDevice, BlockError, BlockInfo, MemoryBlock, SyncError};
    use std::io::{self, Read, Write};
    use std::sync::{Arc, Mutex};

    #[derive(Clone)]
    pub struct Volume(Arc<Mutex<MemoryBlock>>);

    impl BlockDevice for Volume {
        fn info(&self) -> BlockInfo {
            self.0.lock().unwrap().info()
        }

        fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), BlockError> {
            self.0.lock().unwrap().read_sector(lba, out)
        }

        fn write_sector(&mut self, lba: u64, data: &[u8]) -> Result<(), BlockError> {
            self.0.lock().unwrap().write_sector(lba, data)
        }

        fn flush(&mut self) -> Result<(), SyncError> {
            self.0.lock().unwrap().flush()
        }
    }

    impl Volume {
        pub fn empty() -> Self {
            let dev = aios_exfat::format::format(9, 3, 512, 0x4544_4731);
            Self(Arc::new(Mutex::new(dev)))
        }

        pub fn open(&self) -> Result<ExFatFilesystem, String> {
            ExFatFilesystem::open(Box::new(self.clone())).map_err(|e| format!("open: {e:?}"))
        }

        // Rebuild the device from raw sector contents. Preserve no open
        // handles, filesystem state, directory index or cached block objects.
        pub fn reopen(self) -> Result<Self, String> {
            let raw = Arc::try_unwrap(self.0).map_err(|_| "volume still open")?
                .into_inner().map_err(|_| "volume error")?.bytes().to_vec();
            Ok(Self(Arc::new(Mutex::new(MemoryBlock::new(raw, 512)))))
        }
    }

    pub fn run() -> Result<(), String> {
        if std::env::args_os().len() != 1 {
            return Err("expected one capture on stdin, no arguments".into());
        }
        let mut input = Vec::new();
        io::stdin().lock().take(archive::MAX_BYTES as u64 + 1).read_to_end(&mut input)
            .map_err(|e| e.to_string())?;
        if input.len() > archive::MAX_BYTES {
            return Err("segment exceeds 1 MiB".into());
        }
        let mut buf = vec![0u8; archive::MAX_BYTES];
        let volume = Volume::empty();
        let slot = {
            let mut fs = volume.open()?;
            archive::append(&mut fs, &input, &mut buf).map_err(|e| format!("stage: {e:?}"))?
        };
        buf.fill(0);
        let fresh = volume.reopen()?;
        let mut fs = fresh.open()?;
        let recovered = archive::recover(&mut fs, &mut buf).map_err(|e| format!("read: {e:?}"))?;
        let capture = recovered.capture;
        if capture.slot != slot || recovered.staged != 0 || buf[..capture.len] != input {
            return Err("reopened file differs".into());
        }
        io::stdout().lock().write_all(&buf[..capture.len]).map_err(|e| e.to_string())?;
        eprintln!("EDGE_VFS_RECOVERED slot={slot} outputs={} bytes={} checksum={:016x}",
            capture.report.count, capture.len, capture.report.checksum);
        Ok(())
    }
}

#[cfg(test)]
#[path = "edge_replay/archive_tests.rs"]
mod tests;
