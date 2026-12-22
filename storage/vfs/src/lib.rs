//! Phase 4 VFS core.
//!
//! The kernel VFS is the seam between syscalls and concrete filesystems. It
//! must be unit-testable on the host (Phase 4 gate: "VFS core"), so:
//!
//! - `Path` is a normalized, absolute path type (no `std::path` in the kernel).
//! - `FileSystem` is a plain trait; `MemFs` is the reference implementation
//!   used by tests; `aios-fatfs` implements the same trait over a block device.
//! - `MountTable` maps mount points (e.g. `/efi`, `/data`) to `Box<dyn
//!   FileSystem>` so the rest of the kernel never knows which FS it hit.
//!
//! Design note (ADR-0007): paths are plain byte strings freed from 8.3 on
//! every FS backend. FAT32 lowers names to 8.3 in its own layer.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

mod path_parse;

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// Errors every filesystem can raise; backends map their own errors into it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VfsError {
    NotFound,
    AlreadyExists,
    NotDir,
    NotFile,
    IsDir,
    InvalidPath,
    OutOfRange,
    ReadOnly,
    /// There is no room: the allocation scan ran to completion over a volume
    /// whose geometry is intact, and every cluster was already spoken for.
    ///
    /// Deliberately **not** [`Self::Io`]. "There is no room" and "the medium
    /// failed" are opposite diagnoses, and a caller handed the second for the
    /// first reports the wrong fault to its own reader -- which is how a
    /// nearly-full reused volume came to be described as "an unusable path"
    /// (`artifacts/workbuddy-storage-reuse-20261007`). A backend must only
    /// raise this when it has positively established exhaustion: a geometry
    /// it cannot trust, a FAT sector it could not read, and a device error
    /// are all [`Self::Io`], because none of them is a statement about free
    /// space.
    NoSpace,
    /// The caller-visible mutation was published, and reclaiming the space it
    /// released did not complete.
    ///
    /// Deliberately **not** [`Self::Io`], for the same reason [`Self::NoSpace`]
    /// is not: "the delete happened and leaked" and "the delete did not
    /// happen" are opposite facts, and a caller handed the second when the
    /// first is true tells its own reader the file is still there -- while a
    /// repeat attempt correctly answers [`Self::NotFound`]. A backend raises
    /// this only where the visible effect is already on the medium and a later
    /// reclaim step failed, so the cause underneath is always a device error
    /// on the allocation map.
    ///
    /// What is left behind is a leak, not a corruption: the stranded clusters
    /// are marked allocated but are referenced by no live entry, and the name
    /// is gone. It is deliberately not rolled back -- un-retiring the name to
    /// "undo" the delete would recreate the dangling visible reference the
    /// ordering rule exists to prevent. See
    /// `docs/STORAGE_CLEANUP_BOUNDARY.md`.
    CleanupFailed,
    Io,
    Unsupported,
    /// The operation is well-formed but not on this object: e.g. an exFAT
    /// rename of a directory into its own subtree, which would orphan it.
    InvalidInput,
    /// The named object has live open handles; the operation would strand
    /// them (e.g. renaming an open file, whose handle still names the old
    /// directory entry). Refuse instead of mutating under them.
    Busy,
    /// Kernel memory for path construction or lookup could not be reserved.
    AllocationRefused,
}

/// What kind of object a name/entry denotes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileType {
    File,
    Dir,
}

/// Metadata for one path (length + type). Timestamps are deferred to phase 6.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stat {
    pub len: u64,
    pub file_type: FileType,
}

/// A directory entry as returned by `read_dir`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    pub file_type: FileType,
    pub len: u64,
}

/// Opaque handle returned by `open`; owned by the calling layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Handle(pub u64);

/// Open mode flags. `Create` implies `Write`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenFlags {
    pub read: bool,
    pub write: bool,
    pub create: bool,
    pub truncate: bool,
}

impl OpenFlags {
    pub const READ: OpenFlags = OpenFlags {
        read: true,
        write: false,
        create: false,
        truncate: false,
    };
    pub const WRITE: OpenFlags = OpenFlags {
        read: false,
        write: true,
        create: false,
        truncate: false,
    };
    pub const READ_WRITE: OpenFlags = OpenFlags {
        read: true,
        write: true,
        create: false,
        truncate: false,
    };
    pub const CREATE: OpenFlags = OpenFlags {
        read: false,
        write: true,
        create: true,
        truncate: false,
    };
    pub const TRUNCATE: OpenFlags = OpenFlags {
        read: true,
        write: true,
        create: true,
        truncate: true,
    };
}

