//! User-drivable file commands for the AIOS shell (2026-09-24).
//!
//! The kernel has had a working persistent file stack since Checkpoint 4 --
//! `kernel/src/fileio.rs` over `storage/vfs` over `storage/fatfs` over
//! `drivers/virtio-block`, reachable from `SYS_FILE_OPEN`/`SYS_FILE_READ`/
//! `SYS_FILE_CREATE`/`SYS_FILE_WRITE` -- and `kernel/src/ipctest.rs` proves it
//! with a large guest battery. What did not exist is any way for a *user* to
//! reach it: `kernel/src/shell.rs` had no file command, so the only console
//! interface in the system could not list, read or write a file. This module
//! is the missing surface for the workflow "browse, open, edit, save, reopen
//! and delete a file".
//!
//! Why this is a separate module and not four arms inside `shell.rs`:
//! `shell::run` is a `-> !` loop that reads the serial console, so nothing
//! inside it can be driven by a test. The four operations live here instead,
//! return plain data, and touch neither the console nor global shell state --
//! so `kernel/src/ipctest.rs` can drive exactly the code the interactive shell
//! drives and assert on the result. `shell.rs` keeps only the formatting.
//!
//! Every function is bounded on purpose:
//!
//! * `ls` prints at most [`MAX_LS_ENTRIES`] names and reports the real total
//!   when it had to stop.
//! * `cat` reads at most [`MAX_CAT_BYTES`] bytes plus one chunk, then stops
//!   and says it truncated. It never drains a large file to compute a length,
//!   because that is unbounded work behind an interactive prompt.
//! * `save` never spins: a `write` that returns `0` with data remaining is
//!   reported as a failure rather than retried forever.
//!
//! Every function reports its own failure precisely. In particular "there is
//! no filesystem mounted" is checked separately from "that path does not
//! exist", because `fileio` collapses both into `VfsError::NotFound`; and an
//! unconfirmed flush (`fileio::close` returning `false`) is never rendered as
//! a success.

use aios_vfs::{FileType, VfsError};
use crate::fileio;
use alloc::string::String;
use alloc::vec::Vec;

/// Hard cap on how many names `ls` will return.
pub const MAX_LS_ENTRIES: usize = 64;

/// Hard cap on how many bytes `cat` will return.
pub const MAX_CAT_BYTES: usize = 4096;

/// Read/write granularity. Matches the guest battery's own 64-byte chunking
/// (`user/schedtask/src/main.rs` `read_file`/`write_file`) so the same VFS
/// path shape is exercised from the console as from userspace.
const CHUNK: usize = 64;

