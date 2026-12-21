//! Public short-name encoding and real filesystem path probes.
use aios_fatfs::{encode_83, FatFilesystem, FAT_EOC};
use aios_storage_block::MemoryBlock;
use aios_vfs::{FileSystem, FileType, OpenFlags, Path, VfsError};

fn padded(base: &[u8], extension: &[u8]) -> [u8; 11] {
    let mut result = [b' '; 11];
    result[..base.len()].copy_from_slice(base);
    result[8..8 + extension.len()].copy_from_slice(extension);
    result
}

#[test]
fn short_names_keep_ascii_padding_alias_and_sanitization_rules() {
    for name in ["", ".", ".."] { assert_eq!(encode_83(name), None); }
    for (name, base, extension) in [
        ("a", "A", ""), ("name.txt", "NAME", "TXT"),
        ("abcdefgh.xyz", "ABCDEFGH", "XYZ"), ("abcdefghi.xyz", "ABCDEF~1", "XYZ"),
        ("verylongfilename.abcdef", "VERYLO~1", "ABC"),
        (".hidden", "", "HID"), ("foo.", "FOO", ""),
        ("a.b.c", "A_B", "C"), ("...", "__", ""),
        ("$%-_@`~!.#()", "$%-_@`~!", "#()"),
        ("mixed space.txt", "MIXED_~1", "TXT"),
    ] {
        assert_eq!(encode_83(name), Some(padded(base.as_bytes(), extension.as_bytes())), "{name:?}");
    }
    // All ASCII bytes, including controls and separators, keep their old byte policy.
    const ALLOWED: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789$%-_@`~!#(){}^";
    for byte in 0..=127u8 {
        let mut name = String::from("x");
        name.push(char::from(byte));
        name.push_str(".abc");
        let upper = byte.to_ascii_uppercase();
        let sanitized = if ALLOWED.contains(&upper) { upper } else { b'_' };
        assert_eq!(encode_83(&name), Some(padded(&[b'X', sanitized], b"ABC")), "ASCII byte {byte}");
    }
}

#[test]
fn short_names_keep_unicode_expansion_and_utf8_byte_boundaries() {
    for (name, base, extension) in [
        ("straße.txt", "STRASSE", "TXT"),
        ("ßßßß.ext", "SSSSSSSS", "EXT"),
        ("ßßßßa.ext", "SSSSSS~1", "EXT"),
        ("ﬃﬃﬃ.txt", "FFIFFI~1", "TXT"),
        ("é.txt", "__", "TXT"),
        ("éééé.txt", "________", "TXT"),
        ("ééééx.txt", "______~1", "TXT"),
        ("abcdefé.txt", "ABCDEF__", "TXT"),
        ("abcdefég.txt", "ABCDEF~1", "TXT"),
        ("abcdeéxy.téx", "ABCDE_~1", "T__"),
        ("ςσ.txt", "____", "TXT"),
        ("ıiİ.txt", "II__", "TXT"),
        ("🙂.éé", "____", "___"),
    ] {
        assert_eq!(encode_83(name), Some(padded(base.as_bytes(), extension.as_bytes())), "{name:?}");
    }
}

fn filesystem() -> FatFilesystem {
    // Small valid FAT32 fixture: two mirrored FATs, 64 two-sector data clusters.
    const SECTOR: usize = 512;
    let total = 3 + 64 * 2;
    let mut bytes = vec![0; total * SECTOR];
    bytes[11..13].copy_from_slice(&(SECTOR as u16).to_le_bytes());
    bytes[13] = 2;
    bytes[14..16].copy_from_slice(&1u16.to_le_bytes());
    bytes[16] = 2;
    bytes[32..36].copy_from_slice(&(total as u32).to_le_bytes());
    bytes[36..40].copy_from_slice(&1u32.to_le_bytes());
    bytes[44..48].copy_from_slice(&2u32.to_le_bytes());
    bytes[510..512].copy_from_slice(&[0x55, 0xaa]);
    for copy in 0..2 {
        for (cluster, value) in [0x0fff_fff8u32, FAT_EOC, FAT_EOC].into_iter().enumerate() {
            let offset = (1 + copy) * SECTOR + cluster * 4;
            bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
    }
    FatFilesystem::open(Box::new(MemoryBlock::new(bytes, SECTOR as u32))).unwrap()
}

#[test]
fn nested_probes_resolve_normalized_components_case_and_unicode_aliases() {
    let mut fs = filesystem();
    fs.create_dir(&Path::parse("/Docs").unwrap()).unwrap();
    fs.create_dir(&Path::parse("/Docs/Sub.Dir").unwrap()).unwrap();
    let original = Path::parse("/Docs/Sub.Dir/straße.txt").unwrap();
    let handle = fs.open(&original, OpenFlags::CREATE).unwrap();
    assert_eq!(fs.write(handle, b"nested payload").unwrap(), 14);
    fs.close(handle).unwrap();
    let equivalent = Path::parse("//docs/./sub.dir//STRASSE.txt").unwrap();
    for path in [&original, &equivalent] {
        let stat = fs.stat(path).unwrap();
        assert_eq!((stat.file_type, stat.len), (FileType::File, 14));
        let handle = fs.open(path, OpenFlags::READ).unwrap();
        let mut bytes = [0; 32];
        assert_eq!(fs.read(handle, &mut bytes).unwrap(), 14);
        assert_eq!(&bytes[..14], b"nested payload");
        fs.close(handle).unwrap();
    }
    let listed = fs.read_dir(&Path::parse("/docs/sub.dir").unwrap()).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].name, "STRASSE.TXT");
}

#[test]
fn nested_probe_errors_keep_root_missing_and_wrong_type_answers() {
    let mut fs = filesystem();
    fs.create_dir(&Path::parse("/dir").unwrap()).unwrap();
    let file = Path::parse("/dir/file.txt").unwrap();
    let handle = fs.open(&file, OpenFlags::CREATE).unwrap();
    fs.close(handle).unwrap();
    for root in ["/", ""] {
        let path = Path::parse(root).unwrap();
        let stat = fs.stat(&path).unwrap();
        assert_eq!((stat.file_type, stat.len), (FileType::Dir, 0));
        assert_eq!(fs.open(&path, OpenFlags::READ), Err(VfsError::IsDir));
    }
    assert_eq!(fs.stat(&Path::parse("/dir").unwrap()).unwrap().file_type, FileType::Dir);
    assert_eq!(fs.open(&Path::parse("/dir").unwrap(), OpenFlags::READ), Err(VfsError::NotFile));
    assert_eq!(fs.stat(&Path::parse("/dir/missing.txt").unwrap()), Err(VfsError::NotFound));
    assert_eq!(fs.stat(&Path::parse("/dir/file.txt/child").unwrap()), Err(VfsError::NotDir));
    assert_eq!(fs.read_dir(&file), Err(VfsError::NotDir));
}
