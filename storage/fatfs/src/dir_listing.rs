//! Fixed short-name decoding and fallible ownership for directory listings.
use alloc::string::String;
use alloc::vec::Vec;
use aios_vfs::{DirEntry, FileType, VfsError};

/// Eleven on-disk bytes plus a dot. Each high byte keeps the old `byte as char`
/// mapping, so the eventual UTF-8 String can require up to 23 bytes.
pub(super) struct ShortName {
    bytes: [u8; 12],
    len: usize,
}

impl ShortName {
    pub(super) fn from_entry(entry: &[u8; 32]) -> Self {
        let mut out = Self { bytes: [0; 12], len: 0 };
        for &byte in &entry[..8] {
            if byte != b' ' && byte != 0 { out.push(byte); }
        }
        if entry[8..11].iter().any(|byte| *byte != b' ' && *byte != 0) {
            out.push(b'.');
            for &byte in &entry[8..11] {
                if byte != b' ' && byte != 0 { out.push(byte); }
            }
        }
        out
    }

    fn push(&mut self, byte: u8) {
        // At most eight base bytes, a dot, and three extension bytes.
        self.bytes[self.len] = byte;
        self.len += 1;
    }

    pub(super) fn utf8_len(&self) -> usize {
        self.bytes[..self.len].iter().map(|byte| if byte.is_ascii() { 1 } else { 2 }).sum()
    }

    pub(super) fn append_to(&self, text: &mut String) {
        for &byte in &self.bytes[..self.len] { text.push(byte as char); }
    }

    pub(super) fn owned_with_reserve(
        &self, reserve: &mut impl FnMut(&mut String, usize) -> Result<(), VfsError>,
    ) -> Result<String, VfsError> {
        let mut name = String::new();
        reserve(&mut name, self.utf8_len())?;
        self.append_to(&mut name);
        Ok(name)
    }
}

pub(super) fn reserve_entries(entries: &mut Vec<DirEntry>, additional: usize) -> Result<(), VfsError> {
    entries.try_reserve(additional).map_err(|_| VfsError::AllocationRefused)
}

pub(super) fn reserve_name(name: &mut String, bytes: usize) -> Result<(), VfsError> {
    name.try_reserve_exact(bytes).map_err(|_| VfsError::AllocationRefused)
}

pub(super) struct Listing<R, N> {
    entries: Vec<DirEntry>,
    reserve_entries: R,
    reserve_name: N,
}

impl<R, N> Listing<R, N>
where
    R: FnMut(&mut Vec<DirEntry>, usize) -> Result<(), VfsError>,
    N: FnMut(&mut String, usize) -> Result<(), VfsError>,
{
    pub(super) fn new(reserve_entries: R, reserve_name: N) -> Self {
        Self { entries: Vec::new(), reserve_entries, reserve_name }
    }

    pub(super) fn push(&mut self, entry: &[u8; 32], file_type: FileType, len: u64) -> Result<(), VfsError> {
        if self.entries.len() == self.entries.capacity() {
            (self.reserve_entries)(&mut self.entries, 1)?;
        }
        let name = ShortName::from_entry(entry).owned_with_reserve(&mut self.reserve_name)?;
        self.entries.push(DirEntry { name, file_type, len });
        Ok(())
    }

    pub(super) fn finish(self) -> Vec<DirEntry> { self.entries }
}
