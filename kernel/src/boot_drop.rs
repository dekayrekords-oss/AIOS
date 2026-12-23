//! One boot-time sample. The largest line is 22 + 20 + 16 bytes.
pub(crate) fn summary(mut drops: u64, truncated: bool, buf: &mut [u8; 64]) -> Option<&str> {
    if drops == 0 && !truncated {
        return None;
    }
    let prefix = b"[BOOT] drops: console=";
    let suffix = if truncated {
        b" mirror_trunc=1\n"
    } else {
        b" mirror_trunc=0\n"
    };
    let mut pos = buf.len() - suffix.len();
    buf[pos..].copy_from_slice(suffix);
    loop {
        pos -= 1;
        buf[pos] = b'0' + (drops % 10) as u8;
        drops /= 10;
        if drops == 0 {
            break;
        }
    }
    pos -= prefix.len();
    buf[pos..pos + prefix.len()].copy_from_slice(prefix);
    core::str::from_utf8(&buf[pos..]).ok()
}
