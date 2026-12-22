//! The exFAT volume: mount (boot region + checksum, root structures, up-case
//! table) and the read paths — FAT chains, contiguous (NoFatChain) runs, and
//! directory entry sets.
//!
//! Read path batching (the model-load-path fold-in): where FAT links name
//! consecutive cluster numbers, `cluster_lba` is linear, so the run is one
//! contiguous LBA span and is read with a single multi-sector `dev.read`
//! straight into the caller's buffer. NoFatChain allocations are one
//! contiguous span by definition. Only partial head/tail clusters go through
//! the per-cluster copy path. Every link is range-validated before any LBA
//! is derived from it.

use alloc::string::String;
use alloc::vec::Vec;

use aios_storage_block::{BlockDevice, BoxBlockDevice};
use aios_vfs::VfsError;

use crate::ondisk::*;

/// Hard cap on buffered directory data. Real directories (and certainly the
/// root of a model volume) are far below this; the cap exists so a corrupt
/// DataLength can never make the mount allocate the whole device.
const MAX_DIR_BYTES: u64 = 4 * 1024 * 1024;
/// Hard cap on the up-case table as stored (uncompressed worst case is 128
/// KiB; compressed is smaller).
const MAX_UPCASE_BYTES: u64 = 256 * 1024;
/// Directories up to this size are parsed once and cached in memory (see
/// [`ExFatVol::dir_cache`]); larger ones fall back to per-call parsing.
/// 256 KiB is ~2700 three-entry file sets — far above the root of a model
/// volume, small enough to bound kernel heap use.
const MAX_CACHED_DIR_BYTES: usize = 256 * 1024;
/// Maximum supported sector size in bytes, matching the `512..=4096` check in
/// [`ExFatVol::open`].
const MAX_SECTOR_SIZE: usize = 4096;

/// One file/directory entry set, interpreted.
#[derive(Debug, Clone)]
pub struct FileInfo {
    pub name: String,
    pub is_dir: bool,
    pub first_cluster: u32,
    pub data_len: u64,
    pub valid_len: u64,
    pub no_chain: bool,
}

pub struct ExFatVol {
    dev: BoxBlockDevice,
    /// False when the underlying device refuses writes (STORAGE-2: the RAM
    /// tier asks this instead of probing by writing).
    writable: bool,
    ss: u64,            // bytes per sector
    spc: u64,           // sectors per cluster
    cluster_bytes: u64, // ss * spc
    fat_lba: u64,       // first sector of the ACTIVE FAT
    fat_offset: u64,    // first sector of FAT copy 0 (mirrors follow)
    fat_length: u64,    // sectors per FAT copy
    nfats: u64,
    heap_lba: u64,      // first sector of the cluster heap
    cluster_count: u32,
    volume_sectors: u64,
    root_cluster: u32,
    volume_serial: u32,
    /// Allocation bitmap (FAT-chained, from the root's 0x81 entry).
    bitmap_first: u32,
    bitmap_len: u64,
    /// One-sector FAT cache: (lba, bytes). Chain walks hit the same sector
    /// for up to ss/4 consecutive clusters.
    fat_cache_lba: u64,
    fat_cache: Vec<u8>,
    /// One-cluster allocation-bitmap cache.
    bm_cache_cl: u32,
    bm_cache: Vec<u8>,
    /// Decompressed up-case table: upcase[cp] = up-cased codepoint.
    upcase: Vec<u16>,
    /// Parsed chained directories, keyed by the directory's first cluster
    /// (STORAGE-3): name resolution, listing and appends then stop
    /// re-reading and re-parsing the whole directory on every call. See
    /// [`DirCache`] for the coherence rule.
    dir_cache: DirCaches,
}

// A fallibly grown directory-cache index. Publication cannot allocate after
// reserve_one succeeds; lookups and removal remain keyed by first cluster.
struct DirCaches(Vec<(u32, DirCache)>);
impl DirCaches {
    fn new() -> Self { Self(Vec::new()) }
    fn contains_key(&self, k: &u32) -> bool { self.0.iter().any(|(key, _)| key == k) }
    fn get(&self, k: &u32) -> Option<&DirCache> { self.0.iter().find(|(key, _)| key == k).map(|(_, v)| v) }
    fn get_mut(&mut self, k: &u32) -> Option<&mut DirCache> { self.0.iter_mut().find(|(key, _)| key == k).map(|(_, v)| v) }
    fn remove(&mut self, k: &u32) { if let Some(i) = self.0.iter().position(|(key, _)| key == k) { self.0.remove(i); } }
    fn clear(&mut self) { self.0.clear(); }
    fn reserve_one(&mut self) -> Result<(), VfsError> { self.0.try_reserve_exact(1).map_err(|_| VfsError::AllocationRefused) }
    fn insert_reserved(&mut self, k: u32, v: DirCache) { self.0.push((k, v)); }
}

/// One cached directory entry set: its byte offset and length in the
/// directory stream, plus the interpreted info and the up-cased name
/// (precomputed, so lookups compare without allocating).
#[derive(Debug, Clone)]
struct CachedEntry {
    off: usize,
    setlen: usize,
    in_use: bool,
    /// Stream entry's NameHash over the up-cased name (fast mismatch filter).
    hash: u16,
    /// Up-cased UTF-16 name (empty for non-file primaries).
    up: Vec<u16>,
    info: Option<FileInfo>,
}

/// Parsed contents of one chained directory, cached in memory.
///
/// Coherence (the device-first rule applies to this cache exactly as to the
/// FAT/bitmap caches): every mutating write goes to the DEVICE first and the
/// cache is touched only after the write succeeds; any write error drops
/// the whole entry, so the cache never describes bytes that are not on the
/// medium. Cluster allocation/free also evict the entries keyed by the
/// cluster, so a reallocated cluster can never be served stale entries.
#[derive(Debug, Clone)]
/// The stream-extension fields to publish in an entry-set commit.
pub struct StreamFields {
    pub first: u32,
    pub data_len: u64,
    pub valid_len: u64,
    pub no_chain: bool,
    /// Whether the entry is a directory (rebuilt sets need the attribute).
    pub is_dir: bool,
}

/// Description of the old cluster run replaced by a copy-on-write overwrite,
/// carried in O(1) space without heap allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CowOldRun {
    /// Whole-allocation NoFatChain run: `first..first + count`.
    Contiguous { first: u32, count: u64 },
    /// Sub-chain of `count` FAT-linked clusters starting at `first`.
    Chained { first: u32, count: u64 },
}

/// Result of [`ExFatVol::cow_prepare`] / [`ExFatVol::cow_prepare_with_reserve`]:
/// describes the prepared replacement chain and the old run to retire once any
/// required directory-entry switch has landed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CowPrepared {
    /// New head cluster (`first` unchanged on a mid-file FAT switch, or the
    /// replacement run's first cluster when `entry_switch` is true).
    pub new_first: u32,
    /// True when the caller must publish `new_first` (and clear `NoFatChain`)
    /// in the directory entry before retiring `old`.
    pub entry_switch: bool,
    /// Number of newly allocated clusters in the replacement run (used by
    /// [`ExFatVol::rollback_cow_prepared`] if an unpublished entry switch
    /// fails before landing).
    pub new_count: u64,
    /// Old clusters superseded by the switch, retired via
    /// [`ExFatVol::free_cow_old`] only after the switch is durable.
    pub old: CowOldRun,
}

const REPAIR_REF_MASK: u8 = 0x03;
const REPAIR_LIVE: u8 = 0x04;
const REPAIR_VISITED: u8 = 0x08;

/// Fallible per-cluster accounting table for mount-time repair.
/// Keys are valid heap cluster numbers (`>= 2`); `0` marks an empty slot.
/// Each byte packs a saturated reference count (`0..=2`) plus liveness and
/// visited-directory flags so repair needs no `BTreeSet` or `BTreeMap`.
struct RepairClusters {
    slots: Vec<(u32, u8)>,
    len: usize,
}

impl RepairClusters {
    fn new() -> Self {
        Self {
            slots: Vec::new(),
            len: 0,
        }
    }

    fn slot_index(cluster: u32, mask: usize) -> usize {
        ((cluster.wrapping_mul(0x9E37_79B1)) as usize) & mask
    }

    fn find_slot(&self, cluster: u32) -> Option<usize> {
        if cluster == 0 || self.slots.is_empty() {
            return None;
        }
        let mask = self.slots.len() - 1;
        let mut idx = Self::slot_index(cluster, mask);
        loop {
            let k = self.slots[idx].0;
            if k == cluster {
                return Some(idx);
            }
            if k == 0 {
                return None;
            }
            idx = (idx + 1) & mask;
        }
    }

    fn flags(&self, cluster: u32) -> u8 {
        self.find_slot(cluster).map(|i| self.slots[i].1).unwrap_or(0)
    }

    fn is_live(&self, cluster: u32) -> bool {
        self.flags(cluster) & REPAIR_LIVE != 0
    }

    fn is_unshared(&self, cluster: u32) -> bool {
        (self.flags(cluster) & REPAIR_REF_MASK) <= 1
    }

    fn grow(
        &mut self,
        hook: &mut dyn FnMut() -> Result<(), VfsError>,
    ) -> Result<(), VfsError> {
        let new_cap = if self.slots.is_empty() {
            16
        } else {
            self.slots
                .len()
                .checked_mul(2)
                .ok_or(VfsError::AllocationRefused)?
        };
        hook()?;
        let mut next = Vec::new();
        next.try_reserve_exact(new_cap)
            .map_err(|_| VfsError::AllocationRefused)?;
        next.resize(new_cap, (0, 0));
        let mask = new_cap - 1;
        for &(k, v) in &self.slots {
            if k == 0 {
                continue;
            }
            let mut idx = Self::slot_index(k, mask);
            while next[idx].0 != 0 {
                idx = (idx + 1) & mask;
            }
            next[idx] = (k, v);
        }
        self.slots = next;
        Ok(())
    }

    fn slot_or_insert(
        &mut self,
        cluster: u32,
        hook: &mut dyn FnMut() -> Result<(), VfsError>,
    ) -> Result<usize, VfsError> {
        if cluster == 0 {
            return Err(VfsError::Io);
        }
        if let Some(idx) = self.find_slot(cluster) {
            return Ok(idx);
        }
        // Keep load factor <= 0.75 so empty slots always exist and probes stay
        // O(1) without ever looping forever.
        if self.slots.is_empty() || self.len + 1 > (self.slots.len() / 4) * 3 {
            self.grow(hook)?;
        }
        let mask = self.slots.len() - 1;
        let mut idx = Self::slot_index(cluster, mask);
        while self.slots[idx].0 != 0 {
            idx = (idx + 1) & mask;
        }
        self.slots[idx] = (cluster, 0);
        self.len += 1;
        Ok(idx)
    }

    fn mark_live(
        &mut self,
        cluster: u32,
        hook: &mut dyn FnMut() -> Result<(), VfsError>,
    ) -> Result<(), VfsError> {
        let idx = self.slot_or_insert(cluster, hook)?;
        self.slots[idx].1 |= REPAIR_LIVE;
        Ok(())
    }

    fn add_ref(
        &mut self,
        cluster: u32,
        hook: &mut dyn FnMut() -> Result<(), VfsError>,
    ) -> Result<(), VfsError> {
        let idx = self.slot_or_insert(cluster, hook)?;
        let flags = &mut self.slots[idx].1;
        let refs = (*flags & REPAIR_REF_MASK).saturating_add(1).min(2);
        *flags = (*flags & !REPAIR_REF_MASK) | refs;
        Ok(())
    }

    fn mark_visited(
        &mut self,
        cluster: u32,
        hook: &mut dyn FnMut() -> Result<(), VfsError>,
    ) -> Result<bool, VfsError> {
        let idx = self.slot_or_insert(cluster, hook)?;
        if self.slots[idx].1 & REPAIR_VISITED != 0 {
            return Ok(false);
        }
        self.slots[idx].1 |= REPAIR_VISITED;
        Ok(true)
    }

    /// Seed reference count 1 for every unique cluster currently marked live
    /// (the system chains: root, allocation bitmap, and up-case table).
    fn seed_system_refs(&mut self) {
        for (k, flags) in &mut self.slots {
            if *k != 0 && *flags & REPAIR_LIVE != 0 {
                let refs = (*flags & REPAIR_REF_MASK).max(1);
                *flags = (*flags & !REPAIR_REF_MASK) | refs;
            }
        }
    }
}

/// One earlier duplicate entry set planned for retirement once preflight
/// validates the entire directory tree.
struct RepairRetirement {
    dir_first: u32,
    dir_no_chain: bool,
    dir_len: Option<u64>,
    off: usize,
    setlen: usize,
    keep_first: u32,
    first_cluster: u32,
    no_chain: bool,
    data_len: u64,
}

/// Decoded metadata for one checksum-valid file entry set inside a directory
/// buffer during mount-time repair preflight (zero owned name allocation).
struct RepairEntryMeta {
    off: usize,
    setlen: usize,
    name_len: u8,
    legacy: bool,
    decoded_hash: u16,
    is_dir: bool,
    first_cluster: u32,
    data_len: u64,
    no_chain: bool,
    retire_keep_first: Option<u32>,
}

/// Mutable state threaded through the mount-time repair's preflight walk.
struct RepairWalk {
    /// Per-cluster liveness, reference counts (protecting shared chains during
    /// duplicate retirement) and visited-directory marks.
    clusters: RepairClusters,
    /// Earlier duplicate entries to retire in pre-order (parent before child,
    /// on-disk order within a directory) once the entire tree is validated.
    retirements: Vec<RepairRetirement>,
    /// Largest byte length of any planned duplicate retirement (`0` when none).
    max_retire_setlen: usize,
}

impl Default for RepairWalk {
    fn default() -> Self {
        RepairWalk {
            clusters: RepairClusters::new(),
            retirements: Vec::new(),
            max_retire_setlen: 0,
        }
    }
}

struct DirCache {
    /// Chain length in bytes as last read or grown.
    raw_len: usize,
    /// Byte offset of the end-of-directory marker.
    end_off: usize,
    /// File entry sets in on-disk order. A fresh load skips deleted
    /// (bit-7-clear) entries; only `dir_remove_set` flags an entry that was
    /// cached while in use, and appends never reuse holes -- both append
    /// paths write at the end marker.
    entries: Vec<CachedEntry>,
}

impl ExFatVol {
    /// Mount a volume: verify the boot checksum (main region, then backup),
    /// validate every geometry field against the device size, then load the
    /// root directory's allocation bitmap + up-case table entries and the
    /// up-case table itself (checksum-verified, decompressed).
    pub fn open(dev: BoxBlockDevice) -> Result<Self, VfsError> {
        Self::open_with_mount_reservation_hook(dev, || Ok(()))
    }

    /// Mount using the normal path, admitting each boot-region, FAT-cache and
    /// decompressed up-case allocation through `hook` before reserving it.
    /// A refusal returns before this mount can publish a volume or write disk.
    pub fn open_with_mount_reservation_hook(
        dev: BoxBlockDevice,
        mut hook: impl FnMut() -> Result<(), VfsError>,
    ) -> Result<Self, VfsError> {
        let writable = !dev.read_only();
        let info = dev.info();
        let dev_sectors = info.sector_count;
        if !(512..=4096).contains(&info.sector_size) || !info.sector_size.is_power_of_two() {
            return Err(VfsError::Io);
        }
        // Peek sector 0 for the signatures before trusting the sector size
        // field; size the read to the device's validated sector size (512..=4096
        // above) so 4 KiB-sector devices accept it.
        let mut peek_buf = [0u8; MAX_SECTOR_SIZE];
        let peek = &mut peek_buf[..info.sector_size as usize];
        let mut dev = dev;
        dev.read(0, peek).map_err(|_| VfsError::Io)?;
        let boot0 = BootSector::parse(peek).ok_or(VfsError::Io)?;
        let ss = boot0.bytes_per_sector();
        if ss != info.sector_size as u64 {
            return Err(VfsError::Io);
        }

        // Boot region: main (sectors 0..12) or backup (12..24). The checksum
        // sector holds the checksum of the other 11, repeated.
        let mut boot = None;
        for base in [0u64, 12] {
            hook()?;
            let mut region = crate::cluster_buffer::zeroed(12 * ss as usize)
                .map_err(|_| VfsError::AllocationRefused)?;
            dev.read(base, &mut region).map_err(|_| VfsError::Io)?;
            let ck = boot_checksum(&region[..11 * ss as usize]);
            let stored = le32(&region, 11 * ss as usize);
            let repeated_ok = (0..ss as usize / 4).all(|i| le32(&region, 11 * ss as usize + 4 * i) == stored);
            if !repeated_ok || stored != ck {
                continue;
            }
            if let Some(b) = BootSector::parse(&region[..ss as usize]) {
                boot = Some(b);
                break;
            }
        }
        let boot = boot.ok_or(VfsError::Io)?;
        boot.validate(dev_sectors)?;

        let spc = boot.sectors_per_cluster();
        let active = boot.active_fat() as u64;
        let fat_lba = boot.fat_offset as u64 + active * boot.fat_length as u64;

        hook()?;
        let fat_cache = crate::cluster_buffer::zeroed(ss as usize)
            .map_err(|_| VfsError::AllocationRefused)?;
        let mut vol = ExFatVol {
            dev,
            writable,
            ss,
            spc,
            cluster_bytes: boot.cluster_bytes(),
            fat_lba,
            fat_offset: boot.fat_offset as u64,
            fat_length: boot.fat_length as u64,
            nfats: boot.number_of_fats as u64,
            heap_lba: boot.cluster_heap_offset as u64,
            cluster_count: boot.cluster_count,
            volume_sectors: boot.volume_length,
            root_cluster: boot.root_cluster,
            volume_serial: boot.volume_serial,
            bitmap_first: 0,
            bitmap_len: 0,
            fat_cache_lba: u64::MAX,
            fat_cache,
            bm_cache_cl: 0,
            bm_cache: Vec::new(),
            upcase: Vec::new(),
            dir_cache: DirCaches::new(),
        };

        // Root directory (always FAT-chained per section 3.1.10): find the
        // allocation bitmap and up-case table entries.
        let root_raw = vol.read_raw_dir(boot.root_cluster, false, None)?;
        let sets = parse_entry_sets(&root_raw)?;
        let bitmap_set = sets
            .iter()
            .find(|s| s.etype == ET_BITMAP)
            .ok_or(VfsError::Io)?;
        let bm_first = le32(&bitmap_set.bytes, 20);
        let bm_len = le64(&bitmap_set.bytes, 24);
        // The bitmap is one bit per cluster (section 7.1): its length is
        // fixed by the geometry, and its first cluster must be in the heap.
        if bm_len != (boot.cluster_count as u64).div_ceil(8)
            || bm_len == 0
            || !vol.in_heap(bm_first)
        {
            return Err(VfsError::Io);
        }
        vol.bitmap_first = bm_first;
        vol.bitmap_len = bm_len;
        let upcase_set = sets
            .iter()
            .find(|s| s.etype == ET_UPCASE)
            .ok_or(VfsError::Io)?;
        // TableChecksum field (offset 4 of the up-case entry).
        let table_ck = le32(&upcase_set.bytes, 4);
        let table_first = le32(&upcase_set.bytes, 20);
        let table_len = le64(&upcase_set.bytes, 24);
        if table_len > MAX_UPCASE_BYTES {
            return Err(VfsError::Io);
        }
        // The up-case entry's GeneralPrimaryFlags is redefined as the
        // TableChecksum, so its allocation is always FAT-chained.
        let table = vol.read_chain_bytes(table_first, table_len)?;
        if table.len() as u64 != table_len || table_checksum(&table) != table_ck {
            return Err(VfsError::Io);
        }
        vol.upcase = decompress_upcase(&table, &mut hook)?;
        // Prime the root directory's parse cache (a no-op if it is oversized).
        vol.dir_cache_load(boot.root_cluster, false, None)?;
        Ok(vol)
    }