/// Why a file command did not succeed. Each variant maps to one specific
/// sentence, so a failure is never reported as a bare "failed".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileCmdError {
    /// No persistent mount is installed at all (no fixture device, or the
    /// read-only gate never ran). Distinct from `NotFound` on purpose.
    NoMount,
    /// The capped directory listing could not reserve its names or text.
    ListingBufferRefused,
    /// The path was not valid UTF-8, or not an absolute normalized path.
    BadPath,
    /// The mount exists but does not hold that path.
    NotFound,
    /// The path names a directory where a file was needed.
    NotADirectory,
    /// The path names a directory where a *file* was needed (the delete path).
    IsADirectory,
    /// The mount is read-only and the call needed to create or modify.
    ReadOnlyMount,
    /// The create was refused by the medium, and this surface cannot say
    /// which of the two things refused it. Read-only is enforced at the
    /// *block* layer: the adapter refuses `write_sector` with `WriteError`
    /// (`storage/block/src/session.rs:216`) and the FAT layer maps a block
    /// write failure up to `VfsError::Io`, so a read-only medium and a real
    /// device write error arrive here as the same error. The message names
    /// both rather than guessing. `storage/fsprobe.rs:365-373` accepts
    /// `ReadOnly | Io` for exactly the same reason.
    ///
    /// Volume exhaustion is **not** folded in here: the FAT allocator reports
    /// it as `VfsError::NoSpace`, which this surface maps to
    /// [`FileCmdError::VolumeFull`].
    CreateRefused,
    /// The delete was refused by the medium. Same indistinguishability as
    /// `CreateRefused`, on the delete path instead of the create path.
    RemoveRefused,
    /// The volume has no free cluster, positively established: the allocation
    /// scan ran to completion over a geometry the FAT layer trusts and every
    /// cluster was already taken (`VfsError::NoSpace`). Distinct from
    /// [`FileCmdError::CreateRefused`] on purpose -- "there is no room" and
    /// "the medium would not take the write" are opposite diagnoses, and a
    /// caller that is handed the second for the first sends its reader after
    /// the wrong fault. A full volume is also not a read-only mount: nothing
    /// is enforcing write protection here, the space is simply spent.
    VolumeFull,
    /// The delete **landed** -- the name is retired and the file is gone -- but
    /// the clusters it held were not given back, so the volume has leaked them
    /// (`VfsError::CleanupFailed`). The opposite fact from
    /// [`FileCmdError::RemoveRefused`], which says the file is still there: a
    /// caller handed that sentence here would tell its reader to retry a delete
    /// that already succeeded, and the retry correctly answers `NotFound`.
    /// Nothing on this surface can undo the delete, so the leak is reported
    /// rather than repaired; see `docs/STORAGE_CLEANUP_BOUNDARY.md`.
    RemoveCleanupFailed,
    /// `MAX_OPEN_FILES` is exhausted -- other files are still open.
    QuotaExhausted,
    /// The read itself failed (a device error inside the filesystem).
    ReadFailed,
    /// The capped cat result could not reserve its next read chunk.
    ReadBufferRefused,
    /// The write itself failed.
    WriteFailed,
    /// The handle was retired but its flush was not confirmed. Data may not
    /// have reached the device. Never reported as success.
    FlushUnconfirmed,
    /// The handle was retired but the device has **no flush at all**, so the
    /// durability of the write could not be established even in principle.
    /// Distinct from [`FileCmdError::FlushUnconfirmed`] on purpose: this is a
    /// property of the device, and a caller can act on it differently (use a
    /// different volume, or accept the risk knowingly) than on a transient
    /// flush failure.
    FlushUnsupported,
    /// A path or its lookup could not reserve kernel memory.
    PathBufferRefused,
}

impl FileCmdError {
    /// One specific sentence a console reader can act on.
    pub fn describe(self) -> &'static str {
        match self {
            FileCmdError::NoMount => "no filesystem is mounted",
            FileCmdError::ListingBufferRefused => "directory listing allocation was refused",
            FileCmdError::BadPath => "invalid path",
            FileCmdError::NotFound => "no such path on the mounted filesystem",
            FileCmdError::NotADirectory => "that path is a file, not a directory",
            FileCmdError::IsADirectory => "that path is a directory, not a file",
            FileCmdError::ReadOnlyMount => "the mount is read-only; it refused the create",
            FileCmdError::CreateRefused => {
                "the medium refused the create (read-only mount, or a device write error)"
            }
            FileCmdError::RemoveRefused => {
                "the medium refused the delete (read-only mount, or a device write error)"
            }
            FileCmdError::VolumeFull => {
                "the volume has no free cluster left; it refused the create for want of space"
            }
            FileCmdError::RemoveCleanupFailed => {
                "the delete landed and the file is gone, but its clusters were not \
                 reclaimed; the volume has leaked that space"
            }
            FileCmdError::QuotaExhausted => "too many files are already open",
            FileCmdError::ReadFailed => "the filesystem reported a read error",
            FileCmdError::ReadBufferRefused => "cat result buffer allocation was refused",
            FileCmdError::PathBufferRefused => "filesystem path allocation was refused",
            FileCmdError::WriteFailed => "the filesystem reported a write error",
            FileCmdError::FlushUnconfirmed => {
                "the handle was closed but its flush was NOT confirmed; data may not have reached the device"
            }
            FileCmdError::FlushUnsupported => {
                "the volume's device has no flush, so the write could not be made durable; it may be lost"
            }
        }
    }
}