/// Seek anchors for `FileSystem::seek`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeekFrom {
    Start(u64),
    Current(i64),
    End(i64),
}

/// The kernel-side filesystem contract. No timestamps, no async: phase 4 is
/// synchronous block I/O through a CapabilityGate (ADR-0006).
pub trait FileSystem: Send {
    fn stat(&mut self, path: &Path) -> Result<Stat, VfsError>;
    fn open(&mut self, path: &Path, flags: OpenFlags) -> Result<Handle, VfsError>;
    fn read(&mut self, handle: Handle, buf: &mut [u8]) -> Result<usize, VfsError>;
    fn write(&mut self, handle: Handle, buf: &[u8]) -> Result<usize, VfsError>;
    fn seek(&mut self, handle: Handle, pos: SeekFrom) -> Result<u64, VfsError>;
    /// Close `handle` and flush whatever metadata the implementation
    /// batches until close (FAT32's FSInfo hints, for `FatFilesystem`).
    /// The handle is retired from this filesystem's own open-handle table
    /// unconditionally -- `Err` reports that the flush itself failed, not
    /// that the handle survived; a caller must not retry close on it.
    /// (C6 correctness checkpoint: this used to return `()`, discarding
    /// `FatFilesystem::close`'s internal flush error with `let _ =` --
    /// the only reporting path for a real close-time flush failure, all
    /// the way from here through `kernel/src/fileio.rs::close` and
    /// `proc::close_handle`, was silently absent. See
    /// docs/CLAUDE_C6_CORRECTNESS_CHECKPOINT.md.)
    fn close(&mut self, handle: Handle) -> Result<(), VfsError>;
    fn create_dir(&mut self, path: &Path) -> Result<(), VfsError>;
    fn read_dir(&mut self, path: &Path) -> Result<Vec<DirEntry>, VfsError>;
    fn remove(&mut self, path: &Path) -> Result<(), VfsError>;
    /// Rename `from` to `to`, replacing `to` if a non-directory already sits
    /// there. Backends that support it publish the new name before unlinking
    /// the old one, so a crash in between leaves the object visible under
    /// both names — never lost, never half-written at `to`. Backends without
    /// rename keep this default.
    fn rename(&mut self, from: &Path, to: &Path) -> Result<(), VfsError> {
        let _ = (from, to);
        Err(VfsError::Unsupported)
    }

    /// Drop the filesystem's RAM cache (STORAGE-2's tier): dirty entries are
    /// written back first, then the cache is cleared. Default no-op for
    /// filesystems without a RAM tier.
    fn flush_cache(&mut self) -> Result<(), VfsError> {
        Ok(())
    }
}

/// A normalized absolute path.
///
/// Rules: components are non-empty; `.` is dropped; `..` pops the previous
/// component (never above root). Stored as the raw bytes without a leading
/// slash, so `/` is `Path::root()` (empty interior).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Path {
    inner: String,
}

impl Path {
    /// The root path `/`.
    pub fn root() -> Self {
        Path {
            inner: String::new(),
        }
    }

    /// Parse and normalize a slash-separated path. A leading `/` marks an
    /// absolute path, but any input is normalized (relative input matches the
    /// kernel VFS root convention).
    pub fn parse(input: &str) -> Result<Self, VfsError> {
        Ok(Path {
            inner: path_parse::parse(input)?,
        })
    }

    /// Parent directory of this path; root has no parent.
    pub fn parent(&self) -> Option<Path> {
        match self.inner.rfind('/') {
            Some(idx) => Some(Path {
                inner: self.inner[..idx].to_string(),
            }),
            None => {
                if self.inner.is_empty() {
                    None
                } else {
                    Some(Path::root())
                }
            }
        }
    }

    /// Final component (file/dir name).
    pub fn file_name(&self) -> Option<&str> {
        match self.inner.rfind('/') {
            Some(idx) => Some(&self.inner[idx + 1..]),
            None => {
                if self.inner.is_empty() {
                    None
                } else {
                    Some(&self.inner[..])
                }
            }
        }
    }

    pub fn is_root(&self) -> bool {
        self.inner.is_empty()
    }

