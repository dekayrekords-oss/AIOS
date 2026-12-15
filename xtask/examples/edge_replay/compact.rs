//! Lossless post-capture storage for Edge1. The real-time producer is unchanged.
//! The caller owns the storage. No heap allocation, file I/O or clock access.
use crate::analysis::{fields, Check, Replay, Report};
use crate::timing::Release;
use crate::trace::LINE_CAP;

pub const LIMIT: usize = 4 * 1024 * 1024;
const MAGIC: &[u8; 8] = b"EDGEPK01";
const CRLF: u64 = 1 << 46;
const WIDE: u64 = 1 << 47;
const DELAY: u64 = (1 << 20) - 1;
const WORK: u64 = (1 << 23) - 1;
const FULL: &str = "compact capture full";
const BAD: &str = "invalid compact record";

// The inner numeric digest belongs to Edge1. This second FNV-1a covers the
// exact packed bytes, including every original line-ending flag.
pub(crate) fn binding(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
    })
}

struct Writer<'a> {
    dst: &'a mut [u8],
    used: usize,
}

impl Writer<'_> {
    fn put(&mut self, bytes: &[u8]) -> Check<()> {
        let end = self.used.checked_add(bytes.len()).ok_or(FULL)?;
        self.dst.get_mut(self.used..end).ok_or(FULL)?.copy_from_slice(bytes);
        self.used = end;
        Ok(())
    }

    fn words(&mut self, fields: &[u64]) -> Check<()> {
        for value in fields {
            self.put(&value.to_le_bytes())?;
        }
        Ok(())
    }
}

fn ordinary(delay: u64, work: u64, waits: u64) -> bool {
    delay <= DELAY && work <= WORK && waits == 0
}

/// Supply exactly one complete line per call, including its terminator, or
/// zero at EOF. Discard dst on error. A full buffer never seals a partial log.
pub fn encode(
    mut next: impl FnMut(&mut [u8; LINE_CAP]) -> Check<usize>,
    dst: &mut [u8],
) -> Check<usize> {
    let limit = dst.len().min(LIMIT);
    let mut out = Writer { dst: &mut dst[..limit], used: 0 };
    let mut line = [0; LINE_CAP];
    let len = next(&mut line)?;
    let start = line.get(..len).ok_or("oversized header")?;
    let head = fields::<4>(start, b"edge1 start ")?;
    let mut state = Replay::start(head)?;
    out.put(MAGIC)?;
    out.put(&[u8::from(start.ends_with(b"\r\n"))])?;
    out.words(&head)?;
    for _ in 0..head[3] {
        let len = next(&mut line)?;
        let tick = line.get(..len).ok_or("oversized tick")?;
        let row = fields::<6>(tick, b"edge1 tick ")?;
        state.push(row)?;
        let [_, due, wake, end, waits, flags] = row;
        let delay = wake.checked_sub(due).ok_or(BAD)?;
        let work = end.checked_sub(wake).ok_or(BAD)?;
        let eol = if tick.ends_with(b"\r\n") { CRLF } else { 0 };
        if ordinary(delay, work, waits) {
            let word = eol | delay | (work << 20) | (flags << 43);
            out.put(&word.to_le_bytes()[..6])?;
        } else {
            out.put(&(WIDE | eol).to_le_bytes()[..6])?;
            out.words(&row[1..])?;
        }
    }
    let len = next(&mut line)?;
    let end = line.get(..len).ok_or("oversized footer")?;
    let footer = fields::<4>(end, b"edge1 end ")?;
    state.finish(footer)?;
    if end.ends_with(b"\r\n") {
        out.dst[8] |= 2;
    }
    out.words(&footer)?;
    if next(&mut line)? != 0 {
        return Err("trailing input");
    }
    let sum = binding(&out.dst[..out.used]);
    out.put(&sum.to_le_bytes())?;
    Ok(out.used)
}

fn take<const N: usize>(src: &mut &[u8]) -> Check<[u8; N]> {
    let bytes = src.get(..N).ok_or("short packed input")?;
    let mut data = [0; N];
    data.copy_from_slice(bytes);
    *src = &src[N..];
    Ok(data)
}

fn words<const N: usize>(src: &mut &[u8]) -> Check<[u64; N]> {
    let mut values = [0; N];
    for value in &mut values {
        *value = u64::from_le_bytes(take(src)?);
    }
    Ok(values)
}

fn walk(
    bytes: &[u8],
    mut visit: impl FnMut(&'static str, &[u64], bool) -> Check<()>,
) -> Check<Report> {
    if !(87..=LIMIT).contains(&bytes.len()) {
        return Err("packed length");
    }
    let (mut src, mut tail) = bytes.split_at(bytes.len() - 8);
    if u64::from_le_bytes(take(&mut tail)?) != binding(src) {
        return Err("packed checksum");
    }
    if take::<8>(&mut src)? != *MAGIC {
        return Err("packed version");
    }
    let [style] = take::<1>(&mut src)?;
    if style & !3 != 0 {
        return Err("packed flags");
    }
    let head = words::<4>(&mut src)?;
    let mut state = Replay::start(head)?;
    visit("edge1 start", &head, style & 1 != 0)?;
    let mut expected = head[2];
    for id in 0..head[3] {
        let mut record = [0; 8];
        record[..6].copy_from_slice(&take::<6>(&mut src)?);
        let word = u64::from_le_bytes(record);
        let row = if word & WIDE != 0 {
            if word & !(CRLF | WIDE) != 0 {
                return Err(BAD);
            }
            let [due, wake, end, waits, flags] = words::<5>(&mut src)?;
            let delay = wake.checked_sub(due).ok_or(BAD)?;
            let work = end.checked_sub(wake).ok_or(BAD)?;
            if ordinary(delay, work, waits) {
                return Err("redundant wide record");
            }
            [id, due, wake, end, waits, flags]
        } else {
            let wake = expected.checked_add(word & DELAY).ok_or(BAD)?;
            let end = wake.checked_add((word >> 20) & WORK).ok_or(BAD)?;
            [id, expected, wake, end, 0, (word >> 43) & 7]
        };
        state.push(row)?;
        expected = Release::at(row[1], row[2]).ok_or(BAD)?.next_ns;
        visit("edge1 tick", &row, word & CRLF != 0)?;
    }
    let footer = words::<4>(&mut src)?;
    if !src.is_empty() {
        return Err("trailing packed bytes");
    }
    let report = state.finish(footer)?;
    visit("edge1 end", &footer, style & 2 != 0)?;
    Ok(report)
}

pub fn inspect(bytes: &[u8]) -> Check<Report> {
    walk(bytes, |_, _, _| Ok(()))
}

/// Validate the complete immutable input before the first callback. An output
/// error can leave a partial stream, which the caller must discard.
pub fn restore(
    bytes: &[u8],
    visit: impl FnMut(&'static str, &[u64], bool) -> Check<()>,
) -> Check<Report> {
    inspect(bytes)?;
    walk(bytes, visit)
}
