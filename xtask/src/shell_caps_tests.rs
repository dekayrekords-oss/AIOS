//! Production static capability labels and bit definitions, compiled verbatim.
include!(concat!(env!("OUT_DIR"), "/shell_caps.rs"));

#[test]
fn caps_names_keep_console_labels_in_write_then_read_order() {
    for (bits, expected) in [
        (0, ""),
        (CAP_CONSOLE_WRITE, "write"),
        (CAP_CONSOLE_READ, "read"),
        (CAP_CONSOLE_WRITE | CAP_CONSOLE_READ, "write|read"),
    ] {
        let names: &'static str = cap_names(bits);
        assert_eq!(names, expected);
    }
}

#[test]
fn caps_names_ignore_unlisted_bits_and_keep_empty_names() {
    let unlisted = !(CAP_CONSOLE_WRITE | CAP_CONSOLE_READ);
    for extra in [1 << 2, 1 << 3, 1 << 63, unlisted] {
        assert_eq!(extra & (CAP_CONSOLE_WRITE | CAP_CONSOLE_READ), 0);
        for (bits, expected) in [
            (0, ""),
            (CAP_CONSOLE_WRITE, "write"),
            (CAP_CONSOLE_READ, "read"),
            (CAP_CONSOLE_WRITE | CAP_CONSOLE_READ, "write|read"),
        ] {
            let names: &'static str = cap_names(bits | extra);
            assert_eq!(names, expected);
        }
    }
}