    // ------------------------------------------------------------- geometry

    pub fn bytes_per_sector(&self) -> u64 {
        self.ss
    }
    pub fn cluster_bytes(&self) -> u64 {
        self.cluster_bytes
    }
    pub fn root_cluster(&self) -> u32 {
        self.root_cluster
    }

    pub fn volume_serial(&self) -> u32 {
        self.volume_serial
    }
    pub fn volume_sectors(&self) -> u64 {
        self.volume_sectors
    }

    /// A cluster index names a cluster of this heap: 2 ..= ClusterCount+1.
    fn in_heap(&self, c: u32) -> bool {
        (2..=self.cluster_count + 1).contains(&c)
    }

    /// First LBA of cluster `c`. Caller must have validated `c` with
    /// `in_heap` — no LBA is derived from an unvalidated cluster number.
    fn cluster_lba(&self, c: u32) -> u64 {
        self.heap_lba + (c as u64 - 2) * self.spc
    }

    // ------------------------------------------------------------------ FAT

    /// Ensure `self.fat_cache` holds active FAT sector `sector` without heap
    /// allocation. Invalidates `fat_cache_lba` before reading so a failed read
    /// never leaves stale metadata tagging partially overwritten bytes.
    fn fat_load_sector(&mut self, sector: u64) -> Result<(), VfsError> {
        if self.fat_cache_lba == sector {
            return Ok(());
        }
        self.fat_cache_lba = u64::MAX;
        self.dev
            .read(sector, &mut self.fat_cache)
            .map_err(|_| VfsError::Io)?;
        self.fat_cache_lba = sector;
        Ok(())
    }

    /// FatEntry[c]. `c` must name a cluster of this heap.
    pub fn fat_entry(&mut self, c: u32) -> Result<u32, VfsError> {
        if !self.in_heap(c) {
            return Err(VfsError::Io);
        }
        let ss = self.ss as usize;
        let cell = c as usize * 4;
        let sector = self.fat_lba + (cell / ss) as u64;
        self.fat_load_sector(sector)?;
        Ok(le32(&self.fat_cache, cell % ss))
    }

    /// Follow `n` links from `first`. Every link is validated before it is
    /// followed; a bad/unknown/out-of-heap link or a cycle is `Io`.
    fn nth_cluster(&mut self, first: u32, n: u64) -> Result<u32, VfsError> {
        let mut cl = first;
        if !self.in_heap(cl) {
            return Err(VfsError::Io);
        }
        for _ in 0..n.min(self.cluster_count as u64 + 2) {
            let next = self.fat_entry(cl)?;
            if next == FAT_EOC {
                return Err(VfsError::Io);
            }
            if !self.in_heap(next) || next == FAT_BAD {
                return Err(VfsError::Io);
            }
            cl = next;
        }
        if n > self.cluster_count as u64 + 2 {
            return Err(VfsError::Io);
        }
        Ok(cl)
    }

    // ------------------------------------------------------------ raw reads

    /// Read one whole cluster (validated) into a fresh buffer.
    fn read_cluster(&mut self, c: u32) -> Result<Vec<u8>, VfsError> {
        if !self.in_heap(c) {
            return Err(VfsError::Io);
        }
        let lba = self.cluster_lba(c);
        let bytes = usize::try_from(self.cluster_bytes).map_err(|_| VfsError::Io)?;
        crate::cluster_buffer::read(bytes, |buf| {
            self.dev.read(lba, buf).map_err(|_| VfsError::Io)
        })
    }

    /// Read one whole cluster (validated), admitting its buffer reservation
    /// through `hook` and mapping refusal to `VfsError::AllocationRefused`.
    fn read_cluster_hook(
        &mut self,
        c: u32,
        hook: &mut dyn FnMut() -> Result<(), VfsError>,
    ) -> Result<Vec<u8>, VfsError> {
        if !self.in_heap(c) {
            return Err(VfsError::Io);
        }
        let lba = self.cluster_lba(c);
        let bytes = usize::try_from(self.cluster_bytes).map_err(|_| VfsError::Io)?;
        crate::cluster_buffer::read_with_reserve(
            bytes,
            |data, additional| {
                hook()?;
                data.try_reserve_exact(additional)
                    .map_err(|_| VfsError::AllocationRefused)
            },
            |buf| self.dev.read(lba, buf).map_err(|_| VfsError::Io),
        )
    }

    /// Read `buf` starting at byte `off` within sector `lba`. When the range
    /// is sector-aligned and whole, this is ONE multi-sector `dev.read`;
    /// unaligned heads/tails go through one-sector staging copies.
    fn read_dev_range(&mut self, lba: u64, off: u64, buf: &mut [u8]) -> Result<(), VfsError> {
        let ss = self.ss as usize;
        let mut pos = 0usize;
        let mut cur_lba = lba + off / ss as u64;
        let mut cur_off = (off % ss as u64) as usize;
        // `ExFatVol::open` validates `self.ss` is in `512..=4096` (vol.rs:167).
        let mut tmp_buf = [0u8; MAX_SECTOR_SIZE];
        while pos < buf.len() {
            let remaining = buf.len() - pos;
            if cur_off == 0 && remaining % ss == 0 {
                // Fully aligned remainder: one batched request.
                self.dev
                    .read(cur_lba, &mut buf[pos..])
                    .map_err(|_| VfsError::Io)?;
                return Ok(());
            }
            let tmp = &mut tmp_buf[..ss];
            self.dev
                .read(cur_lba, tmp)
                .map_err(|_| VfsError::Io)?;
            let take = (ss - cur_off).min(remaining);
            buf[pos..pos + take].copy_from_slice(&tmp[cur_off..cur_off + take]);
            pos += take;
            cur_lba += 1;
            cur_off = 0;
        }
        Ok(())
    }

    /// Read the first `len` bytes of the FAT chain starting at `first`.
    fn read_chain_bytes(&mut self, first: u32, len: u64) -> Result<Vec<u8>, VfsError> {
        if len == 0 {
            return Ok(Vec::new());
        }
        if !self.in_heap(first) {
            return Err(VfsError::Io);
        }
        let max_len = usize::try_from(len).map_err(|_| VfsError::Io)?;
        let cb = self.cluster_bytes;
        // The chain can never be longer than the heap, so clamp the request:
        // a whole-directory read passes a large cap, and the loop below
        // stops at EOC anyway.
        let n_clusters = len.div_ceil(cb).min(self.cluster_count as u64 + 2);
        // Grow per cluster instead of pre-allocating the whole request: a
        // whole-directory read passes a large cap, but the chain usually
        // ends after one cluster and zeroing a capped-capacity buffer per
        // call dominated small-file creates in the fs bench.
        let mut out = Vec::new();
        let mut cl = first;
        for _ in 0..n_clusters {
            if !self.in_heap(cl) {
                return Err(VfsError::Io);
            }
            let mut full = self.read_cluster(cl)?;
            let take = (max_len - out.len()).min(full.len());
            if out.is_empty() {
                full.truncate(take);
                out = full;
            } else {
                crate::cluster_buffer::extend(&mut out, &full[..take])?;
            }
            if out.len() >= max_len {
                break;
            }
            let next = self.fat_entry(cl)?;
            if next == FAT_EOC {
                break;
            }
            if !self.in_heap(next) || next == FAT_BAD {
                return Err(VfsError::Io);
            }
            cl = next;
        }
        Ok(out)
    }

    /// Raw bytes of a directory: the whole chain (root: `data_len = None`,
    /// walk to EOC) or the contiguous NoFatChain span, capped at
    /// `MAX_DIR_BYTES`.
    fn read_raw_dir(
        &mut self,
        first: u32,
        no_chain: bool,
        data_len: Option<u64>,
    ) -> Result<Vec<u8>, VfsError> {
        if first == 0 {
            return Ok(Vec::new());
        }
        let cap = data_len.map(|d| d.min(MAX_DIR_BYTES)).unwrap_or(MAX_DIR_BYTES);
        if no_chain {
            let dl = data_len.ok_or(VfsError::Io)?;
            let n = dl.div_ceil(self.cluster_bytes);
            if !self.in_heap(first) || first as u64 + n > self.cluster_count as u64 + 2 {
                return Err(VfsError::Io);
            }
            let lba = self.cluster_lba(first);
            let bytes = usize::try_from(cap).map_err(|_| VfsError::Io)?;
            crate::cluster_buffer::read(bytes, |out| self.read_dev_range(lba, 0, out))
        } else {
            self.read_chain_bytes(first, cap)
        }
    }

    /// Hooked equivalent of [`Self::read_chain_bytes`] used by repair: every
    /// cluster allocation and extension goes through `hook` and maps refusal
    /// to `VfsError::AllocationRefused`.
    fn read_chain_bytes_hook(
        &mut self,
        first: u32,
        len: u64,
        hook: &mut dyn FnMut() -> Result<(), VfsError>,
    ) -> Result<Vec<u8>, VfsError> {
        if len == 0 {
            return Ok(Vec::new());
        }
        if !self.in_heap(first) {
            return Err(VfsError::Io);
        }
        let max_len = usize::try_from(len).map_err(|_| VfsError::Io)?;
        let cb = self.cluster_bytes;
        let n_clusters = len.div_ceil(cb).min(self.cluster_count as u64 + 2);
        let mut out = Vec::new();
        let mut cl = first;
        for _ in 0..n_clusters {
            if !self.in_heap(cl) {
                return Err(VfsError::Io);
            }
            let mut full = self.read_cluster_hook(cl, hook)?;
            let take = (max_len - out.len()).min(full.len());
            if out.is_empty() {
                full.truncate(take);
                out = full;
            } else {
                crate::cluster_buffer::extend_with_reserve(
                    &mut out,
                    &full[..take],
                    |data, additional| {
                        hook()?;
                        data.try_reserve(additional)
                            .map_err(|_| VfsError::AllocationRefused)
                    },
                )?;
            }
            if out.len() >= max_len {
                break;
            }
            let next = self.fat_entry(cl)?;
            if next == FAT_EOC {
                break;
            }
            if !self.in_heap(next) || next == FAT_BAD {
                return Err(VfsError::Io);
            }
            cl = next;
        }
        Ok(out)
    }

    /// Hooked equivalent of [`Self::read_raw_dir`] used by repair.
    fn read_raw_dir_hook(
        &mut self,
        first: u32,
        no_chain: bool,
        data_len: Option<u64>,
        hook: &mut dyn FnMut() -> Result<(), VfsError>,
    ) -> Result<Vec<u8>, VfsError> {
        if first == 0 {
            return Ok(Vec::new());
        }
        let cap = data_len.map(|d| d.min(MAX_DIR_BYTES)).unwrap_or(MAX_DIR_BYTES);
        if no_chain {
            let dl = data_len.ok_or(VfsError::Io)?;
            let n = dl.div_ceil(self.cluster_bytes);
            if !self.in_heap(first) || first as u64 + n > self.cluster_count as u64 + 2 {
                return Err(VfsError::Io);
            }
            let lba = self.cluster_lba(first);
            let bytes = usize::try_from(cap).map_err(|_| VfsError::Io)?;
            crate::cluster_buffer::read_with_reserve(
                bytes,
                |data, additional| {
                    hook()?;
                    data.try_reserve_exact(additional)
                        .map_err(|_| VfsError::AllocationRefused)
                },
                |out| self.read_dev_range(lba, 0, out),
            )
        } else {
            self.read_chain_bytes_hook(first, cap, hook)
        }
    }

    // ---------------------------------------------------------- stream reads

