//! Boot-time proof that the block path moves real bytes off a real device and
//! that a real device's read-only bit is honoured.
//!
//! The harness gives the machine two virtio-blk functions: a writable scratch
//! disk (`disk_id` 0) and one attached with `readonly=on` (`disk_id` 1), so
//! QEMU advertises `VIRTIO_BLK_F_RO` on the second. Both are stamped by
//! `xtask/src/qemu.rs::scratch_signature` with a magic, the sector's own LBA,
//! the disk id, and a fill mixing LBA and disk id.
//!
//! ## What each observation rules out
//!
//! - **the device wrote our buffer** — the magic cannot appear in a frame the
//!   device never touched;
//! - **it read the sector we asked for** — sector *n* carries *n*, and the
//!   second read reuses the first's recycled frame, so a device that silently
//!   does nothing leaves the previous stamp behind and fails;
//! - **we attached to the function we think we did** — the sector's disk id
//!   must match the one implied by the negotiated read-only bit. Reading a
//!   writable device while believing it read-only (or the reverse) fails here;
//! - **the read-only bit is read from hardware, not assumed** — the same code
//!   reports `read_only=false` for one function and `true` for the other;
//! - **the session refuses writes on the read-only device** — a fully valid
//!   write is refused with `ReadOnly`, and refused *before* the DMA ledger or
//!   the virtqueue is touched, so nothing reaches the medium;
//! - **`ReadOnly` is not a catch-all** — an out-of-bounds write on the same
//!   device is refused with `OutOfBounds`, because the session checks bounds
//!   first (`session.rs::validate`).
//!
//! ## Why both arms are needed
//!
//! A refusal on the read-only device proves nothing on its own: a session that
//! refused *every* write on *every* device would produce exactly the same
//! line. Deleting `&& self.read_only` from `session.rs::validate` would not
//! change it. So the writable device takes the identical call and must be
//! seen to accept it, execute it, and read it back.
//!
//! The write lands at [`RW_PROBE_LBA`], past the signed sectors, so it cannot
//! disturb the read evidence. The medium is the harness's own scratch image,
//! recreated for every run.
//!
//! Off-target coverage exists for both halves — `session/tests.rs`
//! `write_completes_and_reports_sectors` and
//! `read_only_device_rejects_writes_at_submission` — but both drive a fake
//! transport whose read-only flag is set by the test, not read from a device.
//! That is precisely the link this probe exists to close.
//!
//! Output is `[BLK]` diagnostic lines. This deliberately does not emit
//! `[TEST:PASS]`/`[TEST:FAIL]`, because those feed the suite tally the
//! existing matrix is calibrated against.
//!
//! Any verdict that would make the evidence a lie is printed as `[BLK:FAIL]`,
//! which `xtask/src/protocol.rs::fatal_kernel_line` treats as fatal. Without
//! that the strongest thing this module can say -- "the read-only device
//! ACCEPTED a write" -- would be a line nothing reads. A machine with no
//! virtio-blk device is not a failure and does not use the marker.

use aios_storage_block::session::SubmitError;

use super::validate::Invalid;

use super::adapter::{BlockPort, PortError};
use super::virtio_pci::VirtioPciDevice;

const MAGIC: &[u8; 8] = b"AIOSBLK0";

/// Disk ids the harness stamps. Mirrors `xtask/src/qemu.rs`.
const DISK_ID_RW: u8 = 0;
const DISK_ID_RO: u8 = 1;

/// Where the writable-device control write lands: past the signed sectors
/// (`SCRATCH_SIGNED_SECTORS` = 4 in `xtask/src/qemu.rs`), so it cannot disturb
/// the signature evidence.
const RW_PROBE_LBA: u64 = 100;

