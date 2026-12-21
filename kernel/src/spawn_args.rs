//! Reserve startup argument storage before process or grant acquisition.

use alloc::{string::String, vec::Vec};

const HANDLE_DECIMAL_BYTES: usize = 20; // u64::MAX, in base ten.
const ALLOCATION_ERROR: &str = "startup argument allocation failed";

fn grant_index(arg: &str, count: usize) -> Option<usize> {
    let index = arg.strip_prefix('$')?.parse::<usize>().ok()?;
    (index < count).then_some(index)
}

/// Reserve both argument lists and each string before loading an image.
/// On refusal all partially reserved buffers are local and drop normally.
/// The callbacks are the actual reservation operations, shared with host tests.
pub(super) fn reserve<'a>(
    args: &[&str],
    grant_count: usize,
    try_owned: impl FnOnce(&mut Vec<String>, usize) -> Result<(), ()>,
    try_refs: impl FnOnce(&mut Vec<&'a str>, usize) -> Result<(), ()>,
    mut try_text: impl FnMut(&mut String, usize) -> Result<(), ()>,
) -> Result<(Vec<String>, Vec<&'a str>), &'static str> {
    let mut owned = Vec::new();
    try_owned(&mut owned, args.len()).map_err(|_| ALLOCATION_ERROR)?;
    let mut refs = Vec::new();
    try_refs(&mut refs, args.len()).map_err(|_| ALLOCATION_ERROR)?;
    for &arg in args {
        let bytes = if grant_index(arg, grant_count).is_some() {
            arg.len().max(HANDLE_DECIMAL_BYTES)
        } else {
            arg.len()
        };
        let mut text = String::new();
        try_text(&mut text, bytes).map_err(|_| ALLOCATION_ERROR)?;
        owned.push(text);
    }
    Ok((owned, refs))
}

/// Fill exactly the buffers reserved for these args and this grant count.
/// Only successful grants reach this step, so every handle has its final value.
/// No vector grows and every write fits its pre-reserved string capacity.
pub(super) fn fill<'a>(
    args: &[&str],
    granted: &[u64],
    owned: &'a mut [String],
    refs: &mut Vec<&'a str>,
) {
    for (text, &arg) in owned.iter_mut().zip(args) {
        text.clear();
        if let Some(index) = grant_index(arg, granted.len()) {
            let mut value = granted[index];
            let mut digits = [0u8; HANDLE_DECIMAL_BYTES];
            let mut start = digits.len();
            loop {
                start -= 1;
                digits[start] = b'0' + (value % 10) as u8;
                value /= 10;
                if value == 0 {
                    break;
                }
            }
            for &digit in &digits[start..] {
                text.push(digit as char);
            }
        } else {
            text.push_str(arg);
        }
    }
    for text in owned.iter() {
        refs.push(text.as_str());
    }
}