    /// Read a file/stream: `first` + `no_chain` + `data_len` describe the
    /// allocation, `valid_len` how far user data was written (reads beyond
    /// it return zeroes per section 7.6.5). `offset` is the absolute file
    /// offset. Returns the number of bytes placed in `buf` (real data up to
    /// `min(end, valid_len)`, zeroes beyond, never past `data_len`).
    pub fn read_stream(
        &mut self,
        first: u32,
        no_chain: bool,
        data_len: u64,
        valid_len: u64,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<usize, VfsError> {
        if buf.is_empty() || offset >= data_len {
            return Ok(0);
        }
        let end = offset.checked_add(buf.len() as u64).ok_or(VfsError::Io)?.min(data_len);
        let take = (end - offset) as usize;
        let real_end = end.min(valid_len.min(data_len));
        let real_take = real_end.saturating_sub(offset) as usize;
        let cb = self.cluster_bytes;

        if no_chain {
            // One contiguous allocation: validate the span fits the heap,
            // then read the byte range directly (one batched request when
            // sector-aligned).
            if data_len == 0 || !self.in_heap(first) {
                return Err(VfsError::Io);
            }
            let n = data_len.div_ceil(cb);
            if first as u64 + n > self.cluster_count as u64 + 2 {
                return Err(VfsError::Io);
            }
            self.read_dev_range(self.cluster_lba(first), offset, &mut buf[..real_take])?;
        } else {
            if first == 0 {
                if data_len != 0 {
                    return Err(VfsError::Io);
                }
                return Ok(0);
            }
            let start_ci = offset / cb;
            let start_in = (offset % cb) as usize;
            let mut cl = self.nth_cluster(first, start_ci)?;
            let mut written = 0usize;
            let mut in_cl = start_in;
            let mut pos = offset;
            while pos < real_end {
                let remaining = real_end - pos;
                if in_cl != 0 || remaining < cb {
                    // Partial head/tail cluster: per-cluster copy path.
                    let full = self.read_cluster(cl)?;
                    let n = (remaining as usize).min(cb as usize - in_cl);
                    buf[written..written + n].copy_from_slice(&full[in_cl..in_cl + n]);
                    written += n;
                    pos += n as u64;
                    in_cl = 0;
                    if pos >= real_end {
                        break;
                    }
                    let next = self.fat_entry(cl)?;
                    if next == FAT_EOC {
                        break;
                    }
                    if !self.in_heap(next) || next == FAT_BAD {
                        return Err(VfsError::Io);
                    }
                    cl = next;
                    continue;
                }
                // Whole clusters in between: gather the longest prefix of
                // the chain whose links name consecutive cluster numbers —
                // one contiguous LBA run, one multi-sector request.
                let max_run = remaining / cb;
                let mut run = 1u64;
                let mut next = self.fat_entry(cl)?;
                while run < max_run
                    && next != FAT_EOC
                    && next != FAT_BAD
                    && self.in_heap(next)
                    && next as u64 == cl as u64 + run
                {
                    run += 1;
                    next = self.fat_entry(next)?;
                }
                let bytes = (run * cb) as usize;
                self.dev
                    .read(self.cluster_lba(cl), &mut buf[written..written + bytes])
                    .map_err(|_| VfsError::Io)?;
                written += bytes;
                pos += bytes as u64;
                if pos >= real_end {
                    break;
                }
                if next == FAT_EOC {
                    break;
                }
                if !self.in_heap(next) || next == FAT_BAD {
                    return Err(VfsError::Io);
                }
                cl = next;
            }
        }
        // Beyond ValidDataLength the medium is undefined: report zeroes.
        for b in &mut buf[real_take..take] {
            *b = 0;
        }
        Ok(take)
    }

    // ------------------------------------------------------------ raw writes

    /// Mirror of [`read_dev_range`]: write `buf` starting at byte `off`
    /// within sector `lba`. An aligned whole-sector remainder is one
    /// multi-sector `dev.write`; unaligned heads/tails are one
    /// read-modify-write sector each.
    fn write_dev_range(&mut self, lba: u64, off: u64, buf: &[u8]) -> Result<(), VfsError> {
        let ss = self.ss as usize;
        let mut pos = 0usize;
        let mut cur_lba = lba + off / ss as u64;
        let mut cur_off = (off % ss as u64) as usize;
        // `ExFatVol::open` validates `self.ss` is in `512..=4096` (vol.rs:167).
        let mut tmp_buf = [0u8; MAX_SECTOR_SIZE];
        while pos < buf.len() {
            let remaining = buf.len() - pos;
            if cur_off == 0 && remaining % ss == 0 {
                self.dev
                    .write(cur_lba, &buf[pos..])
                    .map_err(|_| VfsError::Io)?;
                return Ok(());
            }
            let tmp = &mut tmp_buf[..ss];
            self.dev.read(cur_lba, tmp).map_err(|_| VfsError::Io)?;
            let take = (ss - cur_off).min(remaining);
            tmp[cur_off..cur_off + take].copy_from_slice(&buf[pos..pos + take]);
            self.dev
                .write(cur_lba, tmp)
                .map_err(|_| VfsError::Io)?;
            pos += take;
            cur_lba += 1;
            cur_off = 0;
        }
        Ok(())
    }

    /// Overwrite one whole cluster (validated).
    pub fn write_cluster(&mut self, c: u32, data: &[u8]) -> Result<(), VfsError> {
        if !self.in_heap(c) || data.len() != self.cluster_bytes as usize {
            return Err(VfsError::Io);
        }
        self.dev
            .write(self.cluster_lba(c), data)
            .map_err(|_| VfsError::Io)
    }

    // ------------------------------------------------------ FAT + bitmap writes

    /// Write FatEntry[c] = `v` to the active FAT and every mirror copy, and
    /// keep the one-sector cache coherent. `c` must name a heap cluster.
    ///
    /// Order matters (stage-3 review MUST): the device is written FIRST and
    /// the cache is updated only after every copy accepted the sector. A
    /// refused write (e.g. a read-only device) must leave the cache saying
    /// what is actually on disk — if the cache were mutated first, a failed
    /// write would leave it claiming a free cluster that the disk still
    /// owns, and the next `fat_entry` would trust the unwritten value. On
    /// error the cache is invalidated outright, so the next read re-syncs
    /// from the primary FAT no matter which mirror copy failed.
    pub fn set_fat_entry(&mut self, c: u32, v: u32) -> Result<(), VfsError> {
        if !self.in_heap(c) {
            return Err(VfsError::Io);
        }
        let ss = self.ss as usize;
        let cell = c as usize * 4;
        let sector = self.fat_lba + (cell / ss) as u64;
        self.fat_load_sector(sector)?;
        let off = cell % ss;
        // Invalidate before staging the candidate cell in place: the device is
        // written first across every FAT copy, and the cache is re-tagged as
        // valid only after every copy accepts the sector. On any write error
        // `fat_cache_lba` stays `u64::MAX`, so the next `fat_entry` re-syncs
        // from the active FAT no matter which mirror copy failed.
        self.fat_cache_lba = u64::MAX;
        self.fat_cache[off..off + 4].copy_from_slice(&v.to_le_bytes());
        for f in 0..self.nfats {
            let base = self.fat_offset + f * self.fat_length;
            if self
                .dev
                .write(base + (cell / ss) as u64, &self.fat_cache)
                .is_err()
            {
                return Err(VfsError::Io);
            }
        }
        self.fat_cache_lba = sector;
        Ok(())
    }

    /// Byte offset and mask of cluster `c`'s bit in the allocation bitmap
    /// (one bit per cluster, LSB first, starting at cluster 2).
    fn bitmap_bit(c: u32) -> (u64, u8) {
        let i = (c - 2) as u64;
        (i / 8, 1 << (i % 8))
    }

    /// Reserve the one-cluster allocation-bitmap cache buffer before repair
    /// begins writing so `free_chain`, `bitmap_set` and the leak sweep never
    /// allocate on the write path.
    fn ensure_bm_cache_hook(
        &mut self,
        hook: &mut dyn FnMut() -> Result<(), VfsError>,
    ) -> Result<(), VfsError> {
        let bytes = usize::try_from(self.cluster_bytes).map_err(|_| VfsError::Io)?;
        if self.bm_cache.len() != bytes {
            hook()?;
            self.bm_cache = crate::cluster_buffer::zeroed(bytes)
                .map_err(|_| VfsError::AllocationRefused)?;
            self.bm_cache_cl = 0;
        }
        Ok(())
    }

    /// Load the bitmap cluster holding byte `byte_off` into the one-cluster
    /// cache, reusing an already-sized buffer in place. The bitmap is itself
    /// FAT-chained (section 7.1).
    fn bm_load(&mut self, byte_off: u64) -> Result<(), VfsError> {
        let ci = byte_off / self.cluster_bytes;
        let cl = self.nth_cluster(self.bitmap_first, ci)?;
        if self.bm_cache_cl != cl {
            let bytes = usize::try_from(self.cluster_bytes).map_err(|_| VfsError::Io)?;
            if self.bm_cache.len() != bytes {
                self.bm_cache = self.read_cluster(cl)?;
                self.bm_cache_cl = cl;
                return Ok(());
            }
            // Invalidate before overwriting so a failed reload never leaves
            // `bm_cache_cl` tagging stale or partially overwritten bytes.
            self.bm_cache_cl = 0;
            self.dev
                .read(self.cluster_lba(cl), &mut self.bm_cache)
                .map_err(|_| VfsError::Io)?;
            self.bm_cache_cl = cl;
        }
        Ok(())
    }

    fn bitmap_get(&mut self, c: u32) -> Result<bool, VfsError> {
        if !self.in_heap(c) {
            return Err(VfsError::Io);
        }
        let (off, mask) = Self::bitmap_bit(c);
        if off >= self.bitmap_len {
            return Err(VfsError::Io);
        }
        self.bm_load(off)?;
        let bo = (off % self.cluster_bytes) as usize;
        Ok(self.bm_cache[bo] & mask != 0)
    }

    /// Set or clear cluster `c`'s allocation bit, writing the bitmap
    /// cluster back through to the device.
    ///
    /// Order matters (stage-3 review MUST): the device write happens FIRST
    /// and the cache bit is flipped only after it succeeds — the same rule
    /// as [`Self::set_fat_entry`]. A refused write leaves the cache
    /// describing the on-disk bitmap, so a later `alloc_cluster` does not
    /// skip (or hand out) a cluster whose bit was never actually changed.
    fn bitmap_set(&mut self, c: u32, v: bool) -> Result<(), VfsError> {
        if !self.in_heap(c) {
            return Err(VfsError::Io);
        }
        let (off, mask) = Self::bitmap_bit(c);
        if off >= self.bitmap_len {
            return Err(VfsError::Io);
        }
        self.bm_load(off)?;
        let bo = (off % self.cluster_bytes) as usize;
        let old = self.bm_cache[bo];
        let new = if v { old | mask } else { old & !mask };
        if new == old {
            return Ok(());
        }
        // Write back only the touched sector (one read-modify-write), not
        // the whole bitmap cluster: allocation is per-cluster, and on a
        // large-cluster volume a full-cluster writeback per bit would be
        // quadratic in the number of allocations.
        let ss = self.ss as usize;
        let cl = self.bm_cache_cl;
        let lba = self.cluster_lba(cl) + (bo / ss) as u64;
        let in_sec = (bo % ss) as u64;
        self.write_dev_range(lba, in_sec, &[new])?;
        self.bm_cache[bo] = new;
        Ok(())
    }

    /// Allocate one free cluster: claim its bitmap bit and set its FAT cell
    /// to EOC. First-fit from cluster 2, like the FAT32 driver: freed gaps
    /// below the high-water mark are reused, which is what makes a
    /// deliberately sparse fixture chain possible. The one-cluster bitmap
    /// cache keeps each probe cheap.
    pub fn alloc_cluster(&mut self) -> Result<u32, VfsError> {
        let top = self.cluster_count + 1;
        let mut c = 2u32;
        while c <= top {
            if !self.bitmap_get(c)? {
                self.bitmap_set(c, true)?;
                if let Err(e) = self.set_fat_entry(c, FAT_EOC) {
                    // Preserve FAT-before-bitmap order: only clear the bitmap
                    // bit if every FAT copy accepts `0`, so a partial mirror
                    // write never leaves `bitmap == 0 && FAT != 0`.
                    if self.set_fat_entry(c, 0).is_ok() {
                        let _ = self.bitmap_set(c, false);
                    }
                    return Err(e);
                }
                // The cluster may carry a stale directory-parse entry from a
                // previous occupant; it must never be served for the new one.
                self.dir_cache.remove(&c);
                return Ok(c);
            }
            c += 1;
        }
        Err(VfsError::NoSpace)
    }

    /// Allocate a FAT-linked chain of `n` clusters (EOC at the end).
    /// Returns the first cluster (0 for `n == 0`). This writer allocates
    /// chained, never NoFatChain: contiguity is not promised. On mid-chain
    /// failure, any clusters allocated during this call are rolled back.
    pub fn alloc_chain(&mut self, n: u64) -> Result<u32, VfsError> {
        if n == 0 {
            return Ok(0);
        }
        if n > self.cluster_count as u64 {
            return Err(VfsError::NoSpace);
        }
        let mut first = 0u32;
        let mut prev = 0u32;
        let mut allocated = 0u64;
        for _ in 0..n {
            let c = match self.alloc_cluster() {
                Ok(c) => c,
                Err(e) => {
                    self.rollback_new_clusters(first, allocated, None);
                    return Err(e);
                }
            };
            if prev != 0 {
                if let Err(e) = self.set_fat_entry(prev, c) {
                    self.rollback_new_clusters(first, allocated, Some(c));
                    return Err(e);
                }
            } else {
                first = c;
            }
            prev = c;
            allocated += 1;
        }
        Ok(first)
    }

    /// Best-effort rollback of newly allocated, unpublished clusters: frees
    /// `extra` (if present) and at most `count` clusters along the chain
    /// starting at `first`, never following past `count` into a live
    /// successor. Preserves FAT-before-bitmap order on each cluster.
    fn rollback_new_clusters(&mut self, first: u32, count: u64, extra: Option<u32>) {
        if let Some(c) = extra {
            if self.in_heap(c) {
                if self.set_fat_entry(c, 0).is_ok() {
                    let _ = self.bitmap_set(c, false);
                }
                self.dir_cache.remove(&c);
            }
        }
        let mut cl = first;
        let mut remaining = count;
        while remaining > 0 && cl != 0 && self.in_heap(cl) {
            let next = self.fat_entry(cl).ok();
            if self.set_fat_entry(cl, 0).is_ok() {
                let _ = self.bitmap_set(cl, false);
            }
            self.dir_cache.remove(&cl);
            remaining -= 1;
            match next {
                Some(n) if n != FAT_EOC && n != FAT_BAD && self.in_heap(n) => cl = n,
                _ => break,
            }
        }
    }

    /// Release a file's whole allocation: FAT cells to 0, bitmap bits
    /// cleared. A NoFatChain allocation is a contiguous run of
    /// `data_len.div_ceil(cluster_bytes)` clusters starting at `first` (its
    /// FAT cells are don't-care, so they are zeroed too); a chained one is
    /// walked link by link, and a corrupt link mid-chain is `Io` — a caller
    /// that has already unpublished the name maps that to `CleanupFailed`.
    pub fn free_chain(&mut self, first: u32, no_chain: bool, data_len: u64) -> Result<(), VfsError> {
        if first == 0 {
            return Ok(());
        }
        if no_chain {
            let cb = self.cluster_bytes;
            let n = data_len.div_ceil(cb);
            if !self.in_heap(first) || first as u64 + n > self.cluster_count as u64 + 2 {
                return Err(VfsError::Io);
            }
            for c in first..first + n as u32 {
                self.set_fat_entry(c, 0)?;
                if let Err(e) = self.bitmap_set(c, false) {
                    // Partial free: the FAT cell is cleared but the bitmap
                    // write was refused -- evict any cached directory for
                    // this cluster before returning, never serve it stale.
                    self.dir_cache.remove(&c);
                    return Err(e);
                }
                self.dir_cache.remove(&c);
            }
            return Ok(());
        }
        let mut cl = first;
        loop {
            if !self.in_heap(cl) {
                return Err(VfsError::Io);
            }
            let next = self.fat_entry(cl)?;
            self.set_fat_entry(cl, 0)?;
            if let Err(e) = self.bitmap_set(cl, false) {
                // Partial free: FAT cleared, bitmap refused -- evict the
                // cache entry (same rule as the NoFatChain arm above).
                self.dir_cache.remove(&cl);
                return Err(e);
            }
            self.dir_cache.remove(&cl);
            if next == FAT_EOC {
                break;
            }
            if next == FAT_BAD || !self.in_heap(next) {
                return Err(VfsError::Io);
            }
            cl = next;
        }
        Ok(())
    }

    /// Free specific clusters (not a walked chain): FAT cell to 0, then the
    /// bitmap bit cleared, per cluster — the `free_chain` order. Used by the
    /// copy-on-write overwrite (STORAGE-7) to retire the old copies after the
    /// chain switch has landed. Device-first; a refused bitmap write evicts
    /// the dir cache for that cluster (the partial-free rule).
    pub fn free_clusters(&mut self, list: &[u32]) -> Result<(), VfsError> {
        for &c in list {
            if !self.in_heap(c) {
                return Err(VfsError::Io);
            }
            self.set_fat_entry(c, 0)?;
            if let Err(e) = self.bitmap_set(c, false) {
                self.dir_cache.remove(&c);
                return Err(e);
            }
            self.dir_cache.remove(&c);
        }
        Ok(())
    }

    /// Retire the old cluster run superseded by a durable COW switch, in the
    /// same FAT-then-bitmap order as [`Self::free_clusters`], without heap
    /// allocation and without following past `count` into any live successor.
    pub fn free_cow_old(&mut self, old: CowOldRun) -> Result<(), VfsError> {
        match old {
            CowOldRun::Contiguous { first, count } => {
                if count == 0 {
                    return Ok(());
                }
                if !self.in_heap(first)
                    || (first as u64)
                        .checked_add(count)
                        .map_or(true, |last| last > self.cluster_count as u64 + 2)
                {
                    return Err(VfsError::Io);
                }
                for offset in 0..count {
                    let c = first + offset as u32;
                    self.set_fat_entry(c, 0)?;
                    if let Err(e) = self.bitmap_set(c, false) {
                        self.dir_cache.remove(&c);
                        return Err(e);
                    }
                    self.dir_cache.remove(&c);
                }
                Ok(())
            }
            CowOldRun::Chained { first, count } => {
                let mut cl = first;
                for i in 0..count {
                    if !self.in_heap(cl) {
                        return Err(VfsError::Io);
                    }
                    let next = if i + 1 < count {
                        self.fat_entry(cl)?
                    } else {
                        FAT_EOC
                    };
                    self.set_fat_entry(cl, 0)?;
                    if let Err(e) = self.bitmap_set(cl, false) {
                        self.dir_cache.remove(&cl);
                        return Err(e);
                    }
                    self.dir_cache.remove(&cl);
                    if i + 1 < count {
                        if next == FAT_EOC || next == FAT_BAD || !self.in_heap(next) {
                            return Err(VfsError::Io);
                        }
                        cl = next;
                    }
                }
                Ok(())
            }
        }
    }

    /// Roll back an unpublished entry-switch COW preparation (when the caller
    /// failed before the new directory entry landed on disk). Frees only the
    /// `new_count` newly allocated clusters, never touching any live successor.
    pub fn rollback_cow_prepared(&mut self, prepared: CowPrepared) {
        if prepared.entry_switch {
            self.rollback_new_clusters(prepared.new_first, prepared.new_count, None);
        }
    }

    /// Reserve the single bounded cluster-sized scratch buffer needed for
    /// copy-on-write preparation before any disk mutation. On success `reserve`
    /// must leave the buffer empty and provide `capacity >= additional`,
    /// matching `Vec::try_reserve_exact`.
    pub fn prepare_cow_scratch_with_reserve(
        cluster_bytes: u64,
        reserve: impl FnOnce(&mut Vec<u8>, usize) -> Result<(), VfsError>,
    ) -> Result<Vec<u8>, VfsError> {
        let cb = usize::try_from(cluster_bytes).map_err(|_| VfsError::Io)?;
        if cb == 0 {
            return Err(VfsError::Io);
        }
        Self::zeroed_vec_with_reserve(cb, reserve)
    }

    fn validate_cow_args(
        &self,
        first: u32,
        no_chain: bool,
        data_len: u64,
        pos: u64,
        buf: &[u8],
    ) -> Result<(), VfsError> {
        if buf.is_empty() || pos.checked_add(buf.len() as u64).ok_or(VfsError::Io)? > data_len {
            return Err(VfsError::OutOfRange);
        }
        let cb = self.cluster_bytes;
        if no_chain {
            if data_len == 0 || !self.in_heap(first) {
                return Err(VfsError::Io);
            }
            let n = data_len.div_ceil(cb);
            if (first as u64)
                .checked_add(n)
                .map_or(true, |last| last > self.cluster_count as u64 + 2)
            {
                return Err(VfsError::Io);
            }
        } else if first == 0 || !self.in_heap(first) {
            return Err(VfsError::Io);
        }
        Ok(())
    }

    /// Copy-on-write preparation for an overwrite of `buf` at `pos` strictly
    /// inside the existing allocation (`pos + buf.len() <= data_len`)
    /// (STORAGE-7). Reserves one bounded cluster-sized buffer before any disk
    /// mutation, streams cluster copies into newly allocated clusters without
    /// growing cluster-index vectors, links the new run to the old successor,
    /// and switches the chain in ONE sector write (predecessor FAT link for a
    /// mid-file overwrite, or `entry_switch` for the caller to publish via
    /// `commit_stream_switch`). Failures provably before the publishing switch
    /// roll back all newly allocated clusters without touching the live
    /// successor chain; an error during the predecessor switch conservatively
    /// keeps the new run allocated so a partial FAT-mirror write never frees
    /// clusters referenced by the active FAT.
    ///
    /// Crash windows: a cut before the switch leaves the file fully OLD (the
    /// new clusters are unreachable — leaked, reclaimed by `repair`); a cut
    /// after the switch leaves it fully NEW (the old clusters leaked, also
    /// reclaimed). No window tears the content. A NoFatChain (contiguous)
    /// file is COW'd as a whole: the new allocation is chained, so the entry
    /// switch also clears the NoFatChain bit.
    pub fn cow_prepare(
        &mut self,
        first: u32,
        no_chain: bool,
        data_len: u64,
        pos: u64,
        buf: &[u8],
    ) -> Result<CowPrepared, VfsError> {
        self.cow_prepare_with_reserve(first, no_chain, data_len, pos, buf, Self::reserve_vec_u8)
    }

    /// Same as [`Self::cow_prepare`], using `reserve_buf` to reserve the
    /// single bounded cluster scratch buffer before any disk mutation.
    pub fn cow_prepare_with_reserve(
        &mut self,
        first: u32,
        no_chain: bool,
        data_len: u64,
        pos: u64,
        buf: &[u8],
        reserve_buf: impl FnOnce(&mut Vec<u8>, usize) -> Result<(), VfsError>,
    ) -> Result<CowPrepared, VfsError> {
        self.validate_cow_args(first, no_chain, data_len, pos, buf)?;
        let mut scratch = Self::prepare_cow_scratch_with_reserve(self.cluster_bytes, reserve_buf)?;
        self.cow_prepare_with_scratch(first, no_chain, data_len, pos, buf, &mut scratch)
            .map_err(|(e, _)| e)
    }

    /// Internal COW preparation returning `(err, may_be_published)` on failure.
    /// `may_be_published` is `true` only if the predecessor FAT switch write
    /// was attempted and failed (e.g. a second FAT mirror failed after the
    /// primary FAT already linked `pred -> new_first`); callers must not roll
    /// back newly allocated clusters or preceding stream growth in that case.
    pub(crate) fn cow_prepare_with_scratch(
        &mut self,
        first: u32,
        no_chain: bool,
        data_len: u64,
        pos: u64,
        buf: &[u8],
        scratch: &mut [u8],
    ) -> Result<CowPrepared, (VfsError, bool)> {
        self.validate_cow_args(first, no_chain, data_len, pos, buf)
            .map_err(|e| (e, false))?;
        let cb = self.cluster_bytes;
        if scratch.len() as u64 != cb {
            return Err((VfsError::Io, false));
        }
        let end = pos + buf.len() as u64;
        if no_chain {
            // Contiguous run: COW the whole allocation one cluster at a time
            // using the bounded scratch buffer so the single entry switch is
            // the only commit point.
            let n = data_len.div_ceil(cb);
            let mut new_first = 0u32;
            let mut new_prev = 0u32;
            let mut allocated = 0u64;
            for i in 0..n {
                let old_c = first + i as u32;
                if let Err(e) = self.read_dev_range(self.cluster_lba(old_c), 0, scratch) {
                    self.rollback_new_clusters(new_first, allocated, None);
                    return Err((e, false));
                }
                let cl_start = i * cb;
                if end > cl_start && pos < cl_start + cb {
                    let a = pos.max(cl_start);
                    let b = end.min(cl_start + cb);
                    scratch[(a - cl_start) as usize..(b - cl_start) as usize]
                        .copy_from_slice(&buf[(a - pos) as usize..(b - pos) as usize]);
                }
                let new_c = match self.alloc_cluster() {
                    Ok(c) => c,
                    Err(e) => {
                        self.rollback_new_clusters(new_first, allocated, None);
                        return Err((e, false));
                    }
                };
                if let Err(e) = self.write_cluster(new_c, scratch) {
                    self.rollback_new_clusters(new_first, allocated, Some(new_c));
                    return Err((e, false));
                }
                if new_prev != 0 {
                    if let Err(e) = self.set_fat_entry(new_prev, new_c) {
                        self.rollback_new_clusters(new_first, allocated, Some(new_c));
                        return Err((e, false));
                    }
                } else {
                    new_first = new_c;
                }
                new_prev = new_c;
                allocated += 1;
            }
            // Entry switch: new first cluster AND the NoFatChain bit cleared
            // (the new allocation is chained).
            return Ok(CowPrepared {
                new_first,
                entry_switch: true,
                new_count: n,
                old: CowOldRun::Contiguous { first, count: n },
            });
        }

        let c0 = pos / cb;
        let ck = (end - 1) / cb;
        let count = ck - c0 + 1;

        // Validate the existing chain and find `pred`, `old_run_first`, and
        // `old_succ` with zero heap allocation BEFORE allocating any cluster.
        let (pred, old_run_first) = if c0 > 0 {
            let p = self.nth_cluster(first, c0 - 1).map_err(|e| (e, false))?;
            let next = self.fat_entry(p).map_err(|e| (e, false))?;
            if next == FAT_EOC || next == FAT_BAD || !self.in_heap(next) {
                return Err((VfsError::Io, false));
            }
            (Some(p), next)
        } else {
            (None, first)
        };
        let mut walk = old_run_first;
        for _ in 1..count {
            let next = self.fat_entry(walk).map_err(|e| (e, false))?;
            if next == FAT_EOC || next == FAT_BAD || !self.in_heap(next) {
                return Err((VfsError::Io, false));
            }
            walk = next;
        }
        let old_succ = self.fat_entry(walk).map_err(|e| (e, false))?;

        // Stream-allocate, copy, patch, write, and link the replacement run
        // using only the bounded `scratch` buffer.
        let mut old_c = old_run_first;
        let mut new_first = 0u32;
        let mut new_prev = 0u32;
        let mut allocated = 0u64;
        for i in 0..count {
            if let Err(e) = self.read_dev_range(self.cluster_lba(old_c), 0, scratch) {
                self.rollback_new_clusters(new_first, allocated, None);
                return Err((e, false));
            }
            let cl_start = (c0 + i) * cb;
            let a = pos.max(cl_start);
            let b = end.min(cl_start + cb);
            scratch[(a - cl_start) as usize..(b - cl_start) as usize]
                .copy_from_slice(&buf[(a - pos) as usize..(b - pos) as usize]);
            let next_old = if i + 1 < count {
                match self.fat_entry(old_c) {
                    Ok(n) if n != FAT_EOC && n != FAT_BAD && self.in_heap(n) => n,
                    Ok(_) => {
                        self.rollback_new_clusters(new_first, allocated, None);
                        return Err((VfsError::Io, false));
                    }
                    Err(e) => {
                        self.rollback_new_clusters(new_first, allocated, None);
                        return Err((e, false));
                    }
                }
            } else {
                0
            };
            let new_c = match self.alloc_cluster() {
                Ok(c) => c,
                Err(e) => {
                    self.rollback_new_clusters(new_first, allocated, None);
                    return Err((e, false));
                }
            };
            if let Err(e) = self.write_cluster(new_c, scratch) {
                self.rollback_new_clusters(new_first, allocated, Some(new_c));
                return Err((e, false));
            }
            if new_prev != 0 {
                if let Err(e) = self.set_fat_entry(new_prev, new_c) {
                    self.rollback_new_clusters(new_first, allocated, Some(new_c));
                    return Err((e, false));
                }
            } else {
                new_first = new_c;
            }
            new_prev = new_c;
            allocated += 1;
            old_c = next_old;
        }
        // Link the new run into the old successor.
        if let Err(e) = self.set_fat_entry(new_prev, old_succ) {
            self.rollback_new_clusters(new_first, allocated, None);
            return Err((e, false));
        }
        // The switch: publishing write for mid-file overwrites. If
        // `set_fat_entry` fails (for example, a second FAT mirror fails after
        // the primary FAT already linked `p -> new_first`), publication is
        // ambiguous: keep the new clusters allocated (reclaimed by repair if
        // unpublished) and never free a potentially active chain.
        let (head_first, entry_switch) = match pred {
            Some(p) => {
                if let Err(e) = self.set_fat_entry(p, new_first) {
                    return Err((e, true));
                }
                (first, false)
            }
            None => (new_first, true),
        };
        Ok(CowPrepared {
            new_first: head_first,
            entry_switch,
            new_count: count,
            old: CowOldRun::Chained {
                first: old_run_first,
                count,
            },
        })
    }

    // ---------------------------------------------------------- stream writes

    /// Extend a chained file's allocation from `old_len` to `new_len` bytes
    /// by appending clusters at the chain end (or starting a new chain when
    /// `first == 0`). Returns the (possibly new) first cluster. Any failure
    /// mid-growth rolls back clusters allocated during this call.
    pub fn grow_stream(&mut self, first: u32, old_len: u64, new_len: u64) -> Result<u32, VfsError> {
        let (head, _growth) = self.grow_stream_tracked(first, old_len, new_len)?;
        Ok(head)
    }

    /// Same as [`Self::grow_stream`], returning rollback info
    /// `(old_tail, added_first, added_count)` when new clusters were appended.
    pub(crate) fn grow_stream_tracked(
        &mut self,
        first: u32,
        old_len: u64,
        new_len: u64,
    ) -> Result<(u32, Option<(u32, u32, u64)>), VfsError> {
        let cb = self.cluster_bytes;
        let have = old_len.div_ceil(cb);
        let want = new_len.div_ceil(cb);
        if want <= have {
            return Ok((first, None));
        }
        let need = want - have;
        if first == 0 || have == 0 {
            let head = self.alloc_chain(need)?;
            return Ok((head, Some((0, head, need))));
        }
        let cl = self.nth_cluster(first, have - 1)?;
        if self.fat_entry(cl)? != FAT_EOC {
            return Err(VfsError::Io);
        }
        let mut prev = cl;
        let mut added_first = 0u32;
        let mut added = 0u64;
        for _ in 0..need {
            let c = match self.alloc_cluster() {
                Ok(c) => c,
                Err(e) => {
                    self.rollback_stream_growth(cl, added_first, added, None);
                    return Err(e);
                }
            };
            if let Err(e) = self.set_fat_entry(prev, c) {
                self.rollback_stream_growth(cl, added_first, added, Some(c));
                return Err(e);
            }
            if added_first == 0 {
                added_first = c;
            }
            prev = c;
            added += 1;
        }
        Ok((first, Some((cl, added_first, added))))
    }

    pub(crate) fn rollback_stream_growth(
        &mut self,
        old_tail: u32,
        added_first: u32,
        added_count: u64,
        extra: Option<u32>,
    ) {
        if added_count == 0 && extra.is_none() {
            return;
        }
        if old_tail != 0 && self.set_fat_entry(old_tail, FAT_EOC).is_err() {
            // `old_tail` may still point to the newly allocated chain (or to
            // `extra` after a partial FAT-mirror write); keep all new clusters
            // allocated so the active chain never references freed clusters.
            return;
        }
        self.rollback_new_clusters(added_first, added_count, extra);
    }

    /// Write `buf` at absolute file `offset` inside the allocation `first` +
    /// `data_len`. The caller grows the allocation first, so every byte
    /// lands inside it. Chained files walk the FAT; NoFatChain files write
    /// the contiguous span directly. Whole-cluster runs whose links are
    /// consecutive are one multi-sector `dev.write`, mirroring `read_stream`.
    pub fn write_stream(
        &mut self,
        first: u32,
        no_chain: bool,
        data_len: u64,
        offset: u64,
        buf: &[u8],
    ) -> Result<(), VfsError> {
        if buf.is_empty() {
            return Ok(());
        }
        if offset.checked_add(buf.len() as u64).ok_or(VfsError::Io)? > data_len {
            return Err(VfsError::OutOfRange);
        }
        let cb = self.cluster_bytes;
        if no_chain {
            if data_len == 0 || !self.in_heap(first) {
                return Err(VfsError::Io);
            }
            let n = data_len.div_ceil(cb);
            if first as u64 + n > self.cluster_count as u64 + 2 {
                return Err(VfsError::Io);
            }
            return self.write_dev_range(self.cluster_lba(first), offset, buf);
        }
        if first == 0 {
            return Err(VfsError::Io);
        }
        let mut cl = self.nth_cluster(first, offset / cb)?;
        let mut pos = offset;
        let mut w = 0usize;
        let end = offset + buf.len() as u64;
        while pos < end {
            let remaining = (end - pos) as usize;
            let in_cl = (pos % cb) as usize;
            if in_cl != 0 || remaining < cb as usize {
                // Partial head/tail cluster: staged sector writes.
                let n = remaining.min(cb as usize - in_cl);
                self.write_dev_range(self.cluster_lba(cl), in_cl as u64, &buf[w..w + n])?;
                w += n;
                pos += n as u64;
                if pos >= end {
                    break;
                }
                let next = self.fat_entry(cl)?;
                if next == FAT_EOC || next == FAT_BAD || !self.in_heap(next) {
                    return Err(VfsError::Io);
                }
                cl = next;
                continue;
            }
            let max_run = (end - pos) / cb;
            let mut run = 1u64;
            let mut next = self.fat_entry(cl)?;
            while run < max_run
                && next != FAT_EOC
                && next != FAT_BAD
                && self.in_heap(next)
                && next as u64 == cl as u64 + run
            {
                run += 1;
                next = self.fat_entry(next)?;
            }
            let bytes = ((run * cb) as usize).min(buf.len() - w);
            self.dev
                .write(self.cluster_lba(cl), &buf[w..w + bytes])
                .map_err(|_| VfsError::Io)?;
            w += bytes;
            pos += bytes as u64;
            if pos >= end {
                break;
            }
            if next == FAT_EOC || next == FAT_BAD || !self.in_heap(next) {
                return Err(VfsError::Io);
            }
            cl = next;
        }
        Ok(())
    }

    /// Read `buf` at byte `offset` of the FAT chain from `first`. Mirror of
    /// [`Self::write_chain_range`].
    fn read_chain_range(
        &mut self,
        first: u32,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<(), VfsError> {
        if buf.is_empty() {
            return Ok(());
        }
        if !self.in_heap(first) {
            return Err(VfsError::Io);
        }
        let cb = self.cluster_bytes;
        let mut cl = self.nth_cluster(first, offset / cb)?;
        let mut pos = offset;
        let mut r = 0usize;
        let end = offset + buf.len() as u64;
        while pos < end {
            let in_cl = (pos % cb) as usize;
            let n = (cb as usize - in_cl).min(buf.len() - r);
            self.read_dev_range(self.cluster_lba(cl), in_cl as u64, &mut buf[r..r + n])?;
            r += n;
            pos += n as u64;
            if pos >= end {
                break;
            }
            let next = self.fat_entry(cl)?;
            if next == FAT_EOC || next == FAT_BAD || !self.in_heap(next) {
                return Err(VfsError::Io);
            }
            cl = next;
        }
        Ok(())
    }

    /// Write `buf` at byte `offset` of the FAT chain from `first` (directory
    /// entry sets). The chain must already be long enough.
    fn write_chain_range(&mut self, first: u32, offset: u64, buf: &[u8]) -> Result<(), VfsError> {
        if buf.is_empty() {
            return Ok(());
        }
        if !self.in_heap(first) {
            return Err(VfsError::Io);
        }
        let cb = self.cluster_bytes;
        let mut cl = self.nth_cluster(first, offset / cb)?;
        let mut pos = offset;
        let mut w = 0usize;
        let end = offset + buf.len() as u64;
        while pos < end {
            let in_cl = (pos % cb) as usize;
            let n = (cb as usize - in_cl).min(buf.len() - w);
            self.write_dev_range(self.cluster_lba(cl), in_cl as u64, &buf[w..w + n])?;
            w += n;
            pos += n as u64;
            if pos >= end {
                break;
            }
            let next = self.fat_entry(cl)?;
            if next == FAT_EOC || next == FAT_BAD || !self.in_heap(next) {
                return Err(VfsError::Io);
            }
            cl = next;
        }
        Ok(())
    }

    /// Validate `[offset, offset + len)` inside a contiguous `NoFatChain`
    /// directory `(first, dir_len)` and return its starting LBA without
    /// consulting the FAT.
    fn no_chain_dir_lba(
        &self,
        first: u32,
        dir_len: Option<u64>,
        offset: u64,
        len: usize,
    ) -> Result<u64, VfsError> {
        let dl = dir_len.ok_or(VfsError::Io)?;
        let end = offset.checked_add(len as u64).ok_or(VfsError::Io)?;
        if dl == 0 || end > dl.min(MAX_DIR_BYTES) || !self.in_heap(first) {
            return Err(VfsError::Io);
        }
        let n = dl.div_ceil(self.cluster_bytes);
        if (first as u64)
            .checked_add(n)
            .map_or(true, |last| last > self.cluster_count as u64 + 2)
        {
            return Err(VfsError::Io);
        }
        Ok(self.cluster_lba(first))
    }

    /// Read `buf` at byte `offset` of directory `(first, no_chain, dir_len)`.
    /// Contiguous `NoFatChain` directories address their linear cluster span
    /// directly without consulting the FAT; chained directories follow FAT
    /// links via [`Self::read_chain_range`].
    fn read_dir_range(
        &mut self,
        first: u32,
        no_chain: bool,
        dir_len: Option<u64>,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<(), VfsError> {
        if buf.is_empty() {
            return Ok(());
        }
        if no_chain {
            let lba = self.no_chain_dir_lba(first, dir_len, offset, buf.len())?;
            return self.read_dev_range(lba, offset, buf);
        }
        self.read_chain_range(first, offset, buf)
    }

    /// Write `buf` at byte `offset` of directory `(first, no_chain, dir_len)`.
    /// Mirror of [`Self::read_dir_range`].
    fn write_dir_range(
        &mut self,
        first: u32,
        no_chain: bool,
        dir_len: Option<u64>,
        offset: u64,
        buf: &[u8],
    ) -> Result<(), VfsError> {
        if buf.is_empty() {
            return Ok(());
        }
        if no_chain {
            let lba = self.no_chain_dir_lba(first, dir_len, offset, buf.len())?;
            return self.write_dev_range(lba, offset, buf);
        }
        self.write_chain_range(first, offset, buf)
    }

    // ------------------------------------------------- directory entry cache

    /// Parse and cache the directory at `first` (chained only) unless it is
    /// already cached. Oversized or NoFatChain directories are left
    /// uncached; callers fall back to the raw per-call path for them.
    fn dir_cache_prepare(
        &mut self,
        first: u32,
        no_chain: bool,
        data_len: Option<u64>,
        hook: &mut dyn FnMut() -> Result<(), VfsError>,
    ) -> Result<Option<DirCache>, VfsError> {
        if first == 0 || no_chain || self.dir_cache.contains_key(&first) {
            return Ok(None);
        }
        let raw = self.read_raw_dir(first, false, data_len)?;
        if raw.len() > MAX_CACHED_DIR_BYTES {
            return Ok(None);
        }
        let mut dc = DirCache {
            raw_len: raw.len(),
            end_off: raw.len(),
            entries: Vec::new(),
        };
        let mut found_end = false;
        let mut i = 0usize;
        while i + 32 <= raw.len() {
            let t = raw[i];
            if t == ET_END {
                dc.end_off = i;
                found_end = true;
                break;
            }
            if t & 0x80 == 0 {
                i += 32;
                continue;
            }
            if t == ET_VOLLABEL || t == ET_BITMAP || t == ET_UPCASE {
                i += 32;
                continue;
            }
            let n = raw[i + 1] as usize;
            let setlen = (n + 1) * 32;
            if i + setlen > raw.len() {
                break;
            }
            let set = &raw[i..i + setlen];
            if set_checksum(set) == le16(set, 2) {
                let mut bytes = Vec::new();
                hook()?;
                bytes.try_reserve_exact(set.len()).map_err(|_| VfsError::AllocationRefused)?;
                bytes.extend_from_slice(set);
                let rs = RawSet { etype: t, bytes };
                // Read the stream NameHash only for a set interpret_file_set
                // accepts (>= 96 bytes): a checksum-valid 32-byte primary
                // (SecondaryCount 0) has no offset 36, and le16 would index
                // past the end — the same rule the append path already uses.
                let info = interpret_file_set_hook(&rs, &self.upcase, hook)?;
                let (up, hash) = match &info {
                    Some(fi) => {
                        let mut up = Vec::new();
                        hook()?;
                        up.try_reserve_exact(fi.name.encode_utf16().count()).map_err(|_| VfsError::AllocationRefused)?;
                        up.extend(fi.name.encode_utf16().map(|c| self.upcase.get(c as usize).copied().unwrap_or(c)));
                        (up, le16(set, 32 + 4))
                    },
                    None => (Vec::new(), 0),
                };
                if dc.entries.len() == dc.entries.capacity() { hook()?; }
                dc.entries.try_reserve(1).map_err(|_| VfsError::AllocationRefused)?;
                dc.entries.push(CachedEntry {
                    off: i,
                    setlen,
                    in_use: true,
                    hash,
                    up,
                    info,
                });
            }
            i += setlen;
        }
        // A directory without an end-of-directory marker is malformed: leave
        // it uncached, so reads fall back to the raw parse and an append
        // returns Io there exactly as on the uncached path -- the cached
        // append must never write past the buffer at raw.len().
        Ok(if found_end { Some(dc) } else { None })
    }

    fn dir_cache_load(&mut self, first: u32, no_chain: bool, data_len: Option<u64>) -> Result<(), VfsError> {
        self.dir_cache_load_hook(first, no_chain, data_len, &mut || Ok(()))
    }

    fn dir_cache_load_hook(&mut self, first: u32, no_chain: bool, data_len: Option<u64>,
        hook: &mut dyn FnMut() -> Result<(), VfsError>) -> Result<(), VfsError> {
        if let Some(dc) = self.dir_cache_prepare(first, no_chain, data_len, hook)? {
            if self.dir_cache.0.len() == self.dir_cache.0.capacity() { hook()?; }
            self.dir_cache.reserve_one()?;
            self.dir_cache.insert_reserved(first, dc);
        }
        Ok(())
    }

    // ------------------------------------------------------- directory writes

    /// Grow a chained directory by one zeroed cluster linked at the end of
    /// its FAT chain. This writer only ever creates chained directories, so
    /// a NoFatChain directory passed here is foreign and full: refuse rather
    /// than corrupt it.
    fn dir_grow(&mut self, first: u32, no_chain: bool) -> Result<(), VfsError> {
        if no_chain {
            return Err(VfsError::Unsupported);
        }
        let bytes = usize::try_from(self.cluster_bytes).map_err(|_| VfsError::Io)?;
        crate::cluster_buffer::zeroed_then(bytes, |zero| {
            let c = self.alloc_cluster()?;
            self.write_cluster(c, zero)?;
            let mut cl = first;
            loop {
                let next = self.fat_entry(cl)?;
                if next == FAT_EOC {
                    self.set_fat_entry(cl, c)?;
                    break;
                }
                if next == FAT_BAD || !self.in_heap(next) {
                    return Err(VfsError::Io);
                }
                cl = next;
            }
            Ok(())
        })
    }

    /// Append one entry set to a directory: find the end-of-directory
    /// marker, grow the directory one cluster if the set does not fit, write
    /// the set and a fresh end marker behind it. `dir_len` is the
    /// directory's DataLength for subdirectories (root passes `None`: its
    /// length is chain-determined) and is advanced on growth. Returns the
    /// byte offset the set was written at.
    pub fn dir_append_set(
        &mut self,
        first: u32,
        no_chain: bool,
        dir_len: &mut Option<u64>,
        set: &[u8],
    ) -> Result<u64, VfsError> {
        self.dir_append_set_with_reserve(first, no_chain, dir_len, set, |data, additional| {
            data.try_reserve_exact(additional).map_err(|_| VfsError::Io)
        })
    }

    /// Same as [`Self::dir_append_set`], using `reserve` for the append tail
    /// buffer so callers and host tests can control reservation before any
    /// directory cache load, directory growth, or disk write occurs.
    pub fn dir_append_set_with_reserve(
        &mut self,
        first: u32,
        no_chain: bool,
        dir_len: &mut Option<u64>,
        set: &[u8],
        reserve: impl FnOnce(&mut Vec<u8>, usize) -> Result<(), VfsError>,
    ) -> Result<u64, VfsError> {
        self.dir_append_set_with_parser_hook(first, no_chain, dir_len, set, reserve, || Ok(()))
    }

    /// Inject refusal at the shared interpreter after the device accepts the append.
    pub fn dir_append_set_with_parser_hook(
        &mut self, first: u32, no_chain: bool, dir_len: &mut Option<u64>, set: &[u8],
        reserve: impl FnOnce(&mut Vec<u8>, usize) -> Result<(), VfsError>,
        hook: impl FnMut() -> Result<(), VfsError>,
    ) -> Result<u64, VfsError> {
        self.dir_append_set_with_cache_hooks(first, no_chain, dir_len, set, reserve, hook, || Ok(()))
    }

    /// Inject refusals at parser and cache reservations independently.
    pub fn dir_append_set_with_cache_hooks(
        &mut self, first: u32, no_chain: bool, dir_len: &mut Option<u64>, set: &[u8],
        reserve: impl FnOnce(&mut Vec<u8>, usize) -> Result<(), VfsError>,
        mut parser_hook: impl FnMut() -> Result<(), VfsError>,
        mut cache_hook: impl FnMut() -> Result<(), VfsError>,
    ) -> Result<u64, VfsError> {
        crate::cluster_buffer::append_tail_then_with_reserve(set, ET_END, reserve, |tail| {
            if first != 0 && !no_chain {
                self.dir_cache_load_hook(first, false, *dir_len, &mut cache_hook)?;
                if self.dir_cache.contains_key(&first) {
                    return self.dir_append_set_cached(first, dir_len, set, tail, &mut parser_hook, &mut cache_hook);
                }
            }
            self.dir_append_set_raw(first, no_chain, dir_len, tail)
        })
    }

    /// Cached fast path of [`Self::dir_append_set`]: the end marker and the
    /// chain length come from the in-memory parse, so an append is one small
    /// write instead of a full-directory read + scan. The append tail buffer
    /// is already reserved before `dir_cache_load` and `dir_grow`, and the
    /// tail is written to the device FIRST; the cache is updated only on
    /// success and dropped on any write error (the device-first rule).
    fn dir_append_set_cached(
        &mut self,
        first: u32,
        dir_len: &mut Option<u64>,
        set: &[u8],
        tail: &[u8],
        hook: &mut dyn FnMut() -> Result<(), VfsError>,
        cache_hook: &mut dyn FnMut() -> Result<(), VfsError>,
    ) -> Result<u64, VfsError> {
        let (o, mut raw_len) = {
            let dc = self.dir_cache.get(&first).ok_or(VfsError::Io)?;
            (dc.end_off, dc.raw_len)
        };
        let need = o.checked_add(tail.len()).ok_or(VfsError::Io)?;
        while raw_len < need {
            if let Err(e) = self.dir_grow(first, false) {
                self.dir_cache.remove(&first);
                return Err(e);
            }
            if let Some(dl) = dir_len.as_mut() {
                *dl += self.cluster_bytes;
            }
            raw_len += self.cluster_bytes as usize;
        }
        // Write only the set plus one fresh (zeroed) end-marker entry --
        // not the whole tail of the directory, which would make appends
        // quadratic in directory size.
        if let Err(e) = self.write_chain_range(first, o as u64, tail) {
            self.dir_cache.remove(&first);
            return Err(e);
        }
        // The device accepted the tail: only now may the cache describe it.
        if raw_len <= MAX_CACHED_DIR_BYTES {
            let parsed = (|| -> Result<Option<(FileInfo, Vec<u16>)>, VfsError> {
                if set_checksum(set) != le16(set, 2) { return Ok(None); }
                let mut bytes = Vec::new();
                cache_hook()?;
                bytes.try_reserve_exact(set.len()).map_err(|_| VfsError::AllocationRefused)?;
                bytes.extend_from_slice(set);
                let rs = RawSet { etype: set[0], bytes };
                let Some(info) = interpret_file_set_hook(&rs, &self.upcase, hook)? else { return Ok(None); };
                let mut up = Vec::new();
                cache_hook()?;
                up.try_reserve_exact(info.name.encode_utf16().count()).map_err(|_| VfsError::AllocationRefused)?;
                up.extend(info.name.encode_utf16().map(|c| self.upcase.get(c as usize).copied().unwrap_or(c)));
                Ok(Some((info, up)))
            })();
            let parsed = match parsed {
                Ok(parsed) => parsed,
                Err(_) => {
                    self.dir_cache.remove(&first);
                    return Ok(o as u64);
                }
            };
            // The device accepted the append. A failed cache expansion must
            // evict the stale cache and report the successful write.
            if parsed.is_some() {
                let dc = self.dir_cache.get_mut(&first).ok_or(VfsError::Io)?;
                if dc.entries.len() == dc.entries.capacity()
                    && (cache_hook().is_err() || dc.entries.try_reserve(1).is_err())
                {
                    self.dir_cache.remove(&first);
                    return Ok(o as u64);
                }
            }
            let dc = self.dir_cache.get_mut(&first).ok_or(VfsError::Io)?;
            dc.raw_len = raw_len;
            // The tail wrote the set at `o` and a fresh end marker right
            // behind it: the next append goes at o + set.len().
            dc.end_off = o + set.len();
            if let Some((info, up)) = parsed {
                dc.entries.push(CachedEntry {
                    off: o,
                    setlen: set.len(),
                    in_use: true,
                    hash: le16(set, 32 + 4),
                    up,
                    info: Some(info),
                });
            }
        } else {
            // Grew past the caching cap: fall back to raw parsing from now on.
            self.dir_cache.remove(&first);
        }
        Ok(o as u64)
    }

    /// Raw (uncached) path of [`Self::dir_append_set`], kept for oversized
    /// and NoFatChain directories.
    fn dir_append_set_raw(
        &mut self,
        first: u32,
        no_chain: bool,
        dir_len: &mut Option<u64>,
        tail: &[u8],
    ) -> Result<u64, VfsError> {
        let raw = self.read_raw_dir(first, no_chain, *dir_len)?;
        // The end-of-directory marker is a whole entry with EntryType 0x00
        // at an entry boundary -- scan entry-aligned, or a zero byte inside
        // another entry (a SecondaryCount, a checksum byte, ...) would be
        // mistaken for it.
        let mut o = None;
        let mut i = 0usize;
        while i + 32 <= raw.len() {
            if raw[i] == ET_END {
                o = Some(i);
                break;
            }
            let t = raw[i];
            if t & 0x80 == 0 || t == ET_VOLLABEL || t == ET_BITMAP || t == ET_UPCASE {
                i += 32;
            } else {
                let setlen = (raw[i + 1] as usize + 1) * 32;
                if i + setlen > raw.len() { break; }
                i += setlen;
            }
        }
        let o = o.ok_or(VfsError::Io)?;
        if o % 32 != 0 {
            return Err(VfsError::Io);
        }
        let mut raw_len = raw.len();
        drop(raw);
        let need = o.checked_add(tail.len()).ok_or(VfsError::Io)?;
        if !no_chain && need > MAX_DIR_BYTES as usize {
            return Err(VfsError::Io);
        }
        let cb = usize::try_from(self.cluster_bytes).map_err(|_| VfsError::Io)?;
        // The set plus a fresh end marker must fit: grow the directory (a
        // cluster at a time, so a set spanning more than one cluster of
        // headroom still lands) until they do. Track the grown length
        // directly (capped at `MAX_DIR_BYTES`, matching `read_raw_dir`)
        // rather than re-reading the entire directory after `dir_grow`
        // has already mutated bitmap and FAT.
        while raw_len < need {
            let before = raw_len;
            self.dir_grow(first, no_chain)?;
            if let Some(dl) = dir_len.as_mut() {
                *dl += self.cluster_bytes;
            }
            raw_len = raw_len.saturating_add(cb).min(MAX_DIR_BYTES as usize);
            if raw_len <= before {
                return Err(VfsError::Io);
            }
        }
        // Write only the set plus one fresh (zeroed) end-marker entry --
        // not the whole tail of the directory, which would make appends
        // quadratic in directory size.
        self.write_chain_range(first, o as u64, tail)?;
        Ok(o as u64)
    }

    /// Locate the byte offset and raw bytes of the file entry set whose
    /// up-cased name matches `name` (checksum-verified, hash-verified).
    /// Cached directories resolve from the in-memory parse and read only the
    /// one set from the device.
    pub fn dir_find_set(
        &mut self,
        first: u32,
        no_chain: bool,
        dir_len: Option<u64>,
        name: &str,
    ) -> Result<(usize, Vec<u8>, FileInfo), VfsError> {
        self.dir_find_set_with_reserve(
            first,
            no_chain,
            dir_len,
            name,
            Self::reserve_vec_u8,
            Self::reserve_string,
        )
    }

    /// Same as [`Self::dir_find_set`], using `reserve_bytes` for the raw entry
    /// set bytes and `reserve_name` for the matched `FileInfo`'s name. On
    /// success each reservation must leave its buffer empty and provide
    /// `capacity >= additional`, matching `try_reserve_exact`. Misses return
    /// `NotFound` without invoking either reservation; refusal returns
    /// `AllocationRefused` before reading the matched set (cached path) and
    /// without leaving a newly loaded cache entry behind.
    pub fn dir_find_set_with_reserve(
        &mut self,
        first: u32,
        no_chain: bool,
        dir_len: Option<u64>,
        name: &str,
        reserve_bytes: impl FnOnce(&mut Vec<u8>, usize) -> Result<(), VfsError>,
        reserve_name: impl FnOnce(&mut String, usize) -> Result<(), VfsError>,
    ) -> Result<(usize, Vec<u8>, FileInfo), VfsError> {
        let want_hash = self.upcase_name_hash(name);
        if first != 0 && !no_chain {
            let was_cached = self.dir_cache.contains_key(&first);
            self.dir_cache_load(first, false, dir_len)?;
            if let Some(dc) = self.dir_cache.get(&first) {
                let upcase = &self.upcase;
                if let Some(e) = dc.entries.iter().find(|e| {
                    e.in_use
                        && e.info.is_some()
                        && e.hash == want_hash
                        && Self::upcase_eq_slice(upcase, name, &e.up)
                }) {
                    let (off, setlen) = (e.off, e.setlen);
                    let pair_res = match Self::zeroed_vec_with_reserve(setlen, reserve_bytes) {
                        Ok(bytes) => Self::clone_file_info_with_reserve(
                            e.info.as_ref().expect("checked in the find above"),
                            reserve_name,
                        )
                        .map(|info| (bytes, info)),
                        Err(err) => Err(err),
                    };
                    let (mut bytes, info) = match pair_res {
                        Ok(pair) => pair,
                        Err(err) => {
                            if !was_cached {
                                self.dir_cache.remove(&first);
                            }
                            return Err(err);
                        }
                    };
                    self.read_chain_range(first, off as u64, &mut bytes)?;
                    return Ok((off, bytes, info));
                }
                return Err(VfsError::NotFound);
            }
        }
        self.dir_find_set_raw_with_reserve(
            first,
            no_chain,
            dir_len,
            name,
            reserve_bytes,
            reserve_name,
        )
    }

    /// Raw (uncached) path of [`Self::dir_find_set_with_reserve`].
    fn dir_find_set_raw_with_reserve(
        &mut self,
        first: u32,
        no_chain: bool,
        dir_len: Option<u64>,
        name: &str,
        reserve_bytes: impl FnOnce(&mut Vec<u8>, usize) -> Result<(), VfsError>,
        reserve_name: impl FnOnce(&mut String, usize) -> Result<(), VfsError>,
    ) -> Result<(usize, Vec<u8>, FileInfo), VfsError> {
        let raw = self.read_raw_dir(first, no_chain, dir_len)?;
        if let Some((off, setlen)) = self.find_matching_set_in_raw(&raw, name) {
            let set = &raw[off..off + setlen];
            let bytes = Self::copy_slice_with_reserve(set, reserve_bytes)?;
            let info = Self::decode_matched_file_set(set, &self.upcase, reserve_name)?;
            return Ok((off, bytes, info));
        }
        Err(VfsError::NotFound)
    }

    /// Locate the byte offset and raw bytes of the file entry set named `name`
    /// without cloning `FileInfo` (used by [`Self::dir_update_stream`]).
    fn dir_find_set_bytes_with_reserve(
        &mut self,
        first: u32,
        no_chain: bool,
        dir_len: Option<u64>,
        name: &str,
        reserve_bytes: impl FnOnce(&mut Vec<u8>, usize) -> Result<(), VfsError>,
    ) -> Result<(usize, Vec<u8>), VfsError> {
        let want_hash = self.upcase_name_hash(name);
        if first != 0 && !no_chain {
            let was_cached = self.dir_cache.contains_key(&first);
            self.dir_cache_load(first, false, dir_len)?;
            if let Some(dc) = self.dir_cache.get(&first) {
                let upcase = &self.upcase;
                if let Some(e) = dc.entries.iter().find(|e| {
                    e.in_use
                        && e.info.is_some()
                        && e.hash == want_hash
                        && Self::upcase_eq_slice(upcase, name, &e.up)
                }) {
                    let (off, setlen) = (e.off, e.setlen);
                    let mut bytes = match Self::zeroed_vec_with_reserve(setlen, reserve_bytes) {
                        Ok(bytes) => bytes,
                        Err(err) => {
                            if !was_cached {
                                self.dir_cache.remove(&first);
                            }
                            return Err(err);
                        }
                    };
                    self.read_chain_range(first, off as u64, &mut bytes)?;
                    return Ok((off, bytes));
                }
                return Err(VfsError::NotFound);
            }
        }
        let raw = self.read_raw_dir(first, no_chain, dir_len)?;
        if let Some((off, setlen)) = self.find_matching_set_in_raw(&raw, name) {
            let bytes = Self::copy_slice_with_reserve(&raw[off..off + setlen], reserve_bytes)?;
            return Ok((off, bytes));
        }
        Err(VfsError::NotFound)
    }

    /// Scan a raw directory buffer for the first checksum-verified, valid file
    /// entry set whose decoded name matches `want` under this volume's up-case
    /// table. Performs zero heap allocations and preserves the entry stepping,
    /// truncation, checksum, and malformed-set rules of `parse_entry_sets` +
    /// `interpret_file_set`.
    fn find_matching_set_in_raw(&self, raw: &[u8], want: &str) -> Option<(usize, usize)> {
        let mut i = 0usize;
        while i + 32 <= raw.len() {
            let t = raw[i];
            if t == ET_END {
                break;
            }
            if t & 0x80 == 0 {
                i += 32;
                continue;
            }
            if t == ET_VOLLABEL || t == ET_BITMAP || t == ET_UPCASE {
                i += 32;
                continue;
            }
            let n = raw[i + 1] as usize;
            let setlen = (n + 1) * 32;
            if i + setlen > raw.len() {
                break;
            }
            let set = &raw[i..i + setlen];
            if set_checksum(set) == le16(set, 2) && self.file_set_matches_name(set, want) {
                return Some((i, setlen));
            }
            i += setlen;
        }
        None
    }

    /// Validate a checksum-verified raw entry set slice and compare its
    /// decoded name against `want` under this volume's up-case table without
    /// heap allocation.
    fn file_set_matches_name(&self, set: &[u8], want: &str) -> bool {
        if set.len() < 96 || set[0] != ET_FILE {
            return false;
        }
        let n = set[1] as usize;
        if n < 2 || set[32] != ET_STREAM {
            return false;
        }
        let stream = &set[32..64];
        let name_len = stream[3] as usize;
        let first = le32(stream, 20);
        let data_len = le64(stream, 24);
        if set[64] != ET_NAME || name_len == 0 || name_len > 255 {
            return false;
        }
        let avail_chars = n.saturating_sub(1) * 15;
        if name_len > avail_chars { return false; }
        let Some(legacy) = filename_legacy_layout(set, name_len, &self.upcase) else { return false };
        if first == 0 && data_len != 0 {
            return false;
        }
        let mut stored_hash = 0u16;
        for j in 0..name_len {
            let c = le16(set, filename_unit_offset(legacy, j));
            stored_hash =
                Self::name_hash_step(stored_hash, Self::upcase_code_unit(&self.upcase, c));
        }
        if stored_hash != le16(stream, 4) {
            return false;
        }
        let mut want_iter = want
            .encode_utf16()
            .map(|c| Self::upcase_code_unit(&self.upcase, c));
        let mut buf = [0u16; 2];
        for r in core::char::decode_utf16((0..name_len).map(|j| le16(set, filename_unit_offset(legacy, j)))) {
            let ch = r.unwrap_or(char::REPLACEMENT_CHARACTER);
            for &u in ch.encode_utf16(&mut buf).iter() {
                if want_iter.next() != Some(Self::upcase_code_unit(&self.upcase, u)) {
                    return false;
                }
            }
        }
        want_iter.next().is_none()
    }

    /// Mark the entry set named `name` unused (InUse bit cleared on every
    /// entry of the set — the spec's delete) and write it back. Returns the
    /// file's info so the caller can free its chain afterwards.
    pub fn dir_remove_set(
        &mut self,
        first: u32,
        no_chain: bool,
        dir_len: Option<u64>,
        name: &str,
    ) -> Result<FileInfo, VfsError> {
        self.dir_remove_set_with_reserve(
            first,
            no_chain,
            dir_len,
            name,
            Self::reserve_vec_u8,
            Self::reserve_string,
        )
    }

    /// Same as [`Self::dir_remove_set`], injecting reservation providers for
    /// the matched entry set's raw bytes and returned `FileInfo` name. Refusal
    /// fails before any device write or `dir_cache` mutation.
    pub fn dir_remove_set_with_reserve(
        &mut self,
        first: u32,
        no_chain: bool,
        dir_len: Option<u64>,
        name: &str,
        reserve_bytes: impl FnOnce(&mut Vec<u8>, usize) -> Result<(), VfsError>,
        reserve_name: impl FnOnce(&mut String, usize) -> Result<(), VfsError>,
    ) -> Result<FileInfo, VfsError> {
        let (off, mut bytes, info) = self.dir_find_set_with_reserve(
            first,
            no_chain,
            dir_len,
            name,
            reserve_bytes,
            reserve_name,
        )?;
        let n = bytes[1] as usize;
        for e in 0..=n {
            let deleted = bytes[e * 32] & !0x80;
            bytes[e * 32] = if deleted == ET_END { ET_NAME & !0x80 } else { deleted };
        }
        // Device first: the cache is marked only after the write lands and
        // dropped on error (the device-first rule).
        if let Err(e) = self.write_chain_range(first, off as u64, &bytes) {
            if !no_chain {
                self.dir_cache.remove(&first);
            }
            return Err(e);
        }
        if !no_chain {
            if let Some(dc) = self.dir_cache.get_mut(&first) {
                if let Some(ce) = dc.entries.iter_mut().find(|e| e.off == off) {
                    ce.in_use = false;
                }
            }
        }
        Ok(info)
    }

    /// Patch the stream extension of the entry set named `name` (first
    /// cluster, ValidDataLength, NoFatChain bit, DataLength) and refresh the
    /// set checksum, then write the set back.
    pub fn dir_update_stream(
        &mut self,
        first: u32,
        no_chain: bool,
        dir_len: Option<u64>,
        name: &str,
        new_first: u32,
        new_valid_len: u64,
        new_no_chain: bool,
        new_data_len: u64,
    ) -> Result<(), VfsError> {
        self.dir_update_stream_with_reserve(
            first,
            no_chain,
            dir_len,
            name,
            new_first,
            new_valid_len,
            new_no_chain,
            new_data_len,
            Self::reserve_vec_u8,
        )
    }

    /// Same as [`Self::dir_update_stream`], injecting the reservation provider
    /// for the matched entry set's raw bytes. Refusal fails before any device
    /// write or `dir_cache` mutation.
    pub fn dir_update_stream_with_reserve(
        &mut self,
        first: u32,
        no_chain: bool,
        dir_len: Option<u64>,
        name: &str,
        new_first: u32,
        new_valid_len: u64,
        new_no_chain: bool,
        new_data_len: u64,
        reserve_bytes: impl FnOnce(&mut Vec<u8>, usize) -> Result<(), VfsError>,
    ) -> Result<(), VfsError> {
        let (off, mut bytes) =
            self.dir_find_set_bytes_with_reserve(first, no_chain, dir_len, name, reserve_bytes)?;
        migrate_legacy_filename(&mut bytes, &self.upcase)?;
        let st = 32;
        bytes[st + 1] = (bytes[st + 1] & !0x02) | if new_no_chain { 0x02 } else { 0x00 };
        put64(&mut bytes, st + 8, new_valid_len);
        put32(&mut bytes, st + 20, new_first);
        put64(&mut bytes, st + 24, new_data_len);
        let ck = set_checksum(&bytes);
        put16(&mut bytes, 2, ck);
        // Device first: the cached entry is patched only after the write
        // lands and dropped on error (the device-first rule).
        if let Err(e) = self.write_chain_range(first, off as u64, &bytes) {
            if !no_chain {
                self.dir_cache.remove(&first);
            }
            return Err(e);
        }
        if !no_chain {
            if let Some(dc) = self.dir_cache.get_mut(&first) {
                if let Some(ce) = dc.entries.iter_mut().find(|e| e.off == off) {
                    if let Some(fi) = ce.info.as_mut() {
                        fi.first_cluster = new_first;
                        fi.valid_len = new_valid_len;
                        fi.no_chain = new_no_chain;
                        fi.data_len = new_data_len;
                    }
                }
            }
        }
        Ok(())
    }

    /// Sector size of the underlying device, in bytes.
    pub fn sector_size(&self) -> u64 {
        self.ss
    }

    /// Whether the underlying device accepts writes (false on a read-only
    /// attachment). STORAGE-2's tier refuses mutating opens up front based
    /// on this instead of discovering it by writing.
    pub fn is_writable(&self) -> bool {
        self.writable
    }

    /// Like [`Self::build_file_set`], but when `old_set` is an entry set for
    /// the SAME name (same length), the primary entry's attributes and
    /// timestamps (bytes 4..32) are carried over instead of zeroed, and the
    /// set checksum is recomputed. Used by the straddle rebuild so a
    /// link-then-unlink commit does not reset the file's timestamps (the
    /// in-place arm keeps them naturally).
    pub fn build_file_set_preserving(
        &self,
        name: &str,
        fields: &StreamFields,
        old_set: &[u8],
    ) -> Result<Vec<u8>, VfsError> {
        let mut set = self.build_file_set(
            name,
            fields.is_dir,
            fields.first,
            fields.data_len,
            fields.valid_len,
            fields.no_chain,
        )?;
        if old_set.len() == set.len() {
            set[4..32].copy_from_slice(&old_set[4..32]);
            let ck = set_checksum(&set);
            put16(&mut set, 2, ck);
        }
        Ok(set)
    }

    /// Build one file/directory entry set (primary + stream + name entries)
    /// with a correct set checksum and NameHash, up-cased with this
    /// volume's own table. Kernel-side twin of `format::file_entry_set`
    /// (which is host-only and uses the fixture's simple table).
    pub fn build_file_set(
        &self,
        name: &str,
        is_dir: bool,
        first: u32,
        data_len: u64,
        valid_len: u64,
        no_chain: bool,
    ) -> Result<Vec<u8>, VfsError> {
        self.build_file_set_with_reserve(
            name,
            is_dir,
            first,
            data_len,
            valid_len,
            no_chain,
            Self::reserve_vec_u8,
        )
    }

    /// Same as [`Self::build_file_set`], reserving the exact entry-set byte
    /// buffer through `reserve` after validating the name length. On success
    /// `reserve` must leave the buffer empty and provide
    /// `capacity >= additional`, matching `Vec::try_reserve_exact`.
    pub fn build_file_set_with_reserve(
        &self,
        name: &str,
        is_dir: bool,
        first: u32,
        data_len: u64,
        valid_len: u64,
        no_chain: bool,
        reserve: impl FnOnce(&mut Vec<u8>, usize) -> Result<(), VfsError>,
    ) -> Result<Vec<u8>, VfsError> {
        // The name entries store the name as given (case preserved, like a
        // real volume); only the NameHash is computed over the up-cased
        // form (section 7.6.4).
        let name_len = name.encode_utf16().take(256).count();
        if !(1..=255).contains(&name_len) {
            return Err(VfsError::InvalidPath);
        }
        let name_entries = name_len.div_ceil(15);
        let secondary = 1 + name_entries;
        let set_bytes = (secondary + 1) * 32;
        let mut set = Self::zeroed_vec_with_reserve(set_bytes, reserve)?;
        set[0] = ET_FILE;
        set[1] = secondary as u8;
        put16(&mut set, 4, if is_dir { ATTR_DIRECTORY } else { 0x20 });
        let st = 32;
        set[st] = ET_STREAM;
        set[st + 1] = 0x01 | if no_chain { 0x02 } else { 0x00 };
        set[st + 3] = name_len as u8;
        put16(&mut set, st + 4, self.upcase_name_hash(name));
        put64(&mut set, st + 8, valid_len);
        put32(&mut set, st + 20, first);
        put64(&mut set, st + 24, data_len);
        // Name entries carry their own EntryType 0xC1 at byte 0 of each
        // 32-byte entry; the reader requires it before trusting the set.
        for k in 0..name_entries {
            set[64 + k * 32] = ET_NAME;
        }
        for (j, c) in name.encode_utf16().enumerate() {
            // Each 32-byte name entry has two header bytes and 15 code units.
            put16(&mut set, 64 + (j / 15) * 32 + 2 + (j % 15) * 2, c);
        }
        for j in name_len..(name_entries * 15) {
            put16(&mut set, 64 + (j / 15) * 32 + 2 + (j % 15) * 2, 0);
        }
        let ck = set_checksum(&set);
        put16(&mut set, 2, ck);
        Ok(set)
    }

    /// Flush the device after metadata writes.
    pub fn flush(&mut self) -> Result<(), VfsError> {
        self.dev.flush().map_err(|_| VfsError::Io)
    }

    // ------------------------------------------- mount-time repair (STORAGE-6)

    /// Mount-time repair, run by `ExFatFilesystem::open` before anything is
    /// served. Clears the two residues a power cut can leave behind, with
    /// the same device-first ordering as the write path (a refused write
    /// aborts the repair with the medium still consistent — so on a
    /// read-only device, whose writes are all refused, nothing is ever
    /// changed; a clean volume causes zero writes at all):
    ///
    /// 1. Crash-window duplicate names: an interrupted rename-replace
    ///    appended the destination's new entry set but never retired the
    ///    older one. Lookup resolves the FIRST in-use entry, so finish the
    ///    rename exactly the way it would have: within a directory, for
    ///    each up-cased name with more than one in-use entry set, retire
    ///    every earlier duplicate (in-use bit cleared, written to the
    ///    device first) and free its chain, converging the name to the
    ///    last entry — the post-rename state.
    /// 2. Leaked clusters: bitmap-used but in no live chain (a crash
    ///    between allocation and the entry append, or a partial free).
    ///    Clear the FAT cell, then the bitmap bit (same order as
    ///    `free_chain`).
    ///
    /// The repair is itself crash-safe and idempotent: a cut mid-repair
    /// leaves the same two residue shapes for the next mount, and a clean
    /// volume needs no writes, so a second mount is a no-op. Returns the
    /// number of repairs applied.
    pub fn repair(&mut self) -> Result<u64, VfsError> {
        self.repair_with_reservation_hook(|| Ok(()))
    }

    /// Mount-time repair using the normal path, admitting every heap
    /// reservation through `hook` before reserving it. Every allocation needed
    /// for tree preflight, cluster accounting, bitmap caching and duplicate
    /// entry-set rewriting completes before the first device write, so any
    /// refusal returns `VfsError::AllocationRefused` with the medium untouched
    /// and `dir_cache` cleared.
    pub fn repair_with_reservation_hook(
        &mut self,
        mut hook: impl FnMut() -> Result<(), VfsError>,
    ) -> Result<u64, VfsError> {
        let r = self.repair_inner_hook(&mut hook);
        if r.is_err() {
            // Never serve a stale dir cache after a failed repair.
            self.dir_cache.clear();
        }
        let fixed = r?;
        if fixed > 0 {
            self.dir_cache.clear();
            self.flush()?;
        }
        Ok(fixed)
    }

    fn repair_inner_hook(
        &mut self,
        hook: &mut dyn FnMut() -> Result<(), VfsError>,
    ) -> Result<u64, VfsError> {
        let mut walk = RepairWalk::default();
        // The system chains stay allocated: root, allocation bitmap, up-case.
        self.mark_chain_live_hook(self.root_cluster, false, 0, &mut walk.clusters, hook)?;
        self.mark_chain_live_hook(
            self.bitmap_first,
            false,
            self.bitmap_len,
            &mut walk.clusters,
            hook,
        )?;
        let root_raw = self.read_raw_dir_hook(self.root_cluster, false, None, hook)?;
        let mut i = 0usize;
        while i + 32 <= root_raw.len() {
            let t = root_raw[i];
            if t == ET_END {
                break;
            }
            if t & 0x80 == 0 || t == ET_VOLLABEL || t == ET_BITMAP {
                i += 32;
                continue;
            }
            if t == ET_UPCASE {
                let first = le32(&root_raw[i..i + 32], 20);
                let len = le64(&root_raw[i..i + 32], 24);
                self.mark_chain_live_hook(first, false, len, &mut walk.clusters, hook)?;
                i += 32;
                continue;
            }
            let n = root_raw[i + 1] as usize;
            let setlen = (n + 1) * 32;
            if i + setlen > root_raw.len() {
                break;
            }
            i += setlen;
        }
        // Preflight the complete tree before any repair writes. An unknown
        // directory or cycle can hide arbitrary chains; shared chains must
        // never be freed while retiring an earlier duplicate entry.
        walk.clusters.seed_system_refs();
        if !self.repair_preflight_hook(
            (self.root_cluster, false, None),
            Some(root_raw),
            0,
            &mut walk,
            hook,
        )? {
            return Ok(0);
        }
        // Reserve the bitmap cluster cache and duplicate-retirement scratch
        // buffer before the first write so the entire write + leak-sweep phase
        // performs zero heap allocations.
        self.ensure_bm_cache_hook(hook)?;
        let mut scratch = Vec::new();
        if walk.max_retire_setlen != 0 {
            hook()?;
            scratch
                .try_reserve_exact(walk.max_retire_setlen)
                .map_err(|_| VfsError::AllocationRefused)?;
            scratch.resize(walk.max_retire_setlen, 0);
        }
        let mut fixed = 0u64;
        for ret in &walk.retirements {
            let bytes = &mut scratch[..ret.setlen];
            self.read_dir_range(
                ret.dir_first,
                ret.dir_no_chain,
                ret.dir_len,
                ret.off as u64,
                bytes,
            )?;
            let n = bytes[1] as usize;
            if (n + 1) * 32 != ret.setlen {
                return Err(VfsError::Io);
            }
            for e in 0..=n {
                let deleted = bytes[e * 32] & !0x80;
                bytes[e * 32] = if deleted == ET_END {
                    ET_NAME & !0x80
                } else {
                    deleted
                };
            }
            // Device first, exactly like dir_remove_set.
            self.write_dir_range(
                ret.dir_first,
                ret.dir_no_chain,
                ret.dir_len,
                ret.off as u64,
                bytes,
            )?;
            if ret.first_cluster != 0
                && ret.first_cluster != ret.keep_first
                && self.chain_unshared(
                    ret.first_cluster,
                    ret.no_chain,
                    ret.data_len,
                    &walk.clusters,
                )?
            {
                self.free_chain(ret.first_cluster, ret.no_chain, ret.data_len)?;
            }
            fixed += 1;
        }
        // Reclaim leaked clusters: bitmap-used, in no live chain. Any failure
        // during retirement above returns early and skips this sweep so
        // clusters are never reclaimed on an incomplete or ambiguous path.
        let top = self.cluster_count + 1;
        for c in 2..=top {
            if self.bitmap_get(c)? && !walk.clusters.is_live(c) {
                self.set_fat_entry(c, 0)?;
                self.bitmap_set(c, false)?;
                self.dir_cache.remove(&c);
                fixed += 1;
            }
        }
        Ok(fixed)
    }

    // Preflight every entry, including entries later retired as duplicates,
    // before repair is allowed to modify anything or run the leak sweep.
    // Plans duplicate retirements in pre-order (parent before child, on-disk
    // order within a directory), marks surviving chains live, and releases
    // per-directory buffers before recursing.
    fn repair_preflight_hook(
        &mut self,
        dir: (u32, bool, Option<u64>),
        prefetched: Option<Vec<u8>>,
        depth: u64,
        walk: &mut RepairWalk,
        hook: &mut dyn FnMut() -> Result<(), VfsError>,
    ) -> Result<bool, VfsError> {
        let (first, no_chain, len) = dir;
        if first == 0 {
            return Ok(true);
        }
        if !self.in_heap(first) {
            return Err(VfsError::Io);
        }
        if depth > self.cluster_count as u64 + 2 || !walk.clusters.mark_visited(first, hook)? {
            return Ok(false);
        }
        let raw = match prefetched {
            Some(buf) => buf,
            None => self.read_raw_dir_hook(first, no_chain, len, hook)?,
        };
        let mut entries: Vec<RepairEntryMeta> = Vec::new();
        let mut i = 0usize;
        while i + 32 <= raw.len() {
            let t = raw[i];
            if t == ET_END {
                break;
            }
            if t & 0x80 == 0 || t == ET_VOLLABEL || t == ET_BITMAP || t == ET_UPCASE {
                i += 32;
                continue;
            }
            let n = raw[i + 1] as usize;
            let setlen = (n + 1) * 32;
            if i + setlen > raw.len() {
                break;
            }
            let bytes = &raw[i..i + setlen];
            if t == ET_FILE && set_checksum(bytes) == le16(bytes, 2) {
                let Some(meta) = parse_file_meta(bytes, i, setlen, &self.upcase) else {
                    return Ok(false);
                };
                self.add_chain_refs_hook(
                    meta.first_cluster,
                    meta.no_chain,
                    meta.data_len,
                    &mut walk.clusters,
                    hook,
                )?;
                if entries.len() == entries.capacity() {
                    hook()?;
                    entries
                        .try_reserve(1)
                        .map_err(|_| VfsError::AllocationRefused)?;
                }
                entries.push(meta);
            }
            i += setlen;
        }
        // Group earlier duplicates to the last entry of the same up-cased name
        // (the post-rename survivor) without allocating per-name buffers.
        for k in 0..entries.len() {
            let hash_k = entries[k].decoded_hash;
            for m in (k + 1..entries.len()).rev() {
                if entries[m].decoded_hash == hash_k
                    && same_decoded_upcase_name(&raw, &entries[k], &entries[m], &self.upcase)
                {
                    entries[k].retire_keep_first = Some(entries[m].first_cluster);
                    break;
                }
            }
        }
        let mut subdir_count = 0usize;
        for e in &entries {
            if let Some(keep_first) = e.retire_keep_first {
                if walk.retirements.len() == walk.retirements.capacity() {
                    hook()?;
                    walk.retirements
                        .try_reserve(1)
                        .map_err(|_| VfsError::AllocationRefused)?;
                }
                walk.retirements.push(RepairRetirement {
                    dir_first: first,
                    dir_no_chain: no_chain,
                    dir_len: len,
                    off: e.off,
                    setlen: e.setlen,
                    keep_first,
                    first_cluster: e.first_cluster,
                    no_chain: e.no_chain,
                    data_len: e.data_len,
                });
                if e.setlen > walk.max_retire_setlen {
                    walk.max_retire_setlen = e.setlen;
                }
            } else {
                self.mark_chain_live_hook(
                    e.first_cluster,
                    e.no_chain,
                    e.data_len,
                    &mut walk.clusters,
                    hook,
                )?;
                if e.is_dir && e.first_cluster != 0 {
                    subdir_count += 1;
                }
            }
        }
        let mut subdirs: Vec<(u32, bool, u64)> = Vec::new();
        if subdir_count != 0 {
            hook()?;
            subdirs
                .try_reserve_exact(subdir_count)
                .map_err(|_| VfsError::AllocationRefused)?;
            for e in &entries {
                if e.retire_keep_first.is_none() && e.is_dir && e.first_cluster != 0 {
                    subdirs.push((e.first_cluster, e.no_chain, e.data_len));
                }
            }
        }
        drop(entries);
        drop(raw);
        for (fc, nc, dl) in subdirs {
            if !self.repair_preflight_hook(
                (fc, nc, Some(dl)),
                None,
                depth + 1,
                walk,
                hook,
            )? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Validate that the allocation `first`/`no_chain`/`data_len` is well
    /// formed (in-heap, no FAT loop, no bad/broken link) without allocating.
    fn validate_chain(
        &mut self,
        first: u32,
        no_chain: bool,
        data_len: u64,
    ) -> Result<(), VfsError> {
        if first == 0 {
            return Ok(());
        }
        if no_chain {
            let n = data_len.div_ceil(self.cluster_bytes);
            if !self.in_heap(first) || first as u64 + n > self.cluster_count as u64 + 2 {
                return Err(VfsError::Io);
            }
            return Ok(());
        }
        let mut cl = first;
        let mut steps = 0u64;
        loop {
            if !self.in_heap(cl) {
                return Err(VfsError::Io);
            }
            steps += 1;
            if steps > self.cluster_count as u64 + 2 {
                return Err(VfsError::Io);
            }
            let next = self.fat_entry(cl)?;
            if next == FAT_EOC {
                break;
            }
            if next == FAT_BAD || !self.in_heap(next) {
                return Err(VfsError::Io);
            }
            cl = next;
        }
        Ok(())
    }

    /// Visit every cluster of a validated allocation `first`/`no_chain`/`data_len`.
    /// Validates first so a corrupt chain fails with `Io` before admitting any
    /// heap growth on bogus cluster numbers. A valid FAT chain is loop-free,
    /// so every cluster in the chain is visited exactly once.
    fn visit_chain_clusters(
        &mut self,
        first: u32,
        no_chain: bool,
        data_len: u64,
        mut visit: impl FnMut(u32) -> Result<(), VfsError>,
    ) -> Result<(), VfsError> {
        if first == 0 {
            return Ok(());
        }
        self.validate_chain(first, no_chain, data_len)?;
        if no_chain {
            let n = data_len.div_ceil(self.cluster_bytes) as u32;
            for c in first..first + n {
                visit(c)?;
            }
            return Ok(());
        }
        let mut cl = first;
        let mut steps = 0u64;
        loop {
            visit(cl)?;
            steps += 1;
            if steps > self.cluster_count as u64 + 2 {
                return Err(VfsError::Io);
            }
            let next = self.fat_entry(cl)?;
            if next == FAT_EOC {
                break;
            }
            if next == FAT_BAD || !self.in_heap(next) {
                return Err(VfsError::Io);
            }
            cl = next;
        }
        Ok(())
    }

    fn mark_chain_live_hook(
        &mut self,
        first: u32,
        no_chain: bool,
        data_len: u64,
        clusters: &mut RepairClusters,
        hook: &mut dyn FnMut() -> Result<(), VfsError>,
    ) -> Result<(), VfsError> {
        self.visit_chain_clusters(first, no_chain, data_len, |c| clusters.mark_live(c, hook))
    }

    fn add_chain_refs_hook(
        &mut self,
        first: u32,
        no_chain: bool,
        data_len: u64,
        clusters: &mut RepairClusters,
        hook: &mut dyn FnMut() -> Result<(), VfsError>,
    ) -> Result<(), VfsError> {
        self.visit_chain_clusters(first, no_chain, data_len, |c| clusters.add_ref(c, hook))
    }

    fn chain_unshared(
        &mut self,
        first: u32,
        no_chain: bool,
        data_len: u64,
        clusters: &RepairClusters,
    ) -> Result<bool, VfsError> {
        let mut unshared = true;
        self.visit_chain_clusters(first, no_chain, data_len, |c| {
            if !clusters.is_unshared(c) {
                unshared = false;
            }
            Ok(())
        })?;
        Ok(unshared)
    }

    // ------------------------------------------------------------ directory

    /// Entries of one directory (file entry sets only; the root's bitmap /
    /// up-case / label entries are not files and are skipped here).
    pub fn list_dir(
        &mut self,
        first: u32,
        no_chain: bool,
        data_len: Option<u64>,
    ) -> Result<Vec<FileInfo>, VfsError> {
        self.list_dir_with_reservation_hook(first, no_chain, data_len, || Ok(()))
    }

    /// The hook permits deterministic refusal at the actual reservation sites.
    pub fn list_dir_with_reservation_hook(
        &mut self, first: u32, no_chain: bool, data_len: Option<u64>,
        mut hook: impl FnMut() -> Result<(), VfsError>,
    ) -> Result<Vec<FileInfo>, VfsError> {
        if let Some(dc) = self.dir_cache.get(&first) {
            if first != 0 && !no_chain { return clone_dir_entries(dc, &mut hook); }
        }
        if let Some(dc) = self.dir_cache_prepare(first, no_chain, data_len, &mut hook)? {
            let out = clone_dir_entries(&dc, &mut hook)?;
            if self.dir_cache.0.len() == self.dir_cache.0.capacity() { hook()?; }
            self.dir_cache.reserve_one()?;
            self.dir_cache.insert_reserved(first, dc);
            return Ok(out);
        }
        let raw = self.read_raw_dir(first, no_chain, data_len)?;
        let mut out = Vec::new();
        for set in parse_entry_sets_hook(&raw, &mut hook)? {
            if let Some(info) = interpret_file_set_hook(&set, &self.upcase, &mut hook)? {
                if out.len() == out.capacity() { hook()?; }
                out.try_reserve(1).map_err(|_| VfsError::AllocationRefused)?;
                out.push(info);
            }
        }
        Ok(out)
    }

    /// Look up `name` (UTF-8) in the directory at `first`, comparing up-cased
    /// UTF-16 names per the spec's uniqueness rule. Cached directories answer
    /// from the in-memory parse (no device I/O at all).
    pub fn lookup(
        &mut self,
        first: u32,
        no_chain: bool,
        data_len: Option<u64>,
        name: &str,
    ) -> Result<Option<FileInfo>, VfsError> {
        self.lookup_with_reserve(first, no_chain, data_len, name, Self::reserve_string)
    }

    /// Same as [`Self::lookup`], using `reserve_name` for the matched
    /// `FileInfo`'s owned name. On success `reserve_name` must leave the
    /// buffer empty and provide `capacity >= additional`, matching
    /// `String::try_reserve_exact`. Misses return `Ok(None)` without calling
    /// `reserve_name`; refusal returns `AllocationRefused` without leaving a
    /// newly loaded cache entry behind.
    pub fn lookup_with_reserve(
        &mut self,
        first: u32,
        no_chain: bool,
        data_len: Option<u64>,
        name: &str,
        reserve_name: impl FnOnce(&mut String, usize) -> Result<(), VfsError>,
    ) -> Result<Option<FileInfo>, VfsError> {
        let want_hash = self.upcase_name_hash(name);
        if first != 0 && !no_chain {
            let was_cached = self.dir_cache.contains_key(&first);
            self.dir_cache_load(first, false, data_len)?;
            if let Some(dc) = self.dir_cache.get(&first) {
                let upcase = &self.upcase;
                if let Some(e) = dc.entries.iter().find(|e| {
                    e.in_use
                        && e.info.is_some()
                        && e.hash == want_hash
                        && Self::upcase_eq_slice(upcase, name, &e.up)
                }) {
                    let info_res = Self::clone_file_info_with_reserve(
                        e.info.as_ref().expect("checked in the find above"),
                        reserve_name,
                    );
                    return match info_res {
                        Ok(info) => Ok(Some(info)),
                        Err(err) => {
                            if !was_cached {
                                self.dir_cache.remove(&first);
                            }
                            Err(err)
                        }
                    };
                }
                return Ok(None);
            }
        }
        let raw = self.read_raw_dir(first, no_chain, data_len)?;
        if let Some((off, setlen)) = self.find_matching_set_in_raw(&raw, name) {
            return Ok(Some(Self::decode_matched_file_set(
                &raw[off..off + setlen],
                &self.upcase,
                reserve_name,
            )?));
        }
        Ok(None)
    }

    // -------------------------------------------------------------- up-case

    /// Stream-compute the exFAT NameHash (spec Figure 4) of `s` under this
    /// volume's up-case table without heap allocation.
    pub fn upcase_name_hash(&self, s: &str) -> u16 {
        let mut h = 0u16;
        for c in s.encode_utf16() {
            h = Self::name_hash_step(h, Self::upcase_code_unit(&self.upcase, c));
        }
        h
    }

    /// Compare `a` and `b` for equality under this volume's up-case table
    /// without heap allocation.
    pub fn upcase_eq(&self, a: &str, b: &str) -> bool {
        a.encode_utf16()
            .map(|c| Self::upcase_code_unit(&self.upcase, c))
            .eq(b
                .encode_utf16()
                .map(|c| Self::upcase_code_unit(&self.upcase, c)))
    }

    /// Fallible equivalent of [`Self::upcase_name`], reserving the exact
    /// UTF-16 length before filling.
    pub fn try_upcase_name(&self, s: &str) -> Result<Vec<u16>, VfsError> {
        self.try_upcase_name_with_reserve(s, |out, additional| {
            out.try_reserve_exact(additional)
                .map_err(|_| VfsError::AllocationRefused)
        })
    }

    /// Same as [`Self::try_upcase_name`], using `reserve` for the output
    /// buffer. On success `reserve` must leave the buffer empty and provide
    /// `capacity >= additional`, matching `Vec::try_reserve_exact`.
    pub fn try_upcase_name_with_reserve(
        &self,
        s: &str,
        reserve: impl FnOnce(&mut Vec<u16>, usize) -> Result<(), VfsError>,
    ) -> Result<Vec<u16>, VfsError> {
        let len = s.encode_utf16().count();
        let mut out = Vec::new();
        if len != 0 {
            reserve(&mut out, len)?;
            if !out.is_empty() || out.capacity() < len {
                return Err(VfsError::AllocationRefused);
            }
            for c in s.encode_utf16() {
                out.push(Self::upcase_code_unit(&self.upcase, c));
            }
        }
        Ok(out)
    }

    fn reserve_vec_u8(buf: &mut Vec<u8>, additional: usize) -> Result<(), VfsError> {
        buf.try_reserve_exact(additional)
            .map_err(|_| VfsError::AllocationRefused)
    }

    fn reserve_string(buf: &mut String, additional: usize) -> Result<(), VfsError> {
        buf.try_reserve_exact(additional)
            .map_err(|_| VfsError::AllocationRefused)
    }

    fn zeroed_vec_with_reserve(
        bytes: usize,
        reserve: impl FnOnce(&mut Vec<u8>, usize) -> Result<(), VfsError>,
    ) -> Result<Vec<u8>, VfsError> {
        let mut out = Vec::new();
        if bytes != 0 {
            reserve(&mut out, bytes)?;
            if !out.is_empty() || out.capacity() < bytes {
                return Err(VfsError::AllocationRefused);
            }
            out.resize(bytes, 0);
        }
        Ok(out)
    }

    fn copy_slice_with_reserve(
        src: &[u8],
        reserve: impl FnOnce(&mut Vec<u8>, usize) -> Result<(), VfsError>,
    ) -> Result<Vec<u8>, VfsError> {
        let mut out = Vec::new();
        if !src.is_empty() {
            reserve(&mut out, src.len())?;
            if !out.is_empty() || out.capacity() < src.len() {
                return Err(VfsError::AllocationRefused);
            }
            out.extend_from_slice(src);
        }
        Ok(out)
    }

    fn upcase_code_unit(upcase: &[u16], c: u16) -> u16 {
        upcase.get(c as usize).copied().unwrap_or(c)
    }

    fn name_hash_step(mut h: u16, up_unit: u16) -> u16 {
        for b in up_unit.to_le_bytes() {
            h = ((h & 1 != 0) as u16)
                .wrapping_mul(0x8000)
                .wrapping_add(h >> 1)
                .wrapping_add(b as u16);
        }
        h
    }

    fn upcase_eq_slice(upcase: &[u16], s: &str, up: &[u16]) -> bool {
        s.encode_utf16()
            .map(|c| Self::upcase_code_unit(upcase, c))
            .eq(up.iter().copied())
    }

    fn clone_file_info_with_reserve(
        info: &FileInfo,
        reserve_name: impl FnOnce(&mut String, usize) -> Result<(), VfsError>,
    ) -> Result<FileInfo, VfsError> {
        let mut name = String::new();
        let len = info.name.len();
        if len != 0 {
            reserve_name(&mut name, len)?;
            if !name.is_empty() || name.capacity() < len {
                return Err(VfsError::AllocationRefused);
            }
            name.push_str(&info.name);
        }
        Ok(FileInfo {
            name,
            is_dir: info.is_dir,
            first_cluster: info.first_cluster,
            data_len: info.data_len,
            valid_len: info.valid_len,
            no_chain: info.no_chain,
        })
    }

    fn decode_matched_file_set(
        set: &[u8],
        upcase: &[u16],
        reserve_name: impl FnOnce(&mut String, usize) -> Result<(), VfsError>,
    ) -> Result<FileInfo, VfsError> {
        let stream = &set[32..64];
        let no_chain = stream[1] & 0x02 != 0;
        let name_len = stream[3] as usize;
        let valid_len = le64(stream, 8);
        let first = le32(stream, 20);
        let data_len = le64(stream, 24);
        let is_dir = le16(set, 4) & ATTR_DIRECTORY != 0;

        let legacy = filename_legacy_layout(set, name_len, upcase).ok_or(VfsError::Io)?;
        let utf8_len: usize = core::char::decode_utf16(
            (0..name_len).map(|j| le16(set, filename_unit_offset(legacy, j))),
        )
        .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER).len_utf8())
        .sum();
        let mut name = String::new();
        if utf8_len != 0 {
            reserve_name(&mut name, utf8_len)?;
            if !name.is_empty() || name.capacity() < utf8_len {
                return Err(VfsError::AllocationRefused);
            }
            for r in core::char::decode_utf16(
                (0..name_len).map(|j| le16(set, filename_unit_offset(legacy, j))),
            ) {
                name.push(r.unwrap_or(char::REPLACEMENT_CHARACTER));
            }
        }
        Ok(FileInfo {
            name,
            is_dir,
            first_cluster: first,
            data_len,
            valid_len,
            no_chain,
        })
    }

    pub fn upcase_name(&self, s: &str) -> Vec<u16> {
        s.encode_utf16()
            .map(|c| self.upcase.get(c as usize).copied().unwrap_or(c))
            .collect()
    }
}

// Clone cached results without an infallible String or Vec allocation.
fn clone_dir_entries(dc: &DirCache, hook: &mut dyn FnMut() -> Result<(), VfsError>) -> Result<Vec<FileInfo>, VfsError> {
    let mut out = Vec::new();
    for info in dc.entries.iter().filter(|e| e.in_use).filter_map(|e| e.info.as_ref()) {
        let mut name = String::new();
        hook()?;
        name.try_reserve_exact(info.name.len()).map_err(|_| VfsError::AllocationRefused)?;
        name.push_str(&info.name);
        if out.len() == out.capacity() { hook()?; }
        out.try_reserve(1).map_err(|_| VfsError::AllocationRefused)?;
        out.push(FileInfo { name, is_dir: info.is_dir, first_cluster: info.first_cluster,
            data_len: info.data_len, valid_len: info.valid_len, no_chain: info.no_chain });
    }
    Ok(out)
}

/// One raw directory entry set: the primary entry type plus the full bytes
/// of the set (checksum already verified by the parser).
#[derive(Debug, Clone)]
pub struct RawSet {
    pub etype: u8,
    pub bytes: Vec<u8>,
}

/// Split a raw directory buffer into entry sets, verifying each set's
/// checksum (section 6.3.3). Sets with a bad checksum, truncated sets, and
/// end-of-directory are handled per the spec; unrecognized in-use primaries
/// are returned as-is so the caller can decide (mount needs 0x81/0x82 even
/// though they are not files).
pub fn parse_entry_sets(raw: &[u8]) -> Result<Vec<RawSet>, VfsError> {
    parse_entry_sets_hook(raw, &mut || Ok(()))
}
fn parse_entry_sets_hook(raw: &[u8], hook: &mut dyn FnMut() -> Result<(), VfsError>) -> Result<Vec<RawSet>, VfsError> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + 32 <= raw.len() {
        let t = raw[i];
        if t == ET_END {
            break;
        }
        if t & 0x80 == 0 {
            // Unused-directory-entry marker: skip one entry.
            i += 32;
            continue;
        }
        if t == ET_VOLLABEL || t == ET_BITMAP || t == ET_UPCASE {
            // Single-entry primaries: the volume label redefines byte 1 as
            // the label length; the allocation bitmap and up-case table
            // redefine bytes 1..20 (BitmapFlags / TableChecksum + reserved),
            // so there is no SecondaryCount/SetChecksum to verify — the set
            // is always exactly one entry.
            let mut bytes = Vec::new();
            hook()?;
            bytes.try_reserve_exact(32).map_err(|_| VfsError::AllocationRefused)?;
            bytes.extend_from_slice(&raw[i..i + 32]);
            if out.len() == out.capacity() { hook()?; }
            out.try_reserve(1).map_err(|_| VfsError::AllocationRefused)?;
            out.push(RawSet { etype: t, bytes });
            i += 32;
            continue;
        }
        let n = raw[i + 1] as usize; // SecondaryCount
        let setlen = (n + 1) * 32;
        if i + setlen > raw.len() {
            break; // truncated set at the end of the buffer
        }
        let set = &raw[i..i + setlen];
        if set_checksum(set) == le16(set, 2) {
            let mut bytes = Vec::new();
            hook()?;
            bytes.try_reserve_exact(set.len()).map_err(|_| VfsError::AllocationRefused)?;
            bytes.extend_from_slice(set);
            if out.len() == out.capacity() { hook()?; }
            out.try_reserve(1).map_err(|_| VfsError::AllocationRefused)?;
            out.push(RawSet { etype: t, bytes });
        }
        // A checksum mismatch renders the set unrecognized: skip its entries.
        i += setlen;
    }
    Ok(out)
}

// A layout is admissible only when its checksum, entry types and name hash
// agree. Fully valid standard names take precedence when both forms validate.
fn filename_legacy_layout(set: &[u8], name_len: usize, upcase: &[u16]) -> Option<bool> {
    if name_len == 0 || name_len > 255 || set.len() < 96 || set[64] != ET_NAME
        || set_checksum(set) != le16(set, 2)
    {
        return None;
    }
    let entries = name_len.div_ceil(15);
    if 64 + entries * 32 > set.len() { return None; }
    let matches_hash = |legacy| {
        let mut hash = 0u16;
        for index in 0..name_len {
            let unit = le16(set, filename_unit_offset(legacy, index));
            hash = ExFatVol::name_hash_step(hash, ExFatVol::upcase_code_unit(upcase, unit));
        }
        hash == le16(set, 36)
    };
    if (0..entries).all(|k| set[64 + k * 32] == ET_NAME && set[65 + k * 32] == 0) && matches_hash(false) {
        return Some(false);
    }
    // The old contiguous writer never overwrote the first flags byte.
    // Later would-be headers can contain legacy name units or padding.
    if entries > 1 && set[65] == 0 && 66 + name_len * 2 <= set.len() && matches_hash(true) {
        return Some(true);
    }
    None
}

fn filename_unit_offset(legacy: bool, index: usize) -> usize {
    if legacy { 66 + index * 2 } else { 64 + (index / 15) * 32 + 2 + (index % 15) * 2 }
}

// Rewriting a legacy entry migrates its name without heap allocation. The
// surrounding stream update recomputes the checksum before writing the set.
fn migrate_legacy_filename(set: &mut [u8], upcase: &[u16]) -> Result<(), VfsError> {
    let len = set.get(35).copied().ok_or(VfsError::Io)? as usize;
    if !filename_legacy_layout(set, len, upcase).ok_or(VfsError::Io)? { return Ok(()); }
    let mut units = [0u16; 255];
    for (index, unit) in units[..len].iter_mut().enumerate() {
        *unit = le16(set, filename_unit_offset(true, index));
    }
    let entries = len.div_ceil(15);
    set[64..64 + entries * 32].fill(0);
    for index in 0..entries { set[64 + index * 32] = ET_NAME; }
    for (index, unit) in units[..len].iter().copied().enumerate() {
        put16(set, filename_unit_offset(false, index), unit);
    }
    Ok(())
}

/// Stream-decode a file entry set's UTF-16 name (replacing unpaired surrogates
/// with `U+FFFD` to match `interpret_file_set_hook` + `upcase_name`) and yield
/// its up-cased UTF-16 code units without heap allocation.
fn decoded_upcase_units<'a>(
    set: &'a [u8],
    name_len: usize,
    legacy: bool,
    upcase: &'a [u16],
) -> impl Iterator<Item = u16> + 'a {
    let mut pending: Option<u16> = None;
    let mut chars = core::char::decode_utf16(
        (0..name_len).map(move |j| le16(set, filename_unit_offset(legacy, j))),
    );
    core::iter::from_fn(move || {
        if let Some(u) = pending.take() {
            return Some(ExFatVol::upcase_code_unit(upcase, u));
        }
        let ch = chars.next()?.unwrap_or(core::char::REPLACEMENT_CHARACTER);
        let mut buf = [0u16; 2];
        let encoded = ch.encode_utf16(&mut buf);
        if encoded.len() == 2 {
            pending = Some(encoded[1]);
        }
        Some(ExFatVol::upcase_code_unit(upcase, encoded[0]))
    })
}