    /// Components from root outward, e.g. `/a/b` -> ["a", "b"]; root -> [].
    pub fn components(&self) -> alloc::vec::IntoIter<&str> {
        if self.inner.is_empty() {
            Vec::new().into_iter()
        } else {
            self.inner.split('/').collect::<Vec<_>>().into_iter()
        }
    }

    /// Join `child` onto this directory path.
    pub fn join(&self, child: &str) -> Path {
        let child = child.trim_matches('/');
        if self.is_root() {
            Path {
                inner: child.to_string(),
            }
        } else {
            Path {
                inner: format!("{}/{}", self.inner, child),
            }
        }
    }

    /// True when `other` lies strictly below `self` (mount-point qualifier).
    pub fn is_prefix_of(&self, other: &Path) -> bool {
        if self.is_root() {
            return !other.is_root();
        }
        other
            .inner
            .strip_prefix(&self.inner)
            .map(|rest| rest.starts_with('/'))
            .unwrap_or(false)
    }

    /// The component string without leading slash (used by mount resolution).
    pub fn as_display(&self) -> &str {
        &self.inner
    }
}

impl core::fmt::Display for Path {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "/{}", self.inner)
    }
}

/// Identity of the filesystem that minted an open handle. Cloning it does
/// not allocate. Tokens never recycle, including across different mount tables.
/// Exhaustion refuses a new mount instead of aliasing a stale close route.
#[derive(Clone, PartialEq, Eq)]
pub struct CloseRoute(u64);

impl CloseRoute {
    fn try_new() -> Result<Self, VfsError> {
        static NEXT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);
        Self::try_new_with_counter(&NEXT)
    }

    fn try_new_with_counter(next: &core::sync::atomic::AtomicU64) -> Result<Self, VfsError> {
        use core::sync::atomic::Ordering;
        next.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| value.checked_add(1))
            .map(Self)
            .map_err(|_| VfsError::AllocationRefused)
    }
}

/// A resolved lookup: the owning FS plus the path relative to its root.
pub struct Resolved<'a> {
    pub fs: &'a mut dyn FileSystem,
    pub sub: Path,
    pub close_route: CloseRoute,
}

/// Maps absolute mount points to filesystems.
///
/// Handle spaces are **per filesystem, not system-wide.** `alloc_handle`
/// below is the shared space, and nothing uses it: no `FileSystem`
/// implementation can reach a `MountTable` from inside `open`, and no caller
/// outside this file's own tests has ever called it. `FatFilesystem` numbers
/// its own handles from 1, so two mounted FAT volumes each have a live
/// `Handle(1)` naming unrelated files. A layer that stores a `Handle` across
/// calls — `kernel/src/fileio.rs` does — is therefore pinning it to the
/// instance that minted it, and must not apply it to whichever filesystem
/// `resolve` happens to name later.
pub struct MountTable {
    mounts: Vec<(String, Box<dyn FileSystem>, CloseRoute)>,
    next_handle: u64,
}

/// Admitted mount bookkeeping, held exclusively until publication or cancellation.
/// Prepare this before opening a filesystem whose constructor can write a device.
/// Dropping it preserves all mounts and close routes. Reserved capacity may remain,
/// and its unused close-route identity is never recycled.
pub struct MountReservation<'a> {
    table: &'a mut MountTable,
    key: String,
    route: CloseRoute,
}

impl MountReservation<'_> {
    /// Replace the mount exactly once, using only the key, slot and route already
    /// admitted. Consuming the reservation releases the exclusive table borrow.
    /// Mount bookkeeping cannot allocate or refuse here; a replaced filesystem's
    /// destructor still belongs to that filesystem.
    pub fn publish(self, fs: Box<dyn FileSystem>) {
        let Self { table, key, route } = self;
        table.mounts.retain(|(k, _, _)| *k != key);
        table.mounts.push((key, fs, route));
    }
}

impl MountTable {
    pub fn new() -> Self {
        Self {
            mounts: Vec::new(),
            next_handle: 1,
        }
    }

    /// Mount `fs` at `point` (e.g. `/data`), replacing any previous mount.
    /// Refusal drops the supplied filesystem and leaves existing mounts intact.
    pub fn mount(&mut self, point: &Path, fs: Box<dyn FileSystem>) -> Result<(), VfsError> {
        self.mount_with_admission(point, fs,
            |key, count| key.try_reserve_exact(count).map_err(|_| VfsError::AllocationRefused),
            |slots, count| slots.try_reserve(count).map_err(|_| VfsError::AllocationRefused),
            CloseRoute::try_new)
    }

