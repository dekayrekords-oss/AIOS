//! On-device filesystem gate: known bytes, through real VirtIO + block +
//! filesystem + VFS.
//!
//! The harness attaches a third virtio-blk function (device index 2 in QEMU's
//! own enum and — exactly as the block probe relies on — in this machine's PCI
//! enumeration) carrying a fixture volume built with the project's **own**
//! drivers: FAT32 via `aios_fatfs` (`xtask/src/fatfs_fixture.rs`, marker in
//! BPB-reserved bytes 90..98 of LBA0) or exFAT via `aios_exfat`
//! (`xtask/src/exfat_fixture.rs`, marker in boot-reserved bytes 113..120).
//! LBA0 tells the gate which driver to mount, so the same kernel image runs
//! the gate against either filesystem side by side. `probe::run` hands
//! everything at index >= 2 over to this module.
//!
//! When a fixture device is present this module:
//!
//! 1. verifies, through the real virtio path, that the function is read-only
//!    and that its LBA0 carries the fixture marker — the driver cannot conjure
//!    that byte, so it proves the device really is the fixture the harness
//!    built;
//! 2. shows the read-only refusal path spend no DMA frame: two warmup reads
//!    plus a refused write must leave the pool exactly where it started, and a
//!    re-read must show the medium untouched;
//! 3. hands the port to `aios_fatfs` via [`super::blockdev::BlockPortDevice`],
//!    mounts it at `/data`, and reads the fixture's known files **in full**
//!    through the VFS layer — a nested directory (`docs/wip/NOTES.TXT`), a
//!    small file (`README.TXT`), and two multi-cluster files, one of which
//!    (`SCAT.TXT`) the fixture build forced to a provably sparse cluster chain;
//! 4. attempts to create and to truncate through the read-only mount and
//!    requires `VfsError::ReadOnly` for both.
//!
//! Everything above is an `[FS]` diagnostic and emits no `[TEST:*]` marker, so
//! the classically calibrated suite count is unchanged. The verdict line is
//! `[FS:FAIL]`, which `xtask/src/protocol.rs::fatal_kernel_line` treats as
//! fatal; a machine without a fixture device prints the skip note and is not a
//! failure (that is the normal state of the virtio/smp2 profiles). Allocation
//! refusals at the diagnostic boxing/listing boundaries also log a skip.
//!
//! The DMA-pool balance *after* the filesystem is unreachable from here — the
//! port is owned by the filesystem by then — so the allocation-balance
//! evidence is taken before handoff (warmup reads + refused write) and the
//! filesystem-level allocation symmetry is host-tested in `aios_fatfs`.

use aios_vfs::{FileSystem, MountTable, OpenFlags, Path, VfsError};

use super::adapter::BlockPort;
use super::blockdev::BlockPortDevice;

/// A failed diagnostic allocation must not become a fatal fixture verdict.
/// On refusal the value is dropped normally, just as on an open failure.
fn diagnostic_box<T>(index: usize, stage: &str, value: T) -> Option<alloc::boxed::Box<T>> {
    match super::boot_alloc::try_box(value) {
        Ok(value) => Some(value),
        Err(_) => {
            crate::kprintln!("[FS] dev{}: skip: allocation refused for {}", index, stage);
            None
        }
    }
}

/// STORAGE-2: cumulative sector-read counter for the exFAT fixture device,
/// so the guest tier test can prove a warm (RAM-tier) model load issues ZERO
/// backing reads while the cold one does. Incremented by CountingDevice.
pub static EXFAT_READ_SECTORS: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

pub fn exfat_read_sectors() -> u64 {
    EXFAT_READ_SECTORS.load(core::sync::atomic::Ordering::SeqCst)
}

/// BlockDevice wrapper that counts sector reads — the backing-read
/// observability the STORAGE-2 tier proof needs.
struct CountingDevice {
    inner: BlockPortDevice,
}

impl aios_storage_block::BlockDevice for CountingDevice {
    fn read_only(&self) -> bool {
        self.inner.read_only()
    }

    fn info(&self) -> aios_storage_block::BlockInfo {
        self.inner.info()
    }
    fn read_sector(
        &mut self,
        lba: u64,
        out: &mut [u8],
    ) -> Result<(), aios_storage_block::BlockError> {
        EXFAT_READ_SECTORS.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
        self.inner.read_sector(lba, out)
    }
    fn write_sector(
        &mut self,
        lba: u64,
        data: &[u8],
    ) -> Result<(), aios_storage_block::BlockError> {
        self.inner.write_sector(lba, data)
    }
    fn flush(&mut self) -> Result<(), aios_storage_block::SyncError> {
        self.inner.flush()
    }
}
use super::virtio_pci::VirtioPciDevice;

/// LBA of the fixture boot sector.
const FIXTURE_SECTOR: u64 = 0;
/// Expected sector size of the fixture medium (mirrors the fixture spec).
const FIXTURE_SECTOR_SIZE: usize = 512;

/// STORAGE-2: floor for the RAM-tier budget derived from free physical
/// memory (1/4 of free, at least 16 MiB so a multi-MiB model still fits).
const TIER_BUDGET_FLOOR: u64 = 16 * 1024 * 1024;

/// Marker the harness bakes into BPB-reserved bytes 90..98 of LBA0.
/// Mirrored from `xtask/src/fatfs_fixture.rs::FIXTURE_MAGIC`.
const FIXTURE_MAGIC: &[u8; 8] = b"AIOFIX1\0";
/// Marker the harness stamps into the exFAT boot sector's reserved bytes
/// 113..120 of LBA0 (main and backup). Mirrored from
/// `aios_exfat::format::FIXTURE_MARKER` / `xtask/src/exfat_fixture.rs`.
const EXFAT_FIXTURE_MARKER: &[u8; 7] = b"AIOEXF1";

/// Which fixture filesystem a device carries, sniffed from LBA0.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum FixtureKind {
    Fat32,
    ExFat,
}

