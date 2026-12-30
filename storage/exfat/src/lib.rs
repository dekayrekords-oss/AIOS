//! exFAT per the published Microsoft specification, over
//! `aios-storage-block`, implementing `aios-vfs::FileSystem` (no_std +
//! alloc).
//!
//! STORAGE-1: boot region + checksum (main, then backup), FAT chains,
//! NoFatChain contiguous runs, directory entry sets with set-checksum
//! verification, up-case table (compressed or not) with checksum
//! verification, and the run-batched read path folded in from the
//! model-load-path work: one multi-sector device request per contiguous
//! cluster run instead of one per sector.
//!
//! The write path (stage 2) is implemented: create/write/grow/truncate/
//! remove/create_dir through the allocation bitmap and FAT chains (every
//! FAT mirror is updated), entry-set checksums and name hashes refreshed,
//! and file sizes above 4 GiB are plain u64 throughout. This writer only
//! ever creates chained allocations -- contiguity is never promised -- so
//! growing a foreign NoFatChain file is refused with `Unsupported` rather
//! than corrupted. On-disk values are never trusted: every field is
//! bounds-checked before use (see `ondisk::BootSector::validate` and the
//! cluster-link checks in `vol`).
//!
//! Host fixtures: `format::format` (behind `cfg(test)` or the `format`
//! feature) byte-builds a spec-valid empty volume; `testdata/newfs-exfat-8m.img`
//! is a real volume made by this Mac's `newfs_exfat` and populated through
//! `mount_exfat`, used by `tests/newfs_fixture.rs`.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

mod cluster_buffer;
mod ondisk;
mod tier;
mod vol;

#[cfg(any(test, feature = "format"))]
pub mod format;

use alloc::string::String;
use alloc::vec::Vec;

use aios_storage_block::BoxBlockDevice;

use crate::ondisk::ET_END;
use aios_vfs::{
    DirEntry, FileSystem, FileType, Handle, OpenFlags, Path, SeekFrom, Stat, VfsError,
};

pub use tier::TieredFs;
pub use vol::{CowOldRun, CowPrepared, ExFatVol, FileInfo};

/// Directory cursor used during path resolution: the root's data length is
/// chain-determined (`len: None`); a subdirectory's comes from its stream
/// entry.
struct DirRef {
    first: u32,
    no_chain: bool,
    len: Option<u64>,
}

struct OpenFile {
    first: u32,
    data_len: u64,
    valid_len: u64,
    no_chain: bool,
    pos: u64,
    writable: bool,
    dirty: bool,
    /// Where this file's entry set lives, so close() can publish the
    /// final first-cluster/lengths there.
    dir_first: u32,
    dir_no_chain: bool,
    dir_len: Option<u64>,
    name: String,
    /// Path of the directory holding the entry set — needed when a commit
    /// must grow the directory (dir_append_published publishes a grown
    /// subdirectory's new DataLength into its own entry via this path).
    dir_path: Path,
}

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
    fn values(&self) -> impl Iterator<Item = &T> { self.0.iter().map(|(_, v)| v) }
}

pub struct ExFatFilesystem {
    vol: ExFatVol,
    open: OpenHandles<OpenFile>,
    next_handle: u64,
}

// Path's normalized display form has no leading/trailing or empty interior
// components. Root and a single-component file both have an empty parent.
fn parent_text(path: &str) -> &str {
    path.rsplit_once('/').map(|(parent, _)| parent).unwrap_or("")
}

impl ExFatFilesystem {
    /// Whether the underlying device accepts writes (read-only attachment
    /// -> false). STORAGE-2's tier uses this to refuse mutating opens.
    pub fn is_writable(&self) -> bool {
        self.vol.is_writable()
    }

    pub fn open(dev: BoxBlockDevice) -> Result<Self, VfsError> {
        let mut vol = ExFatVol::open(dev)?;
        // STORAGE-6: mount-time repair, before serving. On a writable mount
        // this reclaims crash-leaked clusters and finishes an interrupted
        // rename-replace (duplicate names converge to the post-rename
        // entry). A clean volume causes zero writes, and on a read-only
        // device every repair write is refused, so the medium is never
        // changed either way; repair errors are tolerated because the
        // medium stays consistent and the repair is idempotent — the next
        // mount simply retries.
        let _ = vol.repair();
        Ok(Self {
            vol,
            open: OpenHandles::new(),
            next_handle: 1,
        })
    }

    pub fn vol(&self) -> &ExFatVol {
        &self.vol
    }

