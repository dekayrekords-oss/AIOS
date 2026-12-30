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
        let key = point.as_display();
        let i = self.mounts.iter().position(|(k, _, _)| k.as_str() == key)?;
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

/// A sealed, single-root VFS service. This adapter owns its case-sensitive
/// MemFs outright. It never tries another mount on a lookup failure.
/// The supervisor owns Broker, the authenticated IPC adapter owns Channel,
/// and the application protocol gets only a Request and its exact grant IDs.
/// No client-supplied field establishes the calling identity or time.
pub mod selected {
    use super::{CloseRoute, FileSystem, MemFs, OpenFlags, Path};
    use alloc::{collections::BTreeMap, string::{String, ToString}, vec::Vec};

    pub const MAX_FILE: usize = 65_536;
    pub const MAX_ENTRIES: usize = 128;
    pub const MAX_PAGE: usize = 16;
    const MAX_CLIENTS: usize = 32;
    const MAX_GRANTS: usize = 128;
    const HISTORY: usize = 32;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Fault {
        Invalid, Denied, ReadOnly, Missing, Conflict, Expired, Stale,
        Capacity, Cancelled, Exhausted, Io, NotDurable,
    }
    type Result<T> = core::result::Result<T, Fault>;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Right { List, Read, Replace, Create }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Source { DesktopSelection, ProcessText, Assistant, Forwarded }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Subject {
        pub user: u64,
        /// A kernel process identity that includes its generation.
        pub process: u64,
        pub service: u32,
        pub epoch: u16,
    }

    /// Created only by a trusted bind. Never deserialize this from IPC.
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub struct Channel {
        mount: u64,
        ticket: u64,
        subject: Subject,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Grant(u64, u64);

    /// Monotonic, non-reusable object and content identities under exclusive
    /// ownership. Byte equality is also checked on independent readback.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Revision {
        mount: u64,
        object: u64,
        edition: u64,
        pub bytes: usize,
    }

