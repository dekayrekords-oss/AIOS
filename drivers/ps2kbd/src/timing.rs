//! Bounded guest timing records.
//!
//! The kernel stamps these on the shell thread. The log does not allocate.
//! When it is disabled, `push` stores nothing and does not count a drop.
//! When it is full, the new record is refused and `dropped` increases. The
//! records already stored stay, so a span that was captured is not replaced
//! by a later one. A full log is not a device-queue drop and not a decoder
//! drop.

/// How many records one capture keeps.
pub const TIMING_CAP: usize = 512;

pub const FLAG_KEYBOARD: u16 = 1;
pub const FLAG_SERIAL: u16 = 2;
pub const FLAG_EMPTY_DAMAGE: u16 = 4;
pub const FLAG_REJECTED: u16 = 8;

/// One point on the keyboard-to-console path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Stage {
    ControllerRead = 1,
    Accepted = 2,
    EditDone = 3,
    PresentDone = 4,
    Submit = 5,
    CommandDone = 6,
}

impl Stage {
    pub const fn name(self) -> &'static str {
        match self {
            Stage::ControllerRead => "read",
            Stage::Accepted => "accept",
            Stage::EditDone => "edit",
            Stage::PresentDone => "present",
            Stage::Submit => "submit",
            Stage::CommandDone => "command",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Record {
    pub seq: u32,
    pub poll_id: u32,
    pub event_id: u32,
    pub cmd_id: u32,
    pub tsc: u64,
    pub cpu: u32,
    pub stage: Stage,
    pub flags: u16,
}

/// Fixed capture. `seq` keeps increasing across `clear` so a dump cannot
/// reuse a sequence number from an earlier capture in the same boot.
pub struct TimingLog {
    slots: [Record; TIMING_CAP],
    len: u32,
    dropped: u32,
    seq: u32,
    enabled: bool,
}

impl TimingLog {
    pub const fn new() -> Self {
        Self {
            slots: [Record {
                seq: 0,
                poll_id: 0,
                event_id: 0,
                cmd_id: 0,
                tsc: 0,
                cpu: 0,
                stage: Stage::ControllerRead,
                flags: 0,
            }; TIMING_CAP],
            len: 0,
            dropped: 0,
            seq: 0,
            enabled: false,
        }
    }

    pub fn enable(&mut self) {
        self.clear();
        self.enabled = true;
    }

    pub fn disable(&mut self) {
        self.enabled = false;
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn len(&self) -> u32 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn dropped(&self) -> u32 {
        self.dropped
    }

    pub fn clear(&mut self) {
        self.len = 0;
        self.dropped = 0;
    }

    pub fn records(&self) -> &[Record] {
        &self.slots[..self.len as usize]
    }

    /// Store one record. Disabled calls store nothing. A full log refuses
    /// the new record.
    pub fn push(&mut self, mut record: Record) -> bool {
        if !self.enabled {
            return false;
        }
        if self.len as usize >= TIMING_CAP {
            self.dropped = self.dropped.saturating_add(1);
            return false;
        }
        self.seq = self.seq.saturating_add(1);
        record.seq = self.seq;
        self.slots[self.len as usize] = record;
        self.len += 1;
        true
    }
}

impl Default for TimingLog {
    fn default() -> Self {
        Self::new()
    }
}

/// What the first `from` record at or after `start` did.
pub enum SpanStep {
    /// Index of the matching `to` record, and the tick delta.
    Span {
        to_index: usize,
        ticks: u64,
    },
    /// Index of the `from` record that has no later `to` with its id.
    Unmatched {
        from_index: usize,
    },
    Done,
}

/// Why a `from`/`to` pair is not one span. Both mean the two ticks are not one
/// clock, so a caller that sees this must not publish a partial set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpanError {
    /// The pair's records came from different CPUs.
    CpuChange,
    /// The `to` record's counter is below the `from` record's.
    BackwardsCounter,
}

/// Look at one `from` record.
///
/// `same_event` pairs on `event_id`. Otherwise the pair shares `cmd_id`.
/// A `to` on a different cpu is not a span: TSC values from two CPUs are
/// not one clock. A backwards counter is not a span. Either of those fails
/// the call, and the error names which. The caller does not publish a partial
/// set after that failure.
pub fn next_span(
    records: &[Record],
    start: usize,
    from: Stage,
    to: Stage,
    same_event: bool,
) -> Result<SpanStep, SpanError> {
    let mut i = start;
    while i < records.len() && records[i].stage != from {
        i += 1;
    }
    if i >= records.len() {
        return Ok(SpanStep::Done);
    }
    let left = records[i];
    let mut j = i + 1;
    while j < records.len() {
        let right = records[j];
        let same_id = if same_event {
            left.event_id != 0 && left.event_id == right.event_id
        } else {
            left.cmd_id != 0 && left.cmd_id == right.cmd_id
        };
        if same_id && right.stage == to {
            if right.cpu != left.cpu {
                return Err(SpanError::CpuChange);
            }
            if right.tsc < left.tsc {
                return Err(SpanError::BackwardsCounter);
            }
            return Ok(SpanStep::Span {
                to_index: j,
                ticks: right.tsc - left.tsc,
            });
        }
        j += 1;
    }
    Ok(SpanStep::Unmatched { from_index: i })
}

/// Collect spans. `unmatched` counts `from` records with no `to`.
/// The returned count is every span, including ones that did not fit in
/// `out`. Only the first `out.len()` deltas are stored. A cpu change or a
/// backwards counter fails the whole call.
pub fn collect_spans(
    records: &[Record],
    from: Stage,
    to: Stage,
    same_event: bool,
    out: &mut [u64],
) -> Result<(usize, u32), SpanError> {
    let mut n = 0usize;
    let mut unmatched = 0u32;
    let mut cursor = 0usize;
    loop {
        match next_span(records, cursor, from, to, same_event)? {
            SpanStep::Span { to_index, ticks } => {
                if n < out.len() {
                    out[n] = ticks;
                }
                n += 1;
                cursor = to_index + 1;
            }
            SpanStep::Unmatched { from_index } => {
                unmatched = unmatched.saturating_add(1);
                cursor = from_index + 1;
            }
            SpanStep::Done => return Ok((n, unmatched)),
        }
    }
}