    /// Resolve `path`: with `want_dir` the last component must be a
    /// directory, otherwise a file.
    fn resolve(&mut self, path: &Path, want_dir: bool) -> Result<FileInfo, VfsError> {
        let mut dir = DirRef {
            first: self.vol.root_cluster(),
            no_chain: false,
            len: None,
        };
        let mut comps = path.as_display().split('/').peekable();
        if path.is_root() {
            return if want_dir {
                Ok(FileInfo {
                    name: String::new(),
                    is_dir: true,
                    first_cluster: dir.first,
                    data_len: 0,
                    valid_len: 0,
                    no_chain: false,
                })
            } else {
                Err(VfsError::NotFile)
            };
        }
        while let Some(comp) = comps.next() {
            let last = comps.peek().is_none();
            let found = self
                .vol
                .lookup(dir.first, dir.no_chain, dir.len, comp)?
                .ok_or(VfsError::NotFound)?;
            if found.is_dir {
                if last && want_dir {
                    return Ok(found);
                }
                dir = DirRef {
                    first: found.first_cluster,
                    no_chain: found.no_chain,
                    len: Some(found.data_len),
                };
            } else if last && !want_dir {
                return Ok(found);
            } else {
                return Err(VfsError::NotDir);
            }
        }
        if want_dir {
            Ok(FileInfo {
                name: String::new(),
                is_dir: true,
                first_cluster: dir.first,
                data_len: 0,
                valid_len: 0,
                no_chain: false,
            })
        } else {
            Err(VfsError::NotFile)
        }
    }