    /// Reserve a mount key, table slot and fresh close route without publishing.
    /// Call before any filesystem open/repair that may write a device. The token
    /// holds an exclusive table borrow so no intervening mount can consume its
    /// slot. Failure preserves existing mounts; cancellation does the same.
    pub fn prepare_mount(&mut self, point: &Path) -> Result<MountReservation<'_>, VfsError> {
        self.prepare_mount_with_admission(point,
            |key, count| key.try_reserve_exact(count).map_err(|_| VfsError::AllocationRefused),
            |slots, count| slots.try_reserve(count).map_err(|_| VfsError::AllocationRefused),
            CloseRoute::try_new)
    }

    fn mount_with_admission(
        &mut self,
        point: &Path,
        fs: Box<dyn FileSystem>,
        reserve_key: impl FnMut(&mut String, usize) -> Result<(), VfsError>,
        reserve_slot: impl FnMut(&mut Vec<(String, Box<dyn FileSystem>, CloseRoute)>, usize)
            -> Result<(), VfsError>,
        identity: impl FnMut() -> Result<CloseRoute, VfsError>,
    ) -> Result<(), VfsError> {
        self.prepare_mount_with_admission(point, reserve_key, reserve_slot, identity)?.publish(fs);
        Ok(())
    }

    // Both public entry points use this exact admission transaction. Host tests
    // inject refusal at each step, before any filesystem is opened or published.
    fn prepare_mount_with_admission(
        &mut self,
        point: &Path,
        mut reserve_key: impl FnMut(&mut String, usize) -> Result<(), VfsError>,
        mut reserve_slot: impl FnMut(&mut Vec<(String, Box<dyn FileSystem>, CloseRoute)>, usize)
            -> Result<(), VfsError>,
        mut identity: impl FnMut() -> Result<CloseRoute, VfsError>,
    ) -> Result<MountReservation<'_>, VfsError> {
        let mut key = String::new();
        reserve_key(&mut key, point.as_display().len())?;
        if key.capacity() < point.as_display().len() {
            return Err(VfsError::AllocationRefused);
        }
        key.push_str(point.as_display());
        reserve_slot(&mut self.mounts, 1)?;
        if self.mounts.len() == self.mounts.capacity() {
            return Err(VfsError::AllocationRefused);
        }
        let route = identity()?;
        Ok(MountReservation { table: self, key, route })
    }

    pub fn unmount(&mut self, point: &Path) -> bool {
        let key = point.as_display().to_string();
        let before = self.mounts.len();
        self.mounts.retain(|(k, _, _)| *k != key);
        self.mounts.len() != before
    }

    /// Remove and return the filesystem mounted at `point` (unmount gives
    /// it back to the caller instead of dropping it).
    pub fn take(&mut self, point: &Path) -> Option<Box<dyn FileSystem>> {
        let key = point.as_display().to_string();
        let i = self.mounts.iter().position(|(k, _, _)| *k == key)?;
        Some(self.mounts.remove(i).1)
    }

    /// Allocate a handle from this table's own counter.
    ///
    /// Inert: zero callers in the tree outside this crate's unit test, and
    /// unreachable from a `FileSystem`, which never sees a `&mut MountTable`
    /// when it mints the handle it returns. Naming it "system-unique" would
    /// be the claim the `MountTable` doc above exists to retract.
    pub fn alloc_handle(&mut self) -> Handle {
        let h = Handle(self.next_handle);
        self.next_handle = self.next_handle.wrapping_add(1);
        h
    }

    /// Candidate mount indices, deepest first with mount-table order for ties.
    fn candidates(
        &self,
        path: &Path,
        parse: &mut impl FnMut(&str) -> Result<Path, VfsError>,
        reserve: &mut impl FnMut(&mut Vec<usize>, usize) -> Result<(), VfsError>,
    ) -> Result<Vec<usize>, VfsError> {
        let mut indices = Vec::new();
        for (i, (key, _, _)) in self.mounts.iter().enumerate() {
            let mp = path_parse::root_on_invalid(parse(key), Path::root)?;
            let fits = key.is_empty() || mp.is_prefix_of(path) || mp == *path;
            if fits {
                reserve(&mut indices, 1)?;
                indices.push(i);
            }
        }
        // The old stable length sort kept table order for equal lengths.
        // An explicit index tie-break preserves that order without sort scratch.
        indices.sort_unstable_by_key(|i| (core::cmp::Reverse(self.mounts[*i].0.len()), *i));
        Ok(indices)
    }

    fn sub_path(
        path: &Path,
        key: &str,
        parse: &mut impl FnMut(&str) -> Result<Path, VfsError>,
    ) -> Result<Path, VfsError> {
        if key.is_empty() {
            parse(path.as_display())
        } else {
            path_parse::root_on_invalid(parse(&path.as_display()[key.len()..]), Path::root)
        }
    }

    /// Resolve a system path to `(fs, subpath)`.
    ///
    /// Mounts are probed deepest-first; the first whose filesystem can serve
    /// the (sub)path wins. If none can, the deepest prefix mount is used so
    /// that creates land in the most specific filesystem.
    pub fn resolve(&mut self, path: &Path) -> Result<Resolved<'_>, VfsError> {
        self.resolve_with_parse(path, Path::parse)
    }

    // Public resolution always uses Path::parse. A parser operation lets host
    // tests refuse storage inside this same candidate/subpath control flow.
    fn resolve_with_parse(
        &mut self,
        path: &Path,
        mut parse: impl FnMut(&str) -> Result<Path, VfsError>,
    ) -> Result<Resolved<'_>, VfsError> {
        self.resolve_with_storage(path, &mut parse, |indices, additional| {
            indices.try_reserve(additional).map_err(|_| VfsError::AllocationRefused)
        })
    }

    // Every successful reservation must cover len + additional before push.
    fn resolve_with_storage(
        &mut self,
        path: &Path,
        mut parse: impl FnMut(&str) -> Result<Path, VfsError>,
        mut reserve: impl FnMut(&mut Vec<usize>, usize) -> Result<(), VfsError>,
    ) -> Result<Resolved<'_>, VfsError> {
        let order = self.candidates(path, &mut parse, &mut reserve)?;
        let mut default: Option<(usize, Path)> = None;
        for i in &order {
            let key = &self.mounts.get(*i).ok_or(VfsError::NotFound)?.0;
            let sub = Self::sub_path(path, key, &mut parse)?;
            let slot = self.mounts.get_mut(*i).ok_or(VfsError::NotFound)?;
            let fs = &mut slot.1;
            let fs: &mut dyn FileSystem = &mut **fs;
            if fs.stat(&sub).is_ok() {
                let slot = self.mounts.get_mut(*i).ok_or(VfsError::NotFound)?;
                let close_route = slot.2.clone();
                let fs = &mut slot.1;
                let fs: &mut dyn FileSystem = &mut **fs;
                return Ok(Resolved { fs, sub, close_route });
            }
            if default.is_none() {
                default = Some((*i, sub));
            }
        }
        let (i, sub) = default.ok_or(VfsError::NotFound)?;
        let slot = self.mounts.get_mut(i).ok_or(VfsError::NotFound)?;
        let close_route = slot.2.clone();
        let fs: &mut dyn FileSystem = &mut *slot.1;
        Ok(Resolved { fs, sub, close_route })
    }

    /// Close on the minting filesystem without parsing a path, probing
    /// metadata or allocating a candidate list. Backend close/flush may still
    /// allocate. Missing identities refuse instead of closing a foreign handle.
    pub fn close_routed(&mut self, route: &CloseRoute, handle: Handle) -> Result<(), VfsError> {
        let slot = self.mounts.iter_mut()
            .find(|(_, _, candidate)| candidate.0 == route.0)
            .ok_or(VfsError::NotFound)?;
        slot.1.close(handle)
    }

    /// Number of mount points (tests).
    pub fn mounts_len(&self) -> usize {
        self.mounts.len()
    }
}

