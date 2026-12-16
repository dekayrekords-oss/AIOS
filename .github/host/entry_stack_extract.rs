//! Extract actual paging/enforcement items; replace only privileged INVLPG.
use std::{env, fs, path::Path};

fn end_of_item(source: &str, open: usize) -> usize {
    let bytes = source.as_bytes();
    let mut i = open;
    let mut depth = 0usize;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"//") {
            while i < bytes.len() && bytes[i] != b'\n' { i += 1; }
            continue;
        }
        if bytes[i..].starts_with(b"/*") {
            let mut comments = 1usize;
            i += 2;
            while comments != 0 {
                assert!(i < bytes.len(), "unterminated block comment");
                if bytes[i..].starts_with(b"/*") { comments += 1; i += 2; }
                else if bytes[i..].starts_with(b"*/") { comments -= 1; i += 2; }
                else { i += 1; }
            }
            continue;
        }
        if bytes[i] == b'r' {
            let mut quote = i + 1;
            while bytes.get(quote) == Some(&b'#') { quote += 1; }
            if bytes.get(quote) == Some(&b'"') {
                let hashes = quote - i - 1;
                i = quote + 1;
                loop {
                    assert!(i < bytes.len(), "unterminated raw string");
                    if bytes[i] == b'"' && bytes.get(i + 1..i + 1 + hashes)
                        .is_some_and(|tail| tail.iter().all(|&b| b == b'#'))
                    { i += 1 + hashes; break; }
                    i += 1;
                }
                continue;
            }
        }
        // Labels/lifetimes are not character literals.
        if bytes[i] == b'\'' && bytes.get(i + 1)
            .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
            && bytes.get(i + 2) != Some(&b'\'')
        { i += 1; continue; }
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            let quote = bytes[i];
            i += 1;
            loop {
                assert!(i < bytes.len(), "unterminated quoted literal");
                if bytes[i] == b'\\' { i += 2; }
                else if bytes[i] == quote { i += 1; break; }
                else { i += 1; }
            }
            continue;
        }
        match bytes[i] {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 { return i + 1; }
            }
            _ => {}
        }
        i += 1;
    }
    panic!("unbalanced source item")
}

fn item<'a>(source: &'a str, marker: &str) -> &'a str {
    let start = source.split_inclusive('\n').scan(0usize, |offset, line| {
        let at = *offset;
        *offset += line.len();
        Some((at, line))
    }).find_map(|(at, line)| line.starts_with(marker).then_some(at))
        .unwrap_or_else(|| panic!("missing source item: {marker}"));
    let open = source[start..].find('{').expect("item body") + start;
    &source[start..end_of_item(source, open)]
}

fn function<'a>(source: &'a str, name: &str) -> &'a str {
    for prefix in ["pub ", ""] {
        for constant in ["const ", ""] {
            for safety in ["unsafe ", ""] {
                let marker = format!("{prefix}{constant}{safety}fn {name}(");
                if source.lines().any(|line| line.starts_with(&marker)) {
                    return item(source, &marker);
                }
            }
        }
    }
    panic!("missing source function: {name}")
}

fn main() {
    let args: Vec<_> = env::args_os().collect();
    assert_eq!(args.len(), 4, "expected repository, paging output, enforcement output");
    let root = Path::new(&args[1]);
    let vmm = fs::read_to_string(root.join("kernel/src/mm/vmm.rs")).expect("paging source");
    let mut out = String::from("pub const PAGE_SIZE: u64 = 4096;\nconst PTE_PER_PAGE: usize = 512;\n");
    for (attributes, marker) in [
        ("", "pub mod flags "),
        ("#[repr(C, align(4096))]\n", "struct PageTable "),
        ("#[derive(Clone, Copy, Debug, PartialEq, Eq)]\n", "pub enum TableLevel "),
        ("#[derive(Clone, Copy, Debug, PartialEq, Eq)]\n", "pub struct Mapping "),
        ("", "impl Mapping "),
        ("#[derive(Clone, Copy, Debug, Default)]\n", "pub struct ProtectOutcome "),
    ] {
        out.push_str(attributes);
        out.push_str(item(&vmm, marker));
        out.push('\n');
    }
    for name in ["pml4_index", "pdpt_index", "pd_index", "pt_index", "entry_addr",
        "level_span", "read_entry", "walk", "entry_with_addr", "entry_load",
        "entry_store", "get_or_create", "map_page", "next_table_mut", "unmap_page",
        "protect_ranges"]
    {
        out.push_str(function(&vmm, name));
        out.push('\n');
    }
    out.push_str("unsafe fn invlpg(_addr: u64) {}\n");
    fs::write(&args[2], out).expect("write paging extraction");
    let enforce = fs::read_to_string(root.join("kernel/src/mm/enforce.rs")).expect("enforcement source");
    let mut report = String::from("#[derive(Clone, Copy, Debug, Default)]\n");
    report.push_str(item(&enforce, "pub struct EnforcementReport "));
    report.push_str("\nimpl EnforcementReport {\n");
    report.push_str(item(&enforce, "    pub fn ok("));
    report.push_str("\n}\n");
    report.push_str(function(&enforce, "pack"));
    report.push('\n');
    report.push_str(function(&enforce, "unpack"));
    report.push('\n');
    fs::write(&args[3], report).expect("write enforcement extraction");
}
