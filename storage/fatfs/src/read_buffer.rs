//! Prepare owned FAT read buffers before issuing any device I/O.
use alloc::vec::Vec;
use aios_vfs::VfsError;

pub(super) fn read(
    bytes: usize,
    reader: impl FnOnce(&mut [u8]) -> Result<(), VfsError>,
) -> Result<Vec<u8>, VfsError> {
    with_reserve(bytes, |data, additional| {
        data.try_reserve_exact(additional).map_err(|_| VfsError::Io)
    }, reader)
}

// A successful reservation covers len + additional; resize cannot grow.
// Neither a reservation failure nor a device failure publishes a buffer.
pub(super) fn with_reserve(
    bytes: usize,
    reserve: impl FnOnce(&mut Vec<u8>, usize) -> Result<(), VfsError>,
    reader: impl FnOnce(&mut [u8]) -> Result<(), VfsError>,
) -> Result<Vec<u8>, VfsError> {
    let mut data = Vec::new();
    reserve(&mut data, bytes)?;
    data.resize(bytes, 0);
    reader(&mut data)?;
    Ok(data)
}