    impl Revision {
        /// Use for selection continuity only. Opening and saving always check
        /// the entire revision, including its edition, at the point of use.
        pub fn same_object(self, other: Self) -> bool {
            self.mount == other.mount && self.object == other.object
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Folder {
        pub volume: u64,
        pub name: String,
        pub version: Revision,
        pub read_only: bool,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Entry {
        pub name: String,
        pub revision: Revision,
        pub read_only: bool,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Cursor {
        token: Grant,
        directory: Revision,
        index: usize,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Page {
        pub entries: Vec<Entry>,
        pub more: Option<Cursor>,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Document {
        pub revision: Revision,
        pub read_only: bool,
        pub bytes: Vec<u8>,
    }

    /// Trusted UI must render this exact card before approval. An edit or
    /// replay of the display record never changes what the broker authorizes.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Card {
        ticket: u64,
        mount: u64,
        pub recipient: Subject,
        pub right: Right,
        pub volume: u64,
        pub folder: String,
        /// None denotes the folder itself, never a caller-selected wildcard.
        pub leaf: Option<String>,
        pub selected: Option<Revision>,
        pub read_only: bool,
        pub expires: u64,
    }

    #[derive(Clone)]
    struct Offer {
        card: Card,
        owner: Channel,
        // A bounded, service-private byte witness. This is stronger than
        // relying on a modification time, size or short digest. A Replace
        // grant never exposes this snapshot to its client.
        original: Option<Vec<u8>>,
        directory: Revision,
        // An optional child selection can never outlive its listing.
        listed_by: Option<Grant>,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Action { Choose, Approve, List, Read, Save, Revoke, Detach }

    /// No paths, names, contents, handles, user IDs or raw backend errors.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Audit {
        pub action: Action,
        pub error: Option<Fault>,
    }

    pub struct Broker {
        fs: MemFs,
        folder: String,
        volume: u64,
        mount: u64,
        now: u64,
        serial: u64,
        directory: Revision,
        read_only: bool,
        retired: bool,
        clients: Vec<Channel>,
        files: BTreeMap<String, Revision>,
        chooser: Option<Offer>,
        grants: BTreeMap<u64, Offer>,
        trail: [Option<Audit>; HISTORY],
        next: usize,
    }

    pub struct Request<'a> {
        broker: &'a mut Broker,
        caller: Channel,
    }

    /// Minimal application endpoint for a document viewer or local indexer.
    /// It has no chooser, write right, directory enumeration or raw broker.
    pub struct Reader<'a>(Request<'a>);

    impl<'a> Request<'a> {
        pub fn into_reader(self) -> Reader<'a> { Reader(self) }
    }

    impl Reader<'_> {
        pub fn selected(&self, id: Grant) -> Result<Card> {
            self.0.describe(id, Right::Read)
        }

        pub fn read(&mut self, id: Grant, expected: Revision,
                    cancel: impl FnMut() -> bool) -> Result<Document> {
            self.0.read(id, expected, 128, cancel)
        }
    }

    fn name(raw: &[u8], prefix: usize) -> Result<&str> {
        if raw.is_empty() || raw.len() > 255usize.saturating_sub(prefix) {
            return Err(Fault::Invalid);
        }
        let s = core::str::from_utf8(raw).map_err(|_| Fault::Invalid)?;
        // MemFs is byte-exact. No FAT aliases, links or normalization.
        if matches!(s, "." | "..") || s.trim() != s || s.ends_with('.')
            || s.chars().any(|c| c.is_control() || matches!(
                c, '/' | '\\' | ':' | '\u{061c}' | '\u{200b}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}'
            ))
        {
            return Err(Fault::Invalid);
        }
        Ok(s)
    }

    impl Broker {
        /// Every construction, including a reconnect to the same named
        /// volume, gets an independently allocated non-wrapping namespace.
        pub fn new(volume: u64, folder: &[u8]) -> Result<Self> {
            if volume == 0 { return Err(Fault::Invalid); }
            let folder = name(folder, 2)?.to_string();
            let mount = CloseRoute::try_new().map_err(|_| Fault::Exhausted)?.0;
            Ok(Self {
                fs: MemFs::new(), folder, volume, mount, now: 0, serial: 1,
                directory: Revision { mount, object: 1, edition: 1, bytes: 0 },
                read_only: false, retired: false, clients: Vec::new(),
                files: BTreeMap::new(), chooser: None, grants: BTreeMap::new(),
                trail: [None; HISTORY], next: 0,
            })
        }

        /// Supervisory mount path. Construct a fresh authority namespace
        /// from validated stable objects. Do not restore a client, stamp or grant.
        pub fn from_records(volume:u64, folder:&[u8],
                            items:impl IntoIterator<Item=(String,Vec<u8>)>) -> Result<Self> {
            let mut root=Self::new(volume,folder)?;
            for (leaf,bytes) in items {
                name(leaf.as_bytes(),root.folder.len()+2)?;
                if bytes.len()>MAX_FILE || root.files.len()>=MAX_ENTRIES {return Err(Fault::Capacity);}
                if root.files.contains_key(&leaf) {return Err(Fault::Conflict);}
                let edition=root.ticket()?;
                let item=Revision{mount:root.mount,object:edition,edition,bytes:bytes.len()};
                root.fs.files.insert(leaf.clone(),bytes);
                root.files.insert(leaf,item);
                root.directory.edition=edition;
            }
            Ok(root)
        }

        fn ticket(&mut self) -> Result<u64> {
            self.serial = self.serial.checked_add(1).ok_or(Fault::Exhausted)?;
            Ok(self.serial)
        }

        fn audit<T>(&mut self, action: Action, out: Result<T>) -> Result<T> {
            self.trail[self.next] = Some(Audit { action, error: out.as_ref().err().copied() });
            self.next = (self.next + 1) % HISTORY;
            out
        }

        pub fn recent(&self) -> impl Iterator<Item = Audit> + '_ {
            (0..HISTORY).filter_map(move |i| self.trail[(self.next + HISTORY - i - 1) % HISTORY])
        }

        fn validate(&self, caller: Channel) -> Result<()> {
            if self.retired || caller.mount != self.mount || !self.clients.contains(&caller) {
                return Err(Fault::Denied);
            }
            Ok(())
        }

        /// Called by the trusted supervisor only after checking live kernel
        /// identity and service registration. Reuse requires an explicit exit.
        pub fn bind(&mut self, id: Subject) -> Result<Channel> {
            if self.retired || id.user == 0 || id.process == 0 || id.service == 0 || id.epoch == 0
                || self.clients.iter().any(|x| x.subject.process == id.process)
            {
                return Err(Fault::Denied);
            }
            if self.clients.len() >= MAX_CLIENTS { return Err(Fault::Capacity); }
            let c = Channel { mount: self.mount, ticket: self.ticket()?, subject: id };
            self.clients.push(c);
            Ok(c)
        }

        pub fn request(&mut self, caller: Channel) -> Request<'_> {
            Request { broker: self, caller }
        }

