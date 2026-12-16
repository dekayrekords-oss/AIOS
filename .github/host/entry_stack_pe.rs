//! Require the linked trampoline and the image stack's writable virtual zero-fill.
use std::{env, fs};

fn require(ok: bool, reason: &str) {
    assert!(ok, "ENTRY_STACK_PE_ERROR {reason}");
}
fn add(a: usize, b: usize) -> usize {
    a.checked_add(b).expect("ENTRY_STACK_PE_ERROR offset overflow")
}
fn bytes(image: &[u8], at: usize, len: usize) -> &[u8] {
    image.get(at..add(at, len)).expect("ENTRY_STACK_PE_ERROR truncated image")
}
fn u16_at(image: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(bytes(image, at, 2).try_into().unwrap())
}
fn u32_at(image: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes(image, at, 4).try_into().unwrap())
}
fn u64_at(image: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes(image, at, 8).try_into().unwrap())
}
fn hex(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit())
}
fn symbol(map: &str, name: &str, image_base: u64, image_size: u64) -> u64 {
    let rows: Vec<_> = map.lines().filter_map(|line| {
        let fields: Vec<_> = line.split_whitespace().collect();
        if fields.len() < 3 || fields[1] != name { return None; }
        let (segment, offset) = fields[0].split_once(':')?;
        if !hex(segment) || !hex(offset) || !(8..=16).contains(&fields[2].len())
            || !hex(fields[2]) { return None; }
        Some(u64::from_str_radix(fields[2], 16).expect("map address"))
    }).collect();
    require(rows.len() == 1, &format!("unique map symbol {name}"));
    let end = image_base.checked_add(image_size).expect("ENTRY_STACK_PE_ERROR image overflow");
    require(image_base <= rows[0] && rows[0] < end, &format!("symbol inside image {name}"));
    rows[0] - image_base
}
// Install only after the bounded header and stack symbol have been decoded.
// Keep the original panic, but include every section even if validation fails
// before the main section walk has reached it.
fn diagnose_layout_on_failure(image: &[u8], sections: usize, count: usize, stack_rva: u64) {
    let mut report = format!(
        "ENTRY_STACK_PE_LAYOUT symbol=AIOS_ENTRY_STACK_REGION RVA={stack_rva:#x} size={}\n",
        33 * 4096);
    for i in 0..count {
        let at = add(sections, i * 40);
        let name = String::from_utf8_lossy(bytes(image, at, 8));
        let name = name.trim_end_matches('\0');
        report.push_str(&format!(
            "ENTRY_STACK_PE_SECTION name={name:?} VirtualAddress={:#x} VirtualSize={:#x} PointerToRawData={:#x} SizeOfRawData={:#x}\n",
            u32_at(image, add(at, 12)), u32_at(image, add(at, 8)),
            u32_at(image, add(at, 20)), u32_at(image, add(at, 16))));
    }
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |failure| {
        eprint!("{report}");
        previous(failure);
    }));
}

fn main() {
    let args: Vec<_> = env::args_os().collect();
    require(args.len() == 3, "expected image and link map");
    let image = fs::read(&args[1]).expect("read linked image");
    let map = fs::read_to_string(&args[2]).expect("read link map");
    require(bytes(&image, 0, 2) == b"MZ", "DOS header");
    let pe = u32_at(&image, 60) as usize;
    require(bytes(&image, pe, 4) == b"PE\0\0", "PE signature");
    let count = u16_at(&image, add(pe, 6)) as usize;
    let optional_size = u16_at(&image, add(pe, 20)) as usize;
    let opt = add(pe, 24);
    require(u16_at(&image, add(pe, 4)) == 0x8664 && u16_at(&image, opt) == 0x20b, "PE32+ x64");
    require(optional_size >= 64, "optional header bounds");
    let entry = u32_at(&image, add(opt, 16)) as u64;
    let image_base = u64_at(&image, add(opt, 24));
    let image_size = u32_at(&image, add(opt, 56)) as u64;
    let sections = add(opt, optional_size);
    require(add(sections, count * 40) <= image.len(), "section table bounds");
    let start = symbol(&map, "AIOS_ENTRY_STACK_REGION", image_base, image_size);
    diagnose_layout_on_failure(&image, sections, count, start);
    require(entry == symbol(&map, "aios_entry", image_base, image_size), "AddressOfEntryPoint must name trampoline");
    require(entry == symbol(&map, "efi_main", image_base, image_size), "normal EFI entry must name trampoline");
    let rust_entry = symbol(&map, "aios_rust_entry", image_base, image_size);
    require(rust_entry != entry, "Rust entry body must follow the stack switch");
    symbol(&map, "AIOS_EBS_COMMITTED", image_base, image_size);
    require(start % 4096 == 0, "region page alignment");
    let end = start.checked_add(33 * 4096).expect("ENTRY_STACK_PE_ERROR stack overflow");
    require(end <= image_size, "whole region inside SizeOfImage");
    let mut containing = Vec::new();
    let mut entry_sections = 0;
    for i in 0..count {
        let at = add(sections, i * 40);
        let raw_name = bytes(&image, at, 8);
        let name_len = raw_name.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
        require(raw_name[..name_len].is_ascii(), "ASCII section name");
        let name = std::str::from_utf8(&raw_name[..name_len]).unwrap();
        let virtual_size = u32_at(&image, add(at, 8)) as u64;
        let rva = u32_at(&image, add(at, 12)) as u64;
        let raw_size = u32_at(&image, add(at, 16)) as u64;
        let chars = u32_at(&image, add(at, 36));
        if rva <= entry && entry < rva + virtual_size {
            entry_sections += 1;
            require(raw_size > 0 && entry - rva < raw_size, "entry must be raw-backed");
            require(chars & 0x20000020 == 0x20000020, "entry section must be executable code");
            let raw_offset = u32_at(&image, add(at, 20)) as usize;
            require(raw_offset != 0, "entry section must have file data");
            bytes(&image, add(raw_offset, (entry - rva) as usize), 1);
        }
        if rva <= start && end <= rva + virtual_size {
            containing.push((name, rva, raw_size, chars));
        }
    }
    require(entry_sections == 1, "one section must contain the entry RVA");
    require(containing.len() == 1, "one contiguous section contains all 33 pages");
    let (name, rva, raw_size, chars) = containing[0];
    require(chars & 0x80000000 != 0 && chars & 0x20000000 == 0, "writable non-code section");
    require(start >= rva + raw_size, "stack region must be entirely virtual zero-fill");
    println!("ENTRY_STACK_PE_OK entry_rva={entry} stack_rva={start} guard_bytes=4096 body_bytes=131072 section={name} virtual_zero_fill=true");
}
