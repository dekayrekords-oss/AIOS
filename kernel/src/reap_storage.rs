//! Storage for process teardown, allocated before process publication.

use alloc::vec::Vec;

/// Snapshot a handle table whose fixed entry count is N. Preserve duplicates
/// and iteration order: each entry owns a reference, even for the same object.
pub(super) fn snapshot_ids<const N: usize>(ids: impl Iterator<Item = u64>) -> Ids<N> {
    let mut snapshot = Ids { ids: [0; N], len: 0 };
    for id in ids {
        snapshot.ids[snapshot.len] = id;
        snapshot.len += 1;
    }
    snapshot
}

pub(super) struct Ids<const N: usize> {
    ids: [u64; N],
    len: usize,
}

impl<const N: usize> Ids<N> {
    pub(super) fn iter(&self) -> impl Iterator<Item = u64> + '_ {
        self.ids[..self.len].iter().copied()
    }
}

/// Build the exact former reap list: nonempty image runs, then usable stack.
/// This is called before publishing the process or acquiring grant references.
pub(super) fn prepare_runs<T>(
    regions: &[(u64, u64, u64)],
    stack: (u64, u64, u64),
    mut make: impl FnMut(u64, u64, u64) -> T,
    try_reserve: impl FnOnce(&mut Vec<T>, usize) -> Result<(), ()>,
) -> Result<Vec<T>, &'static str> {
    let count = regions.len().checked_add(usize::from(stack.2 != 0))
        .ok_or("process reap bookkeeping allocation failed")?;
    let mut runs = Vec::new();
    try_reserve(&mut runs, count).map_err(|_| "process reap bookkeeping allocation failed")?;
    for &(vaddr, phys, pages) in regions {
        if pages != 0 {
            runs.push(make(vaddr, phys, pages));
        }
    }
    if stack.2 != 0 {
        runs.push(make(stack.0, stack.1, stack.2));
    }
    Ok(runs)
}

/// Restore the same run storage on a refused reap. The caller's restore
/// callback checks process generation under the scheduler lock. Commit only
/// after ownership and teardown have completed; no capacity is acquired here.
pub(super) struct TakenRuns<T, F: FnMut(Vec<T>)> {
    runs: Option<Vec<T>>,
    restore: F,
}

impl<T, F: FnMut(Vec<T>)> TakenRuns<T, F> {
    pub(super) fn new(runs: Vec<T>, restore: F) -> Self {
        Self { runs: Some(runs), restore }
    }

    pub(super) fn as_slice(&self) -> &[T] {
        self.runs.as_deref().unwrap_or(&[])
    }

    pub(super) fn commit(mut self) {
        self.runs = None;
    }
}

impl<T, F: FnMut(Vec<T>)> Drop for TakenRuns<T, F> {
    fn drop(&mut self) {
        if let Some(runs) = self.runs.take() {
            (self.restore)(runs);
        }
    }
}