        pub fn exit(&mut self, caller: Channel) {
            self.clients.retain(|x| *x != caller);
            self.grants.retain(|_, g| g.owner != caller);
            if self.chooser.as_ref().is_some_and(|p| p.owner == caller) {
                self.chooser = None;
            }
        }

        pub fn revoke_service(&mut self, service: u32, epoch: u16) {
            while let Some(c) = self.clients.iter().copied().find(|c|
                c.subject.service == service && c.subject.epoch == epoch
            ) {
                self.exit(c);
            }
        }

        /// Required before a route change, media swap or namespace reuse.
        /// A retired instance can never be reactivated.
        pub fn detach(&mut self) {
            self.retired = true;
            self.clients.clear();
            self.grants.clear();
            self.chooser = None;
            let _ = self.audit(Action::Detach, Ok(()));
        }

        pub fn set_read_only(&mut self, read_only: bool) {
            if self.read_only != read_only {
                self.read_only = read_only;
                self.grants.clear();
                self.chooser = None;
            }
        }

        pub fn advance(&mut self, tick: u64) -> Result<()> {
            if tick < self.now { return Err(Fault::Invalid); }
            self.now = tick;
            self.grants.retain(|_, g| tick < g.card.expires);
            if self.chooser.as_ref().is_some_and(|p| tick >= p.card.expires) {
                self.chooser = None;
            }
            Ok(())
        }

        fn check_offer(&self, p: &Offer) -> Result<()> {
            self.validate(p.owner)?;
            let c = &p.card;
            if c.recipient != p.owner.subject { return Err(Fault::Denied); }
            if self.now >= c.expires { return Err(Fault::Expired); }
            if c.mount != self.mount || c.volume != self.volume || c.folder != self.folder || c.read_only != self.read_only {
                return Err(Fault::Stale);
            }
            if self.read_only && matches!(c.right, Right::Replace | Right::Create) {
                return Err(Fault::ReadOnly);
            }
            if let Some(list) = p.listed_by {
                if !matches!(c.right, Right::Read | Right::Replace) {
                    return Err(Fault::Denied);
                }
                // The parent can only be a direct List grant. No recursion.
                let root = self.grants.get(&list.1).ok_or(Fault::Stale)?;
                if list.0 != self.mount || root.owner != p.owner || root.listed_by.is_some()
                    || root.card.right != Right::List || root.card.selected != Some(self.directory)
                    || p.directory != self.directory || root.card.expires < c.expires
                    || root.card.mount != self.mount || root.card.read_only != self.read_only {
                    return Err(Fault::Stale);
                }
            }
            if let Some(leaf) = &c.leaf {
                let found = self.files.get(leaf).copied();
                if found != c.selected { return Err(Fault::Conflict); }
                if c.right == Right::Create && p.directory != self.directory {
                    return Err(Fault::Conflict);
                }
            } else if c.right != Right::List || c.selected != Some(self.directory) {
                return Err(Fault::Stale);
            }
            Ok(())
        }

