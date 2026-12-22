//! Fallible allocation boundaries used by the boot storage diagnostics.
//! Shared with the host tests; no PCI, MMIO, or kernel allocator internals.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::alloc::Layout;
use core::ptr::NonNull;

/// Scan in the same bus-0 order used for scratch/fixture roles. A list
/// refusal aborts the whole scan: returning a partial/reindexed list could
/// send the scratch write diagnostic to a fixture disk. Every candidate slot
/// is admitted before any resolve changes PCI command/BAR state or maps MMIO.
/// `reserve` receives the absolute required slot count (with `found` still
/// empty), so `Vec::try_reserve_exact(needed)` covers the whole candidate list.
pub(super) fn discover_with<T>(
    mut matches: impl FnMut(u32, u32) -> bool,
    mut resolve: impl FnMut(u32, u32) -> Option<T>,
    mut reserve: impl FnMut(&mut Vec<T>, usize) -> Result<(), ()>,
) -> Result<Vec<T>, (u32, u32)> {
    let mut found = Vec::new();
    // Keep the candidate snapshot on the stack. Re-probing after a resolve
    // could discover more devices than the list capacity we admitted.
    let mut candidates = [false; 32 * 8];
    // Pass 1: admit the complete candidate list while `found` is still empty.
    // `needed` is the absolute slot count, which is also the additional count
    // because no device is resolved (and therefore pushed) before admission.
    let mut admitted = 0usize;
    for dev in 0..32 {
        for func in 0..8 {
            if !matches(dev, func) {
                continue;
            }
            let needed = admitted + 1;
            reserve(&mut found, needed).map_err(|_| (dev, func))?;
            if found.capacity() < needed {
                return Err((dev, func));
            }
            admitted = needed;
            candidates[dev as usize * 8 + func as usize] = true;
        }
    }
    // Pass 2: capacity covers every admitted candidate, so no resolve side
    // effect (PCI command/BAR state, MMIO mapping) can be abandoned by a
    // later allocation refusal. Only the recorded candidates are resolved;
    // new or disappearing functions cannot increase the number of pushes.
    for dev in 0..32 {
        for func in 0..8 {
            if !candidates[dev as usize * 8 + func as usize] {
                continue;
            }
            if let Some(device) = resolve(dev, func) {
                found.push(device);
            }
        }
    }
    Ok(found)
}

/// Reserve every off-scratch slot before exercising any device. This keeps
/// original enumeration indices and makes refusal free of diagnostic I/O.
pub(super) fn handoff_with<T>(
    devices: Vec<T>,
    mut exercise: impl FnMut(usize, T),
    mut reserve: impl FnMut(&mut Vec<(usize, T)>, usize) -> Result<(), ()>,
) -> Result<Vec<(usize, T)>, ()> {
    let count = devices.len().saturating_sub(2);
    let mut fixtures = Vec::new();
    if count != 0 {
        reserve(&mut fixtures, count)?;
        if fixtures.capacity() < count {
            return Err(());
        }
    }
    for (index, device) in devices.into_iter().enumerate() {
        if index < 2 {
            exercise(index, device);
        } else {
            fixtures.push((index, device));
        }
    }
    Ok(fixtures)
}

/// The caller retains the value on refusal; no ownership is lost.
pub(super) fn try_box<T>(value: T) -> Result<Box<T>, T> {
    try_box_with(value, || Ok(()))
}

/// Admission hook exercises the production ownership path without exhausting
/// the host heap. The allocation itself always uses the global allocator.
pub(super) fn try_box_with<T>(
    value: T,
    admit: impl FnOnce() -> Result<(), ()>,
) -> Result<Box<T>, T> {
    if admit().is_err() {
        return Err(value);
    }
    let layout = Layout::new::<T>();
    let ptr = if layout.size() == 0 {
        NonNull::<T>::dangling().as_ptr()
    } else {
        // SAFETY: this nonzero layout is exactly T's size and alignment.
        let ptr = unsafe { alloc::alloc::alloc(layout) }.cast::<T>();
        if ptr.is_null() {
            return Err(value);
        }
        ptr
    };
    // SAFETY: ptr is aligned and either owns a T-sized global allocation or
    // is dangling for a zero-sized T. Initialize exactly once, then transfer
    // sole ownership to Box, which uses the same layout/global allocator.
    unsafe {
        ptr.write(value);
        Ok(Box::from_raw(ptr))
    }
}

/// Reserve the destination before running a constructor that may write a device.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ConstructError<E> { AllocationRefused, Open(E) }

pub(super) fn try_box_construct<T, E>(
    build: impl FnOnce() -> Result<T, E>,
) -> Result<Box<T>, ConstructError<E>> {
    try_box_construct_with(|| Ok(()), build)
}

pub(super) fn try_box_construct_with<T, E>(
    admit: impl FnOnce() -> Result<(), ()>,
    build: impl FnOnce() -> Result<T, E>,
) -> Result<Box<T>, ConstructError<E>> {
    let mut slot = try_box_with(core::mem::MaybeUninit::<T>::uninit(), admit)
        .map_err(|_| ConstructError::AllocationRefused)?;
    let value = build().map_err(ConstructError::Open)?;
    slot.write(value);
    // SAFETY: the reserved allocation has just been initialized exactly once.
    Ok(unsafe { slot.assume_init() })
}

/// Read a diagnostic file and retire its handle on every exit, including OOM.
pub(super) fn slurp_with_reserve(
    fs: &mut dyn aios_vfs::FileSystem,
    path: &aios_vfs::Path,
    cap: usize,
    mut reserve: impl FnMut(&mut Vec<u8>, usize) -> Result<(), ()>,
) -> Result<Vec<u8>, aios_vfs::VfsError> {
    use aios_vfs::{OpenFlags, VfsError};
    let handle = fs.open(path, OpenFlags::READ)?;
    let result = (|| {
        let mut out = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = fs.read(handle, &mut chunk)?;
            if n == 0 { break; }
            if n > chunk.len() { return Err(VfsError::Io); }
            reserve(&mut out, n).map_err(|_| VfsError::AllocationRefused)?;
            if out.capacity().saturating_sub(out.len()) < n {
                return Err(VfsError::AllocationRefused);
            }
            out.extend_from_slice(&chunk[..n]);
            if out.len() > cap { break; }
        }
        Ok(out)
    })();
    let close = fs.close(handle);
    match result { Err(e) => Err(e), Ok(bytes) => { close?; Ok(bytes) } }
}