impl FixtureKind {
    fn sniff(sector: &[u8]) -> Option<FixtureKind> {
        if &sector[90..98] == FIXTURE_MAGIC {
            Some(FixtureKind::Fat32)
        } else if &sector[3..11] == b"EXFAT   " && &sector[113..120] == EXFAT_FIXTURE_MARKER {
            Some(FixtureKind::ExFat)
        } else {
            None
        }
    }

    /// The LBA0 bytes that must be intact after the refused write.
    fn marker_ok(self, sector: &[u8]) -> bool {
        match self {
            FixtureKind::Fat32 => &sector[90..98] == FIXTURE_MAGIC,
            FixtureKind::ExFat => {
                &sector[3..11] == b"EXFAT   " && &sector[113..120] == EXFAT_FIXTURE_MARKER
            }
        }
    }

    fn name(self) -> &'static str {
        match self {
            FixtureKind::Fat32 => "FAT32",
            FixtureKind::ExFat => "exFAT",
        }
    }
}

/// Expected fixture contents. Mirrored from `xtask/src/fatfs_fixture.rs`.
const README_EXPECTED: &[u8] = b"hello from the fixture\n";
const NOTES_EXPECTED: &[u8] = b"wip notes\n";
/// Known length of the two multi-cluster fixture files.
const FIXTURE_FILE_LEN: usize = 5000;

macro_rules! path_or_skip {
    ($index:expr, $path:expr, $ret:expr) => {
        match Path::parse($path) {
            Ok(path) => path,
            Err(VfsError::AllocationRefused) => {
                crate::kprintln!("[FS] dev{}: skip: allocation refused for path", $index);
                return $ret;
            }
            Err(error) => {
                crate::kprintln!("[FS:FAIL] dev{}: invalid diagnostic path: {:?}", $index, error);
                return $ret;
            }
        }
    };
}

/// The fixture payload pattern: `pattern[i] == (i & 0xff)`, 5000 bytes.
fn pattern_ok(buf: &[u8]) -> bool {
    buf.len() == FIXTURE_FILE_LEN && buf.iter().enumerate().all(|(i, b)| *b == (i & 0xff) as u8)
}

/// Read a whole file through a resolved mount. `cap` guards the read loop
/// against a runaway filesystem: a reader that reports more than the fixture
/// ever wrote is not verification. The close is part of the read, so a
/// flush fault on the medium comes back the same way a read fault does.
fn slurp(
    fs: &mut dyn FileSystem,
    path: &Path,
    cap: usize,
) -> Result<alloc::vec::Vec<u8>, VfsError> {
    super::boot_alloc::slurp_with_reserve(fs, path, cap, |out, n| {
        out.try_reserve(n).map_err(|_| ())
    })
}

