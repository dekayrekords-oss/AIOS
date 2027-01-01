//! Allocation-free boot diagnostics shared by the kernel and host tests.

/// Preserve the raw serial stream, then attempt firmware text only before exit.
pub fn message(
    bytes: &[u8],
    services_live: bool,
    mut serial: impl FnMut(u8),
    console: impl FnMut(&[u16]) -> bool,
) {
    for &byte in bytes { serial(byte); }
    if services_live { console_bytes(bytes, console); }
}

/// Null-terminated UTF-16 chunks for ConOut. Errors stop output without retry.
/// Invalid UTF-8 and embedded NULs cannot truncate the rest of a diagnostic.
pub fn console_bytes(bytes: &[u8], console: impl FnMut(&[u16]) -> bool) -> bool {
    let mut previous_cr = false;
    console_bytes_with_state(bytes, &mut previous_cr, console)
}

fn console_bytes_with_state(
    bytes: &[u8], previous_cr: &mut bool, console: impl FnMut(&[u16]) -> bool,
) -> bool {
    match core::str::from_utf8(bytes) {
        Ok(text) => console_units(text.encode_utf16(), previous_cr, console),
        Err(_) => console_units(bytes.iter().map(|&b| {
            if b.is_ascii() { b as u16 } else { 0xfffd }
        }), previous_cr, console),
    }
}

fn console_units(
    units: impl Iterator<Item = u16>, previous_cr: &mut bool,
    mut console: impl FnMut(&[u16]) -> bool,
) -> bool {
    let mut buffer = [0u16; 128];
    let mut used = 0;
    for unit in units {
        let unit = if unit == 0 { 0xfffd } else { unit };
        let pair = if unit == 10 && !*previous_cr { [13, 10] } else { [unit, 0] };
        let count = if unit == 10 && !*previous_cr { 2 } else { 1 };
        *previous_cr = unit == 13;
        for &value in &pair[..count] {
            buffer[used] = value;
            used += 1;
            if used == buffer.len() - 1 {
                buffer[used] = 0;
                if !console(&buffer[..=used]) { return false; }
                used = 0;
            }
        }
    }
    if used == 0 { return true; }
    buffer[used] = 0;
    console(&buffer[..=used])
}

/// Format a panic reason directly to firmware text, without a heap string.
/// Since Stage E6a-2 the kernel panic path formats nothing and sends
/// pre-rendered bytes through `console_bytes`; this stays for the host tests.
#[allow(dead_code)]
pub fn console_format(args: core::fmt::Arguments<'_>, mut output: impl FnMut(&[u16]) -> bool) {
    struct Writer<'a, F> { output: &'a mut F, previous_cr: bool }
    impl<F: FnMut(&[u16]) -> bool> core::fmt::Write for Writer<'_, F> {
        fn write_str(&mut self, text: &str) -> core::fmt::Result {
            if console_bytes_with_state(text.as_bytes(), &mut self.previous_cr, &mut *self.output) { Ok(()) }
            else { Err(core::fmt::Error) }
        }
    }
    let _ = core::fmt::write(&mut Writer { output: &mut output, previous_cr: false }, args);
}
