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

// Count full bytes only in readable initialized sections loaded into memory.
// Exclude the file overlay, raw alignment padding, headers and discardable data.
// This is an inclusion check. It does not simulate the firmware loader.
fn loaded_data(image: &[u8]) -> Check<Vec<&[u8]>> {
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
    let mut regions = Vec::new();
    for i in 0..count {
        let s = table + i * 40;
        let flags = dword(pe, s + 36)?;
        let virtual_size = dword(pe, s + 8)?;
        let virtual_start = dword(pe, s + 12)?;
        let raw_size = dword(pe, s + 16)?;
        let raw = dword(pe, s + 20)?;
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
    Ok(regions)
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
            let regions = loaded_data(&bytes)?;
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
        let mut data = vec![0; 1024];
        data[..2].copy_from_slice(b"MZ");
        data[60..64].copy_from_slice(&128u32.to_le_bytes());
        data[128..132].copy_from_slice(b"PE\0\0");
        data[132..134].copy_from_slice(&0x8664u16.to_le_bytes());
        data[134..136].copy_from_slice(&1u16.to_le_bytes());
        data[148..150].copy_from_slice(&240u16.to_le_bytes());
        data[152..154].copy_from_slice(&0x20bu16.to_le_bytes());
        data[208..212].copy_from_slice(&8192u32.to_le_bytes());
        data[212..216].copy_from_slice(&512u32.to_le_bytes());
        data[220..222].copy_from_slice(&10u16.to_le_bytes());
        let sec = &mut data[392..432];
        sec[8..12].copy_from_slice(&128u32.to_le_bytes());
        sec[12..16].copy_from_slice(&4096u32.to_le_bytes());
        sec[16..20].copy_from_slice(&512u32.to_le_bytes());
        sec[20..24].copy_from_slice(&512u32.to_le_bytes());
        sec[36..40].copy_from_slice(&0x4000_0040u32.to_le_bytes());
        data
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
        for pos in [0x40, 577, 640, 960, 1024] {
            let mut pe = image();
            pe.resize(1088, 0);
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
