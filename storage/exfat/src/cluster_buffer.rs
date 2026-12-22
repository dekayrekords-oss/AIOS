//! Fallible cluster-buffer preparation for `ExFatVol::read_cluster` and
//! `ExFatVol::dir_grow`.

use aios_vfs::VfsError;
use alloc::vec::Vec;

/// Reserve and zero a `bytes`-long cluster buffer via `try_reserve_exact`,
/// then populate it through `reader`. Neither reservation refusal nor a
/// reader failure publishes a buffer.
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