impl Default for MountTable {
    fn default() -> Self {
        Self::new()
    }
}

/// In-memory filesystem: the reference `FileSystem` implementation and the
/// test double for mount-table logic.
#[derive(Default)]
pub struct MemFs {
    dirs: BTreeMap<String, ()>,
    files: BTreeMap<String, Vec<u8>>,
    handles: BTreeMap<u64, (String, u64)>,
    next_handle: u64,
}

fn key_of(path: &Path) -> String {
    path.as_display().to_string()
}

impl MemFs {
    pub fn new() -> Self {
        let mut fs = Self::default();
        fs.dirs.insert(String::new(), ()); // root
        fs
    }
}

impl FileSystem for MemFs {
    fn stat(&mut self, path: &Path) -> Result<Stat, VfsError> {
        let k = key_of(path);
        if self.dirs.contains_key(&k) {
            return Ok(Stat {
                len: 0,
                file_type: FileType::Dir,
            });
        }
        if let Some(data) = self.files.get(&k) {
            return Ok(Stat {
                len: data.len() as u64,
                file_type: FileType::File,
            });
        }
        Err(VfsError::NotFound)
    }

    fn open(&mut self, path: &Path, flags: OpenFlags) -> Result<Handle, VfsError> {
        let k = key_of(path);
        if self.dirs.contains_key(&k) {
            return Err(VfsError::IsDir);
        }
        if flags.create && !self.files.contains_key(&k) {
            let parent = path.parent().ok_or(VfsError::NotFound)?;
            if !self.dirs.contains_key(&key_of(&parent)) {
                return Err(VfsError::NotFound);
            }
            self.files.insert(k.clone(), Vec::new());
        }
        let data = self.files.get_mut(&k).ok_or(VfsError::NotFound)?;
        if flags.truncate {
            data.clear();
        }
        let h = self.next_handle;
        self.next_handle += 1;
        self.handles.insert(h, (k, 0));
        Ok(Handle(h))
    }