/// Expected byte at `off` of the signature for `lba` on `disk_id`.
/// Mirrors `xtask/src/qemu.rs::scratch_signature`.
fn expect(off: usize, lba: u64, disk_id: u8) -> u8 {
    ((off as u64)
        .wrapping_mul(7)
        .wrapping_add(lba)
        .wrapping_add(u64::from(disk_id).wrapping_mul(131))
        .wrapping_add(13)
        & 0xFF) as u8
}

/// Verify one sector against the signature for `lba` on `want_disk`.
fn check(sector: &[u8], lba: u64, want_disk: u8) -> Result<(), &'static str> {
    if sector.len() < 512 {
        return Err("short sector");
    }
    if &sector[..8] != MAGIC {
        return Err("magic mismatch");
    }
    let stamped = u64::from_le_bytes([
        sector[8], sector[9], sector[10], sector[11], sector[12], sector[13], sector[14],
        sector[15],
    ]);
    if stamped != lba {
        return Err("wrong sector returned");
    }
    if sector[16] != want_disk {
        return Err("wrong disk: content disagrees with the negotiated RO bit");
    }
    for off in 24..512 {
        if sector[off] != expect(off, lba, want_disk) {
            return Err("payload mismatch");
        }
    }
    Ok(())
}

/// Exercise one device and report what it proves.
fn exercise(index: usize, pci: VirtioPciDevice) {
    let mut port = match BlockPort::attach_on(pci) {
        Ok(p) => p,
        Err(e) => {
            crate::kprintln!("[BLK] dev{}: attach failed: {:?}", index, e);
            return;
        }
    };

    let ss = port.sector_size();
    let ro = port.read_only();
    let pool = port.free_buffers();
    crate::kprintln!(
        "[BLK] dev{}: sector_size={} sectors={} read_only={} buffers={}",
        index,
        ss,
        port.sector_count(),
        ro,
        pool
    );
    // Goal C4: record what the device claimed, not what the driver assumed.
    // max_sectors is the device's bound; the DMA frame is the smaller one the
    // adapter actually enforces.
    //
    // `flush=` is the durability evidence: `available` means the device
    // offered VIRTIO_BLK_F_FLUSH and the driver negotiated it, so a
    // synchronization request can actually be completed. `unavailable` means
    // every durability-dependent operation on this device must refuse rather
    // than claim success -- it is a fact about the device, and printing it
    // here is what makes the difference observable rather than inferred.
    //
    // `recovery=` is the reset-recovery state at attach, and it is always the
    // same at attach -- that is the point. It establishes the baseline that a
    // later reading is compared against, so "this port has refused two resets"
    // is a change from a recorded value rather than a number with no origin.
    // `unavailable` here would mean a port that cannot prove the device
    // released anything, and must be read as "no I/O will be accepted".
    crate::kprintln!(
        "[BLK] dev{}: features=0x{:x} flush={} recovery={} failures={} max_sectors={} frame={} (frame is the operative bound)",
        index,
        port.negotiated_features(),
        if port.flush_available() {
            "available"
        } else {
            "unavailable"
        },
        if port.is_unavailable() {
            "unavailable"
        } else {
            "ok"
        },
        port.recovery_failures(),
        port.max_sectors(),
        port.frame_bytes()
    );

    if ss as usize != 512 {
        crate::kprintln!(
            "[BLK] dev{}: skip: signatures assume 512-byte sectors",
            index
        );
        return;
    }

    // The disk id the medium must carry if we attached to the function the
    // negotiated read-only bit says we did.
    let want_disk = if ro { DISK_ID_RO } else { DISK_ID_RW };

    // Both reads land in the same recycled frame, so the second also proves
    // the first frame's contents were genuinely replaced.
    let mut buf = [0u8; 512];
    for lba in [0u64, 1u64] {
        match port.read_blocking(lba, &mut buf) {
            Ok(()) => match check(&buf, lba, want_disk) {
                Ok(()) => crate::kprintln!(
                    "[BLK] dev{}: read lba={} ok: magic+lba+disk{}+payload verified",
                    index,
                    lba,
                    want_disk
                ),
                Err(why) => {
                    crate::kprintln!(
                        "[BLK:FAIL] dev{}: read lba={} verification failed: {}",
                        index,
                        lba,
                        why
                    );
                    return;
                }
            },
            Err(e) => {
                crate::kprintln!("[BLK] dev{}: read lba={} failed: {:?}", index, lba, e);
                return;
            }
        }
    }

    // Every write attempt carries known, caller-initialised bytes: a write
    // must never be able to publish a recycled frame's contents.
    let mut probe_bytes = [0u8; 512];
    for (i, b) in probe_bytes.iter_mut().enumerate() {
        *b = ((i as u32).wrapping_mul(31).wrapping_add(0xC4) & 0xFF) as u8;
    }

    if ro {
        // The proof. Every earlier check in `validate` passes -- one sector,
        // in bounds, exact length, aligned token -- so `ReadOnly` is the only
        // thing that can refuse it.
        match port.try_write(0, 1, &probe_bytes) {
            Err(PortError::Submit(SubmitError::ReadOnly)) => crate::kprintln!(
                "[BLK] dev{}: write lba=0 (valid, in bounds) REFUSED ReadOnly -- nothing reached the device",
                index
            ),
            Err(e) => crate::kprintln!(
                "[BLK:FAIL] dev{}: write lba=0 refused for the wrong reason: {:?}",
                index,
                e
            ),
            Ok(_) => crate::kprintln!(
                "[BLK:FAIL] dev{}: read-only device ACCEPTED a write",
                index
            ),
        }

        // `ReadOnly` is not a catch-all: bounds are checked first, so an
        // out-of-bounds write on this same device answers `OutOfBounds`.
        let past_end = port.sector_count();
        match port.try_write(past_end, 1, &probe_bytes) {
            Err(PortError::Submit(SubmitError::OutOfBounds)) => crate::kprintln!(
                "[BLK] dev{}: write lba={} (past end) refused OutOfBounds -- bounds precede the RO gate",
                index,
                past_end
            ),
            Err(e) => crate::kprintln!(
                "[BLK:FAIL] dev{}: out-of-bounds write refused as {:?}, expected OutOfBounds",
                index,
                e
            ),
            Ok(_) => crate::kprintln!(
                "[BLK:FAIL] dev{}: accepted a write past the end of the device",
                index
            ),
        }
        // "Nothing reached the device" is only worth printing if it is
        // observed. Re-read the sector the refused write targeted and require
        // the signature to be intact.
        match port.read_blocking(0, &mut buf) {
            Ok(()) => match check(&buf, 0, want_disk) {
                Ok(()) => crate::kprintln!(
                    "[BLK] dev{}: lba=0 re-read after refusal: signature intact, medium untouched",
                    index
                ),
                Err(why) => crate::kprintln!(
                    "[BLK:FAIL] dev{}: medium changed after a refused write: {}",
                    index,
                    why
                ),
            },
            Err(e) => crate::kprintln!("[BLK] dev{}: re-read failed: {:?}", index, e),
        }
    } else {
        // The other arm. Without this, the refusal above is equally consistent
        // with a session that refuses every write on every device.
        let mut pattern = [0u8; 512];
        for (i, b) in pattern.iter_mut().enumerate() {
            *b = ((i as u32).wrapping_mul(29).wrapping_add(0x5A) & 0xFF) as u8;
        }
        match port.write_blocking(RW_PROBE_LBA, &pattern) {
            Ok(()) => {
                crate::kprintln!(
                    "[BLK] dev{}: write lba={} (same call, writable device) ACCEPTED and completed",
                    index,
                    RW_PROBE_LBA
                );
                match port.read_blocking(RW_PROBE_LBA, &mut buf) {
                    Ok(()) if buf[..] == pattern[..] => crate::kprintln!(
                        "[BLK] dev{}: lba={} read back: pattern matches, the write reached the medium",
                        index,
                        RW_PROBE_LBA
                    ),
                    Ok(()) => crate::kprintln!(
                        "[BLK:FAIL] dev{}: lba={} read back does not match what was written",
                        index,
                        RW_PROBE_LBA
                    ),
                    Err(e) => {
                        crate::kprintln!("[BLK] dev{}: read back failed: {:?}", index, e)
                    }
                }
            }
            Err(e) => crate::kprintln!(
                "[BLK:FAIL] dev{}: writable device refused a valid write: {:?}",
                index,
                e
            ),
        }
    }

    // Goal C4: the asynchronous boundary must refuse a transfer larger than
    // the DMA frame backing its token, before any descriptor is published.
    // 9 sectors x 512 = 4608 > 4096, and is within the device's max_sectors,
    // so nothing else in the stack would have stopped it.
    let over = 9u64;
    match port.submit_read(0, over, (over * u64::from(ss)) as usize, None) {
        Err(PortError::Capacity(Invalid::ExceedsFrame { need, frame })) => crate::kprintln!(
            "[BLK] dev{}: async read of {} sectors refused: needs {} bytes, frame is {}",
            index,
            over,
            need,
            frame
        ),
        Err(e) => crate::kprintln!(
            "[BLK:FAIL] dev{}: over-frame read refused for the wrong reason: {:?}",
            index,
            e
        ),
        Ok(_) => crate::kprintln!(
            "[BLK:FAIL] dev{}: accepted a {}-sector read into a {}-byte frame",
            index,
            over,
            port.frame_bytes()
        ),
    }

    let back = port.free_buffers();
    if back == pool {
        crate::kprintln!("[BLK] dev{}: buffers reclaimed {}/{}", index, back, pool);
    } else {
        crate::kprintln!(
            "[BLK:FAIL] dev{}: leaked DMA frames, reclaimed {}/{}",
            index,
            back,
            pool
        );
    }
}