        /// Trusted chooser input is a leaf AND a separate explicit length.
        /// A listing row, command, model suggestion or helper is never a
        /// confirmation. The live desktop owner is independent of the client.
        pub fn present(
            &mut self, source: Source, desktop_user: u64, to: Channel, right: Right,
            leaf: &[u8], len: usize, expires: u64,
        ) -> Result<Card> {
            if source == Source::DesktopSelection {
                self.dismiss();
            }
            let out = (|| {
                self.validate(to)?;
                if source != Source::DesktopSelection || to.subject.user != desktop_user {
                    return Err(Fault::Denied);
                }
                if len != leaf.len() { return Err(Fault::Invalid); }
                if expires <= self.now { return Err(Fault::Expired); }
                if self.read_only && matches!(right, Right::Replace | Right::Create) {
                    return Err(Fault::ReadOnly);
                }
                let (leaf, selected) = if right == Right::List {
                    if len != 0 { return Err(Fault::Invalid); }
                    (None, Some(self.directory))
                } else {
                    let s = name(leaf, self.folder.len() + 2)?;
                    let selected = self.files.get(s).copied();
                    match (right, selected) {
                        (Right::Create, Some(_)) => return Err(Fault::Conflict),
                        (Right::Create, None) => {}
                        (_, None) => return Err(Fault::Missing),
                        _ => {}
                    }
                    (Some(s.to_string()), selected)
                };
                let original = match (&leaf, selected) {
                    (Some(key), Some(rev)) => {
                        let source = self.fs.files.get(key).ok_or(Fault::Io)?;
                        if source.len() != rev.bytes || source.len() > MAX_FILE {
                            return Err(Fault::Conflict);
                        }
                        let mut witness = Vec::new();
                        witness.try_reserve_exact(source.len()).map_err(|_| Fault::Capacity)?;
                        witness.extend_from_slice(source);
                        Some(witness)
                    }
                    _ => None,
                };
                let card = Card {
                    ticket: self.ticket()?, mount: self.mount, recipient: to.subject, right, volume: self.volume,
                    folder: self.folder.clone(), leaf, selected, read_only: self.read_only, expires,
                };
                self.chooser = Some(Offer {
                    card: card.clone(), owner: to, original,
                    directory: self.directory, listed_by: None,
                });
                Ok(card)
            })();
            self.audit(Action::Choose, out)
        }

        /// Trusted chooser entry, distinct from client Request. A displayed
        /// row must still match its live grant and full object revision.
        pub fn present_listed(
            &mut self, source: Source, user: u64, to: Channel, list: Grant, row: &Entry,
            right: Right, expires: u64,
        ) -> Result<Card> {
            if source != Source::DesktopSelection || user != to.subject.user {
                return self.audit(Action::Choose, Err(Fault::Denied));
            }
            self.dismiss();
            let valid = (|| {
                let parent = self.authorized(to, list, Right::List)?;
                if !matches!(right, Right::Read | Right::Replace)
                    || expires > parent.card.expires || row.read_only != self.read_only {
                    return Err(Fault::Denied);
                }
                if self.files.get(&row.name) != Some(&row.revision) {
                    return Err(Fault::Conflict);
                }
                Ok(())
            })();
            if let Err(e) = valid { return self.audit(Action::Choose, Err(e)); }
            let card = self.present(source, user, to, right, row.name.as_bytes(), row.name.len(), expires)?;
            self.chooser.as_mut().ok_or(Fault::Stale)?.listed_by = Some(list);
            Ok(card)
        }

        pub fn dismiss(&mut self) { self.chooser = None; }

        pub fn approve(&mut self, source: Source, desktop_user: u64, displayed: &Card) -> Result<Grant> {
            let out = (|| {
                if source != Source::DesktopSelection { return Err(Fault::Denied); }
                let offer = self.chooser.take().ok_or(Fault::Stale)?;
                if displayed != &offer.card || offer.owner.subject.user != desktop_user {
                    return Err(Fault::Denied);
                }
                self.check_offer(&offer)?;
                if self.grants.len() >= MAX_GRANTS { return Err(Fault::Capacity); }
                let ticket = self.ticket()?;
                self.grants.insert(ticket, offer);
                Ok(Grant(self.mount, ticket))
            })();
            self.audit(Action::Approve, out)
        }

        pub fn revoke(&mut self, id: Grant) -> Result<()> {
            let out = if id.0 == self.mount && self.grants.remove(&id.1).is_some() {
                Ok(())
            } else {
                Err(Fault::Stale)
            };
            self.audit(Action::Revoke, out)
        }

        fn authorized(&self, who: Channel, id: Grant, right: Right) -> Result<&Offer> {
            self.validate(who)?;
            if id.0 != self.mount { return Err(Fault::Denied); }
            let p = self.grants.get(&id.1).ok_or(Fault::Stale)?;
            if p.owner != who || p.card.right != right { return Err(Fault::Denied); }
            self.check_offer(p)?;
            Ok(p)
        }

