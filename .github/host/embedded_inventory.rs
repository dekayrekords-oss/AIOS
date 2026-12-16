//! Host-only source inventory and linked-image check. Never launches an image.
#![forbid(unsafe_code)]

extern crate alloc;
#[path = "../../kernel/src/embedded.rs"]
mod embedded;

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

type Check<T> = Result<T, &'static str>;

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
}

fn program_names<'a>(table: &[(&'a str, &[u8])]) -> Check<BTreeSet<&'a str>> {
    let mut names = BTreeSet::new();
    for &(name, bytes) in table {
        if !valid_name(name) || !names.insert(name) {
            return Err("invalid or duplicate program name");
        }
        if bytes.len() < 64 || &bytes[..7] != b"\x7fELF\x02\x01\x01"
            || bytes[16..20] != [2, 0, 62, 0]
        {
            return Err("expected an x86-64 little-endian ELF executable");
        }
    }
    if names.is_empty() {
        return Err("empty program table");
    }
    Ok(names)
}

fn inventory() -> Check<BTreeSet<&'static str>> {
    let names = program_names(embedded::PROGRAMS)?;
    let list = embedded::list_names();
    if list.split_whitespace().ne(embedded::PROGRAMS.iter().map(|(name, _)| *name)) {
        return Err("kernel program listing differs from table");
    }
    let dir = Path::new("kernel/embedded");
    if dir.is_symlink() || !dir.is_dir() {
        return Err("expected embedded directory");
    }
    let mut count = 0usize;
    for entry in fs::read_dir(dir).map_err(|_| "cannot read embedded directory")? {
        let entry = entry.map_err(|_| "cannot read program entry")?;
        let name = entry.file_name().into_string().map_err(|_| "invalid filename")?;
        if !entry.file_type().map_err(|_| "unknown file type")?.is_file()
            || !names.contains(name.as_str())
        {
            return Err("unexpected program or nonregular input");
        }
        let bytes = fs::read(entry.path()).map_err(|_| "cannot read program")?;
        if embedded::find(&name) != Some(bytes.as_slice()) {
            return Err("kernel program lookup does not match the named file");
        }
        count += 1;
    }
    if count != names.len() {
        return Err("missing program file");
    }
    Ok(names)
}

fn value<const N: usize>(data: &[u8], pos: usize) -> Check<[u8; N]> {
    data.get(pos..).and_then(|rest| rest.get(..N))
        .and_then(|bytes| bytes.try_into().ok()).ok_or("truncated PE header")
}

fn word(data: &[u8], pos: usize) -> Check<usize> {
    Ok(usize::from(u16::from_le_bytes(value(data, pos)?)))
}

fn dword(data: &[u8], pos: usize) -> Check<usize> {
    Ok(u32::from_le_bytes(value(data, pos)?) as usize)
}

struct KernelImage<'a> {
    data: Vec<&'a [u8]>,
    entry_rva: usize,
    entry_offset: usize,
}

// Check the linked file, without loading or executing it. Count complete program
// bytes only in initialized readable data. For this kernel the EFI entry point
// must also have a unique file-backed location in executable, retained code.
fn inspect_kernel(image: &[u8]) -> Check<KernelImage<'_>> {
    if !image.starts_with(b"MZ") {
        return Err("missing DOS signature");
    }
    let pe = image.get(dword(image, 0x3c)?..).ok_or("invalid PE offset")?;
    if !pe.starts_with(b"PE\0\0") || word(pe, 4)? != 0x8664 {
        return Err("expected AMD64 PE");
    }
    let count = word(pe, 6)?;
    let opt = word(pe, 20)?;
    if !(1..=96).contains(&count) || opt < 112 || word(pe, 24)? != 0x20b
        || word(pe, 24 + 68)? != 10
    {
        return Err("expected PE32+ EFI application");
    }
    let size = dword(pe, 24 + 56)?;
    let headers = dword(pe, 24 + 60)?;
    let table = 24 + opt;
    if headers > image.len() || headers < (image.len() - pe.len()) + table + 40 * count {
        return Err("invalid PE section table");
    }
    let entry_rva = dword(pe, 24 + 16)?;
    if entry_rva < headers || entry_rva >= size {
        return Err("EFI entry outside the image body");
    }
    let mut entry_offset = None;
    let mut regions = Vec::new();
    for i in 0..count {
        let s = table + i * 40;
        let flags = dword(pe, s + 36)?;
        let virtual_size = dword(pe, s + 8)?;
        let virtual_start = dword(pe, s + 12)?;
        let raw_size = dword(pe, s + 16)?;
        let raw = dword(pe, s + 20)?;
        // Count possible owners before ignoring empty-raw sections. A second
        // mapping through padding or zero-filled memory is also ambiguous.
        if let Some(delta) = entry_rva.checked_sub(virtual_start) {
            if delta < virtual_size.max(raw_size) {
                const CODE_EXECUTE: usize = 0x2000_0020;
                const DISCARDABLE: usize = 0x0200_0000;
                if entry_offset.is_some() || delta >= virtual_size.min(raw_size)
                    || flags & CODE_EXECUTE != CODE_EXECUTE || flags & DISCARDABLE != 0
                {
                    return Err("EFI entry must have one file-backed executable code owner");
                }
                entry_offset = Some(raw.checked_add(delta).ok_or("EFI entry offset overflow")?);
            }
        }
        if raw_size == 0 || virtual_size == 0 {
            continue;
        }
        if raw < headers || virtual_start < headers
            || raw.checked_add(raw_size).is_none_or(|end| end > image.len())
            || virtual_start.checked_add(virtual_size).is_none_or(|end| end > size)
        {
            return Err("invalid PE section extent");
        }
        if flags & 0x4000_0040 == 0x4000_0040 && flags & 0x0200_0000 == 0 {
            regions.push(&image[raw..raw + raw_size.min(virtual_size)]);
        }
    }
    if regions.is_empty() {
        return Err("no initialized data");
    }
    Ok(KernelImage {
        data: regions,
        entry_rva,
        entry_offset: entry_offset.ok_or("EFI entry is in a section gap")?,
    })
}

