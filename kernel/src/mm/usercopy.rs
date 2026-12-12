//! Safe movement of data across the user/kernel boundary.
//!
//! Never trust a user pointer.  Every access into a user address space must go
//! through `probe_read` / `probe_write` first, and then through `copy_from_user`
//! / `copy_to_user`.
//!
//! # Fault behaviour
//!
//! The kernel services a syscall on the *process* page table, so a bad user
//! address raises a page fault.  There is no fault-recovery path yet: the
//! exception handler terminates the faulting process, and control never
//! returns to produce an error code.  We therefore **probe** each page in the
//! range (one byte per 4 KiB page) *before* the bulk copy, so a bad pointer is
//! detected up front and the process dies at a well-defined point instead of
//! part-way through a copy.  If every probe succeeds, the pages are present and
//! accessible, so the subsequent copy cannot fault.
//!
//! Probing is O(pages) while the copy is O(bytes), so the cost is negligible
//! for typical syscall buffers.  `UserMemoryError::Fault` is reserved for a
//! future recoverable-fault path; today a genuine fault never returns here.

use crate::mm::audit;
use crate::mm::vmm;

/// The upper bound of the canonical user address space on x86_64.
///
/// Re-exported from `mm::audit`, which is the single source of truth: the same
/// constant is compiled into the xtask host test suite, so the bound the
/// kernel enforces and the bound the tests assert cannot drift apart.
pub use crate::mm::audit::USER_TOP;

// `USER_MIN` (the low-address floor) and `MAX_USER_COPY` (the copy-size cap)
// are the other two halves of the shared rule; they live in `mm::audit` and
// are applied by `check_user_copy`, so they are not re-exported here — a
// second copy of either would be a second thing to keep in step.

/// Largest single copy the kernel will perform across the user boundary.
///
/// Bounds the work a syscall can ask for and stops a hostile `len` from
/// turning into an unbounded probe or copy loop. Also from `mm::audit`; the
/// `usize` form is what the copy helpers actually compare against.
pub const MAX_USER_COPY: usize = audit::MAX_USER_COPY as usize;

/// Access type for validation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UserAccess {
    Read,
    Write,
}

/// Errors from user-memory operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserMemoryError {
    /// Address is not canonical or outside the user range.
    InvalidAddress,
    /// The range overflows the address space.
    Overflow,
    /// The range exceeds the maximum permitted copy size, or a string ran past
    /// its bound without a terminator.
    TooLong,
    /// A probe fault occurred (page not present or permission mismatch).
    Fault,
    /// The range is inside the caller's own memory but the pages may not be
    /// written — a `.text` or `.rodata` destination. Distinct from
    /// `InvalidAddress` because the caller did own it, which is the difference
    /// between "you handed me a pointer to something else's memory" and "you
    /// handed me somewhere you may not write".
    NotWritable,
}

/// Copy `src` into user VA `dst` of the address space rooted at `cr3` by
/// writing through the kernel identity map of each present writable leaf.
///
/// Does **not** load CR3: this CPU must not become a shootdown target for a
/// memcpy. Page tables are identity-mapped, so `walk` plus a physical store
/// is enough. The caller must already have validated the range.
pub fn copy_out_identity(cr3: u64, dst: u64, src: &[u8]) -> Result<(), UserMemoryError> {
    if src.is_empty() {
        return Ok(());
    }
    let mut done = 0usize;
    while done < src.len() {
        let va = dst
            .checked_add(done as u64)
            .ok_or(UserMemoryError::Overflow)?;
        let Some(m) = vmm::walk(cr3, va) else {
            return Err(UserMemoryError::Fault);
        };
        if !m.attrs().present() || !m.attrs().user() || !m.attrs().writable() {
            return Err(UserMemoryError::Fault);
        }
        let page_off = (va & (vmm::PAGE_SIZE - 1)) as usize;
        let chunk = core::cmp::min(src.len() - done, vmm::PAGE_SIZE as usize - page_off);
        let dest = (m.phys & !(vmm::PAGE_SIZE - 1)) + page_off as u64;
        unsafe {
            core::ptr::copy_nonoverlapping(src.as_ptr().add(done), dest as *mut u8, chunk);
        }
        done += chunk;
    }
    Ok(())
}

/// Translate the shared range rules' error into the usercopy vocabulary.
fn range_error(e: audit::UserRangeError) -> UserMemoryError {
    match e {
        audit::UserRangeError::InvalidAddress => UserMemoryError::InvalidAddress,
        audit::UserRangeError::Overflow => UserMemoryError::Overflow,
        audit::UserRangeError::TooLong => UserMemoryError::TooLong,
    }
}

