//! Fixed-memory verifier and summary. No file access, allocation or model calls.
use crate::timing::{Release, Totals, PERIOD_NS};
use crate::trace::{Digest, SCRIPTED, STALE, VETO, WORK_LIMIT_NS, WORK_MISS};

pub const MAX_ROWS: u64 = 1_000_000;
pub const BINS: usize = 96;
pub const RECENT: usize = 16;
pub type Check<T> = Result<T, &'static str>;

/// A single complete line in the canonical decimal format. Accept LF or CRLF.
pub fn fields<const N: usize>(line: &[u8], tag: &[u8]) -> Check<[u64; N]> {
    if line.len() > crate::trace::LINE_CAP {
        return Err("oversized line");
    }
    let line = line.strip_suffix(b"\n").ok_or("missing line terminator")?;
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let mut parts = line.strip_prefix(tag).ok_or("unexpected record type")?.split(|&b| b == b' ');
    let mut values = [0u64; N];
    for value in &mut values {
        let bytes = parts.next().ok_or("short record")?;
        if bytes.is_empty() || (bytes.len() > 1 && bytes[0] == b'0') {
            return Err("noncanonical integer");
        }
        for &b in bytes {
            if !b.is_ascii_digit() {
                return Err("invalid digit");
            }
            *value = value.checked_mul(10)
                .and_then(|n| n.checked_add(u64::from(b - b'0'))).ok_or("integer overflow")?;
        }
    }
    if parts.next().is_some() {
        return Err("extra fields");
    }
    Ok(values)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Row {
    pub id: u64,
    pub due: u64,
    pub wake: u64,
    pub end: u64,
    pub waits: u64,
    pub skipped: u64,
    pub flags: u64,
    pub late: bool,
}

impl Row {
    pub fn interrupted(self) -> bool {
        self.waits != 0 || self.skipped != 0 || self.late || self.flags & STALE != 0
    }
}

#[derive(Clone, Copy)]
pub struct Interruption {
    pub before: Option<Row>,
    pub first: Row,
    pub last: Row,
    pub recovered: Option<Row>,
}

pub struct Report {
    pub origin: u64,
    pub count: u64,
    pub totals: Totals,
    pub vetoes: u64,
    pub stale: u64,
    pub work_misses: u64,
    pub max_wake: u64,
    pub max_work: u64,
    pub interrupted: u64,
    pub last_incident: Option<Interruption>,
    pub peaks: [u64; BINS],
    pub gaps: [bool; BINS],
    pub checksum: u64,
    // Upward-rounded microseconds, with a separate over-1ms bucket.
    wake_histogram: [u32; 1002],
    ring: [Row; RECENT],
}

impl Report {
    pub fn slots(&self) -> u64 {
        self.count + self.totals.waits + self.totals.skipped
    }

    pub fn wake_p99_us(&self) -> Option<usize> {
        let mut remaining = (self.count * 99).div_ceil(100);
        for (us, &n) in self.wake_histogram.iter().enumerate().take(1001) {
            if remaining <= u64::from(n) {
                return Some(us);
            }
            remaining -= u64::from(n);
        }
        None
    }

    pub fn recent(&self) -> impl Iterator<Item = Row> + '_ {
        (self.count.saturating_sub(RECENT as u64)..self.count)
            .map(|id| self.ring[id as usize % RECENT])
    }

    fn observe(&mut self, row: Row, prev: Option<Row>) {
        let wake = row.wake - row.due;
        let bin = (row.id * BINS as u64 / self.count) as usize;
        self.peaks[bin] = self.peaks[bin].max(row.end - row.due);
        self.gaps[bin] |= row.interrupted();
        self.wake_histogram[wake.div_ceil(1000).min(1001) as usize] += 1;
        self.max_wake = self.max_wake.max(wake);
        self.max_work = self.max_work.max(row.end - row.wake);
        self.vetoes += u64::from(row.flags & VETO != 0);
        self.stale += u64::from(row.flags & STALE != 0);
        self.work_misses += u64::from(row.flags & WORK_MISS != 0);
        self.ring[row.id as usize % RECENT] = row;

        if row.interrupted() {
            match &mut self.last_incident {
                Some(open) if open.recovered.is_none() => open.last = row,
                _ => {
                    self.interrupted += 1;
                    self.last_incident = Some(Interruption {
                        before: prev,
                        first: row,
                        last: row,
                        recovered: None,
                    });
                }
            }
        } else if let Some(open) = &mut self.last_incident {
            if open.recovered.is_none() {
                open.recovered = Some(row);
            }
        }
    }
}

