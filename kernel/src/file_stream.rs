//! Pure ABI helpers for large read-only file streaming (M2-3).
//!
//! Kept separate from `syscall.rs` so the exact bounds and seek decoding the
//! kernel uses can also run in the host test suite. No allocation, locks, or
//! architecture-specific state lives here.

/// Largest `SYS_FILE_READ` request accepted in one syscall. This matches the
/// user-copy ceiling and is page-aligned, so a model reader can stream a large
/// GGUF in 64 KiB syscall chunks instead of 100k+ 4 KiB transitions.
pub const MAX_FILE_READ: usize = 64 * 1024;

/// Bounce buffer kept on the syscall stack. The syscall services a 64 KiB
/// request as a sequence of bounded VFS reads; it never puts a 64 KiB array on
/// the kernel stack.
pub const FILE_READ_BOUNCE: usize = 4 * 1024;

/// Decoded `SYS_FILE_SEEK` anchor. `Start` preserves the full unsigned domain;
/// `Current` and `End` use the signed displacement carried in the ABI word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeekAnchor {
    Start(u64),
    Current(i64),
    End(i64),
}

/// Decode the syscall's `(offset, whence)` pair. Invalid whence values are
/// rejected before any filesystem cursor can change.
pub fn decode_seek(offset: u64, whence: u64) -> Option<SeekAnchor> {
    match whence {
        0 => Some(SeekAnchor::Start(offset)),
        1 => Some(SeekAnchor::Current(offset as i64)),
        2 => Some(SeekAnchor::End(offset as i64)),
        _ => None,
    }
}

/// Cap a caller's read request at the streaming ABI bound.
pub const fn capped_read_len(len: usize) -> usize {
    if len > MAX_FILE_READ {
        MAX_FILE_READ
    } else {
        len
    }
}

/// Size of the next bounded VFS read within a capped request.
pub const fn bounce_len(remaining: usize) -> usize {
    if remaining > FILE_READ_BOUNCE {
        FILE_READ_BOUNCE
    } else {
        remaining
    }
}
