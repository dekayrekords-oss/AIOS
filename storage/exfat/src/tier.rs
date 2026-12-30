//! STORAGE-2: the MemFs runtime tier over an exFAT volume.
//!
//! [`TieredFs`] wraps a concrete [`ExFatFilesystem`] (the disk volume) with
//! an in-RAM store and implements the same `aios_vfs::FileSystem` trait, so
//! the kernel mounts it at `/data` exactly where the raw volume used to sit.
//!
//! - **Hot files / load on first use**: the first `open` of a file whose
//!   size fits `hot_max` slurps it whole from exFAT into RAM (one pass) and
//!   stamps an LRU tick; every open/read refreshes the tick. Model weights
//!   and small config files are hot by nature of being read.
//! - **Reads** are served from the RAM copy — a warm read issues zero
//!   backing device reads.
//! - **Writes** modify the RAM copy first. Until publication, a dirty
//!   entry is volatile. Close, cache flush, eviction under pressure and
//!   some renames may publish it. An eviction error after a write may
//!   leave the modified bytes and advanced cursor in RAM over budget.
//!   A successful RAM write alone is never a durability acknowledgement.
//! - **Write-back** writes the
//!   whole RAM image to a sibling `.tier-tmp-*` name and then
//!   `rename`s it over the target — exFAT's STORAGE-4/7 atomic
//!   rename-replace, so a power cut leaves the target old-or-new on disk
//!   (`open(TRUNCATE)` is deliberately not used: it frees the old chain at
//!   open time, before any new data has landed).
//! - **RAM budget / eviction**: `budget` bytes total (derived at mount from
//!   free physical memory, not hardcoded); inserting beyond it evicts LRU
//!   entries first, writing back dirty ones before they are dropped. A file
//!   larger than `hot_max` (defaults to the whole budget — model weights are
//!   the main thing this tier exists for) is never cached and gets a
//!   passthrough disk handle.
//!
//! Read-only volumes keep their refusal semantics without probing the
//! medium: mutating opens (`CREATE` of an absent path, `TRUNCATE`) check the
//! volume's own read-only flag (`ExFatFilesystem::is_writable`, taken from
//! the block device at mount) and refuse up front with `ReadOnly`.
//!
//! # Durability contract
//!
//! This tier is a page cache, not a journal: **unclosed writes and RAM-only
//! new files are lost on a power cut** — exactly as with a page cache. What
//! IS guaranteed is that a *completed* write-back (close returned Ok) is on
//! disk old-or-new: write-back writes the whole RAM image to a sibling
//! `.tier-tmp-*` name and closes it, then rename-replaces it over the
//! target, so a cut anywhere leaves the target either fully old or fully
//! new (a cut before the rename additionally leaves the temp name, whose
//! clusters are all referenced, so nothing leaks). `open(TRUNCATE)` is
//! never used on the write-back path: it publishes length 0 / frees the old
//! chain at open time, so a cut right after it would leave an empty file —
//! not old-or-new.
//!
//! Loading is whole-file and blocking: the first `open` of a file reads its
//! full image from exFAT in one pass (a large model pays its full read once,
//! then every later read is RAM); nothing is streamed lazily.

use core::borrow::Borrow;
use alloc::string::String;
use alloc::vec::Vec;

use aios_vfs::{DirEntry, FileSystem, FileType, Handle, OpenFlags, Path, SeekFrom, Stat, VfsError};

use crate::ExFatFilesystem;

/// Sorted entries retain BTreeMap's key order without allocating nodes.
/// Each new entry is admitted before any cache or backing-file mutation.
struct EntryTable<K, V> {
    entries: Vec<(K, V)>,
}

impl<K: Ord, V> EntryTable<K, V> {
    fn new() -> Self { Self { entries: Vec::new() } }
    fn len(&self) -> usize { self.entries.len() }
    fn is_empty(&self) -> bool { self.entries.is_empty() }
    fn position<Q: Ord + ?Sized>(&self, key: &Q) -> Result<usize, usize>
    where K: Borrow<Q> {
        self.entries.binary_search_by(|(stored, _)| stored.borrow().cmp(key))
    }
    fn get<Q: Ord + ?Sized>(&self, key: &Q) -> Option<&V>
    where K: Borrow<Q> {
        self.position(key).ok().map(|i| &self.entries[i].1)
    }
    fn get_mut<Q: Ord + ?Sized>(&mut self, key: &Q) -> Option<&mut V>
    where K: Borrow<Q> {
        let i = self.position(key).ok()?;
        Some(&mut self.entries[i].1)
    }
    fn contains_key<Q: Ord + ?Sized>(&self, key: &Q) -> bool
    where K: Borrow<Q> { self.position(key).is_ok() }
    fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.entries.iter().map(|(key, value)| (key, value))
    }
    fn keys(&self) -> impl Iterator<Item = &K> {
        self.entries.iter().map(|(key, _)| key)
    }
    fn values_mut(&mut self) -> impl Iterator<Item = &mut V> {
        self.entries.iter_mut().map(|(_, value)| value)
    }
    fn remove<Q: Ord + ?Sized>(&mut self, key: &Q) -> Option<V>
    where K: Borrow<Q> {
        self.position(key).ok().map(|i| self.entries.remove(i).1)
    }
    fn clear(&mut self) { self.entries.clear(); }
    fn retain(&mut self, mut keep: impl FnMut(&K, &mut V) -> bool) {
        self.entries.retain_mut(|(key, value)| keep(key, value));
    }
    fn reserve_new(
        &mut self,
        kind: &'static str,
        reserve: &mut impl FnMut(&'static str, &mut dyn FnMut() -> Result<(), ()>) -> Result<(), ()>,
    ) -> Result<(), VfsError> {
        if self.entries.len() == self.entries.capacity() {
            let result = {
                let mut allocate = || self.entries.try_reserve(1).map_err(|_| ());
                reserve(kind, &mut allocate)
            };
            if result.is_err() || self.entries.len() == self.entries.capacity() {
                return Err(VfsError::AllocationRefused);
            }
        }
        Ok(())
    }
    // Callers either reserved a new slot before publication, or just removed
    // the old key (rename). Neither insertion nor replacement grows storage.
    fn insert_reserved(&mut self, key: K, value: V) -> Option<V> {
        match self.position(&key) {
            Ok(i) => Some(core::mem::replace(&mut self.entries[i].1, value)),
            Err(i) => {
                debug_assert!(self.entries.len() < self.entries.capacity());
                self.entries.insert(i, (key, value));
                None
            }
        }
    }
}

