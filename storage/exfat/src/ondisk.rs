//! On-disk structures of the exFAT format, per the published Microsoft
//! exFAT specification (boot regions + checksum, FAT, directory entry sets).
//!
//! Nothing here trusts the medium: every parser bounds-checks against the
//! buffer it was handed, and the volume-level validation in `vol` bounds
//! every field against the device size before use.

use aios_vfs::VfsError;

pub(crate) fn le16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
pub(crate) fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
pub(crate) fn le64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes([
        b[o], b[o + 1], b[o + 2], b[o + 3], b[o + 4], b[o + 5], b[o + 6], b[o + 7],
    ])
}

// Little-endian writers for the write path (entry sets, FAT cells).
pub(crate) fn put16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_le_bytes());
}
pub(crate) fn put32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}
pub(crate) fn put64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_le_bytes());
}

// EntryType values (Table 15: bit7 InUse, bit6 TypeCategory, bit5
// TypeImportance, bits0-4 TypeCode).
pub const ET_END: u8 = 0x00; // end-of-directory marker
pub const ET_BITMAP: u8 = 0x81; // allocation bitmap (critical primary)
pub const ET_UPCASE: u8 = 0x82; // up-case table (critical primary)
pub const ET_VOLLABEL: u8 = 0x83; // volume label (benign primary, single entry)
pub const ET_FILE: u8 = 0x85; // file/directory (critical primary)
pub const ET_STREAM: u8 = 0xC0; // stream extension (critical secondary)
pub const ET_NAME: u8 = 0xC1; // file name (critical secondary)

// FAT entry markers (section 4.1.3).
pub const FAT_BAD: u32 = 0xFFFF_FFF7;
pub const FAT_EOC: u32 = 0xFFFF_FFFF;

// FileAttributes (Table 28).
pub const ATTR_DIRECTORY: u16 = 0x0010;

/// Boot checksum (spec Figure 1): rotate-right accumulate over the 11 boot
/// sectors of one boot region, skipping VolumeFlags (bytes 106, 107) and
/// PercentInUse (byte 112). `region` must be exactly `11 * bytes_per_sector`
/// bytes starting at the boot sector.
pub fn boot_checksum(region: &[u8]) -> u32 {
    let mut c: u32 = 0;
    for (i, &b) in region.iter().enumerate() {
        if i == 106 || i == 107 || i == 112 {
            continue;
        }
        // wrapping: the rotate is mod 2^32, and the old `* ... + ...` form
        // overflow-panicked in debug builds on high bytes.
        c = ((c & 1 != 0) as u32)
            .wrapping_mul(0x8000_0000)
            .wrapping_add(c >> 1)
            .wrapping_add(b as u32);
    }
    c
}

/// Directory entry set checksum (spec Figure 2): rotate-right accumulate over
/// all bytes of the set, skipping the SetChecksum field itself (bytes 2, 3).
pub fn set_checksum(set: &[u8]) -> u16 {
    let mut c: u16 = 0;
    for (i, &b) in set.iter().enumerate() {
        if i == 2 || i == 3 {
            continue;
        }
        // wrapping: the rotate is mod 2^16, and the old form overflow-panicked
        // in debug builds on high bytes.
        c = ((c & 1 != 0) as u16)
            .wrapping_mul(0x8000)
            .wrapping_add(c >> 1)
            .wrapping_add(b as u16);
    }
    c
}

/// NameHash (spec Figure 4) over the UTF-16LE bytes of the up-cased name.
pub fn name_hash(upcased_utf16le: &[u8]) -> u16 {
    let mut h: u16 = 0;
    for &b in upcased_utf16le {
        h = ((h & 1 != 0) as u16)
            .wrapping_mul(0x8000)
            .wrapping_add(h >> 1)
            .wrapping_add(b as u16);
    }
    h
}

/// Up-case table checksum (spec Figure 3) over the table bytes as stored on
/// the volume (compressed or not).
pub fn table_checksum(table: &[u8]) -> u32 {
    let mut c: u32 = 0;
    for &b in table {
        // wrapping: the rotate is mod 2^32, and the old `* ... + ...` form
        // overflow-panicked in debug builds on high bytes.
        c = ((c & 1 != 0) as u32)
            .wrapping_mul(0x8000_0000)
            .wrapping_add(c >> 1)
            .wrapping_add(b as u32);
    }
    c
}