/// The one gate every user pointer passes.
///
/// Three independent checks, in this order:
///
/// 1. `mm::audit::check_user_copy` — canonicality, the low-address floor, and
///    the copy-size cap. These are pure arithmetic over `(addr, len)` and are
///    host-tested, so they are not restated here.
/// 2. `proc::current_owns_range` — the calling process must own the range.
/// 3. `proc::current_range_writable` — for `UserAccess::Write` only, the range
///    must be writable in the page table the caller is actually running under.
///
/// The second is not redundant with the first and must not be dropped. The
/// kernel services syscalls at CPL 0 without switching to the process page
/// table, so a pointer that is merely inside the user half of the address
/// space can still name kernel memory: page tables, the frame bitmap and the
/// rest of the identity map all sit below `USER_TOP`, and the kernel can read
/// and write them regardless of the USER bit. Bounds alone would let a NULL
/// pointer or a read past the end of the image return kernel data.
fn authorize(addr: u64, len: u64, access: UserAccess) -> Result<(), UserMemoryError> {
    audit::check_user_copy(addr, len).map_err(range_error)?;
    if !crate::proc::current_owns_range(addr, len) {
        return Err(UserMemoryError::InvalidAddress);
    }
    // The third check, and the one this function used to accept and ignore.
    //
    // `owns_range` answers "is this the caller's memory", which is a statement
    // about its image regions and stack. It cannot answer "may the kernel write
    // here": the caller's own read-only `.text` is owned and unwritable, and
    // before this line the two were indistinguishable, so a destination that
    // could only ever fail was accepted and the caller parked on it.
    //
    // Checked by walking the caller's page tables rather than by touching the
    // page: a refusal here costs an error code, a refusal from a faulting probe
    // costs the process.
    if access == UserAccess::Write && !crate::proc::current_range_writable(addr, len) {
        return Err(UserMemoryError::NotWritable);
    }
    Ok(())
}

/// Bounds and ownership, without any permission question.
///
/// For the one caller that must validate a buffer belonging to a process other
/// than the one on the CPU — message delivery, where the receiver is parked and
/// the sender is executing. [`validate_user_range`] with `UserAccess::Write`
/// would walk the *current* page tables, which are the sender's, and answer a
/// question nobody asked. That caller checks writability itself against the
/// receiver's `cr3`.
pub fn check_user_range_ownership(addr: u64, len: usize) -> Result<(), UserMemoryError> {
    audit::check_user_copy(addr, len as u64).map_err(range_error)?;
    if !crate::proc::current_owns_range(addr, len as u64) {
        return Err(UserMemoryError::InvalidAddress);
    }
    Ok(())
}

/// Validate `[addr, addr+len)` as a range the calling process may access with
/// the given intent.
///
/// `UserAccess::Write` now really does check writability; it used to discard the
/// argument, which made every `Write` call site believe it had a permission
/// check it did not have. `UserAccess::Read` stays bounds-plus-ownership: read
/// permission is settled by the faulting probe in `probe_read_range`, which is
/// the same question asked more cheaply when the copy is about to happen anyway.
pub fn validate_user_range(
    addr: u64,
    len: usize,
    access: UserAccess,
) -> Result<(), UserMemoryError> {
    authorize(addr, len as u64, access)
}

/// Probe a single user-space byte for read or write access.
///
/// Touches exactly `addr` — a page fault here is caught by the exception
/// handler and turned into a `Fault` error code because the handler will kill
/// the process.  Callers should use `probe_read_range` / `probe_write_range`
/// instead of this function directly.
///
/// SAFETY: the caller must ensure that `addr` has been canonicality-validated
/// first.  The actual memory access may fault; the kernel's page-fault handler
/// will kill the process.
#[inline(always)]
pub fn probe_read_byte(addr: u64) -> Result<(), UserMemoryError> {
    let ptr = addr as *const u8;
    // SAFETY: `addr` was validated as canonical user space by the caller.
    // A fault here is the expected signal for invalid memory.
    unsafe {
        let _byte = core::ptr::read_volatile(ptr);
    }
    Ok(())
}

/// Probe a single user-space byte for write access.
///
/// Uses a read-modify-write so that probing does not alter the destination:
/// the byte is read and written back unchanged.  Writing a fixed value here
/// would corrupt the first byte of every page in the probed buffer.
///
/// SAFETY: the caller must ensure that `addr` has been canonicality-validated.
#[inline(always)]
pub fn probe_write_byte(addr: u64) -> Result<(), UserMemoryError> {
    let ptr = addr as *mut u8;
    // SAFETY: `addr` was validated as canonical user space by the caller.
    // A fault here is the expected signal for invalid memory.
    unsafe {
        let byte = core::ptr::read_volatile(ptr);
        core::ptr::write_volatile(ptr, byte);
    }
    Ok(())
}

/// Probe every page in `[addr, addr+len)` for read access.
///
/// Touching one byte per page guarantees that a missing or inaccessible page
/// is detected *before* the bulk copy, so a bad pointer kills the process at a
/// well-defined point instead of part-way through a copy.
pub fn probe_read_range(addr: u64, len: usize) -> Result<(), UserMemoryError> {
    validate_user_range(addr, len, UserAccess::Read)?;
    if len == 0 {
        return Ok(());
    }
    let mut cursor = addr;
    let end = addr + len as u64;
    loop {
        probe_read_byte(cursor)?;
        cursor = align_up(cursor + 1, vmm::PAGE_SIZE);
        if cursor >= end {
            break;
        }
    }
    probe_read_byte(end - 1)?;
    Ok(())
}