/// One cached file: the RAM image plus its dirty (not yet written back) and
/// LRU state.
struct RamFile {
    data: Vec<u8>,
    dirty: bool,
    tick: u64,
}

/// A tier handle is either a RAM-backed cursor or a passthrough disk handle
/// (for files too big to cache).
enum TierHandle {
    Ram { key: String, pos: u64 },
    Disk { h: Handle, pos: u64 },
}

/// The tiered filesystem: RAM cache in front of the exFAT volume.
pub struct TieredFs {
    disk: ExFatFilesystem,
    ram: EntryTable<String, RamFile>,
    handles: EntryTable<u64, TierHandle>,
    next_handle: u64,
    budget: usize,
    hot_max: usize,
    used: usize,
    tick: u64,
    tmp_counter: u64,
}

fn key_of(path: &Path) -> &str {
    path.as_display()
}

// Reserve before mutating even an existing key: rename can then retarget
// every handle without allocating after the on-disk namespace changes.
fn reserve_key_capacity(
    key: &mut String,
    required: usize,
    reserve: &mut impl FnMut(&mut String, usize) -> Result<(), ()>,
) -> Result<(), VfsError> {
    if key.capacity() < required {
        let additional = required.saturating_sub(key.len());
        if reserve(key, additional).is_err() || key.capacity() < required {
            return Err(VfsError::AllocationRefused);
        }
    }
    Ok(())
}

fn owned_key(
    text: &str,
    reserve: &mut impl FnMut(&mut String, usize) -> Result<(), ()>,
) -> Result<String, VfsError> {
    let mut key = String::new();
    reserve_key_capacity(&mut key, text.len(), reserve)?;
    key.push_str(text);
    Ok(key)
}

fn reserve_key(key: &mut String, additional: usize) -> Result<(), ()> {
    key.try_reserve_exact(additional).map_err(|_| ())
}

// Keep the old invalid-key treatment, but never hide a path storage refusal
// as an absent cache entry (or as a child of the root directory).
fn cached_parent_matches(parsed: Result<Path, VfsError>, dir_key: &str) -> Result<bool, VfsError> {
    match parsed {
        Ok(path) => Ok(key_of(&path).rsplit_once('/').map(|(parent, _)| parent)
            .unwrap_or("") == dir_key),
        Err(VfsError::AllocationRefused) => Err(VfsError::AllocationRefused),
        Err(_) => Ok(dir_key.is_empty()),
    }
}

impl TieredFs {
    /// Wrap `disk` with a RAM `budget` in bytes; `hot_max` defaults to the
    /// whole budget (model weights are the hot set this tier exists for).
    /// The kernel derives the budget at mount from free physical memory and
    /// logs it; host tests use [`Self::with_budget`] for explicit sizes.
    pub fn new(disk: ExFatFilesystem, budget: usize) -> Self {
        Self::with_budget(disk, budget, budget)
    }

    /// Wrap `disk` with an explicit RAM `budget` in bytes and per-file
    /// `hot_max`. `hot_max` is clamped to the budget.
    pub fn with_budget(disk: ExFatFilesystem, budget: usize, hot_max: usize) -> Self {
        TieredFs {
            disk,
            ram: EntryTable::new(),
            handles: EntryTable::new(),
            next_handle: 1,
            budget,
            hot_max: hot_max.min(budget),
            used: 0,
            tick: 0,
            tmp_counter: 0,
        }
    }

    /// Bytes currently held in the RAM tier (test/inspection hook).
    pub fn cached_bytes(&self) -> usize {
        self.used
    }

    /// Logical payload threshold, not an allocation or durability guarantee.
    pub fn cache_budget(&self) -> usize {
        self.budget
    }

    /// Pending publications, including zero-length creates and truncations.
    pub fn dirty_entries(&self) -> usize {
        self.ram.iter().filter(|(_, f)| f.dirty).count()
    }