    fn read(&mut self, handle: Handle, buf: &mut [u8]) -> Result<usize, VfsError> {
        let (k, pos) = self
            .handles
            .get_mut(&handle.0)
            .ok_or(VfsError::InvalidPath)?;
        let data = self.files.get(k).ok_or(VfsError::NotFound)?;
        if *pos >= data.len() as u64 {
            return Ok(0);
        }
        let start = *pos as usize;
        let n = core::cmp::min(buf.len(), data.len() - start);
        buf[..n].copy_from_slice(&data[start..start + n]);
        *pos += n as u64;
        Ok(n)
    }

    fn write(&mut self, handle: Handle, buf: &[u8]) -> Result<usize, VfsError> {
        let (k, pos) = self
            .handles
            .get_mut(&handle.0)
            .ok_or(VfsError::InvalidPath)?;
        let data = self.files.get_mut(k).ok_or(VfsError::NotFound)?;
        let start = *pos as usize;
        if start + buf.len() > data.len() {
            data.resize(start + buf.len(), 0);
        }
        data[start..start + buf.len()].copy_from_slice(buf);
        *pos += buf.len() as u64;
        Ok(buf.len())
    }

    fn seek(&mut self, handle: Handle, pos: SeekFrom) -> Result<u64, VfsError> {
        let (k, cur) = self
            .handles
            .get_mut(&handle.0)
            .ok_or(VfsError::InvalidPath)?;
        let len = self
            .files
            .get(k)
            .map(|d| d.len() as i64)
            .ok_or(VfsError::NotFound)?;
        let next = match pos {
            SeekFrom::Start(p) => p as i64,
            SeekFrom::Current(d) => *cur as i64 + d,
            SeekFrom::End(d) => len + d,
        };
        if next < 0 {
            return Err(VfsError::OutOfRange);
        }
        *cur = next as u64;
        Ok(*cur)
    }

    fn close(&mut self, handle: Handle) -> Result<(), VfsError> {
        self.handles.remove(&handle.0);
        Ok(())
    }

    fn create_dir(&mut self, path: &Path) -> Result<(), VfsError> {
        let k = key_of(path);
        if self.dirs.contains_key(&k) || self.files.contains_key(&k) {
            return Err(VfsError::AlreadyExists);
        }
        let parent = path.parent().ok_or(VfsError::NotFound)?;
        if !self.dirs.contains_key(&key_of(&parent)) {
            return Err(VfsError::NotFound);
        }
        self.dirs.insert(k, ());
        Ok(())
    }

    fn read_dir(&mut self, path: &Path) -> Result<Vec<DirEntry>, VfsError> {
        let k = key_of(path);
        if !self.dirs.contains_key(&k) {
            return Err(VfsError::NotDir);
        }
        let prefix = if k.is_empty() {
            String::new()
        } else {
            format!("{}/", k)
        };
        let mut out = Vec::new();
        for d in self.dirs.keys() {
            if let Some(rest) = d.strip_prefix(&prefix) {
                if !rest.is_empty() && !rest.contains('/') {
                    out.push(DirEntry {
                        name: rest.to_string(),
                        file_type: FileType::Dir,
                        len: 0,
                    });
                }
            }
        }
        for (f, data) in &self.files {
            if let Some(rest) = f.strip_prefix(&prefix) {
                if !rest.is_empty() && !rest.contains('/') {
                    out.push(DirEntry {
                        name: rest.to_string(),
                        file_type: FileType::File,
                        len: data.len() as u64,
                    });
                }
            }
        }
        Ok(out)
    }