    /// Resolve `path`'s parent directory and final component name.
    fn resolve_parent<'a>(&mut self, path: &'a Path) -> Result<(DirRef, &'a str), VfsError> {
        Self::resolve_parent_text(&mut self.vol, path.as_display())
    }

    // `path` is the normalized display text of a Path, or a parent slice of
    // that text. Borrowing only the volume lets an open handle supply its
    // name and directory path without cloning either during a stream commit.
    fn resolve_parent_text<'a>(
        vol: &mut ExFatVol,
        path: &'a str,
    ) -> Result<(DirRef, &'a str), VfsError> {
        let name = path.rsplit('/').next().filter(|name| !name.is_empty())
            .ok_or(VfsError::InvalidPath)?;
        let parent = parent_text(path);
        let mut dir = DirRef {
            first: vol.root_cluster(),
            no_chain: false,
            len: None,
        };
        for comp in parent.split('/').filter(|comp| !comp.is_empty()) {
            let found = vol
                .lookup(dir.first, dir.no_chain, dir.len, comp)?
                .ok_or(VfsError::NotFound)?;
            if !found.is_dir {
                return Err(VfsError::NotDir);
            }
            dir = DirRef {
                first: found.first_cluster,
                no_chain: found.no_chain,
                len: Some(found.data_len),
            };
        }
        Ok((dir, name))
    }

    /// Publish a subdirectory's new DataLength into its own entry set (the
    /// set lives in the subdirectory's parent, resolved from `dir_path`).
    /// STORAGE-8: routed through commit_stream_switch — a plain
    /// dir_update_stream rewrite of an entry set that straddles a sector
    /// boundary is not one sector write and can tear (the directory would
    /// fail the set checksum, vanish from lookup, and the mount-time repair
    /// would free its whole subtree).
    fn publish_dir_len(vol: &mut ExFatVol, dir_path: &str, parent: &DirRef, new_len: u64) -> Result<(), VfsError> {
        let (gp, name) = Self::resolve_parent_text(vol, dir_path)?;
        let gp_path = parent_text(dir_path);
        Self::commit_stream_switch(
            vol,
            &gp,
            gp_path,
            &name,
            &vol::StreamFields {
                first: parent.first,
                valid_len: new_len,
                no_chain: parent.no_chain,
                data_len: new_len,
                is_dir: true,
            },
        )?;
        Ok(())
    }

    /// Append `set` to the directory at `parent` and, when that growth
    /// changed the directory's DataLength, publish the new length in its own
    /// entry set (subdirectories only; the root's length is
    /// chain-determined). Returns the directory's (possibly grown)
    /// DataLength.
    fn dir_append_published(
        vol: &mut ExFatVol,
        parent: &DirRef,
        parent_path: &str,
        set: &[u8],
    ) -> Result<Option<u64>, VfsError> {
        let mut dl = parent.len;
        vol
            .dir_append_set(parent.first, parent.no_chain, &mut dl, set)?;
        if let (Some(old), Some(new)) = (parent.len, dl) {
            if new != old {
                Self::publish_dir_len(vol, parent_path, parent, new)?;
            }
        }
        Ok(dl)
    }

    /// Commit a stream switch for the entry set `name` in the directory
    /// `parent` (path `parent_path`): publish `new_first`, `new_valid_len`,
    /// `new_no_chain`, `new_data_len` crash-atomically at sector granularity.
    /// Returns the directory's (possibly grown) DataLength.
    ///
    /// STORAGE-7: two commit shapes, chosen by the entry set's geometry —
    ///
    /// * The whole set lies within ONE sector: rewrite it in place via
    ///   `dir_update_stream` — a single atomic sector write covering every
    ///   changed byte (checksum +2, flags +33, FirstCluster +52..56); keeps
    ///   the primary timestamps.
    /// * The set straddles a sector boundary: link-then-unlink — append a NEW
    ///   set (same name, self-contained checksum, old timestamps carried
    ///   over) through `dir_append_published`, so a subdirectory GROW
    ///   publishes the new DataLength into its own entry BEFORE the old set
    ///   is removed, then `dir_remove_set` the old one (first match; it
    ///   precedes the appended one). A cut anywhere leaves the checksum-valid
    ///   old set (OLD; new clusters leaked, reclaimed by repair) or a
    ///   duplicate name, which the STORAGE-6 repair converges keeping the
    ///   LAST entry — the appended one (NEW).
    ///
    /// The caller must free the old chain ONLY after this returns Ok.
    fn commit_stream_switch(
        vol: &mut ExFatVol,
        parent: &DirRef,
        parent_path: &str,
        name: &str,
        fields: &vol::StreamFields,
    ) -> Result<Option<u64>, VfsError> {
        Self::commit_stream_switch_tracked(vol, parent, parent_path, name, fields)
            .map_err(|(e, _)| e)
    }

    /// Same as [`Self::commit_stream_switch`], returning
    /// `(err, may_be_published)` on failure. `may_be_published` is `false`
    /// only when failure occurred provably before any publishing write to the
    /// directory was attempted (`dir_find_set` or `build_file_set_preserving`).
    /// Any error from a publishing write (`dir_update_stream` or
    /// `dir_append_set`, including a multi-sector append where the new entry
    /// sector lands before a later sector fails) returns `true` so callers
    /// conservatively keep newly allocated clusters allocated rather than
    /// freeing a potentially live chain.
    fn commit_stream_switch_tracked(
        vol: &mut ExFatVol,
        parent: &DirRef,
        parent_path: &str,
        name: &str,
        fields: &vol::StreamFields,
    ) -> Result<Option<u64>, (VfsError, bool)> {
        let (off, old_bytes, _info) = vol
            .dir_find_set(parent.first, parent.no_chain, parent.len, name)
            .map_err(|e| (e, false))?;
        let ss = vol.sector_size();
        let off = off as u64;
        let setlen = old_bytes.len() as u64;
        if off / ss == (off + setlen - 1) / ss {
            vol.dir_update_stream(
                parent.first,
                parent.no_chain,
                parent.len,
                name,
                fields.first,
                fields.valid_len,
                fields.no_chain,
                fields.data_len,
            )
            .map_err(|e| (e, true))?;
            return Ok(parent.len);
        }
        let set = vol
            .build_file_set_preserving(name, fields, &old_bytes)
            .map_err(|e| (e, false))?;
        let mut dl = parent.len;
        vol.dir_append_set(parent.first, parent.no_chain, &mut dl, &set)
            .map_err(|e| (e, true))?;
        if let (Some(old), Some(new)) = (parent.len, dl) {
            if new != old {
                Self::publish_dir_len(vol, parent_path, parent, new).map_err(|e| (e, true))?;
            }
        }
        vol.dir_remove_set(parent.first, parent.no_chain, dl, name)
            .map_err(|e| (e, true))?;
        Ok(dl)
    }

    /// Write using a fallible provider for the single bounded cluster-sized
    /// COW scratch buffer when overwriting bytes inside the existing file
    /// length (`pos < data_len`). Pure appends (`pos >= data_len`) do not
    /// invoke `reserve`. On success `reserve` must leave the buffer empty and
    /// provide `capacity >= additional`, matching `Vec::try_reserve_exact`.
    pub fn write_with_cow_reserve(
        &mut self,
        handle: Handle,
        buf: &[u8],
        reserve: impl FnOnce(&mut Vec<u8>, usize) -> Result<(), VfsError>,
    ) -> Result<usize, VfsError> {
        if buf.is_empty() {
            return Ok(0);
        }
        let h = handle.0;
        let (writable, orig_first, no_chain, data_len, pos) = {
            let f = self.open.get(&h).ok_or(VfsError::InvalidPath)?;
            (f.writable, f.first, f.no_chain, f.data_len, f.pos)
        };
        if !writable {
            return Err(VfsError::ReadOnly);
        }
        let end = pos
            .checked_add(buf.len() as u64)
            .ok_or(VfsError::OutOfRange)?;
        if end > data_len && no_chain {
            return Err(VfsError::Unsupported);
        }
        // Prepare the single bounded cluster scratch buffer BEFORE any stream
        // growth or on-disk cluster allocation so refusal leaves bitmap, FAT,
        // directory entries, and handle state untouched.
        let mut cow_scratch = if pos < data_len {
            Some(ExFatVol::prepare_cow_scratch_with_reserve(
                self.vol.cluster_bytes(),
                reserve,
            )?)
        } else {
            None
        };
        // Grow the allocation first so every byte of the write lands inside
        // it. Appends are already tear-free: the old length stays published
        // until close, so a cut mid-append leaves the old content intact.
        let (mut first, grown) = if end > data_len {
            self.vol.grow_stream_tracked(orig_first, data_len, end)?
        } else {
            (orig_first, None)
        };
        if let Some(scratch) = cow_scratch.as_deref_mut() {
            // STORAGE-7: overwriting bytes inside the existing length is
            // copy-on-write. The changed clusters are written to newly
            // allocated clusters, the chain switches in ONE sector write
            // (FAT link for a mid-file overwrite, or an entry commit via
            // commit_stream_switch — one sector when the entry set fits in
            // one, link-then-unlink when it straddles, which the STORAGE-6
            // repair converges by keeping the appended entry), and only then
            // are the old clusters freed -- so a power cut at any point leaves
            // the file fully old or fully new, never torn.
            let ov_len = (end.min(data_len) - pos) as usize;
            let (dir_first, dir_no_chain, dir_len, name, valid_len, dir_path) = {
                let f = self.open.get(&h).unwrap();
                (
                    f.dir_first,
                    f.dir_no_chain,
                    f.dir_len,
                    f.name.as_str(),
                    f.valid_len,
                    &f.dir_path,
                )
            };
            let prepared = match self.vol.cow_prepare_with_scratch(
                first,
                no_chain,
                data_len,
                pos,
                &buf[..ov_len],
                scratch,
            ) {
                Ok(p) => p,
                Err((e, may_be_published)) => {
                    if !may_be_published {
                        if let Some((old_tail, added_first, added_count)) = grown {
                            self.vol.rollback_stream_growth(
                                old_tail,
                                added_first,
                                added_count,
                                None,
                            );
                        }
                    }
                    return Err(e);
                }
            };
            let nf = prepared.new_first;
            if prepared.entry_switch {
                // Crash-atomic commit: publish the new FirstCluster (and
                // clear NoFatChain for a whole-allocation COW) BEFORE
                // freeing anything. The straddle arm publishes a grown
                // subdirectory's DataLength before retiring the old set.
                let parent = DirRef {
                    first: dir_first,
                    no_chain: dir_no_chain,
                    len: dir_len,
                };
                let dl = match Self::commit_stream_switch_tracked(
                    &mut self.vol,
                    &parent,
                    dir_path.as_display(),
                    name,
                    &vol::StreamFields {
                        first: nf,
                        valid_len,
                        no_chain: false,
                        data_len,
                        is_dir: false,
                    },
                ) {
                    Ok(dl) => dl,
                    Err((e, may_be_published)) => {
                        if !may_be_published {
                            self.vol.rollback_cow_prepared(prepared);
                            if let Some((old_tail, added_first, added_count)) = grown {
                                self.vol.rollback_stream_growth(
                                    old_tail,
                                    added_first,
                                    added_count,
                                    None,
                                );
                            }
                        }
                        return Err(e);
                    }
                };
                // Retarget the handle to the new chain NOW, before the old
                // clusters are freed: a dirty close must never publish a
                // cluster that free_cow_old has started releasing.
                let f = self.open.get_mut(&h).unwrap();
                f.first = nf;
                f.no_chain = false;
                f.dir_len = dl;
            }
            self.vol.free_cow_old(prepared.old)?;
            self.vol.flush()?;
            first = nf;
            // A grown tail beyond the old length lands in the (new) chain;
            // those bytes were never visible before, so writing them in
            // place cannot tear.
            if end > data_len {
                self.vol
                    .write_stream(first, false, end, data_len, &buf[ov_len..])?;
            }
        } else if let Err(e) = self
            .vol
            .write_stream(first, no_chain, data_len.max(end), pos, buf)
        {
            if let Some((old_tail, added_first, added_count)) = grown {
                self.vol
                    .rollback_stream_growth(old_tail, added_first, added_count, None);
            }
            return Err(e);
        }
        let f = self.open.get_mut(&h).unwrap();
        f.first = first;
        if pos < data_len {
            // The allocation is chained after a COW (a whole-allocation COW
            // of a NoFatChain file clears the bit in the entry above).
            f.no_chain = false;
        }
        f.data_len = f.data_len.max(end);
        f.valid_len = f.valid_len.max(end);
        f.dirty = true;
        f.pos = end;
        Ok(buf.len())
    }

    /// Open using a fallible provider for the handle's owned filename.
    /// On success the provider must leave the text unchanged and provide
    /// capacity >= len + additional, as String::try_reserve_exact does.
    /// Both filename and parent path are owned before any disk mutation or
    /// handle publication. The FileSystem entry uses the normal provider.
    pub fn open_with_name_reserve(
        &mut self,
        path: &Path,
        flags: OpenFlags,
        reserve: impl FnMut(&mut String, usize) -> Result<(), ()>,
    ) -> Result<Handle, VfsError> {
        self.open_with_reserves(path, flags, reserve, || Ok(()))
    }

    /// Inject a refusal at an actual new handle-table allocation.
    pub fn open_with_handle_reserve(
        &mut self, path: &Path, flags: OpenFlags,
        hook: impl FnMut() -> Result<(), ()>,
    ) -> Result<Handle, VfsError> {
        self.open_with_reserves(path, flags,
            |name, bytes| name.try_reserve_exact(bytes).map_err(|_| ()), hook)
    }

    fn open_with_reserves(
        &mut self, path: &Path, flags: OpenFlags,
        reserve: impl FnMut(&mut String, usize) -> Result<(), ()>,
        hook: impl FnMut() -> Result<(), ()>,
    ) -> Result<Handle, VfsError> {
        self.open_resolved(path, flags, reserve, hook, false)
    }

    // No stat/open gap. Only the create branch may return a writable handle.
    fn create_tier_sibling(&mut self, path: &Path) -> Result<Handle, VfsError> {
        self.open_resolved(path, OpenFlags::CREATE,
            |name, bytes| name.try_reserve_exact(bytes).map_err(|_| ()), || Ok(()), true)
    }

    fn open_resolved(
        &mut self, path: &Path, flags: OpenFlags,
        mut reserve: impl FnMut(&mut String, usize) -> Result<(), ()>,
        mut hook: impl FnMut() -> Result<(), ()>,
        exclusive: bool,
    ) -> Result<Handle, VfsError> {
        let (parent, name) = self.resolve_parent(path)?;
        match self
            .vol
            .lookup(parent.first, parent.no_chain, parent.len, &name)?
        {
            Some(_) if exclusive => Err(VfsError::AlreadyExists),
            Some(info) => {
                if info.is_dir {
                    // A name taken by a directory: historical AlreadyExists
                    // for a create, IsDir for a plain open.
                    return Err(if flags.create {
                        VfsError::AlreadyExists
                    } else {
                        VfsError::IsDir
                    });
                }
                let owned_name = Self::own_open_name(name, &mut reserve)?;
                let parent_path = Path::parse(parent_text(path.as_display()))?;
                self.open.reserve_one(&mut hook)?;
                let mut first = info.first_cluster;
                let mut data_len = info.data_len;
                let mut valid_len = info.valid_len;
                let mut dirty = false;
                if flags.truncate {
                    // Free the whole allocation first; only then zero the
                    // lengths, so a free failure leaves the old file intact.
                    // Nothing is published on failure, so the error propagates
                    // as-is (a device refusal is `Io`, not `CleanupFailed` --
                    // that variant is for mutations already on the medium).
                    if first != 0 {
                        self.vol.free_chain(first, info.no_chain, info.data_len)?;
                    }
                    first = 0;
                    data_len = 0;
                    valid_len = 0;
                    dirty = true;
                }
                let h = self.next_handle;
                self.next_handle += 1;
                self.open.insert(
                    h,
                    OpenFile {
                        first,
                        data_len,
                        valid_len,
                        no_chain: info.no_chain,
                        pos: 0,
                        writable: flags.write,
                        dirty,
                        dir_first: parent.first,
                        dir_no_chain: parent.no_chain,
                        dir_len: parent.len,
                        name: owned_name,
                        dir_path: parent_path,
                    },
                );
                Ok(Handle(h))
            }
            None => {
                if !flags.create {
                    return Err(VfsError::NotFound);
                }
                let owned_name = Self::own_open_name(name, &mut reserve)?;
                let parent_path = Path::parse(parent_text(path.as_display()))?;
                self.open.reserve_one(&mut hook)?;
                // Create an empty file: entry set with FirstCluster 0 and
                // zero lengths, appended to the parent directory. The first
                // write allocates the chain.
                let set = self.vol.build_file_set(&name, false, 0, 0, 0, false)?;
                let dl = Self::dir_append_published(&mut self.vol, &parent, parent_path.as_display(), &set)?;
                let h = self.next_handle;
                self.next_handle += 1;
                self.open.insert(
                    h,
                    OpenFile {
                        first: 0,
                        data_len: 0,
                        valid_len: 0,
                        no_chain: false,
                        pos: 0,
                        writable: flags.write,
                        dirty: false,
                        dir_first: parent.first,
                        dir_no_chain: parent.no_chain,
                        dir_len: dl,
                        name: owned_name,
                        dir_path: parent_path,
                    },
                );
                Ok(Handle(h))
            }
        }
    }

    /// List using a fallible provider for the returned entry vector. Names
    /// move out of the backend listing; neither conversion nor push clones
    /// them or grows the output after the single reservation.
    /// The provider must supply capacity >= len + additional on success.
    pub fn read_dir_with_reserve(
        &mut self,
        path: &Path,
        mut reserve: impl FnMut(&mut Vec<DirEntry>, usize) -> Result<(), ()>,
    ) -> Result<Vec<DirEntry>, VfsError> {
        let info = self.resolve(path, true)?;
        let len = if path.is_root() { None } else { Some(info.data_len) };
        let entries = self.vol.list_dir(info.first_cluster, info.no_chain, len)?;
        let mut output = Vec::new();
        if !entries.is_empty()
            && (reserve(&mut output, entries.len()).is_err() || output.capacity() < entries.len())
        {
            return Err(VfsError::AllocationRefused);
        }
        for entry in entries {
            output.push(DirEntry {
                name: entry.name,
                file_type: if entry.is_dir { FileType::Dir } else { FileType::File },
                len: if entry.is_dir { 0 } else { entry.data_len },
            });
        }
        Ok(output)
    }

    /// Create a directory after fallibly reserving its zeroed first cluster.
    /// The provider must leave the vector empty and provide at least
    /// `additional` bytes of capacity, as Vec::try_reserve_exact does.
    /// Lookup/type errors precede reservation; reservation precedes any
    /// cluster claim, directory write or publication.
    pub fn create_dir_with_cluster_reserve(
        &mut self,
        path: &Path,
        reserve: impl FnOnce(&mut Vec<u8>, usize) -> Result<(), ()>,
    ) -> Result<(), VfsError> {
        let (parent, name) = self.resolve_parent(path)?;
        if self
            .vol
            .lookup(parent.first, parent.no_chain, parent.len, &name)?
            .is_some()
        {
            return Err(VfsError::AlreadyExists);
        }
        // A new directory starts with one zeroed cluster holding just the
        // end-of-directory marker; entries are appended from there.
        let cb = self.vol.cluster_bytes();
        let bytes = cb as usize;
        let mut cluster = Vec::new();
        if reserve(&mut cluster, bytes).is_err() || cluster.capacity() < bytes {
            return Err(VfsError::AllocationRefused);
        }
        cluster.resize(bytes, 0);
        cluster[0] = ET_END;
        // No directory-buffer allocation remains after this first claim.
        let c = self.vol.alloc_cluster()?;
        self.vol.write_cluster(c, &cluster)?;
        let set = self.vol.build_file_set(&name, true, c, cb, cb, false)?;
        Self::dir_append_published(&mut self.vol, &parent, parent_text(path.as_display()), &set)?;
        self.vol.flush()?;
        Ok(())
    }

    fn own_open_name(
        text: &str,
        reserve: &mut impl FnMut(&mut String, usize) -> Result<(), ()>,
    ) -> Result<String, VfsError> {
        let mut name = String::new();
        if !text.is_empty()
            && (reserve(&mut name, text.len()).is_err() || name.capacity() < text.len())
        {
            return Err(VfsError::AllocationRefused);
        }
        name.push_str(text);
        Ok(name)
    }

}