use crate::fileio as listing_io;

/// The result of `ls`: up to [`MAX_LS_ENTRIES`] formatted names, plus the
/// real number of entries so a caller can say it truncated honestly.
pub struct Listing {
    /// Directory names carry a trailing `/`.
    pub names: Vec<String>,
    /// Total entries the filesystem reported, before the cap.
    pub total: usize,
}

impl Listing {
    /// Whether the cap hid entries.
    pub fn truncated(&self) -> bool {
        self.total > self.names.len()
    }
}

/// The result of `cat`.
pub struct CatOut {
    /// The bytes read, capped at [`MAX_CAT_BYTES`].
    pub bytes: Vec<u8>,
    /// The file was longer than the cap and was not read further.
    pub truncated: bool,
    /// `fileio::close` confirmed the flush. A `false` here is a warning, not
    /// a read failure: nothing was written, so the content above is still
    /// exactly what the device returned.
    pub close_confirmed: bool,
}

fn map_open_error(e: VfsError) -> FileCmdError {
    match e {
        VfsError::AllocationRefused => FileCmdError::PathBufferRefused,
        VfsError::InvalidPath => FileCmdError::BadPath,
        VfsError::NotFound => FileCmdError::NotFound,
        VfsError::NotDir => FileCmdError::NotADirectory,
        VfsError::ReadOnly => FileCmdError::ReadOnlyMount,
        // `fileio::open_common` reports a full `MAX_OPEN_FILES` table as
        // `Unsupported` -- the only place that code means "quota", not
        // "operation not implemented".
        VfsError::Unsupported => FileCmdError::QuotaExhausted,
        _ => FileCmdError::ReadFailed,
    }
}

// Keep existing I/O error classifications, but do not blame the medium for
// an inability to rebuild an already-open file's path.
fn map_io_error(error: VfsError, fallback: FileCmdError) -> FileCmdError {
    match error {
        VfsError::AllocationRefused => FileCmdError::PathBufferRefused,
        _ => fallback,
    }
}

fn map_create_error(e: VfsError) -> FileCmdError {
    match e {
        VfsError::AllocationRefused => FileCmdError::PathBufferRefused,
        VfsError::InvalidPath => FileCmdError::BadPath,
        VfsError::NotFound => FileCmdError::NotFound,
        VfsError::ReadOnly => FileCmdError::ReadOnlyMount,
        VfsError::Unsupported => FileCmdError::QuotaExhausted,
        VfsError::NotDir => FileCmdError::NotADirectory,
        // Exhaustion is its own answer, not a refusal to be attributed. The
        // FAT allocator raises `NoSpace` only after the scan completed over a
        // geometry it trusts, so this arm may say "no room" and nothing else
        // may.
        VfsError::NoSpace => FileCmdError::VolumeFull,
        // See `CreateRefused`: this is where a read-only medium lands.
        VfsError::Io => FileCmdError::CreateRefused,
        _ => FileCmdError::WriteFailed,
    }
}

/// Which sentence a caller prints for a delete that failed.
///
/// `pub(crate)` rather than private so the guest battery can pin each arm of
/// this map against the error it is meant to answer; without that, deleting an
/// arm leaves the catch-all in place, the build green, and a leak reported as a
/// generic write error. Pinning the map here says nothing about which medium
/// produced the error -- that half is `aios-fatfs`'s own delete cases.
pub(crate) fn map_remove_error(e: VfsError) -> FileCmdError {
    match e {
        VfsError::AllocationRefused => FileCmdError::PathBufferRefused,
        VfsError::InvalidPath => FileCmdError::BadPath,
        VfsError::NotFound => FileCmdError::NotFound,
        VfsError::IsDir => FileCmdError::IsADirectory,
        VfsError::ReadOnly => FileCmdError::ReadOnlyMount,
        // See `RemoveRefused`: this is where a read-only medium lands.
        VfsError::Io => FileCmdError::RemoveRefused,
        // The two steps of a delete can disagree, and this is the one where the
        // name is already gone. Folding it into `RemoveRefused` (or into the
        // catch-all) would tell the reader the file is still there.
        VfsError::CleanupFailed => FileCmdError::RemoveCleanupFailed,
        // `NoSpace` deliberately has no arm here. Retiring a name frees
        // clusters and writes no allocation, so the delete path cannot
        // positively establish exhaustion; if a future backend reports it, the
        // catch-all below says "the filesystem reported a write error" rather
        // than claiming a room fact this path never measured.
        _ => FileCmdError::WriteFailed,
    }
}