/// Run the gate for one fixture device. Diagnostic allocation refusals log
/// `[FS]` skips; other failures print `[FS:FAIL]`, which `xtask` treats as fatal.
fn gate(index: usize, pci: VirtioPciDevice) {
    // Record this device's MMIO windows before touching it: a syscall-time
    // read (this checkpoint's whole point) runs on whichever process is
    // current, whose page table does not otherwise include a PCI BAR. See
    // `fileio::STORAGE_MMIO`'s doc comment.
    crate::fileio::record_mmio_windows(&[
        (pci.common.base, pci.common.len),
        (pci.notify.base, pci.notify.len),
        (pci.isr.base, pci.isr.len),
        (pci.device_cfg.base, pci.device_cfg.len),
    ]);

    let mut port = match BlockPort::attach_on(pci) {
        Ok(p) => p,
        Err(e) => {
            crate::kprintln!("[FS:FAIL] dev{}: attach failed: {:?}", index, e);
            return;
        }
    };

    if !port.read_only() {
        crate::kprintln!(
            "[FS:FAIL] dev{}: fixture device must be attached read-only, negotiated read_only={}",
            index,
            port.read_only()
        );
        return;
    }
    if port.sector_size() as usize != FIXTURE_SECTOR_SIZE {
        crate::kprintln!(
            "[FS:FAIL] dev{}: fixture assumes {}B sectors, device reports {}",
            index,
            FIXTURE_SECTOR_SIZE,
            port.sector_size()
        );
        return;
    }

    let pool_before = port.free_buffers();
    let mut sector = [0u8; FIXTURE_SECTOR_SIZE];
    // Warmup: the same sector read twice, then a refused write, then the pool
    // must be exactly where it started. The frame lifecycle the asynchronous
    // path drives is the one this exercises, so a leak here fails the gate
    // before any filesystem code runs.
    match port.read_blocking(FIXTURE_SECTOR, &mut sector) {
        Ok(()) => {}
        Err(e) => {
            crate::kprintln!("[FS:FAIL] dev{}: LBA0 read failed: {:?}", index, e);
            return;
        }
    }
    // Sniff which fixture filesystem this device carries: the FAT32 marker
    // in BPB-reserved bytes, or the exFAT marker in boot-reserved bytes.
    let kind = match FixtureKind::sniff(&sector) {
        Some(k) => k,
        None => {
            crate::kprintln!(
                "[FS:FAIL] dev{}: no known fixture marker at LBA0 (FAT32 bytes 90..98, exFAT bytes 113..120; got {:02x?})",
                index,
                &sector[0..16]
            );
            return;
        }
    };
    crate::kprintln!(
        "[FS] dev{}: {} fixture marker ok at LBA0",
        index,
        kind.name()
    );
    match port.read_blocking(FIXTURE_SECTOR, &mut sector) {
        Ok(()) => {}
        Err(e) => {
            crate::kprintln!("[FS:FAIL] dev{}: LBA0 re-read failed: {:?}", index, e);
            return;
        }
    }

    // The read-only function must refuse a valid write before any DMA frame
    // is spent, exactly as the block probe argues for the scratch disks.
    let mut probe_bytes = [0u8; FIXTURE_SECTOR_SIZE];
    for (i, b) in probe_bytes.iter_mut().enumerate() {
        *b = ((i as u32).wrapping_mul(31).wrapping_add(0xC4) & 0xFF) as u8;
    }
    match port.try_write(FIXTURE_SECTOR, 1, &probe_bytes) {
        Ok(_) => {
            crate::kprintln!(
                "[FS:FAIL] dev{}: fixture (read-only) ACCEPTED a write",
                index
            );
            return;
        }
        Err(_) => crate::kprintln!(
            "[FS] dev{}: write to fixture RO device refused (no DMA frame spent)",
            index
        ),
    }
    match port.read_blocking(FIXTURE_SECTOR, &mut sector) {
        Ok(()) if kind.marker_ok(&sector) => {}
        Ok(()) => {
            crate::kprintln!("[FS:FAIL] dev{}: medium changed after refused write", index);
            return;
        }
        Err(e) => {
            crate::kprintln!(
                "[FS:FAIL] dev{}: LBA0 re-read after refusal failed: {:?}",
                index,
                e
            );
            return;
        }
    }

    let pool_after = port.free_buffers();
    if pool_after != pool_before {
        crate::kprintln!(
            "[FS:FAIL] dev{}: DMA frames leaked before handoff: {}/{} free",
            index,
            pool_after,
            pool_before
        );
        return;
    }
    crate::kprintln!(
        "[FS] dev{}: warmup+refusal reclaimed {}/{} buffers; medium re-read intact",
        index,
        pool_after,
        pool_before
    );

    // Hand the port over: adapter -> sniffed filesystem -> VFS mount. The
    // same kernel image mounts either fixture, side by side.
    let mount_path = path_or_skip!(index, "/data", ());
    let mut mt = MountTable::new();
    let reservation = match mt.prepare_mount(&mount_path) {
        Ok(reservation) => reservation,
        Err(error) => {
            crate::kprintln!("[FS] dev{}: skip: mount refused: {:?}", index, error);
            return;
        }
    };
    let dev = BlockPortDevice::new(port);
    let fs: alloc::boxed::Box<dyn FileSystem> = match kind {
        FixtureKind::Fat32 => {
            let dev = match diagnostic_box(index, "FAT32 block device", dev) {
                Some(dev) => dev,
                None => return,
            };
            match aios_fatfs::FatFilesystem::open(dev) {
                Ok(fs) => match diagnostic_box(index, "FAT32 filesystem", fs) {
                    Some(fs) => fs,
                    None => return,
                },
                Err(VfsError::AllocationRefused) => {
                    crate::kprintln!("[FS] dev{}: skip: allocation refused opening FAT32", index);
                    return;
                }
                Err(e) => {
                    crate::kprintln!("[FS:FAIL] dev{}: FAT32 open failed: {:?}", index, e);
                    return;
                }
            }
        }
        FixtureKind::ExFat => {
            let dev = CountingDevice { inner: dev };
            let dev = match diagnostic_box(index, "exFAT counting block device", dev) {
                Some(dev) => dev,
                None => return,
            };
            let free = crate::mm::pmm::free_pages() * crate::mm::pmm::PAGE_SIZE;
            let budget = (free / 4).max(TIER_BUDGET_FLOOR) as usize;
            crate::kprintln!("[FS] dev{}: STORAGE-2 tier budget {} MiB (free {} MiB / 4, floor {} MiB)", index, budget / (1024 * 1024), free / (1024 * 1024), TIER_BUDGET_FLOOR / (1024 * 1024));
            let fs = match super::boot_alloc::try_box_construct(|| {
                aios_exfat::ExFatFilesystem::open(dev)
                    .map(|fs| aios_exfat::TieredFs::new(fs, budget))
            }) {
                Ok(fs) => fs,
                Err(super::boot_alloc::ConstructError::AllocationRefused)
                | Err(super::boot_alloc::ConstructError::Open(VfsError::AllocationRefused)) => {
                    crate::kprintln!("[FS] dev{}: skip: allocation refused opening exFAT", index);
                    return;
                }
                Err(super::boot_alloc::ConstructError::Open(e)) => {
                    crate::kprintln!("[FS:FAIL] dev{}: exFAT open failed: {:?}", index, e);
                    return;
                }
            };
            fs
        }
    };
    reservation.publish(fs);
    if matches!(kind, FixtureKind::ExFat) {
        crate::fileio::set_data_mount_tiered(true);
    }
    crate::kprintln!("[FS] dev{}: {} mounted at /data", index, kind.name());

    let r = match mt.resolve(&path_or_skip!(index, "/data/README.TXT", ())) {
        Ok(r) => r,
        Err(VfsError::AllocationRefused) => {
            crate::kprintln!("[FS] dev{}: skip: allocation refused resolving path", index);
            return ();
        }
        Err(e) => {
            crate::kprintln!(
                "[FS:FAIL] dev{}: resolve /data/README.TXT failed: {:?}",
                index,
                e
            );
            return;
        }
    };
    let readme = match slurp(r.fs, &r.sub, README_EXPECTED.len()) {
        Ok(v) => v,
        Err(VfsError::AllocationRefused) => {
            crate::kprintln!("[FS] dev{}: skip: allocation refused reading fixture", index);
            return;
        }
        Err(e) => {
            crate::kprintln!(
                "[FS:FAIL] dev{}: read /data/README.TXT failed: {:?}",
                index,
                e
            );
            return;
        }
    };
    if readme != README_EXPECTED {
        crate::kprintln!(
            "[FS:FAIL] dev{}: README.TXT mismatch ({} bytes, expected {})",
            index,
            readme.len(),
            README_EXPECTED.len()
        );
        return;
    }
    crate::kprintln!(
        "[FS] dev{}: README.TXT read through VFS: {} bytes, content ok",
        index,
        readme.len()
    );

    let r = match mt.resolve(&path_or_skip!(index, "/data/docs/wip/NOTES.TXT", ())) {
        Ok(r) => r,
        Err(VfsError::AllocationRefused) => {
            crate::kprintln!("[FS] dev{}: skip: allocation refused resolving path", index);
            return ();
        }
        Err(e) => {
            crate::kprintln!(
                "[FS:FAIL] dev{}: resolve /data/docs/wip/NOTES.TXT failed: {:?}",
                index,
                e
            );
            return;
        }
    };
    let notes = match slurp(r.fs, &r.sub, NOTES_EXPECTED.len()) {
        Ok(v) => v,
        Err(VfsError::AllocationRefused) => {
            crate::kprintln!("[FS] dev{}: skip: allocation refused reading fixture", index);
            return;
        }
        Err(e) => {
            crate::kprintln!(
                "[FS:FAIL] dev{}: read /data/docs/wip/NOTES.TXT failed: {:?}",
                index,
                e
            );
            return;
        }
    };
    if notes != NOTES_EXPECTED {
        crate::kprintln!(
            "[FS:FAIL] dev{}: NOTES.TXT mismatch ({} bytes, expected {})",
            index,
            notes.len(),
            NOTES_EXPECTED.len()
        );
        return;
    }
    crate::kprintln!(
        "[FS] dev{}: docs/wip/NOTES.TXT read through VFS (nested dir): {}, content ok",
        index,
        notes.len()
    );

    let data = slurp_mounted(&mut mt, &path_or_skip!(index, "/data/DATA.BIN", ()), FIXTURE_FILE_LEN, index);
    if !data {
        return;
    }
    crate::kprintln!(
        "[FS] dev{}: DATA.BIN read through VFS: {} bytes, pattern ok",
        index,
        FIXTURE_FILE_LEN
    );

    let scat = slurp_mounted(&mut mt, &path_or_skip!(index, "/data/SCAT.TXT", ()), FIXTURE_FILE_LEN, index);
    if !scat {
        return;
    }
    crate::kprintln!(
        "[FS] dev{}: SCAT.TXT (sparse cluster chain) read through VFS: {} bytes, pattern ok",
        index,
        FIXTURE_FILE_LEN
    );

    {
        let r = match mt.resolve(&path_or_skip!(index, "/data", ())) {
            Ok(r) => r,
            Err(VfsError::AllocationRefused) => {
                crate::kprintln!("[FS] dev{}: skip: allocation refused resolving path", index);
                return ();
            }
            Err(e) => {
                crate::kprintln!("[FS:FAIL] dev{}: resolve /data failed: {:?}", index, e);
                return;
            }
        };
        let entries = match r.fs.read_dir(&r.sub) {
            Ok(e) => e,
            Err(VfsError::AllocationRefused) => {
                crate::kprintln!("[FS] dev{}: skip: allocation refused listing /data", index);
                return;
            }
            Err(e) => {
                crate::kprintln!("[FS:FAIL] dev{}: read_dir /data failed: {:?}", index, e);
                return;
            }
        };
        for want in ["README.TXT", "DATA.BIN", "SCAT.TXT", "DOCS"] {
            if !entries.iter().any(|entry| entry.name == want) {
                crate::kprintln!(
                    "[FS:FAIL] dev{}: root listing missing {} ({} entries)",
                    index,
                    want,
                    entries.len()
                );
                return;
            }
        }
        crate::kprintln!(
            "[FS] dev{}: root listing has {} entries, fixture names all present",
            index,
            entries.len()
        );
    }

    // Read-only refusals at the VFS layer, on the same mount the reads went
    // through: create a new file, and truncate an existing one.
    //
    // Read-only is enforced at the *block* layer: the adapter refuses
    // `write_sector` with `WriteError`, and the FAT reader maps a block write
    // failure up to `VfsError::Io`. Either `ReadOnly` or `Io` is therefore the
    // honest signature that the medium rejected the write — the fatal case is
    // an `Ok`, which would mean the read-only guarantee leaked. The exact
    // variant is reported so the log says which layer refused.
    {
        let r = match mt.resolve(&path_or_skip!(index, "/data", ())) {
            Ok(r) => r,
            Err(VfsError::AllocationRefused) => {
                crate::kprintln!("[FS] dev{}: skip: allocation refused resolving path", index);
                return ();
            }
            Err(e) => {
                crate::kprintln!(
                    "[FS:FAIL] dev{}: resolve /data (create) failed: {:?}",
                    index,
                    e
                );
                return;
            }
        };
        match r.fs.open(&path_or_skip!(index, "NEW.TXT", ()), OpenFlags::CREATE) {
            Err(e @ (VfsError::ReadOnly | VfsError::Io)) => {
                crate::kprintln!(
                    "[FS] dev{}: create on read-only mount refused {:?}",
                    index,
                    e
                );
            }
            Err(VfsError::AllocationRefused) => {
                crate::kprintln!("[FS] dev{}: skip: allocation refused during filesystem operation", index);
                return ();
            }
            Err(e) => {
                crate::kprintln!(
                    "[FS:FAIL] dev{}: create refused with an unexpected error: {:?}",
                    index,
                    e
                );
                return;
            }
            Ok(_) => {
                crate::kprintln!("[FS:FAIL] dev{}: create on read-only mount ACCEPTED", index);
                return;
            }
        }
    }
    {
        let r = match mt.resolve(&path_or_skip!(index, "/data/README.TXT", ())) {
            Ok(r) => r,
            Err(VfsError::AllocationRefused) => {
                crate::kprintln!("[FS] dev{}: skip: allocation refused resolving path", index);
                return ();
            }
            Err(e) => {
                crate::kprintln!(
                    "[FS:FAIL] dev{}: resolve /data/README.TXT (truncate) failed: {:?}",
                    index,
                    e
                );
                return;
            }
        };
        match r.fs.open(&r.sub, OpenFlags::TRUNCATE) {
            Err(e @ (VfsError::ReadOnly | VfsError::Io)) => {
                crate::kprintln!(
                    "[FS] dev{}: truncate on read-only mount refused {:?}",
                    index,
                    e
                );
            }
            Err(VfsError::AllocationRefused) => {
                crate::kprintln!("[FS] dev{}: skip: allocation refused during filesystem operation", index);
                return ();
            }
            Err(e) => {
                crate::kprintln!(
                    "[FS:FAIL] dev{}: truncate refused with an unexpected error: {:?}",
                    index,
                    e
                );
                return;
            }
            Ok(_) => {
                crate::kprintln!(
                    "[FS:FAIL] dev{}: truncate on read-only mount ACCEPTED",
                    index
                );
                return;
            }
        }
    }

    crate::kprintln!("[FS] dev{}: gate PASSED", index);

    // Keep this exact, already-proven mount alive for the kernel's
    // lifetime instead of dropping it here, so `SYS_FILE_OPEN`/`SYS_FILE_READ`
    // have a real, already-verified filesystem to resolve paths against.
    // See docs/USERFILE_READONLY_DESIGN.md.
    if let Err(error) = crate::fileio::install_mount(mt) {
        crate::kprintln!("[FS] dev{}: skip: primary mount install refused: {:?}", index, error);
        return;
    }
}

