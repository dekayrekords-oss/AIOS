//! Optional write-through FAT-sector storage; no infallible cache admission.
use alloc::vec::Vec;
use aios_vfs::VfsError;

pub(super) struct Cache {
    sectors: Vec<(u64, Vec<u8>)>,
    limit: usize,
}

impl Cache {
    pub(super) fn new(limit: usize) -> Self {
        Self { sectors: Vec::new(), limit }
    }

    fn slot(&self, region: &u64) -> Result<usize, usize> {
        self.sectors.binary_search_by_key(region, |(key, _)| *key)
    }

    pub(super) fn get(&self, region: &u64) -> Option<&Vec<u8>> {
        self.slot(region).ok().map(|slot| &self.sectors[slot].1)
    }

    pub(super) fn get_mut(&mut self, region: &u64) -> Option<&mut Vec<u8>> {
        let slot = self.slot(region).ok()?;
        Some(&mut self.sectors[slot].1)
    }

    pub(super) fn remove(&mut self, region: &u64) -> Option<Vec<u8>> {
        let slot = self.slot(region).ok()?;
        Some(self.sectors.remove(slot).1)
    }

    pub(super) fn admit(&mut self, region: u64, sector: Vec<u8>) {
        self.admit_with_reserve(region, sector, |sectors| sectors.try_reserve(1).is_ok());
    }

    /// The read/write buffer is already owned. Only the index may need space;
    /// refusal or a full cache drops that buffer, never changes device results.
    pub(super) fn admit_with_reserve(
        &mut self,
        region: u64,
        sector: Vec<u8>,
        reserve: impl FnOnce(&mut Vec<(u64, Vec<u8>)>) -> bool,
    ) -> bool {
        let slot = match self.slot(&region) {
            Ok(_) => return false, // Existing sectors are updated in place.
            Err(slot) => slot,
        };
        if self.sectors.len() >= self.limit { return false; }
        if self.sectors.len() == self.sectors.capacity() && !reserve(&mut self.sectors) {
            return false;
        }
        self.sectors.insert(slot, (region, sector));
        true
    }
}

/// Commit the same four bytes as set_fat_entry, keeping a cached sector equal
/// to copy 0 on both success and an error. The old high nibble is restored too.
pub(super) fn write_cell(
    sector: &mut [u8],
    offset: usize,
    value: u32,
    write: impl FnOnce(&[u8]) -> Result<(), VfsError>,
) -> Result<u32, VfsError> {
    let old = [sector[offset], sector[offset + 1], sector[offset + 2], sector[offset + 3]];
    sector[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    if let Err(error) = write(sector) {
        sector[offset..offset + 4].copy_from_slice(&old);
        return Err(error);
    }
    Ok(u32::from_le_bytes(old) & 0x0fff_ffff)
}