        /// Supervisor-only rename for this exclusive memory adapter. No
        /// replace-on-collision, alias, parent traversal or user rename API.
        pub fn rename(&mut self, from: &[u8], to: &[u8]) -> Result<Revision> {
            if self.retired { return Err(Fault::Stale); }
            if self.read_only { return Err(Fault::ReadOnly); }
            let old = name(from, self.folder.len() + 2)?;
            let new = name(to, self.folder.len() + 2)?;
            let original = self.files.get(old).copied().ok_or(Fault::Missing)?;
            if self.files.contains_key(new) { return Err(Fault::Conflict); }
            let edition = self.ticket()?;
            let revision = Revision { edition, ..original };
            let bytes = self.fs.files.remove(old).ok_or(Fault::Io)?;
            self.fs.files.insert(new.to_string(), bytes);
            self.files.remove(old);
            self.files.insert(new.to_string(), revision);
            self.directory.edition = edition;
            Ok(revision)
        }

        fn read_exact(&mut self, leaf: &str, expected: Revision, step: usize,
                      cancel: &mut impl FnMut() -> bool) -> Result<Vec<u8>> {
            if step == 0 || step > MAX_FILE || expected.bytes > MAX_FILE {
                return Err(Fault::Invalid);
            }
            if cancel() { return Err(Fault::Cancelled); }
            let path = Path::parse(leaf).map_err(|_| Fault::Invalid)?;
            if path.as_display() != leaf { return Err(Fault::Invalid); }
            let mut bytes = Vec::new();
            bytes.try_reserve_exact(expected.bytes).map_err(|_| Fault::Capacity)?;
            bytes.resize(expected.bytes, 0);
            if self.fs.next_handle == u64::MAX { return Err(Fault::Exhausted); }
            let handle = self.fs.open(&path, OpenFlags::READ).map_err(|_| Fault::Io)?;
            let result = (|| {
                let mut pos = 0;
                while pos < bytes.len() {
                    if cancel() { return Err(Fault::Cancelled); }
                    let end = bytes.len().min(pos + step);
                    let count = self.fs.read(handle, &mut bytes[pos..end]).map_err(|_| Fault::Io)?;
                    if count == 0 || count > end - pos { return Err(Fault::Io); }
                    pos += count;
                }
                if cancel() { return Err(Fault::Cancelled); }
                if self.fs.read(handle, &mut [0; 1]).map_err(|_| Fault::Io)? != 0 {
                    return Err(Fault::Conflict);
                }
                Ok(())
            })();
            // Even cancelled and failed reads close the exact descriptor.
            self.fs.close(handle).map_err(|_| Fault::Io)?;
            result?;
            if self.files.get(leaf) != Some(&expected)
                || self.fs.files.get(leaf) != Some(&bytes) {
                return Err(Fault::Conflict);
            }
            Ok(bytes)
        }

        fn store(&mut self, who: Channel, id: Grant, expected: Option<Revision>,
                 data: &[u8], length: usize, durable: bool,
                 mut cancel: impl FnMut() -> bool) -> Result<Revision> {
            let right = if expected.is_some() { Right::Replace } else { Right::Create };
            let selected = self.authorized(who, id, right)?;
            if durable { return Err(Fault::NotDurable); }
            if selected.card.selected != expected { return Err(Fault::Conflict); }
            if length != data.len() { return Err(Fault::Invalid); }
            if length > MAX_FILE || (right == Right::Create && self.files.len() >= MAX_ENTRIES) {
                return Err(Fault::Capacity);
            }
            if cancel() { return Err(Fault::Cancelled); }
            let mut frozen = Vec::new();
            frozen.try_reserve_exact(length).map_err(|_| Fault::Capacity)?;
            frozen.extend_from_slice(data);
            if cancel() { return Err(Fault::Cancelled); }
            let selected = self.authorized(who, id, right)?;
            let leaf = selected.card.leaf.clone().ok_or(Fault::Denied)?;
            if selected.original.as_ref() != self.fs.files.get(&leaf) {
                return Err(Fault::Conflict);
            }
            let edition = self.ticket()?;
            let revision = Revision {
                mount: self.mount, object: expected.map_or(edition, |r| r.object),
                edition, bytes: length,
            };
            // No fallible backend calls, callbacks, re-resolution or descriptor
            // reuse between revalidation and publication on the exclusive root.
            self.fs.files.insert(leaf.clone(), frozen);
            self.files.insert(leaf, revision);
            self.directory.edition = edition;
            self.grants.remove(&id.1);
            Ok(revision)
        }
    }

    impl Request<'_> {
        /// Return only this caller's selected card after live authorization.
        /// A copy of the display cannot be used as a grant.
        pub fn describe(&self, id: Grant, right: Right) -> Result<Card> {
            Ok(self.broker.authorized(self.caller,id,right)?.card.clone())
        }