/// Resolve + slurp + pattern check for a fixture multi-cluster file, in the
/// affirmative-proof order: absence and mismatch are fatal here.
fn slurp_mounted(mt: &mut MountTable, mount_path: &Path, expect_len: usize, index: usize) -> bool {
    let r = match mt.resolve(mount_path) {
        Ok(r) => r,
        Err(VfsError::AllocationRefused) => {
            crate::kprintln!("[FS] dev{}: skip: allocation refused resolving path", index);
            return false;
        }
        Err(e) => {
            crate::kprintln!(
                "[FS:FAIL] dev{}: resolve {:?} failed: {:?}",
                index,
                mount_path.as_display(),
                e
            );
            return false;
        }
    };
    let bytes = match slurp(r.fs, &r.sub, expect_len) {
        Ok(v) => v,
        Err(VfsError::AllocationRefused) => {
            crate::kprintln!("[FS] dev{}: skip: allocation refused reading fixture", index);
            return false;
        }
        Err(e) => {
            crate::kprintln!(
                "[FS:FAIL] dev{}: read {:?} failed: {:?}",
                index,
                mount_path.as_display(),
                e
            );
            return false;
        }
    };
    if !pattern_ok(&bytes) {
        crate::kprintln!(
            "[FS:FAIL] dev{}: {:?} length/pattern mismatch ({} bytes, expected {})",
            index,
            mount_path.as_display(),
            bytes.len(),
            expect_len
        );
        return false;
    }
    true
}