/// Delete `path`. **Destructive**: no trash, no undo. A caller that is a
/// console command is expected to have said so in its own help text.
pub fn rm(path: &str) -> Result<(), FileCmdError> {
    if !crate::fileio::mount_installed() {
        return Err(FileCmdError::NoMount);
    }
    crate::fileio::remove_file(path.as_bytes()).map_err(map_remove_error)
}

/// List the entries directly under `dir` (for example `/data` or `/wdata`).
///
/// Read-only: no handle is opened and no slot is consumed.
pub fn ls(dir: &str) -> Result<Listing, FileCmdError> {
    ls_with_reserve(
        dir,
        |names, additional| names.try_reserve_exact(additional).map_err(|_| ()),
        |name, additional| name.try_reserve_exact(additional).map_err(|_| ()),
    )
}

// Each successful reservation must cover len + additional. The production
// operations use try_reserve_exact; tests can refuse any stage of this same
// listing path. Local ownership drops all prepared names on every refusal.
fn ls_with_reserve(
    dir: &str,
    mut reserve_names: impl FnMut(&mut Vec<String>, usize) -> Result<(), ()>,
    mut reserve_text: impl FnMut(&mut String, usize) -> Result<(), ()>,
) -> Result<Listing, FileCmdError> {
    if !listing_io::mount_installed() {
        return Err(FileCmdError::NoMount);
    }
    // Past this point a `NotFound` from the mount means the *path* is
    // missing, not that there is no filesystem.
    let entries = listing_io::list_dir(dir.as_bytes()).map_err(map_open_error)?;
    let total = entries.len();
    let shown = core::cmp::min(total, MAX_LS_ENTRIES);
    let mut names = Vec::new();
    if shown != 0 {
        reserve_names(&mut names, shown).map_err(|_| FileCmdError::ListingBufferRefused)?;
    }
    for e in entries.iter().take(MAX_LS_ENTRIES) {
        let mut name = String::new();
        if !e.name.is_empty() {
            reserve_text(&mut name, e.name.len()).map_err(|_| FileCmdError::ListingBufferRefused)?;
        }
        name.push_str(&e.name);
        if e.file_type == FileType::Dir {
            reserve_text(&mut name, 1).map_err(|_| FileCmdError::ListingBufferRefused)?;
            name.push('/');
        }
        names.push(name);
    }
    Ok(Listing { names, total })
}

/// Read `path` and return its content, capped at [`MAX_CAT_BYTES`].
///
/// The handle is always closed, including on the error paths, so a `cat`
/// that fails does not leak one of the `MAX_OPEN_FILES` slots.
pub fn cat(path: &str) -> Result<CatOut, FileCmdError> {
    cat_with_reserve(path, |bytes, additional| {
        bytes.try_reserve(additional).map_err(|_| ())
    })
}