        pub fn folder(&mut self, id: Grant) -> Result<Folder> {
            let out = self.broker.authorized(self.caller, id, Right::List).map(|g| Folder {
                volume: g.card.volume, name: g.card.folder.clone(), version: g.directory,
                read_only: g.card.read_only,
            });
            self.broker.audit(Action::List, out)
        }

        pub fn list(&mut self, id: Grant, cursor: Option<Cursor>, limit: usize,
                    mut cancel: impl FnMut() -> bool) -> Result<Page> {
            let out = (|| {
                let p = self.broker.authorized(self.caller, id, Right::List)?;
                if !(1..=MAX_PAGE).contains(&limit) { return Err(Fault::Invalid); }
                let index = match cursor {
                    None => 0,
                    Some(c) if c.token == id && c.directory == p.directory
                        && c.index < self.broker.files.len() => c.index,
                    _ => return Err(Fault::Stale),
                };
                let mut entries = Vec::new();
                entries.try_reserve_exact(limit).map_err(|_| Fault::Capacity)?;
                for (leaf, rev) in self.broker.files.iter().skip(index).take(limit) {
                    if cancel() { return Err(Fault::Cancelled); }
                    entries.push(Entry { name: leaf.clone(), revision: *rev,
                                         read_only: self.broker.read_only });
                }
                if cancel() { return Err(Fault::Cancelled); }
                let next = index + entries.len();
                let more = (next < self.broker.files.len()).then_some(Cursor {
                    token: id, directory: p.directory, index: next,
                });
                Ok(Page { entries, more })
            })();
            self.broker.audit(Action::List, out)
        }

        pub fn read(&mut self, id: Grant, expected: Revision, step: usize,
                    mut cancel: impl FnMut() -> bool) -> Result<Document> {
            let out = (|| {
                let p = self.broker.authorized(self.caller, id, Right::Read)?;
                if p.card.selected != Some(expected) { return Err(Fault::Conflict); }
                let leaf = p.card.leaf.clone().ok_or(Fault::Denied)?;
                let bytes = self.broker.read_exact(&leaf, expected, step, &mut cancel)?;
                let checked = self.broker.authorized(self.caller, id, Right::Read)?;
                if checked.original.as_ref() != Some(&bytes) { return Err(Fault::Conflict); }
                Ok(Document { bytes, revision: expected, read_only: self.broker.read_only })
            })();
            self.broker.audit(Action::Read, out)
        }

        /// A successful receipt applies to this memory instance only.
        pub fn save(&mut self, id: Grant, expected: Option<Revision>, bytes: &[u8],
                    length: usize, durable: bool, cancel: impl FnMut() -> bool) -> Result<Revision> {
            let out = self.broker.store(self.caller, id, expected, bytes, length, durable, cancel);
            self.broker.audit(Action::Save, out)
        }

