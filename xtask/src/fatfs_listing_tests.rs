//! Real FAT listings and the same fallible name/entry builder used by read_dir.
#[path = "../../storage/fatfs/src/dir_listing.rs"]
mod dir_listing;

use aios_fatfs::{decode_83, encode_83, make_entry, FatFilesystem, FAT_EOC};
use aios_storage_block::MemoryBlock;
use aios_vfs::{DirEntry, FileSystem, FileType, Path, VfsError};
use std::cell::Cell;

fn entry(name: &str, directory: bool, size: u32) -> [u8; 32] {
    make_entry(&encode_83(name).unwrap(), if directory { 0x10 } else { 0x20 }, 0, size)
}

#[test]
fn directory_names_order_filters_and_metadata_cross_sectors_and_clusters() {
    const SECTOR: usize = 512;
    let total = 3 + 64 * 2;
    let mut image = vec![0; total * SECTOR];
    image[11..13].copy_from_slice(&(SECTOR as u16).to_le_bytes());
    image[13] = 2;
    image[14..16].copy_from_slice(&1u16.to_le_bytes());
    image[16] = 2;
    image[32..36].copy_from_slice(&(total as u32).to_le_bytes());
    image[36..40].copy_from_slice(&1u32.to_le_bytes());
    image[44..48].copy_from_slice(&2u32.to_le_bytes());
    image[510..512].copy_from_slice(&[0x55, 0xaa]);
    for copy in 0..2 {
        for (cluster, value) in [0x0fff_fff8u32, FAT_EOC, 3, FAT_EOC].into_iter().enumerate() {
            let offset = (1 + copy) * SECTOR + cluster * 4;
            image[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
    }
    // Two linked, two-sector clusters. Deleted slots prevent an early end marker.
    for slot in 0..64 { image[3 * SECTOR + slot * 32] = 0xe5; }
    let mut high = entry("x.bin", false, 42);
    high[..11].copy_from_slice(&[0xe9, b' ', b'A', 0, b' ', b' ', b' ', b' ', 0xff, 0, b' ']);
    let mut lfn = entry("skip.txt", false, 1);
    lfn[11] = 0x0f;
    let mut volume = entry("volume", false, 0);
    volume[11] = 0x08;
    let mut dot = [b' '; 32];
    dot[0] = b'.';
    dot[11] = 0x10;
    let mut dotdot = dot;
    dotdot[1] = b'.';
    for (slot, value) in [
        (0, entry("alpha.txt", false, 123)), (1, lfn), (2, volume),
        (3, dot), (4, dotdot), (15, entry("folder", true, 999)),
        (16, high), (31, entry("edge.dat", false, 512)),
        (32, entry("next", false, 0)), (50, entry("hidden.txt", false, 99)),
    ] {
        let offset = 3 * SECTOR + slot * 32;
        image[offset..offset + 32].copy_from_slice(&value);
    }
    image[3 * SECTOR + 49 * 32] = 0;
    let mut fs = FatFilesystem::open(Box::new(MemoryBlock::new(image, SECTOR as u32))).unwrap();
    let entries = fs.read_dir(&Path::parse("/").unwrap()).unwrap();
    let expected = [
        ("ALPHA.TXT", FileType::File, 123), ("FOLDER", FileType::Dir, 0),
        ("éA.ÿ", FileType::File, 42), ("EDGE.DAT", FileType::File, 512),
        ("NEXT", FileType::File, 0),
    ];
    assert_eq!(entries.len(), expected.len());
    for (actual, (name, file_type, len)) in entries.iter().zip(expected) {
        assert_eq!((&*actual.name, actual.file_type, actual.len), (name, file_type, len));
    }
}

#[test]
fn short_name_ownership_reserves_exact_utf8_bytes_without_growth() {
    let check = |raw: [u8; 32], expected: &str| {
        let decoded = dir_listing::ShortName::from_entry(&raw);
        assert_eq!(decoded.utf8_len(), expected.len());
        let admitted_capacity = Cell::new(0);
        let calls = Cell::new(0);
        let name = decoded.owned_with_reserve(&mut |text, bytes| {
            calls.set(calls.get() + 1);
            assert!(text.is_empty());
            assert_eq!(bytes, expected.len());
            dir_listing::reserve_name(text, bytes)?;
            admitted_capacity.set(text.capacity());
            Ok(())
        }).unwrap();
        assert_eq!(calls.get(), 1);
        assert_eq!(name, expected);
        assert_eq!(name.capacity(), admitted_capacity.get());
        assert_eq!(decode_83(&raw), expected);
    };
    // Exhaust every on-disk byte value, including non-ASCII byte-as-char semantics.
    for byte in 0..=255u8 {
        let mut raw = [0; 32];
        raw[..11].fill(byte);
        let expected = if byte == 0 || byte == b' ' {
            String::new()
        } else {
            format!("{}.{}", char::from(byte).to_string().repeat(8), char::from(byte).to_string().repeat(3))
        };
        check(raw, &expected);
    }
    let mut raw = [0; 32];
    raw[..11].copy_from_slice(b" A B\0 C  X ");
    check(raw, "ABC.X");
    raw[..8].fill(b' ');
    check(raw, ".X");
    raw[8..11].fill(b' ');
    check(raw, "");
}

#[test]
fn listing_entry_reservation_refuses_before_name_or_partial_result() {
    for failed_call in 1..=2 {
        let entry_calls = Cell::new(0);
        let name_calls = Cell::new(0);
        let result = (|| -> Result<Vec<DirEntry>, VfsError> {
            let mut listing = dir_listing::Listing::new(
                |entries: &mut Vec<DirEntry>, additional| {
                    assert_eq!(entries.len(), entries.capacity());
                    assert_eq!(additional, 1);
                    entry_calls.set(entry_calls.get() + 1);
                    if entry_calls.get() == failed_call { return Err(VfsError::AllocationRefused); }
                    // Force a later growth boundary; production may reserve more.
                    entries.try_reserve_exact(additional).map_err(|_| VfsError::AllocationRefused)
                },
                |name: &mut String, bytes| {
                    name_calls.set(name_calls.get() + 1);
                    dir_listing::reserve_name(name, bytes)
                },
            );
            for index in 0..3 {
                listing.push(&entry("file.txt", false, index), FileType::File, u64::from(index))?;
            }
            Ok(listing.finish())
        })();
        assert_eq!(result, Err(VfsError::AllocationRefused));
        assert_eq!(entry_calls.get(), failed_call);
        assert_eq!(name_calls.get(), failed_call - 1);
    }
}

#[test]
fn listing_name_reservation_refuses_without_publishing_previous_entries() {
    for failed_call in 1..=2 {
        let name_calls = Cell::new(0);
        let result = (|| -> Result<Vec<DirEntry>, VfsError> {
            let mut listing = dir_listing::Listing::new(
                dir_listing::reserve_entries,
                |name: &mut String, bytes| {
                    name_calls.set(name_calls.get() + 1);
                    if name_calls.get() == failed_call { return Err(VfsError::AllocationRefused); }
                    dir_listing::reserve_name(name, bytes)
                },
            );
            for index in 0..3 {
                listing.push(&entry("file.txt", false, index), FileType::File, u64::from(index))?;
            }
            Ok(listing.finish())
        })();
        assert_eq!(result, Err(VfsError::AllocationRefused));
        assert_eq!(name_calls.get(), failed_call);
    }
    // Normal admission uses the same callbacks as read_dir and retains metadata.
    let mut listing = dir_listing::Listing::new(dir_listing::reserve_entries, dir_listing::reserve_name);
    listing.push(&entry("one.txt", false, 7), FileType::File, 7).unwrap();
    listing.push(&entry("two", true, 99), FileType::Dir, 0).unwrap();
    let entries = listing.finish();
    assert_eq!(entries.len(), 2);
    assert_eq!((&*entries[0].name, entries[0].file_type, entries[0].len), ("ONE.TXT", FileType::File, 7));
    assert_eq!((&*entries[1].name, entries[1].file_type, entries[1].len), ("TWO", FileType::Dir, 0));
}
