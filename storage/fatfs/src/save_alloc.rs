//! Fallible scratch for save metadata; no FAT mutation precedes growth-buffer admission.
use alloc::vec::Vec;
use aios_vfs::VfsError;
use super::{FatVol, FAT_EOC};

pub(super) fn reserve_walk(data: &mut Vec<u32>, additional: usize) -> Result<(), VfsError> {
    data.try_reserve(additional).map_err(|_| VfsError::AllocationRefused)
}

/// The original depth-first stack and visited list, with admission before each growth.
pub(super) struct Walk<R> {
    stack: Vec<u32>,
    visited: Vec<u32>,
    reserve: R,
}

impl<R: FnMut(&mut Vec<u32>, usize) -> Result<(), VfsError>> Walk<R> {
    pub(super) fn new(root: u32, reserve: R) -> Result<Self, VfsError> {
        let mut walk = Self { stack: Vec::new(), visited: Vec::new(), reserve };
        walk.queue(root)?;
        Ok(walk)
    }

    pub(super) fn queue(&mut self, cluster: u32) -> Result<(), VfsError> {
        if self.stack.len() == self.stack.capacity() {
            (self.reserve)(&mut self.stack, 1)?;
        }
        self.stack.push(cluster);
        Ok(())
    }

    pub(super) fn next(&mut self) -> Result<Option<u32>, VfsError> {
        while let Some(cluster) = self.stack.pop() {
            if self.visited.contains(&cluster) {
                continue;
            }
            if self.visited.len() == self.visited.capacity() {
                (self.reserve)(&mut self.visited, 1)?;
            }
            self.visited.push(cluster);
            return Ok(Some(cluster));
        }
        Ok(None)
    }
}

pub(super) fn grow_directory(
    vol: &mut FatVol, directory: u32, tail: u32, slots: usize, entry: &[u8; 32],
) -> Result<usize, VfsError> {
    grow_directory_with_reserve(vol, directory, tail, slots, entry, |data, bytes| {
        data.try_reserve_exact(bytes).map_err(|_| VfsError::AllocationRefused)
    })
}

pub(super) fn grow_directory_with_reserve(
    vol: &mut FatVol, directory: u32, tail: u32, slots: usize, entry: &[u8; 32],
    reserve: impl FnOnce(&mut Vec<u8>, usize) -> Result<(), VfsError>,
) -> Result<usize, VfsError> {
    // Prepare and zero the buffer before alloc_cluster can charge or link a cluster.
    let bytes = vol.bpb().bytes_per_cluster() as usize;
    let mut blank = Vec::new();
    reserve(&mut blank, bytes)?;
    blank.resize(bytes, 0);
    let new = vol.alloc_cluster()?;
    // `alloc_cluster` has already marked `new` end-of-chain, so from here
    // until the successful return the directory either owns one cluster it
    // did not own before, or the volume has been charged for one it never
    // got. All three steps below can fail, and each one has to give the
    // cluster back: the caller sees a create that failed, and a failed
    // create must not cost capacity. That was the case before this
    // rollback existed -- on this 64-cluster fixture one stranded cluster
    // is 1.6% of the volume, and enough of them turn a create into a
    // spurious `NoSpace`.
    if let Err(e) = vol.set_fat_entry(tail, new) {
        return Err(undo_dir_growth(vol, tail, new, e));
    }
    if let Err(e) = vol.write_cluster(new, &blank) {
        return Err(undo_dir_growth(vol, tail, new, e));
    }
    if let Err(e) = vol.write_dir_entry_at(directory, slots, entry) {
        return Err(undo_dir_growth(vol, tail, new, e));
    }
    Ok(slots)
}

/// Give back the one cluster [`FatVol::append_dir_entry`] allocated for a
/// directory before it failed, then return the failure that caused it.
///
/// **Two states, one give-back.** The cluster may already be linked in as
/// the directory's new tail (the blank-write and entry-write arms), or it
/// may still be only allocated and reachable from nothing (the link arm).
/// Both want the same ending -- `tail` ends the chain and `new` is free --
/// and rewriting an end-of-chain marker that never changed is idempotent,
/// so the two states need no separate paths.
///
/// **What may be rolled back, and what may not.** Only the cluster *this
/// call itself* linked in as the directory's new tail, and only while
/// nothing has been published into it. Clusters the directory already
/// owned are never touched: they may hold live entries, and truncating
/// below the pre-call tail would delete names the caller never asked to
/// delete. The caller-visible guarantee is therefore narrow and exact --
/// the directory's chain length and the volume's free count both return to
/// their pre-call values, and no name appears or disappears.
///
/// **The unlink happens before the free.** Freeing first would leave
/// `tail` pointing at a cluster the allocation map calls free: a dangling
/// chain link, strictly worse than the leak this repairs, and exactly the
/// failure mode the ordering rule in `remove` exists to prevent. If the
/// unlink is itself refused the give-back stops there: the volume keeps
/// the cluster rather than gaining a dangling link. That is the
/// pre-existing behaviour, and an honest outcome -- capacity is lost, but
/// nothing is left pointing at a cluster the allocation map calls free.
///
/// **Best-effort, on the same terms as [`FatVol::grow_to`].** The original
/// failure is what the caller sees; substituting a rollback fault would
/// name the wrong cause and hide the one that actually stopped the create.
fn undo_dir_growth(vol: &mut FatVol, tail: u32, new: u32, cause: VfsError) -> VfsError {
    if vol.set_fat_entry(tail, FAT_EOC).is_ok() {
        let _ = vol.free_chain(new);
    }
    cause
}