    /// Dirty logical payload is a subset of cached bytes. A value of zero
    /// still permits a pending empty file. Consult dirty_entries as well.
    pub fn dirty_bytes(&self) -> usize {
        self.ram.iter().filter(|(_, f)| f.dirty).map(|(_, f)| f.data.len()).sum()
    }

    /// Number of cached files (test/inspection hook).
    pub fn cached_entries(&self) -> usize {
        self.ram.len()
    }

    /// Is `path` currently served from RAM? (test hook)
    /// Stat straight through to the backing device (test observability).
    pub fn disk_stat(&mut self, path: &Path) -> Result<Stat, VfsError> {
        self.disk.stat(path)
    }

    pub fn is_cached(&self, path: &Path) -> bool {
        self.ram.contains_key(key_of(path))
    }

    fn bump_tick(&mut self) -> u64 {
        self.tick += 1;
        self.tick
    }

    /// Slurp `path` whole from the disk volume into a fresh Vec, reserving
    /// fallibly through `reserve`.
    ///
    /// Returns `Ok(None)` when `reserve` refuses allocation so the caller can
    /// fall back cleanly to a passthrough disk handle without failing `open`.
    /// Backing-device errors still propagate as `Err(VfsError)`.
    ///
    /// An `Ok(())` return from `reserve(buf, additional)` must guarantee
    /// `buf.capacity() >= buf.len() + additional`, matching `Vec::try_reserve_exact`.
    fn slurp_with_reserve(
        &mut self,
        path: &Path,
        expected_len: usize,
        mut reserve: impl FnMut(&mut Vec<u8>, usize) -> Result<(), ()>,
    ) -> Result<Option<Vec<u8>>, VfsError> {
        let mut data = Vec::new();
        if expected_len != 0
            && (reserve(&mut data, expected_len).is_err() || data.capacity() < expected_len)
        {
            return Ok(None);
        }
        let h = self.disk.open(path, OpenFlags::READ)?;
        let mut chunk = [0u8; 4096];
        let mut refused = false;
        let read_res = (|| -> Result<(), VfsError> {
            loop {
                let n = self.disk.read(h, &mut chunk)?;
                if n == 0 {
                    break;
                }
                if n > data.capacity().saturating_sub(data.len())
                    && (reserve(&mut data, n).is_err()
                        || data.capacity().saturating_sub(data.len()) < n)
                {
                    refused = true;
                    break;
                }
                data.extend_from_slice(&chunk[..n]);
            }
            Ok(())
        })();
        let close_res = self.disk.close(h);
        read_res?;
        close_res?;
        if refused {
            return Ok(None);
        }
        Ok(Some(data))
    }

    /// Make room for `need` more cached bytes, evicting LRU entries (clean
    /// first; dirty entries are written back before eviction).
    /// Eviction is incremental: a later refusal leaves earlier victims
    /// evicted, but does not remove or write back the refused victim.
    fn ensure_room(&mut self, need: usize) -> Result<(), VfsError> {
        self.ensure_room_with_path_reserve(need, &mut reserve_key)
    }

    fn ensure_room_with_path_reserve(
        &mut self,
        need: usize,
        reserve: &mut impl FnMut(&mut String, usize) -> Result<(), ()>,
    ) -> Result<(), VfsError> {
        while self.used.checked_add(need).ok_or(VfsError::OutOfRange)? > self.budget && !self.ram.is_empty() {
            // Preserve clean-first LRU and the map's key-order tie break.
            // Keep the ordinal instead of allocating a copy of the victim key.
            let victim = self.ram.iter().enumerate()
                .filter(|(_, (_, f))| !f.dirty)
                .min_by_key(|(_, (_, f))| f.tick)
                .or_else(|| self.ram.iter().enumerate().min_by_key(|(_, (_, f))| f.tick))
                .map(|(index, (_, f))| (index, f.dirty));
            let Some((victim, dirty)) = victim else { break };
            if dirty {
                let key = self.ram.keys().nth(victim).expect("victim present");
                let path = Path::parse(key)?;
                self.write_back_with_path_reserve(&path, reserve)?;
            }
            // write_back does not change the RAM map's keys. Remove exactly
            // the selected entry, only after its dirty image is durable.
            let mut index = 0;
            let mut freed = 0;
            self.ram.retain(|_, f| {
                let keep = index != victim;
                index += 1;
                if !keep {
                    freed = f.data.len();
                }
                keep
            });
            self.used -= freed;
        }
        Ok(())
    }

    /// Insert (or replace) the RAM entry for `key`, evicting as needed.
    fn cache_insert(&mut self, key: String, data: Vec<u8>, dirty: bool) -> Result<(), VfsError> {
        if data.len() > self.hot_max {
            return Ok(()); // too big to cache; caller falls back to disk
        }
        self.ensure_room(data.len())?;
        if let Some(old) = self.ram.remove(key.as_str()) {
            self.used -= old.data.len();
        }
        let tick = self.bump_tick();
        self.used += data.len();
        self.ram.insert_reserved(
            key,
            RamFile {
                data,
                dirty,
                tick,
            },
        );
        Ok(())
    }

