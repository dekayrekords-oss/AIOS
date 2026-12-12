//! Host-side exFAT formatter for fixtures (test builds and the xtask fixture
//! machine via the `format` feature; the kernel never enables it).
//!
//! `write_volume` writes a spec-valid EMPTY volume (boot regions + checksums,
//! one FAT, allocation bitmap, compressed up-case table, root directory with
//! the bitmap/up-case entries and an end marker) onto any block device;
//! `format` is the same thing on a fresh `MemoryBlock`. Byte-built from the
//! spec — the same shapes `newfs_exfat` produces, verified against
//! `testdata/newfs-exfat-8m.img` in the tests.

use alloc::vec;
use alloc::vec::Vec;

use aios_storage_block::{BlockDevice, BlockError, MemoryBlock};

use crate::ondisk::*;

/// Volume geometry for a format call, kept public so tests can place file
/// data and entry sets at the same LBAs the formatter used.
#[derive(Debug, Clone, Copy)]
pub struct Layout {
    pub ss: u64,
    pub spc: u64,
    pub cluster_bytes: u64,
    pub fat_offset: u64,
    pub fat_length: u64,
    pub heap: u64,
    pub volume_length: u64,
    pub cluster_count: u32,
    pub bitmap_cluster: u32,
    pub upcase_first: u32,
    pub upcase_clusters: u32,
    pub root_cluster: u32,
}

impl Layout {
    pub fn cluster_lba(&self, c: u32) -> u64 {
        self.heap + (c as u64 - 2) * self.spc
    }
    /// (lba, byte offset in sector) of FatEntry[c].
    pub fn fat_cell(&self, c: u32) -> (u64, usize) {
        let cell = c as usize * 4;
        (
            self.fat_offset + (cell / self.ss as usize) as u64,
            cell % self.ss as usize,
        )
    }
}

pub fn layout(bps_shift: u8, spc_shift: u8, cluster_count: u32) -> Layout {
    let ss = 1u64 << bps_shift;
    let spc = 1u64 << spc_shift;
    let fat_offset = 24;
    let fat_length = ((cluster_count as u64 + 2) * 4).div_ceil(ss);
    let heap = fat_offset + fat_length;
    let volume_length = heap + cluster_count as u64 * spc;
    let table = compressed_upcase_table();
    let upcase_clusters = (table.len() as u64).div_ceil(ss * spc).max(1) as u32;
    Layout {
        ss,
        spc,
        cluster_bytes: ss * spc,
        fat_offset,
        fat_length,
        heap,
        volume_length,
        cluster_count,
        bitmap_cluster: 2,
        upcase_first: 3,
        upcase_clusters,
        root_cluster: 3 + upcase_clusters,
    }
}

/// Simple up-case mapping used by our own fixtures: ASCII a-z and the Latin-1
/// supplement lowercase letters whose simple uppercase is cp-0x20. Everything
/// else is identity. (Volumes made by other tools carry their own table,
/// which the reader loads and checksum-verifies at mount.)
pub fn simple_upper(cp: u16) -> u16 {
    match cp {
        0x61..=0x7A => cp - 0x20,
        0xE0..=0xF6 | 0xF8..=0xFE => cp - 0x20,
        _ => cp,
    }
}

pub fn upcase_str(s: &str) -> Vec<u16> {
    s.encode_utf16().map(simple_upper).collect()
}

/// Compressed up-case table (section 7.2.5): runs of >= 3 identity-mapped
/// codepoints encoded as 0xFFFF + count, single mappings otherwise.
pub fn compressed_upcase_table() -> Vec<u8> {
    let mut out = Vec::new();
    let mut cp = 0u32;
    while cp < 65536 {
        if simple_upper(cp as u16) == cp as u16 {
            let start = cp;
            while cp < 65536 && simple_upper(cp as u16) == cp as u16 {
                cp += 1;
            }
            let run = cp - start;
            if run >= 3 {
                out.extend_from_slice(&0xFFFFu16.to_le_bytes());
                out.extend_from_slice(&(run as u16).to_le_bytes());
            } else {
                for c in start..cp {
                    out.extend_from_slice(&(c as u16).to_le_bytes());
                }
            }
        } else {
            out.extend_from_slice(&(simple_upper(cp as u16)).to_le_bytes());
            cp += 1;
        }
    }
    out
}

fn put16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_le_bytes());
}
fn put32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}
fn put64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_le_bytes());
}