impl FileSystem for ExFatFilesystem {
    fn stat(&mut self, path: &Path) -> Result<Stat, VfsError> {
        if let Ok(d) = self.resolve(path, true) {
            let _ = d;
            return Ok(Stat {
                len: 0,
                file_type: FileType::Dir,
            });
        }
        let info = self.resolve(path, false)?;
        Ok(Stat {
            len: info.data_len,
            file_type: FileType::File,
        })
    }

    fn open(&mut self, path: &Path, flags: OpenFlags) -> Result<Handle, VfsError> {
        self.open_with_name_reserve(path, flags, |name, bytes| {
            name.try_reserve_exact(bytes).map_err(|_| ())
        })
    }

    fn read(&mut self, handle: Handle, buf: &mut [u8]) -> Result<usize, VfsError> {
        let (first, data_len, valid_len, no_chain, pos) = {
            let f = self.open.get(&handle.0).ok_or(VfsError::InvalidPath)?;
            (f.first, f.data_len, f.valid_len, f.no_chain, f.pos)
        };
        let n = self
            .vol
            .read_stream(first, no_chain, data_len, valid_len, pos, buf)?;
        self.open.get_mut(&handle.0).unwrap().pos += n as u64;
        Ok(n)
    }

    fn write(&mut self, handle: Handle, buf: &[u8]) -> Result<usize, VfsError> {
        self.write_with_cow_reserve(handle, buf, |scratch, additional| {
            scratch
                .try_reserve_exact(additional)
                .map_err(|_| VfsError::AllocationRefused)
        })
    }