    /// Write the RAM image of `path` back to the exFAT volume atomically:
    /// write the whole image to a sibling TEMP name and close it, then
    /// `rename(temp -> path)`. exFAT's rename publishes the new entry before
    /// unlinking the old one (STORAGE-4/7 link-then-unlink), so a power cut
    /// anywhere leaves the target old-or-new on disk: a cut before the
    /// rename leaves the target untouched (plus a stray `.tier-tmp-*` name
    /// whose clusters are all referenced, so nothing leaks); a cut after
    /// it leaves the complete new file. `open(TRUNCATE)` is deliberately NOT
    /// used: it frees the old chain at open time, before any new data has
    /// landed.
    fn write_back(&mut self, path: &Path) -> Result<(), VfsError> {
        self.write_back_with_path_reserve(path, &mut reserve_key)
    }

    fn write_back_with_path_reserve(
        &mut self,
        path: &Path,
        reserve: &mut impl FnMut(&mut String, usize) -> Result<(), ()>,
    ) -> Result<(), VfsError> {
        let key = key_of(path);
        if !self.ram.contains_key(key) {
            return Ok(());
        }
        let (parent, name) = match key.rfind('/') {
            Some(i) => (&key[..i], &key[i + 1..]),
            None => ("", key),
        };
        // A familiar name proves nothing about who owns the object. Check
        // both the cache (including dirty RAM-only names) and the volume
        // using this mount's up-case table. Never adopt or remove a hit.
        // Bound probing so a folder full of conflicts cannot monopolize I/O.
        let mut attempts = 32;
        let (temp, h) = loop {
            if attempts == 0 { return Err(VfsError::AlreadyExists); }
            attempts -= 1;
            let next = self.tmp_counter.checked_add(1).ok_or(VfsError::OutOfRange)?;
            let mut buf = [0u8; MAX_TEMP_NAME_UTF8];
            let leaf = format_temp_name(next, name, &mut buf)?;
            let needed = parent.len().checked_add(usize::from(!parent.is_empty()))
                .and_then(|n| n.checked_add(leaf.len())).ok_or(VfsError::AllocationRefused)?;
            let mut text = String::new();
            reserve_key_capacity(&mut text, needed, reserve)?;
            if !parent.is_empty() {
                text.push_str(parent);
                text.push('/');
            }
            text.push_str(leaf);
            let temp = Path::parse(&text)?;
            self.tmp_counter = next;
            if self.ram.keys().any(|k| self.disk.vol.upcase_eq(k, key_of(&temp))) {
                continue;
            }
            match self.disk.create_tier_sibling(&temp) {
                Ok(h) => break (temp, h),
                Err(VfsError::AlreadyExists) => continue,
                Err(e) => return Err(e),
            }
        };
        let f = self.ram.get_mut(key).expect("cache held throughout exclusive creation");
        let disk = &mut self.disk;
        let data = f.data.as_slice();
        let mut off = 0usize;
        let wr = (|| -> Result<(), VfsError> {
            while off < data.len() {
                let n = disk.write(h, &data[off..])?;
                if n == 0 {
                    return Err(VfsError::Io);
                }
                off += n;
            }
            Ok(())
        })();
        disk.close(h)?;
        wr?;
        disk.rename(&temp, path)?;
        f.dirty = false;
        Ok(())
    }

    /// Refuse mutating opens up front on a read-only volume, using the
    /// volume's own flag (taken from the block device at mount — no probe
    /// write to the medium).
    fn ensure_writable(&self) -> Result<(), VfsError> {
        if self.disk.is_writable() {
            Ok(())
        } else {
            Err(VfsError::ReadOnly)
        }
    }
}

impl FileSystem for TieredFs {
    fn stat(&mut self, path: &Path) -> Result<Stat, VfsError> {
        let key = key_of(path);
        if let Some(f) = self.ram.get(key) {
            return Ok(Stat {
                len: f.data.len() as u64,
                file_type: FileType::File,
            });
        }
        self.disk.stat(path)
    }

    fn open(&mut self, path: &Path, flags: OpenFlags) -> Result<Handle, VfsError> {
        self.open_with_entry_reserve(path, flags, |_, allocate| allocate())
    }

    fn read(&mut self, handle: Handle, buf: &mut [u8]) -> Result<usize, VfsError> {
        let Some(th) = self.handles.get_mut(&handle.0) else {
            return Err(VfsError::InvalidPath);
        };
        // Keep the map entry in place through success and every refusal.
        let r = match th {
            TierHandle::Ram { key, pos } => {
                // Split field access avoids borrowing all of self while a
                // handle is borrowed; preserve the original RAM-only tick.
                self.tick += 1;
                let tick = self.tick;
                match self.ram.get_mut(key.as_str()) {
                None => Err(VfsError::NotFound),
                Some(f) => {
                    f.tick = tick;
                    let start = *pos as usize;
                    if start >= f.data.len() {
                        Ok(0)
                    } else {
                        let n = core::cmp::min(buf.len(), f.data.len() - start);
                        buf[..n].copy_from_slice(&f.data[start..start + n]);
                        *pos += n as u64;
                        Ok(n)
                    }
                }
                }
            }
            TierHandle::Disk { h, pos } => match self.disk.read(*h, buf) {
                Ok(n) => {
                    *pos += n as u64;
                    Ok(n)
                }
                Err(e) => Err(e),
            },
        };
        r
    }