/// Probe every page in `[addr, addr+len)` for write access.
pub fn probe_write_range(addr: u64, len: usize) -> Result<(), UserMemoryError> {
    validate_user_range(addr, len, UserAccess::Write)?;
    if len == 0 {
        return Ok(());
    }
    let mut cursor = addr;
    let end = addr + len as u64;
    loop {
        probe_write_byte(cursor)?;
        cursor = align_up(cursor + 1, vmm::PAGE_SIZE);
        if cursor >= end {
            break;
        }
    }
    probe_write_byte(end - 1)?;
    Ok(())
}

/// Read one `Copy` value from a user address.
///
/// Probes the value's whole footprint first, so an unmapped or read-protected
/// address kills only the calling process. Uses an unaligned read: user
/// buffers carry no alignment guarantee.
pub fn read_user_value<T: Copy>(addr: u64) -> Result<T, UserMemoryError> {
    let len = core::mem::size_of::<T>();
    probe_read_range(addr, len)?;
    // SAFETY: probe_read_range verified every page in [addr, addr+len) is
    // readable, so this read cannot fault.
    Ok(unsafe { core::ptr::read_unaligned(addr as *const T) })
}

/// Write one `Copy` value to a user address.
///
/// Probes the footprint for writability first, so a read-only or unmapped
/// destination kills only the calling process.
pub fn write_user_value<T: Copy>(addr: u64, value: T) -> Result<(), UserMemoryError> {
    let len = core::mem::size_of::<T>();
    probe_write_range(addr, len)?;
    // SAFETY: probe_write_range verified every page in [addr, addr+len) is
    // writable, so this write cannot fault.
    unsafe { core::ptr::write_unaligned(addr as *mut T, value) };
    Ok(())
}

/// Copy a NUL-terminated string out of user space, bounded by `max_len`.
///
/// Returns the bytes without the terminator. A string that is not terminated
/// within `max_len` is rejected with [`UserMemoryError::TooLong`] rather than
/// copied truncated, so callers never see an unterminated buffer. `max_len`
/// itself is capped at [`MAX_USER_COPY`].
///
/// Probes each byte before reading it, so an unmapped page kills only the
/// calling process instead of faulting part-way through the copy.
pub fn copy_user_string(addr: u64, max_len: usize) -> Result<alloc::vec::Vec<u8>, UserMemoryError> {
    let max_len = if max_len > MAX_USER_COPY {
        MAX_USER_COPY
    } else {
        max_len
    };
    validate_user_range(addr, max_len, UserAccess::Read)?;

    let mut out = alloc::vec::Vec::new();
    let mut i = 0usize;
    while i < max_len {
        let byte = read_user_value::<u8>(addr + i as u64)?;
        if byte == 0 {
            return Ok(out);
        }
        out.push(byte);
        i += 1;
    }
    Err(UserMemoryError::TooLong)
}

/// Copy data from user space to a kernel buffer.
///
/// `src_addr` is a user-space address; `dst` is a kernel buffer of at least
/// `len` bytes.  The range is probed page-by-page before the copy so that a
/// missing user page kills the process at a well-defined point rather than
/// part-way through the copy.
pub fn copy_from_user(dst: &mut [u8], src_addr: u64, len: usize) -> Result<(), UserMemoryError> {
    // A zero-length copy is a no-op, and `authorize` rejects a zero-length
    // range outright (a process cannot "own" nothing), so it is handled here.
    if len == 0 {
        return Ok(());
    }
    // Fast reject before the probe loop rather than after it: an oversized
    // request would otherwise be probed page by page first. `authorize`
    // enforces the same bound from the same constant, so the two cannot
    // disagree — this one just fails sooner.
    if len > MAX_USER_COPY {
        return Err(UserMemoryError::TooLong);
    }
    probe_read_range(src_addr, len)?;

    let src_ptr = src_addr as *const u8;
    // SAFETY: `probe_read_range` above verified that every page in
    // `[src_addr, src_addr+len)` is readable, so this copy cannot fault.
    unsafe {
        core::ptr::copy_nonoverlapping(src_ptr, dst.as_mut_ptr(), len);
    }
    Ok(())
}

/// Copy data from a kernel buffer to user space.
///
/// The range is probed for writability before the copy so that a missing or
/// read-only user page kills the process at a well-defined point rather than
/// part-way through the copy.  Probing uses a read-modify-write, so a
/// read-only destination is detected without altering its contents.
pub fn copy_to_user(dst_addr: u64, src: &[u8]) -> Result<(), UserMemoryError> {
    if src.is_empty() {
        return Ok(());
    }
    if src.len() > MAX_USER_COPY {
        return Err(UserMemoryError::TooLong);
    }
    probe_write_range(dst_addr, src.len())?;

    let dst_ptr = dst_addr as *mut u8;
    // SAFETY: `probe_write_range` verified writability of every page.
    unsafe {
        core::ptr::copy_nonoverlapping(src.as_ptr(), dst_ptr, src.len());
    }
    Ok(())
}

/// Round `x` up to the next multiple of `align` (power-of-two).
const fn align_up(x: u64, align: u64) -> u64 {
    (x + align - 1) & !(align - 1)
}