        pub fn relinquish(&mut self, id: Grant) -> Result<()> {
            self.broker.validate(self.caller)?;
            if id.0 != self.broker.mount ||
                !self.broker.grants.get(&id.1).is_some_and(|p| p.owner == self.caller) {
                return Err(Fault::Denied);
            }
            self.broker.revoke(id)
        }
    }

    #[cfg(test)]
    mod checks {
        use super::*;
        const CLICK: Source = Source::DesktopSelection;
        fn setup() -> (Broker, Channel, Grant, Revision) {
            let mut b = Broker::new(305, b"scratch").unwrap();
            let c = b.bind(Subject { user: 5, process: 13, service: 12, epoch: 8 }).unwrap();
            let card = b.present(CLICK, 5, c, Right::Create, b"test", 4, 1_000).unwrap();
            let g = b.approve(CLICK, 5, &card).unwrap();
            let r = b.request(c).save(g, None, b"data", 4, false, || false).unwrap();
            let card = b.present(CLICK, 5, c, Right::Read, b"test", 4, 1_000).unwrap();
            let g = b.approve(CLICK, 5, &card).unwrap();
            (b, c, g, r)
        }

        #[test]
        fn forged_serial_subject_volume_and_generation_fail() {
            let (mut b, c, g, r) = setup();
            for id in [Grant(g.0 + 1, g.1), Grant(g.0, 0), Grant(g.0, g.1 - 1),
                       Grant(g.0, u64::MAX)] {
                assert!(b.request(c).read(id, r, 2, || false).is_err());
            }
            let mut fake = c;
            fake.subject.process += 1;
            assert_eq!(b.request(fake).read(g, r, 2, || false), Err(Fault::Denied));
            fake = c;
            fake.ticket += 1;
            assert_eq!(b.request(fake).read(g, r, 2, || false), Err(Fault::Denied));
            let mut claimed = r;
            claimed.bytes = 3;
            assert_eq!(b.request(c).read(g, claimed, 2, || false), Err(Fault::Conflict));
            assert_eq!(b.fs.next_handle, 0);
        }

        #[test]
        fn truncated_extra_cancelled_and_successful_reads_retire_one_handle() {
            let (mut b, c, g, r) = setup();
            for (bytes, err) in [(&b"few"[..], Fault::Io), (&b"extra"[..], Fault::Conflict)] {
                b.fs.files.insert("test".into(), bytes.to_vec());
                let start = b.fs.next_handle;
                assert_eq!(b.request(c).read(g, r, 1, || false), Err(err));
                assert_eq!(b.fs.next_handle, start + 1);
                assert!(b.fs.handles.is_empty());
            }
            b.fs.files.insert("test".into(), b"data".to_vec());
            let mut left = 3;
            assert_eq!(b.request(c).read(g, r, 1, || { left -= 1; left == 0 }), Err(Fault::Cancelled));
            assert_eq!(b.fs.next_handle, 3);
            assert!(b.fs.handles.is_empty());
            assert_eq!(b.request(c).read(g, r, 4, || false).unwrap().bytes, b"data");
            assert_eq!(b.fs.next_handle, 4);
            assert!(b.fs.handles.is_empty());
        }

        #[test]
        fn corrupted_same_length_never_matches_a_frozen_version() {
            let (mut b, c, g, r) = setup();
            let card = b.present(CLICK, 5, c, Right::Replace, b"test", 4, 8).unwrap();
            let w = b.approve(CLICK, 5, &card).unwrap();
            b.fs.files.get_mut("test").unwrap()[0] = b'X';
            assert_eq!(b.request(c).read(g, r, 1, || false), Err(Fault::Conflict));
            assert!(b.fs.handles.is_empty());
            assert_eq!(b.request(c).save(w, Some(r), b"", 0, false, || false), Err(Fault::Conflict));
            assert_eq!(b.fs.files["test"], b"Xata");
        }

        #[test]
        fn exhaustion_does_not_wrap_into_existing_grants_or_descriptors() {
            let (mut b, c, g, r) = setup();
            b.serial = u64::MAX - 1;
            let display = b.present(CLICK, 5, c, Right::Replace, b"test", 4, 8).unwrap();
            assert_eq!(b.approve(CLICK, 5, &display), Err(Fault::Exhausted));
            assert_eq!(b.serial, u64::MAX);
            b.fs.next_handle = u64::MAX - 1;
            assert_eq!(b.request(c).read(g, r, 1, || false).unwrap().bytes, b"data");
            assert_eq!(b.request(c).read(g, r, 1, || false), Err(Fault::Exhausted));
            assert!(b.fs.handles.is_empty());
            assert_eq!(b.fs.next_handle, u64::MAX);
        }

        #[test]
        fn full_grant_pool_neither_steals_another_grant_nor_reuses_the_old_one() {
            let (mut b, c, g, r) = setup();
            for _ in 1..MAX_GRANTS {
                let card = b.present(CLICK, 5, c, Right::Read, b"test", 4, 9).unwrap();
                b.approve(CLICK, 5, &card).unwrap();
            }
            let card = b.present(CLICK, 5, c, Right::Read, b"test", 4, 9).unwrap();
            assert_eq!(b.approve(CLICK, 5, &card), Err(Fault::Capacity));
            assert_eq!(b.request(c).read(g, r, 1, || false).unwrap().bytes, b"data");
            b.revoke(g).unwrap();
            let card = b.present(CLICK, 5, c, Right::Read, b"test", 4, 9).unwrap();
            let fresh = b.approve(CLICK, 5, &card).unwrap();
            assert_ne!(fresh, g);
            assert!(b.request(c).read(g, r, 1, || false).is_err());
            b.advance(9).unwrap();
            assert_eq!(b.grants.len(), 0);
        }
    }
}