    fn remove(&mut self, path: &Path) -> Result<(), VfsError> {
        let k = key_of(path);
        if self.dirs.remove(&k).is_some() {
            return Ok(());
        }
        if self.files.remove(&k).is_some() {
            return Ok(());
        }
        Err(VfsError::NotFound)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Path {
        Path::parse(s).unwrap()
    }

    #[test]
    fn path_normalization() {
        assert_eq!(p("/"), Path::root());
        assert_eq!(p("/a/b").as_display(), "a/b");
        assert_eq!(p("//a//b/").as_display(), "a/b");
        assert_eq!(p("/a/./b").as_display(), "a/b");
        assert_eq!(p("/a/../").as_display(), "");
        assert!(Path::parse("/../").is_err());
        assert_eq!(p("a/b").as_display(), "a/b");
    }

    #[test]
    fn path_relationships() {
        let a = p("/a/b");
        assert_eq!(a.parent(), Some(p("/a")));
        assert_eq!(p("/a").parent(), Some(Path::root()));
        assert_eq!(Path::root().parent(), None);
        assert_eq!(a.file_name(), Some("b"));
        assert_eq!(a.join("c").as_display(), "a/b/c");
        assert_eq!(Path::root().join("x").as_display(), "x");
        assert!(p("/a").is_prefix_of(&a));
        assert!(!p("/ab").is_prefix_of(&a));
        assert!(!a.is_prefix_of(&p("/a")));
    }

    #[test]
    fn memfs_directory_file_lifecycle() {
        let mut fs = MemFs::new();
        fs.create_dir(&p("/usr")).unwrap();
        fs.create_dir(&p("/usr/share")).unwrap();
        assert_eq!(
            fs.create_dir(&p("/usr/share")).unwrap_err(),
            VfsError::AlreadyExists
        );
        assert!(fs.stat(&p("/usr")).unwrap().file_type == FileType::Dir);

        let h = fs
            .open(&p("/usr/share/notes.txt"), OpenFlags::CREATE)
            .unwrap();
        fs.write(h, b"hello").unwrap();
        fs.close(h).expect("close() on a memfs cannot fail");

        let st = fs.stat(&p("/usr/share/notes.txt")).unwrap();
        assert_eq!(st.len, 5);
        assert_eq!(st.file_type, FileType::File);

        let mut buf = [0u8; 5];
        let h = fs
            .open(&p("/usr/share/notes.txt"), OpenFlags::READ)
            .unwrap();
        fs.seek(h, SeekFrom::Start(0)).unwrap();
        assert_eq!(fs.read(h, &mut buf).unwrap(), 5);
        fs.close(h).expect("close() on a memfs cannot fail");
        assert_eq!(&buf, b"hello");
    }

    #[test]
    fn memfs_seek_and_write_at_position() {
        let mut fs = MemFs::new();
        let h = fs.open(&p("/f"), OpenFlags::CREATE).unwrap();
        fs.write(h, b"abcdef").unwrap();
        fs.seek(h, SeekFrom::End(-3)).unwrap(); // position 3 ('d')
        fs.write(h, b"XY").unwrap();
        fs.close(h).expect("close() on a memfs cannot fail");

        let mut buf = [0u8; 6];
        let h = fs.open(&p("/f"), OpenFlags::READ).unwrap();
        assert_eq!(fs.read(h, &mut buf).unwrap(), 6);
        fs.close(h).expect("close() on a memfs cannot fail");
        assert_eq!(&buf, b"abcXYf");
    }

    #[test]
    fn memfs_append_grows_through_sparse_resize() {
        let mut fs = MemFs::new();
        let h = fs.open(&p("/log"), OpenFlags::CREATE).unwrap();
        fs.write(h, b"AAA").unwrap();
        fs.seek(h, SeekFrom::Start(100)).unwrap();
        fs.write(h, b"BBB").unwrap();
        fs.close(h).expect("close() on a memfs cannot fail");
        assert_eq!(fs.stat(&p("/log")).unwrap().len, 103);

        let h = fs.open(&p("/log"), OpenFlags::READ).unwrap();
        let mut buf = [0u8; 103];
        fs.seek(h, SeekFrom::Start(0)).unwrap();
        fs.read(h, &mut buf).unwrap();
        fs.close(h).expect("close() on a memfs cannot fail");
        assert_eq!(&buf[0..3], b"AAA");
        assert_eq!(&buf[100..103], b"BBB");
        assert!(buf[3..100].iter().all(|&b| b == 0));
    }

    #[test]
    fn memfs_read_dir_scoping() {
        let mut fs = MemFs::new();
        fs.create_dir(&p("/base")).unwrap();
        fs.create_dir(&p("/base/a")).unwrap();
        fs.create_dir(&p("/base/b")).unwrap();
        let h = fs.open(&p("/base/a/one.txt"), OpenFlags::CREATE).unwrap();
        fs.write(h, b"1").unwrap();
        fs.close(h).expect("close() on a memfs cannot fail");
        fs.open(&p("/base/two.log"), OpenFlags::CREATE).unwrap();

        let entries = fs.read_dir(&p("/base")).unwrap();
        let mut names: Vec<_> = entries.iter().map(|e| e.name.clone()).collect();
        names.sort();
        assert_eq!(
            names,
            vec!["a".to_string(), "b".to_string(), "two.log".to_string()]
        );
    }

    #[test]
    fn memfs_remove_and_errors() {
        let mut fs = MemFs::new();
        assert_eq!(fs.remove(&p("/ghost")), Err(VfsError::NotFound));
        let h = fs.open(&p("/d"), OpenFlags::CREATE).unwrap();
        fs.write(h, b"x").unwrap();
        fs.close(h).expect("close() on a memfs cannot fail");
        fs.remove(&p("/d")).unwrap();
        assert_eq!(fs.stat(&p("/d")), Err(VfsError::NotFound));
        // create must fail when parent missing
        assert_eq!(
            fs.open(&p("/nope/x"), OpenFlags::CREATE),
            Err(VfsError::NotFound)
        );
        // recreate after delete
        assert!(fs.open(&p("/d"), OpenFlags::CREATE).is_ok());
    }

    #[test]
    fn mount_table_resolution_and_prefix_priority() {
        let mut mt = MountTable::new();

        let mut rootfs = MemFs::new();
        rootfs.create_dir(&p("/data")).unwrap();
        let h = rootfs
            .open(&p("/data/root.txt"), OpenFlags::CREATE)
            .unwrap();
        rootfs.write(h, b"R").unwrap();
        rootfs.close(h).expect("close() on a memfs cannot fail");
        mt.mount(&Path::root(), Box::new(rootfs)).unwrap();

        let mut datafs = MemFs::new();
        let h = datafs.open(&p("/inner.txt"), OpenFlags::CREATE).unwrap();
        datafs.write(h, b"D").unwrap();
        datafs.close(h).expect("close() on a memfs cannot fail");
        mt.mount(&p("/data"), Box::new(datafs)).unwrap();
        assert_eq!(mt.mounts_len(), 2);

        // deepest mount wins: /data/inner.txt -> data FS, sub "inner.txt"
        let sub = mt.resolve(&p("/data/inner.txt")).unwrap().sub;
        assert_eq!(sub.as_display(), "inner.txt");

        // /data/root.txt falls through to the root FS (data FS has no such file)
        let (fs, sub) = {
            let r = mt.resolve(&p("/data/root.txt")).unwrap();
            (r.fs, r.sub)
        };
        assert_eq!(fs.stat(&sub).unwrap().len, 1);

        // unmount flips resolution back to the root mount
        assert!(mt.unmount(&p("/data")));
        assert!(!mt.unmount(&p("/data")));
        let sub = mt.resolve(&p("/data/root.txt")).unwrap().sub;
        assert_eq!(sub.as_display(), "data/root.txt");
    }

    #[test]
    fn mount_table_handle_space_unique() {
        let mut mt = MountTable::new();
        mt.mount(&Path::root(), Box::new(MemFs::new())).unwrap();
        let h1 = mt.alloc_handle();
        let h2 = mt.alloc_handle();
        assert_ne!(h1, h2);
        assert_ne!(h1.0, 0);
    }
}
