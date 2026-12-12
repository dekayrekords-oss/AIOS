//! Host tests for the exact M2-3 streaming ABI helpers used by the kernel.

#[path = "../../kernel/src/file_stream.rs"]
mod file_stream;

use file_stream::{
    bounce_len, capped_read_len, decode_seek, SeekAnchor, FILE_READ_BOUNCE, MAX_FILE_READ,
};

#[test]
fn read_cap_is_page_aligned_and_matches_the_user_copy_ceiling() {
    assert_eq!(MAX_FILE_READ, 64 * 1024);
    assert_eq!(MAX_FILE_READ % 4096, 0);
    assert_eq!(capped_read_len(0), 0);
    assert_eq!(capped_read_len(1), 1);
    assert_eq!(capped_read_len(4096), 4096);
    assert_eq!(capped_read_len(MAX_FILE_READ), MAX_FILE_READ);
    assert_eq!(capped_read_len(MAX_FILE_READ + 1), MAX_FILE_READ);
    assert_eq!(capped_read_len(usize::MAX), MAX_FILE_READ);
}

#[test]
fn bounce_loop_covers_a_large_request_without_a_large_kernel_stack_buffer() {
    assert_eq!(FILE_READ_BOUNCE, 4096);
    let mut remaining = capped_read_len(MAX_FILE_READ * 3);
    let mut chunks = 0;
    let mut total = 0;
    while remaining != 0 {
        let n = bounce_len(remaining);
        assert!(n > 0 && n <= FILE_READ_BOUNCE);
        assert_eq!(
            bounce_len(remaining - n),
            if remaining - n > FILE_READ_BOUNCE {
                FILE_READ_BOUNCE
            } else {
                remaining - n
            }
        );
        total += n;
        remaining -= n;
        chunks += 1;
    }
    assert_eq!(total, MAX_FILE_READ);
    assert_eq!(chunks, 16);
}

#[test]
fn seek_decode_preserves_start_and_signed_relative_displacements() {
    assert_eq!(decode_seek(u64::MAX, 0), Some(SeekAnchor::Start(u64::MAX)));
    assert_eq!(decode_seek(0, 1), Some(SeekAnchor::Current(0)));
    assert_eq!(
        decode_seek((-1i64) as u64, 1),
        Some(SeekAnchor::Current(-1))
    );
    assert_eq!(decode_seek(4096, 2), Some(SeekAnchor::End(4096)));
    assert_eq!(
        decode_seek((-4096i64) as u64, 2),
        Some(SeekAnchor::End(-4096))
    );
    assert_eq!(decode_seek(0, 3), None);
    assert_eq!(decode_seek(0, u64::MAX), None);
}