/// Parsed main/backup boot sector (spec Table 4). Construction is only via
/// [`BootSector::parse`], which checks the fixed signatures; range validation
/// against the device happens in [`BootSector::validate`].
#[derive(Debug, Clone, Copy)]
pub struct BootSector {
    pub volume_length: u64, // sectors
    pub fat_offset: u32,
    pub fat_length: u32,
    pub cluster_heap_offset: u32,
    pub cluster_count: u32,
    pub root_cluster: u32,
    pub volume_serial: u32,
    pub volume_flags: u16,
    pub bytes_per_sector_shift: u8,
    pub sectors_per_cluster_shift: u8,
    pub number_of_fats: u8,
}

impl BootSector {
    /// Parse one boot sector image (`sector` is the full sector, at least 512
    /// bytes). Returns `None` unless the jump, name, MustBeZero and boot
    /// signature all match the spec.
    pub fn parse(sector: &[u8]) -> Option<BootSector> {
        if sector.len() < 512 {
            return None;
        }
        if &sector[0..3] != &[0xEB, 0x76, 0x90] {
            return None;
        }
        if &sector[3..11] != b"EXFAT   " {
            return None;
        }
        if sector[11..64].iter().any(|&b| b != 0) {
            return None;
        }
        if sector[510] != 0x55 || sector[511] != 0xAA {
            return None;
        }
        // FileSystemRevision is a LE u16 at 104: low-order (minor) byte at
        // 104, high-order (major) byte at 105.
        let major = sector[105];
        if major != 1 {
            // "shall not mount any exFAT volume with any other major revision"
            return None;
        }
        Some(BootSector {
            volume_length: le64(sector, 72),
            fat_offset: le32(sector, 80),
            fat_length: le32(sector, 84),
            cluster_heap_offset: le32(sector, 88),
            cluster_count: le32(sector, 92),
            root_cluster: le32(sector, 96),
            volume_serial: le32(sector, 100),
            volume_flags: le16(sector, 106),
            bytes_per_sector_shift: sector[108],
            sectors_per_cluster_shift: sector[109],
            number_of_fats: sector[110],
        })
    }

    pub fn bytes_per_sector(&self) -> u64 {
        1u64 << self.bytes_per_sector_shift
    }
    pub fn sectors_per_cluster(&self) -> u64 {
        1u64 << self.sectors_per_cluster_shift
    }
    pub fn cluster_bytes(&self) -> u64 {
        self.bytes_per_sector() * self.sectors_per_cluster()
    }
    /// ActiveFat bit of VolumeFlags: which FAT (and bitmap) to use.
    pub fn active_fat(&self) -> u8 {
        (self.volume_flags & 1) as u8
    }

