#[path = "../../kernel/src/input/mirror.rs"]
mod mirror;

#[test]
fn framebuffer_output_keeps_order_across_overflow_and_wrap() {
    mirror::write_bytes(b"before arm");
    assert!(!mirror::pending());
    mirror::arm();
    mirror::write_bytes(b"a\r\nb\0");
    assert_eq!((0..4).map(|_| mirror::pop().unwrap()).collect::<Vec<_>>(), b"a\nb\0");
    assert_eq!(mirror::pop(), None);
    assert!(!mirror::take_truncated());

    let bytes: Vec<u8> = (0..4095).map(|i| 32 + (i % 90) as u8).collect();
    mirror::write_bytes(&bytes);
    assert!(!mirror::take_truncated());
    mirror::write_bytes(b"excess");
    for &byte in &bytes[..123] { assert_eq!(mirror::pop(), Some(byte)); }
    mirror::write_bytes(&bytes[..123]);
    for &byte in bytes[123..].iter().chain(&bytes[..123]) {
        assert_eq!(mirror::pop(), Some(byte));
    }
    assert_eq!(mirror::pop(), None);
    assert!(mirror::pending());
    assert!(mirror::take_truncated());
    assert!(!mirror::take_truncated());
    assert!(!mirror::pending());
    mirror::write_bytes(&[b'Z'; 4096]);
    mirror::arm();
    assert!(!mirror::pending());
    assert_eq!(mirror::pop(), None);
}