/// Attach every virtio-blk function and report what each one proves.
///
/// The scratch-signature claims are reserved for the first two functions
/// (writable scratch and read-only scratch, signed by the harness). Anything
/// at index >= 2 is an off-scratch device — today the FAT32 fixture — and is
/// handed to [`super::fsprobe::run`] with its true enumeration index, so the
/// filesystem gate reports the same device numbers the block probe used.
///
/// Returns the off-scratch devices for the filesystem gate. A device-list or
/// handoff-list allocation refusal logs a skip and returns an empty list.
/// A machine with no virtio-blk device is a normal configuration, and this
/// is a diagnostic, not a gate.
pub fn run() -> alloc::vec::Vec<(usize, VirtioPciDevice)> {
    let devices = match VirtioPciDevice::probe_all() {
        Ok(devices) => devices,
        Err((dev, func)) => {
            crate::kprintln!(
                "[BLK] skip: allocation refused for device list at 00:{:02x}.{}; storage diagnostics skipped",
                dev, func
            );
            return alloc::vec::Vec::new();
        }
    };
    if devices.is_empty() {
        crate::kprintln!("[BLK] no virtio-blk device on bus 0");
        return alloc::vec::Vec::new();
    }

    let count = devices.len();
    let fixture_devices = match super::boot_alloc::handoff_with(
        devices,
        exercise,
        |fixtures, additional| fixtures.try_reserve_exact(additional).map_err(|_| ()),
    ) {
        Ok(fixtures) => fixtures,
        Err(()) => {
            crate::kprintln!(
                "[BLK] skip: allocation refused for filesystem handoff list; storage diagnostics skipped"
            );
            return alloc::vec::Vec::new();
        }
    };
    for (index, _) in &fixture_devices {
        crate::kprintln!(
            "[BLK] dev{}: off-scratch device, handed to the filesystem gate",
            index
        );
    }
    crate::kprintln!("[BLK] {} device(s) exercised", count);
    fixture_devices
}