/// One boot sector image (ss bytes) for the given geometry.
fn boot_sector(l: &Layout, serial: u32) -> Vec<u8> {
    let mut s = vec![0u8; l.ss as usize];
    s[0..3].copy_from_slice(&[0xEB, 0x76, 0x90]);
    s[3..11].copy_from_slice(b"EXFAT   ");
    put64(&mut s, 72, l.volume_length);
    put32(&mut s, 80, l.fat_offset as u32);
    put32(&mut s, 84, l.fat_length as u32);
    put32(&mut s, 88, l.heap as u32);
    put32(&mut s, 92, l.cluster_count);
    put32(&mut s, 96, l.root_cluster);
    put32(&mut s, 100, serial);
    put16(&mut s, 104, 0x0100); // revision 1.00
    put16(&mut s, 106, 0); // VolumeFlags: ActiveFat 0, clean
    s[108] = (l.ss.trailing_zeros()) as u8; // BytesPerSectorShift
    s[109] = (l.spc.trailing_zeros()) as u8; // SectorsPerClusterShift
    s[110] = 1; // NumberOfFats
    s[111] = 0x80; // DriveSelect
    for b in &mut s[120..510] {
        *b = 0xF4;
    }
    s[510] = 0x55;
    s[511] = 0xAA;
    s
}

/// Build one file/directory entry set (primary + stream + name entries) as it
/// would sit in a directory, with a correct set checksum and NameHash.
pub fn file_entry_set(name: &str, is_dir: bool, first: u32, data_len: u64, no_chain: bool) -> Vec<u8> {
    let up = upcase_str(name);
    // Name entries store the name as given; only the hash is over the
    // up-cased form.
    let name_len = name.encode_utf16().count();
    assert!((1..=255).contains(&name_len));
    let name_entries = name_len.div_ceil(15);
    let secondary = 1 + name_entries; // stream + name entries
    let mut set = vec![0u8; (secondary + 1) * 32];
    // Primary: File directory entry.
    set[0] = ET_FILE;
    set[1] = secondary as u8;
    put16(&mut set, 4, if is_dir { ATTR_DIRECTORY } else { 0x20 });
    // Stream extension.
    let st = 32;
    set[st] = ET_STREAM;
    set[st + 1] = 0x01 | if no_chain { 0x02 } else { 0x00 }; // AllocationPossible | NoFatChain
    set[st + 3] = name_len as u8;
    let hash_bytes: Vec<u8> = up.iter().flat_map(|c| c.to_le_bytes()).collect();
    put16(&mut set, st + 4, name_hash(&hash_bytes));
    put64(&mut set, st + 8, data_len); // ValidDataLength
    put32(&mut set, st + 20, first);
    put64(&mut set, st + 24, data_len);
    // Name entries: EntryType 0xC1 at byte 0 of each, then 15 UTF-16LE
    // chars each, zero-padded.
    for k in 0..name_entries {
        set[64 + k * 32] = ET_NAME;
    }
    let mut chars: Vec<u16> = name.encode_utf16().collect();
    chars.resize(name_entries * 15, 0);
    for (j, c) in chars.iter().enumerate() {
        let o = 64 + 2 + j * 2; // FileName at byte 2 of the name entry
        put16(&mut set, o, *c);
    }
    // Set checksum over the whole set, skipping bytes 2,3 of the primary.
    let ck = set_checksum(&set);
    put16(&mut set, 2, ck);
    set
}