    fn seek(&mut self, handle: Handle, pos: SeekFrom) -> Result<u64, VfsError> {
        let (data_len, cur) = {
            let f = self.open.get(&handle.0).ok_or(VfsError::InvalidPath)?;
            (f.data_len, f.pos)
        };
        let next: i64 = match pos {
            // Fails exactly when `p > i64::MAX`, the domain boundary.
            SeekFrom::Start(p) => i64::try_from(p).map_err(|_| VfsError::OutOfRange)?,
            SeekFrom::Current(d) => i64::try_from(cur)
                .map_err(|_| VfsError::OutOfRange)?
                .checked_add(d)
                .ok_or(VfsError::OutOfRange)?,
            SeekFrom::End(d) => i64::try_from(data_len)
                .map_err(|_| VfsError::OutOfRange)?
                .checked_add(d)
                .ok_or(VfsError::OutOfRange)?,
        };
        if next < 0 {
            return Err(VfsError::OutOfRange);
        }
        self.open.get_mut(&handle.0).unwrap().pos = next as u64;
        Ok(next as u64)
    }

    fn close(&mut self, handle: Handle) -> Result<(), VfsError> {
        // The handle is retired unconditionally; an Err below reports that
        // publishing/flushing the metadata failed, not that the handle
        // survived (per the FileSystem::close contract).
        let f = self.open.remove(&handle.0).ok_or(VfsError::InvalidPath)?;
        if f.dirty {
            // Route through the same commit as write(): a plain
            // dir_update_stream rewrite of an entry set that straddles a
            // sector boundary is not one sector write and can tear (new
            // checksum over the old stream entry).
            let parent = DirRef {
                first: f.dir_first,
                no_chain: f.dir_no_chain,
                len: f.dir_len,
            };
            Self::commit_stream_switch(
                &mut self.vol,
                &parent,
                f.dir_path.as_display(),
                &f.name,
                &vol::StreamFields {
                    first: f.first,
                    valid_len: f.valid_len,
                    no_chain: f.no_chain,
                    data_len: f.data_len,
                    is_dir: false,
                },
            )?;
            self.vol.flush()?;
        }
        Ok(())
    }

