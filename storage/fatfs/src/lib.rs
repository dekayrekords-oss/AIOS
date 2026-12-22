//! Phase 4 FAT32 filesystem over the phase-4 block layer.
//!
//! Scope (ADR-0007):
//! - 8.3 short names only (no LFN yet), no timestamps (entry fields zeroed).
//! - Full read path: BPB/FSInfo, cluster chains, directories, file contents.
//! - Write path: create dirs, create files, sequential writes with cluster
//!   allocation, truncate-on-open, delete (marks 0xE5 + frees the chain).
//!
//! Host-unit-testable: tests build a valid FAT32 volume in memory with a
//! formatter helper and round-trip through `MemoryBlock`.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

mod read_buffer;
mod dir_listing;
mod fat_cache;
mod save_alloc;

use alloc::boxed::Box;
use alloc::string::String;
#[cfg(test)]
use alloc::vec;
use alloc::vec::Vec;

use aios_storage_block::{
    is_fat32_type, parse_mbr, BlockDevice, BoxBlockDevice, PartitionSlice, SyncError,
};
use aios_vfs::{DirEntry, FileSystem, FileType, Handle, OpenFlags, Path, SeekFrom, Stat, VfsError};

/// FAT32 end-of-chain marker (28-bit value; 0xFFFFFF8-0xFFFFFFF after masking).
pub const FAT_EOC: u32 = 0x0FFF_FFFF;
/// Max FAT copy 0 sectors held in [`FatVol::fat_cache`] (128 KiB at 512-byte
/// sectors, 1 MiB at 4096-byte sectors). The cache is write-through, so the
/// bound is memory only, never correctness; uncached sectors are read from
/// the device.
const FAT_CACHE_MAX_SECTORS: usize = 256;
/// FAT32 "bad cluster" marker.
pub const FAT_BAD: u32 = 0x0FFF_FFF7;

pub const ATTR_READ_ONLY: u8 = 0x01;
pub const ATTR_DIRECTORY: u8 = 0x10;
pub const ATTR_LFN: u8 = 0x0f;
pub const ATTR_VOLUME_ID: u8 = 0x08;

/// Validated FAT32 boot-sector parameter block.
#[derive(Debug, Clone, Copy)]
pub struct Bpb {
    pub bytes_per_sector: u16,
    pub sectors_per_cluster: u8,
    pub reserved_sectors: u16,
    pub num_fats: u8,
    pub fat_size32: u32,
    pub root_cluster: u32,
    pub fs_info_sector: u16,
    pub total_sectors32: u32,
}

impl Bpb {
    /// First data-region sector (after all FAT tables).
    pub fn data_region_start(&self) -> u64 {
        self.reserved_sectors as u64 + self.num_fats as u64 * self.fat_size32 as u64
    }

    pub fn bytes_per_cluster(&self) -> u64 {
        self.bytes_per_sector as u64 * self.sectors_per_cluster as u64
    }

    /// LBA of the first sector of `cluster` (c >= 2).
    pub fn cluster_to_lba(&self, cluster: u32) -> u64 {
        self.data_region_start() + (cluster as u64 - 2) * self.sectors_per_cluster as u64
    }
}

fn le_u16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

fn le_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn entry_slot(sec: &[u8], e: usize) -> [u8; 32] {
    sec[e * 32..e * 32 + 32].try_into().unwrap()
}

/// Read + validate a FAT32 BPB at `start_lba` of `dev`.
pub fn read_bpb(dev: &mut dyn BlockDevice, start_lba: u64) -> Result<Bpb, VfsError> {
    let mut sec = [0u8; 512];
    dev.read_sector(start_lba, &mut sec)
        .map_err(|_| VfsError::Io)?;
    if sec[510] != 0x55 || sec[511] != 0xaa {
        return Err(VfsError::Io);
    }
    let bytes_per_sector = le_u16(&sec, 11);
    let sectors_per_cluster = sec[13];
    if bytes_per_sector < 512 || !bytes_per_sector.is_power_of_two() {
        return Err(VfsError::Io);
    }
    if sectors_per_cluster == 0 || !sectors_per_cluster.is_power_of_two() {
        return Err(VfsError::Io);
    }
    let fat_size32 = le_u32(&sec, 36);
    let root_cluster = le_u32(&sec, 44);
    let total_sectors32 = le_u32(&sec, 32);
    if fat_size32 == 0 || root_cluster == 0 || total_sectors32 == 0 || sec[16] == 0 {
        return Err(VfsError::Io);
    }
    Ok(Bpb {
        bytes_per_sector,
        sectors_per_cluster,
        reserved_sectors: le_u16(&sec, 14),
        num_fats: sec[16],
        fat_size32,
        root_cluster,
        fs_info_sector: le_u16(&sec, 48),
        total_sectors32,
    })
}

/// Encode a name into an 11-byte 8.3 short name (ASCII, uppercase, space
/// padded). Long bases collapse to `~1`; disallowed characters become `_`.
/// Returns None for `.`/`..` or empty names.
pub fn encode_83(name: &str) -> Option<[u8; 11]> {
    if name.is_empty() || name == "." || name == ".." {
        return None;
    }
    let (base, ext) = match name.rfind('.') {
        Some(i) => (&name[..i], &name[i + 1..]),
        None => (name, ""),
    };
    let mut out = [b' '; 11];
    let mut base_up = uppercase_bytes(base);
    for dst in &mut out[..8] {
        match base_up.next() {
            Some(byte) => *dst = sanitize83(byte),
            None => break,
        }
    }
    // The old length test counted UTF-8 bytes after Unicode uppercasing.
    // A ninth byte needs the same first-six-byte alias, even within a character.
    if base_up.next().is_some() {
        out[6] = b'~';
        out[7] = b'1';
    }
    for (dst, byte) in out[8..11].iter_mut().zip(uppercase_bytes(ext)) {
        *dst = sanitize83(byte);
    }
    Some(out)
}

/// Stream the same Unicode uppercase UTF-8 bytes as `str::to_uppercase`, without a String.
fn uppercase_bytes(text: &str) -> impl Iterator<Item = u8> + '_ {
    text.chars().flat_map(char::to_uppercase).flat_map(|c| {
        let mut bytes = [0u8; 4];
        let len = c.encode_utf8(&mut bytes).len();
        bytes.into_iter().take(len)
    })
}

fn sanitize83(b: u8) -> u8 {
    match b {
        b'A'..=b'Z'
        | b'0'..=b'9'
        | b'$'
        | b'%'
        | b'-'
        | b'_'
        | b'@'
        | b'`'
        | b'~'
        | b'!'
        | b'#'
        | b'('
        | b')'
        | b'{'
        | b'}'
        | b'^' => b,
        b'a'..=b'z' => b - 32,
        _ => b'_',
    }
}

/// Build an unpadded 8.3-style fixed name (for `.` and `..`) with space padding.
fn fixed_name(raw: &[u8]) -> [u8; 11] {
    let mut out = [0x20u8; 11];
    let n = raw.len().min(11);
    out[..n].copy_from_slice(&raw[..n]);
    out
}

/// Decode an 8.3 slot to a printable name (e.g. `HELLO  TXT` -> `HELLO.TXT`).
pub fn decode_83(entry: &[u8; 32]) -> String {
    // Retain the exported String-returning API; listings use fallible ownership instead.
    let decoded = dir_listing::ShortName::from_entry(entry);
    let mut out = String::with_capacity(decoded.utf8_len());
    decoded.append_to(&mut out);
    out
}

/// Build a 32-byte directory entry (times zeroed).
pub fn make_entry(short: &[u8; 11], attr: u8, first_cluster: u32, size: u32) -> [u8; 32] {
    let mut e = [0u8; 32];
    e[0..11].copy_from_slice(short);
    e[11] = attr;
    e[20..22].copy_from_slice(&((first_cluster >> 16) as u16).to_le_bytes());
    e[26..28].copy_from_slice(&(first_cluster as u16).to_le_bytes());
    e[28..32].copy_from_slice(&size.to_le_bytes());
    e
}

/// Low-level FAT32 access over a block device.
pub struct FatVol {
    dev: BoxBlockDevice,
    bpb: Bpb,
    /// Capacity of the device (after any partition offset) in sectors, used to
    /// bound every cluster traversal to what the medium can actually hold.
    dev_sectors: u64,
    /// Write-through cache of FAT copy 0 sectors, keyed by the sector's index
    /// within the FAT (`cell / sector_size`). `fat_entry` reads copy 0, and
    /// every copy 0 write goes through `set_fat_entry`, which updates this
    /// entry in the same call that writes the device -- so a cached sector
    /// always matches FAT copy 0 on the medium, and a failed copy-0 write
    /// updates neither. Bounded by [`FAT_CACHE_MAX_SECTORS`]; beyond it,
    /// sectors are simply not cached.
    fat_cache: fat_cache::Cache,
    /// Forward scan start for `alloc_cluster`. Invariant: no cluster below
    /// the hint is free, because the hint only rises past a cluster once that
    /// cluster is allocated (any non-zero entry, `FAT_BAD` included) and
    /// drops to a cluster when its free is committed to FAT copy 0 (see
    /// `set_fat_entry`) -- so the invariant holds even if a later mirror
    /// write fails. The first free cluster at or above the hint is then the
    /// same cluster a full scan from 2 would pick; the hint only saves the
    /// scan, and `alloc_cluster`'s wrap-around pass keeps the answer exact
    /// even if the invariant were ever broken.
    ///
    /// At mount the hint is seeded from the FSInfo sector's next-free field
    /// when the volume has a readable one ([`Self::load_fs_info_hint`]). That
    /// field is advisory -- an uncleanly unmounted volume may carry a stale
    /// one -- so after such a mount the first alloc may return the first free
    /// cluster at or above the hint rather than the lowest free cluster
    /// overall; the wrap-around pass still finds a free cluster either way.
    next_free_hint: u32,
    /// The FSInfo sector's free-cluster count when it is known: seeded from the
    /// FSInfo sector at mount, then kept in step with FAT copy 0 in
    /// `set_fat_entry` (the same place the hint invariant is maintained), so
    /// once a seeded count has been adopted the value `flush` writes cannot
    /// drift from the allocation map within a session. `None` means "unknown"
    /// (no readable FSInfo sector, or the
    /// 0xFFFFFFFF field): `free_clusters` then recomputes from the FAT, and
    /// `flush` writes the field back as unknown.
    free_count: Option<u32>,
    fs_info_dirty: bool,
    /// Whether this volume has issued any write the device has not been
    /// asked to synchronize yet.
    ///
    /// This is deliberately **not** `fs_info_dirty`. That flag tracks one
    /// specific *hint* (the FSInfo next-free/free-count fields), and the
    /// durability point is not about the hint at all: a file's data, its
    /// directory entry and the FAT chain all have to reach stable media
    /// whether or not the FSInfo hint happens to be clean. Keying the flush
    /// off `fs_info_dirty` is what made `FatVol::flush` return `Ok(())`
    /// having done no device I/O at all on a clean volume.
    writes_since_flush: bool,
}

impl FatVol {
    /// Open a device, auto-detecting either a superfloppy FAT32 (BPB at LBA0)
    /// or an MBR partition of type 0x0b/0x0c.
    pub fn open(dev: BoxBlockDevice) -> Result<Self, VfsError> {
        let mut dev = dev;
        let bpb = match read_bpb(&mut *dev, 0) {
            Ok(b) => b,
            Err(_) => {
                // Not a superfloppy: look for an MBR FAT32 partition and make
                // the filesystem see the volume with the partition at LBA 0.
                let mut sec = [0u8; 512];
                dev.read_sector(0, &mut sec).map_err(|_| VfsError::Io)?;
                let parts = parse_mbr(&sec).map_err(|_| VfsError::Io)?;
                let part = *parts
                    .iter()
                    .find(|p| is_fat32_type(p.type_code))
                    .ok_or(VfsError::Io)?;
                dev = Box::new(PartitionSlice::new(dev, part));
                read_bpb(&mut *dev, 0)?
            }
        };
        let dev_sectors = dev.info().sector_count;
        // Self-consistency: the bootstrap structures must fit inside the medium
        // the device really provides. A volume whose FAT/data region starts at
        // or past either the BPB's declared total or the device's capacity
        // cannot be traversed safely, so fail up front instead of looping.
        if bpb.data_region_start() >= bpb.total_sectors32 as u64 {
            return Err(VfsError::Io);
        }
        if bpb.data_region_start() >= dev_sectors {
            return Err(VfsError::Io);
        }
        let mut vol = Self {
            dev,
            bpb,
            dev_sectors,
            fat_cache: fat_cache::Cache::new(FAT_CACHE_MAX_SECTORS),
            next_free_hint: 2,
            free_count: None,
            fs_info_dirty: false,
            writes_since_flush: false,
        };
        vol.load_fs_info_hint();
        Ok(vol)
    }

    /// Seed `next_free_hint` and `free_count` from the FSInfo sector, when the
    /// volume has one that really is an FSInfo sector.
    ///
    /// The sector is read only when it lies in the reserved run ahead of the
    /// first FAT -- the same guard `flush` uses, so a FAT copy sitting at that
    /// LBA (the `reserved = 1` fixtures) is never mistaken for an FSInfo
    /// sector -- and only when its three signatures match. Both fields are
    /// advisory, so each is validated against the geometry before use: a
    /// next-free outside `2..cluster_budget` falls back to 2 (the no-hint
    /// start), and a free count that is 0xFFFFFFFF or larger than the data
    /// region stays unknown (`None`), leaving `free_clusters` to recompute it
    /// from the FAT. A read failure leaves both at their defaults too: a hint
    /// that cannot be read is a hint that does not exist.
    fn load_fs_info_hint(&mut self) {
        let fsinfo = self.bpb.fs_info_sector as u64;
        let fat_start = self.bpb.reserved_sectors as u64;
        if fsinfo == 0 || fsinfo >= fat_start || fsinfo >= self.dev_sectors {
            return;
        }
        let sec = match self.read_raw_sector(fsinfo) {
            Ok(sec) => sec,
            Err(_) => return,
        };
        // bytes_per_sector >= 512 is validated by read_bpb, so 508 is in bounds.
        if le_u32(&sec, 0) != 0x4161_5252
            || le_u32(&sec, 484) != 0x6141_7272
            || le_u32(&sec, 508) != 0xAA55_0000
        {
            return;
        }
        if let Some(maxc) = self.cluster_budget() {
            // Spec layout: FSI_Free_Count at 488, FSI_Nxt_Free at 492.
            let count = le_u32(&sec, 488);
            if count != 0xFFFF_FFFF && (count as u64) <= maxc.saturating_sub(2) {
                self.free_count = Some(count);
            }
            let next_free = le_u32(&sec, 492);
            if next_free >= 2 && (next_free as u64) < maxc {
                self.next_free_hint = next_free;
            }
        }
    }

    pub fn bpb(&self) -> &Bpb {
        &self.bpb
    }

    pub fn sector_size(&self) -> usize {
        self.bpb.bytes_per_sector as usize
    }

    fn is_eoc(v: u32) -> bool {
        v >= 0x0FFF_FFF8
    }

    /// Upper bound (exclusive) on valid cluster indices, derived from both the
    /// BPB's declared total sector count and the device's real capacity. Every
    /// chain walk needs more steps than the number of clusters that can exist,
    /// so a walk that survives past this bound must be a loop; returning `None`
    /// means the geometry is self-inconsistent and traversal must refuse.
    fn cluster_budget(&self) -> Option<u64> {
        let total = core::cmp::min(self.bpb.total_sectors32 as u64, self.dev_sectors);
        let start = self.bpb.data_region_start();
        if total <= start {
            return None;
        }
        let spc = self.bpb.sectors_per_cluster as u64;
        if spc == 0 {
            return None;
        }
        Some((total - start) / spc + 2)
    }

    /// Is `c` a data cluster this mounted volume actually has?
    ///
    /// **The read path's one validity question about a cluster number.** Every
    /// cluster number the read path accepts comes from outside this crate: a
    /// directory entry's first-cluster field, or a FAT link. Neither is checked
    /// by the medium, and both are ordinary `u32`s, so a corrupt volume can
    /// present any of them -- `0`, `1`, the reserved run, `FAT_BAD`, or a
    /// number past the end of the data region.
    ///
    /// The answer is the same geometry bound every chain walk already takes:
    /// data clusters start at `2` and run to `cluster_budget()` exclusive.
    /// `None` from `cluster_budget` means the volume's geometry does not agree
    /// with the device, and a volume in that state has no cluster a read may
    /// touch, so the answer is `false` rather than a guess.
    ///
    /// This is deliberately **not** folded into [`Bpb::cluster_to_lba`]
    /// (`lib.rs:62`). That function is shared with the write, delete and
    /// allocation paths, and making it fallible would change what those do; the
    /// read path is where the question is asked, and it is answered here.
    ///
    /// Adopted from Workbuddy's `4103a55c`.
    fn is_data_cluster(&self, c: u32) -> bool {
        match self.cluster_budget() {
            Some(top) => Self::in_data_range(c, top),
            None => false,
        }
    }

    /// The range test [`Self::is_data_cluster`] asks, against a budget the
    /// caller has already taken.
    fn in_data_range(c: u32, top: u64) -> bool {
        (c as u64) >= 2 && (c as u64) < top
    }

    // ---- raw sector I/O (also used by the FileSystem layer) ----

    pub fn read_raw_sector(&mut self, lba: u64) -> Result<Vec<u8>, VfsError> {
        read_buffer::read(self.sector_size(), |data| {
            self.dev.read_sector(lba, data).map_err(|_| VfsError::Io)
        })
    }

    pub fn write_raw_sector(&mut self, lba: u64, data: &[u8]) -> Result<(), VfsError> {
        self.dev.write_sector(lba, data).map_err(|_| VfsError::Io)?;
        // A raw write bypasses `set_fat_entry`, so it cannot update the FAT
        // cache: if it landed on a FAT copy 0 sector, that cached sector is
        // now stale -- drop it (it is re-read and re-cached on demand).
        // An uncached `set_fat_entry` may admit its fresh sector afterward;
        // its cached path writes through in place without this invalidation.
        let fat0 = self.bpb.reserved_sectors as u64;
        if lba >= fat0 && lba < fat0 + self.bpb.fat_size32 as u64 {
            self.fat_cache.remove(&(lba - fat0));
        }
        // Raw writes and the cached FAT-cell path both record durability debt.
        // The device acknowledged the sector; whether it survives a power cut is
        // a separate question, answered only by `flush`.
        self.writes_since_flush = true;
        Ok(())
    }

    // ---- FAT tables ----

    /// FAT entry (28-bit value) for `cluster` from the first table.
    pub fn fat_entry(&mut self, cluster: u32) -> Result<u32, VfsError> {
        let cell = cluster as usize * 4;
        let region_idx = (cell / self.sector_size()) as u64;
        let absolute = self.bpb.reserved_sectors as u64 + region_idx;
        let raw = match self.fat_cache.get(&region_idx) {
            Some(sec) => le_u32(sec, cell % self.sector_size()),
            None => {
                let sec = self.read_raw_sector(absolute)?;
                let raw = le_u32(&sec, cell % self.sector_size());
                self.fat_cache.admit(region_idx, sec);
                raw
            }
        };
        Ok(raw & 0x0FFF_FFFF)
    }

    /// Write a 28-bit FAT entry to every FAT copy.
    ///
    /// Copy 0 is the one `fat_entry` reads, so it is written **through** the
    /// cache: a cached cell is edited in place for the device write, restoring
    /// its exact old bytes on failure. An uncached sector is admitted only
    /// after the device write succeeds; index reservation refusal skips it. A failed
    /// copy-0 write therefore leaves both the device and the cache
    /// untouched, and a successful one leaves them equal -- the cache always
    /// matches FAT copy 0. If a *later* copy's write fails, copy 0 has
    /// already committed: the cache still matches it, and `next_free_hint`
    /// was already lowered at the copy-0 commit, so its invariant holds on
    /// that `Err` return too.
    pub fn set_fat_entry(&mut self, cluster: u32, value: u32) -> Result<(), VfsError> {
        let value = value & 0x0FFF_FFFF;
        let cell = cluster as usize * 4;
        let off = cell % self.sector_size();
        let region_idx = (cell / self.sector_size()) as u64;
        for fat in 0..self.bpb.num_fats {
            let base = self.bpb.reserved_sectors as u64 + fat as u64 * self.bpb.fat_size32 as u64;
            let lba = base + region_idx;
            // The cell's old value, for the copy-0 commit bookkeeping below:
            // an alloc is old == 0 -> non-zero, a free is old != 0 -> 0, and
            // a chain link (old != 0 -> non-zero) changes neither count. The
            // old value is masked to the 28 data bits exactly like
            // `fat_entry` and the written value, so a free cell whose
            // reserved high nibble happens to be non-zero still counts as
            // free.
            let old = if fat == 0 {
                if let Some(sec) = self.fat_cache.get_mut(&region_idx) {
                    // Borrow the existing sector; restore its exact cell on refusal.
                    let dev = &mut self.dev;
                    let old = fat_cache::write_cell(sec, off, value, |data| {
                        dev.write_sector(lba, data).map_err(|_| VfsError::Io)
                    })?;
                    self.writes_since_flush = true;
                    old
                } else {
                    let mut sec = self.read_raw_sector(lba)?;
                    let old = fat_cache::write_cell(&mut sec, off, value, |data| {
                        self.write_raw_sector(lba, data)
                    })?;
                    self.fat_cache.admit(region_idx, sec);
                    old
                }
            } else {
                let mut sec = self.read_raw_sector(lba)?;
                fat_cache::write_cell(&mut sec, off, value, |data| {
                    self.write_raw_sector(lba, data)
                })?;
                0
            };
            if fat == 0 {
                if value == 0 {
                    // Copy 0 has committed the free on the device and in the
                    // cache, so the cluster is free *now*: lower the hint
                    // here, not after the mirror copies, so the hint's
                    // invariant holds even if a later copy's write fails.
                    self.next_free_hint = core::cmp::min(self.next_free_hint, cluster);
                }
                // The FSInfo free count rides the same commit: it moves only
                // when copy 0 actually flips a cell across the free/allocated
                // boundary, so a mirror write failing later in the loop
                // leaves it matching copy 0, exactly like the hint.
                if let Some(fc) = self.free_count.as_mut() {
                    if old == 0 && value != 0 {
                        *fc = fc.saturating_sub(1);
                    } else if old != 0 && value == 0 {
                        *fc = fc.saturating_add(1);
                    }
                }
            }
        }
        self.fs_info_dirty = true;
        Ok(())
    }

    // ---- clusters ----

    /// Data LBAs of the cluster chain rooted at `start`: one LBA per cluster,
    /// that cluster's *first* sector, in chain order.
    ///
    /// CONTRACT: this list is a cluster chain, not a sector list. Its length is
    /// therefore the cluster count `chain_len` and `grow_to` need directly, and
    /// `xtask`'s fixture reads its `windows(2)` gaps as inter-cluster hops.
    /// A cluster's remaining `sectors_per_cluster - 1` sectors are contiguous
    /// after its first (`Bpb::cluster_to_lba`), so nothing is lost by naming
    /// only the base. Slot access uses `dir_slot` for the within-cluster
    /// geometry; directory scans expand every base into its contiguous sectors.
    /// Internal callers validate/count the chain and walk it with a cursor,
    /// rather than materializing this public list. Neither representation may
    /// expose a cluster's first sector `sectors_per_cluster` times.
    ///
    /// R13 was the opposite failure: an `spc >= 2` directory exposed
    /// 16 slots/cluster instead of the physical 32, so creating or writing any
    /// entry past a cluster's first sector failed. The fix is the cluster
    /// capacity in `dir_slot` plus the per-sector loops below, and the whole
    /// contract is pinned against the medium by
    /// `dir_slot_counts_one_lba_per_cluster_not_per_sector`,
    /// `directory_entries_use_every_sector_of_a_cluster` and
    /// `r13_directory_write_across_cluster_boundary`.
    pub fn cluster_lbas(&mut self, start: u32) -> Result<Vec<u64>, VfsError> {
        let budget = self.cluster_budget().ok_or(VfsError::Io)?;
        let mut out = Vec::new();
        let mut c = start;
        let mut steps = 0u64;
        loop {
            if !Self::in_data_range(c, budget) || steps >= budget {
                return Err(VfsError::Io);
            }
            steps += 1;
            out.push(self.bpb.cluster_to_lba(c));
            let next = self.fat_entry(c)?;
            if next == FAT_BAD {
                return Err(VfsError::Io);
            }
            if Self::is_eoc(next) {
                return Ok(out);
            }
            c = next;
        }
    }

    /// Number of *clusters* in the chain rooted at `start`, without heap scratch.
    ///
    /// Validate the entire chain just as `cluster_lbas` does. Directory callers
    /// must do this before inspecting even an early matching/free/end slot:
    /// otherwise a corrupt tail could turn the old `Io` into success or a write.
    pub fn chain_len(&mut self, start: u32) -> Result<u32, VfsError> {
        let budget = self.cluster_budget().ok_or(VfsError::Io)?;
        let mut c = start;
        let mut steps = 0u64;
        loop {
            if !Self::in_data_range(c, budget) || steps >= budget {
                return Err(VfsError::Io);
            }
            steps += 1;
            let next = self.fat_entry(c)?;
            if next == FAT_BAD {
                return Err(VfsError::Io);
            }
            if Self::is_eoc(next) {
                return Ok(steps as u32);
            }
            c = next;
        }
    }

    /// Advance a chain cursor `(cluster, index)` to `target`, applying exactly
    /// the per-hop validation `nth_cluster` applies (EOC or out-of-range link
    /// is `Io`). Lets a sequential scan walk a chain once instead of
    /// re-walking from the head for every hop.
    fn advance_to(&mut self, mut c: u32, mut ci: u32, target: u32) -> Result<(u32, u32), VfsError> {
        let budget = self.cluster_budget().ok_or(VfsError::Io)?;
        // Same hop cap as `nth_cluster`: beyond budget-1 the target cannot
        // exist, so a hostile caller cannot force an O(device) walk.
        if budget <= 1 || target as u64 >= budget - 1 {
            return Err(VfsError::Io);
        }
        if !Self::in_data_range(c, budget) {
            return Err(VfsError::Io);
        }
        while ci < target {
            let next = self.fat_entry(c)?;
            if Self::is_eoc(next) || !Self::in_data_range(next, budget) {
                return Err(VfsError::Io);
            }
            c = next;
            ci += 1;
        }
        Ok((c, ci))
    }

    fn chain_tail(&mut self, start: u32) -> Result<u32, VfsError> {
        let budget = self.cluster_budget().ok_or(VfsError::Io)?;
        let mut c = start;
        let mut steps = 0u64;
        loop {
            if !Self::in_data_range(c, budget) || steps >= budget {
                return Err(VfsError::Io);
            }
            steps += 1;
            let next = self.fat_entry(c)?;
            if Self::is_eoc(next) {
                return Ok(c);
            }
            c = next;
        }
    }

    fn nth_cluster(&mut self, start: u32, n: u32) -> Result<u32, VfsError> {
        let budget = self.cluster_budget().ok_or(VfsError::Io)?;
        // `n` hops land on cluster number `start + n`; beyond budget-1 the
        // target cannot exist, so a hostile caller cannot force an O(device)
        // walk pretending to chase a long chain.
        if budget <= 1 || n as u64 >= budget - 1 {
            return Err(VfsError::Io);
        }
        // **`n == 0` returns `start` itself, so `start` must be checked here.**
        // The loop below only validates what it *follows*, and `start` is the
        // one cluster number that reaches the caller without being followed --
        // which is precisely the corrupted directory entry's first-cluster
        // field. Measured before this guard, on a volume whose entry for an
        // existing file names cluster `0`: a debug build panicked inside
        // `cluster_to_lba` ("attempt to subtract with overflow", `lib.rs:63`)
        // and a release build answered `Ok(n)` with the bytes of LBA 2 and 3 --
        // the *reserved* run behind the boot sector and FSInfo -- as the file's
        // content, because the wrapped `c - 2` landed back inside the volume.
        // Cluster `1` was the same shape and returned the **FAT tables** (LBA
        // 4-5 on this volume: both copies, one sector each).
        if !Self::in_data_range(start, budget) {
            return Err(VfsError::Io);
        }
        let mut c = start;
        for _ in 0..n {
            let next = self.fat_entry(c)?;
            if Self::is_eoc(next) {
                return Err(VfsError::Io);
            }
            // A link is validated *before* it is followed, so a corrupt link
            // never becomes the argument of the next `fat_entry`. Without
            // this, a link of `0x0FFF_FFF0` sent the walk to the FAT sector
            // that would hold its cell -- LBA 2097156, past the device's own
            // capacity -- so the answer was `Io` earned by the medium's bounds
            // check rather than by this filesystem, and it cost a read outside
            // the volume to get there. `FAT_BAD` is not end-of-chain (`is_eoc`
            // starts at `0x0FFF_FFF8`), so it is a cluster number here and has
            // to be refused like any other.
            if !Self::in_data_range(next, budget) {
                return Err(VfsError::Io);
            }
            c = next;
        }
        Ok(c)
    }

    /// Read one cluster (exactly `bytes_per_cluster` bytes).
    ///
    /// **Refuses a cluster this volume does not have, before any arithmetic.**
    /// `Bpb::cluster_to_lba` (`lib.rs:62`) is
    /// `data_region_start + (c - 2) * spc`, and its own documentation states the
    /// precondition `c >= 2`. A corrupt chain can present anything, and the
    /// failures that produced were different in each profile. Measured on a
    /// 64-cluster fixture whose backing device is deliberately **larger** than
    /// the volume the BPB describes (134 sectors declared, 166 served), so an
    /// out-of-region LBA is served rather than refused:
    ///
    /// | cluster named | debug | release | where the read landed |
    /// |---|---|---|---|
    /// | `0` | panic, `lib.rs:63` | `Ok(1024)` | LBA 2-3, the reserved run |
    /// | `1` | panic | `Ok(1024)` | LBA 4-5, **the FAT tables** |
    /// | `0x0FFF_FFF0` | `Err(Io)` | `Err(Io)` | LBA 536870882, off the device |
    /// | `66` | `Ok(1024)` | `Ok(1024)` | LBA 134-135, past the volume, **inside the device** |
    ///
    /// The last row is the one a fixture cannot be trusted to catch on its own:
    /// the read *succeeded* and returned whatever the backing store held outside
    /// the mounted volume -- in both profiles, and as `Ok`, not as a lucky error.
    /// The first three are visible only to a device that bounds-checks, which is
    /// a property of the device and not of this filesystem. The guard is what
    /// makes the answer the same in both profiles and independent of how large
    /// the device happens to be.
    ///
    /// Refusing is `Io`, the error this crate already returns for a chain it
    /// cannot trust (`cluster_lbas` on `c < 2`, `next == FAT_BAD`, or an
    /// exhausted budget). A read that cannot name a real cluster is the same
    /// kind of statement.
    ///
    /// Adopted from Workbuddy's `4103a55c`.
    pub fn read_cluster(&mut self, cluster: u32) -> Result<Vec<u8>, VfsError> {
        if !self.is_data_cluster(cluster) {
            return Err(VfsError::Io);
        }
        let start = self.bpb.cluster_to_lba(cluster);
        read_buffer::read(self.bpb.bytes_per_cluster() as usize, |data| {
            self.dev.read(start, data).map_err(|_| VfsError::Io)
        })
    }

    /// Write one cluster (exactly `bytes_per_cluster` bytes).
    pub fn write_cluster(&mut self, cluster: u32, data: &[u8]) -> Result<(), VfsError> {
        if data.len() != self.bpb.bytes_per_cluster() as usize {
            return Err(VfsError::InvalidPath);
        }
        let start = self.bpb.cluster_to_lba(cluster);
        self.dev.write(start, data).map_err(|_| VfsError::Io)
    }

    /// Allocate the first free cluster (marks it end-of-chain).
    ///
    /// Returns [`VfsError::NoSpace`] -- not `Io` -- when the scan completes
    /// over a trustworthy geometry and finds nothing free. The two failures
    /// this function can produce are opposite facts, and the caller is
    /// entitled to tell them apart:
    ///
    /// * `NoSpace` -- the volume is full. Nothing is wrong with the medium.
    /// * `Io` -- the geometry is self-inconsistent, or a FAT sector could not
    ///   be read. The free-cluster question was never answered.
    ///
    /// Collapsing the first into the second is what let a guest probe report
    /// an exhausted volume as "an unusable path"
    /// (`artifacts/workbuddy-storage-reuse-20261007`).
    pub fn alloc_cluster(&mut self) -> Result<u32, VfsError> {
        // Bound the scan by the geometry the medium can really hold: a BPB
        // claiming a huge total while the device is small must not turn the
        // search into an unbounded loop.
        let maxc = self.cluster_budget().ok_or(VfsError::Io)?;
        if maxc <= 2 {
            return Err(VfsError::Io);
        }
        // Scan from the hint; because no cluster below the hint is free (see
        // the field's doc), the first free cluster at or above
        // it is the same one a full scan from 2 would return. The wrap-around
        // pass keeps the answer exact even if the invariant were ever broken.
        let start = core::cmp::max(2, core::cmp::min(self.next_free_hint, maxc as u32 - 1));
        for c in start..maxc as u32 {
            if self.fat_entry(c)? == 0 {
                self.set_fat_entry(c, FAT_EOC)?;
                self.next_free_hint = c + 1;
                return Ok(c);
            }
        }
        for c in 2..start {
            if self.fat_entry(c)? == 0 {
                self.set_fat_entry(c, FAT_EOC)?;
                self.next_free_hint = c + 1;
                return Ok(c);
            }
        }
        // Every cluster in range was examined and none was free. That is a
        // statement about the volume's occupancy, not about the device.
        Err(VfsError::NoSpace)
    }

    /// How many clusters the first FAT currently marks free.
    ///
    /// This is the **accountant**: it reads the allocation map directly and
    /// never writes, allocates, or grows anything, so it can be taken before
    /// and after an operation without perturbing what it measures. Every
    /// capacity claim in this crate's tests is graded against it, and it is
    /// deliberately the only such implementation -- a second counter that
    /// could disagree with this one would make an entry/exit equality check
    /// unable to notice that both sides shared a bug.
    ///
    /// `Err(Io)` means the count could not be taken (untrustworthy geometry,
    /// or a FAT sector that would not read). It is never a free count of
    /// zero: a caller that needs "is it full?" must not read a failed
    /// measurement as an answer.
    pub fn free_clusters(&mut self) -> Result<u32, VfsError> {
        let top = self.cluster_budget().ok_or(VfsError::Io)?;
        if top <= 2 {
            return Err(VfsError::Io);
        }
        let mut free = 0u32;
        for c in 2..top as u32 {
            if self.fat_entry(c)? == 0 {
                free += 1;
            }
        }
        Ok(free)
    }

    /// Free every cluster of the chain rooted at `start`.
    pub fn free_chain(&mut self, start: u32) -> Result<(), VfsError> {
        let budget = self.cluster_budget().ok_or(VfsError::Io)?;
        let mut c = start;
        let mut steps = 0u64;
        loop {
            if c < 2 || steps >= budget {
                break;
            }
            steps += 1;
            let next = self.fat_entry(c)?;
            self.set_fat_entry(c, 0)?;
            if Self::is_eoc(next) {
                break;
            }
            c = next;
        }
        Ok(())
    }

    // ---- directory entries ----

    /// Resolve directory slot `idx` -- 0-based across the whole chain `lbas` --
    /// to the sector LBA holding it and its byte offset inside that sector.
    ///
    /// A directory cluster holds `bytes_per_cluster / 32` entries and *every*
    /// sector of it is addressable: on a 1 KiB cluster, slot 16 is entry 0 of
    /// the cluster's second sector, not entry 0 of the next cluster. Every
    /// directory walker in this module must agree on that, or the layout one
    /// of them writes is invisible to another (a file whose entry lands past
    /// the first sector then cannot even have its size updated -- the failure
    /// `set_file_size` reports as `Io`) while the volume is not full.
    fn dir_slot(&self, lbas: &[u64], idx: usize) -> Option<(u64, usize)> {
        let per_cluster = (self.bpb.bytes_per_cluster() / 32) as usize;
        let per_sector = self.sector_size() / 32;
        if per_cluster == 0 || per_sector == 0 {
            return None;
        }
        let within = idx % per_cluster;
        let cl = *lbas.get(idx / per_cluster)?;
        Some((
            cl + (within / per_sector) as u64,
            (within % per_sector) * 32,
        ))
    }

    /// Validate the whole directory chain, then locate one slot with constant scratch.
    fn dir_slot_in_chain(&mut self, dc: u32, idx: usize) -> Result<Option<(u64, usize)>, VfsError> {
        let count = self.chain_len(dc)?;
        let per_cluster = (self.bpb.bytes_per_cluster() / 32) as usize;
        if per_cluster == 0 || idx / per_cluster >= count as usize {
            return Ok(None);
        }
        let cluster = self.nth_cluster(dc, (idx / per_cluster) as u32)?;
        // Reuse the existing slot geometry on this one cluster, without an LBA Vec.
        Ok(self.dir_slot(&[self.bpb.cluster_to_lba(cluster)], idx % per_cluster))
    }

    pub fn read_dir_entry_at(&mut self, dc: u32, idx: usize) -> Result<[u8; 32], VfsError> {
        let (lba, off) = self.dir_slot_in_chain(dc, idx)?.ok_or(VfsError::NotFound)?;
        let sec = self.read_raw_sector(lba)?;
        Ok(sec[off..off + 32].try_into().unwrap())
    }

    pub fn write_dir_entry_at(
        &mut self,
        dc: u32,
        idx: usize,
        entry: &[u8; 32],
    ) -> Result<(), VfsError> {
        let (lba, off) = self.dir_slot_in_chain(dc, idx)?.ok_or(VfsError::Io)?;
        let mut sec = self.read_raw_sector(lba)?;
        sec[off..off + 32].copy_from_slice(entry);
        self.write_raw_sector(lba, &sec)
    }

    /// Find an entry by 8.3 name. Returns (slot index, first cluster, size, attrs).
    pub fn find_in_dir(
        &mut self,
        dc: u32,
        short: &[u8; 11],
    ) -> Result<(usize, u32, u32, u8), VfsError> {
        let count = self.chain_len(dc)?;
        let mut cursor = (dc, 0);
        let per = self.sector_size() / 32;
        let nsec = self.bpb.sectors_per_cluster as usize;
        let mut idx = 0usize;
        for ci in 0..count {
            cursor = self.advance_to(cursor.0, cursor.1, ci)?;
            let cl = self.bpb.cluster_to_lba(cursor.0);
            for s in 0..nsec {
                let sec = self.read_raw_sector(cl + s as u64)?;
                for e in 0..per {
                    let ent = entry_slot(&sec, e);
                    if ent[0] == 0x00 {
                        return Err(VfsError::NotFound); // dir end marker
                    }
                    if ent[0] == 0xe5 || ent[11] & ATTR_LFN == ATTR_LFN {
                        idx += 1;
                        continue;
                    }
                    if &ent[0..11] == short {
                        let cluster = (le_u16(&ent, 20) as u32) << 16 | le_u16(&ent, 26) as u32;
                        return Ok((idx, cluster, le_u32(&ent, 28), ent[11]));
                    }
                    idx += 1;
                }
            }
        }
        Err(VfsError::NotFound)
    }

    /// Append `entry` to a directory, growing its chain if needed.
    pub fn append_dir_entry(&mut self, dc: u32, entry: &[u8; 32]) -> Result<usize, VfsError> {
        let count = self.chain_len(dc)?;
        let mut cursor = (dc, 0);
        let per = self.sector_size() / 32;
        let nsec = self.bpb.sectors_per_cluster as usize;
        let mut idx = 0usize;
        for ci in 0..count {
            cursor = self.advance_to(cursor.0, cursor.1, ci)?;
            let cl = self.bpb.cluster_to_lba(cursor.0);
            for s in 0..nsec {
                let lba = cl + s as u64;
                let mut sec = self.read_raw_sector(lba)?;
                for e in 0..per {
                    let first = sec[e * 32];
                    if first == 0xe5 || first == 0x00 {
                        sec[e * 32..e * 32 + 32].copy_from_slice(entry);
                        self.write_raw_sector(lba, &sec)?;
                        return Ok(idx);
                    }
                    idx += 1;
                }
            }
        }
        let tail = self.chain_tail(dc)?;
        save_alloc::grow_directory(self, dc, tail, idx, entry)
    }

    // ---- file data ----

    /// Grow (or create) the chain rooted at `*first` so it spans `need_bytes`.
    ///
    /// All-or-nothing. The clusters are allocated *before* any byte is stored,
    /// so a growth that cannot be completed must have no caller-visible
    /// effect: on any failure the clusters this call linked in are given back,
    /// and a chain it created outright leaves `*first` as it found it. A
    /// failure that kept them would charge the volume for a file length that
    /// was never published -- on the 64-cluster writable fixture one failed
    /// 4096-byte probe cost three clusters, and that is how one repeat-boot
    /// capacity failure became three
    /// (`artifacts/workbuddy-storage-reuse-20261007`).
    ///
    /// The give-back is best-effort: if the medium also refuses the writes
    /// that would free the clusters, the *original* failure is still what the
    /// caller sees. Substituting a rollback fault would name the wrong cause
    /// and hide the one that actually stopped the write.
    pub fn grow_to(&mut self, first: &mut u32, need_bytes: u64) -> Result<(), VfsError> {
        if need_bytes == 0 {
            return Ok(());
        }
        // The cluster count must be representable, and it is computed *before*
        // anything is allocated. `need_bytes.div_ceil(bpc) as u32` truncated: a
        // request of 2^42 bytes on 1024-byte clusters asks for exactly 2^32
        // clusters, which the cast narrowed to zero, so this returned Ok having
        // linked nothing at all -- and the caller's own absolute-position
        // index then wrapped onto cluster 0 of the file. Refusing above the
        // eager allocation means a refusal charges the volume nothing instead
        // of leaving a chain to be given back. Adopted from Workbuddy's
        // `aeef521`.
        let bpc = self.bpb.bytes_per_cluster();
        let need = u32::try_from(need_bytes.div_ceil(bpc)).map_err(|_| VfsError::OutOfRange)?;
        let created = *first == 0;
        if created {
            *first = self.alloc_cluster()?;
        }
        let have = self.chain_len(*first)?;
        let tail = self.chain_tail(*first)?;
        self.grow_loop(first, need, created, have, tail)
    }

    /// As [`Self::grow_to`], for a caller that already walked the chain and
    /// holds its length and tail (`have`, `tail`); the grow loop then links
    /// without re-walking per allocation.
    fn grow_to_walked(
        &mut self,
        first: &mut u32,
        need_bytes: u64,
        have: u32,
        tail: u32,
    ) -> Result<(), VfsError> {
        if need_bytes == 0 {
            return Ok(());
        }
        let bpc = self.bpb.bytes_per_cluster();
        let need = u32::try_from(need_bytes.div_ceil(bpc)).map_err(|_| VfsError::OutOfRange)?;
        let created = *first == 0;
        if created {
            *first = self.alloc_cluster()?;
            // the fresh chain is exactly the one cluster just allocated
            return self.grow_loop(first, need, created, 1, *first);
        }
        self.grow_loop(first, need, created, have, tail)
    }

    fn grow_loop(
        &mut self,
        first: &mut u32,
        need: u32,
        created: bool,
        have: u32,
        mut tail: u32,
    ) -> Result<(), VfsError> {
        let mut grown = have;
        // After each link the new cluster IS the tail, so the loop must not
        // re-walk the chain per allocation (that made growing a file
        // O(clusters^2) FAT reads).
        while grown < need {
            let new = match self.alloc_cluster() {
                Ok(c) => c,
                Err(e) => return self.undo_growth(first, created, have, e),
            };
            if let Err(e) = self.set_fat_entry(tail, new) {
                // `new` carries an end-of-chain marker but is not reachable
                // from the file yet, so freeing it here gives back nothing the
                // caller was ever shown.
                let _ = self.free_chain(new);
                return self.undo_growth(first, created, have, e);
            }
            tail = new;
            grown += 1;
        }
        Ok(())
    }

    /// Give back everything a failed [`Self::grow_to`] linked in, then return
    /// the failure that caused it.
    fn undo_growth(
        &mut self,
        first: &mut u32,
        created: bool,
        have: u32,
        err: VfsError,
    ) -> Result<(), VfsError> {
        if created {
            let _ = self.free_chain(*first);
            *first = 0;
        } else {
            let _ = self.trim_chain_to(*first, have);
        }
        Err(err)
    }

    /// Truncate the chain rooted at `first` to exactly `keep` clusters, free
    /// the rest, and end what remains with a proper end-of-chain marker.
    ///
    /// `keep == 0` frees the whole chain. A chain already no longer than
    /// `keep` is left alone rather than reported as a fault: this is a
    /// give-back, and a give-back that finds nothing to give back has
    /// succeeded.
    fn trim_chain_to(&mut self, first: u32, keep: u32) -> Result<(), VfsError> {
        if keep == 0 {
            return self.free_chain(first);
        }
        let budget = self.cluster_budget().ok_or(VfsError::Io)?;
        let mut c = first;
        let mut steps = 1u64;
        while steps < u64::from(keep) {
            let next = self.fat_entry(c)?;
            if Self::is_eoc(next) {
                return Ok(());
            }
            c = next;
            steps += 1;
            if steps > budget {
                return Err(VfsError::Io);
            }
        }
        let next = self.fat_entry(c)?;
        if Self::is_eoc(next) {
            return Ok(());
        }
        self.set_fat_entry(c, FAT_EOC)?;
        self.free_chain(next)
    }

    /// Read up to `buf.len()` bytes of a file starting at `offset`, returning how
    /// many were actually placed: fewer near the end, zero at or past it. A
    /// read that returns zero writes no byte of the caller's buffer and asks the
    /// device for no sector.
    pub fn read_file(
        &mut self,
        first: u32,
        size: u32,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<usize, VfsError> {
        if buf.is_empty() {
            return Ok(0);
        }
        let size = size as u64;
        let begin = offset;
        // The end comes from what is left, never from `offset + buf.len()`. This
        // is a `pub fn` on a `pub struct`, so `offset` is any `u64` a caller
        // holds, and that add overflowed on the bytes before this change: debug
        // answered `attempt to add with overflow` at it, and release wrapped
        // `end` below `begin`, so the old `begin >= end` guard answered `Ok(0)` by
        // accident rather than by decision. `FileSystem::read` cannot reach
        // either -- its cursor is the checked `0..=i64::MAX` domain, which is why
        // the high-seek refusal stays where it is and is tested separately.
        // Deriving `take` first leaves every read that fits exactly as it was.
        let remaining = size.saturating_sub(begin);
        let take = core::cmp::min(remaining, buf.len() as u64);
        if take == 0 {
            return Ok(0);
        }
        let end = begin + take;
        let bpc = self.bpb.bytes_per_cluster();
        let start_ci = (begin / bpc) as u32;
        let start_in = (begin % bpc) as usize;
        let mut cl = self.nth_cluster(first, start_ci)?;
        let mut written = 0usize;
        let mut in_cl = start_in;
        let mut pos = begin;
        let budget = self.cluster_budget().ok_or(VfsError::Io)?;
        while pos < end {
            let remaining = end - pos;
            // A partial cluster at either end of the range (a mid-cluster
            // start, or a tail shorter than one cluster) is read one cluster
            // at a time, exactly as before. Whole clusters in between are
            // gathered into runs of physically contiguous clusters and read
            // with ONE multi-sector device request per run, straight into
            // the caller's buffer, instead of one request per sector.
            if in_cl != 0 || remaining < bpc {
                let full = self.read_cluster(cl)?;
                let take = core::cmp::min(remaining as usize, bpc as usize - in_cl);
                buf[written..written + take].copy_from_slice(&full[in_cl..in_cl + take]);
                written += take;
                pos += take as u64;
                in_cl = 0;
                if pos >= end {
                    break;
                }
                let next = self.fat_entry(cl)?;
                if Self::is_eoc(next) {
                    break;
                }
                // The old loop validated this link one `read_cluster` later
                // (`is_data_cluster`); keep refusing before any LBA is
                // derived from it.
                if !Self::in_data_range(next, budget) {
                    return Err(VfsError::Io);
                }
                cl = next;
                continue;
            }
            // `cluster_to_lba` is linear in the cluster number
            // (`data_start + (c - 2) * spc`), so chain links that name
            // consecutive cluster numbers form one contiguous LBA run.
            // Gather the longest such prefix of the chain that still fits in
            // [pos, end). Every link is range-validated before it is
            // followed, exactly as `nth_cluster` does.
            if !Self::in_data_range(cl, budget) {
                return Err(VfsError::Io);
            }
            let max_run = remaining / bpc; // whole clusters that fit
            let mut run = 1u64; // clusters confirmed in the run so far
            let mut next = self.fat_entry(cl)?; // link out of the run's last cluster
            while run < max_run
                && !Self::is_eoc(next)
                && Self::in_data_range(next, budget)
                && (next as u64) == cl as u64 + run
            {
                run += 1;
                next = self.fat_entry(next)?;
            }
            let bytes = run * bpc;
            let lba = self.bpb.cluster_to_lba(cl);
            self.dev
                .read(lba, &mut buf[written..written + bytes as usize])
                .map_err(|_| VfsError::Io)?;
            written += bytes as usize;
            pos += bytes;
            if pos >= end {
                break;
            }
            if Self::is_eoc(next) {
                break;
            }
            if !Self::in_data_range(next, budget) {
                // The old per-cluster loop reached the same refusal one
                // `read_cluster` later: a link naming no cluster of this
                // volume is `Io`.
                return Err(VfsError::Io);
            }
            cl = next;
        }
        Ok(written)
    }

    /// Write `data` at `offset`, growing the chain + updating `*size`.
    ///
    /// Refusals that reach no medium at all: an empty `data` changes nothing
    /// (no length, no chain, no sector), and an `offset + data.len()` the
    /// recorded `u32` length cannot hold is answered `OutOfRange` before the
    /// FAT is read. A beyond-EOF write zero-fills the hole it publishes, so
    /// the bytes between the old length and `offset` read as zeros rather than
    /// as whatever the medium held before these clusters were allocated.
    ///
    /// All-or-nothing in the same sense as [`Self::grow_to`]: if the medium
    /// refuses any part of the payload, the chain is trimmed back to the
    /// length it had on entry, so a write that reported failure leaves the
    /// volume no worse off than before it was attempted. Without that, a
    /// device error mid-payload silently keeps the growth the caller was told
    /// did not happen -- invisible to any check that only counts free space at
    /// entry and exit of a *successful* write.
    pub fn write_file_at(
        &mut self,
        first: &mut u32,
        offset: u64,
        data: &[u8],
        size: &mut u32,
    ) -> Result<(), VfsError> {
        // An empty write writes nothing, and it is decided first -- above the
        // `chain_len` below, which reads the FAT. Zero bytes were requested, so
        // nothing about the file may change: not its length, not its chain, not
        // the medium. Falling through used to allocate a cluster, zero a hole
        // and publish a longer length for a caller that asked to change
        // nothing. Adopted from Workbuddy's `aeef521`.
        if data.is_empty() {
            return Ok(());
        }
        // The range preflight. The recorded length is a `u32` -- the directory
        // entry stores it in four bytes -- so `u32::MAX` is the highest end that
        // can ever be published, and the end is computed with a checked add
        // because a direct caller may pass any `u64` for `offset`. Both halves
        // were missing, and the failure was silent: `end as u32` truncated, so
        // an unrepresentable end could be stored as a length unrelated to what
        // was written. Refusing here, before the FAT is read and before
        // anything is allocated, keeps a refusal free of every side effect.
        // Adopted from Workbuddy's `aeef521`.
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or(VfsError::OutOfRange)?;
        if end > u32::MAX as u64 {
            return Err(VfsError::OutOfRange);
        }
        let (have_before, tail_before) = if *first == 0 {
            (0, 0)
        } else {
            (self.chain_len(*first)?, self.chain_tail(*first)?)
        };
        self.grow_to_walked(first, end, have_before, tail_before)?;
        // The hole. A write may start past the current end of the file -- seek
        // beyond EOF, then write -- and FAT32 has no sparse files: the chain has
        // to span the whole range, so `grow_to` above already allocated it.
        // What it has not done is initialize it. A freshly allocated cluster
        // holds whatever the medium held before it was allocated (a deleted
        // file's bytes), and the payload below writes only
        // `[offset, offset + len)`, so without this the length the caller
        // publishes covers `[size, offset)` bytes nobody wrote.
        //
        // The VFS settles the policy rather than leaving it to preference:
        // `aios_vfs`'s own reference implementation `MemFs::write` resizes with
        // `0`, and `memfs_append_grows_through_sparse_resize` asserts that the
        // gap reads as zeros. So a beyond-EOF write is supported and its hole
        // must read as zeros -- rejecting it would make this filesystem
        // non-conformant with the trait's model.
        //
        // Ordering: this runs before the payload, and both are written to the
        // device before `FileSystem::write` publishes the length through
        // `set_file_size`. The zeros are therefore on the medium before anything
        // claims the length that describes them. Failure rolls the growth back
        // exactly like the payload loop does. Adopted from Workbuddy's
        // `bd901f0`.
        if offset > *size as u64 {
            if let Err(e) = self.zero_range(*first, *size as u64, offset) {
                let _ = self.undo_write(first, have_before);
                return Err(e);
            }
        }
        let bpc = self.bpb.bytes_per_cluster();
        // The chunk walk derives its cluster from the *absolute* position, so a
        // write starting at an unaligned offset has to be clipped to the end of
        // the cluster it starts in. Stepping by a whole cluster and copying
        // `chunk.len()` bytes from `in_cl` is only correct when `in_cl == 0`:
        // for any unaligned start it computes a slice range past the cluster
        // end and panics. Adopted from Workbuddy's `bd901f0`.
        let mut done = 0usize;
        // The chunk walk is sequential, so keep a chain cursor and advance it
        // forward instead of re-walking from the head per cluster.
        let mut cursor = (*first, 0u32);
        while done < data.len() {
            let abs = offset + done as u64;
            let ci = (abs / bpc) as u32;
            let in_cl = (abs % bpc) as usize;
            let take = core::cmp::min(data.len() - done, bpc as usize - in_cl);
            let cl = match self.advance_to(cursor.0, cursor.1, ci) {
                Ok((c, i)) => {
                    cursor = (c, i);
                    c
                }
                Err(e) => {
                    let _ = self.undo_write(first, have_before);
                    return Err(e);
                }
            };
            let step = match self.read_cluster(cl) {
                Ok(mut full) => {
                    full[in_cl..in_cl + take].copy_from_slice(&data[done..done + take]);
                    self.write_cluster(cl, &full)
                }
                Err(e) => Err(e),
            };
            if let Err(e) = step {
                let _ = self.undo_write(first, have_before);
                return Err(e);
            }
            done += take;
        }
        if end > *size as u64 {
            // `end <= u32::MAX` was established by the preflight above, so this
            // cast is exact -- it used to be the truncation that silently stored
            // a length the caller never asked for.
            *size = end as u32;
        }
        Ok(())
    }

    /// Zero `[from, to)` inside a chain that already spans it.
    ///
    /// Read-modify-write per cluster rather than whole-cluster writes, so bytes
    /// of a boundary cluster that lie *outside* the range keep their content:
    /// the range may begin inside the file's last live cluster, and the bytes
    /// before `from` are the file's own data.
    ///
    /// Callers must roll back the chain themselves on failure -- this undoes
    /// nothing, exactly like the payload loop beside it. Adopted from
    /// Workbuddy's `bd901f0`.
    fn zero_range(&mut self, first: u32, from: u64, to: u64) -> Result<(), VfsError> {
        if from >= to {
            return Ok(());
        }
        let bpc = self.bpb.bytes_per_cluster();
        let mut pos = from;
        let mut cursor = (first, 0u32);
        while pos < to {
            let ci = (pos / bpc) as u32;
            let in_cl = (pos % bpc) as usize;
            let take = core::cmp::min((to - pos) as usize, bpc as usize - in_cl);
            let (cl, i) = self.advance_to(cursor.0, cursor.1, ci)?;
            cursor = (cl, i);
            let mut full = self.read_cluster(cl)?;
            for b in &mut full[in_cl..in_cl + take] {
                *b = 0;
            }
            self.write_cluster(cl, &full)?;
            pos += take as u64;
        }
        Ok(())
    }

    /// Give back the growth a failed [`Self::write_file_at`] made.
    fn undo_write(&mut self, first: &mut u32, have_before: u32) -> Result<(), VfsError> {
        if have_before == 0 {
            let _ = self.free_chain(*first);
            *first = 0;
            Ok(())
        } else {
            self.trim_chain_to(*first, have_before)
        }
    }

    /// Update the on-disk 32-bit file size of the short-name entry whose first
    /// cluster matches `target`, scanning all directories reachable from root.
    ///
    /// Returns `Err(VfsError::Io)` if no directory entry names `target` --
    /// this is a metadata-update **failure**, not a no-op, and callers
    /// (`FileSystem::write`) must not treat it as success. A prior version
    /// of this function fell through to `Ok(())` when the scan completed
    /// without a match, which meant `write()` could report a successful
    /// write to its own caller while the file's on-disk declared size stayed
    /// stale -- data landed on the medium, but nothing pointed at the new
    /// length. Found and fixed during the filesystem-resilience audit's
    /// write/flush failure-semantics trace, not assumed safe from a
    /// read-only reading of the code.
    pub fn set_file_size(&mut self, target: u32, size: u32) -> Result<(), VfsError> {
        if target < 2 {
            return Ok(());
        }
        let mut walk = save_alloc::Walk::new(self.bpb.root_cluster, save_alloc::reserve_walk)?;
        let budget = self.cluster_budget().ok_or(VfsError::Io)?;
        while let Some(dc) = walk.next()? {
            let mut cl = dc;
            let mut steps = 0u64;
            let nsec = self.bpb.sectors_per_cluster as usize;
            'chain: loop {
                if !Self::in_data_range(cl, budget) || steps >= budget {
                    break 'chain;
                }
                steps += 1;
                for i in 0..nsec {
                    let lba = self.bpb.cluster_to_lba(cl) + i as u64;
                    let mut sec = self.read_raw_sector(lba)?;
                    for e in 0..16 {
                        let o = e * 32;
                        let first = sec[o];
                        if first == 0x00 {
                            break 'chain;
                        }
                        if first == 0xe5 {
                            continue;
                        }
                        let lo = u16::from_le_bytes([sec[o + 26], sec[o + 27]]) as u32;
                        let hi = u16::from_le_bytes([sec[o + 20], sec[o + 21]]) as u32;
                        let fc = (hi << 16) | lo;
                        if sec[o + 11] & ATTR_DIRECTORY != 0 {
                            if fc >= 2 {
                                walk.queue(fc)?;
                            }
                        } else if fc == target {
                            sec[o + 28..o + 32].copy_from_slice(&size.to_le_bytes());
                            self.write_raw_sector(lba, &sec)?;
                            return Ok(());
                        }
                    }
                }
                let next = self.fat_entry(cl)?;
                if Self::is_eoc(next) {
                    break 'chain;
                }
                cl = next;
            }
        }
        Err(VfsError::Io)
    }

    /// Write cached FSInfo hints back, then synchronize the device.
    ///
    /// ## What this function is for
    ///
    /// Two different things live here and they must not be confused:
    ///
    /// 1. **The FSInfo hint.** `next-free`/`free-count` are advisory; the
    ///    filesystem recomputes them if they are unknown. Writing them is
    ///    housekeeping.
    /// 2. **The durability barrier.** This is the point at which the volume
    ///    asks the device to move everything it has acknowledged into stable
    ///    media. It is the *only* thing here that makes a preceding write
    ///    survive a power cut.
    ///
    /// The old implementation only ever did (1), and only when the hint was
    /// dirty — so on a clean volume it returned `Ok(())` having issued no
    /// device I/O whatsoever, and on a dirty one it returned `Ok(())` once a
    /// single FSInfo sector was acknowledged. Callers read that as "the file
    /// is on disk". It was not.
    ///
    /// ## Why the clean path is now different
    ///
    /// The trigger is [`Self::writes_since_flush`], not `fs_info_dirty`: if
    /// this volume has written *anything* since the last barrier, the barrier
    /// is owed, even when the FSInfo hint happens to be clean. A volume that
    /// has written nothing — a read-only mount, or a close with no writes
    /// behind it — still returns `Ok(())` without touching the device, which
    /// is what preserves the existing read-only behaviour.
    ///
    /// ## Errors
    ///
    /// [`VfsError::Unsupported`] means the device has no flush at all. That is
    /// deliberately distinct from [`VfsError::Io`]: a caller that needs a
    /// durability guarantee must refuse its operation either way, but only
    /// the second is a fault. The write debt is *not* cleared on failure, so
    /// a later flush retries the barrier rather than believing it was done.
    pub fn flush(&mut self) -> Result<(), VfsError> {
        if !self.writes_since_flush {
            // Nothing this volume wrote is waiting on the device. This is the
            // read-only path as well: a mount that never wrote cannot owe a
            // barrier, and must not start reporting failures merely because
            // the device lacks a flush.
            return Ok(());
        }
        if self.fs_info_dirty {
            // The hint is advisory, so it is never worth a FAT entry. A volume
            // formatted with `reserved_sectors = 1` (the test fixture and the
            // kernel's ipctest image both do this) puts its FSInfo sector on
            // top of FAT copy 0's first sector: writing the hint there erases
            // every FAT cell living in that sector -- at 512 B sectors that
            // is clusters 0..127, and the hint write itself zeroes the cell at
            // offset 488, cluster 122. A directory chain grown into such a
            // cluster (at spc=8, growing past one 128-slot cluster links
            // exactly cluster 122) then reads back as 0 -- not EOC -- and the
            // next `cluster_lbas` walk follows it to cluster 0 and fails with
            // `Io`. So the hint is written only when the FSInfo sector really
            // is inside the reserved run, ahead of the first FAT.
            let fsinfo = self.bpb.fs_info_sector as u64;
            let fat_start = self.bpb.reserved_sectors as u64;
            if fsinfo != 0 && fsinfo < fat_start {
                let mut sec = self.read_raw_sector(fsinfo)?;
                // Spec layout: FSI_Free_Count at 488, FSI_Nxt_Free at 492.
                // Free count: the count kept in step with FAT copy 0 since
                // mount, else 0xFFFFFFFF (unknown), so nothing can read a
                // stale number out of the sector.
                let count = self.free_count.unwrap_or(0xFFFF_FFFF);
                sec[488..492].copy_from_slice(&count.to_le_bytes());
                // Next free: the in-memory hint when it names a real cluster
                // of this volume, else 0xFFFFFFFF (the spec's "unknown").
                // The hint is advisory, so it is never worth a FAT entry.
                let next_free = match self.cluster_budget() {
                    Some(maxc)
                        if self.next_free_hint >= 2 && (self.next_free_hint as u64) < maxc =>
                    {
                        self.next_free_hint
                    }
                    _ => 0xFFFF_FFFF,
                };
                sec[492..496].copy_from_slice(&next_free.to_le_bytes());
                self.write_raw_sector(fsinfo, &sec)?;
            }
            self.fs_info_dirty = false;
        }
        // The barrier. `write_raw_sector` above may have set the debt again;
        // that is expected and is why this is checked after the hint write.
        match self.dev.flush() {
            Ok(()) => {
                self.writes_since_flush = false;
                Ok(())
            }
            Err(SyncError::Unsupported) => Err(VfsError::Unsupported),
            // Device error, timeout, reset, or a caller that never drained its
            // own writes: all of them mean the same thing to a caller — the
            // data is not known to be on stable media. The distinction that
            // matters at this layer is the one above.
            Err(_) => Err(VfsError::Io),
        }
    }
}

/// FAT32 filesystem implementing `aios-vfs::FileSystem`.
// A handle slot is reserved before any create or truncate reaches disk.
// IDs remain in insertion order, matching increasing BTreeMap key order.
struct OpenHandles<T>(Vec<(u64, T)>);
impl<T> OpenHandles<T> {
    fn new() -> Self { Self(Vec::new()) }
    fn reserve_one(&mut self, hook: &mut impl FnMut() -> Result<(), ()>) -> Result<(), VfsError> {
        if self.0.len() == self.0.capacity() {
            hook().map_err(|_| VfsError::AllocationRefused)?;
            self.0.try_reserve(1).map_err(|_| VfsError::AllocationRefused)?;
        }
        Ok(())
    }
    fn get(&self, key: &u64) -> Option<&T> {
        self.0.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }
    fn get_mut(&mut self, key: &u64) -> Option<&mut T> {
        self.0.iter_mut().find(|(k, _)| k == key).map(|(_, v)| v)
    }
    fn insert(&mut self, key: u64, value: T) {
        if let Some(v) = self.get_mut(&key) { *v = value; } else { self.0.push((key, value)); }
    }
    fn remove(&mut self, key: &u64) -> Option<T> {
        self.0.iter().position(|(k, _)| k == key).map(|i| self.0.remove(i).1)
    }
    #[cfg(test)]
    fn len(&self) -> usize { self.0.len() }
}

pub struct FatFilesystem {
    vol: FatVol,
    open: OpenHandles<(u32, u32, u64)>,
    next_handle: u64,
}

impl FatFilesystem {
    pub fn open(dev: BoxBlockDevice) -> Result<Self, VfsError> {
        let vol = FatVol::open(dev)?;
        Ok(Self {
            vol,
            open: OpenHandles::new(),
            next_handle: 1,
        })
    }

    pub fn root_cluster(&self) -> u32 {
        self.vol.bpb().root_cluster
    }

    /// Resolve a relative `Path`: with `want_dir` the last component must be a
    /// directory; otherwise a file. Returns (clusters, size, attrs).
    fn resolve(&mut self, path: &Path, want_dir: bool) -> Result<(u32, u32, u8), VfsError> {
        let mut cur = self.root_cluster();
        let relative = path.as_display();
        if relative.is_empty() {
            return Ok((cur, 0, ATTR_DIRECTORY));
        }
        // Path is already normalized; components() would allocate an internal Vec.
        let mut comps = relative.split('/').peekable();
        while let Some(comp) = comps.next() {
            let short = encode_83(comp).ok_or(VfsError::InvalidPath)?;
            match self.vol.find_in_dir(cur, &short) {
                Ok((_, cluster, size, attr)) => {
                    let is_dir = attr & ATTR_DIRECTORY != 0;
                    if is_dir {
                        cur = cluster;
                    } else if comps.peek().is_none() && !want_dir {
                        return Ok((cluster, size, attr));
                    } else {
                        return Err(VfsError::NotDir);
                    }
                }
                Err(VfsError::NotFound) => return Err(VfsError::NotFound),
                Err(e) => return Err(e),
            }
        }
        if want_dir {
            Ok((cur, 0, ATTR_DIRECTORY))
        } else {
            Err(VfsError::NotFile)
        }
    }

    fn make_new_file(&mut self, path: &Path) -> Result<(), VfsError> {
        let name = path.file_name().ok_or(VfsError::InvalidPath)?;
        let parent = path.parent().ok_or(VfsError::NotFound)?;
        let (cur, _, _) = self.resolve(&parent, true)?;
        let short = encode_83(name).ok_or(VfsError::InvalidPath)?;
        // Only a genuine absence authorizes the create. `Ok` is the taken name,
        // `NotFound` is absence, and everything else is this lookup's own
        // failure -- which the old `is_ok()` test filed under absence. Measured
        // on these bytes before the classification, one unreadable directory
        // sector cost this call 2 FAT and 2 Reserved sector writes (the cluster
        // taken for a name it could not read, then handed back) plus 7 extra
        // reads of a sector the FAT cache already held, and a single transient
        // fault was answered `AlreadyExists` for a file the caller could simply
        // have opened.
        match self.vol.find_in_dir(cur, &short) {
            Ok(_) => return Err(VfsError::AlreadyExists),
            Err(VfsError::NotFound) => {}
            Err(e) => return Err(e),
        }
        let cluster = self.vol.alloc_cluster()?;
        let entry = make_entry(&short, 0x20, cluster, 0);
        if let Err(e) = self.vol.append_dir_entry(cur, &entry) {
            // The cluster is allocated *before* the entry that would name it
            // exists, so a refused entry write strands it: allocated, pointed
            // at by nothing, and charged to the volume. Give it back for the
            // same reason `grow_to` does -- a failed write must not consume
            // capacity -- and on the same terms: best-effort, with the
            // original failure still the one the caller sees.
            //
            // The directory's *own* growth is still not this function's to
            // undo -- this call does not know which cluster the directory grew
            // into -- but it is no longer stranded either: `append_dir_entry`
            // now rolls back the cluster it linked in before failing, so the
            // parent returns to its pre-call length on its own. What is left
            // here is only this file's own eager cluster.
            let _ = self.vol.free_chain(cluster);
            return Err(e);
        }
        Ok(())
    }

    fn make_dir(&mut self, path: &Path) -> Result<(), VfsError> {
        self.create_dir_with_buffer_reserve(path, |buffer, bytes| {
            buffer.try_reserve_exact(bytes).map_err(|_| ())
        })
    }

    /// Create a directory, reserving its cluster buffer before disk allocation.
    /// The reservation callback must leave capacity for `bytes` bytes.
    pub fn create_dir_with_buffer_reserve(
        &mut self,
        path: &Path,
        mut reserve: impl FnMut(&mut Vec<u8>, usize) -> Result<(), ()>,
    ) -> Result<(), VfsError> {
        let name = path.file_name().ok_or(VfsError::InvalidPath)?;
        let parent = path.parent().ok_or(VfsError::NotFound)?;
        let (cur, _, _) = self.resolve(&parent, true)?;
        let short = encode_83(name).ok_or(VfsError::InvalidPath)?;
        // The same three-way decision as `make_new_file`, and this is the site
        // where mistaking a failure for absence cost the most: measured on these
        // bytes before the classification, a parent directory it could not read
        // still charged 2 FAT, 2 data and 2 Reserved sector writes for a
        // directory that was never created. A refusal has to be free or it is a
        // mutation.
        match self.vol.find_in_dir(cur, &short) {
            Ok(_) => return Err(VfsError::AlreadyExists),
            Err(VfsError::NotFound) => {}
            Err(e) => return Err(e),
        }
        let bpc = self.vol.bpb().bytes_per_cluster() as usize;
        let mut blank = Vec::new();
        reserve(&mut blank, bpc).map_err(|_| VfsError::AllocationRefused)?;
        if blank.capacity() < bpc {
            return Err(VfsError::AllocationRefused);
        }
        blank.clear();
        blank.resize(bpc, 0);
        let cluster = self.vol.alloc_cluster()?;
        let dot = make_entry(&fixed_name(b"."), ATTR_DIRECTORY, cluster, 0);
        let dotdot = make_entry(&fixed_name(b".."), ATTR_DIRECTORY, cur, 0);
        blank[0..32].copy_from_slice(&dot);
        blank[32..64].copy_from_slice(&dotdot);
        blank[64] = 0x00;
        // The cluster is allocated *before* anything names it, so both of the
        // steps that can fail below strand it: allocated, pointed at by
        // nothing, and charged to the volume. Give it back on either, on the
        // same terms `make_new_file` does -- best-effort, with the original
        // failure still the one the caller sees. Without this a refused
        // `create_dir` cost the volume a cluster for a directory that was
        // never created, which is the defect class `ebcedf9` fixed one call
        // site over.
        //
        // The directory's *own* growth is still not this function's to undo
        // -- this call does not know which cluster the parent grew into --
        // but it is no longer stranded either: `append_dir_entry` rolls back
        // the cluster it linked in before failing, so the parent returns to
        // its pre-call length on its own.
        if let Err(e) = self.vol.write_cluster(cluster, &blank) {
            let _ = self.vol.free_chain(cluster);
            return Err(e);
        }
        let entry = make_entry(&short, ATTR_DIRECTORY, cluster, 0);
        if let Err(e) = self.vol.append_dir_entry(cur, &entry) {
            let _ = self.vol.free_chain(cluster);
            return Err(e);
        }
        Ok(())
    }
    pub fn open_with_handle_reserve(&mut self, path: &Path, flags: OpenFlags, mut hook: impl FnMut() -> Result<(), ()>) -> Result<Handle, VfsError> {
        // The old `is_err()` authorized a create for three different answers: an
        // absent name, a name taken by a directory, and a lookup that could not be
        // read at all. The first two keep the verdicts they have always had on
        // this candidate -- `NotFound` creates, and `NotFile` is the historical
        // `AlreadyExists` for a name taken by a directory, audited here rather
        // than assumed -- and only the third changes, to propagate.
        let mut reserved = false;
        if flags.create {
            match self.resolve(path, false) {
                // The name is there; nothing to create.
                Ok(_) => {}
                Err(VfsError::NotFound) => {
                    self.open.reserve_one(&mut hook)?;
                    reserved = true;
                    self.make_new_file(path)?;
                },
                Err(VfsError::NotFile) => return Err(VfsError::AlreadyExists),
                // Everything else is the lookup's own failure, and it is the
                // caller's to see.
                Err(e) => return Err(e),
            }
        }
        let (cluster, mut size, attr) = self.resolve(path, false)?;
        if attr & ATTR_DIRECTORY != 0 {
            return Err(VfsError::IsDir);
        }
        if !reserved { self.open.reserve_one(&mut hook)?; }
        if flags.truncate {
            size = 0;
            self.vol.set_file_size(cluster, 0)?;
        }
        let h = self.next_handle;
        self.next_handle += 1;
        self.open.insert(h, (cluster, size, 0));
        Ok(Handle(h))
    }

}

impl FileSystem for FatFilesystem {
    fn stat(&mut self, path: &Path) -> Result<Stat, VfsError> {
        if let Ok((_, _, attr)) = self.resolve(path, true) {
            let _ = attr;
            return Ok(Stat {
                len: 0,
                file_type: FileType::Dir,
            });
        }
        let (_, size, attr) = self.resolve(path, false)?;
        if attr & ATTR_DIRECTORY != 0 {
            return Ok(Stat {
                len: 0,
                file_type: FileType::Dir,
            });
        }
        Ok(Stat {
            len: size as u64,
            file_type: FileType::File,
        })
    }

    fn open(&mut self, path: &Path, flags: OpenFlags) -> Result<Handle, VfsError> {
        self.open_with_handle_reserve(path, flags, || Ok(()))
    }

    fn read(&mut self, handle: Handle, buf: &mut [u8]) -> Result<usize, VfsError> {
        let (cluster, size, pos) = *self.open.get(&handle.0).ok_or(VfsError::InvalidPath)?;
        let n = self.vol.read_file(cluster, size, pos, buf)?;
        self.open.get_mut(&handle.0).unwrap().2 += n as u64;
        Ok(n)
    }

    fn write(&mut self, handle: Handle, buf: &[u8]) -> Result<usize, VfsError> {
        let (mut cluster, mut size, pos) =
            *self.open.get(&handle.0).ok_or(VfsError::InvalidPath)?;
        // An empty write is a no-op, decided after the handle lookup and before
        // the first device access on purpose: an invalid handle must still fail,
        // and an operation that changes nothing must not touch the medium --
        // which includes the `set_file_size` below, a directory write this would
        // otherwise reach.
        //
        // This is an addition to the contract, not a reading of it. The trait
        // says nothing about a zero-length buffer, and `MemFs::write` can do the
        // opposite: its `resize` fires whenever `start + buf.len()` runs past the
        // recorded length, which an empty payload satisfies from a cursor already
        // past EOF, so that write grows a `MemFs` file and this one grows nothing.
        // What is claimed is narrower: it
        // matches POSIX `write(fd, buf, 0)`, and it matches this filesystem's
        // own `read`, which answers `Ok(0)` for an empty buffer without reading
        // the disk. Agreeing with `MemFs` instead would mean allocating a
        // cluster and publishing a length for a caller that asked to write
        // nothing. Reconciling the trait is a trait-level decision and is
        // recorded as a limitation, not taken here. Adopted from Workbuddy's
        // `aeef521`.
        if buf.is_empty() {
            return Ok(0);
        }
        // The range refusal `write_file_at` performs is reached with no earlier
        // medium access from here: this path touches the device for the first
        // time inside `write_file_at`, past its own empty and range guards. A
        // refusal therefore surfaces as `Io` through the map below, which is the
        // variant `write` has always reported for a failed write; the precise
        // reason stays available at the `FatVol` API as `OutOfRange`.
        self.vol
            .write_file_at(&mut cluster, pos, buf, &mut size)
            .map_err(|_| VfsError::Io)?;
        // The chain identity is published first, and unconditionally. It names
        // the allocation that now exists on the medium, so a retry has to land
        // in the same chain rather than allocate a second one beside it.
        self.open.get_mut(&handle.0).unwrap().0 = cluster;
        // The length is what decides whether this write happened: a FAT32 read
        // is bounded by the size recorded in the directory entry, so until
        // `set_file_size` publishes it the file still reads as it did. The
        // handle must not claim the new length or the progress before that
        // point -- advancing the cursor here would turn a caller's retry of the
        // same buffer into an append of it.
        self.vol.set_file_size(cluster, size)?;
        let slot = self.open.get_mut(&handle.0).unwrap();
        slot.1 = size;
        slot.2 = pos + buf.len() as u64;
        Ok(buf.len())
    }

    /// Move the cursor.
    ///
    /// The representable domain is `0 ..= i64::MAX`, stated here rather than
    /// left implicit in a cast. `Start` already behaved that way by accident --
    /// a `u64` above `i64::MAX` casts to a negative `i64`, which the sign check
    /// below then rejected -- but the same cast on `cur` would turn a refusal
    /// into an acceptance if a cursor ever left the domain, and the ordinary
    /// additions overflowed: `cur as i64 + d` for a large positive `d` panics in
    /// a debug build and wraps in a release build, so the same input was a panic
    /// in one profile and an error in the other. That is not a contract. Every
    /// conversion and addition is checked now, and both profiles refuse.
    ///
    /// Nothing here touches the medium, and no refusal reaches the mutation at
    /// the end: the cursor is the only thing this function can change, and only
    /// on the success path. Adopted from Workbuddy's `1f516c3`.
    fn seek(&mut self, handle: Handle, pos: SeekFrom) -> Result<u64, VfsError> {
        let (_, size, cur) = *self.open.get(&handle.0).ok_or(VfsError::InvalidPath)?;
        let next: i64 = match pos {
            // Fails exactly when `p > i64::MAX`, which is the domain boundary.
            SeekFrom::Start(p) => i64::try_from(p).map_err(|_| VfsError::OutOfRange)?,
            SeekFrom::Current(d) => {
                let base = i64::try_from(cur).map_err(|_| VfsError::OutOfRange)?;
                base.checked_add(d).ok_or(VfsError::OutOfRange)?
            }
            // `size` is a `u32`, so this conversion is infallible; the addition
            // is not.
            SeekFrom::End(d) => i64::from(size).checked_add(d).ok_or(VfsError::OutOfRange)?,
        };
        if next < 0 {
            return Err(VfsError::OutOfRange);
        }
        self.open.get_mut(&handle.0).unwrap().2 = next as u64;
        Ok(next as u64)
    }

    fn close(&mut self, handle: Handle) -> Result<(), VfsError> {
        self.open.remove(&handle.0);
        self.vol.flush()
    }

    fn create_dir(&mut self, path: &Path) -> Result<(), VfsError> {
        self.make_dir(path)
    }

    fn read_dir(&mut self, path: &Path) -> Result<Vec<DirEntry>, VfsError> {
        let (cur, _, attr) = self.resolve(path, true)?;
        if attr & ATTR_DIRECTORY == 0 {
            return Err(VfsError::NotDir);
        }
        let count = self.vol.chain_len(cur)?;
        let mut cursor = (cur, 0);
        let per = self.vol.sector_size() / 32;
        let nsec = self.vol.bpb().sectors_per_cluster as usize;
        let mut out = dir_listing::Listing::new(
            dir_listing::reserve_entries, dir_listing::reserve_name,
        );
        for ci in 0..count {
            cursor = self.vol.advance_to(cursor.0, cursor.1, ci)?;
            let cl = self.vol.bpb.cluster_to_lba(cursor.0);
            for s in 0..nsec {
                let sec = self.vol.read_raw_sector(cl + s as u64)?;
                for e in 0..per {
                    let ent = entry_slot(&sec, e);
                    if ent[0] == 0x00 {
                        return Ok(out.finish());
                    }
                    if ent[0] == 0xe5
                        || ent[11] & ATTR_LFN == ATTR_LFN
                        || ent[11] & ATTR_VOLUME_ID != 0
                    {
                        continue;
                    }
                    if ent[0] == b'.' && (ent[1] == b' ' || ent[1] == b'.') {
                        continue;
                    }
                    let is_dir = ent[11] & ATTR_DIRECTORY != 0;
                    out.push(
                        &ent,
                        if is_dir { FileType::Dir } else { FileType::File },
                        if is_dir { 0 } else { le_u32(&ent, 28) as u64 },
                    )?;
                }
            }
        }
        Ok(out.finish())
    }

    /// Remove a file: retire the name, then give the chain back.
    ///
    /// **The order is the guarantee, and it is not negotiable.** The name is
    /// tombstoned and that tombstone is written *before* a single cluster of
    /// the data chain is freed. Reversing it would free clusters that a
    /// visible entry still names, so a later reader resolving the path would
    /// follow an entry into the free list and read whatever gets allocated
    /// there next. That is a dangling visible reference: silent, and worse
    /// than the leak it would be "fixing".
    ///
    /// The consequence is that the two steps can disagree, and the caller is
    /// entitled to know which one failed:
    ///
    /// * the tombstone is refused -> nothing happened. The file is still
    ///   present and still named, and the error is a plain [`VfsError::Io`].
    /// * the tombstone lands and `free_chain` is then refused -> the file
    ///   **is** gone. The namespace no longer contains it and a repeat attempt
    ///   correctly answers [`VfsError::NotFound`]. Its clusters stay marked
    ///   allocated and are reachable from no live entry, so the volume has
    ///   leaked space. Reporting that as a plain `Io` would tell the caller
    ///   the opposite of what happened -- `RemoveRefused` reads as "the file
    ///   is still there" -- so it gets its own answer,
    ///   [`VfsError::CleanupFailed`].
    ///
    /// **A bounded retry here would be worse than no retry.** `free_chain`
    /// zeroes each cluster's FAT entry as it walks, so a failure part-way
    /// leaves the head of the chain marked free and the remainder still
    /// allocated. Calling `free_chain(cluster)` again then reads
    /// `fat_entry(cluster) == 0`, sees a non-EOC value, and stops on the
    /// `c < 2` guard -- returning `Ok(())` without reclaiming anything. A
    /// naive retry therefore converts an *observable* leak into a silent one.
    /// Reclaiming the remainder needs the chain's cluster list captured before
    /// the first free, which is a change to how deletion is staged rather than
    /// a retry of it; see `docs/STORAGE_CLEANUP_BOUNDARY.md`.
    fn remove(&mut self, path: &Path) -> Result<(), VfsError> {
        let name = path.file_name().ok_or(VfsError::InvalidPath)?;
        let parent = path.parent().ok_or(VfsError::NotFound)?;
        let (cur, _, _) = self.resolve(&parent, true)?;
        let short = encode_83(name).ok_or(VfsError::InvalidPath)?;
        let (idx, cluster, _, attr) = self.vol.find_in_dir(cur, &short)?;
        if attr & ATTR_DIRECTORY != 0 {
            return Err(VfsError::IsDir);
        }
        let mut e = self.vol.read_dir_entry_at(cur, idx)?;
        e[0] = 0xe5;
        // Step 1, the name. A refusal here is a plain `Io`: the file is still
        // fully present, fully named, and nothing has been given back.
        self.vol.write_dir_entry_at(cur, idx, &e)?;
        // Step 2, the space. A refusal here must not be reported as step 1's
        // refusal -- the name is already gone and cannot be un-retired.
        if self.vol.free_chain(cluster).is_err() {
            return Err(VfsError::CleanupFailed);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aios_vfs::MountTable;

    /// Format an in-memory FAT32 volume (superfloppy layout). Returns the
    /// device plus the BPB-derived cluster count for sanity checks.
    fn format(spc: u8, cluster_count: u32) -> aios_storage_block::MemoryBlock {
        format_with_reserved(spc, cluster_count, 1)
    }

    /// As [`format`], but with `reserved` sectors before the first FAT.
    ///
    /// The fault matrix below needs the FSInfo hint and FAT copy 0 to be
    /// *different* sectors. On the default fixture `reserved` is 1, so the hint
    /// (sector 1) lands on top of FAT copy 0's first sector -- and since every
    /// FAT entry for clusters 0..127 lives in that same sector, a hint write
    /// and a chain write become the same LBA, which no device can tell apart.
    /// A reserved run of 4 separates them while leaving the cluster count and
    /// the 512-byte sector size every other test depends on untouched.
    fn format_with_reserved(
        spc: u8,
        cluster_count: u32,
        reserved: u16,
    ) -> aios_storage_block::MemoryBlock {
        let ss = 512u32;
        let num_fats = 2u8;
        let fat_size = (cluster_count * 4).div_ceil(ss);
        let data_start = (reserved as u32) + (num_fats as u32) * fat_size;
        let total_sectors = data_start + cluster_count * spc as u32;
        let root_cluster = 2u32;

        let mut dev = aios_storage_block::MemoryBlock::sized(total_sectors as u64, ss);
        {
            let b = dev.bytes_mut();
            b[0] = 0xeb;
            b[1] = 0x3c;
            b[2] = 0x90;
            b[11..13].copy_from_slice(&512u16.to_le_bytes());
            b[13] = spc;
            b[14..16].copy_from_slice(&reserved.to_le_bytes());
            b[16] = num_fats;
            b[17..19].copy_from_slice(&0u16.to_le_bytes()); // root entries (FAT32: 0)
            b[19..21].copy_from_slice(&0u16.to_le_bytes()); // total16
            b[32..36].copy_from_slice(&total_sectors.to_le_bytes());
            b[36..40].copy_from_slice(&fat_size.to_le_bytes());
            b[40..42].copy_from_slice(&0u16.to_le_bytes()); // ext flags
            b[42..44].copy_from_slice(&0u16.to_le_bytes()); // version
            b[44..48].copy_from_slice(&root_cluster.to_le_bytes());
            b[48..50].copy_from_slice(&1u16.to_le_bytes()); // fs_info
            b[50..52].copy_from_slice(&0u16.to_le_bytes()); // backup boot (0: none)
            b[64] = 0x80; // drive
            b[82..90].copy_from_slice(b"FAT32   ");
            b[510] = 0x55;
            b[511] = 0xaa;
            // FSInfo sector 1
            let f = 512;
            b[f..f + 4].copy_from_slice(&0x41615252u32.to_le_bytes());
            b[f + 484..f + 488].copy_from_slice(&0x61417272u32.to_le_bytes());
            b[f + 488..f + 492].copy_from_slice(&(cluster_count - 1).to_le_bytes()); // FSI_Free_Count
            b[f + 492..f + 496].copy_from_slice(&2u32.to_le_bytes()); // FSI_Nxt_Free
            b[f + 508..f + 512].copy_from_slice(&0xaa550000u32.to_le_bytes());
        }
        // mark root cluster 2 as EOC in both FATs
        {
            let fat_lba0 = reserved as u64;
            let cell = root_cluster as usize * 4;
            let lba = fat_lba0 + (cell / ss as usize) as u64;
            let off = cell % ss as usize;
            let mut fat = dev.bytes_mut()
                [(lba * ss as u64) as usize..(lba * ss as u64 + ss as u64) as usize]
                .to_vec();
            fat[off..off + 4].copy_from_slice(&FAT_EOC.to_le_bytes());
            dev.bytes_mut()[(lba * ss as u64) as usize..(lba * ss as u64 + ss as u64) as usize]
                .copy_from_slice(&fat);
            // mirror to second FAT
            let lba2 = lba + fat_size as u64;
            dev.bytes_mut()[(lba2 * ss as u64) as usize..(lba2 * ss as u64 + ss as u64) as usize]
                .copy_from_slice(&fat);
        }
        dev
    }

    fn open_dev(dev: aios_storage_block::MemoryBlock) -> FatFilesystem {
        FatFilesystem::open(Box::new(dev)).unwrap()
    }

    fn p(s: &str) -> Path {
        Path::parse(s).unwrap()
    }

    #[test]
    fn bpb_validation() {
        let dev = format(2, 1024);
        let fs = FatFilesystem::open(Box::new(dev)).unwrap();
        assert_eq!(fs.root_cluster(), 2);
        assert_eq!(fs.vol.bpb().bytes_per_cluster(), 1024);
    }

    #[test]
    fn read_wrong_signature_is_not_fat() {
        let dev = aios_storage_block::MemoryBlock::sized(8, 512);
        let r = FatFilesystem::open(Box::new(dev));
        assert!(r.is_err());
    }

    #[test]
    fn dir_create_list_remove() {
        let dev = format(2, 1024);
        let mut fs = open_dev(dev);
        fs.create_dir(&p("/docs")).unwrap();
        fs.create_dir(&p("/docs/articles")).unwrap();
        assert_eq!(
            fs.create_dir(&p("/docs")).unwrap_err(),
            VfsError::AlreadyExists
        );

        let entries = fs.read_dir(&p("/docs")).unwrap();
        let names: Vec<_> = entries.iter().map(|e| e.name.clone()).collect();
        assert_eq!(names, vec!["ARTICLES".to_string()]);

        fs.remove(&p("/docs/articles")).unwrap_err(); // dirs not removable yet
        let entries = fs.read_dir(&p("/docs")).unwrap();
        assert_eq!(entries.len(), 1);
    }

    #[test]
    fn file_write_read_roundtrip() {
        let dev = format(2, 4096);
        let mut fs = open_dev(dev);

        let h = fs.open(&p("/hello.txt"), OpenFlags::CREATE).unwrap();
        fs.write(h, b"Hello, FAT32!").unwrap();
        fs.close(h).expect("close() flushes the write");

        let st = fs.stat(&p("/hello.txt")).unwrap();
        assert_eq!(st.len, 13);
        assert_eq!(st.file_type, FileType::File);

        let mut buf = [0u8; 13];
        let h = fs.open(&p("/hello.txt"), OpenFlags::READ).unwrap();
        fs.seek(h, SeekFrom::Start(0)).unwrap();
        assert_eq!(fs.read(h, &mut buf).unwrap(), 13);
        fs.close(h).expect("close() flushes the write");
        assert_eq!(&buf, b"Hello, FAT32!");
    }

    #[test]
    fn multi_cluster_write_and_read() {
        // spc=1 => 512-byte clusters forces multi-cluster files quickly
        let dev = format(1, 8192);
        let mut fs = open_dev(dev);
        let payload: Vec<u8> = (0u8..=255u8).cycle().take(3000).collect();

        let h = fs.open(&p("/big.bin"), OpenFlags::CREATE).unwrap();
        fs.write(h, &payload).unwrap();
        assert_eq!(fs.stat(&p("/big.bin")).unwrap().len, 3000);
        fs.close(h).expect("close() flushes the write");

        let mut read_back = vec![0u8; 3000];
        let h = fs.open(&p("/big.bin"), OpenFlags::READ).unwrap();
        fs.seek(h, SeekFrom::Start(0)).unwrap();
        fs.read(h, &mut read_back).unwrap();
        fs.close(h).expect("close() flushes the write");
        assert_eq!(read_back, payload);

        // partial read spanning a cluster boundary
        let mut partial = vec![0u8; 600];
        let h = fs.open(&p("/big.bin"), OpenFlags::READ).unwrap();
        fs.seek(h, SeekFrom::Start(1000)).unwrap();
        fs.read(h, &mut partial).unwrap();
        fs.close(h).expect("close() flushes the write");
        assert_eq!(partial, payload[1000..1600]);
    }

    #[test]
    fn truncate_reduces_size() {
        let dev = format(2, 4096);
        let mut fs = open_dev(dev);
        let h = fs.open(&p("/t"), OpenFlags::CREATE).unwrap();
        fs.write(h, b"0123456789ABCDEF").unwrap();
        fs.close(h).expect("close() flushes the write");

        let h = fs.open(&p("/t"), OpenFlags::TRUNCATE).unwrap();
        fs.close(h).expect("close() flushes the write");
        assert_eq!(fs.stat(&p("/t")).unwrap().len, 0);
    }

    /// Filesystem-resilience audit finding: `set_file_size` used to return
    /// `Ok(())` even when it scanned every directory and never found an
    /// entry naming `target` -- a metadata-update *failure* silently
    /// reported as success. This is the negative control proving the fix
    /// (`Err(VfsError::Io)` on no-match) actually detects the broken
    /// property: a cluster number that genuinely names no file's directory
    /// entry must be rejected, not silently accepted.
    #[test]
    fn set_file_size_on_untracked_cluster_is_an_error() {
        let dev = format(2, 4096);
        let mut fs = open_dev(dev);
        // Create one real file so the volume has real directory content to
        // scan through (proving the traversal itself works, not just that
        // an empty volume trivially fails).
        let h = fs.open(&p("/real.txt"), OpenFlags::CREATE).unwrap();
        fs.write(h, b"x").unwrap();
        fs.close(h).expect("close() flushes the write");

        // A cluster number that is not `/real.txt`'s and was never
        // allocated to anything.
        let bogus_cluster = 999u32;
        let result = fs.vol.set_file_size(bogus_cluster, 42);
        assert_eq!(
            result,
            Err(VfsError::Io),
            "set_file_size on an untracked cluster must fail, not silently succeed"
        );
    }

    /// Filesystem-resilience finding, surfaced by the R2 writable-fixture
    /// battery rather than by any unit test here: the directory-entry helpers
    /// used to treat one cluster as holding only `sector_size / 32` (16)
    /// entries. The 17th file in a directory was therefore appended to a
    /// *freshly allocated* cluster, while `set_file_size` -- which does scan
    /// every sector of every cluster -- stopped at the zeroed slot right after
    /// entry 16 and never found it: every later write to that file reported
    /// `Io` even though its data had already landed on the medium.
    ///
    /// This pins both halves of the repaired contract on a
    /// two-sectors-per-cluster volume: 20 entries fit in the first cluster (a
    /// 1 KiB directory cluster really does hold 32 of them, which is what a
    /// standard FAT reader expects), and entries in a genuinely grown cluster
    /// stay listable, findable, and size-updatable.
    #[test]
    fn directory_entries_use_every_sector_of_a_cluster() {
        let dev = format(2, 4096);
        let mut fs = open_dev(dev);

        // Entries 0..19: past the old "cluster is full" boundary (16), inside
        // the real one (32).
        for i in 0..20u32 {
            let name = format!("/F{i:03}.TXT");
            let h = fs.open(&p(&name), OpenFlags::CREATE).unwrap();
            fs.write(h, &[b'a' + (i % 26) as u8; 700]).unwrap();
            fs.close(h).expect("close() flushes the write");
        }
        assert_eq!(
            fs.vol.cluster_lbas(2).unwrap().len(),
            1,
            "20 entries belong in one 1 KiB cluster; the directory must not grow yet"
        );
        // Medium-level: entry 16 sits at byte 512 of the root cluster -- its
        // second sector -- not at the start of a new cluster.
        let lba2 = fs.vol.bpb().cluster_to_lba(2);
        let second = fs.vol.read_raw_sector(lba2 + 1).unwrap();
        assert_eq!(
            &second[0..11],
            b"F016    TXT",
            "the 17th entry must live in the first directory cluster's second sector"
        );
        for i in 0..20u32 {
            let name = format!("/F{i:03}.TXT");
            assert_eq!(
                fs.stat(&p(&name)).unwrap().len,
                700,
                "{name} must report the size its write set"
            );
            let h = fs.open(&p(&name), OpenFlags::READ).unwrap();
            let mut buf = [0u8; 700];
            assert_eq!(fs.read(h, &mut buf).unwrap(), 700);
            fs.close(h).expect("close() flushes the write");
            assert!(
                buf.iter().all(|b| *b == b'a' + (i % 26) as u8),
                "{name} must read back exactly what was written"
            );
        }

        // Entries 20..39: past 32, so the directory chain really does grow --
        // and entries in the grown cluster must behave exactly like the ones
        // written before the boundary.
        for i in 20..40u32 {
            let name = format!("/G{i:03}.TXT");
            let h = fs.open(&p(&name), OpenFlags::CREATE).unwrap();
            fs.write(h, b"grown-cluster entry").unwrap();
            fs.close(h).expect("close() flushes the write");
        }
        assert!(
            fs.vol.cluster_lbas(2).unwrap().len() > 1,
            "40 entries cannot fit in one 32-entry cluster"
        );
        assert_eq!(fs.stat(&p("/G039.TXT")).unwrap().len, 19);
        let entries = fs.read_dir(&p("/")).unwrap();
        let names: Vec<String> = entries.into_iter().map(|e| e.name).collect();
        assert_eq!(names.len(), 40, "read_dir must list every entry");
        assert!(names.contains(&"F019.TXT".to_string()));
        assert!(names.contains(&"G039.TXT".to_string()));
    }

    #[test]
    fn delete_frees_and_overwrites() {
        let dev = format(2, 4096);
        let mut fs = open_dev(dev);
        let h = fs.open(&p("/tmp.txt"), OpenFlags::CREATE).unwrap();
        fs.write(h, b"sensitive").unwrap();
        fs.close(h).expect("close() flushes the write");
        fs.remove(&p("/tmp.txt")).unwrap();

        // create again after delete (slot marked 0xe5 is reusable)
        let h = fs.open(&p("/tmp.txt"), OpenFlags::CREATE).unwrap();
        fs.write(h, b"new").unwrap();
        fs.close(h).expect("close() flushes the write");
        assert_eq!(fs.stat(&p("/tmp.txt")).unwrap().len, 3);
    }

    #[test]
    fn nested_path_open() {
        let dev = format(2, 4096);
        let mut fs = open_dev(dev);
        fs.create_dir(&p("/etc")).unwrap();
        fs.create_dir(&p("/etc/log")).unwrap();
        let h = fs.open(&p("/etc/log/boot.log"), OpenFlags::CREATE).unwrap();
        fs.write(h, b"booted").unwrap();
        fs.close(h).expect("close() flushes the write");

        let mut out = [0u8; 6];
        let h = fs.open(&p("/etc/log/boot.log"), OpenFlags::READ).unwrap();
        fs.seek(h, SeekFrom::Start(0)).unwrap();
        fs.read(h, &mut out).unwrap();
        fs.close(h).expect("close() flushes the write");
        assert_eq!(&out, b"booted");

        assert_eq!(fs.stat(&p("/etc/log/boot.log")).unwrap().len, 6);
        assert!(fs.open(&p("/etc/missing"), OpenFlags::READ).is_err());
    }

    #[test]
    fn mbr_partition_boot() {
        // Build a device whose LBA0 is an MBR pointing at a FAT32 partition.
        let whole = format(2, 4096);
        let n = whole.info().sector_count as usize;
        // shift the volume 8 sectors up by splicing
        let part_start = 8u32;
        let aligned: Vec<u8> = {
            let mut v = vec![0u8; n * 512 + part_start as usize * 512];
            let src = whole.bytes();
            v[part_start as usize * 512..part_start as usize * 512 + n * 512].copy_from_slice(src);
            v
        };
        let mut dev = aios_storage_block::MemoryBlock::new(aligned, 512);
        {
            let b = dev.bytes_mut();
            b[510] = 0x55;
            b[511] = 0xaa;
            let base = 446;
            b[base + 4] = 0x0c; // FAT32 LBA
            b[base + 8..base + 12].copy_from_slice(&part_start.to_le_bytes());
            b[base + 12..base + 16]
                .copy_from_slice(&((n + part_start as usize) as u32).to_le_bytes());
        }
        let mut fs = FatFilesystem::open(Box::new(dev)).unwrap();
        let h = fs.open(&p("/mbr.txt"), OpenFlags::CREATE).unwrap();
        fs.write(h, b"ok").unwrap();
        fs.close(h).expect("close() flushes the write");
        assert_eq!(fs.stat(&p("/mbr.txt")).unwrap().len, 2);
    }

    #[test]
    fn encode83_basics() {
        assert_eq!(&encode_83("README.TXT").unwrap()[..], b"README  TXT");
        assert_eq!(&encode_83("a.txt").unwrap()[..], b"A       TXT");
        assert_eq!(&encode_83("boot").unwrap()[..], b"BOOT       ");
        assert_eq!(&encode_83("verylongname.txt").unwrap()[..], b"VERYLO~1TXT");
        assert!(encode_83(".").is_none());
        assert!(encode_83("..").is_none());
        let short = encode_83("hello world").unwrap();
        let mut ent = [0u8; 32];
        ent[0..11].copy_from_slice(&short);
        assert_eq!(decode_83(&ent), "HELLO_~1");
    }

    /// `BlockDevice: Send`, so the image cannot be shared with `Rc`.
    #[derive(Clone)]
    struct SharedMem(std::sync::Arc<std::sync::Mutex<aios_storage_block::MemoryBlock>>);

    impl BlockDevice for SharedMem {
        fn info(&self) -> aios_storage_block::BlockInfo {
            self.0.lock().expect("shared mem").info()
        }

        fn read_sector(
            &mut self,
            lba: u64,
            out: &mut [u8],
        ) -> Result<(), aios_storage_block::BlockError> {
            self.0.lock().expect("shared mem").read_sector(lba, out)
        }

        fn write_sector(
            &mut self,
            lba: u64,
            data: &[u8],
        ) -> Result<(), aios_storage_block::BlockError> {
            self.0.lock().expect("shared mem").write_sector(lba, data)
        }

        fn flush(&mut self) -> Result<(), aios_storage_block::SyncError> {
            // Delegated, so a test can put the *inner* `MemoryBlock` into any
            // sync behaviour and observe how the filesystem propagates it.
            self.0.lock().expect("shared mem").flush()
        }
    }

    /// D2 host vertical slice: format + known bytes, freeze the image, mount
    /// read-only through `MountTable`, open/read/close, denied paths stay bounded.
    #[test]
    fn d2_readonly_vfs_fat32_open_read_close() {
        const PAYLOAD: &[u8] = b"gate7-d2-known-bytes";

        let shared = SharedMem(std::sync::Arc::new(std::sync::Mutex::new(format(2, 1024))));
        {
            let mut fs = FatFilesystem::open(Box::new(shared.clone())).unwrap();
            let h = fs.open(&p("/hello.txt"), OpenFlags::CREATE).unwrap();
            fs.write(h, PAYLOAD).unwrap();
            fs.close(h).expect("close() flushes the write");
        }
        shared.0.lock().expect("shared mem").set_read_only(true);

        let fs = FatFilesystem::open(Box::new(shared.clone())).unwrap();
        let mut mt = MountTable::new();
        mt.mount(&p("/data"), Box::new(fs)).unwrap();

        let mut buf = [0u8; 32];
        let n = {
            let resolved = mt.resolve(&p("/data/hello.txt")).unwrap();
            assert_eq!(resolved.sub.as_display(), "hello.txt");
            let sub = resolved.sub.clone();
            let h = resolved.fs.open(&sub, OpenFlags::READ).unwrap();
            let n = resolved.fs.read(h, &mut buf).unwrap();
            resolved.fs.close(h).expect("close() flushes the write");
            n
        };
        assert_eq!(n, PAYLOAD.len());
        assert_eq!(&buf[..n], PAYLOAD);

        let missing = {
            let resolved = mt.resolve(&p("/data/missing.txt")).unwrap();
            let sub = resolved.sub.clone();
            resolved.fs.open(&sub, OpenFlags::READ)
        };
        assert_eq!(missing, Err(VfsError::NotFound));

        // `/data/../hello.txt` normalizes to `/hello.txt`, which is outside `/data`.
        assert_eq!(p("/data/../hello.txt").as_display(), "hello.txt");
        assert!(matches!(
            mt.resolve(&p("/data/../hello.txt")),
            Err(VfsError::NotFound)
        ));
        assert!(matches!(
            mt.resolve(&p("/other/x")),
            Err(VfsError::NotFound)
        ));

        let write_denied = {
            let resolved = mt.resolve(&p("/data/hello.txt")).unwrap();
            let sub = resolved.sub.clone();
            let h = resolved.fs.open(&sub, OpenFlags::WRITE).unwrap();
            let r = resolved.fs.write(h, b"nope");
            resolved.fs.close(h).expect("close() flushes the write");
            r
        };
        assert!(write_denied.is_err());
    }

    // ---- P2 corruption corpus: corrupt images must terminate safely ----

    fn cluster_lba_of(dev: &aios_storage_block::MemoryBlock, cluster: u32) -> u64 {
        let b = dev.bytes();
        let spc = b[13] as u64;
        let reserved = u16::from_le_bytes([b[14], b[15]]) as u64;
        let num_fats = b[16] as u64;
        let fat_size = le_u32(b, 36) as u64;
        let data_start = reserved + num_fats * fat_size;
        data_start + (cluster as u64 - 2) * spc
    }

    /// Poke a 28-bit FAT entry into every FAT copy of a raw device
    /// (test-side corruption, before anything is mounted).
    fn fat_write(dev: &mut aios_storage_block::MemoryBlock, cluster: u32, value: u32) {
        let ss = 512usize;
        let reserved = 1u64;
        let fat_size = le_u32(dev.bytes(), 36) as u64;
        let cell = cluster as usize * 4;
        let lba_base = reserved + (cell / ss) as u64;
        let off = cell % ss;
        for fat in 0..2 {
            let lba = lba_base + fat * fat_size;
            let range = lba as usize * ss..lba as usize * ss + ss;
            let mut sec = dev.bytes_mut()[range.clone()].to_vec();
            sec[off..off + 4].copy_from_slice(&(value & 0x0FFF_FFFF).to_le_bytes());
            dev.bytes_mut()[range].copy_from_slice(&sec);
        }
    }

    /// A device that fails `read_sector` and/or `write_sector` at specific
    /// LBAs: a hardware fault emptying a real medium mid-read or mid-write.
    /// `fail_write` was added for the C6 correctness checkpoint's close/
    /// flush regression (see `close_reports_flush_failure_at_fsinfo_write`
    /// below) -- until then nothing in this suite exercised a *write*
    /// failure at all, only reads.
    #[derive(Clone)]
    struct FailShared {
        inner: SharedMem,
        fail: std::sync::Arc<std::sync::Mutex<Vec<u64>>>,
        #[allow(dead_code)]
        fail_write: std::sync::Arc<std::sync::Mutex<Vec<u64>>>,
        /// When set, the device reports a flush error.
        fail_flush: bool,
    }

    impl BlockDevice for FailShared {
        fn info(&self) -> aios_storage_block::BlockInfo {
            self.inner.info()
        }
        fn read_sector(
            &mut self,
            lba: u64,
            out: &mut [u8],
        ) -> Result<(), aios_storage_block::BlockError> {
            if self.fail.lock().expect("fail set").contains(&lba) {
                return Err(aios_storage_block::BlockError::ReadError);
            }
            self.inner.read_sector(lba, out)
        }
        fn write_sector(
            &mut self,
            lba: u64,
            data: &[u8],
        ) -> Result<(), aios_storage_block::BlockError> {
            if self
                .fail_write
                .lock()
                .expect("fail_write set")
                .contains(&lba)
            {
                return Err(aios_storage_block::BlockError::WriteError);
            }
            self.inner.write_sector(lba, data)
        }

        fn flush(&mut self) -> Result<(), aios_storage_block::SyncError> {
            // The device really is asked (so the attempt is observable), and
            // then answers with a failure. Modelling it as "never asked"
            // would make the failure path indistinguishable from a
            // short-circuit, which is the confusion this whole change exists
            // to remove.
            let real = self.inner.flush();
            if self.fail_flush {
                return Err(aios_storage_block::SyncError::DeviceError);
            }
            real
        }
    }

    #[test]
    fn malformed_bpb_is_rejected() {
        let mut dev = format(2, 1024);
        // non-power-of-two bytes_per_sector
        {
            let b = dev.bytes_mut();
            b[11..13].copy_from_slice(&400u16.to_le_bytes());
        }
        assert!(FatFilesystem::open(Box::new(dev)).is_err());

        let mut dev = format(2, 1024);
        dev.bytes_mut()[13] = 0; // sectors_per_cluster == 0
        assert!(FatFilesystem::open(Box::new(dev)).is_err());

        let mut dev = format(2, 1024);
        dev.bytes_mut()[16] = 0; // num_fats == 0
        assert!(FatFilesystem::open(Box::new(dev)).is_err());

        let mut dev = format(2, 1024);
        dev.bytes_mut()[510] = 0; // missing boot signature
        assert!(FatFilesystem::open(Box::new(dev)).is_err());
    }

    #[test]
    fn self_inconsistent_geometry_is_rejected() {
        // total_sectors32 smaller than the FAT/data region it claims to cover.
        let mut dev = format(2, 1024);
        dev.bytes_mut()[32..36].copy_from_slice(&1u32.to_le_bytes());
        assert!(FatFilesystem::open(Box::new(dev)).is_err());

        // reserved_sectors pushes the data region past the real medium.
        let mut dev = format(2, 1024);
        dev.bytes_mut()[14..16].copy_from_slice(&5000u16.to_le_bytes());
        assert!(FatFilesystem::open(Box::new(dev)).is_err());
    }

    #[test]
    fn chain_loop_terminates_safely() {
        let dev = format(1, 8192);
        let mut fs = open_dev(dev);
        let payload: Vec<u8> = (0u8..=255u8).cycle().take(3000).collect();
        let h = fs.open(&p("/big.bin"), OpenFlags::CREATE).unwrap();
        fs.write(h, &payload).unwrap();
        fs.close(h).expect("close() flushes the write");
        // build a cycle 3 -> 4 -> 3 in the FAT
        fs.vol.set_fat_entry(4, 3).unwrap();

        // A chain walk must refuse (Io) rather than spin.
        assert_eq!(fs.vol.cluster_lbas(3), Err(VfsError::Io));
        assert!(fs.vol.chain_tail(3).is_err());
        // free_chain is best-effort and must not hang either.
        assert!(fs.vol.free_chain(3).is_ok());
    }

    #[test]
    fn invalid_cluster_reference_terminates() {
        let mut dev = format(2, 1024);
        fat_write(&mut dev, 2, 1); // root chain points at an invalid cluster
        let mut fs = FatFilesystem::open(Box::new(dev)).unwrap();
        assert!(fs.stat(&p("/anything")).is_err());
    }

    #[test]
    fn truncated_chain_read_terminates_partially() {
        let dev = format(1, 8192);
        let mut fs = open_dev(dev);
        let payload: Vec<u8> = (0u8..=255u8).cycle().take(2000).collect();
        let h = fs.open(&p("/big.bin"), OpenFlags::CREATE).unwrap();
        fs.write(h, &payload).unwrap();
        fs.close(h).expect("close() flushes the write");
        // sever the chain after cluster 5 (payload spans clusters 3..6)
        fs.vol.set_fat_entry(5, FAT_EOC).unwrap();

        let mut buf = vec![0u8; 2000];
        let h = fs.open(&p("/big.bin"), OpenFlags::READ).unwrap();
        let n = fs.read(h, &mut buf).unwrap();
        fs.close(h).expect("close() flushes the write");
        // exactly the reachable prefix, no hang, no panic
        assert_eq!(n, 1536);
        assert_eq!(&buf[..n], &payload[..n]);
    }

    #[test]
    fn malicious_huge_total_is_bounded() {
        let mut dev = format(1, 4096);
        // BPB claims a ~4TiB volume on a 4MiB device.
        dev.bytes_mut()[32..36].copy_from_slice(&u32::MAX.to_le_bytes());
        let mut fs = FatFilesystem::open(Box::new(dev)).unwrap();
        // allocation must find the first free cluster quickly, bounded by the
        // device's real capacity, not scan a billion "clusters".
        let h = fs.open(&p("/x"), OpenFlags::CREATE).unwrap();
        fs.write(h, b"bounded").unwrap();
        fs.close(h).expect("close() flushes the write");
        assert_eq!(fs.stat(&p("/x")).unwrap().len, 7);

        // A chain touching a hugely-out-of-range cluster must error, not loop.
        let mut dev = format(1, 4096);
        fat_write(&mut dev, 3, 0x0FFF_FFF6);
        let mut fs = FatFilesystem::open(Box::new(dev)).unwrap();
        assert!(fs.vol.cluster_lbas(3).is_err());
    }

    #[test]
    fn huge_seek_is_bounded() {
        let dev = format(2, 1024);
        let mut fs = open_dev(dev);
        let h = fs.open(&p("/f"), OpenFlags::CREATE).unwrap();
        fs.write(h, b"hi").unwrap();
        fs.close(h).expect("close() flushes the write");
        // An out-of-range absolute seek is refused up front, never chased.
        let h = fs.open(&p("/f"), OpenFlags::READ).unwrap();
        assert_eq!(
            fs.seek(h, SeekFrom::Start(u64::MAX)),
            Err(VfsError::OutOfRange)
        );
        fs.close(h).expect("close() flushes the write");
        // A seek past EOF reads zero bytes without touching the disk.
        let h = fs.open(&p("/f"), OpenFlags::READ).unwrap();
        fs.seek(h, SeekFrom::End(1)).unwrap();
        let mut buf = [0u8; 8];
        assert_eq!(fs.read(h, &mut buf).unwrap(), 0);
        fs.close(h).expect("close() flushes the write");
    }

    #[test]
    fn bad_partition_extent_terminates_safely() {
        let whole = format(2, 1024);
        let n = whole.info().sector_count as usize;
        let aligned: Vec<u8> = {
            let mut v = vec![0u8; n * 512 + 8 * 512];
            v[8 * 512..8 * 512 + n * 512].copy_from_slice(whole.bytes());
            v
        };
        let mut dev = aios_storage_block::MemoryBlock::new(aligned, 512);
        {
            let b = dev.bytes_mut();
            b[510] = 0x55;
            b[511] = 0xaa;
            let base = 446;
            b[base + 4] = 0x0c;
            // partition starts far beyond the medium
            b[base + 8..base + 12].copy_from_slice(&100_000u32.to_le_bytes());
            b[base + 12..base + 16].copy_from_slice(&100_000u32.to_le_bytes());
        }
        assert!(FatFilesystem::open(Box::new(dev)).is_err());
    }

    #[test]
    fn short_read_error_terminates_safely() {
        let shared = SharedMem(std::sync::Arc::new(std::sync::Mutex::new(format(1, 2048))));
        {
            let mut fs = FatFilesystem::open(Box::new(shared.clone())).unwrap();
            let payload: Vec<u8> = (0u8..=255u8).cycle().take(1500).collect();
            let h = fs.open(&p("/big.bin"), OpenFlags::CREATE).unwrap();
            fs.write(h, &payload).unwrap();
            fs.close(h).expect("close() flushes the write");
        }
        // fail reads at exactly the file's second data cluster
        let fail = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let bad_lba = cluster_lba_of(&shared.0.lock().unwrap(), 4);
        fail.lock().unwrap().push(bad_lba);

        let mut fs = FatFilesystem::open(Box::new(FailShared {
            inner: shared,
            fail,
            fail_write: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            fail_flush: false,
        }))
        .unwrap();
        let mut buf = vec![0u8; 1500];
        let h = fs.open(&p("/big.bin"), OpenFlags::READ).unwrap();
        assert!(fs.read(h, &mut buf).is_err());
        fs.close(h).unwrap();
    }

    /// C6 correctness checkpoint: `FileSystem::close` used to return `()`,
    /// discarding `FatVol::flush`'s own `Result` with `let _ =` -- the only
    /// place a close-time flush failure could ever have been reported, all
    /// the way from here through `kernel/src/fileio.rs::close` and
    /// `proc::close_handle`, was silently absent. This is the deterministic
    /// regression for that defect: dirty the volume's FSInfo hints (any
    /// allocating write does this), inject a write failure at exactly the
    /// FSInfo sector, and confirm `close` now reports it as `Err` rather
    /// than silently `Ok`/`()`.
    #[test]
    fn close_reports_flush_failure_at_fsinfo_write() {
        // reserved=4 keeps the FSInfo sector (1) ahead of the first FAT
        // sector, so the hint write this test injects a failure into is a
        // real FSInfo write, not a FAT sector (see FatVol::flush).
        let dev = format_with_reserved(1, 4096, 4);
        let shared = SharedMem(std::sync::Arc::new(std::sync::Mutex::new(dev)));
        let fs_info_lba = {
            let probe = FatFilesystem::open(Box::new(shared.clone())).unwrap();
            probe.vol.bpb.fs_info_sector as u64
        };
        let fail_write = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut fs = FatFilesystem::open(Box::new(FailShared {
            inner: shared,
            fail: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            fail_write: fail_write.clone(),
            fail_flush: false,
        }))
        .unwrap();

        // Any write that allocates a cluster dirties fs_info_dirty (see
        // FatVol's own allocation path); a fresh file's first write does --
        // let it succeed normally first (fail_write is still empty), then
        // arm the injected failure for exactly the FSInfo sector before
        // close's own deferred flush runs.
        let h = fs.open(&p("/dirty.bin"), OpenFlags::CREATE).unwrap();
        fs.write(h, b"dirty the fsinfo hints").unwrap();
        fail_write.lock().unwrap().push(fs_info_lba);

        let result = fs.close(h);
        assert!(
            result.is_err(),
            "close must report the injected FSInfo write failure, not silently succeed"
        );
    }

    #[test]
    fn readonly_create_truncate_refused_and_medium_unchanged() {
        let shared = SharedMem(std::sync::Arc::new(std::sync::Mutex::new(format(2, 1024))));
        {
            let mut fs = FatFilesystem::open(Box::new(shared.clone())).unwrap();
            let h = fs.open(&p("/hello.txt"), OpenFlags::CREATE).unwrap();
            fs.write(h, b"unchanging").unwrap();
            fs.close(h).expect("close() flushes the write");
        }
        let snapshot = shared.0.lock().unwrap().bytes().to_vec();
        shared.0.lock().unwrap().set_read_only(true);

        let mut fs = FatFilesystem::open(Box::new(shared.clone())).unwrap();
        // reads still work
        let mut buf = vec![0u8; 32];
        let h = fs.open(&p("/hello.txt"), OpenFlags::READ).unwrap();
        let n = fs.read(h, &mut buf).unwrap();
        fs.close(h).expect("close() flushes the write");
        assert_eq!(&buf[..n], b"unchanging");
        assert_eq!(fs.stat(&p("/hello.txt")).unwrap().len, 10);

        // create refused
        assert!(fs.open(&p("/new.txt"), OpenFlags::CREATE).is_err());
        // truncate refused
        assert!(fs.open(&p("/hello.txt"), OpenFlags::TRUNCATE).is_err());
        // unchanged: size is intact and the medium bytes are untouched
        assert_eq!(fs.stat(&p("/hello.txt")).unwrap().len, 10);
        assert_eq!(shared.0.lock().unwrap().bytes(), snapshot);
    }

    // ---- storage review regressions: directory entry addressing ----
    //
    // Workbuddy's `338980c` re-derived directory addressing from a model in
    // which a cluster holds `sector_size / 32` (16) slots, so it had to
    // expand sectors a second time wherever a cluster was walked. This tree's
    // `FatVol::dir_slot` takes its cluster capacity from
    // `bytes_per_cluster / 32` and receives `cluster_lbas`, which returns one
    // LBA per cluster -- the cluster's *first* sector. Both halves are pinned
    // below against the physical medium, not against each other, so changing
    // either one fails here instead of silently mis-addressing the 17th
    // entry. See also `directory_entries_use_every_sector_of_a_cluster`,
    // which covers the create/size/read path at one geometry.

    /// `cluster_lbas` returns one LBA per cluster and `dir_slot` divides a
    /// slot index by the *cluster's* capacity, so the first slot past a
    /// cluster boundary lands on the next cluster's own first LBA at offset
    /// 0. Under the 16-slots-per-cluster model the same index resolves
    /// several LBAs early -- the sector expansion a caller must neither
    /// repeat nor require.
    #[test]
    fn dir_slot_counts_one_lba_per_cluster_not_per_sector() {
        let dev = format(2, 4096);
        let mut fs = open_dev(dev);
        // 1 KiB clusters hold 32 slots, so the 33rd entry opens a second
        // directory cluster.
        for i in 0..33u32 {
            let name = format!("/C{i:03}.TXT");
            let h = fs.open(&p(&name), OpenFlags::CREATE).unwrap();
            fs.close(h).expect("close() flushes the write");
        }
        let lbas = fs.vol.cluster_lbas(2).unwrap();
        assert_eq!(lbas.len(), 2, "33 entries cannot fit one cluster");

        let per_sector = fs.vol.sector_size() / 32;
        let spc = fs.vol.bpb().sectors_per_cluster as u64;
        let per_cluster = (fs.vol.bpb().bytes_per_cluster() / 32) as usize;
        assert_eq!(
            per_cluster,
            per_sector * spc as usize,
            "a cluster's slot capacity is its sector count times slots per sector"
        );

        assert_eq!(
            fs.vol.dir_slot(&lbas, 0),
            Some((lbas[0], 0)),
            "slot 0 is the root cluster's first slot"
        );
        assert_eq!(
            fs.vol.dir_slot(&lbas, per_cluster - 1),
            Some((lbas[0] + spc - 1, (per_sector - 1) * 32)),
            "a cluster's last slot is its last sector, reached exactly once"
        );
        assert_eq!(
            fs.vol.dir_slot(&lbas, per_cluster),
            Some((lbas[1], 0)),
            "the first slot past a cluster boundary is the NEXT cluster's first \
             sector, not the same cluster's next sector"
        );
        assert_eq!(
            fs.vol.dir_slot(&lbas, per_cluster + per_sector),
            Some((lbas[1] + 1, 0)),
            "intra-cluster sector arithmetic must not carry into a third cluster"
        );
        // Bounds: an index past the chain has no address, and the helpers
        // that consume it refuse instead of aliasing a live slot.
        let past = per_cluster * lbas.len();
        assert_eq!(
            fs.vol.dir_slot(&lbas, past),
            None,
            "a slot index past the directory chain must not wrap"
        );
        assert!(
            fs.vol.read_dir_entry_at(2, past).is_err(),
            "read_dir_entry_at past the chain must fail, not return a live slot"
        );
    }

    /// Independent oracle: locate each short name as raw bytes in the whole
    /// medium image, then require the slot index `find_in_dir` reports --
    /// run through `dir_slot` -- to address exactly that LBA and offset.
    /// Neither addressing implementation is checked against the other's
    /// formula; both are checked against where the name physically is, which
    /// is what any standard FAT reader will use.
    #[test]
    fn directory_slot_addressing_matches_the_name_on_the_medium() {
        let shared = SharedMem(std::sync::Arc::new(std::sync::Mutex::new(format(2, 4096))));
        let mut fs = FatFilesystem::open(Box::new(shared.clone())).unwrap();
        // 40 names: 32 into the root directory's first cluster, 8 into the
        // cluster the directory grows into.
        let names: Vec<String> = (0..40u32).map(|i| format!("/M{i:03}.TXT")).collect();
        for name in &names {
            let h = fs.open(&p(name), OpenFlags::CREATE).unwrap();
            fs.write(h, b"y").unwrap();
            fs.close(h).expect("close() flushes the write");
        }

        let image = shared.0.lock().unwrap().bytes().to_vec();
        let ss = fs.vol.sector_size();
        let lbas = fs.vol.cluster_lbas(2).unwrap();
        for name in &names {
            let short = encode_83(name.trim_start_matches('/')).unwrap();
            let mut hits: Vec<usize> = Vec::new();
            let mut slot = 0usize;
            while slot + 11 <= image.len() {
                if image[slot..slot + 11] == short[..] {
                    hits.push(slot);
                }
                slot += 32;
            }
            assert_eq!(
                hits.len(),
                1,
                "{name}: its short name must exist once on the medium, found {hits:?}"
            );
            let pos = hits[0];
            let phys_lba = (pos / ss) as u64;
            let phys_off = pos % ss;
            let (idx, _cluster, size, _attr) = fs.vol.find_in_dir(2, &short).unwrap();
            let (lba, off) = fs
                .vol
                .dir_slot(&lbas, idx)
                .expect("the index find_in_dir just reported");
            assert_eq!(
                (lba, off),
                (phys_lba, phys_off),
                "{name}: slot index {idx} addresses LBA {lba} offset {off}, but the \
                 name sits on the medium at LBA {phys_lba} offset {phys_off}"
            );
            assert_eq!(size, 1, "{name}: the entry declares the written length");
            assert_eq!(
                &fs.vol.read_dir_entry_at(2, idx).unwrap()[0..11],
                &short[..],
                "{name}: reading the slot back by index must return the same entry"
            );
        }
    }

    /// Deleted-slot reuse, at a slot in a cluster's *second* sector: the
    /// 0xE5 mark has to be written where the entry really is, and the next
    /// created name has to recycle that slot instead of being appended past
    /// the directory's end marker. The 16-slots-per-cluster model could not
    /// address slot 17 at all.
    #[test]
    fn deleted_directory_slot_in_a_later_sector_is_reused() {
        let shared = SharedMem(std::sync::Arc::new(std::sync::Mutex::new(format(2, 4096))));
        let mut fs = FatFilesystem::open(Box::new(shared.clone())).unwrap();
        for i in 0..20u32 {
            let name = format!("/S{i:03}.TXT");
            let h = fs.open(&p(&name), OpenFlags::CREATE).unwrap();
            fs.write(h, b"five!").unwrap();
            fs.close(h).expect("close() flushes the write");
        }
        let lbas_before = fs.vol.cluster_lbas(2).unwrap();
        assert_eq!(lbas_before.len(), 1, "20 entries fit one 1 KiB cluster");

        // Slot 17 is the root cluster's second sector, second entry -- a
        // position no 16-entries-per-cluster model can address.
        let victim = encode_83("S017.TXT").unwrap();
        let (victim_idx, _cl, _sz, _attr) = fs.vol.find_in_dir(2, &victim).unwrap();
        assert_eq!(victim_idx, 17, "S017.TXT is the 18th slot");
        let second_sector = lbas_before[0] + 1;
        assert_eq!(
            &fs.vol.read_raw_sector(second_sector).unwrap()[32..43],
            &victim[..],
            "and slot 17 is the second sector's second entry on the medium"
        );

        fs.remove(&p("/S017.TXT")).unwrap();
        assert!(
            fs.stat(&p("/S017.TXT")).is_err(),
            "the removed file must no longer resolve"
        );
        assert_eq!(
            fs.vol.read_raw_sector(second_sector).unwrap()[32],
            0xe5,
            "the freed slot is marked deleted in place, at its own medium address"
        );
        assert_eq!(
            &fs.vol.read_dir_entry_at(2, 17).unwrap()[0..1],
            &[0xe5u8][..],
            "and the index path agrees with the medium"
        );
        for i in 0..20u32 {
            if i == 17 {
                continue;
            }
            let name = format!("/S{i:03}.TXT");
            assert_eq!(
                fs.stat(&p(&name)).unwrap().len,
                5,
                "{name} must survive an unrelated delete"
            );
        }

        let h = fs.open(&p("/R000.TXT"), OpenFlags::CREATE).unwrap();
        fs.write(h, b"reuse").unwrap();
        fs.close(h).expect("close() flushes the write");

        let lbas_after = fs.vol.cluster_lbas(2).unwrap();
        assert_eq!(
            lbas_after, lbas_before,
            "recycling a freed slot must not grow the directory"
        );
        assert_eq!(
            &fs.vol.read_raw_sector(second_sector).unwrap()[32..43],
            &encode_83("R000.TXT").unwrap()[..],
            "the new name took slot 17 on the medium, it was not appended past the end marker"
        );
        let recycled = fs.vol.read_dir_entry_at(2, 17).unwrap();
        assert_eq!(
            &recycled[0..11],
            &encode_83("R000.TXT").unwrap()[..],
            "and the index path reaches the same slot"
        );
        assert_eq!(recycled[28..32], [5, 0, 0, 0], "with the new length");
        assert_eq!(fs.stat(&p("/R000.TXT")).unwrap().len, 5);
        assert_eq!(
            fs.read_dir(&p("/")).unwrap().len(),
            20,
            "one name replaced another, so the listing count is unchanged"
        );
        let image = shared.0.lock().unwrap().bytes().to_vec();
        assert!(
            !image.windows(11).any(|w| w == &victim[..]),
            "the deleted name must not survive anywhere on the medium"
        );
    }

    /// The rest of the directory suite pins one sector geometry. `dir_slot`
    /// derives both of its divisors from the BPB, so spc=1 (no intra-cluster
    /// sector arithmetic at all) and spc=4 (four sectors per cluster) exercise
    /// different paths. Create past a cluster boundary at each geometry and
    /// check the medium, the listing, the sizes and a delete/recreate cycle.
    #[test]
    fn directory_entries_are_addressable_at_every_supported_sector_geometry() {
        for spc in [1u8, 2, 4] {
            let dev = format(spc, 2048);
            let mut fs = open_dev(dev);
            let per_cluster = (fs.vol.bpb().bytes_per_cluster() / 32) as usize;
            let total = per_cluster + 3;
            for i in 0..total as u32 {
                let name = format!("/D{i:03}.TXT");
                let h = fs.open(&p(&name), OpenFlags::CREATE).unwrap();
                fs.write(h, &[b'0' + (i % 10) as u8; 3]).unwrap();
                fs.close(h).expect("close() flushes the write");
            }
            let lbas = fs.vol.cluster_lbas(2).unwrap();
            assert_eq!(
                lbas.len(),
                2,
                "spc={spc}: {total} entries need exactly two clusters, got {}",
                lbas.len()
            );
            // Medium-level, independent of dir_slot: the first entry past the
            // boundary is the second cluster's very first slot.
            let boundary = format!("D{per_cluster:03}.TXT");
            assert_eq!(
                &fs.vol.read_raw_sector(lbas[1]).unwrap()[0..11],
                &encode_83(&boundary).unwrap()[..],
                "spc={spc}: entry {per_cluster} must occupy the next cluster's slot 0"
            );
            for i in 0..total as u32 {
                let name = format!("/D{i:03}.TXT");
                assert_eq!(
                    fs.stat(&p(&name)).unwrap().len,
                    3,
                    "spc={spc}: {name} declares its written length"
                );
                let mut buf = [0u8; 3];
                let h = fs.open(&p(&name), OpenFlags::READ).unwrap();
                assert_eq!(
                    fs.read(h, &mut buf).unwrap(),
                    3,
                    "spc={spc}: {name} reads back"
                );
                fs.close(h).expect("close() flushes the write");
                assert_eq!(
                    buf,
                    [b'0' + (i % 10) as u8; 3],
                    "spc={spc}: {name} reads back intact"
                );
            }
            assert_eq!(
                fs.read_dir(&p("/")).unwrap().len(),
                total,
                "spc={spc}: read_dir lists every entry, before and after the boundary"
            );
            // The boundary slot itself is addressable for metadata too: this
            // is where set_file_size's scan and the delete path have to agree
            // with the entry's real position.
            fs.remove(&p(&format!("/D{per_cluster:03}.TXT")))
                .unwrap_or_else(|e| panic!("spc={spc}: removing the boundary entry: {e:?}"));
            assert!(
                fs.stat(&p(&format!("/D{per_cluster:03}.TXT"))).is_err(),
                "spc={spc}: the boundary entry is gone"
            );
            let h = fs.open(&p("/E000.TXT"), OpenFlags::CREATE).unwrap();
            fs.write(h, b"later").unwrap();
            fs.close(h).expect("close() flushes the write");
            assert_eq!(
                fs.read_dir(&p("/")).unwrap().len(),
                total,
                "spc={spc}: the recreated name replaced the freed slot"
            );
            assert_eq!(fs.stat(&p("/E000.TXT")).unwrap().len, 5);
        }
    }

    // -----------------------------------------------------------------------
    // R13 — FAT directory write across the per-cluster sector boundary.
    //
    // DEFECT (verified by host reproduction, see docs/FAULT_MATRIX §6.x):
    // `cluster_lbas` returns one LBA per cluster — each cluster's first sector
    // — while the pre-fix directory accessors indexed that list as if it were
    // a list of *sectors* (`per = sector_size/32` slots per element,
    // `sector = idx / per`). On an spc>=2 volume a directory cluster therefore
    // exposed only 16 of its physical 32 slots:
    //   * `append_dir_entry` scanned one sector per cluster, so the 17th entry
    //     forced a chain extension, then `write_dir_entry_at(dc, 16, …)`
    //     requested `sector = 16/16 = 1`, which in a one-cluster directory is
    //     not present in `lbas` -> `Err(VfsError::Io)`. The 17th file could not
    //     even be created.
    //   * `set_file_size` independently `break 'chain`s on the first `0x00`
    //     it meets; once the directory chain had been grown by the bug above,
    //     the grown cluster's first sector was left blank and the premature
    //     break stopped the scan before the new cluster was ever reached -> the
    //     file's on-disk size was never updated.
    //
    // NEGATIVE CONTROL: this test MUST FAIL on the unmodified code. It is
    // committed red on purpose (see the "failing regression" commit) so the
    // fix is proven to turn it green rather than masking the bug. The
    // original failure is preserved in the handoff/FAULT_MATRIX.
    //
    // Two fixes were proposed across the lanes and they are not compatible:
    // expand `cluster_lbas` into a per-sector list, or keep it per-cluster and
    // put the geometry in one helper. This candidate takes the second — see the
    // `cluster_lbas` contract — because `chain_len`/`grow_to` and the xtask
    // fixture read the list as a cluster chain, and because a single `dir_slot`
    // leaves no room for a walker to expand sectors twice, which is how the
    // first fix has to be re-litigated at every call site. Here the list stays
    // 2 entries for 2 clusters, `dir_slot` reaches all 4 sectors, and the
    // volume exposes 32 entries per cluster: every file past the first sector
    // is created, found, written, read back, and its recorded size matches.
    #[test]
    fn r13_directory_write_across_cluster_boundary() {
        // spc=2, 64 data clusters: enough room for the directory to span
        // multiple sectors without hitting disk-full.
        let dev = format(2, 64);
        let mut fs = open_dev(dev);

        // Create more files than fit in a single 512-byte directory sector
        // (16 slots). The 17th entry lives in the directory's SECOND sector
        // on this spc=2 volume — the exact boundary R13 breaks.
        const N: usize = 20;
        for i in 0..N {
            let name = format!("/f{:02}.txt", i);
            let h = fs
                .open(&p(&name), OpenFlags::CREATE)
                .unwrap_or_else(|e| panic!("create {} must succeed (R13): {:?}", name, e));
            let payload = format!("file number {:02}", i);
            fs.write(h, payload.as_bytes())
                .unwrap_or_else(|e| panic!("write {} must succeed (R13): {:?}", name, e));
            fs.close(h).expect("close() flushes the write");
        }

        // All created files must be enumerable (no silent truncation of the
        // directory at the sector boundary).
        let entries = fs.read_dir(&p("/")).unwrap();
        assert!(
            entries.len() >= N,
            "expected at least {} enumerable files, got {}",
            N,
            entries.len()
        );

        // Every file beyond the boundary must be findable, sized correctly,
        // and round-trip its content.
        for i in 0..N {
            let name = format!("/f{:02}.txt", i);
            let st = fs
                .stat(&p(&name))
                .unwrap_or_else(|e| panic!("stat {} must succeed (R13): {:?}", name, e));
            assert_eq!(st.file_type, FileType::File, "{} should be a file", name);

            let expected = format!("file number {:02}", i);
            assert_eq!(
                st.len,
                expected.len() as u64,
                "recorded size mismatch for {}",
                name
            );

            let mut buf = vec![0u8; expected.len()];
            let h = fs.open(&p(&name), OpenFlags::READ).unwrap();
            fs.seek(h, SeekFrom::Start(0)).unwrap();
            let n = fs.read(h, &mut buf).unwrap();
            fs.close(h).expect("close() flushes the read");
            assert_eq!(n, expected.len(), "read length mismatch for {}", name);
            assert_eq!(&buf, expected.as_bytes(), "content mismatch for {}", name);
        }
    }

    // =======================================================================
    // R13 boundary regressions — exercised AFTER the fix, covering every
    // cross-sector / cross-cluster directory case the R13 defect touched.
    // Each asserts create -> write -> close -> enumerate -> reopen ->
    // read-back, with neighbor integrity, on the corrected code.
    // =======================================================================

    /// Create `name` with `content`, asserting the whole create+write+close
    /// path succeeds (this is exactly what R13 broke past the sector
    /// boundary).
    fn r13_put(fs: &mut FatFilesystem, name: &str, content: &[u8]) {
        let h = fs
            .open(&p(name), OpenFlags::CREATE)
            .unwrap_or_else(|e| panic!("r13 create {} must succeed: {:?}", name, e));
        fs.write(h, content)
            .unwrap_or_else(|e| panic!("r13 write {} must succeed: {:?}", name, e));
        fs.close(h).expect("close() flushes the write");
    }

    /// Reopen `name` and assert its content + declared size round-trip exactly.
    fn r13_check(fs: &mut FatFilesystem, name: &str, content: &[u8]) {
        let st = fs
            .stat(&p(name))
            .unwrap_or_else(|e| panic!("r13 stat {} must succeed: {:?}", name, e));
        assert_eq!(st.file_type, FileType::File, "{} must be a file", name);
        assert_eq!(st.len, content.len() as u64, "size mismatch for {}", name);
        let mut buf = vec![0u8; content.len()];
        let h = fs.open(&p(name), OpenFlags::READ).unwrap();
        fs.seek(h, SeekFrom::Start(0)).unwrap();
        let n = fs.read(h, &mut buf).unwrap();
        fs.close(h).expect("close() flushes the read");
        assert_eq!(n, content.len(), "read length mismatch for {}", name);
        assert_eq!(&buf, content, "content mismatch for {}", name);
    }

    /// The chain list is one LBA per cluster; every sector of every cluster is
    /// reachable through `dir_slot`, which does the sector expansion. This is
    /// the post-R13 contract as reconciled against Workbuddy's
    /// `r13_cluster_lbas_contract_all_sectors`: the requirement was never "the
    /// list holds every sector", it was "no sector of a directory cluster is
    /// unreachable", and here that is pinned slot-by-slot against the medium.
    #[test]
    fn r13_cluster_lbas_contract_one_per_cluster_with_all_sectors_reachable() {
        // spc=2, so each cluster is 2 sectors and holds 32 slots.
        let dev = format(2, 64);
        let mut fs = open_dev(dev);
        fs.vol.set_fat_entry(2, 3).unwrap();
        fs.vol.set_fat_entry(3, FAT_EOC).unwrap();
        let lbas = fs.vol.cluster_lbas(2).unwrap();
        assert_eq!(lbas.len(), 2, "spc=2 => one LBA per cluster");
        assert_eq!(
            fs.vol.chain_len(2).unwrap(),
            2,
            "chain_len counts clusters, not sectors"
        );

        let per_sector = fs.vol.sector_size() / 32;
        let spc = fs.vol.bpb().sectors_per_cluster as u64;
        assert_eq!(spc, 2);
        // Cluster 2's two sectors are both addressable, and consecutively:
        // slot 0 is the cluster's first sector at offset 0, slot `per_sector`
        // is its second sector at offset 0, and the cluster's last slot is
        // that same second sector's last entry.
        assert_eq!(fs.vol.dir_slot(&lbas, 0), Some((lbas[0], 0)));
        assert_eq!(
            fs.vol.dir_slot(&lbas, per_sector),
            Some((lbas[0] + 1, 0)),
            "the first slot of a cluster's second sector stays in the cluster"
        );
        assert_eq!(
            fs.vol.dir_slot(&lbas, per_sector * 2 - 1),
            Some((lbas[0] + 1, (per_sector - 1) * 32)),
            "a cluster's final slot is its last sector's last entry"
        );
        // The next cluster starts a fresh LBA from the chain, not a sector of
        // the previous cluster.
        assert_eq!(fs.vol.dir_slot(&lbas, per_sector * 2), Some((lbas[1], 0)));
        assert!(
            fs.vol.dir_slot(&lbas, per_sector * 4).is_none(),
            "a slot past the chain must not alias a live entry"
        );
    }

    #[test]
    fn r13_cluster_lbas_contract_single_sector_cluster() {
        let dev = format(1, 64);
        let mut fs = open_dev(dev);
        fs.vol.set_fat_entry(2, 3).unwrap();
        fs.vol.set_fat_entry(3, FAT_EOC).unwrap();
        let lbas = fs.vol.cluster_lbas(2).unwrap();
        assert_eq!(lbas.len(), 2, "spc=1 => one LBA per cluster");
        assert_eq!(fs.vol.chain_len(2).unwrap(), 2);
        // With one sector per cluster the two representations coincide, which
        // is why this defect was invisible on the default volume.
        let per_sector = fs.vol.sector_size() / 32;
        assert_eq!(fs.vol.dir_slot(&lbas, per_sector), Some((lbas[1], 0)));
    }

    #[test]
    fn r13_last_entry_in_first_sector_sp2() {
        // Fill exactly 16 slots — the last entry of the directory's first
        // sector (spc=2) — immediately before the boundary.
        let dev = format(2, 64);
        let mut fs = open_dev(dev);
        for i in 0..16 {
            r13_put(
                &mut fs,
                &format!("/f{:02}.txt", i),
                format!("n{:02}", i).as_bytes(),
            );
        }
        for i in 0..16 {
            r13_check(
                &mut fs,
                &format!("/f{:02}.txt", i),
                format!("n{:02}", i).as_bytes(),
            );
        }
        assert_eq!(fs.read_dir(&p("/")).unwrap().len(), 16);
    }

    #[test]
    fn r13_first_entry_in_second_sector_same_cluster_sp2() {
        // The 17th file is the FIRST entry of the directory's second sector,
        // still in cluster 2. This is the exact slot R13 made unreachable.
        let dev = format(2, 64);
        let mut fs = open_dev(dev);
        for i in 0..17 {
            r13_put(
                &mut fs,
                &format!("/f{:02}.txt", i),
                format!("n{:02}", i).as_bytes(),
            );
        }
        for i in 0..17 {
            r13_check(
                &mut fs,
                &format!("/f{:02}.txt", i),
                format!("n{:02}", i).as_bytes(),
            );
        }
        assert_eq!(fs.read_dir(&p("/")).unwrap().len(), 17);
    }

    #[test]
    fn r13_directory_growth_into_second_cluster_sp2() {
        // 40 files on spc=2 => 32 slots in cluster 2, files 33..40 spill into
        // a grown directory cluster 3. Every file (including those in the
        // grown cluster) must be create/write/read/remove-able.
        let dev = format(2, 128);
        let mut fs = open_dev(dev);
        const N: usize = 40;
        for i in 0..N {
            r13_put(
                &mut fs,
                &format!("/f{:02}.txt", i),
                format!("payload-{:02}", i).as_bytes(),
            );
        }
        for i in 0..N {
            r13_check(
                &mut fs,
                &format!("/f{:02}.txt", i),
                format!("payload-{:02}", i).as_bytes(),
            );
        }
        assert!(fs.read_dir(&p("/")).unwrap().len() >= N);
        // remove a file that lives in the grown cluster (entry 35) and confirm
        // neighbors in the same cluster and the original cluster survive.
        fs.remove(&p("/f35.txt")).unwrap();
        r13_check(&mut fs, "/f34.txt", b"payload-34");
        r13_check(&mut fs, "/f36.txt", b"payload-36");
        r13_check(&mut fs, "/f00.txt", b"payload-00");
        assert!(
            fs.stat(&p("/f35.txt")).is_err(),
            "removed file must be gone"
        );
        // the freed 0xe5 slot must be reusable
        r13_put(&mut fs, "/reuse.txt", b"reused");
        r13_check(&mut fs, "/reuse.txt", b"reused");
    }

    #[test]
    fn r13_first_entry_in_later_directory_cluster_sp2() {
        // Explicitly target the first slot of the grown directory cluster
        // (entry index 32) and confirm it round-trips, with neighbors.
        let dev = format(2, 128);
        let mut fs = open_dev(dev);
        const N: usize = 33;
        for i in 0..N {
            r13_put(
                &mut fs,
                &format!("/f{:02}.txt", i),
                format!("v{}", i).as_bytes(),
            );
        }
        r13_check(&mut fs, "/f32.txt", b"v32");
        r13_check(&mut fs, "/f00.txt", b"v0");
        r13_check(&mut fs, "/f31.txt", b"v31");
    }

    #[test]
    fn r13_deleted_slot_reuse_near_boundary_sp2() {
        // Delete a boundary-region file, confirm the 0xe5 slot is reused and
        // neighbors keep their content/size.
        let dev = format(2, 64);
        let mut fs = open_dev(dev);
        for i in 0..20 {
            r13_put(
                &mut fs,
                &format!("/f{:02}.txt", i),
                format!("c{}", i).as_bytes(),
            );
        }
        fs.remove(&p("/f17.txt")).unwrap();
        r13_check(&mut fs, "/f16.txt", b"c16");
        r13_check(&mut fs, "/f18.txt", b"c18");
        r13_put(&mut fs, "/f17.txt", b"recreated");
        r13_check(&mut fs, "/f17.txt", b"recreated");
        r13_check(&mut fs, "/f16.txt", b"c16");
        r13_check(&mut fs, "/f18.txt", b"c18");
    }

    #[test]
    fn r13_empty_and_nonempty_files_across_boundary_sp2() {
        // An empty file (no write) and nonempty files past the boundary.
        let dev = format(2, 64);
        let mut fs = open_dev(dev);
        for i in 0..18 {
            r13_put(
                &mut fs,
                &format!("/f{:02}.txt", i),
                format!("d{}", i).as_bytes(),
            );
        }
        // an explicitly empty file
        let h = fs.open(&p("/empty.txt"), OpenFlags::CREATE).unwrap();
        fs.close(h).expect("close empty file");
        let st = fs.stat(&p("/empty.txt")).unwrap();
        assert_eq!(st.len, 0, "empty file must report size 0");
        let names: Vec<String> = fs
            .read_dir(&p("/"))
            .unwrap()
            .iter()
            .map(|e| e.name.clone())
            .collect();
        assert!(
            names.iter().any(|n| n.eq_ignore_ascii_case("EMPTY.TXT")),
            "empty file must be listed"
        );
        for i in 0..18 {
            r13_check(
                &mut fs,
                &format!("/f{:02}.txt", i),
                format!("d{}", i).as_bytes(),
            );
        }
    }

    #[test]
    fn r13_update_existing_file_size_across_boundary_sp2() {
        // Create a file past the boundary, then reopen and extend it; the
        // recorded size must update (set_file_size path).
        let dev = format(2, 64);
        let mut fs = open_dev(dev);
        for i in 0..19 {
            r13_put(
                &mut fs,
                &format!("/f{:02}.txt", i),
                format!("e{}", i).as_bytes(),
            );
        }
        let h = fs.open(&p("/f17.txt"), OpenFlags::CREATE).unwrap();
        fs.write(h, b"extended-content").unwrap();
        fs.close(h).expect("close extend");
        r13_check(&mut fs, "/f17.txt", b"extended-content");
        r13_check(&mut fs, "/f16.txt", b"e16");
        r13_check(&mut fs, "/f18.txt", b"e18");
    }

    #[test]
    fn r13_nested_directory_files_across_boundary_sp2() {
        // Files past the boundary inside a subdirectory (where supported).
        let dev = format(2, 128);
        let mut fs = open_dev(dev);
        fs.create_dir(&p("/sub")).unwrap();
        const N: usize = 20;
        for i in 0..N {
            r13_put(
                &mut fs,
                &format!("/sub/f{:02}.txt", i),
                format!("s{}", i).as_bytes(),
            );
        }
        for i in 0..N {
            r13_check(
                &mut fs,
                &format!("/sub/f{:02}.txt", i),
                format!("s{}", i).as_bytes(),
            );
        }
        r13_put(&mut fs, "/root.txt", b"root-content");
        r13_check(&mut fs, "/root.txt", b"root-content");
    }

    #[test]
    fn r13_multiple_sectors_per_cluster_sp4() {
        // spc=4 => 64 slots/cluster, 4 sectors. Cross first/second/third
        // sector AND the cluster boundary (70 files spill past cluster 2).
        let dev = format(4, 128);
        let mut fs = open_dev(dev);
        const N: usize = 70;
        for i in 0..N {
            r13_put(
                &mut fs,
                &format!("/f{:02}.txt", i),
                format!("q{}", i).as_bytes(),
            );
        }
        for i in 0..N {
            r13_check(
                &mut fs,
                &format!("/f{:02}.txt", i),
                format!("q{}", i).as_bytes(),
            );
        }
        assert!(fs.read_dir(&p("/")).unwrap().len() >= N);
    }
    // ── the filesystem's durability barrier ────────────────────────────────

    /// The device behind `shared`, for asserting that a flush really reached
    /// it (rather than being short-circuited by a "clean" volume).
    fn flush_count(shared: &SharedMem) -> u64 {
        shared.0.lock().expect("shared mem").flush_count()
    }

    #[test]
    fn a_volume_that_wrote_something_owes_a_barrier_even_when_fsinfo_is_clean() {
        // The defect this closes: `FatVol::flush` used to return `Ok(())`
        // without any device I/O whenever `fs_info_dirty` was false, so a
        // volume whose writes were still in the device's cache reported
        // success having asked the device nothing.
        let shared = SharedMem(std::sync::Arc::new(std::sync::Mutex::new(format(2, 1024))));
        let mut fs = FatFilesystem::open(Box::new(shared.clone())).unwrap();
        let h = fs.open(&p("/f.txt"), OpenFlags::CREATE).unwrap();
        fs.write(h, b"payload").unwrap();
        fs.close(h).unwrap();

        let after_first = flush_count(&shared);
        assert!(
            after_first >= 1,
            "the close of a written file must reach the device"
        );

        // A second flush with no intervening write owes nothing: the debt was
        // cleared by the barrier above.
        fs.vol.flush().unwrap();
        assert_eq!(
            flush_count(&shared),
            after_first,
            "a barrier with no new writes must not be issued again"
        );

        // ...and a new write re-arms it.
        let h = fs.open(&p("/g.txt"), OpenFlags::CREATE).unwrap();
        fs.write(h, b"more").unwrap();
        fs.close(h).unwrap();
        assert!(
            flush_count(&shared) > after_first,
            "a write after a barrier must arm a new barrier"
        );
    }

    #[test]
    fn a_read_only_volume_does_not_demand_a_device_flush() {
        // A mount that has written nothing cannot owe a barrier, so it must
        // keep working on a device that has no flush at all. This is the
        // read-only-behaviour preservation: making every close fail on a
        // flushless device would be a regression, not a durability win.
        let dev = {
            let mut d = format(2, 1024);
            d.set_sync(aios_storage_block::SyncBehaviour::Unsupported);
            d
        };
        let shared = SharedMem(std::sync::Arc::new(std::sync::Mutex::new(dev)));
        let mut fs = FatFilesystem::open(Box::new(shared.clone())).unwrap();
        // Pure reads: no writes, no barrier owed.
        assert!(fs.stat(&p("/")).is_ok());
        assert_eq!(flush_count(&shared), 0, "no write, no device flush");
    }

    #[test]
    fn an_unsupported_flush_is_not_reported_as_an_io_failure() {
        // The distinction a policy layer needs: "this device cannot flush"
        // is a configuration; "this flush failed" is a fault. Collapsing them
        // would make the filesystem unable to tell the caller which happened.
        let dev = {
            let mut d = format(2, 1024);
            d.set_sync(aios_storage_block::SyncBehaviour::Unsupported);
            d
        };
        let shared = SharedMem(std::sync::Arc::new(std::sync::Mutex::new(dev)));
        let mut fs = FatFilesystem::open(Box::new(shared.clone())).unwrap();
        let h = fs.open(&p("/f.txt"), OpenFlags::CREATE).unwrap();
        fs.write(h, b"payload").unwrap();
        assert_eq!(
            fs.close(h),
            Err(VfsError::Unsupported),
            "a device without a flush must say so, not claim success and not              masquerade as an I/O error"
        );
    }

    #[test]
    fn a_failed_device_flush_is_an_io_failure_and_keeps_the_write_debt() {
        let dev = format(2, 1024);
        let shared = SharedMem(std::sync::Arc::new(std::sync::Mutex::new(dev)));
        let mut fs = FatFilesystem::open(Box::new(FailShared {
            inner: shared.clone(),
            fail: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            fail_write: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            fail_flush: true,
        }))
        .unwrap();

        let h = fs.open(&p("/f.txt"), OpenFlags::CREATE).unwrap();
        fs.write(h, b"payload").unwrap();
        assert_eq!(fs.close(h), Err(VfsError::Io));
        let after_failure = flush_count(&shared);

        // The debt was not cleared by the failure, so the next barrier is
        // attempted rather than believed already done. (This `flush` goes to
        // the same failing device, so it fails again -- the point is that it
        // was *tried*.)
        assert_eq!(fs.vol.flush(), Err(VfsError::Io));
        assert!(
            flush_count(&shared) > after_failure,
            "a failed barrier must leave the write debt outstanding"
        );
    }

    // ── Capacity is not consumed by a write that failed ─────────────────────
    //
    // Reproduces the repeat-boot storage failure measured on the retained
    // writable fixture (`artifacts/console-journey-2fcdc86-20261007`). Boot 1
    // ends with 3 free clusters of 64, because the battery's own evidence
    // files are deliberately retained; boot 2 boots those exact bytes and runs
    // the same disk-full battery over them. `write.disk_full`'s 4096-byte
    // probe needs four clusters at once, `alloc_cluster` refuses, and all
    // three capacity cases fail together.
    //
    // The guest test also leaked its probe file on that arm, but the leak is
    // only *fatal* because `grow_to` had already consumed three clusters for a
    // zero-length file: one from `make_new_file`'s eager allocation and two
    // more linked in before the allocation that failed. A failed write must
    // leave the free-cluster count where it found it, plus nothing: a chain
    // the caller was never told about is not an allocation anyone can use, and
    // on a 64-cluster fixture three leaked clusters is 5% of the volume.

    /// Clusters currently marked free in the first FAT.
    ///
    /// One line on purpose: this is [`FatVol::free_clusters`], the library's
    /// own accountant, and not a second scan that could drift from it. A
    /// test-local copy that disagreed with the production counter would make
    /// every before/after assertion in this module unable to notice that both
    /// of its sides shared the same counting bug.
    fn free_clusters(vol: &mut FatVol) -> u32 {
        vol.free_clusters().expect("fixture geometry")
    }

    /// Fill `fs` until exactly `leave` clusters remain free, using one file.
    fn fill_until(vol: &mut FatVol, leave: u32) {
        let have = free_clusters(vol);
        assert!(
            have > leave,
            "the fixture must start with more than {leave} free, has {have}"
        );
        let mut first = 0u32;
        // One call, so the filler either supplies the whole run or fails
        // without leaving a partial chain of its own.
        vol.grow_to(&mut first, u64::from(have - leave) * 1024)
            .expect("filler fits");
        vol.append_dir_entry(
            2,
            &make_entry(&encode_83("FILLER.BIN").unwrap(), 0x20, first, 0),
        )
        .expect("filler entry");
        assert_eq!(free_clusters(vol), leave, "filler leaves the wanted run");
    }

    #[test]
    fn a_write_that_runs_out_of_space_does_not_consume_capacity() {
        let dev = format(2, 64); // == xtask::fatfs_fixture::WRITABLE_CLUSTER_COUNT
        let shared = std::sync::Arc::new(std::sync::Mutex::new(dev));
        let mut fs = FatFilesystem::open(Box::new(SharedMem(shared.clone()))).unwrap();

        // Where a first boot's battery leaves this fixture: 60 clusters of
        // retained evidence, 3 free.
        fill_until(&mut fs.vol, 3);

        // The probe: a brand-new file, then one 4096-byte write -- four
        // clusters on this geometry, one more than the volume can supply.
        let h = fs.open(&p("/FULL.TXT"), OpenFlags::CREATE).unwrap();
        assert!(
            fs.write(h, &[0x7eu8; 4096]).is_err(),
            "the write must fail: four clusters were asked of three"
        );
        let _ = fs.close(h);

        let short = encode_83("FULL.TXT").unwrap();
        let (_, first, size, _) = fs.vol.find_in_dir(2, &short).expect("entry survives");
        assert_eq!(size, 0, "no length was ever published for this file");
        assert_eq!(
            fs.vol.chain_len(first).unwrap(),
            1,
            "a failed growth must give back every cluster it linked in"
        );
        assert_eq!(
            free_clusters(&mut fs.vol),
            2,
            "the failed write may cost only the entry's own eager cluster"
        );
    }

    #[test]
    fn a_genuinely_full_volume_refuses_the_create_and_leaves_no_entry() {
        // The property `journal.capacity_refuses_mutation` rests on: with zero
        // free clusters `make_new_file`'s eager `alloc_cluster` refuses before
        // anything is appended, so no stray zero-length file is left for
        // recovery to interpret. A device error must not be able to produce
        // the same state, which is why the count is asserted, not the message.
        let dev = format(2, 64);
        let shared = std::sync::Arc::new(std::sync::Mutex::new(dev));
        let mut fs = FatFilesystem::open(Box::new(SharedMem(shared.clone()))).unwrap();
        fill_until(&mut fs.vol, 0);

        assert!(
            fs.open(&p("/STRAY.TXT"), OpenFlags::CREATE).is_err(),
            "a create with no cluster to hand out must refuse"
        );
        let short = encode_83("STRAY.TXT").unwrap();
        assert!(
            fs.vol.find_in_dir(2, &short).is_err(),
            "a refused create must not append an entry"
        );
        assert_eq!(
            free_clusters(&mut fs.vol),
            0,
            "a refused create costs nothing"
        );
    }

    #[test]
    fn otherwise_unusable_media_fails_without_consuming_capacity() {
        // The control the disk-full classification needs: a medium that is
        // *not* full but refuses a payload write must surface as an error, and
        // must not be charged for the growth it never delivered. The refusal
        // lands on the file's *second* data cluster, so `grow_to` has already
        // succeeded by the time the medium says no -- which is the case a
        // free-space count taken only at entry and exit would miss.
        let dev = format(2, 64);
        let inner = SharedMem(std::sync::Arc::new(std::sync::Mutex::new(dev)));
        let fail_write = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut fs = FatFilesystem::open(Box::new(FailShared {
            inner: inner.clone(),
            fail: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            fail_write: fail_write.clone(),
            fail_flush: false,
        }))
        .unwrap();

        let before = free_clusters(&mut fs.vol);
        let h = fs.open(&p("/UNUSABLE.TXT"), OpenFlags::CREATE).unwrap();
        assert_eq!(
            free_clusters(&mut fs.vol),
            before - 1,
            "a create costs exactly the entry's own eager cluster"
        );

        // Refuse every data sector from the third data cluster on. The file's
        // own first cluster is written; the one `grow_to` adds for the second
        // chunk is not.
        let ds = fs.vol.bpb().data_region_start();
        let spc = u64::from(fs.vol.bpb().sectors_per_cluster);
        *fail_write.lock().expect("fail_write") = (ds + 2 * spc..ds + 10 * spc).collect();

        assert!(
            fs.write(h, &[0x5au8; 2048]).is_err(),
            "a refused medium write must surface as an error"
        );
        let _ = fs.close(h);
        assert_eq!(
            free_clusters(&mut fs.vol),
            before - 1,
            "a payload write the medium refused must give its growth back"
        );
    }

    // ── Fault matrix: every stage of a failed write, and what it costs ──────
    //
    // The three cases above pin the *shape* of the repair -- a failed growth or
    // a refused payload must not charge the volume -- but they all aim their
    // failure at the same place: a medium that has run out of clusters. A real
    // fault can land on any of four distinct stages, and each leaves a
    // different residue:
    //
    //   1. the allocation       -- `alloc_cluster` cannot find a free cluster
    //   2. the link             -- the FAT write that attaches the new cluster
    //   3. the payload          -- the data-sector write that stores the bytes
    //   4. the give-back        -- the FAT writes that undo 1-3
    //
    // Stage 4 is the one worth stating plainly. The repair is *best-effort*:
    // when the medium refuses the writes that would free the clusters, the
    // clusters stay allocated. The tests that inject that failure assert the
    // leak rather than hiding it, and no assertion here claims atomicity --
    // each one is about what the volume says after the call returns, never
    // about what a power cut at an arbitrary instruction would leave behind.
    //
    // Ordinals are read from the device rather than hard-coded (`fault.
    // attempted(..)` before arming), because "the second FAT write" is a fact
    // about the operation while "LBA 2" is a fact about the fixture.

    /// Which part of the medium a sector write lands on.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Medium {
        /// A FAT table. This is where `set_fat_entry` writes, so it is where
        /// both a chain *link* and a chain *give-back* are recorded.
        Fat,
        /// The data region: file payload and directory sectors.
        Data,
        /// The boot sector and the FSInfo hint. Nothing a write path does
        /// should land here except the advisory hint.
        Reserved,
    }

    /// A device that refuses a chosen *stage* of a write.
    ///
    /// `FailShared` above refuses by raw LBA, which is the right tool for "the
    /// medium dies here" but cannot express "the second FAT write of this
    /// operation fails and the first does not" -- the distinction that
    /// separates a refused *link* from a refused *allocation*. This device
    /// counts sector writes per region, so a test aims at an ordinal.
    #[derive(Clone)]
    struct StageFault {
        inner: SharedMem,
        fs_info: u64,
        fat_lo: u64,
        fat_hi: u64,
        /// Refuse exactly these `(region, ordinal)` pairs.
        exact: std::sync::Arc<std::sync::Mutex<Vec<(Medium, usize)>>>,
        /// Refuse every write in `region` whose ordinal is at least this.
        from: std::sync::Arc<std::sync::Mutex<Vec<(Medium, usize)>>>,
        /// Writes *attempted* per region. A refused write still counts, so an
        /// ordinal names the same attempt whether or not an earlier one was
        /// refused.
        counts: std::sync::Arc<std::sync::Mutex<Vec<(Medium, usize)>>>,
    }

    impl StageFault {
        fn new(dev: aios_storage_block::MemoryBlock) -> Self {
            let (fs_info, fat_lo, fat_hi) = {
                let b = dev.bytes();
                let reserved = u16::from_le_bytes([b[14], b[15]]) as u64;
                let num_fats = b[16] as u64;
                let fat_size = le_u32(b, 36) as u64;
                let fs_info = u16::from_le_bytes([b[48], b[49]]) as u64;
                (fs_info, reserved, reserved + num_fats * fat_size)
            };
            Self {
                inner: SharedMem(std::sync::Arc::new(std::sync::Mutex::new(dev))),
                fs_info,
                fat_lo,
                fat_hi,
                exact: Default::default(),
                from: Default::default(),
                counts: Default::default(),
            }
        }

        fn classify(&self, lba: u64) -> Medium {
            // On a real volume the FSInfo hint sits in the reserved run before
            // the first FAT. This fixture's `format` puts `reserved` at 1 and
            // the hint at sector 1, so the two overlap; checking the hint
            // first keeps an advisory hint write from being counted -- or
            // refused -- as a chain write.
            if lba == self.fs_info {
                Medium::Reserved
            } else if lba >= self.fat_lo && lba < self.fat_hi {
                Medium::Fat
            } else if lba >= self.fat_hi {
                Medium::Data
            } else {
                Medium::Reserved
            }
        }

        /// Refuse exactly these ordinals in `region`; everything else passes.
        /// Arms for other regions are left alone, and re-arming `region`
        /// replaces its previous arm rather than adding to it.
        fn arm_exact(&self, region: Medium, ordinals: &[usize]) {
            let mut e = self.exact.lock().expect("exact");
            e.retain(|(r, _)| *r != region);
            e.extend(ordinals.iter().map(|&o| (region, o)));
        }

        /// Refuse every write in `region` from ordinal `from` onward. Arms for
        /// other regions are left alone.
        fn arm_from(&self, region: Medium, from: usize) {
            let mut f = self.from.lock().expect("from");
            f.retain(|(r, _)| *r != region);
            f.push((region, from));
        }

        fn disarm(&self) {
            self.exact.lock().expect("exact").clear();
            self.from.lock().expect("from").clear();
        }

        /// Writes attempted into `region` so far, refused ones included.
        fn attempted(&self, region: Medium) -> usize {
            self.counts
                .lock()
                .expect("counts")
                .iter()
                .find(|(r, _)| *r == region)
                .map(|(_, n)| *n)
                .unwrap_or(0)
        }
    }

    impl BlockDevice for StageFault {
        fn info(&self) -> aios_storage_block::BlockInfo {
            self.inner.info()
        }
        fn read_sector(
            &mut self,
            lba: u64,
            out: &mut [u8],
        ) -> Result<(), aios_storage_block::BlockError> {
            self.inner.read_sector(lba, out)
        }
        fn write_sector(
            &mut self,
            lba: u64,
            data: &[u8],
        ) -> Result<(), aios_storage_block::BlockError> {
            let region = self.classify(lba);
            let ordinal = {
                let mut c = self.counts.lock().expect("counts");
                match c.iter_mut().find(|(r, _)| *r == region) {
                    Some(slot) => {
                        let n = slot.1;
                        slot.1 += 1;
                        n
                    }
                    None => {
                        c.push((region, 1));
                        0
                    }
                }
            };
            let refused = self
                .exact
                .lock()
                .expect("exact")
                .iter()
                .any(|&(r, o)| r == region && o == ordinal)
                || self
                    .from
                    .lock()
                    .expect("from")
                    .iter()
                    .any(|&(r, f)| r == region && ordinal >= f);
            if refused {
                return Err(aios_storage_block::BlockError::WriteError);
            }
            self.inner.write_sector(lba, data)
        }
        fn flush(&mut self) -> Result<(), aios_storage_block::SyncError> {
            self.inner.flush()
        }
    }

    /// A fresh 64-cluster fixture behind a `StageFault`, plus the handle used
    /// to aim failures at it. The reserved run is 4 sectors, so the FSInfo hint
    /// is separable from FAT copy 0 (see [`format_with_reserved`]).
    fn stage_volume() -> (FatFilesystem, StageFault) {
        let fault = StageFault::new(format_with_reserved(2, 64, 4));
        let fs = FatFilesystem::open(Box::new(fault.clone())).expect("mount");
        (fs, fault)
    }

    /// Sector writes a single `set_fat_entry` issues: one per FAT copy.
    const FAT_SECTORS_PER_ENTRY: usize = 2;
    /// Sector writes a single `write_cluster` issues, from the fixture's
    /// `sectors_per_cluster`.
    const DATA_SECTORS_PER_CLUSTER: usize = 2;

    /// Create `name` holding one cluster of `0x11`, close it, and return
    /// `(first_cluster, size)` so a test starts from an existing file.
    fn seed_one_cluster_file(fs: &mut FatFilesystem, name: &str) -> (u32, u32) {
        let h = fs
            .open(&p(&format!("/{name}")), OpenFlags::CREATE)
            .expect("create");
        fs.write(h, &[0x11u8; 1024]).expect("seed write");
        fs.close(h).expect("close");
        let short = encode_83(name).expect("short name");
        let (_, first, size, _) = fs.vol.find_in_dir(2, &short).expect("entry");
        (first, size)
    }

    /// Read a whole file back through a fresh open, for the content
    /// assertions.
    fn read_back(fs: &mut FatFilesystem, name: &str) -> Vec<u8> {
        let h = fs
            .open(&p(&format!("/{name}")), OpenFlags::READ)
            .expect("read open");
        let mut out = Vec::new();
        let mut buf = [0u8; 1024];
        loop {
            match fs.read(h, &mut buf).expect("read") {
                0 => break,
                n => out.extend_from_slice(&buf[..n]),
            }
        }
        fs.close(h).expect("close");
        out
    }

    /// **Stage 2, rolled back.** The link that would attach the new cluster is
    /// refused; the give-back is not. The file must end exactly as it started
    /// -- same chain length, same published size, same free count -- because
    /// the clusters the growth touched were never reachable from the file.
    ///
    /// This pins the *property*, not one mechanism. On this path two things
    /// give the cluster back: `grow_to` frees the cluster whose link failed
    /// inline (it is end-of-chain and reachable from nothing, so freeing it
    /// takes nothing the caller was shown), and `undo_growth` trims whatever
    /// else was linked in. Removing either alone leaves this test passing and
    /// removing both fails it, which is the honest description of what it
    /// guards.
    #[test]
    fn a_refused_chain_link_is_rolled_back_and_costs_nothing() {
        let (mut fs, fault) = stage_volume();
        let (first, size) = seed_one_cluster_file(&mut fs, "GROW.TXT");
        assert_eq!((size, fs.vol.chain_len(first).unwrap()), (1024, 1));
        let before = free_clusters(&mut fs.vol);

        // The growth's first `set_fat_entry` is the new cluster's own
        // end-of-chain marker and the second is the link. Each writes one
        // sector per FAT copy, so the link starts one entry -- two sectors --
        // past where the FAT stood.
        let fat_now = fault.attempted(Medium::Fat);
        fault.arm_exact(Medium::Fat, &[fat_now + FAT_SECTORS_PER_ENTRY]);
        let h = fs
            .open(&p("/GROW.TXT"), OpenFlags::READ_WRITE)
            .expect("open");
        fs.seek(h, SeekFrom::End(0)).expect("seek");
        assert!(
            fs.write(h, &[0x22u8; 1024]).is_err(),
            "the link was refused, so the write must fail"
        );
        let _ = fs.close(h);
        fault.disarm();

        let (_, _, size_after, _) = fs
            .vol
            .find_in_dir(2, &encode_83("GROW.TXT").unwrap())
            .expect("entry");
        assert_eq!(
            size_after, 1024,
            "no length may be published for a refused write"
        );
        assert_eq!(
            fs.vol.chain_len(first).unwrap(),
            1,
            "the chain is exactly the length it had before the attempt"
        );
        assert_eq!(
            free_clusters(&mut fs.vol),
            before,
            "a link that was refused and rolled back costs the volume nothing"
        );
    }

    /// **Stage 4: the give-back itself is refused.** Same shape as the case
    /// above, except the FAT writes that would free the cluster are refused
    /// too. The leak is asserted, not glossed: it is the reason this repair
    /// claims no atomicity. The residue is bounded and nameable -- one
    /// allocated cluster reachable from nothing, with the file's length
    /// unchanged, so no reader can address it -- and it is on the medium, not
    /// in this mount, which the remount at the end checks.
    ///
    /// **This is a characterisation test, not a requirement.** It records what
    /// the current, best-effort repair leaves behind so that the residue is
    /// named rather than discovered. If a later change makes the give-back
    /// atomic, this assertion will fail -- that is an improvement, so update
    /// it to assert the restoration rather than reverting the change.
    #[test]
    fn a_give_back_the_medium_refuses_strands_the_cluster_and_is_recorded_as_such() {
        let (mut fs, fault) = stage_volume();
        let (first, _) = seed_one_cluster_file(&mut fs, "LEAK.TXT");
        let before = free_clusters(&mut fs.vol);

        // Refuse the link *and* every FAT write after it, so the give-back
        // that would free the cluster cannot be recorded either.
        let fat_now = fault.attempted(Medium::Fat);
        fault.arm_from(Medium::Fat, fat_now + FAT_SECTORS_PER_ENTRY);
        let h = fs
            .open(&p("/LEAK.TXT"), OpenFlags::READ_WRITE)
            .expect("open");
        fs.seek(h, SeekFrom::End(0)).expect("seek");
        assert!(
            fs.write(h, &[0x22u8; 1024]).is_err(),
            "the link was refused"
        );
        let _ = fs.close(h);
        fault.disarm();

        assert_eq!(
            fs.vol.chain_len(first).unwrap(),
            1,
            "the refused link never reached the chain, so the file is still one cluster"
        );
        assert_eq!(
            free_clusters(&mut fs.vol),
            before - 1,
            "a give-back the medium refused leaves its cluster allocated"
        );

        let mut remounted = FatFilesystem::open(Box::new(fault.clone())).expect("remount");
        assert_eq!(
            free_clusters(&mut remounted.vol),
            before - 1,
            "the strand is in the FAT, so it survives a remount -- it is not this mount's bookkeeping"
        );
    }

    /// **Stage 3 on an existing file.** The payload write is refused after the
    /// growth succeeded, so the rollback has real growth to give back -- the
    /// case a free-space count taken only at entry and exit of a *successful*
    /// write would miss.
    ///
    /// It also pins the honest limit of the repair: the payload loop writes
    /// cluster by cluster, so the chunks that succeeded before the failure
    /// stay written. The bytes inside the file's *existing* length therefore
    /// change even though the call reported failure. That is a partial
    /// mutation, not a corruption -- the published length is untouched, so the
    /// file still reads as the length it had -- and the assertion says so
    /// rather than claiming the write was all-or-nothing.
    #[test]
    fn a_refused_payload_gives_its_growth_back_but_keeps_the_bytes_it_wrote() {
        let (mut fs, fault) = stage_volume();
        let (first, _) = seed_one_cluster_file(&mut fs, "PART.TXT");
        assert_eq!(read_back(&mut fs, "PART.TXT"), vec![0x11u8; 1024]);
        let before = free_clusters(&mut fs.vol);

        // Rewrite from the start with two clusters' worth. The file already
        // owns one cluster, so the growth adds exactly one; the payload then
        // writes the file's first cluster and its second. Refuse the second --
        // which is one cluster's worth of sectors past the first.
        let data_now = fault.attempted(Medium::Data);
        fault.arm_from(Medium::Data, data_now + DATA_SECTORS_PER_CLUSTER);
        let h = fs
            .open(&p("/PART.TXT"), OpenFlags::READ_WRITE)
            .expect("open");
        fs.seek(h, SeekFrom::Start(0)).expect("seek");
        assert!(
            fs.write(h, &[0x33u8; 2048]).is_err(),
            "the payload was refused"
        );
        let _ = fs.close(h);
        fault.disarm();

        assert_eq!(
            fs.vol.chain_len(first).unwrap(),
            1,
            "the growth the refused payload needed is given back"
        );
        assert_eq!(
            free_clusters(&mut fs.vol),
            before,
            "a rolled-back payload costs the volume nothing"
        );
        let (_, _, size, _) = fs
            .vol
            .find_in_dir(2, &encode_83("PART.TXT").unwrap())
            .expect("entry");
        assert_eq!(
            size, 1024,
            "the published length is the one the file already had"
        );
        assert_eq!(
            read_back(&mut fs, "PART.TXT"),
            vec![0x33u8; 1024],
            "the cluster the payload reached holds the new bytes: the repair gives back \
             capacity, it does not undo bytes already stored"
        );
    }

    /// **Stage 4 after stage 3.** The payload fails *and* the trim that would
    /// undo the growth is refused, so the chain the caller was told did not
    /// happen stays on the medium. One cluster is stranded, the chain reads
    /// two long, and the published length is still the old one -- so the
    /// stranded cluster is not addressable through the file. Recorded because
    /// a repair that quietly returned success here would be worse than the
    /// leak: the caller would have no way to know the volume shrank.
    ///
    /// **Characterisation, not requirement.** See the note on
    /// `a_give_back_the_medium_refuses_strands_the_cluster_and_is_recorded_as_such`.
    #[test]
    fn a_trim_the_medium_refuses_leaves_the_growth_on_the_medium() {
        let (mut fs, fault) = stage_volume();
        let (first, _) = seed_one_cluster_file(&mut fs, "STUCK.TXT");
        let before = free_clusters(&mut fs.vol);

        let data_now = fault.attempted(Medium::Data);
        let fat_now = fault.attempted(Medium::Fat);
        // The payload's second cluster fails; the growth itself (the eager
        // marker and the link, two `set_fat_entry`s) succeeds, and only the
        // trim's FAT writes are refused.
        fault.arm_from(Medium::Data, data_now + DATA_SECTORS_PER_CLUSTER);
        fault.arm_from(Medium::Fat, fat_now + 2 * FAT_SECTORS_PER_ENTRY);
        let h = fs
            .open(&p("/STUCK.TXT"), OpenFlags::READ_WRITE)
            .expect("open");
        fs.seek(h, SeekFrom::Start(0)).expect("seek");
        assert!(
            fs.write(h, &[0x33u8; 2048]).is_err(),
            "the payload was refused"
        );
        let _ = fs.close(h);
        fault.disarm();

        assert_eq!(
            fs.vol.chain_len(first).unwrap(),
            2,
            "the growth the rollback could not undo is still linked in"
        );
        assert_eq!(
            free_clusters(&mut fs.vol),
            before - 1,
            "one cluster is stranded by the refused trim"
        );
        let (_, _, size, _) = fs
            .vol
            .find_in_dir(2, &encode_83("STUCK.TXT").unwrap())
            .expect("entry");
        assert_eq!(
            size, 1024,
            "the length is still the old one, so the stranded cluster is not reachable through the file"
        );
    }

    /// **Repeated attempts.** The failure this whole change exists for was a
    /// *repeat-boot* one, so the property that matters is not "one attempt is
    /// clean" but "N attempts in a row are the same as one". A repair that
    /// leaked a cluster per attempt would pass every single-attempt test above
    /// and fail here.
    #[test]
    fn repeated_refused_appends_do_not_drift_the_free_count() {
        let (mut fs, fault) = stage_volume();
        let (first, _) = seed_one_cluster_file(&mut fs, "DRIFT.TXT");
        let before = free_clusters(&mut fs.vol);

        let mut seen = Vec::new();
        for round in 0..5 {
            let fat_now = fault.attempted(Medium::Fat);
            fault.arm_exact(Medium::Fat, &[fat_now + FAT_SECTORS_PER_ENTRY]);
            let h = fs
                .open(&p("/DRIFT.TXT"), OpenFlags::READ_WRITE)
                .expect("open");
            fs.seek(h, SeekFrom::End(0)).expect("seek");
            assert!(
                fs.write(h, &[0x44u8; 1024]).is_err(),
                "attempt {round} must be refused"
            );
            let _ = fs.close(h);
            fault.disarm();
            seen.push(free_clusters(&mut fs.vol));
        }

        assert_eq!(
            seen,
            vec![before; 5],
            "five refused appends must cost exactly what one did"
        );
        assert_eq!(fs.vol.chain_len(first).unwrap(), 1);
    }

    /// **Stage 1 and the directory entry, rolled back.** The eager cluster is
    /// allocated before the entry that would name it is written, so a refused
    /// entry write is a create that must leave nothing behind -- no entry, and
    /// no cluster charged for the file that was never created.
    #[test]
    fn a_create_whose_entry_write_is_refused_leaves_no_entry_and_no_cluster() {
        let (mut fs, fault) = stage_volume();
        let before = free_clusters(&mut fs.vol);

        // The first data write of a create is the directory entry.
        fault.arm_exact(Medium::Data, &[0]);
        assert!(
            fs.open(&p("/NODIR.TXT"), OpenFlags::CREATE).is_err(),
            "a create whose entry write is refused must fail"
        );
        fault.disarm();

        assert!(
            fs.vol
                .find_in_dir(2, &encode_83("NODIR.TXT").unwrap())
                .is_err(),
            "no entry may name a file that was not created"
        );
        assert_eq!(
            free_clusters(&mut fs.vol),
            before,
            "the eager cluster is given back when the entry that would name it cannot be written"
        );
    }

    /// **The same create, with the give-back refused.** The residue is one
    /// allocated cluster that no entry names -- a leak, and the one directory
    /// failure this change cannot repair. It is asserted so that the claim
    /// stays honest: `make_new_file` is best-effort, exactly like `grow_to`.
    ///
    /// **Characterisation, not requirement.** See the note on
    /// `a_give_back_the_medium_refuses_strands_the_cluster_and_is_recorded_as_such`.
    #[test]
    fn a_create_whose_give_back_is_refused_strands_its_cluster() {
        let (mut fs, fault) = stage_volume();
        let before = free_clusters(&mut fs.vol);

        let fat_now = fault.attempted(Medium::Fat);
        fault.arm_exact(Medium::Data, &[0]); // the entry write fails
                                             // `alloc_cluster` writes one sector per FAT copy, so the give-back
                                             // starts an entry -- two sectors -- later.
        fault.arm_exact(Medium::Fat, &[fat_now + FAT_SECTORS_PER_ENTRY]);
        assert!(fs.open(&p("/STRAND.TXT"), OpenFlags::CREATE).is_err());
        fault.disarm();

        assert!(
            fs.vol
                .find_in_dir(2, &encode_83("STRAND.TXT").unwrap())
                .is_err(),
            "still no entry -- the create failed"
        );
        assert_eq!(
            free_clusters(&mut fs.vol),
            before - 1,
            "a give-back the medium refused leaves the eager cluster allocated"
        );
    }

    /// **Free-space accounting is the FAT; the FSInfo fields mirror it.** Every
    /// count above is read from the FAT tables, and the FSInfo sector's two
    /// fields are kept in step with that same map (seeded at mount, moved at
    /// each copy-0 commit in `set_fat_entry`, written at flush), so the counts
    /// above stay usable as evidence and the on-disk hint cannot disagree with
    /// the FAT within a session.
    #[test]
    fn the_fsinfo_fields_track_the_fat_across_alloc_free_and_flush() {
        let (mut fs, fault) = stage_volume();
        let (first, _) = seed_one_cluster_file(&mut fs, "HINT.TXT");
        let before = free_clusters(&mut fs.vol);

        // A refused link, rolled back, then a real close: the flush path runs
        // and the hint is rewritten.
        let fat_now = fault.attempted(Medium::Fat);
        fault.arm_exact(Medium::Fat, &[fat_now + FAT_SECTORS_PER_ENTRY]);
        let h = fs
            .open(&p("/HINT.TXT"), OpenFlags::READ_WRITE)
            .expect("open");
        fs.seek(h, SeekFrom::End(0)).expect("seek");
        assert!(fs.write(h, &[0x22u8; 1024]).is_err());
        fs.close(h).expect("close writes the hint and the barrier");
        fault.disarm();

        assert_eq!(free_clusters(&mut fs.vol), before);
        assert_eq!(fs.vol.chain_len(first).unwrap(), 1);

        // The hint sector now carries the real next-free and free-count, and
        // both equal what the FAT says.
        let (nf, fc) = fsinfo_fields(&mut fs.vol);
        assert_eq!(nf, fs.vol.next_free_hint, "next-free is the in-memory hint");
        assert!(
            nf >= 2 && (nf as u64) < fs.vol.cluster_budget().unwrap(),
            "next-free names a real cluster: {nf}"
        );
        assert_eq!(
            fc,
            free_clusters(&mut fs.vol),
            "free-count equals the FAT scan, so it cannot disagree with the map"
        );
        assert_eq!(fc, before, "the seeded file is the only cluster taken");
    }

    /// Overwrite the FSInfo sector's two hint fields in a fixture image. The
    /// fixtures always put FSInfo at sector 1 (byte offset 512).
    fn set_fsinfo_fields(dev: &mut aios_storage_block::MemoryBlock, next_free: u32, free_count: u32) {
        let f = 512usize;
        // Spec layout: FSI_Free_Count at 488, FSI_Nxt_Free at 492.
        dev.bytes_mut()[f + 488..f + 492].copy_from_slice(&free_count.to_le_bytes());
        dev.bytes_mut()[f + 492..f + 496].copy_from_slice(&next_free.to_le_bytes());
    }

    /// Read the FSInfo sector's two hint fields back through the volume.
    /// Returns `(next_free, free_count)` in that order.
    fn fsinfo_fields(vol: &mut FatVol) -> (u32, u32) {
        let sec = vol
            .read_raw_sector(vol.bpb().fs_info_sector as u64)
            .expect("hint sector");
        (
            u32::from_le_bytes([sec[492], sec[493], sec[494], sec[495]]), // FSI_Nxt_Free
            u32::from_le_bytes([sec[488], sec[489], sec[490], sec[491]]), // FSI_Free_Count
        )
    }

    #[test]
    fn mount_seeds_the_hint_and_count_from_a_valid_fsinfo() {
        let mut dev = format_with_reserved(2, 1024, 4);
        set_fsinfo_fields(&mut dev, 100, 500);
        let mut fs = open_dev(dev);
        assert_eq!(
            fs.vol.next_free_hint, 100,
            "the FSInfo next-free seeds the mount hint"
        );
        assert_eq!(fs.vol.free_count, Some(500), "and the free count too");
        // The first alloc starts at the hint, handing out cluster 100 without
        // scanning from cluster 2, and the loaded count moves with it.
        assert_eq!(fs.vol.alloc_cluster().unwrap(), 100);
        assert_eq!(fs.vol.free_count, Some(499), "the alloc decrements the loaded count");
    }

    /// The FSInfo field order is pinned against the FAT32 spec itself, not
    /// against our own `format()`: the sector below is built byte by byte
    /// with the spec's offsets (lead 0x41615252 @ 0, struct 0x61417272 @
    /// 484, FSI_Free_Count @ 488, FSI_Nxt_Free @ 492, trail 0xAA550000 @
    /// 508), so a swapped implementation cannot pass just by being
    /// self-consistent with itself.
    #[test]
    fn fsinfo_field_offsets_follow_the_spec_layout() {
        let mut dev = format_with_reserved(2, 1024, 4);
        // Hand-build the FSInfo sector (sector 1, byte offset 512) exactly
        // as the FAT32 spec lays it out.
        let f = 512usize;
        let sec = &mut dev.bytes_mut()[f..f + 512];
        sec.fill(0);
        sec[0..4].copy_from_slice(&0x4161_5252u32.to_le_bytes()); // lead signature
        sec[484..488].copy_from_slice(&0x6141_7272u32.to_le_bytes()); // struct signature
        sec[488..492].copy_from_slice(&500u32.to_le_bytes()); // FSI_Free_Count
        sec[492..496].copy_from_slice(&100u32.to_le_bytes()); // FSI_Nxt_Free
        sec[508..512].copy_from_slice(&0xAA55_0000u32.to_le_bytes()); // trail signature

        let mut fs = open_dev(dev);
        assert_eq!(fs.vol.next_free_hint, 100, "FSI_Nxt_Free at 492 seeds the hint");
        assert_eq!(
            fs.vol.free_count,
            Some(500),
            "FSI_Free_Count at 488 seeds the count"
        );
        assert_eq!(fs.vol.alloc_cluster().unwrap(), 100);
        assert_eq!(fs.vol.free_count, Some(499));
        fs.vol.flush().unwrap();

        // And flush writes the same layout back: count at 488, next-free at
        // 492, checked as raw device bytes.
        let fsinfo = fs.vol.bpb().fs_info_sector as u64;
        let sec = fs.vol.read_raw_sector(fsinfo).unwrap();
        assert_eq!(le_u32(&sec, 488), 499, "FSI_Free_Count lives at 488");
        assert_eq!(le_u32(&sec, 492), 101, "FSI_Nxt_Free lives at 492");
    }

    #[test]
    fn mount_rejects_out_of_range_and_unknown_fsinfo_fields() {
        // next-free past the data region and free-count 0xFFFFFFFF (unknown)
        // both fall back to the no-hint defaults.
        let mut dev = format_with_reserved(2, 1024, 4);
        set_fsinfo_fields(&mut dev, 5000, 0xFFFF_FFFF);
        let mut fs = open_dev(dev);
        assert_eq!(fs.vol.next_free_hint, 2);
        assert_eq!(fs.vol.free_count, None);
        assert_eq!(
            fs.vol.alloc_cluster().unwrap(),
            3,
            "the scan starts from 2, as without a hint"
        );

        // A free count larger than the data region is not a count either.
        let mut dev = format_with_reserved(2, 1024, 4);
        set_fsinfo_fields(&mut dev, 2, 99_999);
        let fs = open_dev(dev);
        assert_eq!(fs.vol.next_free_hint, 2);
        assert_eq!(fs.vol.free_count, None);

        // And a sector without the FSInfo signatures is not an FSInfo sector.
        let mut dev = format_with_reserved(2, 1024, 4);
        dev.bytes_mut()[512] = 0; // break the lead signature
        let fs = open_dev(dev);
        assert_eq!(fs.vol.next_free_hint, 2);
        assert_eq!(fs.vol.free_count, None);
    }

    #[test]
    fn alloc_free_and_flush_keep_the_fsinfo_fields_in_step_across_a_remount() {
        let dev = SharedMem(std::sync::Arc::new(std::sync::Mutex::new(format_with_reserved(
            2, 64, 4,
        ))));
        let mut fs = FatFilesystem::open(Box::new(dev.clone())).expect("mount");
        // Fixture FSInfo: next_free = 2, free count = cluster_count - 1 = 63.
        assert_eq!(fs.vol.next_free_hint, 2);
        assert_eq!(fs.vol.free_count, Some(63));

        let (first, _) = seed_one_cluster_file(&mut fs, "A.TXT"); // allocs cluster 3
        assert_eq!(first, 3);
        assert_eq!(fs.vol.free_count, Some(62), "the alloc decremented the count");
        assert_eq!(fs.vol.next_free_hint, 4);

        // close ran the flush, so a fresh mount reads the written fields back.
        let mut remounted = FatFilesystem::open(Box::new(dev.clone())).expect("remount");
        assert_eq!(remounted.vol.next_free_hint, 4, "the flushed hint is read at mount");
        assert_eq!(remounted.vol.free_count, Some(62), "and so is the flushed count");
        assert_eq!(
            remounted.vol.alloc_cluster().unwrap(),
            4,
            "the first alloc after the remount starts at the hint"
        );

        // Freeing gives the cluster back: both fields return to the values the
        // seeded file left, and the next flush writes them again.
        remounted.vol.free_chain(4).unwrap();
        assert_eq!(remounted.vol.free_count, Some(62), "the free undid the alloc");
        assert_eq!(remounted.vol.next_free_hint, 4, "and the hint dropped to it");
        remounted.vol.flush().unwrap();
        assert_eq!(fsinfo_fields(&mut remounted.vol), (4, 62));

        let mut again = FatFilesystem::open(Box::new(dev)).expect("second remount");
        assert_eq!(again.vol.next_free_hint, 4);
        assert_eq!(again.vol.free_count, Some(62));
        assert_eq!(again.vol.alloc_cluster().unwrap(), 4);
    }

    #[test]
    fn an_unknown_fsinfo_count_stays_unknown_but_next_free_is_written() {
        let mut dev = format_with_reserved(2, 64, 4);
        set_fsinfo_fields(&mut dev, 7, 0xFFFF_FFFF);
        let mut fs = open_dev(dev);
        assert_eq!(fs.vol.next_free_hint, 7);
        assert_eq!(fs.vol.free_count, None, "0xFFFFFFFF is unknown, not a count");
        assert_eq!(fs.vol.alloc_cluster().unwrap(), 7);
        fs.vol.flush().unwrap();
        let (nf, fc) = fsinfo_fields(&mut fs.vol);
        assert_eq!(nf, 8, "next-free is the real hint");
        assert_eq!(
            fc, 0xFFFF_FFFF,
            "an unknown count is written back as unknown, not as a stale number"
        );
    }

    #[test]
    fn the_first_alloc_after_mount_reads_no_fat_sector_below_the_hint() {
        let mut dev = format_with_reserved(2, 1024, 4);
        set_fsinfo_fields(&mut dev, 200, 1023);
        let dev = Logged::new(dev);
        let log = dev.log.clone();
        let mut fs = FatFilesystem::open(Box::new(dev)).expect("mount");
        assert_eq!(fs.vol.next_free_hint, 200);
        let fat0 = fs.vol.bpb().reserved_sectors as u64; // 4: first sector of FAT copy 0
        let mark = log.lock().unwrap().len();
        assert_eq!(fs.vol.alloc_cluster().unwrap(), 200);
        let reads: Vec<u64> = log.lock().unwrap()[mark..]
            .iter()
            .filter(|(op, _)| *op == b'r')
            .map(|(_, lba)| *lba)
            .collect();
        assert!(
            reads.iter().all(|&lba| lba != fat0),
            "no read of the FAT sector holding clusters 2..127: {reads:?}"
        );
        assert!(
            reads.contains(&(fat0 + 1)),
            "the hint's own FAT sector was read instead: {reads:?}"
        );
    }

    // ── The capacity accountant, and a measurement that was not one ────────
    //
    // Every count above is graded against `FatVol::free_clusters`, which reads
    // the allocation map directly. That is the right *instrument*, but it is
    // not by itself a *cross-check*: a before/after comparison taken through
    // one counter cannot see a bug that counter has on both sides. The cases
    // here are that cross-check, and the first of them is why this section
    // exists at all.

    /// `free_clusters_wdata` from `kernel/src/ipctest.rs`, replayed against
    /// this library exactly as it is written there: clear the scratch name,
    /// create, seed the count at **1** for the cluster `make_new_file`
    /// allocates eagerly, add one per accepted write, then delete.
    ///
    /// It is reproduced here so its number can be put beside
    /// [`FatVol::free_clusters`] on the *same* volume. A measurement that is
    /// never compared with the allocation map is a number, not evidence.
    fn guest_helper_count(fs: &mut FatFilesystem) -> u32 {
        let _ = fs.remove(&p("/CAP.BIN"));
        let h = match fs.open(&p("/CAP.BIN"), OpenFlags::CREATE) {
            Ok(h) => h,
            Err(_) => return 0,
        };
        let buf = [0u8; 1024];
        let mut clusters = 1u32;
        while clusters < 1024 {
            match fs.write(h, &buf) {
                Ok(1024) => clusters += 1,
                _ => break,
            }
        }
        let _ = fs.close(h);
        let _ = fs.remove(&p("/CAP.BIN"));
        clusters
    }

    /// The same fill, counted so that it cannot be off: clear the scratch name
    /// and *prove* it clear, take no seed, and count only the writes the
    /// volume accepted.
    ///
    /// `n` accepted one-cluster writes leave a file of `n` clusters, and a
    /// file filled until the volume refused owns exactly the clusters that
    /// were free -- so `n` is the free count. This is the algorithm the guest
    /// patch uses, and the host proof that it is right.
    fn corrected_count(fs: &mut FatFilesystem) -> u32 {
        let _ = fs.remove(&p("/CAP.BIN"));
        // `create_for_write` is CREATE, never truncate. If the name survived,
        // the create below would *open* the residue and the fill would start
        // from a file that already owns clusters, so "the name is gone" is
        // part of the measurement rather than housekeeping before it.
        assert!(
            fs.open(&p("/CAP.BIN"), OpenFlags::READ).is_err(),
            "the scratch name must be clear before the fill starts"
        );
        let h = match fs.open(&p("/CAP.BIN"), OpenFlags::CREATE) {
            Ok(h) => h,
            // No cluster to hand out. This is the *only* error that may be
            // read as a count: any other reason the create could fail -- the
            // medium, the geometry, the path -- is not a statement about
            // space, and reporting it as "zero free" would name the wrong
            // cause.
            Err(VfsError::NoSpace) => return 0,
            Err(e) => panic!("the scratch create failed for a reason that is not space: {e:?}"),
        };
        let buf = [0u8; 1024];
        let mut clusters = 0u32;
        while clusters < 1024 {
            match fs.write(h, &buf) {
                Ok(1024) => clusters += 1,
                _ => break,
            }
        }
        let _ = fs.close(h);
        fs.remove(&p("/CAP.BIN"))
            .expect("the measurement must put back what it took");
        clusters
    }

    /// Free clusters counted straight out of the FAT **bytes** in the image:
    /// no library accessor, no `fat_cache`. A second route to the same number
    /// rather than a second copy of the same code -- a cache that went stale
    /// moves one and not the other, and an entry/exit check would see neither.
    fn free_by_raw_image(
        shared: &std::sync::Arc<std::sync::Mutex<aios_storage_block::MemoryBlock>>,
    ) -> u32 {
        let dev = shared.lock().expect("shared");
        let b = dev.bytes();
        let ss = u16::from_le_bytes([b[11], b[12]]) as usize;
        let spc = b[13] as usize;
        let reserved = u16::from_le_bytes([b[14], b[15]]) as usize;
        let fat_size = le_u32(b, 36) as usize;
        let total = le_u32(b, 32) as usize;
        let top = (total - (reserved + 2 * fat_size)) / spc + 2;
        let fat0 = reserved * ss;
        let mut free = 0u32;
        for c in 2..top {
            let o = fat0 + c * 4;
            if u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]) & 0x0FFF_FFFF == 0 {
                free += 1;
            }
        }
        free
    }

    /// **The guest helper overcounts by one, and no entry/exit check can see
    /// it.** `make_new_file` allocates a file's first cluster eagerly, so the
    /// helper seeds its count at 1 -- but the *first* write allocates nothing:
    /// `grow_to` is asked for one cluster, the file already owns one, and the
    /// shortfall is zero. The counter advances anyway, so the total is the
    /// true free count plus one.
    ///
    /// This is the concrete instance of the failure the cross-check exists
    /// for. `write.disk_full` compares a `before` and an `after` that both
    /// come from this helper, so both are wrong by the same one and
    /// `after == before` holds while neither number is the free count.
    #[test]
    fn the_guest_helper_overcounts_free_clusters_by_one() {
        let dev = format(2, 64);
        let shared = std::sync::Arc::new(std::sync::Mutex::new(dev));
        let mut fs = FatFilesystem::open(Box::new(SharedMem(shared.clone()))).unwrap();

        let truth = free_clusters(&mut fs.vol);
        assert_eq!(
            truth, 63,
            "pristine fixture: 64 clusters, the root owns one"
        );

        let measured = guest_helper_count(&mut fs);
        assert_eq!(
            measured,
            truth + 1,
            "the helper reports one more cluster than the volume has"
        );
        assert_eq!(
            free_clusters(&mut fs.vol),
            truth,
            "and the volume is back where it started: the count is wrong, the volume is not"
        );
    }

    /// The corrected fill, graded against the map on a volume that is empty,
    /// nearly full, and completely full -- the three states the guest case
    /// actually runs in.
    #[test]
    fn counting_accepted_writes_agrees_with_the_allocation_map() {
        let dev = format(2, 64);
        let shared = std::sync::Arc::new(std::sync::Mutex::new(dev));

        for leave in [63u32, 3, 1, 0] {
            let mut fs = FatFilesystem::open(Box::new(SharedMem(shared.clone()))).unwrap();
            if leave < 63 {
                fill_until(&mut fs.vol, leave);
            }
            assert_eq!(
                corrected_count(&mut fs),
                leave,
                "a volume with {leave} free clusters must measure as {leave}"
            );
            assert_eq!(
                free_clusters(&mut fs.vol),
                leave,
                "and the measurement must hand the volume back as it found it"
            );
        }
    }

    /// **Two independent routes to the free count.** `FatVol::free_clusters`
    /// reads the map through `fat_entry`'s sector cache; `free_by_raw_image`
    /// decodes the FAT bytes straight out of the image. They are compared in
    /// every state a caller can be in, because a count that is only ever
    /// checked against itself is not checked at all.
    #[test]
    fn the_accountant_agrees_with_a_decode_of_the_raw_image() {
        let dev = format(2, 64);
        let shared = std::sync::Arc::new(std::sync::Mutex::new(dev));

        for leave in [63u32, 3, 1, 0] {
            let mut fs = FatFilesystem::open(Box::new(SharedMem(shared.clone()))).unwrap();
            if leave < 63 {
                fill_until(&mut fs.vol, leave);
            }
            assert_eq!(
                (
                    fs.vol.free_clusters().expect("cached read"),
                    free_by_raw_image(&shared)
                ),
                (leave, leave),
                "the accountant and a raw decode of the FAT must agree at {leave} free"
            );
        }
    }

    /// **"Full" and "broken" are different answers, and the library now says
    /// which.** `alloc_cluster` used to return `Io` for both, so a caller had
    /// no way to tell an exhausted volume from a medium whose free clusters
    /// were merely unknown -- and a probe that read the second as the first
    /// announced "no free cluster" about a volume it had failed to examine.
    ///
    /// Three states, three answers, none of them inferred from a failure.
    #[test]
    fn a_full_volume_says_no_space_and_an_unreadable_one_says_io() {
        // Room.
        let dev = format(2, 64);
        let shared = std::sync::Arc::new(std::sync::Mutex::new(dev));
        let mut fs = FatFilesystem::open(Box::new(SharedMem(shared.clone()))).unwrap();
        assert!(fs.vol.alloc_cluster().is_ok(), "a pristine volume has room");

        // No room.
        let dev = format(2, 64);
        let shared = std::sync::Arc::new(std::sync::Mutex::new(dev));
        let mut fs = FatFilesystem::open(Box::new(SharedMem(shared.clone()))).unwrap();
        fill_until(&mut fs.vol, 0);
        assert_eq!(
            fs.vol.alloc_cluster(),
            Err(VfsError::NoSpace),
            "an exhausted volume is a statement about space, not a device fault"
        );
        assert_eq!(fs.vol.free_clusters(), Ok(0), "and the map agrees");

        // A FAT that will not read. `format(2, 64)` puts FAT copy 0 on LBA 1.
        let dev = format(2, 64);
        let inner = SharedMem(std::sync::Arc::new(std::sync::Mutex::new(dev)));
        let mut fs = FatFilesystem::open(Box::new(FailShared {
            inner: inner.clone(),
            fail: std::sync::Arc::new(std::sync::Mutex::new(vec![1])),
            fail_write: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            fail_flush: false,
        }))
        .expect("mounting reads the BPB, not the FAT");
        assert_eq!(
            fs.vol.alloc_cluster(),
            Err(VfsError::Io),
            "a FAT that will not read is not an exhausted volume"
        );
        assert_eq!(
            fs.vol.free_clusters(),
            Err(VfsError::Io),
            "and the count must be refused, never reported as zero"
        );
    }

    /// **A refused write is local.** The fault matrix above checks what a
    /// failed operation costs the *volume*; this checks what it costs
    /// everything else on it. A rollback that restored the right number of
    /// clusters by freeing somebody else's chain would pass every count in
    /// this module and fail here.
    #[test]
    fn a_refused_write_leaves_every_unrelated_file_untouched() {
        let (mut fs, fault) = stage_volume();
        let (a_first, _) = seed_one_cluster_file(&mut fs, "A.TXT");
        let (b_first, _) = seed_one_cluster_file(&mut fs, "B.TXT");
        let b_bytes = read_back(&mut fs, "B.TXT");
        assert_eq!(b_bytes, vec![0x11u8; 1024]);
        let free_before = free_clusters(&mut fs.vol);

        let fat_now = fault.attempted(Medium::Fat);
        fault.arm_exact(Medium::Fat, &[fat_now + FAT_SECTORS_PER_ENTRY]);
        let h = fs.open(&p("/A.TXT"), OpenFlags::READ_WRITE).expect("open");
        fs.seek(h, SeekFrom::End(0)).expect("seek");
        assert!(fs.write(h, &[0x22u8; 1024]).is_err(), "the link is refused");
        let _ = fs.close(h);
        fault.disarm();

        assert_eq!(
            read_back(&mut fs, "B.TXT"),
            b_bytes,
            "B's bytes are its own"
        );
        assert_eq!(fs.vol.chain_len(b_first).unwrap(), 1, "B's chain");
        let (_, _, b_size, _) = fs
            .vol
            .find_in_dir(2, &encode_83("B.TXT").unwrap())
            .expect("B's entry");
        assert_eq!(b_size, 1024, "B's published length");
        assert_eq!(
            fs.vol.chain_len(a_first).unwrap(),
            1,
            "and A is where it was"
        );
        assert_eq!(free_clusters(&mut fs.vol), free_before, "the volume");
    }

    /// Fill the root directory's single 1024-byte cluster, so the next append
    /// has to grow the chain. 32 entries is one cluster at 32 bytes each.
    fn fill_root_dir(fs: &mut FatFilesystem) {
        for i in 0..32u32 {
            let short = encode_83(&format!("F{i:05}.TXT")).expect("short name");
            fs.vol
                .append_dir_entry(2, &make_entry(&short, 0x20, 0, 0))
                .expect("filler entry");
        }
    }

    /// **A create that grows the directory and then fails must cost the volume
    /// nothing.** `append_dir_entry` grows the directory's own chain when it
    /// has no free slot. Before this rollback existed, a refused entry write
    /// into that new cluster left it linked and zeroed: not *stranded* the way
    /// a refused give-back strands one -- it was usable directory space -- but
    /// capacity the caller never asked for. On the 64-cluster writable fixture
    /// that is 1.6% of the volume per failed create, and the guest's capacity
    /// sequence performs exactly this create against a nearly-full volume.
    ///
    /// The rollback is deliberately narrow: only the cluster *this call*
    /// linked in goes back, and the directory returns to its pre-call length.
    /// Nothing the directory already owned is touched, which is what the
    /// filler-survival loop at the end pins.
    ///
    /// **Negative control, run and recorded.** Neutralising `undo_dir_growth`
    /// makes this test fail on the `chain_len == 1` assertion, which reads 2 --
    /// the directory keeps the cluster it grew into. That assertion panics
    /// first, so the free-count assertion below it is not reached in that run;
    /// it is the same cluster, so it would read `free_before - 1`. Run by hand
    /// rather than asserted here: a test cannot remove the repair it tests.
    #[test]
    fn a_create_that_grows_the_directory_and_then_fails_gives_the_growth_back() {
        let (mut fs, fault) = stage_volume();
        fill_root_dir(&mut fs);
        assert_eq!(
            fs.vol.chain_len(2).unwrap(),
            1,
            "the root is still one cluster"
        );
        let free_before = free_clusters(&mut fs.vol);

        // The create: allocate the file's cluster, grow the directory, then
        // refuse the entry write into the new directory cluster. The growth's
        // blank-cluster write is two data sectors; the entry is the next one.
        let data_now = fault.attempted(Medium::Data);
        fault.arm_exact(Medium::Data, &[data_now + DATA_SECTORS_PER_CLUSTER]);
        assert!(
            fs.open(&p("/NEW.TXT"), OpenFlags::CREATE).is_err(),
            "a create whose entry write is refused must fail"
        );
        fault.disarm();

        assert!(
            fs.vol
                .find_in_dir(2, &encode_83("NEW.TXT").unwrap())
                .is_err(),
            "no entry may name a file that was not created"
        );
        assert_eq!(
            fs.vol.chain_len(2).unwrap(),
            1,
            "the directory must not keep the cluster it grew into"
        );
        assert_eq!(
            free_clusters(&mut fs.vol),
            free_before,
            "so the volume must not pay for a create that never happened"
        );
        // The rollback took back the growth, not anything the directory was
        // already using: every filler entry the root owned before the call is
        // still resolvable by name.
        for i in 0..32u32 {
            let short = encode_83(&format!("F{i:05}.TXT")).expect("short name");
            assert!(
                fs.vol.find_in_dir(2, &short).is_ok(),
                "filler {i} must survive the rollback"
            );
        }
    }

    /// The growth's *other* failure arm: the new directory cluster is linked,
    /// but the write that would blank it is refused, so the entry write never
    /// runs. Same rollback, reached from the other side.
    #[test]
    fn a_directory_growth_whose_blank_write_is_refused_gives_the_cluster_back() {
        let (mut fs, fault) = stage_volume();
        fill_root_dir(&mut fs);
        let free_before = free_clusters(&mut fs.vol);

        // The first data sector of the blanking write, refused.
        let data_now = fault.attempted(Medium::Data);
        fault.arm_exact(Medium::Data, &[data_now]);
        assert!(
            fs.open(&p("/NEW.TXT"), OpenFlags::CREATE).is_err(),
            "a create whose directory-blanking write is refused must fail"
        );
        fault.disarm();

        assert!(
            fs.vol
                .find_in_dir(2, &encode_83("NEW.TXT").unwrap())
                .is_err(),
            "no entry may name a file that was not created"
        );
        assert_eq!(
            fs.vol.chain_len(2).unwrap(),
            1,
            "the directory must not keep the cluster it grew into"
        );
        assert_eq!(
            free_clusters(&mut fs.vol),
            free_before,
            "the volume must not pay for a create that never happened"
        );
    }

    /// The growth's *third* failure arm, and the one that was leaking even
    /// before the rollback above existed: `alloc_cluster` marks the new
    /// cluster end-of-chain, so between the allocation and the link it is
    /// allocated and reachable from nothing. If the link is refused, the
    /// directory never grows -- and without the give-back the cluster is
    /// stranded. This mirrors the arm `grow_to` has always had.
    ///
    /// **Why this drives `append_dir_entry` directly.** Through `open` the
    /// link is the *third* FAT-writing step -- the file's eager cluster, then
    /// the directory's growth, then the link -- so the ordinal that reaches
    /// this arm depends on `make_new_file`'s internals. An earlier version of
    /// this test armed the second write instead, passed with the repair and
    /// without it, and so proved nothing. Calling the directory primitive
    /// isolates the growth to one allocation and one link, which puts the link
    /// unambiguously at `FAT_SECTORS_PER_ENTRY`.
    ///
    /// **Negative control, run and recorded.** Neutralising `undo_dir_growth`
    /// makes this test fail on the free count, which reads `free_before - 1`
    /// (62 against 63 on this fixture): the cluster the refused link stranded
    /// is never given back. Run by hand rather than asserted here -- a test
    /// cannot remove the repair it tests.
    #[test]
    fn a_directory_growth_whose_link_is_refused_gives_the_cluster_back() {
        let (mut fs, fault) = stage_volume();
        fill_root_dir(&mut fs);
        let free_before = free_clusters(&mut fs.vol);
        let entry = make_entry(&encode_83("NEW.TXT").unwrap(), 0x20, 0, 0);

        // `alloc_cluster` writes one sector per FAT copy, so the link is the
        // next entry and starts `FAT_SECTORS_PER_ENTRY` ordinals later. Copy 0
        // is written first, so this refuses the link before either copy has it.
        let fat_now = fault.attempted(Medium::Fat);
        fault.arm_exact(Medium::Fat, &[fat_now + FAT_SECTORS_PER_ENTRY]);
        assert!(
            fs.vol.append_dir_entry(2, &entry).is_err(),
            "a directory growth whose link is refused must fail"
        );
        fault.disarm();

        assert_eq!(
            fs.vol.chain_len(2).unwrap(),
            1,
            "the link was refused, so the directory never grew"
        );
        assert_eq!(
            free_clusters(&mut fs.vol),
            free_before,
            "and the cluster the refused link stranded must be given back"
        );
    }

    /// **The same growth, refused on the *second* FAT copy.** `set_fat_entry`
    /// writes FAT0 and then FAT1, so by the time this refusal lands the
    /// directory has already grown: FAT0 holds the link. The give-back
    /// therefore has to *unlink* before it frees, and `chain_len` is the
    /// assertion that says so -- a give-back that only freed would leave the
    /// directory pointing at a cluster the allocation map calls free.
    ///
    /// This is the case that makes the unlink-before-free ordering in
    /// `undo_dir_growth` load-bearing rather than decorative.
    ///
    /// **Negative control, run and recorded.** Neutralising `undo_dir_growth`
    /// fails this test on `chain_len`, which reads 2 -- FAT0's link is never
    /// taken back. Run by hand rather than asserted here.
    #[test]
    fn a_directory_growth_whose_second_fat_copy_is_refused_unlinks_before_freeing() {
        let (mut fs, fault) = stage_volume();
        fill_root_dir(&mut fs);
        let free_before = free_clusters(&mut fs.vol);
        let entry = make_entry(&encode_83("NEW.TXT").unwrap(), 0x20, 0, 0);

        let fat_now = fault.attempted(Medium::Fat);
        fault.arm_exact(Medium::Fat, &[fat_now + FAT_SECTORS_PER_ENTRY + 1]);
        assert!(
            fs.vol.append_dir_entry(2, &entry).is_err(),
            "a directory growth whose second FAT copy is refused must fail"
        );
        fault.disarm();

        assert_eq!(
            fs.vol.chain_len(2).unwrap(),
            1,
            "the give-back must unlink the cluster FAT0 already linked"
        );
        assert_eq!(
            free_clusters(&mut fs.vol),
            free_before,
            "and free it, not merely unlink it"
        );
    }

    /// **A directory create that is refused must cost the volume nothing.**
    /// `make_new_file` gives its eager cluster back when the entry that would
    /// name it cannot be written; `make_dir` did not, so a refused
    /// `create_dir` left an allocated cluster that nothing pointed at -- the
    /// same defect class this whole change is about, one call site over.
    ///
    /// Both ways it can fail are checked, because they fail at different
    /// points: the blank cluster the new directory needs cannot be written,
    /// and the entry that would name it cannot be.
    #[test]
    fn a_refused_directory_create_gives_its_cluster_back() {
        // The blank cluster's own write is refused.
        let (mut fs, fault) = stage_volume();
        let before = free_clusters(&mut fs.vol);
        let data_now = fault.attempted(Medium::Data);
        fault.arm_exact(Medium::Data, &[data_now]);
        assert!(
            fs.create_dir(&p("/NEWDIR")).is_err(),
            "a directory whose first cluster cannot be written must not be created"
        );
        fault.disarm();
        assert!(
            fs.vol
                .find_in_dir(2, &encode_83("NEWDIR").unwrap())
                .is_err(),
            "no entry may name a directory that was not created"
        );
        assert_eq!(
            free_clusters(&mut fs.vol),
            before,
            "the cluster the refused directory create took must be given back"
        );

        // The entry write is refused instead, after the blank cluster landed.
        let (mut fs, fault) = stage_volume();
        let before = free_clusters(&mut fs.vol);
        let data_now = fault.attempted(Medium::Data);
        fault.arm_exact(Medium::Data, &[data_now + DATA_SECTORS_PER_CLUSTER]);
        assert!(fs.create_dir(&p("/NEWDIR")).is_err());
        fault.disarm();
        assert!(fs
            .vol
            .find_in_dir(2, &encode_83("NEWDIR").unwrap())
            .is_err());
        assert_eq!(
            free_clusters(&mut fs.vol),
            before,
            "the cluster must be given back when the entry that would name it cannot be written"
        );
    }

    /// **A delete whose chain-free is refused retires the name, leaks the
    /// space, and says so.** `remove` tombstones the entry first and frees the
    /// chain second, and that order is not negotiable: freeing first would
    /// leave a live entry pointing at clusters the allocator could hand to
    /// another file. The cost is that a refused free leaves the file gone and
    /// its clusters allocated.
    ///
    /// What this test pins is that the caller is *told which of those two
    /// things happened*. `RemoveRefused` would read as "the file is still
    /// there", which is false; so the refusal gets
    /// [`VfsError::CleanupFailed`], and the assertions below hold the two
    /// halves of that claim apart: the namespace half (the name is gone, a
    /// repeat attempt answers `NotFound`) and the capacity half (the clusters
    /// are still allocated, and a fresh mount over the same bytes still sees
    /// them).
    ///
    /// The leak is **not** rolled back, and cannot be: un-retiring the name to
    /// "undo" the delete would recreate exactly the dangling visible reference
    /// the ordering rule exists to prevent. See
    /// `docs/STORAGE_CLEANUP_BOUNDARY.md`.
    #[test]
    fn a_delete_whose_chain_free_is_refused_retires_the_name_and_leaks_the_space() {
        let (mut fs, fault) = stage_volume();
        let (gone_first, _) = seed_one_cluster_file(&mut fs, "GONE.TXT");
        let (keep_first, _) = seed_one_cluster_file(&mut fs, "KEEP.TXT");
        let before = free_clusters(&mut fs.vol);

        // The tombstone is a data write; refuse every FAT write, which is
        // exactly the `free_chain` that would follow it.
        let fat_now = fault.attempted(Medium::Fat);
        fault.arm_from(Medium::Fat, fat_now);
        assert_eq!(
            fs.remove(&p("/GONE.TXT")).unwrap_err(),
            VfsError::CleanupFailed,
            "a delete whose chain could not be freed must say the name was \
             retired and the space was not reclaimed -- not that the delete \
             was refused"
        );
        fault.disarm();

        // Namespace half: the file is gone, and the caller's own vocabulary
        // agrees -- a second attempt is `NotFound`, not another failure.
        assert!(
            fs.vol
                .find_in_dir(2, &encode_83("GONE.TXT").unwrap())
                .is_err(),
            "the name is retired -- the file is gone, whatever the error says"
        );
        assert_eq!(
            fs.remove(&p("/GONE.TXT")).unwrap_err(),
            VfsError::NotFound,
            "a repeat attempt finds no name to retire, so it cannot re-attempt \
             the free either: the leak is not self-healing"
        );

        // Capacity half: the cluster is still allocated and reachable from
        // nothing.
        assert_eq!(
            free_clusters(&mut fs.vol),
            before,
            "and its cluster is still marked allocated, reachable from nothing"
        );
        assert_eq!(
            fs.vol.chain_len(gone_first).unwrap(),
            1,
            "the stranded chain is intact"
        );

        // Reboot observation: a fresh mount over the same medium, every fault
        // disarmed. This is what the next boot reads, and it shows the leak is
        // durable rather than an artifact of the live handle.
        let medium = fault.inner.0.clone();
        let mut reborn = FatFilesystem::open(Box::new(SharedMem(medium.clone()))).unwrap();
        assert!(
            reborn
                .vol
                .find_in_dir(2, &encode_83("GONE.TXT").unwrap())
                .is_err(),
            "a fresh mount does not resolve the retired name either"
        );
        assert_eq!(
            free_by_raw_image(&medium),
            before,
            "and the FAT bytes it reads still mark the orphaned cluster allocated"
        );
        assert_eq!(
            reborn.vol.chain_len(gone_first).unwrap(),
            1,
            "so a fresh mount still walks the orphaned chain"
        );

        // The contrast that makes the previous assertions mean something: the
        // same delete, on a medium that answers, does return the cluster.
        fs.remove(&p("/KEEP.TXT"))
            .expect("a delete the medium answers succeeds");
        assert_eq!(
            free_clusters(&mut fs.vol),
            before + 1,
            "so the cluster the refused delete kept is one this volume could have had back"
        );
        assert!(
            fs.vol.chain_len(keep_first).is_err(),
            "KEEP's chain is gone"
        );
    }

    /// **A refused tombstone is the opposite fact from a refused free**, and
    /// the two must not arrive as the same error. Nothing has been given back
    /// and the name is still there, so this is a plain `Io` and a repeat
    /// attempt still finds the file.
    #[test]
    fn a_delete_whose_tombstone_is_refused_leaves_the_file_in_place() {
        let (mut fs, fault) = stage_volume();
        let (gone_first, size) = seed_one_cluster_file(&mut fs, "GONE.TXT");
        let before = free_clusters(&mut fs.vol);

        // The tombstone is the next data write; refuse it.
        let data_now = fault.attempted(Medium::Data);
        fault.arm_exact(Medium::Data, &[data_now]);
        assert_eq!(
            fs.remove(&p("/GONE.TXT")).unwrap_err(),
            VfsError::Io,
            "a delete whose tombstone never landed did nothing, and says so"
        );
        fault.disarm();

        assert!(
            fs.vol
                .find_in_dir(2, &encode_83("GONE.TXT").unwrap())
                .is_ok(),
            "the file is still fully present and fully named"
        );
        assert_eq!(
            fs.vol.chain_len(gone_first).unwrap(),
            1,
            "with its chain untouched"
        );
        assert_eq!(
            free_clusters(&mut fs.vol),
            before,
            "and nothing given back, because nothing was retired"
        );
        let (_, first, got_size, _) = fs
            .vol
            .find_in_dir(2, &encode_83("GONE.TXT").unwrap())
            .unwrap();
        assert_eq!(first, gone_first);
        assert_eq!(got_size, size, "the entry still carries its own length");

        // And the retry works, because the first attempt really did nothing.
        fs.remove(&p("/GONE.TXT")).expect("the retry succeeds");
        assert_eq!(
            free_clusters(&mut fs.vol),
            before + 1,
            "and returns the cluster"
        );
    }

    // ---- Q-20261012-0434: the three adopted Workbuddy repairs, tested against
    // this candidate's own bytes ----

    /// A device that records every sector **attempt**, read and write alike.
    ///
    /// `StageFault` counts writes only and `aios_storage_block::MemoryBlock`
    /// exposes no counters at all, so neither can answer the question these
    /// fixtures ask: "did this refusal touch the medium?" A refusal that issued
    /// one FAT read is not the same claim as one that issued none, and only a
    /// read-and-write log separates them.
    #[derive(Clone)]
    struct Logged {
        inner: SharedMem,
        log: std::sync::Arc<std::sync::Mutex<Vec<(u8, u64)>>>,
    }

    impl Logged {
        fn new(dev: aios_storage_block::MemoryBlock) -> Self {
            Self {
                inner: SharedMem(std::sync::Arc::new(std::sync::Mutex::new(dev))),
                log: Default::default(),
            }
        }

        /// An index into the log, taken *before* the operation under test.
        fn mark(&self) -> usize {
            self.log.lock().expect("log").len()
        }

        /// Every attempt since `m`, as `(kind, lba)`: `r` read, `w` write,
        /// `f` flush. A refusal that promises no I/O must leave this empty.
        fn attempts_since(&self, m: usize) -> Vec<(u8, u64)> {
            self.log.lock().expect("log")[m..].to_vec()
        }

        /// The whole image, for byte-level "nothing changed" assertions.
        fn medium(&self) -> Vec<u8> {
            self.inner.0.lock().expect("shared mem").bytes().to_vec()
        }
    }

    impl BlockDevice for Logged {
        fn info(&self) -> aios_storage_block::BlockInfo {
            self.inner.info()
        }
        fn read_sector(
            &mut self,
            lba: u64,
            out: &mut [u8],
        ) -> Result<(), aios_storage_block::BlockError> {
            self.log.lock().expect("log").push((b'r', lba));
            self.inner.read_sector(lba, out)
        }
        fn write_sector(
            &mut self,
            lba: u64,
            data: &[u8],
        ) -> Result<(), aios_storage_block::BlockError> {
            self.log.lock().expect("log").push((b'w', lba));
            self.inner.write_sector(lba, data)
        }
        fn flush(&mut self) -> Result<(), aios_storage_block::SyncError> {
            self.log.lock().expect("log").push((b'f', 0));
            self.inner.flush()
        }
    }

    /// A device that counts multi-sector `read` calls and single-sector
    /// `read_sector` calls separately.
    ///
    /// `Logged` records per-sector attempts, which is the right lens for
    /// "did this path touch the medium" — but on a device that batches (the
    /// virtio port after its `read` override, `MemoryBlock` likewise) one
    /// `read` call is ONE device request covering many sectors, so the
    /// per-sector log cannot show the request count that dominates large
    /// sequential reads. This wrapper counts both granularities: `batched`
    /// = (read-call count, sectors covered), `single` = read_sector calls.
    struct ReadCounter {
        inner: aios_storage_block::MemoryBlock,
        batched: std::sync::Arc<std::sync::atomic::AtomicU64>,
        batched_sectors: std::sync::Arc<std::sync::atomic::AtomicU64>,
        single: std::sync::Arc<std::sync::atomic::AtomicU64>,
    }

    impl ReadCounter {
        fn new(inner: aios_storage_block::MemoryBlock) -> (Self, ReadCounterProbe) {
            let batched = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
            let batched_sectors = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
            let single = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
            let probe = ReadCounterProbe {
                batched: batched.clone(),
                batched_sectors: batched_sectors.clone(),
                single: single.clone(),
            };
            (
                Self {
                    inner,
                    batched,
                    batched_sectors,
                    single,
                },
                probe,
            )
        }
    }

    #[derive(Clone)]
    struct ReadCounterProbe {
        batched: std::sync::Arc<std::sync::atomic::AtomicU64>,
        batched_sectors: std::sync::Arc<std::sync::atomic::AtomicU64>,
        single: std::sync::Arc<std::sync::atomic::AtomicU64>,
    }

    impl ReadCounterProbe {
        fn reset(&self) {
            use std::sync::atomic::Ordering;
            self.batched.store(0, Ordering::Relaxed);
            self.batched_sectors.store(0, Ordering::Relaxed);
            self.single.store(0, Ordering::Relaxed);
        }
        fn batched(&self) -> u64 {
            use std::sync::atomic::Ordering;
            self.batched.load(Ordering::Relaxed)
        }
        fn batched_sectors(&self) -> u64 {
            use std::sync::atomic::Ordering;
            self.batched_sectors.load(Ordering::Relaxed)
        }
        fn single(&self) -> u64 {
            use std::sync::atomic::Ordering;
            self.single.load(Ordering::Relaxed)
        }
    }

    impl BlockDevice for ReadCounter {
        fn info(&self) -> aios_storage_block::BlockInfo {
            self.inner.info()
        }
        fn read_sector(
            &mut self,
            lba: u64,
            out: &mut [u8],
        ) -> Result<(), aios_storage_block::BlockError> {
            use std::sync::atomic::Ordering;
            self.single.fetch_add(1, Ordering::Relaxed);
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
        fn read(
            &mut self,
            start: u64,
            buf: &mut [u8],
        ) -> Result<(), aios_storage_block::BlockError> {
            use std::sync::atomic::Ordering;
            let ss = self.info().sector_size as usize;
            self.batched.fetch_add(1, Ordering::Relaxed);
            self.batched_sectors
                .fetch_add((buf.len() / ss) as u64, Ordering::Relaxed);
            self.inner.read(start, buf)
        }
    }

    /// **A beyond-EOF write zero-fills the hole it publishes** -- and the zeros
    /// are on the medium before the length that describes them, so they survive
    /// close and a fresh mount.
    ///
    /// The fixture is built to be non-vacuous, which is the whole difficulty of
    /// testing a hole: `MemoryBlock::sized` is zero-filled, so a freshly
    /// allocated cluster already reads as zeros and a gap assertion would pass
    /// with or without the zeroing. So the gap is placed over bytes a previous
    /// tenant wrote -- `0xEE` -- by re-opening the same file with `TRUNCATE`,
    /// which zeroes the *length* while leaving the chain and its bytes in place.
    /// The assertion on the residue before the write is the anti-vacuity
    /// control: it says the gap is *not* zeros at that moment.
    #[test]
    fn a_beyond_eof_write_zeroes_the_hole_it_publishes_and_survives_remount() {
        const TENANT: u8 = 0xee;
        let shared = SharedMem(std::sync::Arc::new(std::sync::Mutex::new(format(2, 64))));

        let first = {
            let mut fs = FatFilesystem::open(Box::new(shared.clone())).expect("mount");
            let h = fs.open(&p("/GAP.TXT"), OpenFlags::CREATE).expect("create");
            assert_eq!(fs.write(h, &[TENANT; 3003]).unwrap(), 3003);
            fs.close(h).expect("close");
            let (_, first, size, _) = fs
                .vol
                .find_in_dir(2, &encode_83("GAP.TXT").unwrap())
                .expect("entry");
            assert_eq!(size, 3003, "three clusters, the last one part-filled");
            first
        };

        let mut fs = FatFilesystem::open(Box::new(shared.clone())).expect("remount");
        let h = fs
            .open(&p("/GAP.TXT"), OpenFlags::TRUNCATE)
            .expect("truncate open");
        assert_eq!(
            fs.vol.chain_len(first).unwrap(),
            3,
            "truncate keeps the chain, which is why the gap has a known content"
        );
        assert_eq!(fs.write(h, b"AAA").unwrap(), 3);

        let cl0 = fs.vol.nth_cluster(first, 0).expect("cluster 0");
        let residue = fs.vol.read_cluster(cl0).expect("read cluster 0");
        assert_eq!(
            residue[3], TENANT,
            "the byte the gap starts at is still the old tenant's, so the zeros \
             below can only come from the write that published them"
        );

        assert_eq!(fs.seek(h, SeekFrom::Start(3000)).unwrap(), 3000);
        assert_eq!(fs.write(h, b"BBB").unwrap(), 3);
        fs.close(h).expect("close flushes");
        assert_eq!(
            fs.stat(&p("/GAP.TXT")).unwrap().len,
            3003,
            "the published length spans the gap"
        );

        let got = read_back(&mut fs, "GAP.TXT");
        assert_eq!(got.len(), 3003);
        assert_eq!(&got[..3], b"AAA");
        assert!(
            got[3..3000].iter().all(|&b| b == 0),
            "every byte of the gap reads as zeros, not as the tenant's {:#04x}",
            TENANT
        );
        assert_eq!(&got[3000..], b"BBB");

        // A different mount, so the claim is about the medium and not about
        // this filesystem's own handle table.
        drop(fs);
        let mut fresh = FatFilesystem::open(Box::new(shared)).expect("second remount");
        assert_eq!(fresh.stat(&p("/GAP.TXT")).unwrap().len, 3003);
        assert_eq!(
            read_back(&mut fresh, "GAP.TXT"),
            got,
            "the same bytes after a close and a remount"
        );
    }

    /// **The chunk walk is clipped to the cluster it starts in.** The write's
    /// cluster index comes from the *absolute* position, so an unaligned start
    /// must be cut at the end of that cluster. Stepping a whole cluster while
    /// copying a whole cluster's bytes from `in_cl` computes a slice range past
    /// the cluster end and panics -- so this fixture is also a panic guard, and
    /// its seam assertions are what turn "did not panic" into a content claim.
    #[test]
    fn an_unaligned_write_crossing_cluster_boundaries_is_byte_exact() {
        let mut fs = open_dev(format(2, 64));
        let h = fs
            .open(&p("/CROSS.TXT"), OpenFlags::CREATE)
            .expect("create");
        // 1000 bytes stops 24 short of the first cluster boundary (1024).
        assert_eq!(fs.write(h, &[0xa1u8; 1000]).unwrap(), 1000);
        // 100 bytes straddle that boundary: 24 into cluster 0, 76 into cluster 1.
        assert_eq!(fs.write(h, &[0xb2u8; 100]).unwrap(), 100);
        // 2000 bytes from an unaligned offset cross two more boundaries.
        assert_eq!(fs.write(h, &[0xc3u8; 2000]).unwrap(), 2000);
        fs.close(h).expect("close");

        let got = read_back(&mut fs, "CROSS.TXT");
        assert_eq!(got.len(), 3100, "the published length");
        assert!(got[..1000].iter().all(|&b| b == 0xa1), "the first run");
        assert!(
            got[1000..1100].iter().all(|&b| b == 0xb2),
            "the straddling run keeps its own byte on both sides of the seam"
        );
        assert!(got[1100..].iter().all(|&b| b == 0xc3), "the long run");
        assert_eq!(
            (got[999], got[1000]),
            (0xa1, 0xb2),
            "the seam at the unaligned start"
        );
        assert_eq!(
            (got[1023], got[1024]),
            (0xb2, 0xb2),
            "cluster 0 / cluster 1 inside the straddling run"
        );
        assert_eq!(
            (got[1099], got[1100]),
            (0xb2, 0xc3),
            "the seam at the end of the straddle"
        );
    }

    /// **Every seek conversion and addition is checked, so one input gives one
    /// verdict in every profile.** Before the repair `cur as i64 + d` overflowed
    /// for a large `d`: a debug build panicked with "attempt to add with
    /// overflow" and a release build wrapped and happened to answer
    /// `OutOfRange`. A refusal that is a panic in one profile and an error in
    /// the other is not a contract, which is why this fixture is run in debug
    /// *and* release by the batch's test command and must print the same verdict
    /// in both.
    #[test]
    fn seek_refuses_to_leave_the_domain_and_agrees_in_both_profiles() {
        let mut fs = open_dev(format(2, 64));
        let h = fs.open(&p("/S.TXT"), OpenFlags::CREATE).expect("create");
        assert_eq!(fs.write(h, b"12345678").unwrap(), 8);

        // The domain boundary itself is a legal cursor; one past it is not.
        assert_eq!(
            fs.seek(h, SeekFrom::Start(i64::MAX as u64)).unwrap(),
            i64::MAX as u64
        );
        assert_eq!(
            fs.seek(h, SeekFrom::Start(i64::MAX as u64 + 1))
                .unwrap_err(),
            VfsError::OutOfRange
        );
        // Both relative forms overflowed the `i64` sum outright: this is the
        // pair that panicked in debug before the repair.
        assert_eq!(
            fs.seek(h, SeekFrom::Current(i64::MAX)).unwrap_err(),
            VfsError::OutOfRange
        );
        assert_eq!(
            fs.seek(h, SeekFrom::End(i64::MAX)).unwrap_err(),
            VfsError::OutOfRange
        );
        // Below zero is refused, as it always was.
        assert_eq!(fs.seek(h, SeekFrom::Start(1)).unwrap(), 1);
        assert_eq!(
            fs.seek(h, SeekFrom::Current(i64::MIN)).unwrap_err(),
            VfsError::OutOfRange
        );

        // A refusal moved nothing: the cursor is still 1, and the handle still
        // reads from it.
        assert_eq!(fs.seek(h, SeekFrom::Current(0)).unwrap(), 1);
        let mut buf = [0u8; 3];
        assert_eq!(fs.read(h, &mut buf).unwrap(), 3);
        assert_eq!(&buf, b"234");
        fs.close(h).expect("close");
    }

    /// **A write whose end FAT32 cannot record is refused before any I/O.** The
    /// directory entry holds the length in four bytes, so an end above
    /// `u32::MAX` could only ever be *stored* truncated -- which is what the old
    /// code did, publishing a length unrelated to what was written. The claim
    /// pinned here is the order, not just the verdict: the refusal precedes every
    /// sector access, so refusing costs nothing. The error at this layer is `Io`
    /// because that is all `FileSystem::write` has ever reported for a failed
    /// write; the reason stays available on the `FatVol` API.
    #[test]
    fn a_write_end_above_the_recordable_length_is_refused_before_any_io() {
        let logged = Logged::new(format(2, 64));
        let mut fs = FatFilesystem::open(Box::new(logged.clone())).expect("mount");
        let h = fs.open(&p("/R.TXT"), OpenFlags::CREATE).expect("create");
        assert_eq!(fs.write(h, b"123456789").unwrap(), 9);
        assert_eq!(
            fs.seek(h, SeekFrom::Start(u64::from(u32::MAX))).unwrap(),
            u64::from(u32::MAX)
        );

        let mark = logged.mark();
        let before = logged.medium();
        // end = u32::MAX + 5: not recordable in a four-byte length.
        assert_eq!(fs.write(h, b"extra").unwrap_err(), VfsError::Io);
        assert!(
            logged.attempts_since(mark).is_empty(),
            "the refusal issued no read, no write and no flush: {:?}",
            logged.attempts_since(mark)
        );
        assert_eq!(logged.medium(), before, "the image is byte-identical");
        assert_eq!(
            fs.stat(&p("/R.TXT")).unwrap().len,
            9,
            "the recorded length did not move"
        );

        // Controls, so the three assertions above cannot be read as "this handle
        // is now broken": the same handle still writes a recordable end.
        assert_eq!(fs.seek(h, SeekFrom::Start(9)).unwrap(), 9);
        assert_eq!(fs.write(h, b"more").unwrap(), 4);
        fs.close(h).expect("close");
        let got = read_back(&mut fs, "R.TXT");
        assert_eq!(got.len(), 13);
        assert_eq!(&got[..9], b"123456789");
        assert_eq!(&got[9..], b"more");
    }

    /// **The direct API answers with the reason, and the boundary is exact.** An
    /// end of `u32::MAX` *is* recordable, so it fails only because the volume
    /// cannot supply 4 194 304 clusters: `NoSpace`, after a growth attempt that
    /// gives its clusters back. An end above `u32::MAX`, and an `offset + len`
    /// that overflows `u64` outright, are `OutOfRange` reached with no sector
    /// access at all. Confusing the two would make a capacity limit look like a
    /// caller bug, or a caller bug look like a full disk.
    #[test]
    fn the_recordable_end_is_capacity_and_the_unrecordable_end_is_a_range_error() {
        let logged = Logged::new(format(2, 64));
        let mut fs = FatFilesystem::open(Box::new(logged.clone())).expect("mount");
        let (mut first, mut size) = seed_one_cluster_file(&mut fs, "B.TXT");
        let first_before = first;
        assert_eq!((size, fs.vol.chain_len(first).unwrap()), (1024, 1));

        // Recordable end: the preflight lets it through and the volume answers
        // with capacity. The refused growth gives the clusters back.
        assert_eq!(
            fs.vol
                .write_file_at(&mut first, u64::from(u32::MAX) - 4, b"tail", &mut size),
            Err(VfsError::NoSpace)
        );
        assert_eq!(size, 1024, "no length was published");
        assert_eq!(first, first_before, "the chain identity stayed");
        assert_eq!(
            fs.vol.chain_len(first).unwrap(),
            1,
            "and every cluster the growth allocated came back"
        );

        // Unrecordable ends: refused above the FAT read, so nothing is touched.
        let mark = logged.mark();
        assert_eq!(
            fs.vol
                .write_file_at(&mut first, u64::from(u32::MAX), b"x", &mut size)
                .unwrap_err(),
            VfsError::OutOfRange
        );
        assert_eq!(
            fs.vol
                .write_file_at(&mut first, u64::MAX, b"x", &mut size)
                .unwrap_err(),
            VfsError::OutOfRange
        );
        assert!(
            logged.attempts_since(mark).is_empty(),
            "one byte past the boundary and an overflowing offset both reach no \
             sector: {:?}",
            logged.attempts_since(mark)
        );
        assert_eq!(size, 1024);

        // Control: a recordable end still writes, and a write inside the file's
        // own length leaves that length alone.
        fs.vol
            .write_file_at(&mut first, 512, b"mid", &mut size)
            .expect("a legal write");
        assert_eq!(size, 1024, "the length the caller handed in is unchanged");
        assert_eq!(&read_back(&mut fs, "B.TXT")[512..515], b"mid");
    }

    /// **`grow_to` refuses a cluster count it cannot hold, before it
    /// allocates.** `need_bytes.div_ceil(bpc) as u32` narrowed `2^42` bytes on
    /// 1024-byte clusters to exactly `2^32` clusters, i.e. to **zero**, so the
    /// call reported `Ok` having linked nothing -- and the caller's own absolute
    /// position index then wrapped onto cluster 0 of the file. Silence, not an
    /// error, was the failure.
    #[test]
    fn a_grow_to_an_unrepresentable_cluster_count_charges_nothing() {
        let logged = Logged::new(format(2, 64));
        let mut fs = FatFilesystem::open(Box::new(logged.clone())).expect("mount");
        let before = free_clusters(&mut fs.vol);
        let mark = logged.mark();
        let mut first = 0u32;
        assert_eq!(
            fs.vol.grow_to(&mut first, 1u64 << 42).unwrap_err(),
            VfsError::OutOfRange
        );
        assert_eq!(first, 0, "no chain was created for a refused growth");
        assert!(
            logged.attempts_since(mark).is_empty(),
            "and the refusal reached no sector: {:?}",
            logged.attempts_since(mark)
        );
        assert_eq!(
            free_clusters(&mut fs.vol),
            before,
            "the volume was charged nothing"
        );

        // Control: the same call still grows a request it can represent.
        fs.vol.grow_to(&mut first, 2048).expect("a legal growth");
        assert_eq!(fs.vol.chain_len(first).unwrap(), 2);
    }

    /// **An empty write writes nothing**, through the filesystem API: decided
    /// after the handle lookup and before the first sector access, so nothing
    /// about the file moves -- not its length, not its cursor, not the image.
    /// This is a deliberate addition to the contract and it diverges from
    /// `MemFs`, whose resize fires from a cursor already past EOF even for an
    /// empty payload and so *grows* the file; the divergence is recorded on the
    /// production method, and the control below is what shows the path is still
    /// live afterwards.
    #[test]
    fn an_empty_write_through_the_filesystem_changes_nothing() {
        let logged = Logged::new(format(2, 64));
        let mut fs = FatFilesystem::open(Box::new(logged.clone())).expect("mount");
        let h = fs.open(&p("/Z.TXT"), OpenFlags::CREATE).expect("create");
        assert_eq!(fs.write(h, b"small").unwrap(), 5);
        assert_eq!(fs.seek(h, SeekFrom::Start(2000)).unwrap(), 2000);

        let mark = logged.mark();
        let before = logged.medium();
        assert_eq!(fs.write(h, &[]).unwrap(), 0, "zero asked, zero given");
        assert!(
            logged.attempts_since(mark).is_empty(),
            "which is decided before any sector access: {:?}",
            logged.attempts_since(mark)
        );
        assert_eq!(logged.medium(), before, "the image is byte-identical");
        assert_eq!(
            fs.stat(&p("/Z.TXT")).unwrap().len,
            5,
            "the length did not move"
        );
        assert_eq!(
            fs.seek(h, SeekFrom::Current(0)).unwrap(),
            2000,
            "nor did the cursor"
        );

        // Control: the same handle and cursor still write. On this fresh volume
        // the gap would read as zeros whether or not it was written -- the
        // residue fixture above is the one that pins the zeroing.
        assert_eq!(fs.write(h, b"tail").unwrap(), 4);
        fs.close(h).expect("close");
        let got = read_back(&mut fs, "Z.TXT");
        assert_eq!(
            got.len(),
            2004,
            "the length the empty write refused to publish"
        );
        assert_eq!(&got[..5], b"small");
        assert_eq!(&got[2000..], b"tail");
    }

    /// **The same no-op at the `FatVol` API, where the old fall-through was
    /// visible as a bill.** `write_file_at(first, 2000, &[], size)` on a
    /// 1024-byte file used to allocate a cluster, zero the gap and publish a
    /// length of 2000: a caller that wrote nothing got a bigger file and paid
    /// for it. Measured on this fixture before the repair.
    #[test]
    fn an_empty_direct_write_beyond_eof_does_not_materialise_a_hole() {
        let logged = Logged::new(format(2, 64));
        let mut fs = FatFilesystem::open(Box::new(logged.clone())).expect("mount");
        let (mut first, mut size) = seed_one_cluster_file(&mut fs, "E.TXT");
        let first_before = first;
        let free_before = free_clusters(&mut fs.vol);
        let mark = logged.mark();
        let medium_before = logged.medium();

        fs.vol
            .write_file_at(&mut first, 2000, &[], &mut size)
            .expect("an empty write is accepted");

        assert!(
            logged.attempts_since(mark).is_empty(),
            "it did not even read the FAT: {:?}",
            logged.attempts_since(mark)
        );
        assert_eq!(size, 1024, "the recorded length stayed");
        assert_eq!(first, first_before, "the chain identity stayed");
        assert_eq!(
            fs.vol.chain_len(first).unwrap(),
            1,
            "no cluster was linked in"
        );
        assert_eq!(
            free_clusters(&mut fs.vol),
            free_before,
            "the volume was not charged"
        );
        assert_eq!(
            logged.medium(),
            medium_before,
            "the image is byte-identical"
        );
    }

    /// **An invalid handle still fails an empty write.** The no-op guard sits
    /// after the handle lookup on purpose, so "writes nothing" cannot quietly
    /// become "succeeds for a handle that was never open".
    #[test]
    fn an_empty_write_on_an_invalid_handle_still_fails() {
        let logged = Logged::new(format(2, 64));
        let mut fs = FatFilesystem::open(Box::new(logged.clone())).expect("mount");
        let retired = {
            let h = fs.open(&p("/H.TXT"), OpenFlags::CREATE).expect("create");
            fs.write(h, b"abc").expect("seed");
            fs.close(h).expect("close");
            h
        };
        let mark = logged.mark();
        assert_eq!(
            fs.write(retired, &[]).unwrap_err(),
            VfsError::InvalidPath,
            "the guard is after the lookup, not before it"
        );
        // Controls: the same retired handle with bytes, and with a seek, fail
        // identically -- the empty path installed no second, softer rule.
        assert_eq!(fs.write(retired, b"x").unwrap_err(), VfsError::InvalidPath);
        assert_eq!(
            fs.seek(retired, SeekFrom::Start(0)).unwrap_err(),
            VfsError::InvalidPath
        );
        assert!(
            logged.attempts_since(mark).is_empty(),
            "and none of the three reached the medium: {:?}",
            logged.attempts_since(mark)
        );
    }
    // ══════════════════════════════════════════════════════════════════════
    // Phase 2 -- create-lookup classification and read-range arithmetic.
    // The two repairs adopted from Workbuddy's `6e81186` and `151a8fe`. Every
    // figure quoted in the comments below describes the code before those
    // repairs, measured on this tree by the retained take that neutralises all
    // four sites -- not carried over from Workbuddy's lane.
    // ══════════════════════════════════════════════════════════════════════

    /// A device that can refuse **reads**, which `StageFault` cannot: every arm
    /// there is a write arm or a barrier arm, so no test in this file could ask
    /// what a lookup does when the medium cannot be read.
    ///
    /// It wraps a `StageFault` rather than a bare `MemoryBlock` because the
    /// claim needs the conjunction -- *the lookup was refused* **and** *nothing
    /// was written* -- and only a device carrying both instruments can express
    /// it. Arms are per **LBA**, since that is what a directory scan depends on,
    /// in the two shapes that fail differently:
    ///
    /// * `arm_read_exact` refuses the Nth read of that LBA and lets the rest
    ///   through -- the **transient** fault, the one that turns a read error
    ///   into a false absence and then into a false `AlreadyExists`.
    /// * `arm_read_from` refuses every read from the Nth onward -- the
    ///   **persistent** fault, the one that lets a create attempt run on the
    ///   strength of a directory it had just failed to read.
    ///
    /// Reads are counted *before* the arm check, so a refused read does not
    /// shift the ordinals after it -- the same rule the write ordinals follow.
    #[derive(Clone)]
    struct ReadFault {
        inner: StageFault,
        exact: std::sync::Arc<std::sync::Mutex<Vec<(u64, usize)>>>,
        from: std::sync::Arc<std::sync::Mutex<Vec<(u64, usize)>>>,
        /// Reads attempted per LBA, refused ones included.
        counts: std::sync::Arc<std::sync::Mutex<Vec<(u64, usize)>>>,
        /// Every read attempted, in order. A refusal that promises "no I/O" is
        /// priced against this, not against the per-LBA map.
        total: std::sync::Arc<std::sync::Mutex<usize>>,
        flushes: std::sync::Arc<std::sync::Mutex<usize>>,
    }

    impl ReadFault {
        fn new(dev: aios_storage_block::MemoryBlock) -> Self {
            Self {
                inner: StageFault::new(dev),
                exact: Default::default(),
                from: Default::default(),
                counts: Default::default(),
                total: Default::default(),
                flushes: Default::default(),
            }
        }

        /// Refuse exactly the `ordinals`-th reads (0-based) of `lba`. Re-arming
        /// `lba` replaces its previous arm, like `arm_exact`.
        fn arm_read_exact(&self, lba: u64, ordinals: &[usize]) {
            let mut e = self.exact.lock().expect("exact");
            e.retain(|(l, _)| *l != lba);
            e.extend(ordinals.iter().map(|&o| (lba, o)));
        }

        /// Refuse every read of `lba` from ordinal `from` onward.
        fn arm_read_from(&self, lba: u64, from: usize) {
            let mut f = self.from.lock().expect("from");
            f.retain(|(l, _)| *l != lba);
            f.push((lba, from));
        }

        fn disarm_reads(&self) {
            self.exact.lock().expect("exact").clear();
            self.from.lock().expect("from").clear();
        }

        /// Reads attempted into `lba` so far, refused ones included. A fixture
        /// that means "the next scan of this sector" arms `reads_attempted(lba)`.
        fn reads_attempted(&self, lba: u64) -> usize {
            self.counts
                .lock()
                .expect("counts")
                .iter()
                .find(|(l, _)| *l == lba)
                .map(|(_, n)| *n)
                .unwrap_or(0)
        }

        /// Reads attempted on the whole device.
        fn reads(&self) -> usize {
            *self.total.lock().expect("total")
        }

        /// Sector writes attempted, one count per region the volume writes to.
        /// This is where "the refusal allocated nothing" is priced.
        fn writes(&self) -> (usize, usize, usize) {
            (
                self.inner.attempted(Medium::Fat),
                self.inner.attempted(Medium::Data),
                self.inner.attempted(Medium::Reserved),
            )
        }

        /// Barriers submitted, refused or not.
        fn flushes(&self) -> usize {
            *self.flushes.lock().expect("flushes")
        }

        /// The bytes a next mount would see.
        fn bytes(&self) -> Vec<u8> {
            self.inner.inner.0.lock().expect("shared").bytes().to_vec()
        }
    }

    impl BlockDevice for ReadFault {
        fn info(&self) -> aios_storage_block::BlockInfo {
            self.inner.info()
        }

        fn read_sector(
            &mut self,
            lba: u64,
            out: &mut [u8],
        ) -> Result<(), aios_storage_block::BlockError> {
            let ordinal = {
                let mut c = self.counts.lock().expect("counts");
                match c.iter_mut().find(|(l, _)| *l == lba) {
                    Some(slot) => {
                        let n = slot.1;
                        slot.1 += 1;
                        n
                    }
                    None => {
                        c.push((lba, 1));
                        0
                    }
                }
            };
            *self.total.lock().expect("total") += 1;
            let refused = self
                .exact
                .lock()
                .expect("exact")
                .iter()
                .any(|&(l, o)| l == lba && o == ordinal)
                || self
                    .from
                    .lock()
                    .expect("from")
                    .iter()
                    .any(|&(l, f)| l == lba && ordinal >= f);
            if refused {
                return Err(aios_storage_block::BlockError::ReadError);
            }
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
            *self.flushes.lock().expect("flushes") += 1;
            self.inner.flush()
        }
    }

    /// The LBA a directory scan of the root starts at, so a fixture can aim at
    /// the sector an existing name actually lives on.
    fn root_dir_lba(fs: &mut FatFilesystem) -> u64 {
        fs.vol.cluster_lbas(fs.root_cluster()).expect("root lbas")[0]
    }

    /// A volume holding `/EXIST.TXT` of 100 bytes of `0x5A`, behind a
    /// `ReadFault`, plus the directory LBA its name lives on.
    fn lookup_volume() -> (FatFilesystem, ReadFault, u64) {
        let fault = ReadFault::new(format(2, 64));
        let mut fs = FatFilesystem::open(Box::new(fault.clone())).expect("mount");
        let dir_lba = root_dir_lba(&mut fs);
        let h = fs
            .open(&p("/EXIST.TXT"), OpenFlags::CREATE)
            .expect("seed create");
        fs.write(h, &[0x5au8; 100]).expect("seed write");
        fs.close(h).expect("seed close");
        (fs, fault, dir_lba)
    }

    /// **The counterexample.** A create whose lookup could not be read must
    /// propagate the read error and cost the volume nothing: no allocation, no
    /// directory publication, no barrier, no medium change, no handle. Measured
    /// on these unrepaired bytes, the same call answered `Io` only *after*
    /// charging 2 FAT-region and 2 Reserved-region sector writes -- the cluster it
    /// allocated for a name whose directory it had just failed to read, then gave
    /// back -- with no barrier and no directory sector written. The failure
    /// pattern, not the verdict, is what the message below prints.
    #[test]
    fn a_persistent_lookup_failure_is_refused_without_touching_the_volume() {
        let (mut fs, dev, dir_lba) = lookup_volume();
        let free_before = fs.vol.free_clusters().expect("free before");
        let bytes_before = dev.bytes();
        let handles_before = (fs.open.len(), fs.next_handle);
        let writes_before = dev.writes();
        let flushes_before = dev.flushes();

        dev.arm_read_from(dir_lba, 0);
        let verdict = fs.open(&p("/EXIST.TXT"), OpenFlags::CREATE);
        dev.disarm_reads();

        assert_eq!(
            verdict.unwrap_err(),
            VfsError::Io,
            "a device read error is the caller's to see, not a statement about the name"
        );
        let charged = (
            dev.writes().0 - writes_before.0,
            dev.writes().1 - writes_before.1,
            dev.writes().2 - writes_before.2,
        );
        assert_eq!(
            (charged, dev.flushes() - flushes_before),
            ((0, 0, 0), 0),
            "the refused lookup charged {:?} sector writes (Fat, Data, Reserved) \
             and {} barriers",
            charged,
            dev.flushes() - flushes_before
        );
        assert_eq!(
            fs.vol.free_clusters().expect("free after"),
            free_before,
            "and the allocation map is where it was"
        );
        assert_eq!(dev.bytes(), bytes_before, "the medium is byte-identical");
        assert_eq!(
            (fs.open.len(), fs.next_handle),
            handles_before,
            "no handle was minted and the handle table did not move"
        );
        assert!(
            dev.reads_attempted(dir_lba) > 0,
            "the lookup did try to read"
        );
        assert_eq!(
            fs.stat(&p("/EXIST.TXT")).expect("stat after").len,
            100,
            "the file the refusal was about is still itself"
        );
    }

    /// **One unreadable sector must not invent a duplicate.** A transient read
    /// failure used to authorize the create, whose own second scan then
    /// succeeded, found the name it had been told was absent, and answered
    /// `AlreadyExists` for a file the caller could simply have opened.
    #[test]
    fn a_transient_lookup_failure_is_io_not_already_exists() {
        let (mut fs, dev, dir_lba) = lookup_volume();
        let writes_before = dev.writes();
        let flushes_before = dev.flushes();
        let base = dev.reads_attempted(dir_lba);
        let reads_before = dev.reads();

        dev.arm_read_exact(dir_lba, &[base]);
        let verdict = fs.open(&p("/EXIST.TXT"), OpenFlags::CREATE);
        dev.disarm_reads();

        assert_eq!(
            verdict.unwrap_err(),
            VfsError::Io,
            "the refusal is the lookup's own failure, not a verdict on the name"
        );
        assert_eq!(
            dev.reads_attempted(dir_lba) - base,
            1,
            "and it is decided at the lookup that failed: nothing after it ran"
        );
        assert_eq!(dev.writes(), writes_before, "no write was charged");
        assert_eq!(dev.flushes(), flushes_before, "no barrier was charged");
        assert!(
            dev.reads() > reads_before,
            "the refusal is about a read that was attempted, not about I/O \
             that never happened"
        );

        // Same call, sector readable again: the existing file opens.
        let h = fs
            .open(&p("/EXIST.TXT"), OpenFlags::CREATE)
            .expect("the retry opens the file that was there all along");
        fs.close(h).expect("close the retry");
    }

    /// **`make_new_file`'s own lookup is classified too, and this fixture is the
    /// only thing that reaches it.** `open`'s scan of the root sector is the
    /// first read of that LBA in the call and the creator's scan is the second,
    /// so arming the ordinal at `base + 1` lets `open` answer `NotFound` honestly
    /// and refuses only the lookup inside the creator. Arming `base` instead --
    /// which is what this fixture first did -- is refused by `open`'s own
    /// classification, so it stayed green with the creator reverted and priced
    /// nothing: the creator's guard is only reachable behind the caller's.
    #[test]
    fn a_create_whose_own_lookup_fails_allocates_nothing() {
        let (mut fs, dev, dir_lba) = lookup_volume();
        let free_before = fs.vol.free_clusters().expect("free before");
        let writes_before = dev.writes();
        let flushes_before = dev.flushes();

        let base = dev.reads_attempted(dir_lba);
        dev.arm_read_exact(dir_lba, &[base + 1]);
        let verdict = fs.open(&p("/GHOST.TXT"), OpenFlags::CREATE);
        dev.disarm_reads();

        assert_eq!(
            verdict.unwrap_err(),
            VfsError::Io,
            "the creator's scan failed, and that is what the caller is told"
        );
        assert_eq!(
            dev.reads_attempted(dir_lba) - base,
            2,
            "exactly two scans of that sector, the caller's and the creator's: a \
             third means the create walked on past a lookup it had just failed"
        );
        assert_eq!(
            fs.vol.free_clusters().expect("free after"),
            free_before,
            "a creator that never saw its directory allocated nothing"
        );
        assert_eq!(dev.writes(), writes_before, "and wrote nothing");
        assert_eq!(dev.flushes(), flushes_before, "and charged no barrier");
        assert_eq!(
            fs.stat(&p("/GHOST.TXT")).unwrap_err(),
            VfsError::NotFound,
            "no name was published for the refusal"
        );
    }

    /// **The directory creator, same shape, same treatment.** `create_dir`
    /// reaches `make_dir` without a preceding `open`-style scan, so its own
    /// lookup is the only one, and a persistent fault on the parent sector has
    /// to stop it before `alloc_cluster`.
    #[test]
    fn a_dir_create_whose_lookup_fails_allocates_nothing() {
        let (mut fs, dev, dir_lba) = lookup_volume();
        let free_before = fs.vol.free_clusters().expect("free before");
        let writes_before = dev.writes();
        let flushes_before = dev.flushes();

        dev.arm_read_from(dir_lba, 0);
        let verdict = fs.create_dir(&p("/NEWD"));
        dev.disarm_reads();

        assert_eq!(verdict.unwrap_err(), VfsError::Io);
        assert_eq!(
            fs.vol.free_clusters().expect("free after"),
            free_before,
            "the refused directory creator allocated nothing"
        );
        assert_eq!(dev.writes(), writes_before, "and charged no sector write");
        assert_eq!(dev.flushes(), flushes_before, "and no barrier");
        assert!(
            fs.stat(&p("/NEWD")).is_err(),
            "and no directory entry exists"
        );
    }

    /// **`NotFound` still creates.** The repair made a refused lookup impossible
    /// to mistake for an absence; it did not make creation harder.
    #[test]
    fn a_genuine_absence_still_creates_and_reads_back() {
        let (mut fs, _dev, _dir_lba) = lookup_volume();
        let h = fs
            .open(&p("/NEW.TXT"), OpenFlags::CREATE)
            .expect("create on a genuine absence");
        assert_eq!(fs.write(h, b"fresh").expect("write"), 5);
        fs.close(h).expect("close");
        assert_eq!(fs.stat(&p("/NEW.TXT")).expect("stat").len, 5);
        assert_eq!(read_back(&mut fs, "NEW.TXT"), b"fresh");
        assert_eq!(
            read_back(&mut fs, "EXIST.TXT"),
            vec![0x5au8; 100],
            "the neighbour is untouched"
        );
    }

    /// **The taken-name shapes keep the answers this candidate already gives.**
    /// Measured on the unrepaired bytes before the classification landed, and
    /// re-measured after: `CREATE` alone is open-or-create, so a name taken by a
    /// *file* resolves, the create path is skipped, and the call returns a
    /// handle -- it has never answered `AlreadyExists`, and a classification
    /// repair must not start doing it. A name taken by a *directory* is refused
    /// by `open`'s own `resolve` with `NotFile`, and the create path maps that
    /// to `AlreadyExists` on purpose: it is this call's historical verdict for
    /// that shape, so changing it would be a caller-visible contract change, not
    /// a classification repair. Both creators refuse a taken name from their own
    /// lookup, and none of the four shapes writes.
    #[test]
    fn the_taken_name_shapes_keep_their_candidate_verdicts() {
        let (mut fs, dev, _dir_lba) = lookup_volume();
        fs.create_dir(&p("/SUBD")).expect("seed directory");
        let writes_before = dev.writes();
        let free_before = fs.vol.free_clusters().expect("free before");

        let open_or_create = fs.open(&p("/EXIST.TXT"), OpenFlags::CREATE);
        assert!(
            open_or_create.is_ok(),
            "CREATE alone on a name taken by a file is the historical open-or-create \
             handle, not a refusal -- the shape measured on unrepaired bytes"
        );
        assert_eq!(
            fs.open(&p("/SUBD"), OpenFlags::CREATE).unwrap_err(),
            VfsError::AlreadyExists,
            "the name is taken by a directory -- `NotFile`, and the preserved answer"
        );
        assert_eq!(
            fs.create_dir(&p("/SUBD")).unwrap_err(),
            VfsError::AlreadyExists,
            "the directory creator refuses the taken name from its own lookup"
        );
        assert_eq!(
            fs.create_dir(&p("/EXIST.TXT")).unwrap_err(),
            VfsError::AlreadyExists,
            "and so does a name taken by a file"
        );
        assert_eq!(dev.writes(), writes_before, "a refusal charges nothing");
        assert_eq!(fs.vol.free_clusters().expect("free after"), free_before);
        assert_eq!(
            fs.open(&p("/SUBD"), OpenFlags::READ).unwrap_err(),
            VfsError::NotFile,
            "a directory read as a file is refused by `resolve` -- the very verdict the \
             create path maps to `AlreadyExists` above, and measured here rather than \
             assumed, because this candidate has never answered `IsDir` for that shape"
        );
    }

    /// **A missing parent is still `NotFound` and a file used as a parent is
    /// still `NotDir`.** The classification propagates both untouched, and
    /// neither reaches an allocation.
    #[test]
    fn a_missing_or_wrong_kind_parent_keeps_its_verdict_and_costs_nothing() {
        let (mut fs, dev, _dir_lba) = lookup_volume();
        let writes_before = dev.writes();
        let free_before = fs.vol.free_clusters().expect("free before");

        assert_eq!(
            fs.open(&p("/NOPE/X.TXT"), OpenFlags::CREATE).unwrap_err(),
            VfsError::NotFound,
            "the parent really is absent"
        );
        assert_eq!(
            fs.open(&p("/EXIST.TXT/X.TXT"), OpenFlags::CREATE)
                .unwrap_err(),
            VfsError::NotDir,
            "and a file is not a directory"
        );
        assert_eq!(
            fs.create_dir(&p("/EXIST.TXT/Y")).unwrap_err(),
            VfsError::NotDir,
            "the directory creator agrees"
        );
        assert_eq!(dev.writes(), writes_before, "none of the three wrote");
        assert_eq!(
            fs.vol.free_clusters().expect("free after"),
            free_before,
            "or allocated"
        );
    }

    /// **The two root shapes are not the same shape, and each keeps its own
    /// answer.** `open` resolves the root *successfully*, so no create is
    /// attempted at all and the call reports that the target is a directory.
    /// `create_dir` reaches `make_dir`, whose `file_name()` is `None` for the
    /// root, so that is the one reachable `InvalidPath` on the create path --
    /// and it is decided before any lookup, which is why no reclassification
    /// touches it. No *name* can be refused as invalid: `encode_83` sanitizes
    /// instead of rejecting, and `Path::parse` strips `.` and rejects a leading
    /// `..` before the library ever sees a component -- so the dotted-existing
    /// file is the plain open-or-create handle and the `..` refusal is priced at
    /// the type that gives it, since no call exists by then to hold it.
    #[test]
    fn the_root_target_keeps_its_verdict_on_both_create_shapes() {
        let (mut fs, dev, _dir_lba) = lookup_volume();
        let writes_before = dev.writes();
        let free_before = fs.vol.free_clusters().expect("free before");

        assert_eq!(
            fs.open(&p("/"), OpenFlags::CREATE).unwrap_err(),
            VfsError::IsDir,
            "the root resolves, so the create path is never entered"
        );
        assert_eq!(
            fs.create_dir(&p("/")).unwrap_err(),
            VfsError::InvalidPath,
            "a root directory create has no file name, and that is decided first"
        );
        let dotted = fs.open(&p("/./EXIST.TXT"), OpenFlags::CREATE);
        assert!(
            dotted.is_ok(),
            "`./` is stripped by `Path::parse`, so this is the plain existing-name \
             shape: the open-or-create handle, not a refusal"
        );
        // `p()` unwraps, so this refusal is read at the path type itself: a
        // leading `..` never reaches the volume, and no create shape is asked to
        // answer for it.
        assert_eq!(
            Path::parse("/../X.TXT").unwrap_err(),
            VfsError::InvalidPath,
            "and a leading `..` is refused by the path type, before the volume is opened"
        );
        assert_eq!(dev.writes(), writes_before, "none of the four wrote");
        assert_eq!(
            fs.vol.free_clusters().expect("free after"),
            free_before,
            "or allocated"
        );
    }

    /// **A refused lookup is not free because a cache was erased to make the
    /// counters look clean.** The FAT region stays cached, so a refusal costs no
    /// extra FAT read; a directory sector is read from the device on every scan,
    /// because there is no directory cache. Both sides are asserted, since only
    /// one of them is a claim about writes.
    ///
    /// This one is a cost assertion, not a control: on the unrepaired bytes it
    /// is red. The same two refusals took a warm cache that had already cost 4
    /// reads of the FAT sector up to 11, because after mistaking the failed
    /// lookup for an absence the create walked the allocator instead of stopping.
    /// Populating that read cache is not a persistent mutation, so the write row
    /// is measured against its own baseline rather than against zero: the setup
    /// that seeds the volume has already written by the time the refusals run.
    /// On unrepaired bytes this fixture stops at the FAT row above and never
    /// reaches it; the writes the same route charged there are priced by
    /// `a_persistent_lookup_failure_is_refused_without_touching_the_volume`.
    #[test]
    fn a_refused_lookup_keeps_the_fat_cache_and_still_reads_the_directory() {
        let (mut fs, dev, dir_lba) = lookup_volume();
        // Warm the FAT cache with a real traversal first, so the comparison
        // below is about a cache that exists and not about one that never did.
        let fat_lba = dev.inner.fat_lo;
        let warm = fs.vol.chain_len(2).expect("warm the fat cache");
        assert_eq!(warm, 1, "the seed file is one cluster");
        let fat_before = dev.reads_attempted(fat_lba);
        let dir_before = dev.reads_attempted(dir_lba);
        let writes_at_arm = dev.writes();

        dev.arm_read_from(dir_lba, 0);
        let first = fs.open(&p("/EXIST.TXT"), OpenFlags::CREATE).unwrap_err();
        let second = fs.open(&p("/EXIST.TXT"), OpenFlags::CREATE).unwrap_err();
        dev.disarm_reads();

        assert_eq!(first, VfsError::Io);
        assert_eq!(second, VfsError::Io);
        assert_eq!(
            dev.reads_attempted(fat_lba),
            fat_before,
            "the FAT cache survived the refusals -- it was not dropped to buy a \
             clean read count"
        );
        assert_eq!(
            dev.reads_attempted(dir_lba) - dir_before,
            2,
            "one refused device read per scan: a directory sector is never cached"
        );
        let charged = (
            dev.writes().0 - writes_at_arm.0,
            dev.writes().1 - writes_at_arm.1,
            dev.writes().2 - writes_at_arm.2,
        );
        assert_eq!(
            charged,
            (0, 0, 0),
            "and the two refusals charged {:?} sector writes (fat, data, reserved) \
             beyond the {:?} the setup had already taken",
            charged,
            writes_at_arm
        );
    }

    /// **A rejected create leaves no trace a later mount can see.** The volume
    /// is reopened from the same medium, so the claim is about the bytes and not
    /// about this filesystem's handle table.
    #[test]
    fn a_rejected_create_leaves_no_trace_a_remount_can_see() {
        let (mut fs, dev, dir_lba) = lookup_volume();
        let neighbour_before = read_back(&mut fs, "EXIST.TXT");
        let free_before = fs.vol.free_clusters().expect("free before");

        dev.arm_read_from(dir_lba, 0);
        assert_eq!(
            fs.open(&p("/GHOST.TXT"), OpenFlags::CREATE).unwrap_err(),
            VfsError::Io
        );
        assert_eq!(fs.create_dir(&p("/GHOSTD")).unwrap_err(), VfsError::Io);
        dev.disarm_reads();
        assert_eq!(
            fs.vol.free_clusters().expect("free after"),
            free_before,
            "the two refusals returned no capacity and took none"
        );
        drop(fs);

        let mut fresh = FatFilesystem::open(Box::new(dev)).expect("remount");
        assert_eq!(
            fresh.stat(&p("/GHOST.TXT")).unwrap_err(),
            VfsError::NotFound,
            "the rejected file never reached the medium"
        );
        assert_eq!(
            fresh.stat(&p("/GHOSTD")).unwrap_err(),
            VfsError::NotFound,
            "nor did the rejected directory"
        );
        assert_eq!(
            read_back(&mut fresh, "EXIST.TXT"),
            neighbour_before,
            "and the neighbour is byte-identical across the remount"
        );
    }

    /// A volume holding `/READ.TXT` of `n` bytes, where byte `i` is `i as u8`.
    ///
    /// The self-describing pattern is the point: a read at `offset` is checked
    /// against its own position, so a read that returns the right *count* from
    /// the wrong *place* cannot pass. The fixture also asserts it stored what it
    /// wrote, because a vacuous volume would make every row below trivial.
    fn read_volume(n: usize) -> (FatFilesystem, ReadFault, u32, u32) {
        let fault = ReadFault::new(format(2, 64));
        let mut fs = FatFilesystem::open(Box::new(fault.clone())).expect("mount");
        let h = fs
            .open(&p("/READ.TXT"), OpenFlags::CREATE)
            .expect("seed create");
        let body: Vec<u8> = (0..n).map(|i| i as u8).collect();
        fs.write(h, &body).expect("seed write");
        fs.close(h).expect("seed close");
        let short = encode_83("READ.TXT").expect("short name");
        let (_, first, size, _) = fs.vol.find_in_dir(2, &short).expect("entry");
        assert_eq!(size as usize, n, "the fixture did not store what it wrote");
        (fs, fault, first, size)
    }

    /// The fixture's own byte pattern: byte `i` is `i as u8`, which wraps every
    /// 256 bytes. Every expectation below is derived from this rather than typed
    /// out, so a read that returns the right count from the wrong place cannot
    /// agree with it by accident.
    fn read_pattern(offset: usize, len: usize) -> Vec<u8> {
        (offset..offset + len).map(|i| i as u8).collect()
    }

    /// `(offset, len)` pairs that all lie past EOF for a small file, including
    /// the three whose `offset + len` wraps a `u64`.
    const PAST_EOF: &[(u64, usize)] = &[
        (u64::MAX, 1),
        (u64::MAX, 8),
        (u64::MAX - 1, 8),
        // `u64::MAX - 2 + 4` wraps to `1`: the sum is small but the cursor is
        // not, which is the row a wrapped comparison gets wrong.
        (u64::MAX - 2, 4),
        (u64::MAX - 2, 1),
        (i64::MAX as u64, 1),
        (i64::MAX as u64, 4096),
        (1 << 62, 64),
    ];

    /// **The defect.** A read past EOF must be zero bytes at *every* cursor,
    /// including one whose distance to the end of the address space is smaller
    /// than the buffer. Before the repair this panicked in a debug build --
    /// `attempt to add with overflow` -- for the three wrapping rows, and
    /// returned `Ok(0)` in release, right only by accident because the wrapped
    /// sum landed below the cursor and the guard that compared against it fired.
    /// Passing *in debug* is therefore the assertion: the failure mode is a
    /// panic, so there is nothing to assert about the panic itself.
    #[test]
    fn a_read_past_the_end_of_a_small_file_is_zero_bytes_at_every_cursor() {
        let (mut fs, dev, first, size) = read_volume(4);
        for &(offset, len) in PAST_EOF {
            let mut buf = vec![0xeeu8; len];
            let reads = dev.reads();
            let writes = dev.writes();
            let flushes = dev.flushes();
            let got = fs.vol.read_file(first, size, offset, &mut buf);
            assert_eq!(
                got,
                Ok(0),
                "offset {} with a {}-byte buffer must read zero bytes",
                offset,
                len
            );
            assert_eq!(dev.reads(), reads, "and must not touch the device");
            assert_eq!(dev.writes(), writes);
            assert_eq!(dev.flushes(), flushes);
            assert!(
                buf.iter().all(|&b| b == 0xee),
                "the caller's buffer is exactly what it handed over"
            );
        }
        // In-range rows still answer, so the guard above is a bound and not a
        // blanket refusal: offset 3 of 4 reads one byte.
        let mut buf = [0xeeu8; 8];
        assert_eq!(fs.vol.read_file(first, size, 3, &mut buf).unwrap(), 1);
        assert_eq!(buf[0], 3);
        assert!(buf[1..].iter().all(|&b| b == 0xee));
    }

    /// **The public cursor cannot reach an offset that overflows the read**, and
    /// that is pinned rather than assumed: `seek` converts through
    /// `i64::try_from`, so the cursor domain is `0 ..= i64::MAX` and
    /// `i64::MAX + buf.len()` cannot overflow. If the seek domain is ever
    /// widened this is the fixture that says so.
    #[test]
    fn the_public_cursor_cannot_reach_an_offset_that_overflows_a_read() {
        let (mut fs, dev, _first, _size) = read_volume(4);
        let h = fs.open(&p("/READ.TXT"), OpenFlags::READ).expect("open");
        let reads = dev.reads();

        assert_eq!(
            fs.seek(h, SeekFrom::Start(u64::MAX)).unwrap_err(),
            VfsError::OutOfRange,
            "the domain is `0 ..= i64::MAX`, so this stays refused"
        );
        assert_eq!(
            fs.seek(h, SeekFrom::Start(i64::MAX as u64 + 1))
                .unwrap_err(),
            VfsError::OutOfRange
        );
        assert_eq!(
            fs.seek(h, SeekFrom::Start(i64::MAX as u64))
                .expect("the highest reachable cursor"),
            i64::MAX as u64
        );
        assert_eq!(fs.read(h, &mut [0u8; 8]).expect("read"), 0);
        assert_eq!(
            dev.reads(),
            reads,
            "and the read at that cursor issued no device I/O at all"
        );
        fs.close(h).expect("close");
    }

    /// **An empty read is a no-op at every cursor**, including `u64::MAX`. It is
    /// pinned as a boundary and not inferred from the arithmetic repair: an empty
    /// buffer is decided *before* the range computation, which is why it was
    /// already safe and why it must stay safe.
    #[test]
    fn an_empty_read_at_any_cursor_is_a_no_op() {
        let (mut fs, dev, first, size) = read_volume(100);
        for offset in [0u64, 4, 100, 101, i64::MAX as u64, u64::MAX] {
            let reads = dev.reads();
            let writes = dev.writes();
            let mut buf: [u8; 0] = [];
            assert_eq!(
                fs.vol.read_file(first, size, offset, &mut buf).unwrap(),
                0,
                "direct route, offset {}",
                offset
            );
            assert_eq!(dev.reads(), reads, "offset {} issued no read", offset);
            assert_eq!(dev.writes(), writes, "or write, offset {}", offset);
        }
        // The public route, and a retired handle, on the same terms.
        let h = fs.open(&p("/READ.TXT"), OpenFlags::READ).expect("open");
        assert_eq!(
            fs.seek(h, SeekFrom::Start(u64::MAX)).unwrap_err(),
            VfsError::OutOfRange
        );
        assert_eq!(fs.seek(h, SeekFrom::Start(100)).unwrap(), 100);
        assert_eq!(fs.read(h, &mut []).expect("empty read at EOF"), 0);
        fs.close(h).expect("close");
        assert_eq!(
            fs.read(h, &mut []).unwrap_err(),
            VfsError::InvalidPath,
            "the empty path installed no second, softer rule for handles"
        );
    }

    /// **A read that returns nothing preserves the cursor, the buffer and the
    /// device state** -- asserted as counters taken *after* setup, so each one
    /// describes the operation and not the fixture's own work.
    #[test]
    fn a_read_that_returns_nothing_changes_nothing() {
        let (mut fs, dev, first, size) = read_volume(100);
        let h = fs.open(&p("/READ.TXT"), OpenFlags::READ).expect("open");
        fs.seek(h, SeekFrom::Start(100)).expect("park at EOF");
        let reads = dev.reads();
        let writes = dev.writes();
        let flushes = dev.flushes();
        let free = fs.vol.free_clusters().expect("free");
        let bytes = dev.bytes();

        let mut buf = [0xeeu8; 16];
        assert_eq!(fs.read(h, &mut buf).expect("read at EOF"), 0);
        assert_eq!(
            fs.seek(h, SeekFrom::Current(0)).expect("cursor"),
            100,
            "the cursor did not move on a read that returned nothing"
        );
        assert!(buf.iter().all(|&b| b == 0xee), "the buffer is untouched");
        assert_eq!(dev.reads(), reads, "no device read");
        assert_eq!(dev.writes(), writes, "no device write");
        assert_eq!(dev.flushes(), flushes, "no barrier");
        assert_eq!(fs.vol.free_clusters().expect("free after"), free);
        assert_eq!(dev.bytes(), bytes, "the medium is byte-identical");

        // The direct route answers the same way, and the two agree.
        let mut direct = [0xeeu8; 16];
        assert_eq!(fs.vol.read_file(first, size, 100, &mut direct).unwrap(), 0);
        assert!(direct.iter().all(|&b| b == 0xee));
        assert_eq!(dev.reads(), reads, "still no device read at all");
        fs.close(h).expect("close");
    }

    /// **A read advances by the count it actually returned**, and writes only
    /// that prefix of the caller's buffer -- the shape where the count and the
    /// buffer length differ. The second direct read refills its buffer with the
    /// sentinel first, so an untouched tail is bytes the call left alone and not
    /// the previous call's data; and the public path is read back through
    /// `SeekFrom::Current(0)`, which is the only way to see whether the cursor
    /// moved by 100 or by the 200-byte buffer it was handed.
    #[test]
    fn a_short_read_advances_by_its_count_and_touches_only_that_prefix() {
        let (mut fs, _dev, first, size) = read_volume(300);
        let mut big = vec![0xeeu8; 512];
        let n = fs.vol.read_file(first, size, 0, &mut big).unwrap();
        assert_eq!(n, 300, "the file is shorter than the buffer");
        assert_eq!(big[..300], read_pattern(0, 300));
        assert!(
            big[300..].iter().all(|&b| b == 0xee),
            "the tail is the caller's"
        );

        let mut small = [0xeeu8; 64];
        assert_eq!(fs.vol.read_file(first, size, 0, &mut small).unwrap(), 64);
        assert_eq!(small[0], 0);
        small = [0xeeu8; 64];
        assert_eq!(fs.vol.read_file(first, size, 296, &mut small).unwrap(), 4);
        assert_eq!(&small[..4], &read_pattern(296, 4)[..]);
        assert!(
            small[4..].iter().all(|&b| b == 0xee),
            "a 4-byte read into a 64-byte buffer leaves the other 60 alone"
        );

        let h = fs.open(&p("/READ.TXT"), OpenFlags::READ).expect("open");
        let mut chunk = vec![0u8; 200];
        assert_eq!(fs.read(h, &mut chunk).expect("first 200"), 200);
        assert_eq!(fs.read(h, &mut chunk).expect("the remainder"), 100);
        assert_eq!(
            fs.seek(h, SeekFrom::Current(0)).expect("the cursor"),
            300,
            "advanced by the 100 bytes it returned, not by the 200 it was offered"
        );
        assert_eq!(fs.read(h, &mut chunk).expect("past the end"), 0);
        fs.close(h).expect("close");
    }

    /// **An unaligned multicluster read returns the right bytes.** 1024-byte
    /// clusters, so reads from 1000 and 500 cross cluster boundaries and a
    /// 2-byte read straddles one.
    #[test]
    fn an_unaligned_multicluster_read_returns_the_right_bytes() {
        const N: usize = 3000;
        let (mut fs, _dev, first, size) = read_volume(N);
        let body: Vec<u8> = (0..N).map(|i| i as u8).collect();
        for (offset, len) in [(1000usize, 2000usize), (500, 1500), (1023, 2), (0, N)] {
            let mut buf = vec![0xeeu8; len];
            let got = fs
                .vol
                .read_file(first, size, offset as u64, &mut buf)
                .unwrap();
            assert_eq!(got, len, "offset {} len {}", offset, len);
            assert_eq!(
                buf,
                body[offset..offset + len],
                "offset {} len {} must be the bytes that are actually there",
                offset,
                len
            );
        }
    }

    /// **The direct helper and the public path agree at the EOF boundary**, so
    /// the direct route's coverage is evidence about the public one and not only
    /// about itself.
    #[test]
    fn the_direct_helper_and_the_public_path_agree_at_the_eof_boundary() {
        const N: usize = 300;
        let (mut fs, _dev, first, size) = read_volume(N);
        let h = fs.open(&p("/READ.TXT"), OpenFlags::READ).expect("open");
        for offset in [0u64, 128, 296, 299, 300, 301, 4096] {
            fs.seek(h, SeekFrom::Start(offset)).expect("seek");
            let mut public = vec![0xeeu8; 16];
            let mut direct = vec![0xeeu8; 16];
            let np = fs.read(h, &mut public).expect("public read");
            let nd = fs.vol.read_file(first, size, offset, &mut direct).unwrap();
            assert_eq!(
                np, nd,
                "offset {}: the two routes returned different counts",
                offset
            );
            assert_eq!(
                public, direct,
                "offset {}: the two routes returned different bytes",
                offset
            );
        }
        fs.close(h).expect("close");
    }

    // ---- Phase 3: which cluster numbers this mounted volume actually has ----

    // A cluster number reaches the read path from exactly two places: a directory
    // entry's 32-bit first-cluster field, and a FAT link. Neither is validated by
    // the medium, and both are fed to `Bpb::cluster_to_lba` (`lib.rs:62`), whose
    // documented precondition is `c >= 2` and whose body is
    // `data_region_start + (cluster as u64 - 2) * sectors_per_cluster`. The rows
    // below price that arithmetic against a device deliberately **larger** than
    // the volume its own BPB declares: on a device that bounds-checks, a read of
    // an out-of-region LBA is an `Io` that this filesystem did not earn, and the
    // defect is invisible to anything that only looks at the return value.
    //
    // The geometry is measured by the fixture itself, in
    // `the_wide_fixture_declares_a_volume_smaller_than_its_own_backing_store`:
    // `spc` 2 (1024-byte clusters), 64 clusters, 4 reserved sectors, 2 FAT copies
    // of 1 sector each, so the data region starts at LBA 6 and the BPB declares
    // 134 sectors while the device has 166. `cluster_budget()` (`lib.rs:290`)
    // takes the *minimum* of the two totals, so it is 66 here and a larger device
    // cannot widen it: valid clusters are 2..=65, and cluster 66 is LBA 134-135 --
    // inside the device, outside the volume, filled with the canary so a read that
    // lands there shows up as data the volume does not own rather than as
    // plausible zeros.

    const WIDE_SPC: u8 = 2;
    const WIDE_CLUSTERS: u32 = 64;
    const WIDE_RESERVED: u16 = 4;
    /// Sectors the device has that the volume does not.
    const WIDE_SLACK: u64 = 32;
    /// What those sectors are filled with. A legitimate read of this volume's own
    /// data never contains it, so its presence anywhere is a positive reading of
    /// "reached outside the mounted region".
    const WIDE_CANARY: u8 = 0x5a;
    const WIDE_BPC: u64 = WIDE_SPC as u64 * 512;
    /// The last cluster the volume owns, and the first one it does not.
    const WIDE_LAST: u32 = 2 + WIDE_CLUSTERS - 1;
    const WIDE_PAST_END: u32 = 2 + WIDE_CLUSTERS;

    /// The seven shapes a cluster number can arrive in, split into the three rows
    /// the direct-helper tests loop. Together they are the acceptance set -- the
    /// reserved run, a number past the end of the volume, and the marker values a
    /// FAT table uses -- and they are disjoint, which
    /// `the_wide_fixture_declares_a_volume_smaller_than_its_own_backing_store`
    /// asserts so that "all seven refused" is a census and not a sample.
    const RESERVED_NUMBERS: &[u32] = &[0, 1];
    const PAST_THE_VOLUME: &[u32] = &[WIDE_PAST_END, 1_000_000, 0x0FFF_FFF0];
    /// `FAT_BAD` and `0x0FFF_FFFE` are what a FAT cell looks like when it is read
    /// as a cluster number instead of as a link.
    const MARKER_SHAPED: &[u32] = &[FAT_BAD, 0x0FFF_FFFE];
    const MALFORMED_START: &[u32] = &[
        0,
        1,
        WIDE_PAST_END,
        1_000_000,
        0x0FFF_FFF0,
        FAT_BAD,
        0x0FFF_FFFE,
    ];

    /// The same values as they arrive through the FAT. `0x0FFF_FFFE` is absent on
    /// purpose: as a *link* it is end-of-chain (`is_eoc` starts at `0x0FFF_FFF8`)
    /// and a walker that meets it stops, which is the correct answer. As a
    /// first-cluster field it is an out-of-range cluster number, so it stays in
    /// `MALFORMED_START`.
    const MALFORMED_LINK: &[u32] = &[0, 1, WIDE_PAST_END, 1_000_000, 0x0FFF_FFF0, FAT_BAD];

    /// Which part of the wide device an LBA belongs to, graded against the
    /// **volume the BPB describes** and not against the device's capacity.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Zone {
        Reserved,
        Fat,
        Data,
        /// Inside the device, outside the mounted volume.
        Past,
    }

    /// A device larger than the volume it holds, counting every sector attempt.
    ///
    /// Mounting one is legal here: the geometry guard at `lib.rs:256-261` only
    /// asks that the data region start below both totals, and a FAT32 volume is
    /// described by its own BPB, so sectors past `total_sectors32` belong to
    /// nothing this filesystem has a claim on -- yet this device serves them.
    /// That is exactly the shape the defect needs, and the only kind of device
    /// that can tell "refused" apart from "refused by the medium's accident".
    #[derive(Clone)]
    struct Wide {
        inner: std::sync::Arc<std::sync::Mutex<aios_storage_block::MemoryBlock>>,
        /// Read attempts, in order, refused ones included: counted before the
        /// device answers, so "the filesystem never asked" is a statement about
        /// this log and not about a return value.
        reads: std::sync::Arc<std::sync::Mutex<Vec<u64>>>,
        writes: std::sync::Arc<std::sync::Mutex<Vec<u64>>>,
        flushes: std::sync::Arc<std::sync::Mutex<usize>>,
        reserved: u64,
        fat_hi: u64,
        volume: u64,
        capacity: u64,
    }

    impl Wide {
        /// Put `image` -- whose BPB and device agree -- into a buffer `slack`
        /// sectors longer than the volume it declares, and fill the extra sectors
        /// with `WIDE_CANARY`.
        fn new(image: aios_storage_block::MemoryBlock, slack: u64) -> Self {
            let b = image.bytes();
            let reserved = u16::from_le_bytes([b[14], b[15]]) as u64;
            let num_fats = b[16] as u64;
            let fat_size = le_u32(b, 36) as u64;
            let volume = le_u32(b, 32) as u64;
            let capacity = volume + slack;
            assert_eq!(
                image.info().sector_count,
                volume,
                "the formatted fixture's device and its BPB have to agree before the slack is added"
            );
            let mut data = b.to_vec();
            data.resize(capacity as usize * 512, WIDE_CANARY);
            let inner = std::sync::Arc::new(std::sync::Mutex::new(
                aios_storage_block::MemoryBlock::new(data, 512),
            ));
            assert_eq!(
                inner.lock().expect("wide").info().sector_count,
                capacity,
                "the wider device really is wider"
            );
            Self {
                inner,
                reads: Default::default(),
                writes: Default::default(),
                flushes: Default::default(),
                reserved,
                fat_hi: reserved + num_fats * fat_size,
                volume,
                capacity,
            }
        }

        fn zone(&self, lba: u64) -> Zone {
            if lba < self.reserved {
                Zone::Reserved
            } else if lba < self.fat_hi {
                Zone::Fat
            } else if lba < self.volume {
                Zone::Data
            } else {
                Zone::Past
            }
        }

        fn volume_sectors(&self) -> u64 {
            self.volume
        }

        fn capacity_sectors(&self) -> u64 {
            self.capacity
        }

        fn reads_mark(&self) -> usize {
            self.reads.lock().expect("wide reads").len()
        }

        fn writes_mark(&self) -> usize {
            self.writes.lock().expect("wide writes").len()
        }

        fn reads_since(&self, mark: usize) -> Vec<u64> {
            self.reads.lock().expect("wide reads")[mark..].to_vec()
        }

        fn writes_since(&self, mark: usize) -> Vec<u64> {
            self.writes.lock().expect("wide writes")[mark..].to_vec()
        }

        fn zones(&self, lbas: &[u64]) -> Vec<Zone> {
            lbas.iter().map(|l| self.zone(*l)).collect()
        }

        fn write_zones(&self, mark: usize) -> Vec<Zone> {
            let w = self.writes.lock().expect("wide writes");
            self.zones(&w[mark..])
        }

        fn flushes(&self) -> usize {
            *self.flushes.lock().expect("wide flushes")
        }

        /// The bytes a next mount would see.
        fn bytes(&self) -> Vec<u8> {
            self.inner.lock().expect("wide").bytes().to_vec()
        }

        /// The backing store outside the volume.
        fn slack(&self) -> Vec<u8> {
            let b = self.bytes();
            b[(self.volume as usize) * 512..].to_vec()
        }
    }

    impl BlockDevice for Wide {
        fn info(&self) -> aios_storage_block::BlockInfo {
            self.inner.lock().expect("wide").info()
        }

        fn read_sector(
            &mut self,
            lba: u64,
            out: &mut [u8],
        ) -> Result<(), aios_storage_block::BlockError> {
            self.reads.lock().expect("wide reads").push(lba);
            self.inner.lock().expect("wide").read_sector(lba, out)
        }

        fn write_sector(
            &mut self,
            lba: u64,
            data: &[u8],
        ) -> Result<(), aios_storage_block::BlockError> {
            self.writes.lock().expect("wide writes").push(lba);
            self.inner.lock().expect("wide").write_sector(lba, data)
        }

        fn flush(&mut self) -> Result<(), aios_storage_block::SyncError> {
            *self.flushes.lock().expect("wide flushes") += 1;
            self.inner.lock().expect("wide").flush()
        }
    }

    /// Everything a refusal must leave alone, snapshotted before the call and
    /// compared after it.
    struct Untouched {
        reads: usize,
        writes: usize,
        flushes: usize,
        bytes: Vec<u8>,
    }

    impl Untouched {
        fn take(wide: &Wide) -> Self {
            Self {
                reads: wide.reads_mark(),
                writes: wide.writes_mark(),
                flushes: wide.flushes(),
                bytes: wide.bytes(),
            }
        }

        /// Asserts the three claims every refusal in this section owes -- no
        /// sector written, no barrier submitted, medium byte-identical -- and
        /// hands back the read attempts in the window. The reads are returned
        /// rather than asserted because the routes differ: a direct
        /// `read_cluster` refusal must name no sector at all, while a chain walk
        /// is entitled to consult the FAT to learn the link it then refuses.
        /// Saying which of the two a row claimed is the caller's job.
        fn assert_quiet(self, wide: &Wide, what: &str) -> Vec<u64> {
            let writes = wide.writes_since(self.writes);
            assert!(
                writes.is_empty(),
                "{what} wrote {:?} -- a refusal may not mutate the volume, still less the store outside it",
                wide.zones(&writes)
            );
            assert_eq!(wide.flushes(), self.flushes, "{what} submitted a barrier");
            assert_eq!(
                wide.bytes(),
                self.bytes,
                "{what} left the medium different from what the next mount would have read"
            );
            wide.reads_since(self.reads)
        }
    }

    /// A volume of `WIDE_CLUSTERS` clusters on a device `WIDE_SLACK` sectors
    /// larger than that volume, holding `/WIDE.TXT` of `n` bytes where byte `i` is
    /// `i as u8` -- the same self-describing pattern the read-range fixtures use,
    /// so a read of the right *count* from the wrong *place* cannot agree by
    /// accident.
    fn wide_volume(n: usize) -> (FatFilesystem, Wide, u32, u32) {
        let image = format_with_reserved(WIDE_SPC, WIDE_CLUSTERS, WIDE_RESERVED);
        let wide = Wide::new(image, WIDE_SLACK);
        let mut fs = FatFilesystem::open(Box::new(wide.clone()))
            .expect("mount a volume smaller than its backing store");
        let body: Vec<u8> = (0..n).map(|i| i as u8).collect();
        let h = fs
            .open(&p("/WIDE.TXT"), OpenFlags::CREATE)
            .expect("seed create");
        fs.write(h, &body).expect("seed write");
        fs.close(h).expect("seed close");
        let short = encode_83("WIDE.TXT").expect("short name");
        let (_, first, size, _) = fs.vol.find_in_dir(2, &short).expect("entry");
        assert_eq!(size as usize, n, "the fixture did not store what it wrote");
        assert!(
            (2..2 + WIDE_CLUSTERS).contains(&first),
            "the seed file has to live inside the volume, and it landed on cluster {}",
            first
        );
        (fs, wide, first, size)
    }

    /// Point `c`'s FAT link at `v`, in every FAT copy, through the crate's own
    /// writer so no cached FAT row can hide the new value from the next walk.
    fn set_link(fs: &mut FatFilesystem, c: u32, v: u32) {
        fs.vol.set_fat_entry(c, v).expect("corrupt a FAT link");
    }

    /// Rewrite a directory entry's 32-bit first-cluster field to `v` -- the other
    /// of the two places a cluster number reaches the read path, and the one no
    /// device can bounds-check on anybody's behalf.
    fn set_dir_first_cluster(fs: &mut FatFilesystem, dir: u32, idx: usize, v: u32) {
        let mut ent = fs.vol.read_dir_entry_at(dir, idx).expect("read the entry");
        ent[20..22].copy_from_slice(&((v >> 16) as u16).to_le_bytes());
        ent[26..28].copy_from_slice(&(v as u16).to_le_bytes());
        fs.vol
            .write_dir_entry_at(dir, idx, &ent)
            .expect("write the entry");
    }

    /// One direct-helper refusal, censused. Kept as a function so the three rows
    /// below cannot quietly assert less of each other than they assert of `0`.
    fn read_cluster_refuses(fs: &mut FatFilesystem, wide: &Wide, c: u32) {
        let snapshot = Untouched::take(wide);
        let got = fs.vol.read_cluster(c);
        assert!(
            matches!(got, Err(VfsError::Io)),
            "read_cluster({}): expected `Err(Io)`; it answered {} bytes and {} of them are the 0x{:02x} backing-store canary",
            c,
            got.as_ref().map_or(0, |b| b.len()),
            got.as_ref()
                .map_or(0, |b| b.iter().filter(|&&x| x == WIDE_CANARY).count()),
            WIDE_CANARY
        );
        let reads = snapshot.assert_quiet(wide, &format!("read_cluster({})", c));
        assert!(
            reads.is_empty(),
            "read_cluster({}) named {} sector(s) of the device before it refused: {:?}",
            c,
            reads.len(),
            wide.zones(&reads)
        );
    }

    /// **The fixture is part of the instrument.** "Outside the volume" needs a
    /// device that answers for those sectors, the two boundary clusters need to be
    /// one step apart, and the malformed set needs to be the whole set. If this
    /// test changes shape, the rows under it stop meaning what they say.
    #[test]
    fn the_wide_fixture_declares_a_volume_smaller_than_its_own_backing_store() {
        let (mut fs, wide, first, size) = wide_volume(1500);
        assert_eq!(
            fs.vol.bpb().bytes_per_cluster(),
            1024,
            "a cluster is two sectors"
        );
        assert_eq!(
            fs.vol.bpb().data_region_start(),
            wide.fat_hi,
            "the data region starts where the fixture grades its zones"
        );
        assert_eq!(wide.volume_sectors(), 134, "the BPB declares 134 sectors");
        assert_eq!(
            wide.capacity_sectors(),
            166,
            "the device has 32 more than that"
        );
        assert!(
            wide.capacity_sectors() > wide.volume_sectors(),
            "the slack is the whole point of the fixture"
        );
        // The budget is the *minimum* of the two totals, so the wider device does
        // not widen what the volume has -- the bound the adopted guard reads is the
        // volume's, not the medium's.
        assert_eq!(
            fs.vol.cluster_budget(),
            Some(66),
            "clusters 2..=65 are this volume's; 66 is not"
        );
        assert_eq!(
            wide.zone(fs.vol.bpb().cluster_to_lba(WIDE_LAST)),
            Zone::Data,
            "the last cluster inside the volume"
        );
        assert_eq!(
            wide.zone(fs.vol.bpb().cluster_to_lba(WIDE_PAST_END)),
            Zone::Past,
            "one cluster further is outside it, and the fixture knows the difference"
        );
        assert!(
            wide.slack().iter().all(|&b| b == WIDE_CANARY),
            "the store outside the volume is canary, so a read that lands there is visible"
        );
        // The device serves the out-of-volume sector rather than refusing it, and
        // refuses only past its own capacity. A fixture whose device refused at 134
        // would make every row below trivially green and prove nothing.
        let mut probe = wide.clone();
        let mut sec = [0u8; 512];
        probe
            .read_sector(wide.volume_sectors(), &mut sec)
            .expect("the device answers for the sector just past the volume");
        assert_eq!(
            sec[0], WIDE_CANARY,
            "and what it answers there is not this volume's"
        );
        assert!(
            probe.read_sector(wide.capacity_sectors(), &mut sec).is_err(),
            "the device still bounds-checks its own capacity, which is what makes an in-capacity read a *served* read"
        );
        // The two marker values the rows depend on, from the crate's own predicate.
        assert!(
            FatVol::is_eoc(0x0FFF_FFFE),
            "0x0FFF_FFFE ends a chain, so it is a legal link and an illegal cluster number"
        );
        assert!(
            !FatVol::is_eoc(FAT_BAD),
            "FAT_BAD does not end a chain, so a walk meets it as a cluster number"
        );
        // The three rows are disjoint and together are the seven shapes.
        let mut all: Vec<u32> = Vec::new();
        all.extend_from_slice(RESERVED_NUMBERS);
        all.extend_from_slice(PAST_THE_VOLUME);
        all.extend_from_slice(MARKER_SHAPED);
        assert_eq!(
            all.len(),
            7,
            "the three rows must hold seven values between them"
        );
        assert_eq!(
            all.as_slice(),
            MALFORMED_START,
            "and the start row has to be exactly those seven"
        );
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), 7, "no value may be counted twice");
        // The seed content itself, so a refusal below is not the fixture failing.
        assert_eq!(size, 1500);
        assert_eq!(fs.vol.chain_len(first).expect("chain length"), 2);
    }

    /// **The defect, rows `0` and `1`.** `cluster_to_lba` subtracts `2` from the
    /// caller's number in `u64`, so a debug build panicked on the subtraction while
    /// a release build wrapped it back inside the volume: cluster `0` named LBA 2-3
    /// -- the tail of this fixture's 4-sector reserved run. `format_with_reserved`
    /// writes LBA 0 (boot sector) and LBA 1 (FSInfo) and nothing at 2 or 3, its
    /// `backup boot` field is 0, and `MemoryBlock::sized` zero-fills the image, so
    /// the bytes that came back were plausible zeros rather than anything a caller
    /// would flag -- and cluster `1` named LBA 4-5, **the FAT tables themselves**.
    /// Both reads *succeeded*, because this device has those sectors. The guard is
    /// what makes the answer the same in both profiles and on a device that does not
    /// hand out the reserved region.
    #[test]
    fn read_cluster_refuses_the_two_cluster_numbers_the_volume_has_no_data_in() {
        let (mut fs, wide, _first, _size) = wide_volume(1500);
        for &c in RESERVED_NUMBERS {
            read_cluster_refuses(&mut fs, &wide, c);
        }
    }

    /// **The defect, the row a bounds-checking device hides.** Cluster 66 is a
    /// number this volume does not have and a sector range this device does answer:
    /// LBA 134-135, inside the backing store and outside the BPB's 134 sectors, and
    /// before the guard the read returned the canary as file content in *both*
    /// profiles. The other two values here were already `Err(Io)` -- from this
    /// device's bounds check, one read attempt deep, which is a property of the
    /// device and not of this filesystem. So all three are graded by the same
    /// census: no sector named at all.
    #[test]
    fn read_cluster_refuses_a_cluster_number_past_the_end_of_the_mounted_volume() {
        let (mut fs, wide, _first, _size) = wide_volume(1500);
        for &c in PAST_THE_VOLUME {
            read_cluster_refuses(&mut fs, &wide, c);
        }
    }

    /// **The defect, the two values a FAT cell holds when it is read as a cluster
    /// number.** Neither is end-of-chain from `read_cluster`'s point of view:
    /// `is_eoc` starts at `0x0FFF_FFF8`, so `FAT_BAD` is an ordinary number here, and
    /// `0x0FFF_FFFE` -- which ends a chain as a *link* -- names a cluster the volume
    /// does not have as a *field*. Both refused only because the device was asked
    /// for an LBA past its capacity before the guard existed.
    #[test]
    fn read_cluster_refuses_a_marker_value_as_a_cluster_number() {
        let (mut fs, wide, _first, _size) = wide_volume(1500);
        for &c in MARKER_SHAPED {
            read_cluster_refuses(&mut fs, &wide, c);
        }
    }

    /// **The guard is a bound, not a habit.** The first and the last cluster the
    /// volume owns are both read, both from the data region, with no write and no
    /// barrier, and the last one's bytes are the volume's own zeros rather than the
    /// canary. This row is green before the adoption and has to stay green after it:
    /// `2 <= c < cluster_budget()` refuses 66 and must not refuse 65.
    #[test]
    fn read_cluster_still_answers_for_the_first_and_last_cluster_inside_the_volume() {
        let (mut fs, wide, _first, _size) = wide_volume(1500);
        for c in [2u32, WIDE_LAST] {
            let snapshot = Untouched::take(&wide);
            let got = fs.vol.read_cluster(c).unwrap_or_else(|e| {
                panic!(
                    "cluster {} of {} is inside the volume and was refused with {:?}",
                    c, WIDE_LAST, e
                )
            });
            assert_eq!(got.len(), WIDE_BPC as usize, "cluster {} is one cluster", c);
            let reads = snapshot.assert_quiet(&wide, &format!("a legal read_cluster({})", c));
            assert_eq!(
                wide.zones(&reads),
                vec![wide.zone(fs.vol.bpb().cluster_to_lba(c)); WIDE_SPC as usize],
                "cluster {} asked for its own sectors and nothing else: {:?}",
                c,
                reads
            );
            assert!(
                !reads
                    .iter()
                    .any(|l| matches!(wide.zone(*l), Zone::Past | Zone::Reserved)),
                "cluster {} reached outside the data region: {:?}",
                c,
                wide.zones(&reads)
            );
        }
        // The volume's own unused cluster reads as the volume's zeros, which is the
        // control that makes the canary census above mean something.
        let last = fs.vol.read_cluster(WIDE_LAST).expect("the last cluster");
        assert!(
            last.iter().all(|&b| b == 0),
            "cluster {} is unused space inside this volume, so it reads as the volume's own zeros",
            WIDE_LAST
        );
        assert!(!last.contains(&WIDE_CANARY));
    }

    /// **`n == 0` returns `start` itself**, so `start` is the one cluster number
    /// that reaches the caller without being followed -- which is precisely what a
    /// corrupted directory entry carries. The zero-hop walk is tested on its own,
    /// then again with a hop to follow, where the pre-guard walk consulted the FAT
    /// for a cluster the volume does not have (and for `1_000_000`/`FAT_BAD` reached
    /// a sector outside the volume entirely). `first`, the root directory's own
    /// cluster and a legal hop all still resolve, so this is a bound and not a
    /// refusal of every input.
    #[test]
    fn nth_cluster_refuses_a_start_that_names_no_cluster_of_this_volume() {
        let (mut fs, wide, first, _size) = wide_volume(1500);
        let second = fs
            .vol
            .nth_cluster(first, 1)
            .expect("the seed file spans two clusters");
        for &c in MALFORMED_START {
            for n in [0u32, 1] {
                let snapshot = Untouched::take(&wide);
                let got = fs.vol.nth_cluster(c, n);
                assert!(
                    matches!(got, Err(VfsError::Io)),
                    "nth_cluster({}, {}): expected `Err(Io)`; the walk answered {:?}",
                    c,
                    n,
                    got
                );
                let reads = snapshot.assert_quiet(&wide, &format!("nth_cluster({}, {})", c, n));
                if n == 0 {
                    assert!(
                        reads.is_empty(),
                        "a zero-hop walk returns `start` as its answer, so it must read nothing to refuse it: {:?}",
                        wide.zones(&reads)
                    );
                } else {
                    assert!(
                        reads.iter().all(|l| wide.zone(*l) == Zone::Fat),
                        "following a link may consult the FAT and nothing else: {:?}",
                        wide.zones(&reads)
                    );
                }
            }
        }
        // The valid rows, unchanged by the guard.
        assert_eq!(fs.vol.nth_cluster(first, 0).expect("n == 0"), first);
        assert_eq!(fs.vol.nth_cluster(2, 0).expect("the root directory"), 2);
        assert_eq!(fs.vol.nth_cluster(first, 1).expect("one hop"), second);
    }

    /// **The second place a cluster number arrives: a FAT link.** A link is
    /// validated *before* it is followed, which is what keeps a corrupt link from
    /// becoming the argument of the next `fat_entry` -- the pre-guard walk happily
    /// returned cluster 66 as the file's own second cluster. Refusal is not repair:
    /// the link is left exactly as the fixture wrote it, and the walk is left with
    /// nothing but the FAT consulted.
    #[test]
    fn nth_cluster_refuses_a_link_that_names_a_cluster_this_volume_does_not_have() {
        let (mut fs, wide, first, _size) = wide_volume(1500);
        let second = fs
            .vol
            .nth_cluster(first, 1)
            .expect("the seed file spans two clusters");
        for &v in MALFORMED_LINK {
            set_link(&mut fs, first, v);
            let snapshot = Untouched::take(&wide);
            let got = fs.vol.nth_cluster(first, 1);
            assert!(
                matches!(got, Err(VfsError::Io)),
                "a link of {}: expected `Err(Io)`; the walk returned {:?}, which is a cluster the volume does not have",
                v,
                got
            );
            let reads = snapshot.assert_quiet(&wide, &format!("a link of {}", v));
            assert!(
                reads.iter().all(|l| wide.zone(*l) == Zone::Fat),
                "the walk may read the FAT to learn a link and may not read the link it learned: {:?}",
                wide.zones(&reads)
            );
            assert_eq!(
                fs.vol.fat_entry(first).expect("the link is still readable"),
                v,
                "refusing a link is not repairing it"
            );
        }
        // Restore the real chain: the refusal above is a bound on the link's value,
        // not a refusal to follow links.
        set_link(&mut fs, first, second);
        assert_eq!(
            fs.vol.nth_cluster(first, 1).expect("the restored link"),
            second
        );
    }

    /// **The corrupt continuation, through the public route.** The first cluster is
    /// legal and its 1024 bytes are copied into the caller's buffer; the second is
    /// cluster 66, which this device serves, so before the guard the public `read`
    /// returned the backing store outside the volume as file content -- in both
    /// profiles, and with `Ok`, not as an error.
    ///
    /// What is claimed is deliberately not "the buffer is untouched": a failed read
    /// here leaves the bytes it had already copied, because this crate makes no
    /// all-or-nothing promise on a read and inventing one in a fixture would be the
    /// false guarantee the batch warns about. The claims are that the *refused*
    /// cluster contributed nothing, that no byte came from outside the volume, that
    /// the cursor and the handle table did not move, and that the medium did not.
    #[test]
    fn the_public_read_refuses_a_corrupt_continuation_and_keeps_what_it_had_read() {
        let (mut fs, wide, first, _size) = wide_volume(1500);
        set_link(&mut fs, first, WIDE_PAST_END);
        set_link(&mut fs, WIDE_PAST_END, FAT_EOC);
        drop(fs);
        // A fresh mount, so the verdict is about the stored volume and not about a
        // handle this test happened to already hold.
        let mut fs =
            FatFilesystem::open(Box::new(wide.clone())).expect("remount over the corrupt link");
        let h = fs.open(&p("/WIDE.TXT"), OpenFlags::READ).expect("open");
        let handles = (fs.open.len(), fs.next_handle);
        let entry = *fs.open.get(&h.0).expect("the handle table");
        let snapshot = Untouched::take(&wide);
        let mut buf = vec![0xeeu8; 2048];
        let got = fs.read(h, &mut buf);
        assert!(
            matches!(got, Err(VfsError::Io)),
            "the public read of a chain whose second cluster is {} answered {:?}",
            WIDE_PAST_END,
            got
        );
        let reads = snapshot.assert_quiet(&wide, "a public read across a corrupt link");
        assert!(
            !reads.iter().any(|l| wide.zone(*l) == Zone::Past),
            "no sector outside the volume may be named, and the read log says it was: {:?}",
            wide.zones(&reads)
        );
        assert_eq!(
            &buf[..WIDE_BPC as usize],
            &read_pattern(0, WIDE_BPC as usize)[..],
            "the cluster it did read is still in the buffer -- a refusal here is not a rollback"
        );
        assert!(
            buf[WIDE_BPC as usize..].iter().all(|&b| b == 0xee),
            "and the refused cluster wrote no byte of it: {:?}",
            &buf[WIDE_BPC as usize..WIDE_BPC as usize + 8]
        );
        // The `0x5a` canary is a sound discriminator for a *sector* -- the slack region
        // is filled with it and the mounted region is not -- but it cannot be scanned
        // over this whole buffer: `read_pattern` is `(offset .. offset + len).map(|i| i
        // as u8)`, so the 1024 bytes this read is entitled to copy contain `0x5a` at
        // indices 90, 346, 602 and 858 by construction. A scan for it over `buf.iter()`
        // was measured red at the repaired bytes for that reason alone, which would have
        // read as a hole in the guard rather than as a fixture that can never pass. What
        // settles the claim instead is that every byte of the response is accounted for:
        // the prefix is the legal cluster's own pattern and the rest is the sentinel the
        // caller walked in with, so a byte from the slack region has nowhere to sit.
        {
            let mut want = read_pattern(0, WIDE_BPC as usize);
            want.append(&mut vec![0xeeu8; buf.len() - WIDE_BPC as usize]);
            assert_eq!(
                buf, want,
                "the whole response is the {} in-volume bytes plus untouched padding, so \
                 no byte of it came from outside the mounted volume",
                WIDE_BPC
            );
        }
        assert_eq!(
            *fs.open.get(&h.0).expect("the handle table after the read"),
            entry,
            "a refused read moved the cursor nor rewrote the handle"
        );
        assert_eq!(
            (fs.open.len(), fs.next_handle),
            handles,
            "no handle table change"
        );
        fs.close(h).expect("close");
    }

    /// **The corrupt first cluster, through the public route.** An entry for a file
    /// that exists, whose first-cluster field names cluster `0`, is the shape a
    /// directory nobody validated presents: before the guard `resolve` handed `0` to
    /// the handle table, `nth_cluster(0, 0)` returned `0`, and the file's "content"
    /// was the reserved region -- the boot sector and FSInfo -- in a release build,
    /// and a subtract-with-overflow panic in a debug one. The refusal reaches no
    /// sector at all, and the entry keeps both its cluster and its published
    /// length: refusing to read a bad chain is not repairing it.
    #[test]
    fn a_directory_entry_naming_cluster_zero_is_refused_before_any_sector_is_read() {
        let (mut fs, wide, first, size) = wide_volume(1500);
        let short = encode_83("WIDE.TXT").expect("short name");
        let (idx, f, s, _) = fs.vol.find_in_dir(2, &short).expect("entry");
        assert_eq!(
            (f, s),
            (first, size),
            "the entry the fixture reads is the one it wrote"
        );
        set_dir_first_cluster(&mut fs, 2, idx, 0);
        drop(fs);
        let mut fs =
            FatFilesystem::open(Box::new(wide.clone())).expect("remount over the corrupt entry");
        let h = fs
            .open(&p("/WIDE.TXT"), OpenFlags::READ)
            .expect("open names the entry it is told to");
        let snapshot = Untouched::take(&wide);
        let mut buf = vec![0xeeu8; 64];
        let got = fs.read(h, &mut buf);
        assert!(
            matches!(got, Err(VfsError::Io)),
            "an entry naming cluster 0 answered {:?} instead of refusing",
            got
        );
        let reads = snapshot.assert_quiet(&wide, "a read of an entry naming cluster 0");
        assert!(
            reads.is_empty(),
            "the read refused before naming a sector, not after one: {:?}",
            wide.zones(&reads)
        );
        assert!(
            buf.iter().all(|&b| b == 0xee),
            "the caller's buffer is exactly what it handed over: {:?}",
            &buf[..8]
        );
        let st = fs.stat(&p("/WIDE.TXT")).expect("stat");
        assert_eq!(
            st.len,
            u64::from(size),
            "refusing the content did not republish the length"
        );
        let (_, kept, kept_size, _) = fs.vol.find_in_dir(2, &short).expect("entry after");
        assert_eq!(kept, 0, "the corrupt first-cluster field was left in place");
        assert_eq!(kept_size, size, "and so was the size beside it");
        fs.close(h).expect("close");
    }

    /// **The shared-helper audit, as a measurement.** `read_cluster` and
    /// `nth_cluster` are also the write path's cluster arithmetic
    /// (`write_file_at` calls them at `lib.rs:1064` and `lib.rs:1065`, `zero_range`
    /// at `lib.rs:1109` and `lib.rs:1110`), so the adopted guard is felt there. What
    /// propagated is the malformed-identity refusal and nothing else, and it made
    /// the write do strictly *less* to the medium: before the guard, a chain
    /// `first -> 66 -> EOC` let `write_file_at` read the slack, splice 7 payload
    /// bytes into it, write it back and report `Ok(())` -- 1024 bytes changed outside
    /// the mounted volume, in both profiles. Now the walk refuses the link, the
    /// rollback it then runs finds the chain already the length it was and writes
    /// nothing, and no allocation is charged.
    #[test]
    fn a_write_onto_a_malformed_link_is_refused_without_writing_anywhere() {
        let (mut fs, wide, first, size) = wide_volume(1500);
        set_link(&mut fs, first, WIDE_PAST_END);
        set_link(&mut fs, WIDE_PAST_END, FAT_EOC);
        let free_before = fs.vol.free_clusters().expect("free before");
        let mut chain = first;
        let mut len = size;
        let snapshot = Untouched::take(&wide);
        let got = fs
            .vol
            .write_file_at(&mut chain, WIDE_BPC, b"payload", &mut len);
        assert!(
            matches!(got, Err(VfsError::Io)),
            "a write whose second cluster is {} answered {:?}",
            WIDE_PAST_END,
            got
        );
        let reads = snapshot.assert_quiet(&wide, "a write onto a cluster the volume does not have");
        assert!(
            reads.iter().all(|l| wide.zone(*l) == Zone::Fat),
            "the write may consult the FAT for the chain and may not touch the link it is refusing: {:?}",
            wide.zones(&reads)
        );
        assert_eq!(chain, first, "the caller's chain identity is what it was");
        assert_eq!(len, size, "and so is the length it would have published");
        assert_eq!(
            fs.vol.free_clusters().expect("free after"),
            free_before,
            "the refusal charged the volume nothing"
        );
        assert_eq!(
            fs.vol.fat_entry(first).expect("the link"),
            WIDE_PAST_END,
            "and it did not repair the link on the write's behalf"
        );
    }

    /// **The control that says no write policy was touched.** A beyond-EOF write
    /// allocates, zero-fills its hole, publishes the longer length and reads back
    /// exactly that -- every sector it names inside the volume, the slack still all
    /// canary. This is green before the adoption and must be green after it. The
    /// allocator already bounds its scan by the same `cluster_budget()` the guard
    /// reads (`lib.rs:576`), so a cluster a legitimate write can be handed is a
    /// cluster the guard cannot refuse, which is why no allocator, barrier or
    /// rollback change was needed here and none was made.
    #[test]
    fn a_legitimate_sparse_write_still_zero_fills_its_hole_inside_the_volume() {
        let (mut fs, wide, _first, _size) = wide_volume(500);
        let h = fs
            .open(&p("/WIDE.TXT"), OpenFlags::WRITE)
            .expect("open for write");
        fs.seek(h, SeekFrom::Start(2500)).expect("seek past EOF");
        let wm = wide.writes_mark();
        fs.write(h, b"tail")
            .expect("a sparse write inside a 64-cluster volume is legal");
        fs.close(h).expect("close publishes the length");
        let wz = wide.write_zones(wm);
        assert!(
            !wz.contains(&Zone::Past),
            "the write named {} sector(s) and none of them outside the volume",
            wz.len()
        );
        assert!(
            wz.contains(&Zone::Data),
            "and it really did write the volume's own data sectors: {:?}",
            wz
        );
        assert!(
            wide.slack().iter().all(|&b| b == WIDE_CANARY),
            "the backing store outside the volume is exactly as `Wide::new` left it"
        );
        let h = fs
            .open(&p("/WIDE.TXT"), OpenFlags::READ)
            .expect("reopen for read");
        let mut buf = vec![0xeeu8; 2504];
        assert_eq!(fs.read(h, &mut buf).expect("the whole file"), 2504);
        assert_eq!(
            &buf[..500],
            &read_pattern(0, 500)[..],
            "the bytes that were there are still there"
        );
        assert!(
            buf[500..2500].iter().all(|&b| b == 0),
            "and the hole reads as zeros, not as whatever the medium held"
        );
        assert_eq!(&buf[2500..], b"tail");
        fs.close(h).expect("close");
    }

    /// **A bound is not a habit.** An empty buffer and a cursor at or past EOF ask
    /// the device for nothing on this volume too, on both routes -- the direct
    /// helper and the public cursor. A guard written as a blanket refusal, or a
    /// fixture that only tested refusals, would be caught here rather than
    /// somewhere it could look like success.
    #[test]
    fn an_empty_or_past_eof_read_asks_the_wide_device_for_nothing() {
        let (mut fs, wide, first, size) = wide_volume(1500);
        let snapshot = Untouched::take(&wide);
        let mut buf = [0xeeu8; 8];
        assert_eq!(
            fs.vol
                .read_file(first, size, u64::from(size), &mut buf)
                .expect("at EOF"),
            0
        );
        assert_eq!(
            fs.vol
                .read_file(first, size, 99_000, &mut buf)
                .expect("past EOF"),
            0
        );
        let mut empty: [u8; 0] = [];
        assert_eq!(
            fs.vol
                .read_file(first, size, 0, &mut empty)
                .expect("an empty buffer"),
            0
        );
        let reads = snapshot.assert_quiet(&wide, "an empty or past-EOF read");
        assert!(
            reads.is_empty(),
            "a read that returns zero bytes asks the device for none: {:?}",
            reads
        );
        let h = fs
            .open(&p("/WIDE.TXT"), OpenFlags::READ)
            .expect("open for the cursor row");
        fs.seek(h, SeekFrom::Start(u64::from(size)))
            .expect("seek to exactly the length");
        let at_eof = wide.reads_mark();
        let mut at_end = [0xeeu8; 16];
        assert_eq!(fs.read(h, &mut at_end).expect("read at EOF"), 0);
        assert!(
            wide.reads_since(at_eof).is_empty(),
            "the public route asks for nothing either: {:?}",
            wide.reads_since(at_eof)
        );
        assert!(
            at_end.iter().all(|&b| b == 0xee),
            "and leaves the buffer alone"
        );
        fs.close(h).expect("close");
    }

    /// **Nothing speculative about a short chain.** A chain that ends where it says
    /// is read whole, cluster for cluster, from the volume's own sectors, and the hop
    /// past its end is the refusal it has always been -- before the adoption and
    /// after it. Retained as the control that prices "no short-chain policy came
    /// with this batch" rather than asserting it.
    #[test]
    fn a_chain_that_ends_where_it_says_is_read_whole_and_one_hop_past_it_refuses() {
        let (mut fs, wide, first, size) = wide_volume(1500);
        let second = fs
            .vol
            .nth_cluster(first, 1)
            .expect("the seed file spans two clusters");
        assert!(
            (2..2 + WIDE_CLUSTERS).contains(&second),
            "both clusters of a 1500-byte file are inside the volume, and {} is not",
            second
        );
        assert_eq!(fs.vol.chain_len(first).expect("chain length"), 2);
        let snapshot = Untouched::take(&wide);
        let mut buf = vec![0u8; 1500];
        assert_eq!(
            fs.vol
                .read_file(first, size, 0, &mut buf)
                .expect("the whole file"),
            1500
        );
        assert_eq!(buf, read_pattern(0, 1500), "and from the right places");
        let reads = snapshot.assert_quiet(&wide, "a whole-file read of a valid chain");
        assert!(
            reads
                .iter()
                .all(|l| matches!(wide.zone(*l), Zone::Data | Zone::Fat)),
            "a legitimate read names this volume's data and the FAT that describes it: {:?}",
            wide.zones(&reads)
        );
        assert!(
            matches!(fs.vol.nth_cluster(first, 2), Err(VfsError::Io)),
            "one hop past the end-of-chain was a refusal before this batch and stays one"
        );
    }

    // ---- Phase 4: which cluster numbers a chain walk may hand back ----
    //
    // Phase 3 bounded the two helpers that *read one cluster* (`read_cluster`,
    // `nth_cluster`). The two helpers that *enumerate a chain* -- `cluster_lbas`
    // and `chain_tail` -- tested only `c < 2` and the step count, so a cluster
    // number at or above `cluster_budget()` walked straight on: `cluster_lbas`
    // pushed that cluster's LBA before it had asked the FAT anything, and both
    // then handed the number to `fat_entry`, which derives a FAT-sector LBA from
    // any `u32` it is given. The rows below measure that gap on the `Wide`
    // fixture Phase 3 declared -- a 134-sector BPB volume on a 166-sector device,
    // the extra sectors full of `WIDE_CANARY` -- and then state the policy the
    // adoption installs: an identity this mounted volume does not have is refused
    // with the same `Io` the loop already returns for `c < 2`, before an LBA is
    // computed and before a sector is named. `cluster_budget` is the volume's own
    // bound and is asserted at 66 in each fixture, so `66` is *exclusive*: 65 is a
    // cluster this volume has and 66 is not.
    //
    // The census is deliberately split in two, because the two access classes are
    // not the same claim. A read of a FAT sector is how a walk learns the link it
    // then refuses, and the rows assert that it *does* happen (`Zone::Fat`, and
    // not an empty census); a read or write of a sector at or past
    // `volume_sectors()` belongs to nothing this filesystem has a claim on, and
    // that is what every row here forbids.

    /// **A start at or above the volume's bound, graded by what it names.** The
    /// seven shapes are the census Phase 3 already proved for `read_cluster`, so
    /// `0` and `1` are controls refused by the older test and the other five are
    /// the gap. Two of those five came back `Ok`: a first-cluster field of
    /// `WIDE_PAST_END` whose own FAT cell ends the chain made `cluster_lbas`
    /// return LBA 134 -- a sector of the backing store outside the volume -- and
    /// the caller then read it as directory content. The rest refused, but only
    /// after `fat_entry` had asked the device for an LBA derived from the hostile
    /// number (7816 for `1_000_000`, 2097156 for `FAT_BAD`), which is why this row
    /// grades the sector census and not just the verdict: `Err(Io)` after naming
    /// such a sector is not the behaviour the mounted-volume policy asks for.
    #[test]
    fn cluster_lbas_refuses_every_start_that_names_no_cluster_of_this_volume() {
        let (mut fs, wide, _, _) = wide_volume(1024);
        // The corrupt start has to be a *usable* one, or the walk falls off into
        // cluster 0 and refuses for the older `c < 2` reason, hiding the shape.
        set_link(&mut fs, WIDE_PAST_END, FAT_EOC);
        assert_eq!(
            fs.vol.cluster_budget(),
            Some(WIDE_PAST_END as u64),
            "clusters 2..=65 are this volume's; the bound itself is not"
        );
        for c in MALFORMED_START {
            let snapshot = Untouched::take(&wide);
            let got = fs.vol.cluster_lbas(*c);
            let reads = snapshot.assert_quiet(
                &wide,
                &format!("cluster_lbas({}) over a malformed start", c),
            );
            assert!(
                matches!(got, Err(VfsError::Io)),
                "cluster_lbas({}) handed back {:?} -- {} is not a data cluster of a volume \
                 whose budget is {}",
                c,
                got,
                c,
                WIDE_PAST_END
            );
            assert!(
                reads.is_empty(),
                "cluster_lbas({}) named {:?} before it refused: {:?}",
                c,
                wide.zones(&reads),
                reads
            );
        }
    }

    /// **The link, which is where a corrupt volume actually puts these numbers.**
    /// The root's own cluster is valid, so the walk must reach the FAT to learn
    /// what it is linked to, and a FAT read inside the FAT region is legal -- this
    /// row asserts one happened rather than crediting a refusal that never looked.
    /// What is not legal is continuing onto a cluster the volume does not own:
    /// `2 -> 66 -> EOC` came back `Ok([6, 134])`, and `1_000_000`, `FAT_BAD` and
    /// `0x0FFF_FFF0` made `fat_entry` ask for a sector the device only answers (or
    /// refuses) on its own capacity. Every link now stops at the loop top with
    /// `Io`, and the reads of the whole walk are FAT sectors.
    #[test]
    fn cluster_lbas_refuses_a_link_that_names_a_cluster_this_volume_does_not_have() {
        let (mut fs, wide, _, _) = wide_volume(1024);
        set_link(&mut fs, WIDE_PAST_END, FAT_EOC);
        for link in MALFORMED_LINK {
            set_link(&mut fs, 2, *link);
            let fat0_lba = evict_first_fat_copy(&mut fs.vol, 2);
            let snapshot = Untouched::take(&wide);
            let got = fs.vol.cluster_lbas(2);
            let reads =
                snapshot.assert_quiet(&wide, &format!("cluster_lbas(2) over a link of {}", link));
            assert!(
                matches!(got, Err(VfsError::Io)),
                "a root chain linked to {} handed back {:?}",
                link,
                got
            );
            assert!(
                reads.iter().all(|l| wide.zone(*l) == Zone::Fat),
                "the walk may consult the FAT that describes the chain and may not reach \
                 past it: {:?}",
                wide.zones(&reads)
            );
            assert!(
                reads.contains(&fat0_lba),
                "with the copy-0 sector evicted, the walk's only way to learn the planted \
                 link is a device read of LBA {fat0_lba}: {:?}",
                wide.zones(&reads)
            );
            assert_eq!(
                fs.vol.fat_entry(2).unwrap(),
                *link & 0x0FFF_FFFF,
                "a link refusal has to come from the FAT itself (cache or device), \
                 not from looking elsewhere"
            );
        }
    }

    /// **Exclusive, and measured at the boundary.** The budget is one past the
    /// last cluster the volume owns, so 65 must still answer as a chain and 66
    /// must not. A guard written against `budget - 1` satisfies every other row in
    /// this section and fails here, which is the only reason this row exists next
    /// to the two censuses. The valid side is asserted as an LBA and not only as a
    /// verdict: cluster 65's first sector is 132, and 132-133 are the last two
    /// sectors inside a 134-sector volume.
    #[test]
    fn the_exclusive_budget_boundary_keeps_the_last_cluster_and_refuses_one_past_it() {
        let (mut fs, wide, _, _) = wide_volume(1024);
        set_link(&mut fs, WIDE_LAST, FAT_EOC);
        set_link(&mut fs, WIDE_PAST_END, FAT_EOC);
        let last_lba = fs.vol.bpb().cluster_to_lba(WIDE_LAST);
        assert_eq!(
            fs.vol
                .cluster_lbas(WIDE_LAST)
                .expect("the volume's last cluster is a cluster"),
            vec![last_lba],
            "and it is a one-cluster chain, at the volume's own end"
        );
        assert_eq!(
            fs.vol
                .chain_tail(WIDE_LAST)
                .expect("the tail of a one-cluster chain"),
            WIDE_LAST,
            "the last cluster of the volume is a legal tail for the write path"
        );
        assert_eq!(fs.vol.chain_len(WIDE_LAST).expect("its length"), 1);
        assert_eq!(wide.zone(last_lba), Zone::Data);
        assert_eq!(
            last_lba + 1,
            wide.volume_sectors() - 1,
            "132 and 133 are the last two sectors this volume owns"
        );
        for beyond in [WIDE_PAST_END, WIDE_PAST_END + 1] {
            assert!(
                matches!(fs.vol.cluster_lbas(beyond), Err(VfsError::Io)),
                "cluster {} is at or past the bound and the walk accepted it",
                beyond
            );
            assert!(
                matches!(fs.vol.chain_tail(beyond), Err(VfsError::Io)),
                "cluster {} is at or past the bound and became a chain tail",
                beyond
            );
        }
    }

    /// **`chain_tail`, which is the walker a write uses.** It computes no LBA, so
    /// what it leaks is the cluster number it hands back as the chain's tail:
    /// `grow_to` links `set_fat_entry(tail, new)` onto whatever it returns and
    /// `append_dir_entry` allocates onto it, neither of which has any business
    /// belonging to a cluster outside the volume. `Ok(66)` was the pre-adoption
    /// answer for `2 -> 66 -> EOC`. The start census is repeated here in the
    /// tail's own terms because the two walkers are independent guards, and the
    /// valid last-cluster answer stays `Ok(65)` (the boundary row above).
    #[test]
    fn chain_tail_refuses_the_same_malformed_shapes_its_start_walk_refuses() {
        let (mut fs, wide, _, _) = wide_volume(1024);
        set_link(&mut fs, WIDE_PAST_END, FAT_EOC);
        for c in MALFORMED_START {
            let snapshot = Untouched::take(&wide);
            let got = fs.vol.chain_tail(*c);
            let reads = snapshot.assert_quiet(&wide, &format!("chain_tail({})", c));
            assert!(
                matches!(got, Err(VfsError::Io)),
                "chain_tail({}) answered {:?} as the tail of a chain",
                c,
                got
            );
            assert!(
                reads.is_empty(),
                "chain_tail({}) consulted {:?} before it refused: {:?}",
                c,
                wide.zones(&reads),
                reads
            );
        }
        set_link(&mut fs, 2, WIDE_PAST_END);
        let snapshot = Untouched::take(&wide);
        let got = fs.vol.chain_tail(2);
        let reads = snapshot.assert_quiet(
            &wide,
            "chain_tail over a root chain linked out of the volume",
        );
        assert!(
            matches!(got, Err(VfsError::Io)),
            "the tail of a chain linked to {} was {:?}",
            WIDE_PAST_END,
            got
        );
        assert!(
            reads.iter().all(|l| wide.zone(*l) == Zone::Fat),
            "a tail walk may read the FAT and nothing outside the volume: {:?}",
            wide.zones(&reads)
        );
        assert!(
            wide.slack().iter().all(|&b| b == WIDE_CANARY),
            "the store outside the volume still holds only its canary: {:?}",
            &wide.slack()[..8]
        );
    }

    /// **A reachable caller, through the public route.** `FileSystem::read_dir`
    /// walks a directory's chain and then reads every sector of every cluster it
    /// was handed, so an out-of-volume LBA is not a theoretical return value --
    /// provided the scan actually reaches it. An empty slot terminates the scan, so
    /// this row first fills the root's first cluster with live entries: with no
    /// terminator in the first cluster, the enumeration moves to the next LBA the
    /// chain named, and that is where the walk's returned identity becomes a device
    /// access. The sector census is graded *before* the verdict, so the run prints
    /// which sectors the enumeration asked for rather than only that it answered
    /// `Ok`. Reads of the FAT and of sectors inside the volume are legitimate here
    /// and are expected; a read at or past `volume_sectors()` belongs to nothing
    /// this filesystem has a claim on. The fills are ordinary writes to ordinary
    /// slots made before the snapshot, so they are not charged to the refusal.
    #[test]
    fn a_directory_enumeration_that_would_follow_the_chain_outside_the_volume_refuses() {
        let (mut fs, wide, _, _) = wide_volume(1024);
        for i in 0..32 {
            let slot = fs.vol.read_dir_entry_at(2, i).expect("read a root slot");
            if slot[0] == 0x00 {
                let fill = make_entry(
                    &encode_83(&format!("FILL{i:02}.TXT")).expect("8.3 name"),
                    0,
                    2,
                    8,
                );
                fs.vol
                    .write_dir_entry_at(2, i, &fill)
                    .expect("a slot of the root's first cluster is inside the volume");
            }
        }
        set_link(&mut fs, WIDE_PAST_END, FAT_EOC);
        set_link(&mut fs, 2, WIDE_PAST_END);
        let snapshot = Untouched::take(&wide);
        let got = fs.read_dir(&p("/"));
        let reads = snapshot.assert_quiet(
            &wide,
            "read_dir of a root chain that leaves the mounted volume",
        );
        assert!(
            reads.iter().all(|l| *l < wide.volume_sectors()),
            "an enumeration may read this volume's sectors and the FAT that describes them, \
             and named {:?}: {:?}",
            wide.zones(&reads),
            reads
        );
        match &got {
            Ok(entries) => panic!(
                "read_dir(\"/\") answered Ok with {} entries over a root chain whose second \
                 cluster is {}, outside the volume",
                entries.len(),
                WIDE_PAST_END
            ),
            Err(VfsError::Io) => {}
            Err(other) => panic!(
                "read_dir(\"/\") refused with {:?}, not the mounted-volume identity `Io`",
                other
            ),
        }
        assert!(
            wide.slack().iter().all(|&b| b == WIDE_CANARY),
            "the slack was never read into the namespace, so it is still all canary: {:?}",
            &wide.slack()[..8]
        );
    }

    /// **The write route, graded by what reaches the medium.** A directory slot
    /// index of 32 on a 32-slots-per-cluster volume resolves to the chain's
    /// *second* cluster, and here that cluster is `WIDE_PAST_END`: `cluster_lbas`
    /// handed `dir_slot` LBA 134, and `write_dir_entry_at` read the canary sector,
    /// spliced an entry into it and wrote it back. That is a persistent mutation
    /// outside the mounted volume, made while nobody had asked for a repair. The
    /// walk now refuses before the slot arithmetic, the medium is byte-identical,
    /// and there is no write in the census to grade.
    #[test]
    fn a_directory_slot_that_lands_outside_the_volume_is_written_nowhere() {
        let (mut fs, wide, _, _) = wide_volume(1024);
        set_link(&mut fs, WIDE_PAST_END, FAT_EOC);
        set_link(&mut fs, 2, WIDE_PAST_END);
        let ent = make_entry(
            &encode_83("OUTSIDE.TXT").expect("8.3 name"),
            0,
            WIDE_LAST,
            8,
        );
        let snapshot = Untouched::take(&wide);
        let got = fs.vol.write_dir_entry_at(2, 32, &ent);
        let reads = snapshot.assert_quiet(
            &wide,
            "a directory slot one cluster past the end of the volume",
        );
        assert!(
            matches!(got, Err(VfsError::Io)),
            "writing slot 32 of a chain linked to {} answered {:?}",
            WIDE_PAST_END,
            got
        );
        assert!(
            reads.iter().all(|l| wide.zone(*l) == Zone::Fat),
            "the refusal may read the FAT and may not touch the sector it is refusing: {:?}",
            wide.zones(&reads)
        );
        assert!(
            wide.slack().iter().all(|&b| b == WIDE_CANARY),
            "the 32 sectors outside the volume are still all canary: {:?}",
            &wide.slack()[..8]
        );
    }

    /// **A refused append charges nothing, because the refusal is earlier.**
    /// `append_dir_entry` scans the chain first and only then asks `chain_tail`
    /// for the tail it will link a new cluster onto, so with the walk refusing at
    /// its loop top `alloc_cluster` is never reached: the volume's free count is
    /// what it was and the FAT cell holding the corrupt link still holds it. The
    /// pre-adoption run failed this row's write census with at least one write
    /// graded `Data` and none graded `Fat`, and that assert fires before the
    /// medium-identity one, so what it measured is the write and not its
    /// aftermath. No rollback, barrier or partial-mutation policy changes here;
    /// what this batch buys on this route is that the refusal is earlier, so
    /// nothing is written or charged at all. This row drives `cluster_lbas`, the
    /// first of the two walks to run here; the shape only `chain_tail` can answer
    /// for is the direct census above.
    #[test]
    fn an_append_onto_a_tail_outside_the_volume_charges_the_volume_nothing() {
        let (mut fs, wide, _, _) = wide_volume(1024);
        set_link(&mut fs, WIDE_PAST_END, FAT_EOC);
        set_link(&mut fs, 2, WIDE_PAST_END);
        let free_before = fs.vol.free_clusters().expect("free before");
        let ent = make_entry(&encode_83("GROWN.TXT").expect("8.3 name"), 0, 0, 0);
        let snapshot = Untouched::take(&wide);
        let got = fs.vol.append_dir_entry(2, &ent);
        let reads = snapshot.assert_quiet(
            &wide,
            "an append onto a chain that leaves the mounted volume",
        );
        assert!(
            matches!(got, Err(VfsError::Io)),
            "an append onto a chain linked to {} answered {:?}",
            WIDE_PAST_END,
            got
        );
        assert!(
            reads.iter().all(|l| wide.zone(*l) == Zone::Fat),
            "the scan that was refused read {:?} and nothing outside the volume",
            wide.zones(&reads)
        );
        assert_eq!(
            fs.vol.free_clusters().expect("free after"),
            free_before,
            "a refused append charged the volume no cluster"
        );
        assert_eq!(
            fs.vol.fat_entry(2).expect("the link"),
            WIDE_PAST_END,
            "and refusing an append did not repair the chain it refused"
        );
    }

    /// **No valid chain got shorter, and no bound got confused.** A root directory
    /// whose chain legitimately spans every cluster that is nobody else's -- 2 -> 4
    /// -> 5 -> ... -> 65, ending where it says, cluster 3 left to the seeded file
    /// so the walk names only clusters nothing else owns -- is still one LBA per
    /// cluster with tail 65 and length 63, every sector inside the volume, and the
    /// enumeration still finds the file the fixture wrote. 63 hops is below the
    /// step bound (66) on purpose: this is also where a guard that mixed up the
    /// cluster bound and the step bound would show. The enumeration of a directory
    /// whose entries really do run past one cluster is `Phase 3`'s neighbour in the
    /// R13 rows (`r13_directory_growth_into_second_cluster_sp2`), which this batch
    /// leaves in place and re-runs rather than restating.
    #[test]
    fn a_directory_chain_that_reaches_the_last_cluster_still_walks_whole() {
        let (mut fs, wide, _, _) = wide_volume(1024);
        for c in 4..WIDE_LAST {
            set_link(&mut fs, c, c + 1);
        }
        set_link(&mut fs, 2, 4);
        set_link(&mut fs, WIDE_LAST, FAT_EOC);
        let owned = 1 + (WIDE_LAST - 4 + 1) as usize;
        let lbas = fs
            .vol
            .cluster_lbas(2)
            .expect("a chain of clusters the volume owns");
        assert_eq!(lbas.len(), owned, "one LBA per cluster, not one per sector");
        assert_eq!(
            fs.vol.chain_len(2).expect("cluster count"),
            owned as u32,
            "and the length the write path reads is the same count"
        );
        assert_eq!(
            fs.vol.chain_tail(2).expect("the tail of a valid chain"),
            WIDE_LAST,
            "the walk still stops where a valid chain stops"
        );
        assert_eq!(
            lbas.last(),
            Some(&fs.vol.bpb().cluster_to_lba(WIDE_LAST)),
            "and ends on the volume's last cluster's own first sector"
        );
        assert!(
            lbas.iter().all(|l| wide.zone(*l) == Zone::Data),
            "every LBA it hands a caller is this volume's data region: {:?}",
            wide.zones(&lbas)
        );
        let entries = fs
            .read_dir(&p("/"))
            .expect("the enumeration answers from inside the volume");
        assert!(
            entries.iter().any(|e| e.name == "WIDE.TXT"),
            "names: {:?}",
            entries
                .iter()
                .map(|e| e.name.clone())
                .collect::<Vec<String>>()
        );
    }

    // ---- Phase 5: which clusters the file-size directory scanner may read ----
    //
    // Phases 3 and 4 bounded the paths that read a file's *data*: `read_cluster`,
    // `nth_cluster`, `cluster_lbas`, `chain_tail`. The fifth path that turns a
    // cluster number into a sector is `set_file_size` (lib.rs:1144), the scanner
    // that publishes a length into a directory entry, and its loop top (lib.rs:1160)
    // bounded the walk only by a step count. So a cluster number that names no
    // cluster of this volume -- a child directory's `first-cluster` field past the
    // `fc >= 2` test at lib.rs:1180, or a FAT `next` link taken at lib.rs:1190 --
    // was fed to `cluster_to_lba` (lib.rs:62-64) and read as directory data at
    // lib.rs:1165-1166, and a match found in whatever that read returned wrote a
    // 4-byte length back through lib.rs:1185. Two of those shapes, `0` and `1`,
    // underflow that arithmetic outright: a debug build panics inside `Bpb`, a
    // release build wraps onto a sector of the reserved run or the second FAT copy.
    //
    // The rows below measure that on the same `Wide` fixture -- a 134-sector BPB
    // volume on a 166-sector device, slack full of `WIDE_CANARY` -- and then state
    // the policy the adoption installs: a cluster this volume does not have is
    // declined at the loop top with the walk's existing `break 'chain`, so the scan
    // continues with the directories it can still read and the call ends in the
    // `Err(VfsError::Io)` (lib.rs:1197) that a no-match has always returned.
    // Declining is not repairing: nothing is written, freed or re-linked.
    //
    // The access classes are two, and the census separates them. Reading the first
    // FAT copy is how a walk learns the link it then refuses, and a row asserts that
    // it happens. Reading the second FAT copy is never legitimate here, because
    // `fat_entry` (lib.rs:360-370) consults only the first. Reading the reserved run
    // or a slack sector *as directory data* is the defect.

    /// The first and second FAT copies of the wide fixture: reserved run 4
    /// sectors, one sector each. `fat_entry` reads only the first copy, so a
    /// read at `WIDE_FAT1` is never legitimate -- while a walk that learns a
    /// link from `WIDE_FAT0` (by device read or by a cache hit of that
    /// sector) is exactly what should happen.
    const WIDE_FAT0: u64 = WIDE_RESERVED as u64;
    const WIDE_FAT1: u64 = WIDE_RESERVED as u64 + 1;

    /// Evict the FAT copy-0 sector holding `cluster`'s cell from the cache and
    /// return its LBA. `set_link` writes through the cache, so after it the
    /// sector is warm and a walk could learn the link from a cache hit that
    /// leaves no trace in the device log -- a pre-existing cache entry is not
    /// proof the walk observed anything. Evicting forces the walk's
    /// `fat_entry(cluster)` to read the sector from the device, so a census
    /// taken after this call can prove the walk observed the link by requiring
    /// that LBA in its read list.
    fn evict_first_fat_copy(fs: &mut FatVol, cluster: u32) -> u64 {
        let region = ((cluster as usize * 4) / fs.sector_size()) as u64;
        fs.fat_cache.remove(&region);
        WIDE_FAT0 + region
    }

    /// The links a root chain can be given that name no cluster of this volume: the
    /// exclusive bound itself, one past it, an ordinary large number, the `BAD`
    /// marker and the reserved marker. `0x0FFF_FFFE` is absent as a *link* because
    /// `is_eoc` (lib.rs:281-283) stops the walk at it, which is the right answer; it
    /// stays in `MALFORMED_START`, where it arrives as a first-cluster field.
    const SCANNER_PAST_SHAPES: &[u32] = &[
        WIDE_PAST_END,
        WIDE_PAST_END + 1,
        1_000_000,
        0x0FFF_FFF0,
        FAT_BAD,
    ];

    /// A cluster number that is one this volume has, that no directory entry inside
    /// this volume names, and that therefore can only be matched by an entry written
    /// outside it.
    const UNNAMED_TARGET: u32 = 50;

    /// Sectors a size scan is never entitled to name: the reserved run, the second
    /// FAT copy, and anything at or past the BPB volume.
    fn scanner_illegal_reads(wide: &Wide, reads: &[u64]) -> Vec<u64> {
        reads
            .iter()
            .filter(|l| matches!(wide.zone(**l), Zone::Reserved | Zone::Past) || **l == WIDE_FAT1)
            .copied()
            .collect()
    }

    /// Fill the low `n` slots of the root's first cluster with live file entries, so
    /// a scan of the root reaches the chain link instead of stopping at the first
    /// `0x00` slot. The fills name cluster 2, which is never the target these rows
    /// pass, so they can neither match nor be pushed as children.
    fn fill_root_slots(fs: &mut FatFilesystem, n: usize) {
        for i in 0..n {
            let slot = fs.vol.read_dir_entry_at(2, i).expect("read a root slot");
            if slot[0] == 0x00 {
                let fill = make_entry(
                    &encode_83(&format!("FILL{i:02}.TXT")).expect("8.3 name"),
                    0,
                    2,
                    8,
                );
                fs.vol
                    .write_dir_entry_at(2, i, &fill)
                    .expect("a slot of the root's first cluster is inside the volume");
            }
        }
    }

    /// Write a plausible-looking directory sector at `lba` whose *first* entry names
    /// `target`, followed by a `0x00` terminator, so a scan that reaches the sector
    /// matches there and goes no further. Used only on a disposable fixture copy, in
    /// a sector the mounted volume does not own.
    fn forge_dir_sector(fs: &mut FatFilesystem, lba: u64, target: u32) {
        let mut sec = vec![0u8; 512];
        let ent = make_entry(&encode_83("FORGED.TXT").expect("8.3 name"), 0, target, 0);
        sec[0..32].copy_from_slice(&ent);
        fs.vol
            .write_raw_sector(lba, &sec)
            .expect("forge a directory sector outside the mounted volume");
    }

    /// A census window for a call that is *expected* to write. Phase 3's `Untouched`
    /// grades a refusal, which must write nothing; a size update inside the volume is
    /// the correct behaviour here, so what this checks is that no write or read left
    /// the volume and that the medium outside it is byte-for-byte what the fixture
    /// made it. It returns both censuses so each row can name the write it wanted.
    struct ScanCensus {
        reads: usize,
        writes: usize,
        flushes: usize,
        slack: Vec<u8>,
    }

    impl ScanCensus {
        fn take(wide: &Wide) -> Self {
            Self {
                reads: wide.reads_mark(),
                writes: wide.writes_mark(),
                flushes: wide.flushes(),
                slack: wide.slack(),
            }
        }

        fn check(self, wide: &Wide, what: &str) -> (Vec<u64>, Vec<u64>) {
            let reads = wide.reads_since(self.reads);
            let writes = wide.writes_since(self.writes);
            for l in reads.iter().chain(writes.iter()) {
                assert!(
                    !matches!(wide.zone(*l), Zone::Reserved | Zone::Past) && *l != WIDE_FAT1,
                    "{what} named LBA {} ({:?}) -- outside the directories this volume owns",
                    l,
                    wide.zone(*l)
                );
            }
            assert_eq!(wide.flushes(), self.flushes, "{what} submitted a barrier");
            assert_eq!(
                wide.slack(),
                self.slack,
                "{what} left the store outside the volume different from what the fixture wrote"
            );
            (reads, writes)
        }
    }

    /// **The root's own identity.** The mount gate bounds `root_cluster` only as
    /// non-zero (lib.rs:98) and the geometry pair at lib.rs:256-261, so a BPB naming
    /// cluster 66 as its root mounts, and the scanner seeds its stack with that
    /// number (lib.rs:1148) without asking it. The out-of-volume sector is zeroed
    /// first so the read that reaches it stops there rather than cascading through
    /// the canary: this row's claim is the single access the scanner has no right to
    /// make, and after the adoption it makes none -- the call still ends in the
    /// no-match `Io`, which is what a root the volume does not have should cost.
    #[test]
    fn the_size_scanner_refuses_a_root_cluster_the_volume_does_not_have() {
        let mut image = format_with_reserved(WIDE_SPC, WIDE_CLUSTERS, WIDE_RESERVED);
        image.bytes_mut()[44..48].copy_from_slice(&WIDE_PAST_END.to_le_bytes());
        let wide = Wide::new(image, WIDE_SLACK);
        let mut fs = FatFilesystem::open(Box::new(wide.clone()))
            .expect("mount a volume whose BPB root cluster is outside it");
        assert_eq!(fs.root_cluster(), WIDE_PAST_END);
        assert_eq!(
            fs.vol.cluster_budget(),
            Some(WIDE_PAST_END as u64),
            "the seeded root is the bound itself, so it is not a cluster of this volume"
        );
        let outside = fs.vol.bpb().cluster_to_lba(WIDE_PAST_END);
        assert_eq!(wide.zone(outside), Zone::Past);
        fs.vol
            .write_raw_sector(outside, &vec![0u8; 512])
            .expect("zero the out-of-volume root sector");
        let census = ScanCensus::take(&wide);
        let got = fs.vol.set_file_size(UNNAMED_TARGET, 42);
        let (reads, writes) = census.check(
            &wide,
            "set_file_size over a root cluster outside the volume",
        );
        assert!(
            reads.is_empty(),
            "a root the volume does not have was read as directory data: {:?} {:?}",
            reads,
            wide.zones(&reads)
        );
        assert!(
            matches!(got, Err(VfsError::Io)),
            "set_file_size seeded with cluster {} answered {:?}",
            WIDE_PAST_END,
            got
        );
        assert!(
            writes.is_empty(),
            "and it wrote {:?} while doing so",
            wide.zones(&writes)
        );
    }

    /// **Below the data region, which is where `0` and `1` go.** A child identity of
    /// `0` or `1` is already refused by the `fc >= 2` test at lib.rs:1180, so the
    /// only route that puts them in the walk is a FAT link. Then lib.rs:1165-1166 computes
    /// `data_region_start + (cl as u64 - 2) * spc`, which underflows for both: a
    /// debug build panics inside `Bpb` and a release build wraps -- cluster 0 lands on
    /// LBA 2, inside the four-sector reserved run, and cluster 1 lands on LBA 4-5,
    /// where 5 is the second FAT copy that `fat_entry` never consults. Either way the
    /// scanner read a sector as directory data that holds no directory. The root's
    /// first cluster is filled so the scan reaches the link at all.
    #[test]
    fn the_size_scanner_follows_a_link_below_the_data_region_into_the_reserved_run() {
        let (mut fs, wide, _, _) = wide_volume(1024);
        fill_root_slots(&mut fs, 32);
        for link in [0u32, 1] {
            set_link(&mut fs, 2, link);
            let fat0_lba = evict_first_fat_copy(&mut fs.vol, 2);
            let census = ScanCensus::take(&wide);
            let got = fs.vol.set_file_size(WIDE_LAST, 42);
            let (reads, _writes) = census.check(
                &wide,
                &format!("set_file_size over a root chain linked to {}", link),
            );
            assert!(
                scanner_illegal_reads(&wide, &reads).is_empty(),
                "cluster {} is not in this volume's data region, and the scan of it named {:?} ({:?})",
                link,
                reads,
                wide.zones(&reads)
            );
            assert!(
                reads.contains(&fat0_lba),
                "with the copy-0 sector evicted, the walk's only way to learn the planted \
                 link is a device read of LBA {fat0_lba}: {:?}",
                wide.zones(&reads)
            );
            assert_eq!(
                fs.vol.fat_entry(2).unwrap(),
                link & 0x0FFF_FFFF,
                "a link refusal has to come from the first FAT copy (cache or device), which is legal: {:?}",
                wide.zones(&reads)
            );
            assert!(
                matches!(got, Err(VfsError::Io)),
                "a root chain linked to {} answered {:?}",
                link,
                got
            );
            set_link(&mut fs, 2, FAT_EOC);
        }
    }

    /// **At, past, and far past the bound, as links.** `66` resolves to LBA 134 --
    /// inside the 166-sector device, outside the 134-sector volume, and the sector the
    /// scan reads next; `67`, `1_000_000`, `0x0FFF_FFF0` and `FAT_BAD` resolve past the
    /// device, where a refusal comes from the medium rather than from the volume's own
    /// bound, and the attempt itself is still a read named outside the mounted region.
    /// Every shape is refused at the loop top instead, and the FAT read that produced
    /// the link stays in the census -- the walk is allowed to learn what it refuses.
    #[test]
    fn the_size_scanner_refuses_a_link_one_past_the_bound_before_reading_it_as_directory_data() {
        let (mut fs, wide, _, _) = wide_volume(1024);
        fill_root_slots(&mut fs, 32);
        for link in SCANNER_PAST_SHAPES {
            set_link(&mut fs, 2, *link);
            let fat0_lba = evict_first_fat_copy(&mut fs.vol, 2);
            let census = ScanCensus::take(&wide);
            let got = fs.vol.set_file_size(WIDE_LAST, 42);
            let (reads, _writes) = census.check(
                &wide,
                &format!("set_file_size over a root chain linked to {}", link),
            );
            assert!(
                scanner_illegal_reads(&wide, &reads).is_empty(),
                "the scan followed a link to {} into {:?} ({:?})",
                link,
                reads,
                wide.zones(&reads)
            );
            assert!(
                reads.contains(&fat0_lba),
                "with the copy-0 sector evicted, the walk's only way to learn the planted \
                 link is a device read of LBA {fat0_lba}: {:?}",
                wide.zones(&reads)
            );
            assert_eq!(
                fs.vol.fat_entry(2).unwrap(),
                *link & 0x0FFF_FFFF,
                "the walk learns the link from the FAT (first copy, cache or device), and nothing else outside the volume's own directories: {:?}",
                wide.zones(&reads)
            );
            assert!(
                matches!(got, Err(VfsError::Io)),
                "a root chain linked to {} answered {:?}",
                link,
                got
            );
            set_link(&mut fs, 2, FAT_EOC);
        }
    }

    /// **The child identities, which is how a directory entry puts a cluster number
    /// in the walk.** All seven shapes of `MALFORMED_START` are appended to the root
    /// as `ATTR_DIRECTORY` entries. `0` and `1` are controls the older `fc >= 2` test
    /// already refuses; the other five pass it and become stack entries, and each one
    /// is a sector number the volume does not own. Nothing here matches, so the call
    /// is the no-match `Io` -- the defect is entirely in what got read on the way.
    #[test]
    fn a_corrupt_child_directory_identity_reaches_no_sector_outside_the_volume() {
        let (mut fs, wide, _, _) = wide_volume(1024);
        for (i, fc) in MALFORMED_START.iter().enumerate() {
            let ent = make_entry(
                &encode_83(&format!("BAD{i}")).expect("8.3 name"),
                ATTR_DIRECTORY,
                *fc,
                0,
            );
            fs.vol
                .append_dir_entry(2, &ent)
                .expect("append a corrupt child directory to the root");
        }
        let census = ScanCensus::take(&wide);
        let got = fs.vol.set_file_size(UNNAMED_TARGET, 42);
        let (reads, writes) = census.check(
            &wide,
            "set_file_size over five corrupt child directory identities",
        );
        assert!(
            scanner_illegal_reads(&wide, &reads).is_empty(),
            "child first-cluster fields of {:?} were walked into {:?} ({:?})",
            MALFORMED_START,
            reads,
            wide.zones(&reads)
        );
        assert!(
            writes.is_empty(),
            "a scan that found nothing wrote {:?}",
            wide.zones(&writes)
        );
        assert!(
            matches!(got, Err(VfsError::Io)),
            "a scan whose only matches live outside the volume answered {:?}",
            got
        );
    }

    /// **The size-field write, which is the part a read cannot show.** Cluster 66 has
    /// no directory, so one is forged into its first sector: an entry naming
    /// `UNNAMED_TARGET`, which no entry inside the volume names. Pre-adoption the scan
    /// reaches LBA 134, matches there, splices the length in and writes the sector back,
    /// and returns `Ok(())` -- a published size that lives outside the mounted volume
    /// while the file's real entry keeps its old length. The adoption declines cluster
    /// 66 at the loop top, so the forged entry is never read, nothing is written, and
    /// the call answers the no-match `Io`. The bytes of the sector are compared to what
    /// the fixture wrote, which is the claim that survives the census.
    #[test]
    fn a_forged_directory_entry_outside_the_volume_moves_no_size_field() {
        let (mut fs, wide, _, _) = wide_volume(1024);
        let outside = fs.vol.bpb().cluster_to_lba(WIDE_PAST_END);
        assert_eq!(wide.zone(outside), Zone::Past);
        forge_dir_sector(&mut fs, outside, UNNAMED_TARGET);
        let ent = make_entry(
            &encode_83("BADDIR").expect("8.3 name"),
            ATTR_DIRECTORY,
            WIDE_PAST_END,
            0,
        );
        fs.vol
            .append_dir_entry(2, &ent)
            .expect("name the out-of-volume cluster as a child directory");
        let before = fs
            .vol
            .read_raw_sector(outside)
            .expect("read the forged sector back");
        let census = ScanCensus::take(&wide);
        let got = fs.vol.set_file_size(UNNAMED_TARGET, 4242);
        let (reads, writes) = census.check(
            &wide,
            "set_file_size whose only matching entry is a forgery outside the volume",
        );
        assert!(
            matches!(got, Err(VfsError::Io)),
            "the scanner reported {:?} after finding a length to publish in LBA {}, \
             a sector this volume does not own",
            got,
            outside
        );
        assert!(
            writes.is_empty(),
            "it wrote {:?} ({:?}) to publish that length",
            writes,
            wide.zones(&writes)
        );
        assert!(
            scanner_illegal_reads(&wide, &reads).is_empty(),
            "and it read {:?} ({:?}) on the way",
            reads,
            wide.zones(&reads)
        );
        assert_eq!(
            fs.vol.read_raw_sector(outside).expect("re-read"),
            before,
            "the 4-byte size field of an entry outside the volume moved"
        );
    }

    /// **The bound is exclusive, and the last cluster is not a refusal.** Cluster 65
    /// (LBA 132-133) is the volume's own, holds a directory the scanner is pushed into,
    /// and must still be scanned and written. A guard that refused `budget - 1` satisfies
    /// every other row in this section and fails here, which is why this row grades the
    /// write's LBA and not only the verdict.
    #[test]
    fn the_size_scanner_still_updates_the_last_cluster_of_this_volume() {
        let (mut fs, wide, _, _) = wide_volume(1024);
        assert_eq!(fs.vol.cluster_budget(), Some(WIDE_PAST_END as u64));
        let last_lba = fs.vol.bpb().cluster_to_lba(WIDE_LAST);
        assert_eq!(
            last_lba + 1,
            wide.volume_sectors() - 1,
            "132 and 133 are the last two sectors this volume owns"
        );
        assert_eq!(wide.zone(last_lba), Zone::Data);
        set_link(&mut fs, WIDE_LAST, FAT_EOC);
        let file = make_entry(&encode_83("TAIL.TXT").expect("8.3 name"), 0, WIDE_LAST, 0);
        fs.vol
            .write_dir_entry_at(WIDE_LAST, 0, &file)
            .expect("an entry naming the volume's last cluster");
        let dir = make_entry(
            &encode_83("TAILDIR").expect("8.3 name"),
            ATTR_DIRECTORY,
            WIDE_LAST,
            0,
        );
        fs.vol
            .append_dir_entry(2, &dir)
            .expect("name that cluster as a child directory");
        let census = ScanCensus::take(&wide);
        fs.vol
            .set_file_size(WIDE_LAST, 4242)
            .expect("the volume's own last cluster is a cluster");
        let (reads, writes) = census.check(
            &wide,
            "a size update whose entry lives in the volume's last cluster",
        );
        assert_eq!(
            writes,
            vec![last_lba],
            "exactly one sector moved, and it is the one holding the entry"
        );
        assert!(
            reads.contains(&last_lba),
            "the scanner read the directory it was updating: {:?}",
            reads
        );
        let ent = fs
            .vol
            .read_dir_entry_at(WIDE_LAST, 0)
            .expect("read the entry back");
        assert_eq!(
            u32::from_le_bytes([ent[28], ent[29], ent[30], ent[31]]),
            4242,
            "the length published into the volume's last cluster"
        );
    }

    /// **What the scanner is for, kept whole.** A directory cluster of 1024 bytes
    /// holds 32 entries, so an entry at slot 20 sits in the cluster's *second* sector
    /// and is reachable only if the scan honors `nsec` -- the defect that made the
    /// 17th file of a directory unupdateable (`directory_entries_use_every_sector_of_a_cluster`).
    /// And a file three directories deep is still found by name and published through
    /// the public write path, which is the ordinary case the tightening must not break.
    #[test]
    fn a_valid_second_sector_or_nested_entry_still_gets_its_size_updated() {
        let (mut fs, wide, _, _) = wide_volume(1024);
        fill_root_slots(&mut fs, 20);
        let sec2 = make_entry(
            &encode_83("SEC2.TXT").expect("8.3 name"),
            0,
            UNNAMED_TARGET,
            0,
        );
        fs.vol
            .write_dir_entry_at(2, 20, &sec2)
            .expect("an entry in the root cluster's second sector");
        let census = ScanCensus::take(&wide);
        fs.vol
            .set_file_size(UNNAMED_TARGET, 99)
            .expect("the second sector of a directory cluster is scannable");
        let (reads, writes) = census.check(&wide, "a size update at root slot 20");
        let second_sector = fs.vol.bpb().cluster_to_lba(2) + 1;
        assert!(
            reads.contains(&second_sector) && writes.contains(&second_sector),
            "slot 20 of a 32-slot cluster lives in LBA {}, and the scan's census is {:?}",
            second_sector,
            reads
        );
        let ent = fs.vol.read_dir_entry_at(2, 20).expect("re-read slot 20");
        assert_eq!(u32::from_le_bytes([ent[28], ent[29], ent[30], ent[31]]), 99);
        fs.create_dir(&p("/a")).expect("nested control: /a");
        fs.create_dir(&p("/a/b")).expect("nested control: /a/b");
        let h = fs
            .open(&p("/a/b/deep.txt"), OpenFlags::CREATE)
            .expect("create inside a nested directory");
        assert_eq!(
            fs.write(h, b"0123456789")
                .expect("a nested write publishes its length"),
            10
        );
        fs.close(h).expect("close");
        assert_eq!(
            fs.stat(&p("/a/b/deep.txt"))
                .expect("stat the nested file")
                .len,
            10,
            "the length the nested scan published is what a later lookup reads back"
        );
    }

    /// **The publication caller, which is the one that has data already on the
    /// medium.** `FileSystem::write` calls this scanner at lib.rs:1520 to publish the
    /// new length. A corrupt sibling directory entry in the root is pushed *after* the
    /// valid subdirectory that holds the file, and the scanner pops last-in-first-out,
    /// so the corrupt identity is walked first. Pre-adoption that walk reads the slack
    /// and the reserved run, collects a garbage cluster from the canary, and then fails
    /// on a device error -- so the public `write` returns `Io` even though its bytes
    /// were already written, and the file's length stays what it was. Post-adoption the
    /// corrupt sibling is declined at the loop top, the valid subdirectory is still
    /// scanned, and the write commits. What is *not* claimed here: no rollback, and no
    /// promise that the data written before the publication is unwound if any later
    /// failure occurs.
    #[test]
    fn a_public_write_publishes_its_size_without_reading_a_corrupt_sibling_directory() {
        let (mut fs, wide, _, _) = wide_volume(1024);
        fs.create_dir(&p("/keep")).expect("a valid subdirectory");
        let (_, keep_fc, _, _) = fs
            .vol
            .find_in_dir(2, &encode_83("KEEP").expect("8.3 name"))
            .expect("the subdirectory's entry");
        let h = fs
            .open(&p("/keep/DEST.TXT"), OpenFlags::CREATE)
            .expect("create inside it");
        assert_eq!(fs.write(h, b"01234567").expect("first write"), 8);
        let bad = make_entry(
            &encode_83("BADDIR").expect("8.3 name"),
            ATTR_DIRECTORY,
            WIDE_PAST_END,
            0,
        );
        fs.vol
            .append_dir_entry(2, &bad)
            .expect("a corrupt sibling pushed after the valid one");
        let census = ScanCensus::take(&wide);
        let got = fs.write(h, b"ABCD");
        let (reads, writes) = census.check(&wide, "the public write's size publication");
        assert_eq!(
            got.expect("the publication reaches the valid subdirectory, not the corrupt sibling"),
            4
        );
        assert!(
            !writes.is_empty() && writes.iter().all(|l| *l < wide.volume_sectors()),
            "the write published inside the volume: {:?} {:?}",
            writes,
            wide.zones(&writes)
        );
        assert!(
            reads
                .iter()
                .any(|l| *l == fs.vol.bpb().cluster_to_lba(keep_fc)),
            "the scan has to read the subdirectory that holds the entry: {:?}",
            reads
        );
        assert_eq!(
            fs.stat(&p("/keep/DEST.TXT")).expect("stat").len,
            12,
            "the published length is what a fresh lookup reads"
        );
        fs.close(h)
            .expect("close flushes what the publication committed");
    }

    /// **The truncate caller, which is the one that can claim nothing changed.**
    /// `open()` with `TRUNCATE` calls the scanner at lib.rs:1461, before the resolve
    /// that read the entry and before any handle exists, so a refusal there mutates
    /// nothing and a success mutates exactly the entry's length. Same LIFO shape as the
    /// publication row: today the corrupt sibling is walked first, and the canary it
    /// reads leads the scan into the reserved run and then into a device error, which
    /// `open` propagates as `Io` for a file whose directory entry is perfectly ordinary.
    /// After the adoption the truncate succeeds, one sector moves, and it is the sector
    /// of the file's own directory entry.
    #[test]
    fn a_public_truncate_refuses_before_reaching_a_sector_outside_the_volume() {
        let (mut fs, wide, _, _) = wide_volume(1024);
        fs.create_dir(&p("/keep")).expect("a valid subdirectory");
        let (_, keep_fc, _, _) = fs
            .vol
            .find_in_dir(2, &encode_83("KEEP").expect("8.3 name"))
            .expect("the subdirectory's entry");
        let entry_lba = fs.vol.bpb().cluster_to_lba(keep_fc);
        let h = fs
            .open(&p("/keep/DEST.TXT"), OpenFlags::CREATE)
            .expect("create inside it");
        assert_eq!(fs.write(h, b"0123456789ABCDEF").expect("seed write"), 16);
        fs.close(h).expect("close flushes the seed write");
        let bad = make_entry(
            &encode_83("BADDIR").expect("8.3 name"),
            ATTR_DIRECTORY,
            WIDE_PAST_END,
            0,
        );
        fs.vol
            .append_dir_entry(2, &bad)
            .expect("a corrupt sibling pushed after the valid one");
        let census = ScanCensus::take(&wide);
        let opened = fs.open(&p("/keep/DEST.TXT"), OpenFlags::TRUNCATE);
        let (reads, writes) = census.check(&wide, "the public truncate's size publication");
        let h = opened.expect("a truncate of a real file is not refused for its sibling's sake");
        fs.close(h).expect("close");
        assert_eq!(
            writes,
            vec![entry_lba],
            "exactly the sector holding the file's directory entry moved"
        );
        assert!(
            reads.contains(&entry_lba),
            "and the scan got there by reading it: {:?}",
            reads
        );
        assert_eq!(
            fs.stat(&p("/keep/DEST.TXT")).expect("stat").len,
            0,
            "the truncation published"
        );
    }

    // ------------------------------------------------------------------
    // read-run batching: `read_file` gathers physically contiguous cluster
    // runs and issues ONE multi-sector device read per run (work id
    // model-load-path), instead of one request per sector. `ReadCounter`
    // (above, next to `Logged`) counts batched `read` calls vs per-sector
    // `read_sector` calls so the request count is asserted, not just timed.
    // ------------------------------------------------------------------

    /// Build a 4-cluster chain rooted at 3 whose link order is given by
    /// `links` (e.g. `[6, 4, 5]` makes 3 -> 6 -> 4 -> 5 -> EOC), writing
    /// one distinct byte pattern into each cluster in chain order.
    fn build_chain_fs(
        links: &[u32],
    ) -> (FatFilesystem, ReadCounterProbe) {
        let (dev, probe) = ReadCounter::new(format(2, 64)); // spc=2: 1 KiB clusters
        let mut fs = FatFilesystem::open(Box::new(dev)).expect("mount");
        let bpc = fs.vol.bpb().bytes_per_cluster() as usize;
        let chain = [3u32]
            .iter()
            .chain(links.iter())
            .copied()
            .collect::<Vec<u32>>();
        for (i, &cl) in chain.iter().enumerate() {
            fs.vol
                .write_cluster(cl, &vec![b'A' + i as u8; bpc])
                .unwrap();
        }
        for w in 0..links.len() {
            fs.vol.set_fat_entry(chain[w], chain[w + 1]).unwrap();
        }
        fs.vol.set_fat_entry(*chain.last().unwrap(), FAT_EOC).unwrap();
        (fs, probe)
    }

    #[test]
    fn a_contiguous_chain_reads_as_one_device_request_for_the_whole_run() {
        let (mut fs, probe) = build_chain_fs(&[4, 5, 6]); // 3 -> 4 -> 5 -> 6
        probe.reset();
        let mut buf = vec![0u8; 4096];
        let n = fs.vol.read_file(3, 4096, 0, &mut buf).unwrap();
        assert_eq!(n, 4096);
        for (i, chunk) in buf.chunks(1024).enumerate() {
            assert!(
                chunk.iter().all(|&b| b == b'A' + i as u8),
                "cluster {i} content in chain order"
            );
        }
        assert_eq!(
            probe.batched(),
            1,
            "one batched read for the whole contiguous run"
        );
        assert_eq!(
            probe.batched_sectors(),
            8,
            "8 sectors (4 KiB) in that one request"
        );
    }

    #[test]
    fn a_fragmented_chain_reads_one_request_per_run_and_stays_correct() {
        // 3 -> 6 -> 8 -> 5: no two consecutive clusters are LBA-adjacent, so
        // every run is a single cluster.
        let (mut fs, probe) = build_chain_fs(&[6, 8, 5]);
        probe.reset();
        let mut buf = vec![0u8; 4096];
        let n = fs.vol.read_file(3, 4096, 0, &mut buf).unwrap();
        assert_eq!(n, 4096);
        for (i, chunk) in buf.chunks(1024).enumerate() {
            assert!(
                chunk.iter().all(|&b| b == b'A' + i as u8),
                "cluster {i} content follows the CHAIN, not the LBA order"
            );
        }
        assert_eq!(
            probe.batched(),
            4,
            "one batched read per single-cluster run"
        );
        assert_eq!(probe.batched_sectors(), 8);
    }

    #[test]
    fn a_chain_with_one_adjacent_pair_merges_only_that_pair() {
        // 3 -> 6 -> 4 -> 5: runs are {3}, {6}, {4,5} — 4 and 5 are
        // LBA-adjacent, so they merge into one request.
        let (mut fs, probe) = build_chain_fs(&[6, 4, 5]);
        probe.reset();
        let mut buf = vec![0u8; 4096];
        let n = fs.vol.read_file(3, 4096, 0, &mut buf).unwrap();
        assert_eq!(n, 4096);
        for (i, chunk) in buf.chunks(1024).enumerate() {
            assert!(chunk.iter().all(|&b| b == b'A' + i as u8));
        }
        assert_eq!(probe.batched(), 3, "runs {{3}}, {{6}}, {{4,5}}");
        assert_eq!(probe.batched_sectors(), 8);
    }

    #[test]
    fn a_mid_cluster_read_batches_the_whole_clusters_between_head_and_tail() {
        let (mut fs, probe) = build_chain_fs(&[4, 5, 6]); // contiguous 3..6
        probe.reset();
        // Read [100, 4000): partial head cluster 3, whole clusters 4 and 5,
        // partial tail cluster 6.
        let mut buf = vec![0u8; 3900];
        let n = fs.vol.read_file(3, 4096, 100, &mut buf).unwrap();
        assert_eq!(n, 3900);
        let expect: Vec<u8> = (100..4000u32)
            .map(|off| b'A' + (off / 1024) as u8)
            .collect();
        assert_eq!(buf, expect);
        // head (1 cluster via read_cluster) + middle run (2 clusters in one
        // request) + tail (1 cluster) = 3 batched reads covering 4 KiB.
        assert_eq!(probe.batched(), 3, "head + one run + tail");
        assert_eq!(probe.batched_sectors(), 8, "the whole 4 KiB, batched");
    }

    #[test]
    fn a_read_past_the_chain_end_still_returns_a_short_read() {
        let (mut fs, probe) = build_chain_fs(&[4]); // 3 -> 4 -> EOC
        probe.reset();
        let mut buf = vec![0u8; 8192];
        // The chain holds 2 clusters (2048 B) but the caller asks for 8 KiB.
        let n = fs.vol.read_file(3, 8192, 0, &mut buf).unwrap();
        assert_eq!(n, 2048, "short read at EOC, same as the per-cluster loop");
        assert!(buf[..2048].iter().all(|&b| b == b'A' || b == b'B'));
        assert_eq!(probe.batched(), 1, "the 2-cluster contiguous run is one request");
    }

    // ------------------------------------------------------------------
    // fs-bench: host-only MemFs vs FAT32 timing harness (work id fs-bench).
    // Both filesystems are driven through the same `FileSystem` trait.
    // Run manually:
    //   cargo test -p aios-fatfs --release -- --ignored fs_bench --nocapture
    // Prints a markdown table of medians (5 runs per scenario); results are
    // committed in docs/research/FS_BENCH.md.
    // ------------------------------------------------------------------

    use std::time::Instant;

    const BENCH_RUNS: usize = 5;
    const BENCH_CHUNK: usize = 4096;

    fn bench_median(mut v: Vec<f64>) -> f64 {
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        v[v.len() / 2]
    }

    fn new_memfs() -> Box<dyn FileSystem> {
        Box::new(aios_vfs::MemFs::new())
    }

    fn new_fatfs() -> Box<dyn FileSystem> {
        // 1 KiB clusters (spc=2, the geometry every existing fatfs test uses),
        // 8 MiB volume: room for a 1 MiB file, 1000 small files and a
        // 1000-entry directory at once.
        Box::new(open_dev(format(2, 8192)))
    }

    fn populate(fs: &mut dyn FileSystem, path: &Path, size: usize) {
        let h = fs.open(path, OpenFlags::CREATE).unwrap();
        let buf = vec![0xA5u8; BENCH_CHUNK];
        let mut w = 0;
        while w < size {
            let n = core::cmp::min(BENCH_CHUNK, size - w);
            assert_eq!(fs.write(h, &buf[..n]).unwrap(), n);
            w += n;
        }
        fs.close(h).unwrap();
    }

    /// Timed: open(CREATE) + sequential 4 KiB writes + close. Returns ns for the whole op.
    fn bench_seq_write(fs: &mut dyn FileSystem, size: usize) -> f64 {
        let t = Instant::now();
        let h = fs.open(&p("/big.bin"), OpenFlags::CREATE).unwrap();
        let buf = vec![0xA5u8; BENCH_CHUNK];
        let mut w = 0;
        while w < size {
            let n = core::cmp::min(BENCH_CHUNK, size - w);
            assert_eq!(fs.write(h, &buf[..n]).unwrap(), n);
            w += n;
        }
        fs.close(h).unwrap();
        t.elapsed().as_nanos() as f64
    }

    /// Timed: open(READ) + sequential 4 KiB reads to EOF + close. Returns ns for the whole op.
    fn bench_seq_read(fs: &mut dyn FileSystem, path: &Path, size: usize) -> f64 {
        let t = Instant::now();
        let h = fs.open(path, OpenFlags::READ).unwrap();
        let mut buf = vec![0u8; BENCH_CHUNK];
        let mut got = 0usize;
        loop {
            let n = fs.read(h, &mut buf).unwrap();
            if n == 0 {
                break;
            }
            assert!(buf[..n].iter().all(|&b| b == 0xA5), "read back what was written");
            got += n;
        }
        fs.close(h).unwrap();
        assert_eq!(got, size);
        t.elapsed().as_nanos() as f64
    }

    /// Timed: count x (create + write 64 B + close + stat + remove). Returns ns per file op.
    fn bench_small_files(fs: &mut dyn FileSystem, count: usize) -> f64 {
        let t = Instant::now();
        for i in 0..count {
            let path = p(&format!("/F{i:04}.TMP"));
            let h = fs.open(&path, OpenFlags::CREATE).unwrap();
            assert_eq!(fs.write(h, &[0x5Au8; 64]).unwrap(), 64);
            fs.close(h).unwrap();
            assert_eq!(fs.stat(&path).unwrap().len, 64);
            fs.remove(&path).unwrap();
        }
        t.elapsed().as_nanos() as f64 / count as f64
    }

    /// Setup: /bench with `count` files (untimed). Timed: read_dir, median of
    /// BENCH_RUNS listings. Returns ns per listing.
    fn bench_dir_listing(fs: &mut dyn FileSystem, count: usize) -> f64 {
        fs.create_dir(&p("/bench")).unwrap();
        for i in 0..count {
            let path = p(&format!("/bench/F{i:04}.TMP"));
            let h = fs.open(&path, OpenFlags::CREATE).unwrap();
            assert_eq!(fs.write(h, &[0u8; 64]).unwrap(), 64);
            fs.close(h).unwrap();
        }
        let mut times = Vec::new();
        for _ in 0..BENCH_RUNS {
            let t = Instant::now();
            let entries = fs.read_dir(&p("/bench")).unwrap();
            times.push(t.elapsed().as_nanos() as f64);
            assert_eq!(entries.len(), count);
        }
        bench_median(times)
    }

    fn mib_per_s(bytes: usize, ns: f64) -> f64 {
        bytes as f64 / 1_048_576.0 / (ns / 1e9)
    }

    #[test]
    #[ignore = "host-only fs bench; run: cargo test -p aios-fatfs --release -- --ignored fs_bench --nocapture"]
    fn fs_bench_memfs_vs_fat32() {
        type FsFactory = fn() -> Box<dyn FileSystem>;
        let factories: [(&str, FsFactory); 2] = [("MemFs", new_memfs), ("FAT32", new_fatfs)];

        println!("\n# fs-bench: MemFs vs FAT32 (host-only, median of {BENCH_RUNS} runs, 4 KiB chunks)\n");
        println!("| scenario | FS | ns/op | MB/s |");
        println!("|---|---|---:|---:|");

        for (label, factory) in factories {
            for size in [4096usize, 1_048_576] {
                let size_label = if size == 4096 { "4 KiB" } else { "1 MiB" };
                let mut w = Vec::new();
                for _ in 0..BENCH_RUNS {
                    let mut fs = factory();
                    w.push(bench_seq_write(&mut *fs, size));
                }
                let wns = bench_median(w);
                let mut r = Vec::new();
                for _ in 0..BENCH_RUNS {
                    let mut fs = factory();
                    populate(&mut *fs, &p("/big.bin"), size);
                    r.push(bench_seq_read(&mut *fs, &p("/big.bin"), size));
                }
                let rns = bench_median(r);
                println!("| seq write {size_label} file | {label} | {wns:.0} | {:.3} |", mib_per_s(size, wns));
                println!("| seq read {size_label} file | {label} | {rns:.0} | {:.3} |", mib_per_s(size, rns));
            }

            let mut s = Vec::new();
            for _ in 0..BENCH_RUNS {
                let mut fs = factory();
                s.push(bench_small_files(&mut *fs, 1000));
            }
            let sns = bench_median(s);
            println!(
                "| 1000 small files (create+write+close+stat+remove) | {label} | {sns:.0} | {:.3} |",
                mib_per_s(1000 * 64, sns * 1000.0)
            );

            let mut fs = factory();
            let lns = bench_dir_listing(&mut *fs, 1000);
            println!("| read_dir of 1000-entry dir | {label} | {lns:.0} | — |");
        }
        println!();
    }

    // ------------------------------------------------------------------
    // fs-bench read runs (work id model-load-path): FAT32 sequential reads
    // of a 1 MiB and a 16 MiB file, in 4 KiB chunks (the guest's file_read
    // pattern) and as one whole-file read, with device read-request counts
    // from `ReadCounter`. Run manually:
    //   cargo test -p aios-fatfs --release -- --ignored fs_bench_read_runs --nocapture
    // Results are committed in docs/research/FS_BENCH.md.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "host-only fs bench; run: cargo test -p aios-fatfs --release -- --ignored fs_bench_read_runs --nocapture"]
    fn fs_bench_read_runs() {
        // spc=2 (1 KiB clusters), 32 MiB volume: room for a 16 MiB file.
        const CLUSTERS: u32 = 32768;
        println!("\n# fs-bench read runs: FAT32 sequential reads (host-only, median of {BENCH_RUNS} runs)\n");
        println!("| file | pattern | ns/op | MB/s | batched read calls | sectors | single-sector calls |");
        println!("|---|---|---:|---:|---:|---:|---:|");
        for size in [1_048_576usize, 16_777_216] {
            for whole in [false, true] {
                let mut times = Vec::new();
                let mut calls = 0u64;
                let mut sectors = 0u64;
                let mut singles = 0u64;
                for _ in 0..BENCH_RUNS {
                    let (dev, probe) = ReadCounter::new(format(2, CLUSTERS));
                    let mut fs = FatFilesystem::open(Box::new(dev)).expect("mount");
                    populate(&mut fs, &p("/big.bin"), size);
                    probe.reset();
                    let t = Instant::now();
                    let h = fs.open(&p("/big.bin"), OpenFlags::READ).unwrap();
                    let mut off = 0usize;
                    if whole {
                        let mut buf = vec![0u8; size];
                        while off < size {
                            let n = fs.read(h, &mut buf[off..]).unwrap();
                            if n == 0 {
                                break;
                            }
                            off += n;
                        }
                    } else {
                        let mut buf = vec![0u8; BENCH_CHUNK];
                        loop {
                            let n = fs.read(h, &mut buf).unwrap();
                            if n == 0 {
                                break;
                            }
                            assert!(buf[..n].iter().all(|&b| b == 0xA5), "read back what was written");
                            off += n;
                        }
                    }
                    fs.close(h).unwrap();
                    assert_eq!(off, size);
                    times.push(t.elapsed().as_nanos() as f64);
                    calls += probe.batched();
                    sectors += probe.batched_sectors();
                    singles += probe.single();
                }
                let ns = bench_median(times);
                let label = if whole { "whole file, one read" } else { "4 KiB chunks" };
                println!(
                    "| {} MiB | {label} | {ns:.0} | {:.1} | {} | {} | {} |",
                    size / 1_048_576,
                    mib_per_s(size, ns),
                    calls / BENCH_RUNS as u64,
                    sectors / BENCH_RUNS as u64,
                    singles / BENCH_RUNS as u64,
                );
            }
        }
        println!();
    }

    // ------------------------------------------------------------------
    // fat32-dir-growth: a directory chain must grow past one cluster at
    // any sectors-per-cluster. `dir_growth_case` creates `count` files in
    // one directory (subdir or root) and checks they are all listed and
    // stat-able. `count` is chosen past one cluster's slot capacity
    // (spc * 512 / 32 entries) so the append path must grow the chain.
    // ------------------------------------------------------------------

    fn dir_growth_case(spc: u8, cluster_count: u32, count: usize, in_subdir: bool) {
        let dev = format(spc, cluster_count);
        let mut fs = open_dev(dev);
        let dir = if in_subdir {
            fs.create_dir(&p("/d")).unwrap();
            "/d"
        } else {
            "/"
        };
        for i in 0..count {
            let path = p(&format!("{dir}/F{i:04}.TMP"));
            let h = match fs.open(&path, OpenFlags::CREATE) {
                Ok(h) => h,
                Err(e) => panic!("spc={spc} dir={dir} i={i} open: {e:?}"),
            };
            if let Err(e) = fs.write(h, &[0u8; 64]) { panic!("spc={spc} dir={dir} i={i} write: {e:?}"); }
            if let Err(e) = fs.close(h) { panic!("spc={spc} dir={dir} i={i} close: {e:?}"); }
        }
        let entries = fs.read_dir(&p(dir)).unwrap();
        assert_eq!(entries.len(), count, "spc={spc} dir={dir}: listing lost entries");
        for i in 0..count {
            let path = p(&format!("{dir}/F{i:04}.TMP"));
            let st = fs.stat(&path).unwrap_or_else(|e| panic!("spc={spc} dir={dir} {path:?}: {e:?}"));
            assert_eq!(st.len, 64);
        }
    }

    #[test]
    fn dir_growth_1000_entries_spc8_subdir_and_root() {
        // 4 KiB clusters: 128 slots/cluster, so entry 128 forces growth.
        dir_growth_case(8, 4096, 1000, true);
        dir_growth_case(8, 4096, 1000, false);
    }

    #[test]
    fn flush_skips_fsinfo_hint_when_it_overlaps_the_fat() {
        // The default `format()` fixture uses reserved=1, so the FSInfo
        // sector (1) IS the first sector of FAT copy 0. A flush with a dirty
        // hint must not write there: offsets 488..496 of that sector are the
        // FAT cells of clusters 122/123, and zeroing them breaks any chain
        // that links those clusters (the dir-growth Io above).
        let dev = format(2, 4096);
        let mut fs = open_dev(dev);
        assert_eq!(fs.vol.bpb.reserved_sectors, 1);
        let fsinfo = fs.vol.bpb.fs_info_sector as u64;
        assert_eq!(fsinfo, 1);
        let hint_before = fs.vol.read_raw_sector(fsinfo).unwrap()[488..496].to_vec();
        // create + write allocates a cluster, which dirties the hint
        let h = fs.open(&p("/x.bin"), OpenFlags::CREATE).unwrap();
        fs.write(h, &[1u8; 64]).unwrap();
        fs.close(h).unwrap(); // runs flush with fs_info_dirty set
        let sec = fs.vol.read_raw_sector(fsinfo).unwrap();
        assert_eq!(
            &sec[488..496],
            &hint_before[..],
            "flush must not write hint fields onto a FAT sector"
        );
        // and the allocated cluster's own FAT cell survived the flush
        let (_, cluster, _, _) = fs.vol.find_in_dir(2, &encode_83("X.BIN").unwrap()).unwrap();
        assert_eq!(fs.vol.fat_entry(cluster).unwrap(), FAT_EOC);
    }

    #[test]
    fn set_fat_entry_writes_through_the_fat_cache() {
        // fat_entry reads FAT copy 0; set_fat_entry must update the cached
        // sector in the same call that writes the device, so a read after a
        // write is a cache hit that sees the new value -- never a stale one.
        let dev = Logged::new(format(2, 1024));
        let log = dev.log.clone();
        let mut fs = FatFilesystem::open(Box::new(dev)).unwrap();
        let fat_lba0 = fs.vol.bpb().reserved_sectors as u64; // first sector of FAT copy 0
        let reads_at = |log: &std::sync::Arc<std::sync::Mutex<Vec<(u8, u64)>>>| {
            log.lock()
                .unwrap()
                .iter()
                .filter(|&&(op, lba)| op == b'r' && lba == fat_lba0)
                .count()
        };
        assert_eq!(fs.vol.chain_len(2).unwrap(), 1, "warm the cache");
        let before = reads_at(&log);
        // clusters 2 and 5 share FAT sector region 0 at 512 B sectors
        fs.vol.set_fat_entry(5, FAT_EOC).unwrap();
        assert_eq!(
            reads_at(&log),
            before,
            "set_fat_entry must not re-read the FAT sector it writes through"
        );
        assert_eq!(fs.vol.fat_entry(5).unwrap(), FAT_EOC);
        assert_eq!(
            reads_at(&log),
            before,
            "fat_entry after a write is a cache hit returning the written value"
        );
        fs.vol.set_fat_entry(2, 5).unwrap();
        assert_eq!(fs.vol.chain_len(2).unwrap(), 2, "the written link is visible to walks");
    }

    #[test]
    fn alloc_hint_picks_the_lowest_free_cluster_like_a_full_scan() {
        let mut fs = open_dev(format(2, 64));
        let a = fs.vol.alloc_cluster().unwrap();
        let b = fs.vol.alloc_cluster().unwrap();
        let c = fs.vol.alloc_cluster().unwrap();
        assert!(a < b && b < c, "monotonic allocation: {a} {b} {c}");
        fs.vol.free_chain(b).unwrap();
        assert_eq!(
            fs.vol.alloc_cluster().unwrap(),
            b,
            "after freeing the middle cluster the hint must drop to it, exactly like a scan from 2"
        );
        fs.vol.free_chain(a).unwrap();
        assert_eq!(
            fs.vol.alloc_cluster().unwrap(),
            a,
            "after freeing the lowest cluster the next alloc is that cluster"
        );
        // and exhaustion still reports NoSpace exactly when the FAT is full
        let free = fs.vol.free_clusters().unwrap();
        let mut got = 0u32;
        while fs.vol.alloc_cluster().is_ok() {
            got += 1;
        }
        assert_eq!(got, free, "every free cluster was handed out before NoSpace");
    }

    #[test]
    fn failed_set_fat_entry_leaves_cache_and_device_consistent() {
        // If the copy-0 device write fails, the cache must not be updated:
        // a later read sees the old value from cache, and a fresh mount sees
        // the same old value on the device.
        let shared = SharedMem(std::sync::Arc::new(std::sync::Mutex::new(format(2, 1024))));
        let fail_write = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut fs = FatFilesystem::open(Box::new(FailShared {
            inner: shared.clone(),
            fail: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            fail_write: fail_write.clone(),
            fail_flush: false,
        }))
        .unwrap();
        let fat_lba0 = fs.vol.bpb().reserved_sectors as u64;
        assert_eq!(fs.vol.chain_len(2).unwrap(), 1, "warm the cache");
        assert_eq!(fs.vol.fat_entry(2).unwrap(), FAT_EOC);
        fail_write.lock().unwrap().push(fat_lba0);
        assert!(fs.vol.set_fat_entry(2, 7).is_err(), "copy-0 write fails");
        fail_write.lock().unwrap().clear();
        assert_eq!(
            fs.vol.fat_entry(2).unwrap(),
            FAT_EOC,
            "cache was not poisoned by the failed write"
        );
        let mut fs2 = FatFilesystem::open(Box::new(shared)).unwrap();
        assert_eq!(
            fs2.vol.fat_entry(2).unwrap(),
            FAT_EOC,
            "device was not modified by the failed write either"
        );
    }

    #[test]
    fn mirror_write_failure_keeps_copy0_cache_and_hint_consistent() {
        // num_fats > 1: copy 0 commits the write, then a mirror copy's write
        // fails and `set_fat_entry` returns Err. Copy 0's change is real
        // (device + cache), so the cache must still match copy 0, and the
        // alloc hint must already have been lowered at the copy-0 commit --
        // the invariant "no cluster below the hint is free" has to hold on
        // this Err return too, and the next alloc must still return the
        // lowest free cluster.
        let shared = SharedMem(std::sync::Arc::new(std::sync::Mutex::new(format(2, 1024))));
        let fail_write = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut fs = FatFilesystem::open(Box::new(FailShared {
            inner: shared.clone(),
            fail: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            fail_write: fail_write.clone(),
            fail_flush: false,
        }))
        .unwrap();
        let (fat_lba0, fat_size) = {
            let b = fs.vol.bpb();
            (b.reserved_sectors as u64, b.fat_size32 as u64)
        };
        let mirror_lba0 = fat_lba0 + fat_size; // first sector of FAT copy 1
        assert_eq!(fs.vol.chain_len(2).unwrap(), 1, "warm the cache");
        let victim = fs.vol.alloc_cluster().unwrap();
        assert!(victim > 2, "the root holds cluster 2; the alloc is a higher one");
        fail_write.lock().unwrap().push(mirror_lba0);
        assert!(
            fs.vol.set_fat_entry(victim, 0).is_err(),
            "the mirror copy's write fails after copy 0 committed the free"
        );
        fail_write.lock().unwrap().clear();
        assert_eq!(
            fs.vol.fat_entry(victim).unwrap(),
            0,
            "the cache matches FAT copy 0, which committed the free"
        );
        assert!(
            fs.vol.next_free_hint <= victim,
            "the hint was lowered at the copy-0 commit, so its invariant holds \
             despite the mirror's Err return"
        );
        let mut fs2 = FatFilesystem::open(Box::new(shared)).unwrap();
        assert_eq!(
            fs2.vol.fat_entry(victim).unwrap(),
            0,
            "a fresh mount sees the committed free on copy 0"
        );
        assert_eq!(
            fs.vol.alloc_cluster().unwrap(),
            victim,
            "the next alloc still returns the lowest free cluster"
        );
    }

    #[test]
    fn dir_growth_past_one_cluster_at_several_spc() {
        // count = one cluster's slots + 10, per spc; geometry sized to fit.
        dir_growth_case(1, 8192, 26, true);
        dir_growth_case(2, 4096, 2 * 16 + 10, true);
        dir_growth_case(8, 4096, 8 * 16 + 10, true);
        dir_growth_case(64, 1088, 64 * 16 + 10, true);
        // root directory is a cluster chain too: force its growth at spc=8.
        dir_growth_case(8, 4096, 8 * 16 + 10, false);
    }
}