// A complete program must occur once across all loaded data sections.
// Search the ELF tag first, then compare every byte of the matching input.
fn present(regions: &[&[u8]], program: &[u8]) -> bool {
    if program.len() < 64 {
        return false;
    }
    let mut found = false;
    for data in regions {
        for (offset, tag) in data.windows(4).enumerate() {
            if tag == b"\x7fELF" && data[offset..].starts_with(program) {
                if found {
                    return false;
                }
                found = true;
            }
        }
    }
    found
}

fn main() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let names = inventory()?;
    match (args.next().as_deref(), args.next(), args.next()) {
        (Some("--inventory"), None, None) => {
            for name in names {
                println!("{name}");
            }
        }
        (Some("--image"), Some(path), None) => {
            let bytes = fs::read(path).map_err(|e| e.to_string())?;
            let checked = inspect_kernel(&bytes)?;
            let regions = checked.data;
            println!("EFI_ENTRY rva={} file_offset={}", checked.entry_rva, checked.entry_offset);
            for &(name, program) in embedded::PROGRAMS {
                if !present(&regions, program) {
                    return Err(format!("expected one complete copy in loaded data: {name}"));
                }
                println!("EMBED_PRESENT {name} {}", program.len());
            }
            println!("EMBED_VERIFIED programs={} image_bytes={}", names.len(), bytes.len());
        }
        _ => return Err("expected --inventory or --image FILE".into()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> [u8; 64] {
        let mut bytes = [0; 64];
        bytes[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        bytes[16..20].copy_from_slice(&[2, 0, 62, 0]);
        bytes[63] = 1;
        bytes
    }

    fn image() -> Vec<u8> {
        let mut data = vec![0; 1536];
        data[..2].copy_from_slice(b"MZ");
        data[60..64].copy_from_slice(&128u32.to_le_bytes());
        data[128..132].copy_from_slice(b"PE\0\0");
        data[132..134].copy_from_slice(&0x8664u16.to_le_bytes());
        data[134..136].copy_from_slice(&2u16.to_le_bytes());
        data[148..150].copy_from_slice(&240u16.to_le_bytes());
        data[152..154].copy_from_slice(&0x20bu16.to_le_bytes());
        set32(&mut data, 168, 8208);
        set32(&mut data, 208, 12288);
        data[212..216].copy_from_slice(&512u32.to_le_bytes());
        data[220..222].copy_from_slice(&10u16.to_le_bytes());
        let sec = &mut data[392..432];
        sec[8..12].copy_from_slice(&128u32.to_le_bytes());
        sec[12..16].copy_from_slice(&4096u32.to_le_bytes());
        sec[16..20].copy_from_slice(&512u32.to_le_bytes());
        sec[20..24].copy_from_slice(&512u32.to_le_bytes());
        sec[36..40].copy_from_slice(&0x4000_0040u32.to_le_bytes());
        let code = &mut data[432..472];
        code[8..12].copy_from_slice(&128u32.to_le_bytes());
        code[12..16].copy_from_slice(&8192u32.to_le_bytes());
        code[16..20].copy_from_slice(&512u32.to_le_bytes());
        code[20..24].copy_from_slice(&1024u32.to_le_bytes());
        code[36..40].copy_from_slice(&0x6000_0020u32.to_le_bytes());
        data
    }

    fn loaded_data(bytes: &[u8]) -> Check<Vec<&[u8]>> {
        Ok(inspect_kernel(bytes)?.data)
    }

    fn set32(bytes: &mut [u8], at: usize, value: u32) {
        bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }

    #[test]
    fn entry_resolves_the_first_interior_and_last_code_bytes() {
        let mut pe = image();
        for delta in [0u32, 16, 127] {
            set32(&mut pe, 168, 8192 + delta);
            let checked = inspect_kernel(&pe).unwrap();
            assert_eq!(checked.entry_rva, 8192 + delta as usize);
            assert_eq!(checked.entry_offset, 1024 + delta as usize);
        }
    }

    #[test]
    fn entry_rejects_headers_gaps_padding_and_zero_fill() {
        for rva in [0, 511, 512, 4096, 8191, 8320, 8703, 8704, 12288, u32::MAX] {
            let mut pe = image();
            set32(&mut pe, 168, rva);
            assert!(inspect_kernel(&pe).is_err(), "accepted RVA {rva}");
        }
        let mut pe = image();
        set32(&mut pe, 440, 1024);
        set32(&mut pe, 168, 8703);
        assert_eq!(inspect_kernel(&pe).unwrap().entry_offset, 1535);
        set32(&mut pe, 168, 8704);
        assert!(inspect_kernel(&pe).is_err());
    }

    #[test]
    fn entry_requires_retained_code_and_an_unambiguous_mapping() {
        for flags in [0x4000_0020, 0x6000_0040, 0x6200_0020] {
            let mut pe = image();
            set32(&mut pe, 468, flags);
            assert!(inspect_kernel(&pe).is_err());
        }
        let mut pe = image();
        pe[134..136].copy_from_slice(&3u16.to_le_bytes());
        pe.copy_within(432..472, 472);
        assert!(inspect_kernel(&pe).is_err());
        set32(&mut pe, 488, 0);
        assert!(inspect_kernel(&pe).is_err());
        set32(&mut pe, 484, 10240);
        assert!(inspect_kernel(&pe).is_ok());
    }

    #[test]
    fn embedded_kernel_lookup_matches_every_file() {
        let names = inventory().unwrap();
        assert_eq!(names.len(), 34);
        for expected in ["m1_rt_ctrl", "m1_ai_worker", "llm_bridge", "m2_llm_worker", "imgfilter_sse2"] {
            assert!(names.contains(expected));
        }
    }

    #[test]
    fn embedded_inventory_refuses_duplicate_names_and_invalid_bytes() {
        let elf = sample();
        assert!(program_names(&[("demo", &elf)]).is_ok());
        assert!(program_names(&[]).is_err());
        assert!(program_names(&[("a", &elf), ("a", &elf)]).is_err());
        for name in ["", "../demo", "not a file", "-v", "a\nb", "a/b"] {
            assert!(program_names(&[(name, &elf)]).is_err());
        }
        assert!(program_names(&[("demo", &elf[..63])]).is_err());
        for index in [0, 4, 5, 16, 18] {
            let mut wrong = elf;
            wrong[index] ^= 1;
            assert!(program_names(&[("demo", &wrong)]).is_err());
        }
    }

    #[test]
    fn embedded_image_checks_every_byte_and_excludes_padding() {
        let elf = sample();
        let mut pe = image();
        assert!(!present(&loaded_data(&pe).unwrap(), &elf));
        pe[576..640].copy_from_slice(&elf);
        assert!(present(&loaded_data(&pe).unwrap(), &elf));
        for i in 0..elf.len() {
            pe[576 + i] ^= 1;
            assert!(!present(&loaded_data(&pe).unwrap(), &elf));
            pe[576 + i] ^= 1;
        }
        for pos in [0x40, 577, 640, 960, 1024, 1536] {
            let mut pe = image();
            pe.resize(1600, 0);
            pe[pos..pos + 64].copy_from_slice(&elf);
            assert!(!present(&loaded_data(&pe).unwrap(), &elf));
        }
    }

    #[test]
    fn embedded_image_rejects_duplicate_programs_in_loaded_data() {
        let elf = sample();
        let mut pe = image();
        pe[512..576].copy_from_slice(&elf);
        pe[640..704].copy_from_slice(&elf); // outside the 128 loaded bytes
        assert!(present(&loaded_data(&pe).unwrap(), &elf));
        pe[576..640].copy_from_slice(&elf);
        assert!(!present(&loaded_data(&pe).unwrap(), &elf));
        assert!(!present(&[&elf, &elf], &elf));
        pe[639] ^= 1;
        assert!(present(&loaded_data(&pe).unwrap(), &elf));
    }

    #[test]
    fn embedded_image_refuses_truncation_wrong_target_and_bad_extents() {
        let pe = image();
        for n in 0..pe.len() {
            assert!(loaded_data(&pe[..n]).is_err(), "accepted {n} bytes");
        }
        for pos in [0, 60, 128, 132, 134, 148, 152, 212, 220, 400, 404, 408, 412, 428] {
            let mut bad = pe.clone();
            bad[pos..pos + 4].copy_from_slice(&u32::MAX.to_le_bytes());
            assert!(loaded_data(&bad).is_err(), "accepted damaged offset {pos}");
        }
        let mut undersized = pe.clone();
        undersized[208..212].copy_from_slice(&4096u32.to_le_bytes());
        assert!(loaded_data(&undersized).is_err());
        for flags in [0x4200_0040u32, 0x0000_0040, 0x4000_0080] {
            let mut bad = pe.clone();
            bad[428..432].copy_from_slice(&flags.to_le_bytes());
            assert!(loaded_data(&bad).is_err());
        }
    }
}