    fn write(&mut self, handle: Handle, buf: &[u8]) -> Result<usize, VfsError> {
        self.write_inner(handle, buf, |data, additional| {
            data.try_reserve(additional).map_err(|_| ())
        })
    }

    fn seek(&mut self, handle: Handle, pos: SeekFrom) -> Result<u64, VfsError> {
        let Some(th) = self.handles.get_mut(&handle.0) else {
            return Err(VfsError::InvalidPath);
        };
        let r = match th {
            TierHandle::Ram { key, pos: p } => match self.ram.get(key.as_str()) {
                None => Err(VfsError::NotFound),
                Some(f) => {
                    let len = f.data.len() as u64;
                    let new = match pos {
                        SeekFrom::Start(o) => o as i64,
                        SeekFrom::Current(d) => *p as i64 + d,
                        SeekFrom::End(d) => len as i64 + d,
                    };
                    if new < 0 {
                        Err(VfsError::OutOfRange)
                    } else {
                        *p = new as u64;
                        Ok(*p)
                    }
                }
            },
            TierHandle::Disk { h, pos: p } => match self.disk.seek(*h, pos) {
                Ok(n) => {
                    *p = n;
                    Ok(n)
                }
                Err(e) => Err(e),
            },
        };
        r
    }

    fn close(&mut self, handle: Handle) -> Result<(), VfsError> {
        let Some(th) = self.handles.remove(&handle.0) else {
            return Err(VfsError::InvalidPath);
        };
        match th {
            TierHandle::Ram { key, .. } => {
                if self.ram.get(key.as_str()).map(|f| f.dirty).unwrap_or(false) {
                    let path = Path::parse(&key)?;
                    self.write_back(&path)?;
                }
                Ok(())
            }
            TierHandle::Disk { h, .. } => self.disk.close(h),
        }
    }

    fn create_dir(&mut self, path: &Path) -> Result<(), VfsError> {
        self.disk.create_dir(path)
    }

    fn read_dir(&mut self, path: &Path) -> Result<Vec<DirEntry>, VfsError> {
        self.read_dir_with_key_reserve(path, reserve_key)
    }

    fn remove(&mut self, path: &Path) -> Result<(), VfsError> {
        let key = key_of(path);
        let in_ram = self.ram.contains_key(key);
        // Remove on disk FIRST: if the device fails, the RAM entry (dirty
        // bytes included) must stay so no new content is lost — the on-disk
        // file still has the previous image and the remove can be retried.
        match self.disk.remove(path) {
            Ok(()) => {}
            // The file was RAM-only (created through the tier, never
            // written back): dropping the RAM entry IS the removal.
            Err(VfsError::NotFound) if in_ram => {}
            Err(e) => return Err(e),
        }
        if let Some(f) = self.ram.remove(key) {
            self.used -= f.data.len();
        }
        Ok(())
    }

    fn flush_cache(&mut self) -> Result<(), VfsError> {
        // Write back every dirty entry, then drop the whole RAM tier. On a
        // read-only volume nothing can be dirty, so this is a pure drop.
        loop {
            let next = self
                .ram
                .iter()
                .find(|(_, f)| f.dirty)
                .map(|(key, _)| Path::parse(key))
                .transpose()?;
            let Some(path) = next else { break };
            self.write_back(&path)?;
        }
        self.ram.clear();
        self.used = 0;
        Ok(())
    }

    fn rename(&mut self, from: &Path, to: &Path) -> Result<(), VfsError> {
        self.rename_with_key_reserve(from, to, reserve_key)
    }
}

