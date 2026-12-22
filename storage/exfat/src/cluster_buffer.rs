//! Fallible buffer preparation for `ExFatVol::{open, read_cluster, dir_grow,
//! read_chain_bytes, read_raw_dir, dir_append_set}`.

use aios_vfs::VfsError;
use alloc::vec::Vec;

/// Reserve and zero a `bytes`-long buffer via `try_reserve_exact`, then
/// populate it through `reader`. Neither reservation refusal nor a reader
/// failure publishes a buffer.
pub(super) fn read(
    bytes: usize,
    reader: impl FnOnce(&mut [u8]) -> Result<(), VfsError>,
) -> Result<Vec<u8>, VfsError> {
    read_with_reserve(
        bytes,
        |data, additional| data.try_reserve_exact(additional).map_err(|_| VfsError::Io),
        reader,
    )
}

// A successful reservation must provide capacity >= len + additional, matching
// `Vec::try_reserve_exact`; `resize` then zeroes without heap growth.
pub(super) fn read_with_reserve(
    bytes: usize,
    reserve: impl FnOnce(&mut Vec<u8>, usize) -> Result<(), VfsError>,
    reader: impl FnOnce(&mut [u8]) -> Result<(), VfsError>,
) -> Result<Vec<u8>, VfsError> {
    let mut data = zeroed_with_reserve(bytes, reserve)?;
    reader(&mut data)?;
    Ok(data)
}

/// Reserve and zero a `bytes`-long buffer via `try_reserve_exact`.
pub(super) fn zeroed(bytes: usize) -> Result<Vec<u8>, VfsError> {
    zeroed_with_reserve(bytes, |data, additional| {
        data.try_reserve_exact(additional).map_err(|_| VfsError::Io)
    })
}

/// Reserve and zero a `bytes`-long cluster buffer via `try_reserve_exact`
/// before invoking `action`, so directory growth never claims a cluster if
/// buffer reservation is refused.
pub(super) fn zeroed_then<T>(
    bytes: usize,
    action: impl FnOnce(&[u8]) -> Result<T, VfsError>,
) -> Result<T, VfsError> {
    zeroed_then_with_reserve(
        bytes,
        |data, additional| data.try_reserve_exact(additional).map_err(|_| VfsError::Io),
        action,
    )
}

pub(super) fn zeroed_then_with_reserve<T>(
    bytes: usize,
    reserve: impl FnOnce(&mut Vec<u8>, usize) -> Result<(), VfsError>,
    action: impl FnOnce(&[u8]) -> Result<T, VfsError>,
) -> Result<T, VfsError> {
    let data = zeroed_with_reserve(bytes, reserve)?;
    action(&data)
}

/// Reserve and prepare a directory-append tail buffer (`set` followed by a
/// 32-byte zeroed end-of-directory marker) via `reserve` before invoking
/// `action`, so neither `dir_cache_load`, `dir_grow`, nor any device I/O runs
/// if reservation is refused.
pub(super) fn append_tail_then_with_reserve<T>(
    set: &[u8],
    end_marker: u8,
    reserve: impl FnOnce(&mut Vec<u8>, usize) -> Result<(), VfsError>,
    action: impl FnOnce(&[u8]) -> Result<T, VfsError>,
) -> Result<T, VfsError> {
    let bytes = set.len().checked_add(32).ok_or(VfsError::Io)?;
    let mut tail = zeroed_with_reserve(bytes, reserve)?;
    tail[..set.len()].copy_from_slice(set);
    tail[set.len()] = end_marker;
    action(&tail)
}

/// Append `chunk` onto `out` using fallible `Vec::try_reserve` (amortized
/// growth across multi-cluster chains). On refusal `out` is left unchanged.
pub(super) fn extend(out: &mut Vec<u8>, chunk: &[u8]) -> Result<(), VfsError> {
    extend_with_reserve(out, chunk, |data, additional| {
        data.try_reserve(additional).map_err(|_| VfsError::Io)
    })
}

// A successful reservation must provide capacity >= len + additional, matching
// `Vec::try_reserve`; `extend_from_slice` then copies without heap growth.
pub(super) fn extend_with_reserve(
    out: &mut Vec<u8>,
    chunk: &[u8],
    reserve: impl FnOnce(&mut Vec<u8>, usize) -> Result<(), VfsError>,
) -> Result<(), VfsError> {
    if chunk.is_empty() {
        return Ok(());
    }
    if chunk.len() > out.capacity().saturating_sub(out.len()) {
        reserve(out, chunk.len())?;
        if out.capacity().saturating_sub(out.len()) < chunk.len() {
            return Err(VfsError::Io);
        }
    }
    out.extend_from_slice(chunk);
    Ok(())
}

fn zeroed_with_reserve(
    bytes: usize,
    reserve: impl FnOnce(&mut Vec<u8>, usize) -> Result<(), VfsError>,
) -> Result<Vec<u8>, VfsError> {
    let mut data = Vec::new();
    if bytes != 0 {
        reserve(&mut data, bytes)?;
        if data.capacity() < bytes {
            return Err(VfsError::Io);
        }
        data.resize(bytes, 0);
    }
    Ok(data)
}