// The reservation operation is shared with host tests, which can refuse it at
// any read boundary while exercising this same open/read/close control flow.
// Ok must provide capacity for len + additional, as Vec::try_reserve does.
fn cat_with_reserve(
    path: &str,
    mut reserve: impl FnMut(&mut Vec<u8>, usize) -> Result<(), ()>,
) -> Result<CatOut, FileCmdError> {
    if !fileio::mount_installed() {
        return Err(FileCmdError::NoMount);
    }
    let slot = fileio::open_for_read(path.as_bytes()).map_err(map_open_error)?;

    let mut bytes: Vec<u8> = Vec::new();
    let mut truncated = false;
    let mut failed: Option<FileCmdError> = None;

    // Bound the loop by bytes read, not by the file's length: stop as soon as
    // the cap is passed, so a huge file costs at most MAX_CAT_BYTES + CHUNK.
    let mut consumed = 0usize;
    loop {
        let mut chunk = [0u8; CHUNK];
        match fileio::read(slot, &mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                consumed += n;
                let room = MAX_CAT_BYTES.saturating_sub(bytes.len());
                let take = core::cmp::min(room, n);
                if take != 0 && reserve(&mut bytes, take).is_err() {
                    failed = Some(FileCmdError::ReadBufferRefused);
                    break;
                }
                bytes.extend_from_slice(&chunk[..take]);
                if consumed > MAX_CAT_BYTES {
                    truncated = true;
                    break;
                }
            }
            Err(error) => {
                failed = Some(map_io_error(error, FileCmdError::ReadFailed));
                break;
            }
        }
    }

    let close_confirmed = fileio::close(slot);
    if let Some(e) = failed {
        return Err(e);
    }
    Ok(CatOut {
        bytes,
        truncated,
        close_confirmed,
    })
}

/// Create-or-replace `path` with `text`, flushing at close.
///
/// Returns the number of bytes the filesystem accepted. A short write, a
/// write error, or an unconfirmed flush is an `Err`, never a byte count.
///
/// **Replacement, not append** -- which is what an editor's save means, and not
/// what the write path gives for free: `OpenFlags::CREATE` alone cannot shorten
/// a file, because `write_file_at` only ever grows the recorded size
/// (`storage/fatfs/src/lib.rs:896`, `if end > *size as u64`). Without the truncate, a
/// shorter text over a longer file would leave the old tail on the medium and a
/// later `cat` would print bytes nobody wrote.
///
/// `fileio::create_for_replace` truncates as part of the open rather than
/// delete-then-create, so a medium that refuses the size update fails before any
/// handle exists and the file keeps its old content. What no mechanism here
/// provides is a crash-safe replace: a save interrupted halfway can leave the
/// file short, and this function claims no more than "the bytes the filesystem
/// accepted, or an error".
pub fn save(path: &str, text: &str) -> Result<usize, FileCmdError> {
    if !crate::fileio::mount_installed() {
        return Err(FileCmdError::NoMount);
    }
    let slot = crate::fileio::create_for_replace(path.as_bytes()).map_err(map_create_error)?;

    let all = text.as_bytes();
    let mut written = 0usize;
    let mut failed: Option<FileCmdError> = None;

    while written < all.len() {
        let end = core::cmp::min(written + CHUNK, all.len());
        match crate::fileio::write(slot, &all[written..end]) {
            // A zero-length write with data remaining cannot make progress;
            // report it instead of looping.
            Ok(0) => {
                failed = Some(FileCmdError::WriteFailed);
                break;
            }
            Ok(n) => written += n,
            Err(error) => {
                failed = Some(map_io_error(error, FileCmdError::WriteFailed));
                break;
            }
        }
    }

    let outcome = crate::fileio::close_detailed(slot);
    if let Some(e) = failed {
        return Err(e);
    }
    match outcome {
        crate::fileio::CloseOutcome::Flushed | crate::fileio::CloseOutcome::NoSlot => Ok(written),
        // A device without a flush is a different fact from a failed one, and
        // the console says which happened. Neither is a successful save: the
        // slot is retired either way, so there is nothing left to retry, and
        // reporting a byte count would claim a save that may not have reached
        // the device.
        crate::fileio::CloseOutcome::Unsupported => Err(FileCmdError::FlushUnsupported),
        crate::fileio::CloseOutcome::Failed => Err(FileCmdError::FlushUnconfirmed),
    }
}