fn same_decoded_upcase_name(
    raw: &[u8],
    a: &RepairEntryMeta,
    b: &RepairEntryMeta,
    upcase: &[u16],
) -> bool {
    decoded_upcase_units(
        &raw[a.off..a.off + a.setlen],
        a.name_len as usize,
        a.legacy,
        upcase,
    )
    .eq(decoded_upcase_units(
        &raw[b.off..b.off + b.setlen],
        b.name_len as usize,
        b.legacy,
        upcase,
    ))
}

/// Zero-allocation file entry-set validator for mount-time repair preflight.
/// Accepts the exact same sets as [`interpret_file_set_hook`] (including
/// legacy long-name layouts via [`filename_legacy_layout`]).
fn parse_file_meta(
    set: &[u8],
    off: usize,
    setlen: usize,
    upcase: &[u16],
) -> Option<RepairEntryMeta> {
    if set.len() < 96 || set[0] != ET_FILE {
        return None;
    }
    let n = set[1] as usize;
    if n < 2 || set[32] != ET_STREAM {
        return None;
    }
    let stream = &set[32..64];
    let no_chain = stream[1] & 0x02 != 0;
    let name_len = stream[3] as usize;
    let first_cluster = le32(stream, 20);
    let data_len = le64(stream, 24);
    if set[64] != ET_NAME || name_len == 0 || name_len > 255 {
        return None;
    }
    let avail_chars = n.saturating_sub(1) * 15;
    if name_len > avail_chars {
        return None;
    }
    let legacy = filename_legacy_layout(set, name_len, upcase)?;
    let is_dir = le16(set, 4) & ATTR_DIRECTORY != 0;
    if first_cluster == 0 && data_len != 0 {
        return None;
    }
    let mut decoded_hash = 0u16;
    for unit in decoded_upcase_units(set, name_len, legacy, upcase) {
        decoded_hash = ExFatVol::name_hash_step(decoded_hash, unit);
    }
    Some(RepairEntryMeta {
        off,
        setlen,
        name_len: name_len as u8,
        legacy,
        decoded_hash,
        is_dir,
        first_cluster,
        data_len,
        no_chain,
        retire_keep_first: None,
    })
}

