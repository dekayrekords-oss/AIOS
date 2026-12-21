//! ELF section table parsing used by the loader.
use alloc::vec::Vec;
use super::{validate, ImageError};

const SHT_SYMTAB: u32 = 2;
const SHT_STRTAB: u32 = 3;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Shdr64 {
    pub(super) sh_name: u32,
    pub(super) sh_type: u32,
    pub(super) sh_flags: u64,
    pub(super) sh_addr: u64,
    pub(super) sh_offset: u64,
    pub(super) sh_size: u64,
    pub(super) sh_link: u32,
    pub(super) sh_info: u32,
    pub(super) sh_addralign: u64,
    pub(super) sh_entsize: u64,
}

/// Returns section headers plus file offsets of symtab and the strtab that the
/// symtab links to (`.sh_link`, not merely the first STR TAB section).
pub(super) fn parse_sections(data: &[u8], shoff: u64, shentsize: u16, shnum: u16)
    -> Result<(Vec<Shdr64>, usize, usize), &'static str>
{
    parse_sections_with(data, shoff, shentsize, shnum, |v, count| {
        v.try_reserve_exact(count).map_err(|_| "cannot reserve section headers")
    })
}

fn parse_sections_with(
    data: &[u8], shoff: u64, shentsize: u16, shnum: u16,
    reserve: impl FnOnce(&mut Vec<Shdr64>, usize) -> Result<(), &'static str>,
) -> Result<(Vec<Shdr64>, usize, usize), &'static str> {
    let count = shnum as usize;
    let entry_size = shentsize as usize;
    if entry_size < size_of_shdr() {
        return Err("bad shdrs");
    }
    let offset = shoff as usize;
    validate::table_fits(
        data.len() as u64,
        shoff,
        shentsize as u64,
        shnum as u64,
        size_of_shdr() as u64,
    )
    .map_err(ImageError::as_str)?;
    if count == 0 {
        return Err("shdrs out of file");
    }
    let mut shdrs = Vec::new();
    reserve(&mut shdrs, count)?;
    let mut symtab_off = 0usize;
    let mut symtab_link = 0usize;
    for i in 0..count {
        let sh: Shdr64 = read_at(data, offset + i * entry_size)?;
        if sh.sh_type == SHT_SYMTAB {
            symtab_off = sh.sh_offset as usize;
            symtab_link = sh.sh_link as usize;
        }
        shdrs.push(sh);
    }
    if symtab_off == 0 {
        return Err("image has no symtab (was it stripped?)");
    }
    let strtab_sh = shdrs
        .get(symtab_link)
        .ok_or("symtab has no linked string table")?;
    let strtab_off = strtab_sh.sh_offset as usize;
    if strtab_sh.sh_type != SHT_STRTAB {
        return Err("symtab string table missing");
    }
    Ok((shdrs, symtab_off, strtab_off))
}

const fn size_of_shdr() -> usize {
    core::mem::size_of::<Shdr64>()
}
pub(super) fn read_at<T: Copy + Default>(data: &[u8], off: usize) -> Result<T, &'static str> {
    let size = core::mem::size_of::<T>();
    // Checked: `off + size > data.len()` wrapped for a header field large
    // enough, and the unchecked `data.as_ptr().add(off)` below then read
    // wherever the wrap landed. Callers pass offsets taken from the image.
    if validate::read_fits(off as u64, size as u64, data.len()).is_none() {
        return Err("read out of image");
    }
    // SAFETY: range checked; the image is read-only bytes copied from the
    // embedded blob (never written by the loader).
    Ok(unsafe { core::ptr::read_unaligned(data.as_ptr().add(off) as *const T) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image() -> Vec<u8> {
        let mut bytes = alloc::vec![0; 256];
        // Three 64-byte ELF64 section headers: null, symtab, linked strtab.
        bytes[68..72].copy_from_slice(&SHT_SYMTAB.to_le_bytes());
        bytes[88..96].copy_from_slice(&192u64.to_le_bytes());
        bytes[104..108].copy_from_slice(&2u32.to_le_bytes());
        bytes[132..136].copy_from_slice(&SHT_STRTAB.to_le_bytes());
        bytes[152..160].copy_from_slice(&240u64.to_le_bytes());
        bytes
    }

    #[test]
    fn section_allocation_refusal_prevents_parsing_and_returns_error() {
        let data = image();
        let mut called = false;
        let result = parse_sections_with(&data, 0, 64, 3, |headers, count| {
            called = true;
            assert!(headers.is_empty());
            assert_eq!(count, 3);
            Err("cannot reserve section headers")
        });
        assert!(called);
        assert!(matches!(result, Err("cannot reserve section headers")));
    }

    #[test]
    fn section_parser_preserves_symtab_link_and_bounds_checks() {
        let data = image();
        let (headers, symtab, strtab) = parse_sections(&data, 0, 64, 3).expect("valid table");
        assert_eq!(headers.len(), 3);
        assert_eq!((symtab, strtab), (192, 240));
        assert!(parse_sections(&data[..191], 0, 64, 3).is_err());
        let mut bad = data;
        bad[104..108].copy_from_slice(&9u32.to_le_bytes());
        assert!(matches!(parse_sections(&bad, 0, 64, 3), Err("symtab has no linked string table")));
    }
}
