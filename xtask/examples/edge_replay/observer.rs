//! A separate observation timeline. A sample measures the independent
//! scheduler probe, never an inferred or interpolated controller output.
use crate::analysis::{fields, Check};
use crate::compact::binding;
use crate::timing::{Release, PERIOD_NS};
use alloc::string::String;
use core::fmt::Write;

pub const SAMPLES: u64 = 256;
pub const SEGMENTS: usize = 8;
pub const WINDOW: u64 = SAMPLES * SEGMENTS as u64;
pub const MAX_WINDOWS: usize = 300;
pub const DEFAULT_WINDOWS: usize = 4;
const MAX_SAMPLES: u64 = WINDOW * MAX_WINDOWS as u64;
pub const LIMIT: usize = 32 * 1024;
const MAX_M1: u64 = 16;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Event {
    Publication([u64; 6]),
    Timeout,
    Closed,
    Invalid,
}

impl Event {
    pub fn parse(line: &[u8]) -> Check<Self> {
        match line {
            b"timeout 7\n" => Ok(Self::Timeout),
            b"closed\n" => Ok(Self::Closed),
            b"invalid\n" => Ok(Self::Invalid),
            _ => fields(line, b"m1 ").map(Self::Publication),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Cursor {
    seq: u64,
    due: u64,
    outputs: u64,
    last: u64,
    state: u64,
}

impl Cursor {
    pub const START: Self = Self {
        seq: 0, due: PERIOD_NS, outputs: 0, last: 0, state: 0,
    };

    pub fn due_ns(self) -> u64 {
        self.due
    }

    pub fn observed(self) -> u64 {
        self.seq
    }

    pub fn publications(self) -> u64 {
        self.outputs
    }

    pub fn accepting_events(self) -> bool {
        self.state == 0
    }

    pub fn status(self) -> &'static str {
        match self.state {
            0 => "open",
            1 => "closed",
            7 => "timeout",
            _ => "invalid",
        }
    }

    fn from_header(line: &[u8]) -> Check<Self> {
        let [seq, due, outputs, last, state] = fields::<5>(line, b"watch1 start ")?;
        let c = Self { seq, due, outputs, last, state };
        if seq >= MAX_SAMPLES || seq % SAMPLES != 0
            || due % PERIOD_NS != 0 || due / PERIOD_NS <= seq
            || outputs > MAX_M1 || (outputs == 0) != (last == 0)
            || !matches!(state, 0 | 1 | 2 | 7) || (state == 7 && outputs == MAX_M1)
            || (seq == 0 && c != Self::START)
        {
            return Err("invalid starting cursor");
        }
        Ok(c)
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct Summary {
    pub start: Cursor,
    pub end: Cursor,
    pub checksum: u64,
}

// The caller is the sole source of observations. Storage and a potentially
// blocking controller transport both live outside this state machine.
pub struct Segment {
    start: Cursor,
    now: Cursor,
    bytes: String,
}

impl Segment {
    pub fn begin(start: Cursor) -> Check<Self> {
        if start.seq >= MAX_SAMPLES || start.seq % SAMPLES != 0 {
            return Err("observation window exhausted");
        }
        let mut bytes = String::with_capacity(LIMIT);
        writeln!(bytes, "watch1 start {} {} {} {} {}",
                 start.seq, start.due, start.outputs, start.last, start.state).unwrap();
        Ok(Self { start, now: start, bytes })
    }

    pub fn cursor(&self) -> Cursor {
        self.now
    }

    pub fn event(&mut self, event: Event) -> Check<()> {
        if self.now.state != 0 || self.now.seq == self.start.seq + SAMPLES {
            return Err("unexpected controller event");
        }
        match event {
            Event::Publication([tick, wake, publish, jitter, id, flags]) => {
                if tick != self.now.outputs || tick >= MAX_M1 || wake <= self.now.last
                    || publish < wake || jitter > wake || flags & !7 != 0
                {
                    return Err("invalid controller prefix");
                }
                writeln!(self.bytes, "watch1 m1 {tick} {wake} {publish} {jitter} {id} {flags}").unwrap();
                self.now.outputs += 1;
                self.now.last = publish;
            }
            Event::Timeout => {
                if self.now.outputs == MAX_M1 {
                    return Err("timeout after full script");
                }
                self.bytes.push_str("watch1 timeout 7\n");
                self.now.state = 7;
            }
            Event::Closed => {
                self.bytes.push_str("watch1 closed\n");
                self.now.state = 1;
            }
            Event::Invalid => {
                self.bytes.push_str("watch1 invalid\n");
                self.now.state = 2;
            }
        }
        Ok(())
    }

    /// Advance on the original grid. Report every elapsed period skipped
    /// through the end of the probe. Never backfill samples for missed slots.
    pub fn sample(&mut self, wake: u64, end: u64) -> Check<()> {
        let c = self.now;
        if c.seq == self.start.seq + SAMPLES || wake < c.due || end < wake {
            return Err("invalid observation");
        }
        let release = Release::at(c.due, end).ok_or("observation clock overflow")?;
        writeln!(self.bytes, "watch1 sample {} {} {wake} {end} {}",
                 c.seq, c.due, release.skipped).unwrap();
        self.now.seq += 1;
        self.now.due = release.next_ns;
        Ok(())
    }

    pub fn finish(mut self) -> Check<(String, Summary)> {
        if self.now.seq - self.start.seq != SAMPLES {
            return Err("short observation segment");
        }
        let checksum = binding(self.bytes.as_bytes());
        writeln!(self.bytes, "watch1 end {checksum}").unwrap();
        if self.bytes.len() > LIMIT {
            return Err("observation segment too large");
        }
        Ok((self.bytes, Summary { start: self.start, end: self.now, checksum }))
    }
}

/// Reconstruct the canonical bytes from each observation. This also checks
/// all redundant fields, exact ordering, the footer and the byte checksum.
pub fn inspect(bytes: &[u8]) -> Check<Summary> {
    if bytes.len() > LIMIT {
        return Err("oversized observation segment");
    }
    let mut lines = bytes.split_inclusive(|&b| b == b'\n');
    let first = lines.next().ok_or("missing observation header")?;
    let mut seg = Segment::begin(Cursor::from_header(first)?)?;
    for line in lines {
        if line.starts_with(b"watch1 end ") {
            let (canonical, info) = seg.finish()?;
            if canonical.as_bytes() != bytes {
                return Err("damaged observation segment");
            }
            return Ok(info);
        }
        if line.starts_with(b"watch1 sample ") {
            let [_, _, wake, end, _] = fields::<5>(line, b"watch1 sample ")?;
            seg.sample(wake, end)?;
        } else {
            let event = Event::parse(line.strip_prefix(b"watch1 ").ok_or("bad observer line")?)?;
            seg.event(event)?;
        }
    }
    Err("missing observation footer")
}

pub fn verify_stream(bytes: &[u8]) -> Check<Cursor> {
    verify_window(bytes, Cursor::START)
}

/// Verify one entire volume in the context of the preceding volume.
pub fn verify_window(bytes: &[u8], mut cursor: Cursor) -> Check<Cursor> {
    if cursor.observed() % WINDOW != 0 {
        return Err("unaligned observation window");
    }
    if bytes.len() > LIMIT * SEGMENTS {
        return Err("oversized observation stream");
    }
    let mut rest = bytes;
    for _ in 0..SEGMENTS {
        let mut len = 0;
        for line in rest.split_inclusive(|&b| b == b'\n') {
            len += line.len();
            if line.starts_with(b"watch1 end ") {
                break;
            }
        }
        let info = inspect(&rest[..len])?;
        if info.start != cursor {
            return Err("discontinuous observation stream");
        }
        cursor = info.end;
        rest = &rest[len..];
    }
    if !rest.is_empty() {
        return Err("trailing observation data");
    }
    Ok(cursor)
}