/// Interpret a file entry set (0x85 + 0xC0 + >=1 x 0xC1) into a FileInfo.
/// Returns None for anything else (or a malformed set).
fn interpret_file_set_hook(set: &RawSet, upcase: &[u16], hook: &mut dyn FnMut() -> Result<(), VfsError>) -> Result<Option<FileInfo>, VfsError> {
    if set.etype != ET_FILE || set.bytes.len() < 96 {
        return Ok(None);
    }
    let n = set.bytes[1] as usize;
    if n < 2 || set.bytes[32] != ET_STREAM {
        return Ok(None);
    }
    let stream = &set.bytes[32..64];
    let no_chain = stream[1] & 0x02 != 0;
    let name_len = stream[3] as usize;
    let valid_len = le64(stream, 8);
    let first = le32(stream, 20);
    let data_len = le64(stream, 24);
    if set.bytes[64] != ET_NAME || name_len == 0 || name_len > 255 {
        return Ok(None);
    }
    let avail_chars = n.saturating_sub(1) * 15;
    if name_len > avail_chars { return Ok(None); }
    let Some(legacy) = filename_legacy_layout(&set.bytes, name_len, upcase) else { return Ok(None) };
    let mut chars = Vec::new();
    hook()?;
    chars.try_reserve_exact(name_len).map_err(|_| VfsError::AllocationRefused)?;
    for j in 0..name_len {
        // Name entries: EntryType @0, GeneralSecondaryFlags @1, FileName @2.
        let o = filename_unit_offset(legacy, j);
        if o + 2 > set.bytes.len() {
            return Ok(None);
        }
        chars.push(le16(&set.bytes, o));
    }
    // NameHash is a quick mismatch detector; the up-cased comparison is the
    // authority. Verify the stored hash matches the name we decoded before
    // trusting the set (section 7.6.4).
    let mut hash_bytes = Vec::new();
    hook()?;
    hash_bytes.try_reserve_exact(chars.len() * 2).map_err(|_| VfsError::AllocationRefused)?;
    for &c in &chars {
        hash_bytes.extend_from_slice(&upcase.get(c as usize).copied().unwrap_or(c).to_le_bytes());
    }
    if name_hash(&hash_bytes) != le16(stream, 4) {
        return Ok(None);
    }
    let is_dir = le16(&set.bytes, 4) & ATTR_DIRECTORY != 0;
    if first == 0 && data_len != 0 {
        return Ok(None);
    }
    let mut name = String::new();
    hook()?;
    name.try_reserve_exact(chars.len() * 3).map_err(|_| VfsError::AllocationRefused)?;
    for decoded in core::char::decode_utf16(chars) {
        name.push(decoded.unwrap_or(core::char::REPLACEMENT_CHARACTER));
    }
    Ok(Some(FileInfo {
        name,
        is_dir,
        first_cluster: first,
        data_len,
        valid_len,
        no_chain,
    }))
}