/// Write the empty volume described by `l` onto `dev` (any sector size that
/// matches `l.ss`).
pub fn write_volume<D: BlockDevice + ?Sized>(
    dev: &mut D,
    l: &Layout,
    serial: u32,
) -> Result<(), BlockError> {
    let ss = l.ss as usize;
    if dev.info().sector_size as u64 != l.ss {
        return Err(BlockError::InvalidArg);
    }
    // Boot regions: main 0..12, backup 12..24 (identical, checksums included).
    let boot = boot_sector(l, serial);
    let mut region = vec![0u8; 11 * ss];
    region[..ss].copy_from_slice(&boot);
    // Extended boot sectors 1..8: 0xAA signature at their end; OEM params
    // sector 9: zeros. (Contents are not interpreted by readers.)
    for i in 1..9 {
        region[i * ss + ss - 2] = 0xAA;
        region[i * ss + ss - 1] = 0xAA;
    }
    let ck = boot_checksum(&region);
    let mut full = vec![0u8; 12 * ss];
    full[..11 * ss].copy_from_slice(&region);
    for i in 0..ss / 4 {
        put32(&mut full, 11 * ss + 4 * i, ck);
    }
    dev.write(0, &full)?;
    dev.write(12, &full)?;

    // FAT: entries 0/1 fixed, the rest zero until structures claim clusters.
    let fat_bytes = l.fat_length as usize * ss;
    let mut fat = vec![0u8; fat_bytes];
    put32(&mut fat, 0, 0xFFFF_FFF8);
    put32(&mut fat, 4, FAT_EOC);
    dev.write(l.fat_offset, &fat)?;

    // Allocation bitmap (cluster 2): one bit per cluster, LSB first.
    let bitmap_len = (l.cluster_count as u64).div_ceil(8);
    let mut bitmap = vec![0u8; l.cluster_bytes as usize];
    let mut set_bit = |c: u32| {
        let i = (c - 2) as usize;
        bitmap[i / 8] |= 1 << (i % 8);
    };
    set_bit(l.bitmap_cluster);
    for c in l.upcase_first..l.upcase_first + l.upcase_clusters {
        set_bit(c);
    }
    set_bit(l.root_cluster);
    dev.write(l.cluster_lba(l.bitmap_cluster), &bitmap)?;

    // Up-case table (clusters upcase_first.., FAT-chained, EOC at the end).
    let table = compressed_upcase_table();
    let mut padded = table.clone();
    padded.resize(l.upcase_clusters as usize * l.cluster_bytes as usize, 0);
    for i in 0..l.upcase_clusters {
        let lba = l.cluster_lba(l.upcase_first + i);
        dev.write(lba, &padded[i as usize * l.cluster_bytes as usize..][..l.cluster_bytes as usize])?;
    }

    // Root directory cluster: bitmap entry, up-case entry, end marker.
    let mut root = vec![0u8; l.cluster_bytes as usize];
    let mut bitmap_entry = vec![0u8; 32];
    bitmap_entry[0] = ET_BITMAP;
    bitmap_entry[1] = 0; // SecondaryCount
    bitmap_entry[4] = 0; // BitmapFlags: first bitmap
    put32(&mut bitmap_entry, 20, l.bitmap_cluster);
    put64(&mut bitmap_entry, 24, bitmap_len);
    let ck = set_checksum(&bitmap_entry);
    put16(&mut bitmap_entry, 2, ck);
    root[..32].copy_from_slice(&bitmap_entry);
    let mut upcase_entry = vec![0u8; 32];
    upcase_entry[0] = ET_UPCASE;
    upcase_entry[1] = 0;
    put32(&mut upcase_entry, 4, table_checksum(&table));
    put32(&mut upcase_entry, 20, l.upcase_first);
    put64(&mut upcase_entry, 24, table.len() as u64);
    let ck = set_checksum(&upcase_entry);
    put16(&mut upcase_entry, 2, ck);
    root[32..64].copy_from_slice(&upcase_entry);
    root[64] = ET_END;
    dev.write(l.cluster_lba(l.root_cluster), &root)?;

    // FAT entries for the structure clusters: up-case chain links, EOC for
    // the bitmap and root (single-cluster chains).
    let mut fat = vec![0u8; fat_bytes];
    put32(&mut fat, 0, 0xFFFF_FFF8);
    put32(&mut fat, 4, FAT_EOC);
    for i in 0..l.upcase_clusters {
        let c = l.upcase_first + i;
        let next = if i + 1 < l.upcase_clusters { c + 1 } else { FAT_EOC };
        put32(&mut fat, c as usize * 4, next);
    }
    put32(&mut fat, l.bitmap_cluster as usize * 4, FAT_EOC);
    put32(&mut fat, l.root_cluster as usize * 4, FAT_EOC);
    dev.write(l.fat_offset, &fat)?;
    dev.flush().map_err(|_| BlockError::WriteError)?;
    Ok(())
}

/// Format a fresh empty exFAT volume in memory: `format(bps, spc_shift,
/// cluster_count, serial)`.
pub fn format(bps_shift: u8, spc_shift: u8, cluster_count: u32, serial: u32) -> MemoryBlock {
    let l = layout(bps_shift, spc_shift, cluster_count);
    let mut dev = MemoryBlock::sized(l.volume_length, l.ss as u32);
    write_volume(&mut dev, &l, serial).expect("format onto a sized MemoryBlock cannot fail");
    dev
}

/// Marker the harness stamps into the boot sector's reserved bytes
/// (113..120) so the guest can recognise *this project's* fixture volume on
/// a real device — the same idea as the FAT32 fixture's `AIOFIX1\0` in
/// BPB-reserved bytes. Mirrored in `kernel/src/storage/fsprobe.rs` and
/// `xtask/src/exfat_fixture.rs`.
pub const FIXTURE_MARKER: &[u8; 7] = b"AIOEXF1";

/// Stamp [`FIXTURE_MARKER`] into boot-sector reserved bytes 113..120 of the
/// main and backup boot sectors, then recompute both boot-region checksums
/// (the marker bytes are inside the checksummed 11 sectors, so the checksum
/// sector has to be rewritten too — a stale checksum would make every
/// spec-honest reader reject the volume).
pub fn stamp_fixture_marker<D: BlockDevice + ?Sized>(
    dev: &mut D,
    l: &Layout,
) -> Result<(), BlockError> {
    let ss = l.ss as usize;
    for base in [0u64, 12] {
        let mut boot = vec![0u8; ss];
        dev.read(base, &mut boot)?;
        boot[113..120].copy_from_slice(FIXTURE_MARKER);
        dev.write(base, &boot)?;
        let mut region = vec![0u8; 11 * ss];
        dev.read(base, &mut region)?;
        let ck = boot_checksum(&region);
        let mut cks = vec![0u8; ss];
        for i in 0..ss / 4 {
            put32(&mut cks, 4 * i, ck);
        }
        dev.write(base + 11, &cks)?;
    }
    dev.flush().map_err(|_| BlockError::WriteError)?;
    Ok(())
}

