// Test the kernel parser on owned memory at every possible eight-byte alignment.
mod mm {
    use std::cell::Cell;
    use std::marker::PhantomData;

    thread_local! {
        static COVERAGE: Cell<Option<(u64, u64)>> = const { Cell::new(None) };
    }

    pub struct Coverage<'a>(PhantomData<&'a [u8]>);

    pub fn cover(bytes: &[u8]) -> Coverage<'_> {
        let start = bytes.as_ptr() as u64;
        let end = start.checked_add(bytes.len() as u64).expect("owned buffer end");
        COVERAGE.with(|c| assert!(c.replace(Some((start, end))).is_none()));
        Coverage(PhantomData)
    }

    impl Drop for Coverage<'_> {
        fn drop(&mut self) {
            COVERAGE.with(|c| c.set(None));
        }
    }

    pub fn identity_covers(addr: u64, len: u64) -> bool {
        let Some(end) = addr.checked_add(len) else { return false; };
        COVERAGE.with(|c| match c.get() {
            Some((start, limit)) => start <= addr && end <= limit,
            None => false,
        })
    }
}

include!(env!("AIOS_XSDT_PATH"));

#[test]
fn xsdt_rejects_short_headers_and_reads_only_complete_entries() {
    assert_eq!(std::mem::size_of::<AcpiHeader>(), 36);
    let values = [0x1122334455667788u64, 0xfedcba9876543210];
    for offset in 0..8 {
        for length in 0..=59u32 {
            let mut bytes = [0xa5u8; 72];
            let table = &mut bytes[offset..];
            table[0..4].copy_from_slice(b"XSDT");
            table[4..8].copy_from_slice(&length.to_le_bytes());
            table[36..44].copy_from_slice(&values[0].to_le_bytes());
            table[44..52].copy_from_slice(&values[1].to_le_bytes());
            let _coverage = mm::cover(table);
            let got = parse_xsdt(table.as_ptr() as u64);
            let expected = match length {
                0..=35 => None,
                36..=43 => Some(vec![]),
                44..=51 => Some(vec![values[0]]),
                _ => Some(values.to_vec()),
            };
            assert_eq!(got, expected, "offset {offset}, length {length}");
        }
    }

    // A revision-0 RSDP points at an RSDT: its entries are 32-bit addresses,
    // and the same walker must still reach the MADT through them.
    for offset in 0..8 {
        let mut bytes = [0xa5u8; 72];
        let table = &mut bytes[offset..];
        table[0..4].copy_from_slice(b"RSDT");
        table[4..8].copy_from_slice(&44u32.to_le_bytes());
        table[36..40].copy_from_slice(&0x8000u32.to_le_bytes());
        table[40..44].copy_from_slice(&0x9000u32.to_le_bytes());
        let _coverage = mm::cover(table);
        assert_eq!(
            parse_xsdt(table.as_ptr() as u64),
            Some(vec![0x8000u64, 0x9000u64]),
            "RSDT offset {offset}"
        );
    }
}

#[test]
fn xsdt_refuses_uncovered_header() {
    let mut bytes = [0u8; 44];
    bytes[4..8].copy_from_slice(&44u32.to_le_bytes());
    let _coverage = mm::cover(&bytes[..35]);
    assert_eq!(parse_xsdt(bytes.as_ptr() as u64), None);
}

#[test]
fn xsdt_refuses_uncovered_body() {
    let mut bytes = [0u8; 44];
    bytes[0..4].copy_from_slice(b"XSDT");
    bytes[4..8].copy_from_slice(&44u32.to_le_bytes());
    let _coverage = mm::cover(&bytes[..36]);
    assert_eq!(parse_xsdt(bytes.as_ptr() as u64), None);
}

#[test]
fn xsdt_refuses_address_overflow() {
    let bytes = [0u8; 44];
    let _coverage = mm::cover(&bytes);
    assert!(!mm::identity_covers(u64::MAX - 16, 36));
    assert_eq!(parse_xsdt(u64::MAX - 16), None);
}
