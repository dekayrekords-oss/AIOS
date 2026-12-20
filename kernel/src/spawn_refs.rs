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