    /// Validate every field against the spec's valid ranges and the device
    /// size (`dev_sectors`). On-disk values are never trusted: each field is
    /// range-checked and cross-checked against the others before use.
    pub fn validate(&self, dev_sectors: u64) -> Result<(), VfsError> {
        let ss = self.bytes_per_sector();
        let spc = self.sectors_per_cluster();
        if !(9..=12).contains(&self.bytes_per_sector_shift) {
            return Err(VfsError::Io);
        }
        if self.sectors_per_cluster_shift > 25 - self.bytes_per_sector_shift {
            return Err(VfsError::Io);
        }
        if !(1..=2).contains(&self.number_of_fats) {
            return Err(VfsError::Io);
        }
        if self.active_fat() == 1 && self.number_of_fats != 2 {
            return Err(VfsError::Io);
        }
        // VolumeLength: at least 2^20 / ss sectors (>= 1 MiB volume), at most
        // what the device actually has.
        let min_vol = (1u64 << 20) / ss;
        if self.volume_length < min_vol || self.volume_length > dev_sectors {
            return Err(VfsError::Io);
        }
        let fat_off = self.fat_offset as u64;
        let fat_len = self.fat_length as u64;
        let heap = self.cluster_heap_offset as u64;
        let cc = self.cluster_count as u64;
        if fat_off < 24 {
            return Err(VfsError::Io);
        }
        // FatLength must cover ClusterCount + 2 entries...
        let fat_min = ((cc + 2) * 4).div_ceil(ss);
        if fat_len < fat_min {
            return Err(VfsError::Io);
        }
        // ...and the FAT region must end at or before the cluster heap.
        let nf = self.number_of_fats as u64;
        if fat_off.checked_add(fat_len.checked_mul(nf).ok_or(VfsError::Io)?).ok_or(VfsError::Io)? > heap {
            return Err(VfsError::Io);
        }
        if heap < fat_off + fat_len * nf {
            return Err(VfsError::Io);
        }
        // ClusterCount: 1 ..= 2^32-11.
        if cc == 0 || cc > 0xFFFF_FFF5 {
            return Err(VfsError::Io);
        }
        // The heap must fit inside the volume and inside the device.
        let heap_sectors = cc.checked_mul(spc).ok_or(VfsError::Io)?;
        if heap.checked_add(heap_sectors).ok_or(VfsError::Io)? > self.volume_length {
            return Err(VfsError::Io);
        }
        if heap + heap_sectors > dev_sectors {
            return Err(VfsError::Io);
        }
        // Root directory cluster must name a cluster of this heap.
        if self.root_cluster < 2 || self.root_cluster as u64 > cc + 1 {
            return Err(VfsError::Io);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_checksum_matches_the_real_newfs_exfat_image() {
        // Vector taken from testdata/newfs-exfat-8m.img (macOS newfs_exfat):
        // sector 11 holds this checksum repeated 128 times.
        let img = include_bytes!("../testdata/newfs-exfat-8m.img");
        let region = &img[0..11 * 512];
        assert_eq!(boot_checksum(region), 0x4134_662E);
        let stored = le32(img, 11 * 512);
        assert_eq!(stored, 0x4134_662E);
        // The backup region (sectors 12..23) carries the same checksum.
        let backup = &img[12 * 512..23 * 512];
        assert_eq!(boot_checksum(backup), stored);
        assert_eq!(le32(img, 23 * 512), stored);
    }

    #[test]
    fn set_checksum_matches_the_real_file_entry_set() {
        // The README.TXT set in the root directory of the newfs image: primary
        // 0x85 at byte 192 of the root cluster, 3 entries (96 bytes).
        let img = include_bytes!("../testdata/newfs-exfat-8m.img");
        let root = (256 + (5 - 2) * 8) * 512; // heap 256, spc 8, cluster 5
        let set = &img[root + 192..root + 192 + 96];
        assert_eq!(set[0], ET_FILE);
        assert_eq!(set_checksum(set), le16(set, 2));
        assert_eq!(set_checksum(set), 0x5B22);
    }

    #[test]
    fn name_hash_matches_the_real_stream_entry() {
        // README.TXT up-cased, hashed per Figure 4, equals the NameHash the
        // real mounter stored in the stream extension.
        let up = "README.TXT".to_uppercase().encode_utf16().collect::<Vec<u16>>();
        let bytes: Vec<u8> = up.iter().flat_map(|c| c.to_le_bytes()).collect();
        assert_eq!(name_hash(&bytes), 0xEB26);
    }

    #[test]
    fn table_checksum_matches_the_real_compressed_upcase_table() {
        // Cluster 3 of the newfs image holds the recommended compressed
        // up-case table (5836 bytes, checksum E619D30D per the spec).
        let img = include_bytes!("../testdata/newfs-exfat-8m.img");
        let table = &img[264 * 512..264 * 512 + 5836];
        assert_eq!(table_checksum(table), 0xE619_D30D);
    }

    #[test]
    fn boot_parse_rejects_bad_signatures() {
        let mut s = vec![0u8; 512];
        s[0..3].copy_from_slice(&[0xEB, 0x76, 0x90]);
        s[3..11].copy_from_slice(b"EXFAT   ");
        s[510] = 0x55;
        s[511] = 0xAA;
        s[105] = 1; // major revision 1
        assert!(BootSector::parse(&s).is_some());
        s[3] = b'X';
        assert!(BootSector::parse(&s).is_none());
        s[3] = b'E';
        s[20] = 1; // MustBeZero violation
        assert!(BootSector::parse(&s).is_none());
        s[20] = 0;
        s[105] = 2; // major revision 2: shall not mount
        assert!(BootSector::parse(&s).is_none());
    }
}