    fn create_dir(&mut self, path: &Path) -> Result<(), VfsError> {
        self.create_dir_with_cluster_reserve(path, |data, additional| {
            data.try_reserve_exact(additional).map_err(|_| ())
        })
    }

    fn read_dir(&mut self, path: &Path) -> Result<Vec<DirEntry>, VfsError> {
        self.read_dir_with_reserve(path, |entries, additional| {
            entries.try_reserve_exact(additional).map_err(|_| ())
        })
    }

    fn remove(&mut self, path: &Path) -> Result<(), VfsError> {
        let (parent, name) = self.resolve_parent(path)?;
        let info = self
            .vol
            .lookup(parent.first, parent.no_chain, parent.len, &name)?
            .ok_or(VfsError::NotFound)?;
        if info.is_dir {
            // Same surface as fatfs: directories are not removable.
            return Err(VfsError::IsDir);
        }
        // Step 1, the name: mark the entry set unused. A refusal here is a
        // plain error -- the file is still fully present and fully named.
        let info = self
            .vol
            .dir_remove_set(parent.first, parent.no_chain, parent.len, &name)?;
        // Step 2, the space. The name is already gone and cannot be
        // un-retired, so a failure here is CleanupFailed, not Io.
        if info.first_cluster != 0 {
            self.vol
                .free_chain(info.first_cluster, info.no_chain, info.data_len)
                .map_err(|_| VfsError::CleanupFailed)?;
        }
        self.vol.flush()?;
        Ok(())
    }