/// Run the filesystem gate for every device the block probe handed over
/// (index >= 2). No fixture device is a normal machine, not a failure: that is
/// the state of the virtio/smp2 profiles.
pub fn run(devices: alloc::vec::Vec<(usize, VirtioPciDevice)>) {
    if devices.is_empty() {
        crate::kprintln!("[FS] no fixture device (index >= 2) on bus 0; gate skipped");
        return;
    }
    for (index, pci) in devices {
        // Index 2 is always the read-only fixture slot (the FAT32 one when
        // `virtio_fatfs` is on, the exFAT one when `virtio_exfat` is — the
        // gate sniffs LBA0 to tell them apart), and it always goes to
        // `gate`. Any higher index goes to `writable`, which sniffs LBA0:
        // an exFAT volume (`virtio_exfat_rw`, STORAGE-4) goes to the
        // writable-exFAT gate, anything else to `mount_writable`, the
        // disposable writable FAT32 volume for the persistent-write
        // checkpoint when `virtio_fatfs_rw` is on. Caveat, by convention
        // only: attachment order in `xtask/src/qemu.rs::build_qemu_args`
        // is fixed (block, block-ro, fatfs, fatfs_rw, exfat, exfat_rw), so
        // a hypothetical profile enabling both `virtio_fatfs` and
        // `virtio_exfat` without `virtio_fatfs_rw` would put the exFAT
        // disk at index 3, where `writable` sees a read-only device and
        // refuses to mount it — no shipped profile does that, and index 2
        // remains the fixture slot. The same convention
        // `storage::probe::run` already relies on separates the two
        // always-present scratch disks (indices 0/1) from everything
        // handed to this module.
        if index == 2 {
            gate(index, pci);
        } else {
            writable(index, pci);
        }
    }
}

/// Route a device at index > 2 to its arm of the filesystem gate. Attaches
/// the port once and sniffs LBA0: the `EXFAT   ` OEM name means a writable
/// exFAT volume (STORAGE-4 gate); anything else is assumed to be the
/// disposable writable FAT32 volume of the persistent-write checkpoint.
fn writable(index: usize, pci: VirtioPciDevice) {
    // Record this device's MMIO windows too -- see `fileio::STORAGE_MMIO`'s
    // doc comment (sized and written to hold more than one device's regions
    // precisely because of this second caller).
    crate::fileio::record_mmio_windows(&[
        (pci.common.base, pci.common.len),
        (pci.notify.base, pci.notify.len),
        (pci.isr.base, pci.isr.len),
        (pci.device_cfg.base, pci.device_cfg.len),
    ]);

    let mut port = match BlockPort::attach_on(pci) {
        Ok(p) => p,
        Err(e) => {
            crate::kprintln!("[FS] dev{}: writable-volume attach failed: {:?}", index, e);
            return;
        }
    };
    if port.read_only() {
        crate::kprintln!(
            "[FS] dev{}: expected a writable device but it negotiated read-only; not mounting",
            index
        );
        return;
    }
    let mut sector = [0u8; FIXTURE_SECTOR_SIZE];
    let is_exfat = port.sector_size() as usize == FIXTURE_SECTOR_SIZE
        && port.read_blocking(FIXTURE_SECTOR, &mut sector).is_ok()
        && &sector[3..11] == b"EXFAT   ";
    if is_exfat {
        exfat_rw_gate(index, pci, port);
    } else {
        mount_writable(index, port);
    }
}

