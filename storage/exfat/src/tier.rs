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
//! - **Writes** go to the RAM copy only and mark it dirty; nothing touches
//!   disk while the handle is open. A file created through the tier
//!   (`CREATE` of an absent path) exists RAM-only until close, and
//!   `read_dir` merges such entries so the namespace stays coherent.
//! - **Write-back trigger**: `close` of a dirty handle, eviction of a dirty
//!   entry, and `remove`/`rename` of a cached entry. Write-back writes the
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

use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use aios_vfs::{DirEntry, FileSystem, FileType, Handle, OpenFlags, Path, SeekFrom, Stat, VfsError};

use crate::ExFatFilesystem;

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
    ram: BTreeMap<String, RamFile>,
    handles: BTreeMap<u64, TierHandle>,
    next_handle: u64,
    budget: usize,
    hot_max: usize,
    used: usize,
    tick: u64,
    tmp_counter: u64,
}

fn key_of(path: &Path) -> String {
    path.as_display().to_string()
}

// Keep the old invalid-key treatment, but never hide a path storage refusal
// as an absent cache entry (or as a child of the root directory).
fn cached_parent_matches(parsed: Result<Path, VfsError>, dir_key: &str) -> Result<bool, VfsError> {
    match parsed {
        Ok(path) => Ok(path.parent().map(|p| key_of(&p)).unwrap_or_default() == dir_key),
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
            ram: BTreeMap::new(),
            handles: BTreeMap::new(),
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
        self.ram.contains_key(&key_of(path))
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
    fn ensure_room(&mut self, need: usize) -> Result<(), VfsError> {
        while self.used + need > self.budget && !self.ram.is_empty() {
            // LRU among clean entries, else LRU overall (written back).
            let victim = self
                .ram
                .iter()
                .filter(|(_, f)| !f.dirty)
                .min_by_key(|(_, f)| f.tick)
                .map(|(k, _)| k.clone())
                .or_else(|| self.ram.iter().min_by_key(|(_, f)| f.tick).map(|(k, _)| k.clone()));
            let Some(victim) = victim else { break };
            if self.ram[&victim].dirty {
                let path = Path::parse(&victim)?;
                self.write_back(&path)?;
            }
            let f = self.ram.remove(&victim).expect("victim present");
            self.used -= f.data.len();
        }
        Ok(())
    }

    /// Insert (or replace) the RAM entry for `key`, evicting as needed.
    fn cache_insert(&mut self, key: String, data: Vec<u8>, dirty: bool) -> Result<(), VfsError> {
        if data.len() > self.hot_max {
            return Ok(()); // too big to cache; caller falls back to disk
        }
        self.ensure_room(data.len())?;
        if let Some(old) = self.ram.remove(&key) {
            self.used -= old.data.len();
        }
        let tick = self.bump_tick();
        self.used += data.len();
        self.ram.insert(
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
        let key = key_of(path);
        let Some(f) = self.ram.get_mut(&key) else {
            return Ok(());
        };
        self.tmp_counter += 1;
        let name = match key.rfind('/') {
            Some(i) => &key[i + 1..],
            None => key.as_str(),
        };
        let mut temp_name_buf = [0u8; MAX_TEMP_NAME_UTF8];
        let temp_name = format_temp_name(self.tmp_counter, name, &mut temp_name_buf)?;
        let temp = path.parent().unwrap_or_else(Path::root).join(temp_name);
        let disk = &mut self.disk;
        // A stale temp with this name (e.g. from an earlier crashed write
        // back, since the counter restarts per mount) must not bleed its
        // old tail into the new image: remove it first.
        if disk.stat(&temp).is_ok() {
            disk.remove(&temp)?;
        }
        let h = disk.open(&temp, OpenFlags::CREATE)?;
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
        if let Some(f) = self.ram.get(&key) {
            return Ok(Stat {
                len: f.data.len() as u64,
                file_type: FileType::File,
            });
        }
        self.disk.stat(path)
    }

    fn open(&mut self, path: &Path, flags: OpenFlags) -> Result<Handle, VfsError> {
        self.open_inner(path, flags, |data, additional| {
            data.try_reserve_exact(additional).map_err(|_| ())
        })
    }

    fn read(&mut self, handle: Handle, buf: &mut [u8]) -> Result<usize, VfsError> {
        let Some(mut th) = self.handles.remove(&handle.0) else {
            return Err(VfsError::InvalidPath);
        };
        // NOTE: no early returns inside the match — the handle must be
        // re-inserted on EVERY path, or a rejected op would orphan it.
        let r = match &mut th {
            TierHandle::Ram { key, pos } => {
                let tick = self.bump_tick();
                match self.ram.get_mut(key) {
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
        self.handles.insert(handle.0, th);
        r
    }

    fn write(&mut self, handle: Handle, buf: &[u8]) -> Result<usize, VfsError> {
        self.write_inner(handle, buf, |data, additional| {
            data.try_reserve(additional).map_err(|_| ())
        })
    }

    fn seek(&mut self, handle: Handle, pos: SeekFrom) -> Result<u64, VfsError> {
        let Some(mut th) = self.handles.remove(&handle.0) else {
            return Err(VfsError::InvalidPath);
        };
        let r = match &mut th {
            TierHandle::Ram { key, pos: p } => match self.ram.get(key) {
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
        self.handles.insert(handle.0, th);
        r
    }

    fn close(&mut self, handle: Handle) -> Result<(), VfsError> {
        let Some(th) = self.handles.remove(&handle.0) else {
            return Err(VfsError::InvalidPath);
        };
        match th {
            TierHandle::Ram { key, .. } => {
                if self.ram.get(&key).map(|f| f.dirty).unwrap_or(false) {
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
        let mut entries = self.disk.read_dir(path)?;
        let dir_key = key_of(path);
        let ram_only: Vec<(String, usize)> = self
            .ram
            .iter()
            .filter_map(|(k, f)| match cached_parent_matches(Path::parse(k), &dir_key) {
                Ok(true) => Some(Ok((k.clone(), f.data.len()))),
                Ok(false) => None,
                Err(error) => Some(Err(error)),
            })
            .collect::<Result<Vec<_>, VfsError>>()?;
        for (k, len) in ram_only {
            let name = match k.rfind('/') {
                Some(i) => k[i + 1..].to_string(),
                None => k,
            };
            if !entries.iter().any(|e| e.name == name) {
                entries.push(DirEntry {
                    name,
                    file_type: FileType::File,
                    len: len as u64,
                });
            }
        }
        Ok(entries)
    }

    fn remove(&mut self, path: &Path) -> Result<(), VfsError> {
        let key = key_of(path);
        let in_ram = self.ram.contains_key(&key);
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
        if let Some(f) = self.ram.remove(&key) {
            self.used -= f.data.len();
        }
        Ok(())
    }

    fn flush_cache(&mut self) -> Result<(), VfsError> {
        // Write back every dirty entry, then drop the whole RAM tier. On a
        // read-only volume nothing can be dirty, so this is a pure drop.
        let keys: Vec<String> = self.ram.keys().cloned().collect();
        for k in keys {
            if self.ram[&k].dirty {
                let path = Path::parse(&k)?;
                self.write_back(&path)?;
            }
        }
        self.ram.clear();
        self.used = 0;
        Ok(())
    }

    fn rename(&mut self, from: &Path, to: &Path) -> Result<(), VfsError> {
        let from_key = key_of(from);
        let to_key = key_of(to);
        let in_ram = self.ram.contains_key(&from_key);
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
        // Flush a dirty RAM image before the on-disk rename so the rename
        // moves the NEW content, not the old. If the disk rename then
        // fails, the RAM entry is still at `from` — consistent.
        if existed && self.ram.get(&from_key).map(|f| f.dirty).unwrap_or(false) {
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
        if let Some(mut f) = self.ram.remove(&from_key) {
            if !existed {
                // RAM-only file: keep it dirty so it publishes at `to`.
                f.dirty = true;
            }
            if let Some(old) = self.ram.insert(to_key.clone(), f) {
                self.used -= old.data.len();
            }
            // Retarget open handles from the old key to the new one, so a
            // write through a pre-rename handle lands in the renamed file.
            for th in self.handles.values_mut() {
                if let TierHandle::Ram { key, .. } = th {
                    if *key == from_key {
                        *key = to_key.clone();
                    }
                }
            }
        } else if let Some(old) = self.ram.remove(&to_key) {
            self.used -= old.data.len();
        }
        Ok(())
    }
}

impl TieredFs {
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
        self.open_inner(path, flags, reserve)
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

    fn open_inner(
        &mut self,
        path: &Path,
        flags: OpenFlags,
        reserve: impl FnMut(&mut Vec<u8>, usize) -> Result<(), ()>,
    ) -> Result<Handle, VfsError> {
        let key = key_of(path);
        // A mutating open (truncate of an existing file, create of an
        // absent one) must be refused AT OPEN on a read-only volume — the
        // boot gate checks exactly this — so probe writability first and
        // propagate the refusal instead of accepting the mutation into RAM.
        if flags.truncate {
            self.ensure_writable()?;
        }
        if self.ram.contains_key(&key) {
            let tick = self.bump_tick();
            let old_len = self.ram[&key].data.len();
            let f = self.ram.get_mut(&key).expect("cached");
            if flags.truncate {
                f.data.clear();
                f.dirty = true;
            }
            f.tick = tick;
            self.used = (self.used as isize + f.data.len() as isize - old_len as isize) as usize;
            let h = self.next_handle;
            self.next_handle += 1;
            self.handles.insert(h, TierHandle::Ram { key, pos: 0 });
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
                        self.cache_insert(key.clone(), Vec::new(), true)?;
                        let h = self.next_handle;
                        self.next_handle += 1;
                        self.handles.insert(h, TierHandle::Ram { key, pos: 0 });
                        return Ok(Handle(h));
                    }
                } else if let Ok(expected_len) = usize::try_from(len) {
                    if expected_len <= self.hot_max && self.ensure_room(expected_len).is_ok() {
                        if let Some(data) =
                            self.slurp_with_reserve(path, expected_len, reserve)?
                        {
                            if data.len() <= self.hot_max {
                                self.cache_insert(key.clone(), data, false)?;
                                let h = self.next_handle;
                                self.next_handle += 1;
                                self.handles.insert(h, TierHandle::Ram { key, pos: 0 });
                                return Ok(Handle(h));
                            }
                        }
                    }
                }
                // Too big to cache, no room, or slurp reservation refused:
                // passthrough disk handle.
                let h = self.disk.open(path, flags)?;
                let th = self.next_handle;
                self.next_handle += 1;
                self.handles.insert(th, TierHandle::Disk { h, pos: 0 });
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
                self.cache_insert(key.clone(), Vec::new(), true)?;
                let h = self.next_handle;
                self.next_handle += 1;
                self.handles.insert(h, TierHandle::Ram { key, pos: 0 });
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
        let Some(mut th) = self.handles.remove(&handle.0) else {
            return Err(VfsError::InvalidPath);
        };
        // NOTE: no early returns inside the match — the handle must be
        // re-inserted on EVERY path, or a rejected op would orphan it.
        let r = match &mut th {
            TierHandle::Ram { key, pos } => {
                let tick = self.bump_tick();
                let old_len = self.ram.get(key).map(|f| f.data.len()).unwrap_or(0);
                let delta = match self.ram.get_mut(key) {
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
                        match self.ensure_room(0) {
                            Ok(()) => Ok(buf.len()),
                            Err(e) => Err(e),
                        }
                    }
                    Err(e) => Err(e),
                }
            }
            TierHandle::Disk { h, .. } => match self.disk.write(*h, buf) {
                Ok(n) => Ok(n),
                Err(e) => Err(e),
            },
        };
        self.handles.insert(handle.0, th);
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