    /// Rename `from` to `to`, replacing an existing non-directory at `to`.
    ///
    /// Semantics (link-then-unlink): the new name's entry set is appended to
    /// the destination directory FIRST and written to the device before the
    /// old name is unlinked, so a crash in between leaves the object visible
    /// under both names — never lost, and `to` never shows half-written new
    /// content (until the commit, name lookups resolve to the first entry,
    /// i.e. the old one). A replaced destination's entry is retired and its
    /// cluster chain freed only after the new name is durable. Directories
    /// are never replaced and a file never changes type through rename.
    ///
    /// Two refusals happen before any device write: a directory renamed
    /// into its own subtree (`InvalidInput` — it would be orphaned), and a
    /// rename while the source has a live open handle (`Busy` — the handle
    /// pins the old entry's directory and name, and close() would republish
    /// stale lengths there after the unlink).
    fn rename(&mut self, from: &Path, to: &Path) -> Result<(), VfsError> {
        let (sparent, sname) = self.resolve_parent(from)?;
        let (dparent, dname) = self.resolve_parent(to)?;
        let sinfo = self
            .vol
            .lookup(sparent.first, sparent.no_chain, sparent.len, &sname)?
            .ok_or(VfsError::NotFound)?;
        // Case-only rename in the same directory: lookups are up-case
        // insensitive, so this names the same entry — a no-op.
        if sparent.first == dparent.first
            && sparent.no_chain == dparent.no_chain
            && self.vol.upcase_name(&sname) == self.vol.upcase_name(&dname)
        {
            return Ok(());
        }
        // Refuse a directory rename into its own subtree BEFORE any device
        // write: resolving `to` walks into the source directory, so the new
        // entry would land inside the very directory it unlinks — the call
        // would return Ok and leave nothing pointing at it from outside.
        // Compared component-wise, up-case, because lookups are up-case
        // insensitive.
        if sinfo.is_dir {
            let from_comps = from.as_display().split('/');
            let to_comps = to.as_display().split('/');
            if to_comps.clone().count() >= from_comps.clone().count()
                && from_comps
                    .zip(to_comps)
                    .all(|(a, b)| self.vol.upcase_name(a) == self.vol.upcase_name(b))
            {
                return Err(VfsError::InvalidInput);
            }
        }
        // Refuse while the source has a live handle: an OpenFile pins the
        // entry's directory (dir_first) and name, and close() republishes
        // its lengths there — after the source name is unlinked that update
        // is NotFound and the entry left behind carries a stale length.
        // Read-only check, still before any device write.
        {
            let s_up = self.vol.upcase_name(&sname);
            let vol = &self.vol;
            let open = &self.open;
            if open.values().any(|f| {
                f.dir_first == sparent.first
                    && f.dir_no_chain == sparent.no_chain
                    && vol.upcase_name(&f.name) == s_up
            }) {
                return Err(VfsError::Busy);
            }
        }
        let dest = self
            .vol
            .lookup(dparent.first, dparent.no_chain, dparent.len, &dname)?;
        if let Some(dinfo) = &dest {
            if dinfo.is_dir {
                return Err(VfsError::IsDir);
            }
            if dinfo.is_dir != sinfo.is_dir {
                return Err(VfsError::AlreadyExists);
            }
        }
        // Link: publish the new name first (device write via
        // dir_append_published).
        let set = self.vol.build_file_set(
            &dname,
            sinfo.is_dir,
            sinfo.first_cluster,
            sinfo.data_len,
            sinfo.valid_len,
            sinfo.no_chain,
        )?;
        Self::dir_append_published(&mut self.vol, &dparent, parent_text(to.as_display()), &set)?;
        // Retire the replaced destination (its entry precedes the new one in
        // the directory, so dir_remove_set unlinks the old one first) and
        // free its chain now that the new name is durable.
        if let Some(dinfo) = dest {
            self.vol
                .dir_remove_set(dparent.first, dparent.no_chain, dparent.len, &dname)?;
            if dinfo.first_cluster != 0 {
                self.vol
                    .free_chain(dinfo.first_cluster, dinfo.no_chain, dinfo.data_len)
                    .map_err(|_| VfsError::CleanupFailed)?;
            }
        }
        // Unlink the source name.
        self.vol
            .dir_remove_set(sparent.first, sparent.no_chain, sparent.len, &sname)?;
        self.vol.flush()?;
        Ok(())
    }
}