/// Decompress an up-case table (section 7.2.5) into the 65536-entry map.
/// 0xFFFF followed by a u16 count skips that many identity-mapped chars.
fn decompress_upcase(
    table: &[u8],
    hook: &mut dyn FnMut() -> Result<(), VfsError>,
) -> Result<Vec<u16>, VfsError> {
    let mut t = Vec::new();
    hook()?;
    t.try_reserve_exact(65536).map_err(|_| VfsError::AllocationRefused)?;
    t.extend((0..65536u32).map(|i| i as u16));
    let mut cp = 0usize;
    let mut i = 0usize;
    while i + 2 <= table.len() && cp < 65536 {
        let e = le16(table, i);
        if e == 0xFFFF {
            if i + 4 > table.len() {
                break;
            }
            cp += le16(table, i + 2) as usize;
            i += 4;
        } else {
            t[cp] = e;
            cp += 1;
            i += 2;
        }
    }
    Ok(t)
}



#[cfg(test)]
mod tests {
    //! Host unit tests that need the private `dir_cache` — the STORAGE-3
    //! residual review asked for a test of the partial-free path (Dwight,
    //! conv-f67642: "the partial-free eviction has no host test").

    use super::*;
    use crate::format::{format, layout};
    use aios_storage_block::{BlockError, BlockInfo, MemoryBlock, SyncError};
    use aios_vfs::{FileSystem, Path};
    use std::sync::{Arc, Mutex};