impl TieredFs {
    /// Rename with a fallible key-capacity provider. The provider must leave
    /// the existing text intact and guarantee capacity >= len + additional
    /// on success, as String::try_reserve_exact does. All reservations finish
    /// before write-back, disk rename, or RAM/handle retargeting.
    pub fn rename_with_key_reserve(
        &mut self,
        from: &Path,
        to: &Path,
        mut reserve: impl FnMut(&mut String, usize) -> Result<(), ()>,
    ) -> Result<(), VfsError> {
        let from_key = key_of(from);
        let to_key = key_of(to);
        let in_ram = self.ram.contains_key(from_key);
        // Decide BEFORE any write-back: a RAM-only file (created through
        // the tier, never published) must NOT be written to disk at the
        // OLD path — it moves purely in RAM and publishes at the NEW path
        // on close/flush. Match the stat result exactly: NotFound means
        // RAM-only, but ANY other error (e.g. a read fault) must be
        // returned unchanged — treating it as "not on disk" would rename a
        // dirty cached file in RAM only, leaving the old file on disk and
        // creating a second name at flush.
        let existed = match self.disk.stat(from) {
            Ok(_) => true,
            Err(VfsError::NotFound) => false,
            Err(e) => return Err(e),
        };
        if !existed && !in_ram {
            return Err(VfsError::NotFound);
        }
        // A namespace commit must not be followed by fallible key copies.
        // Capacity growth alone leaves every handle's text and cursor intact.
        let replacement = if in_ram {
            let key = owned_key(to_key, &mut reserve)?;
            for th in self.handles.values_mut() {
                if let TierHandle::Ram { key, .. } = th {
                    if key.as_str() == from_key {
                        reserve_key_capacity(key, to_key.len(), &mut reserve)?;
                    }
                }
            }
            Some(key)
        } else {
            None
        };
        // Flush a dirty RAM image before the on-disk rename so the rename
        // moves the NEW content, not the old. If the disk rename then
        // fails, the RAM entry is still at `from` — consistent.
        if existed && self.ram.get(from_key).map(|f| f.dirty).unwrap_or(false) {
            self.write_back(from)?;
        }
        if existed {
            // exFAT's rename refuses a directory destination (IsDir) here.
            self.disk.rename(from, to)?;
        } else {
            // RAM-only move skips the disk rename, so exFAT's IsDir check
            // never runs — replicate it before re-keying: a directory
            // destination must be refused, not shadowed.
            match self.disk.stat(to) {
                Ok(Stat {
                    file_type: FileType::Dir,
                    ..
                }) => return Err(VfsError::IsDir),
                // An existing file at `to` is replaced by the write-back's
                // rename-over — same replace rules as exFAT rename.
                Ok(_) => {}
                Err(VfsError::NotFound) => {}
                Err(e) => return Err(e),
            }
        }
        // Re-key the RAM entry; a stale cached image at `to` (replaced by
        // the rename on disk) is dropped.
        // Removing `from` frees a slot even when `to` was not cached.
        // The re-key below cannot allocate after the namespace commit.
        if let Some(mut f) = self.ram.remove(from_key) {
            if !existed {
                // RAM-only file: keep it dirty so it publishes at `to`.
                f.dirty = true;
            }
            if let Some(old) = self.ram.insert_reserved(replacement.expect("reserved cache key"), f) {
                self.used -= old.data.len();
            }
            // Retarget open handles from the old key to the new one, so a
            // write through a pre-rename handle lands in the renamed file.
            for th in self.handles.values_mut() {
                if let TierHandle::Ram { key, .. } = th {
                    if key.as_str() == from_key {
                        key.clear();
                        key.push_str(to_key);
                    }
                }
            }
        } else if let Some(old) = self.ram.remove(to_key) {
            self.used -= old.data.len();
        }
        Ok(())
    }

    /// Read the merged directory using fallible ownership for RAM-only names.
    /// Existing disk entries keep their order; new names follow RAM key order.
    /// The provider has the same capacity contract as rename_with_key_reserve.
    pub fn read_dir_with_key_reserve(
        &mut self,
        path: &Path,
        mut reserve: impl FnMut(&mut String, usize) -> Result<(), ()>,
    ) -> Result<Vec<DirEntry>, VfsError> {
        let mut entries = self.disk.read_dir(path)?;
        let dir_key = key_of(path);
        for (key, f) in self.ram.iter() {
            if !cached_parent_matches(Path::parse(key), dir_key)? {
                continue;
            }
            let name = key.rsplit_once('/').map(|(_, name)| name).unwrap_or(key.as_str());
            if !entries.iter().any(|entry| entry.name == name) {
                entries.try_reserve(1).map_err(|_| VfsError::AllocationRefused)?;
                let name = owned_key(name, &mut reserve)?;
                entries.push(DirEntry { name, file_type: FileType::File, len: f.data.len() as u64 });
            }
        }
        Ok(entries)
    }

    /// Open with a fallible key-capacity provider (same contract as rename).
    /// The provider also reserves temporary path text for dirty eviction.
    /// Buffer admission continues to use the normal fallible slurp reserve.
    pub fn open_with_key_reserve(
        &mut self,
        path: &Path,
        flags: OpenFlags,
        reserve: impl FnMut(&mut String, usize) -> Result<(), ()>,
    ) -> Result<Handle, VfsError> {
        self.open_with_reservations(path, flags,
            |data, additional| data.try_reserve_exact(additional).map_err(|_| ()), reserve)
    }

    /// Open `path` with a caller-supplied reservation callback for the
    /// cold-file `slurp` buffer. `FileSystem::open` calls this same path with
    /// `Vec::try_reserve_exact`; host tests use it to inject reservation
    /// refusal while driving the real `open` / `slurp` / passthrough fallback.
    #[cfg(any(test, feature = "format"))]
    pub fn open_with_reserve(
        &mut self,
        path: &Path,
        flags: OpenFlags,
        reserve: impl FnMut(&mut Vec<u8>, usize) -> Result<(), ()>,
    ) -> Result<Handle, VfsError> {
        self.open_with_reservations(path, flags, reserve, reserve_key)
    }

    /// Write `buf` to `handle` with a caller-supplied reservation callback for
    /// RAM buffer growth. `FileSystem::write` calls this same path with
    /// `Vec::try_reserve`; host tests use it to inject reservation refusal on
    /// extending writes.
    #[cfg(any(test, feature = "format"))]
    pub fn write_with_reserve(
        &mut self,
        handle: Handle,
        buf: &[u8],
        reserve: impl FnMut(&mut Vec<u8>, usize) -> Result<(), ()>,
    ) -> Result<usize, VfsError> {
        self.write_inner(handle, buf, reserve)
    }

