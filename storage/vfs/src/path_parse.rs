//! Fallible storage for the owned path normalizer.
use alloc::string::String;
use alloc::vec::Vec;
use super::VfsError;

pub(super) fn parse(input: &str) -> Result<String, VfsError> {
    parse_with_reserve(
        input,
        |parts, additional| parts.try_reserve(additional).map_err(|_| ()),
        |text, additional| text.try_reserve_exact(additional).map_err(|_| ()),
    )
}

// An Ok reservation provides capacity for len + additional. Failure injection
// uses this same normalizer; no published Path exists until it returns Ok.
pub(super) fn parse_with_reserve<'a>(
    input: &'a str,
    mut reserve_parts: impl FnMut(&mut Vec<&'a str>, usize) -> Result<(), ()>,
    mut reserve_text: impl FnMut(&mut String, usize) -> Result<(), ()>,
) -> Result<String, VfsError> {
    let mut parts: Vec<&'a str> = Vec::new();
    for comp in input.split('/') {
        match comp {
            "" | "." => continue,
            ".." => {
                if parts.pop().is_none() {
                    return Err(VfsError::InvalidPath);
                }
            }
            c => {
                reserve_parts(&mut parts, 1).map_err(|_| VfsError::AllocationRefused)?;
                parts.push(c);
            }
        }
    }
    let bytes = parts.iter().try_fold(parts.len().saturating_sub(1), |len, part| {
        len.checked_add(part.len()).ok_or(VfsError::AllocationRefused)
    })?;
    let mut inner = String::new();
    if bytes != 0 {
        reserve_text(&mut inner, bytes).map_err(|_| VfsError::AllocationRefused)?;
    }
    for (i, part) in parts.iter().enumerate() {
        if i != 0 {
            inner.push('/');
        }
        inner.push_str(part);
    }
    Ok(inner)
}

// Keep the legacy fallback for every other parse error. A storage refusal
// must never be reported as a successful root lookup.
pub(super) fn root_on_invalid<T>(
    parsed: Result<T, VfsError>,
    root: impl FnOnce() -> T,
) -> Result<T, VfsError> {
    match parsed {
        Ok(path) => Ok(path),
        Err(VfsError::AllocationRefused) => Err(VfsError::AllocationRefused),
        Err(_) => Ok(root()),
    }
}
