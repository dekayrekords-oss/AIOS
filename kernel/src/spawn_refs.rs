//! Fallible bookkeeping reservation for startup shared-memory grants.

use alloc::vec::Vec;

/// Reserve before any grant references or process resources are acquired.
pub(super) fn reserve(
    count: usize,
    try_reserve: impl FnOnce(&mut Vec<u64>, usize) -> Result<(), ()>,
) -> Result<Vec<u64>, &'static str> {
    let mut refs = Vec::new();
    try_reserve(&mut refs, count).map_err(|_| "startup grant bookkeeping allocation failed")?;
    Ok(refs)
}

/// Reserve the granted-handle, port rollback and file rollback ledgers before
/// creating the image or acquiring any process resources. Each grant can add
/// at most one entry to each ledger.
pub(super) fn reserve_grant_buffers(
    count: usize,
    mut try_reserve: impl FnMut(&mut Vec<u64>, usize) -> Result<(), ()>,
) -> Result<(Vec<u64>, Vec<u64>, Vec<u64>), &'static str> {
    let granted = reserve(count, |v, n| try_reserve(v, n))?;
    let ports = reserve(count, |v, n| try_reserve(v, n))?;
    let files = reserve(count, |v, n| try_reserve(v, n))?;
    Ok((granted, ports, files))
}