/// Mount the disposable writable FAT32 volume (see
/// `docs/PERSISTENT_WRITE_DESIGN.md`) at `/wdata`, into the same
/// persistent `MountTable` the read-only fixture's `gate` already
/// installed. The port is attached and checked by `writable` (the
/// index > 2 dispatcher). Emits `[FS]` diagnostics only, like `gate` -- no
/// `[TEST:*]` marker, and a failure here does not fail the boot (a
/// machine without this device, or one whose read-only gate did not
/// itself succeed first, is a normal, not-a-failure configuration).
fn mount_writable(index: usize, port: BlockPort) {
    let dev = BlockPortDevice::new(port);
    let dev = match diagnostic_box(index, "writable FAT32 block device", dev) {
        Some(dev) => dev,
        None => return,
    };
    let fs = match aios_fatfs::FatFilesystem::open(dev) {
        Ok(fs) => fs,
        Err(VfsError::AllocationRefused) => {
            crate::kprintln!("[FS] dev{}: skip: allocation refused opening writable FAT32", index);
            return;
        }
        Err(e) => {
            crate::kprintln!(
                "[FS] dev{}: writable-volume FAT32 open failed: {:?}",
                index,
                e
            );
            return;
        }
    };
    let fs = match diagnostic_box(index, "writable FAT32 filesystem", fs) {
        Some(fs) => fs,
        None => return,
    };
    match crate::fileio::add_mount("/wdata", fs) {
        Ok(()) => crate::kprintln!("[FS] dev{}: writable FAT32 mounted at /wdata", index),
        Err(e) => crate::kprintln!("[FS] dev{}: add_mount failed: {}", index, e),
    }
}

// ------------------------------------------- writable exFAT gate (STORAGE-4)

/// Open the writable exFAT volume on `port` into a fresh gate-local mount
/// table at `/data`. Allocation refusal logs a skip and returns `None`;
/// other failures log `[FS:FAIL]` and return `None`.
fn open_exfat_rw(index: usize, port: BlockPort) -> Option<MountTable> {
    let mount_path = path_or_skip!(index, "/data", None);
    let mut mt = MountTable::new();
    let reservation = match mt.prepare_mount(&mount_path) {
        Ok(reservation) => reservation,
        Err(error) => {
            crate::kprintln!("[FS] dev{}: skip: mount refused: {:?}", index, error);
            return None;
        }
    };
    let dev = BlockPortDevice::new(port);
    let dev = diagnostic_box(index, "writable exFAT block device", dev)?;
    let free = crate::mm::pmm::free_pages() * crate::mm::pmm::PAGE_SIZE;
    let budget = (free / 4).max(TIER_BUDGET_FLOOR) as usize;
    crate::kprintln!("[FS] dev{}: STORAGE-2 tier budget {} MiB on writable exFAT (free {} MiB / 4)", index, budget / (1024 * 1024), free / (1024 * 1024));
    let fs = match super::boot_alloc::try_box_construct(|| {
        aios_exfat::ExFatFilesystem::open(dev)
            .map(|fs| aios_exfat::TieredFs::new(fs, budget))
    }) {
        Ok(fs) => fs,
        Err(super::boot_alloc::ConstructError::AllocationRefused)
        | Err(super::boot_alloc::ConstructError::Open(VfsError::AllocationRefused)) => {
            crate::kprintln!("[FS] dev{}: skip: allocation refused opening writable exFAT", index);
            return None;
        }
        Err(super::boot_alloc::ConstructError::Open(e)) => {
            crate::kprintln!("[FS:FAIL] dev{}: writable exFAT open failed: {:?}", index, e);
            return None;
        }
    };
    reservation.publish(fs);
    crate::kprintln!("[FS] dev{}: writable exFAT mounted (gate-local /data)", index);
    Some(mt)
}

/// Create `/data/<rel>` through VFS, write `payload`, close, then read the
/// file back through VFS and compare. `false` (after an `[FS:FAIL]`) on any
/// error.
fn rw_create_read(index: usize, mt: &mut MountTable, rel: &str, payload: &[u8]) -> bool {
    {
        let r = match mt.resolve(&path_or_skip!(index, "/data", false)) {
            Ok(r) => r,
            Err(VfsError::AllocationRefused) => {
                crate::kprintln!("[FS] dev{}: skip: allocation refused resolving path", index);
                return false;
            }
            Err(e) => {
                crate::kprintln!("[FS:FAIL] dev{}: resolve /data failed: {:?}", index, e);
                return false;
            }
        };
        let h = match r.fs.open(&path_or_skip!(index, rel, false), OpenFlags::CREATE) {
            Ok(h) => h,
            Err(VfsError::AllocationRefused) => {
                crate::kprintln!("[FS] dev{}: skip: allocation refused during filesystem operation", index);
                return false;
            }
            Err(e) => {
                crate::kprintln!("[FS:FAIL] dev{}: create /data/{rel} failed: {:?}", index, e);
                return false;
            }
        };
        let mut off = 0usize;
        while off < payload.len() {
            match r.fs.write(h, &payload[off..]) {
                Ok(n) if n > 0 => off += n,
                Ok(_) => {
                    crate::kprintln!("[FS:FAIL] dev{}: write /data/{rel} made no progress", index);
                    let _ = r.fs.close(h);
                    return false;
                }
                Err(VfsError::AllocationRefused) => {
                    crate::kprintln!("[FS] dev{}: skip: allocation refused during filesystem operation", index);
                    let _ = r.fs.close(h);
                    return false;
                }
                Err(e) => {
                    crate::kprintln!("[FS:FAIL] dev{}: write /data/{rel} failed: {:?}", index, e);
                    let _ = r.fs.close(h);
                    return false;
                }
            }
        }
        if let Err(e) = r.fs.close(h) {
            if e == VfsError::AllocationRefused {
                crate::kprintln!("[FS] dev{}: skip: allocation refused closing /data/{rel}", index);
                return false;
            }
            crate::kprintln!("[FS:FAIL] dev{}: close /data/{rel} failed: {:?}", index, e);
            return false;
        }
    }
    rw_expect_bytes(index, mt, rel, payload)
}

