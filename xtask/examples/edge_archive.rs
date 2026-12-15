//! Offline AIOS VFS example. Edge1 text or explicit compact binary I/O.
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
#[path = "edge_replay/compact.rs"]
pub mod compact;
#[path = "edge_replay/observer.rs"]
pub mod observer;

#[cfg(not(target_os = "none"))]
#[path = "edge_replay/observer_host.rs"]
mod observer_host;

#[cfg(test)]
#[path = "edge_replay/observer_tests.rs"]
mod observer_tests;

#[cfg(not(target_os = "none"))]
fn main() {
    if let Err(error) = host::run() {
        eprintln!("edge-archive: {error}");
        std::process::exit(2);
    }
}

#[cfg(not(target_os = "none"))]
mod host {
    use super::{analysis::Check, archive, compact, trace::LINE_CAP};
    use aios_exfat::ExFatFilesystem;
    use aios_storage_block::{BlockDevice, BlockError, BlockInfo, MemoryBlock, SyncError};
    use std::io::{self, BufRead, BufWriter, Read, Write};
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

        pub fn packed() -> Self {
            // 1152 four-KiB clusters, enough for one full four-MiB log and metadata.
            let dev = aios_exfat::format::format(9, 3, 1152, 0x5041_434b);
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

    pub fn encode_from(mut reader: impl BufRead, dst: &mut [u8]) -> Check<usize> {
        let mut line = Vec::with_capacity(LINE_CAP + 1);
        compact::encode(|buf| {
            line.clear();
            let len = (&mut reader).take(LINE_CAP as u64 + 1)
                .read_until(b'\n', &mut line).map_err(|_| "input read failed")?;
            buf.get_mut(..len).ok_or("oversized line")?.copy_from_slice(&line);
            Ok(len)
        }, dst)
    }

    pub fn restore_to(bytes: &[u8], mut output: impl Write) -> Check<()> {
        compact::restore(bytes, |tag, values, crlf| {
            output.write_all(tag.as_bytes()).map_err(|_| "output failed")?;
            for value in values {
                write!(output, " {value}").map_err(|_| "output failed")?;
            }
            output.write_all(if crlf { b"\r\n" } else { b"\n" }).map_err(|_| "output failed")
        })?;
        output.flush().map_err(|_| "flush failed")
    }

    fn compact_round_trip(binary: bool) -> Result<(), String> {
        let mut packed = vec![0; compact::LIMIT];
        let len = encode_from(io::stdin().lock(), &mut packed)?;
        let mut buf = vec![0; len];
        let volume = Volume::packed();
        let slot = {
            let mut fs = volume.open()?;
            archive::append_compact(&mut fs, &packed[..len], &mut buf)
                .map_err(|e| format!("compact stage: {e:?}"))?
        };
        buf.fill(0);
        let fresh = volume.reopen()?;
        let mut fs = fresh.open()?;
        let recovered = archive::recover_compact(&mut fs, &mut buf)
            .map_err(|e| format!("compact reopen: {e:?}"))?;
        let capture = recovered.capture;
        if capture.slot != slot || recovered.staged != 0
            || capture.len != len || buf != packed[..len]
        {
            return Err("reopened compact file differs".into());
        }
        let mut out = BufWriter::new(io::stdout().lock());
        if binary {
            out.write_all(&buf).and_then(|_| out.flush()).map_err(|e| e.to_string())?;
        } else {
            restore_to(&buf, out)?;
        }
        eprintln!("EDGE_PACKED slot={slot} outputs={} bytes={len} checksum={:016x}",
            capture.report.count, capture.report.checksum);
        Ok(())
    }

    fn unpack() -> Result<(), String> {
        let mut bytes = Vec::with_capacity(compact::LIMIT + 1);
        io::stdin().lock().take(compact::LIMIT as u64 + 1).read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        restore_to(&bytes, BufWriter::new(io::stdout().lock())).map_err(String::from)
    }

    pub fn run() -> Result<(), String> {
        let mut args = std::env::args_os().skip(1);
        if let Some(arg) = args.next() {
            if let Some(mode @ ("--observe" | "--check-observations")) = arg.to_str() {
                let count = crate::observer_host::windows(args.next())?;
                if args.next().is_some() {
                    return Err("too many arguments".into());
                }
                return if mode == "--observe" {
                    crate::observer_host::run(count)
                } else {
                    crate::observer_host::check(count)
                };
            }
            if args.next().is_some() {
                return Err("too many arguments".into());
            }
            return match arg.to_str() {
                Some("--compact") => compact_round_trip(false),
                Some("--pack") => compact_round_trip(true),
                Some("--unpack") => unpack(),
                _ => Err("expected no arguments, --compact, --pack, --unpack, --observe or --check-observations".into()),
            };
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

#[cfg(test)]
#[path = "edge_replay/compact_tests.rs"]
mod compact_tests;

#[cfg(all(test, target_os = "linux"))]
#[path = "edge_replay/resilience.rs"]
mod resilience;