    fn open_with_reservations(
        &mut self,
        path: &Path,
        flags: OpenFlags,
        reserve: impl FnMut(&mut Vec<u8>, usize) -> Result<(), ()>,
        keys: impl FnMut(&mut String, usize) -> Result<(), ()>,
    ) -> Result<Handle, VfsError> {
        self.open_with_entry_reservations(path, flags, reserve, keys, &mut |_, allocate| allocate())
    }

    /// Open with fallible table-storage admission. `kind` is "handle" or
    /// "cache". The provider invokes the supplied real reservation, or
    /// returns Err to refuse it. An Ok without enough capacity also refuses.
    /// Only requests that actually need capacity call the provider. All such
    /// requests finish before eviction, truncation, slurp or backing open.
    pub fn open_with_entry_reserve(
        &mut self,
        path: &Path,
        flags: OpenFlags,
        mut entries: impl FnMut(&'static str, &mut dyn FnMut() -> Result<(), ()>) -> Result<(), ()>,
    ) -> Result<Handle, VfsError> {
        self.open_with_entry_reservations(path, flags,
            |data, additional| data.try_reserve_exact(additional).map_err(|_| ()),
            reserve_key, &mut entries)
    }

    fn reserve_open_entries(
        &mut self,
        cache: bool,
        entries: &mut impl FnMut(&'static str, &mut dyn FnMut() -> Result<(), ()>) -> Result<(), ()>,
    ) -> Result<(), VfsError> {
        self.handles.reserve_new("handle", entries)?;
        if cache { self.ram.reserve_new("cache", entries)?; }
        Ok(())
    }

    fn open_with_entry_reservations(
        &mut self,
        path: &Path,
        flags: OpenFlags,
        reserve: impl FnMut(&mut Vec<u8>, usize) -> Result<(), ()>,
        mut keys: impl FnMut(&mut String, usize) -> Result<(), ()>,
        entries: &mut impl FnMut(&'static str, &mut dyn FnMut() -> Result<(), ()>) -> Result<(), ()>,
    ) -> Result<Handle, VfsError> {
        let key = key_of(path);
        // A mutating open (truncate of an existing file, create of an
        // absent one) must be refused AT OPEN on a read-only volume — the
        // boot gate checks exactly this — so probe writability first and
        // propagate the refusal instead of accepting the mutation into RAM.
        if flags.truncate {
            self.ensure_writable()?;
        }
        if self.ram.contains_key(key) {
            let handle_key = owned_key(key, &mut keys)?;
            self.reserve_open_entries(false, entries)?;
            let tick = self.bump_tick();
            let old_len = self.ram.get(key).expect("cached").data.len();
            let f = self.ram.get_mut(key).expect("cached");
            if flags.truncate {
                f.data.clear();
                f.dirty = true;
            }
            f.tick = tick;
            self.used = (self.used as isize + f.data.len() as isize - old_len as isize) as usize;
            let h = self.next_handle;
            self.next_handle += 1;
            self.handles.insert_reserved(h, TierHandle::Ram { key: handle_key, pos: 0 });
            return Ok(Handle(h));
        }
        match self.disk.stat(path) {
            Ok(Stat {
                file_type: FileType::File,
                len,
            }) => {
                if flags.truncate {
                    self.ensure_writable()?;
                    if usize::try_from(len).is_ok_and(|n| n <= self.hot_max) {
                        // A truncating open discards the existing bytes; start
                        // an empty dirty RAM entry directly instead of slurping
                        // and clearing the old image.
                        let cache_key = owned_key(key, &mut keys)?;
                        let handle_key = owned_key(key, &mut keys)?;
                        self.reserve_open_entries(true, entries)?;
                        self.cache_insert(cache_key, Vec::new(), true)?;
                        let h = self.next_handle;
                        self.next_handle += 1;
                        self.handles.insert_reserved(h, TierHandle::Ram { key: handle_key, pos: 0 });
                        return Ok(Handle(h));
                    }
                } else if let Ok(expected_len) = usize::try_from(len) {
                    if expected_len <= self.hot_max {
                        // Both owners exist before eviction/slurp changes the cache.
                        let cache_key = owned_key(key, &mut keys)?;
                        let handle_key = owned_key(key, &mut keys)?;
                        self.reserve_open_entries(true, entries)?;
                        let room = match self.ensure_room_with_path_reserve(expected_len, &mut keys) {
                            Ok(()) => true,
                            // Memory refusal must not masquerade as a cache
                            // miss after an incremental eviction.
                            Err(VfsError::AllocationRefused) => return Err(VfsError::AllocationRefused),
                            Err(_) => false,
                        };
                        if room {
                            if let Some(data) =
                                self.slurp_with_reserve(path, expected_len, reserve)?
                            {
                                if data.len() <= self.hot_max {
                                    self.cache_insert(cache_key, data, false)?;
                                    let h = self.next_handle;
                                    self.next_handle += 1;
                                    self.handles.insert_reserved(h, TierHandle::Ram { key: handle_key, pos: 0 });
                                    return Ok(Handle(h));
                                }
                            }
                        }
                    }
                }
                // Too big to cache, no room, or slurp reservation refused:
                // passthrough disk handle.
                // No fallible tier storage remains after the backing open.
                // Slurp's separate backing handle has already been closed.
                self.reserve_open_entries(false, entries)?;
                let h = self.disk.open(path, flags)?;
                let th = self.next_handle;
                self.next_handle += 1;
                self.handles.insert_reserved(th, TierHandle::Disk { h, pos: 0 });
                Ok(Handle(th))
            }
            Ok(Stat {
                file_type: FileType::Dir,
                ..
            }) => Err(VfsError::IsDir),
            Err(VfsError::NotFound) if flags.create => {
                self.ensure_writable()?;
                // RAM-only until close; dirty so an unwritten create still
                // publishes (an empty file) at close, like the raw fs.
                let cache_key = owned_key(key, &mut keys)?;
                let handle_key = owned_key(key, &mut keys)?;
                self.reserve_open_entries(true, entries)?;
                self.cache_insert(cache_key, Vec::new(), true)?;
                let h = self.next_handle;
                self.next_handle += 1;
                self.handles.insert_reserved(h, TierHandle::Ram { key: handle_key, pos: 0 });
                Ok(Handle(h))
            }
            Err(e) => Err(e),
        }
    }

    fn write_inner(
        &mut self,
        handle: Handle,
        buf: &[u8],
        mut reserve: impl FnMut(&mut Vec<u8>, usize) -> Result<(), ()>,
    ) -> Result<usize, VfsError> {
        let Some(th) = self.handles.get_mut(&handle.0) else {
            return Err(VfsError::InvalidPath);
        };
        // Keep the map entry in place through success and every refusal.
        let mut evict_after_write = false;
        let r = match th {
            TierHandle::Ram { key, pos } => {
                // Split field access avoids borrowing all of self while a
                // handle is borrowed; preserve the original RAM-only tick.
                self.tick += 1;
                let tick = self.tick;
                let old_len = self.ram.get(key.as_str()).map(|f| f.data.len()).unwrap_or(0);
                let delta = match self.ram.get_mut(key.as_str()) {
                    None => Err(VfsError::NotFound),
                    Some(f) => {
                        let start_end = usize::try_from(*pos)
                            .ok()
                            .and_then(|start| start.checked_add(buf.len()).map(|end| (start, end)));
                        match start_end {
                            None => Err(VfsError::OutOfRange),
                            Some((start, end)) => {
                                let reserve_ok = if end > f.data.len() {
                                    let additional = end - f.data.len();
                                    reserve(&mut f.data, additional).is_ok()
                                        && f.data.capacity() >= end
                                } else {
                                    true
                                };
                                if !reserve_ok {
                                    Err(VfsError::Io)
                                } else {
                                    if end > f.data.len() {
                                        f.data.resize(end, 0);
                                    }
                                    f.data[start..end].copy_from_slice(buf);
                                    f.dirty = true;
                                    f.tick = tick;
                                    Ok(f.data.len() - old_len)
                                }
                            }
                        }
                    }
                };
                match delta {
                    Ok(d) => {
                        self.used += d;
                        *pos += buf.len() as u64;
                        // Growth past the budget evicts LRU entries (the
                        // just-written entry is MRU and dirty, so clean
                        // victims go first).
                        evict_after_write = true;
                        Ok(buf.len())
                    }
                    Err(e) => Err(e),
                }
            }
            TierHandle::Disk { h, .. } => match self.disk.write(*h, buf) {
                Ok(n) => Ok(n),
                Err(e) => Err(e),
            },
        };
        // The handle borrow ends before eviction borrows all of self.
        // used, dirty data and the cursor have already advanced, even when
        // a victim's write-back subsequently refuses (the existing order).
        if evict_after_write {
            self.ensure_room(0)?;
        }
        r
    }
}

/// Maximum UTF-8 byte length of a valid exFAT filename (255 UTF-16 code units,
/// at most 3 UTF-8 bytes per UTF-16 code unit). Any longer `.tier-tmp-*` name
/// would be rejected as `VfsError::InvalidPath` by `ExFatVol::build_file_set`.
const MAX_TEMP_NAME_UTF8: usize = 255 * 3;

fn format_temp_name<'a>(
    counter: u64,
    name: &str,
    buf: &'a mut [u8; MAX_TEMP_NAME_UTF8],
) -> Result<&'a str, VfsError> {
    const PREFIX: &[u8] = b".tier-tmp-";
    let mut digits = [0u8; 20];
    let mut d_start = digits.len();
    let mut n = counter;
    loop {
        d_start -= 1;
        digits[d_start] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    let num = &digits[d_start..];
    let name_bytes = name.as_bytes();
    let total = PREFIX
        .len()
        .checked_add(num.len())
        .and_then(|v| v.checked_add(1))
        .and_then(|v| v.checked_add(name_bytes.len()))
        .ok_or(VfsError::InvalidPath)?;
    if total > buf.len() {
        return Err(VfsError::InvalidPath);
    }
    let mut off = 0;
    buf[off..off + PREFIX.len()].copy_from_slice(PREFIX);
    off += PREFIX.len();
    buf[off..off + num.len()].copy_from_slice(num);
    off += num.len();
    buf[off] = b'-';
    off += 1;
    buf[off..off + name_bytes.len()].copy_from_slice(name_bytes);
    off += name_bytes.len();
    core::str::from_utf8(&buf[..off]).map_err(|_| VfsError::InvalidPath)
}