/// Read `/data/<rel>` back through VFS and compare to `expect`.
fn rw_expect_bytes(index: usize, mt: &mut MountTable, rel: &str, expect: &[u8]) -> bool {
    let mut full_text = alloc::string::String::new();
    if full_text.try_reserve_exact(6usize.saturating_add(rel.len())).is_err() {
        crate::kprintln!("[FS] dev{}: skip: allocation refused for path", index);
        return false;
    }
    full_text.push_str("/data/");
    full_text.push_str(rel);
    let full = path_or_skip!(index, &full_text, false);
    let r = match mt.resolve(&full) {
        Ok(r) => r,
        Err(VfsError::AllocationRefused) => {
            crate::kprintln!("[FS] dev{}: skip: allocation refused resolving path", index);
            return false;
        }
        Err(e) => {
            crate::kprintln!(
                "[FS:FAIL] dev{}: resolve {} failed: {:?}",
                index,
                full.as_display(),
                e
            );
            return false;
        }
    };
    let got = match slurp(r.fs, &r.sub, expect.len() + 1) {
        Ok(v) => v,
        Err(VfsError::AllocationRefused) => {
            crate::kprintln!("[FS] dev{}: skip: allocation refused reading fixture", index);
            return false;
        }
        Err(e) => {
            crate::kprintln!(
                "[FS:FAIL] dev{}: re-read {} failed: {:?}",
                index,
                full.as_display(),
                e
            );
            return false;
        }
    };
    if got != expect {
        crate::kprintln!(
            "[FS:FAIL] dev{}: re-read {} mismatch ({} bytes, expected {})",
            index,
            full.as_display(),
            got.len(),
            expect.len()
        );
        return false;
    }
    true
}

/// `stat` `/data/<rel>` through VFS and require `NotFound`.
fn rw_expect_notfound(index: usize, mt: &mut MountTable, rel: &str) -> bool {
    let r = match mt.resolve(&path_or_skip!(index, "/data", false)) {
        Ok(r) => r,
        Err(VfsError::AllocationRefused) => {
            crate::kprintln!("[FS] dev{}: skip: allocation refused resolving path", index);
            return false;
        }
        Err(e) => {
            crate::kprintln!("[FS:FAIL] dev{}: resolve /data failed: {:?}", index, e);
            return false;
        }
    };
    match r.fs.stat(&path_or_skip!(index, rel, false)) {
        Err(VfsError::NotFound) => true,
        Ok(s) => {
            crate::kprintln!(
                "[FS:FAIL] dev{}: /data/{rel} still present (len {})",
                index,
                s.len
            );
            false
        }
        Err(VfsError::AllocationRefused) => {
            crate::kprintln!("[FS] dev{}: skip: allocation refused during filesystem operation", index);
            return false;
        }
        Err(e) => {
            crate::kprintln!("[FS:FAIL] dev{}: stat /data/{rel} failed: {:?}", index, e);
            false
        }
    }
}

/// `rename(from, to)` within the `/data` mount, through VFS.
fn rw_rename(index: usize, mt: &mut MountTable, from: &str, to: &str) -> bool {
    let r = match mt.resolve(&path_or_skip!(index, "/data", false)) {
        Ok(r) => r,
        Err(VfsError::AllocationRefused) => {
            crate::kprintln!("[FS] dev{}: skip: allocation refused resolving path", index);
            return false;
        }
        Err(e) => {
            crate::kprintln!("[FS:FAIL] dev{}: resolve /data failed: {:?}", index, e);
            return false;
        }
    };
    match r.fs.rename(&path_or_skip!(index, from, false), &path_or_skip!(index, to, false)) {
        Ok(()) => true,
        Err(VfsError::AllocationRefused) => {
            crate::kprintln!("[FS] dev{}: skip: allocation refused during filesystem operation", index);
            return false;
        }
        Err(e) => {
            crate::kprintln!(
                "[FS:FAIL] dev{}: rename {from} -> {to} failed: {:?}",
                index,
                e
            );
            false
        }
    }
}

/// The writable-exFAT arm of the filesystem gate (STORAGE-4): a disposable,
/// empty, *writable* exFAT volume (`virtio_exfat_rw`, index 3 on the
/// exfat_rw profile). Exercises the write path end to end through VFS —
/// create + write + read back, rename (cross-directory, same-directory, and
/// atomic replace of an existing name), remove — and then re-reads after a
/// full remount: the mount table (and with it the filesystem and its port)
/// is dropped, the same PCI function is re-attached and re-mounted, and the
/// surviving files are read through VFS, proving the metadata is durable on
/// the medium, not just in cache. Emits `[FS]` diagnostics only; `[FS:FAIL]`
/// is fatal.
fn exfat_rw_gate(index: usize, pci: VirtioPciDevice, port: BlockPort) {
    // Reserve the final persistent destination before either repair-capable
    // open, and retain its table lease through both diagnostic mount lifetimes.
    match crate::fileio::add_mount_with("/xdata", || {
        exfat_rw_candidate(index, pci, port).ok_or(())
    }) {
        Ok(()) => {
            crate::kprintln!("[FS] dev{}: writable exFAT mounted at /xdata", index);
            crate::kprintln!("[FS] dev{}: exFAT RW gate PASSED", index);
        }
        Err(crate::fileio::AddMountError::Admission(error)) => {
            crate::kprintln!("[FS] dev{}: skip: /xdata mount refused: {}", index, error);
        }
        Err(crate::fileio::AddMountError::Build(())) => {}
    }
}