    /// A device that refuses writes to the allocation-bitmap cluster's
    /// sectors only, simulating the partial free: `set_fat_entry`'s FAT write
    /// lands, the `bitmap_set` write is refused.
    #[derive(Clone)]
    struct BitmapGate {
        inner: Arc<Mutex<MemoryBlock>>,
        bitmap_first_lba: u64,
        bitmap_sectors: u64,
        fail: Arc<Mutex<bool>>,
    }

    impl BitmapGate {
        fn new(dev: MemoryBlock, l: &crate::format::Layout) -> Self {
            BitmapGate {
                inner: Arc::new(Mutex::new(dev)),
                bitmap_first_lba: l.cluster_lba(l.bitmap_cluster),
                bitmap_sectors: l.spc,
                fail: Arc::new(Mutex::new(false)),
            }
        }
        fn fail_bitmap(&self, v: bool) {
            *self.fail.lock().unwrap() = v;
        }
    }

    impl BlockDevice for BitmapGate {
        fn info(&self) -> BlockInfo {
            self.inner.lock().unwrap().info()
        }
        fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), BlockError> {
            self.inner.lock().unwrap().read_sector(lba, out)
        }
        fn write_sector(&mut self, lba: u64, data: &[u8]) -> Result<(), BlockError> {
            if *self.fail.lock().unwrap()
                && lba >= self.bitmap_first_lba
                && lba < self.bitmap_first_lba + self.bitmap_sectors
            {
                return Err(BlockError::WriteError);
            }
            self.inner.lock().unwrap().write_sector(lba, data)
        }
        fn flush(&mut self) -> Result<(), SyncError> {
            self.inner.lock().unwrap().flush()
        }
    }

    #[test]
    fn partial_free_evicts_the_dir_cache_entry() {
        let l = layout(9, 3, 256);
        let g = BitmapGate::new(format(9, 3, 256, 0x1234_5678), &l);
        // A subdirectory, created through the fs layer on the same medium.
        {
            let mut fs = crate::ExFatFilesystem::open(Box::new(g.clone())).unwrap();
            fs.create_dir(&Path::parse("/D").unwrap()).unwrap();
        }
        let mut vol = ExFatVol::open(Box::new(g.clone())).unwrap();
        let root = vol.root_cluster();
        let info = vol
            .lookup(root, false, None, "D")
            .unwrap()
            .expect("subdir exists");
        let (first, dlen) = (info.first_cluster, info.data_len);
        // Prime the cache for that directory.
        vol.list_dir(first, false, Some(dlen)).unwrap();
        assert!(
            vol.dir_cache.contains_key(&first),
            "list_dir primes the subdir cache"
        );

        // Partial free: the FAT write lands, the bitmap write is refused.
        g.fail_bitmap(true);
        let err = vol
            .free_chain(first, false, dlen)
            .expect_err("a refused bitmap write must fail the free");
        assert!(matches!(err, VfsError::Io), "got {err:?}");
        assert_eq!(
            vol.fat_entry(first).unwrap(),
            0,
            "the FAT cell was cleared (the partial state)"
        );
        assert!(
            !vol.dir_cache.contains_key(&first),
            "a partial free must evict the dir cache entry, never serve it stale"
        );
    }
}
