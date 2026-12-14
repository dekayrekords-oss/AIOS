// Test the kernel parser on owned memory at every possible eight-byte alignment.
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
}