fn exfat_rw_candidate(
    index: usize,
    pci: VirtioPciDevice,
    port: BlockPort,
) -> Option<alloc::boxed::Box<dyn FileSystem>> {
    let transfer_point = path_or_skip!(index, "/data", None);
    let mut mt = match open_exfat_rw(index, port) {
        Some(mt) => mt,
        None => return None,
    };
    // 5000-byte deterministic payload: two clusters at 4 KiB, so the write
    // path crosses a cluster boundary.
    let mut payload = alloc::vec::Vec::new();
    let mut persist = alloc::vec::Vec::new();
    if payload.try_reserve_exact(5000).is_err() || persist.try_reserve_exact(1000).is_err() {
        crate::kprintln!("[FS] dev{}: skip: allocation refused for fixture payload", index);
        return None;
    }
    payload.extend((0..5000u32).map(|i| ((i.wrapping_mul(7).wrapping_add(3)) & 0xFF) as u8));
    persist.extend((0..1000u32).map(|i| ((i.wrapping_mul(13).wrapping_add(0x5A)) & 0xFF) as u8));

    // 1. create + write + read back.
    if !rw_create_read(index, &mut mt, "GATE.TXT", &payload) {
        return None;
    }
    crate::kprintln!(
        "[FS] dev{}: exFAT RW create+write+read-back ok ({} bytes)",
        index,
        payload.len()
    );

    // 2. cross-directory rename: SUB/INNER.TXT -> MOVED.TXT.
    {
        let r = match mt.resolve(&path_or_skip!(index, "/data", None)) {
            Ok(r) => r,
            Err(VfsError::AllocationRefused) => {
                crate::kprintln!("[FS] dev{}: skip: allocation refused resolving path", index);
                return None;
            }
            Err(e) => {
                crate::kprintln!("[FS:FAIL] dev{}: resolve /data failed: {:?}", index, e);
                return None;
            }
        };
        if let Err(e) = r.fs.create_dir(&path_or_skip!(index, "SUB", None)) {
            if e == VfsError::AllocationRefused {
                crate::kprintln!("[FS] dev{}: skip: allocation refused during create_dir SUB", index);
                return None;
            }
            crate::kprintln!("[FS:FAIL] dev{}: create_dir SUB failed: {:?}", index, e);
            return None;
        }
    }
    if !rw_create_read(index, &mut mt, "SUB/INNER.TXT", b"inner") {
        return None;
    }
    if !rw_rename(index, &mut mt, "SUB/INNER.TXT", "MOVED.TXT") {
        return None;
    }
    if !rw_expect_notfound(index, &mut mt, "SUB/INNER.TXT") {
        return None;
    }
    if !rw_expect_bytes(index, &mut mt, "MOVED.TXT", b"inner") {
        return None;
    }

    // 3. same-directory rename: GATE.TXT -> RENAMED.TXT.
    if !rw_rename(index, &mut mt, "GATE.TXT", "RENAMED.TXT") {
        return None;
    }
    if !rw_expect_notfound(index, &mut mt, "GATE.TXT") {
        return None;
    }
    if !rw_expect_bytes(index, &mut mt, "RENAMED.TXT", &payload) {
        return None;
    }

    // 4. atomic replace: rename RENAMED.TXT over the existing OTHER.TXT.
    if !rw_create_read(index, &mut mt, "OTHER.TXT", b"old-old-old") {
        return None;
    }
    if !rw_rename(index, &mut mt, "RENAMED.TXT", "OTHER.TXT") {
        return None;
    }
    if !rw_expect_notfound(index, &mut mt, "RENAMED.TXT") {
        return None;
    }
    if !rw_expect_bytes(index, &mut mt, "OTHER.TXT", &payload) {
        return None;
    }
    crate::kprintln!(
        "[FS] dev{}: exFAT RW rename ok (cross-dir, plain, atomic replace)",
        index
    );

    // 5. remove.
    {
        let r = match mt.resolve(&path_or_skip!(index, "/data", None)) {
            Ok(r) => r,
            Err(VfsError::AllocationRefused) => {
                crate::kprintln!("[FS] dev{}: skip: allocation refused resolving path", index);
                return None;
            }
            Err(e) => {
                crate::kprintln!("[FS:FAIL] dev{}: resolve /data failed: {:?}", index, e);
                return None;
            }
        };
        if let Err(e) = r.fs.remove(&path_or_skip!(index, "OTHER.TXT", None)) {
            if e == VfsError::AllocationRefused {
                crate::kprintln!("[FS] dev{}: skip: allocation refused during remove OTHER.TXT", index);
                return None;
            }
            crate::kprintln!("[FS:FAIL] dev{}: remove OTHER.TXT failed: {:?}", index, e);
            return None;
        }
    }
    if !rw_expect_notfound(index, &mut mt, "OTHER.TXT") {
        return None;
    }
    crate::kprintln!("[FS] dev{}: exFAT RW remove ok", index);

    // 6. a file that must survive the remount.
    if !rw_create_read(index, &mut mt, "PERSIST.TXT", &persist) {
        return None;
    }

    // Phase 2: full remount — drop the mount table (and with it the
    // filesystem and its port), re-attach the same PCI function, re-mount,
    // and re-read through VFS.
    drop(mt);
    let port = match BlockPort::attach_on(pci) {
        Ok(p) => p,
        Err(e) => {
            crate::kprintln!("[FS:FAIL] dev{}: re-attach for remount failed: {:?}", index, e);
            return None;
        }
    };
    let mut mt = match open_exfat_rw(index, port) {
        Some(mt) => mt,
        None => return None,
    };
    if !rw_expect_bytes(index, &mut mt, "PERSIST.TXT", &persist) {
        return None;
    }
    if !rw_expect_bytes(index, &mut mt, "MOVED.TXT", b"inner") {
        return None;
    }
    crate::kprintln!(
        "[FS] dev{}: exFAT RW remount re-read ok (write/rename durable on the medium)",
        index
    );

    // Keep the verified writable mount installed at /xdata — deliberately
    // NOT /wdata: /wdata is the persistent-write checkpoint's 64-cluster
    // FAT32 fixture, and its suite (persist.marker, journal.*, write.*)
    // guards on that mount point. The exFAT RW volume gets its own path so
    // those tests skip here exactly as on the read-only exfat profile, while
    // SYS_FILE_* still has a real read-write exFAT to resolve against.
    match mt.take(&transfer_point) {
        Some(fs) => Some(fs),
        None => {
            crate::kprintln!("[FS:FAIL] dev{}: verified exFAT mount missing during transfer", index);
            None
        }
    }
}