pub struct Replay {
    report: Report,
    expected_due: u64,
    seen: u64,
    prev: Option<Row>,
    digest: Digest,
}

impl Replay {
    pub fn start(header: [u64; 4]) -> Check<Self> {
        let [origin, period, first_due, count] = header;
        if !(origin == 0 || (origin == SCRIPTED && count == 16)) {
            return Err("unsupported source or scripted length");
        }
        if period != PERIOD_NS || first_due == 0 || !(1..=MAX_ROWS).contains(&count) {
            return Err("invalid period, initial release or count");
        }
        let mut digest = Digest::new();
        digest.add(&header);
        Ok(Self {
            expected_due: first_due,
            seen: 0,
            prev: None,
            digest,
            report: Report {
                origin, count, totals: Totals::default(), vetoes: 0, stale: 0, work_misses: 0,
                max_wake: 0, max_work: 0, interrupted: 0, last_incident: None,
                peaks: [0; BINS], gaps: [false; BINS], checksum: 0,
                wake_histogram: [0; 1002], ring: [Row::default(); RECENT],
            },
        })
    }

    pub fn push(&mut self, fields: [u64; 6]) -> Check<()> {
        let [id, due, wake, end, waits, flags] = fields;
        if id != self.seen || id >= self.report.count {
            return Err("missing, duplicate or reordered output");
        }
        let delta = due.checked_sub(self.expected_due).ok_or("release moved backwards")?;
        let gap = delta / PERIOD_NS;
        if delta % PERIOD_NS != 0 || (gap == 0) != (waits == 0) || waits > gap {
            return Err("unexplained release gap");
        }
        if self.report.origin == SCRIPTED && waits > 4000 {
            return Err("scripted wait bound exceeded");
        }
        // A delayed, unpublished wake can itself skip periods. Only the
        // remaining whole slots are skips. Never double count a wait.
        let extra = gap - waits;
        let previous_end = self.prev.map_or(0, |r| r.end);
        if wake < previous_end
            || (waits != 0 && previous_end.saturating_sub(self.expected_due) / PERIOD_NS > extra)
        {
            return Err("overlapping updates");
        }
        let release = Release::at(due, wake).ok_or("invalid or overflowing release")?;
        let work = end.checked_sub(wake).ok_or("publication before wake")?;
        if flags & !(VETO | STALE | WORK_MISS) != 0
            || flags & (VETO | STALE) == (VETO | STALE)
            || (flags & WORK_MISS != 0) != (work > WORK_LIMIT_NS)
        {
            return Err("inconsistent controller flags");
        }
        let mut totals = self.report.totals;
        totals.waits = totals.waits.checked_add(waits).ok_or("wait overflow")?;
        totals.skipped = totals.skipped.checked_add(extra).ok_or("skip overflow")?;
        totals.record(release, Some(end)).ok_or("timing overflow")?;
        let row = Row {
            id, due, wake, end, waits, skipped: extra + release.skipped,
            flags, late: end > release.next_ns,
        };
        self.digest.add(&fields);
        self.report.totals = totals;
        self.report.observe(row, self.prev);
        self.expected_due = release.next_ns;
        self.seen += 1;
        self.prev = Some(row);
        Ok(())
    }

    pub fn finish(mut self, footer: [u64; 4]) -> Check<Report> {
        let totals = self.report.totals;
        if self.seen != self.report.count
            || footer[..3] != [totals.waits, totals.skipped, totals.late_outputs]
        {
            return Err("incomplete trace or inconsistent totals");
        }
        if self.digest.add(&footer[..3]) != footer[3] {
            return Err("checksum mismatch");
        }
        self.report.checksum = footer[3];
        Ok(self.report)
    }
}
