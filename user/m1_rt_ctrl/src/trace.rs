//! Small post-loop export shared by the scripted M1 controller and host replay.
//! Edge1 is an untrusted diagnostic format. The checksum only catches damage.

use crate::timing::{Totals, PERIOD_NS};

pub const SCRIPTED: u64 = 1;
pub const LINE_CAP: usize = 192;
pub const VETO: u64 = 1;
pub const STALE: u64 = 2;
pub const WORK_MISS: u64 = 4;
pub const WORK_LIMIT_NS: u64 = 5_000_000;

pub struct Digest(u64);

impl Digest {
    pub fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    // FNV-1a across fixed-width little-endian integers, excluding the checksum.
    pub fn add(&mut self, values: &[u64]) -> u64 {
        for value in values {
            for byte in value.to_le_bytes() {
                self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
            }
        }
        self.0
    }
}

pub struct Export<F> {
    send: F,
    digest: Digest,
    remaining: u64,
    next: u64,
}

impl<F: FnMut(&[u8]) -> bool> Export<F> {
    pub fn begin(send: F, origin: u64, first_due: u64, count: u64) -> Option<Self> {
        let mut export = Self {
            send,
            digest: Digest::new(),
            remaining: count,
            next: 0,
        };
        let fields = [origin, PERIOD_NS, first_due, count];
        export.digest.add(&fields);
        export.line(b"edge1 start", &fields)?;
        Some(export)
    }

    pub fn tick(&mut self, due: u64, wake: u64, end: u64, waits: u64, flags: u64) -> Option<()> {
        if self.remaining == 0 {
            return None;
        }
        let fields = [self.next, due, wake, end, waits, flags];
        self.digest.add(&fields);
        self.line(b"edge1 tick", &fields)?;
        self.remaining -= 1;
        self.next += 1;
        Some(())
    }

    pub fn finish(mut self, totals: Totals) -> Option<()> {
        if self.remaining != 0 {
            return None;
        }
        let mut fields = [totals.waits, totals.skipped, totals.late_outputs, 0];
        let checksum = self.digest.add(&fields[..3]);
        fields[3] = checksum;
        self.line(b"edge1 end", &fields)
    }

    // The longest record is a 10-byte tag, six 21-byte fields and LF.
    fn line(&mut self, tag: &[u8], fields: &[u64]) -> Option<()> {
        let mut buf = [0u8; LINE_CAP];
        let mut pos = tag.len();
        buf.get_mut(..pos)?.copy_from_slice(tag);
        for &value in fields {
            *buf.get_mut(pos)? = b' ';
            pos += 1;
            let start = pos;
            let mut v = value;
            loop {
                *buf.get_mut(pos)? = b'0' + (v % 10) as u8;
                pos += 1;
                v /= 10;
                if v == 0 {
                    break;
                }
            }
            buf[start..pos].reverse();
        }
        *buf.get_mut(pos)? = b'\n';
        (self.send)(&buf[..=pos]).then_some(())
    }
}

/// One atomic serial write per record, after the last control release.
/// Never turn a truncated record or a refused write into a successful check.
pub fn print_grid(grid: &crate::timing::Grid, complete: bool, mut send: impl FnMut(&[u8]) -> bool) -> bool {
    use core::fmt::{self, Write};
    struct Line {
        data: [u8; 256],
        n: usize,
    }
    impl Write for Line {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            let end = self.n.checked_add(s.len()).ok_or(fmt::Error)?;
            self.data.get_mut(self.n..end).ok_or(fmt::Error)?.copy_from_slice(s.as_bytes());
            self.n = end;
            Ok(())
        }
    }
    let mut line = Line { data: [0; 256], n: 0 };
    if let Some(e) = grid.first_overrun {
        if writeln!(
            line,
            "M1_DELAY index={} tick={} hold={} wake_ns={} work_ns={} tail_ns={} skipped={} late={} due_late={}",
            e.index, e.tick, u8::from(e.hold), e.wake_delay_ns, e.work_ns, e.tail_ns,
            e.skipped, u8::from(e.late), u8::from(e.due_late)
        ).is_err() || !send(&line.data[..line.n]) {
            return false;
        }
        line.n = 0;
    }
    writeln!(
        line,
        "{} v=1 period_ns={} sent={} holds={} skipped={} late={} due_late={} cycle_late={} wake_ns={} work_ns={} response_ns={} finish_ns={}",
        if complete { "M1_GRID" } else { "M1_ABORT" },
        PERIOD_NS, grid.sent, grid.holds, grid.all.skipped, grid.all.late_outputs, grid.due_late,
        grid.late_cycles, grid.peak_wake_ns, grid.peak_work_ns, grid.all.max_response_ns,
        grid.peak_finish_ns
    ).is_ok() && send(&line.data[..line.n])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timing::{Grid, Release};

    #[test]
    fn command_on_time_but_late_telemetry_stays_visible() {
        let mut g = Grid::default();
        g.finish_slot(Release::at(1_000_000, 1_010_000).unwrap(),
            1_030_000, 2_000_001, 0, false).unwrap();
        let mut calls = 0;
        assert!(print_grid(&g, true, |line| {
            calls += 1;
            assert!(line.len() <= 256);
            match calls {
                1 => assert_eq!(line, b"M1_DELAY index=0 tick=0 hold=0 wake_ns=10000 work_ns=20000 tail_ns=970001 skipped=0 late=0 due_late=0\n"),
                2 => assert_eq!(line, b"M1_GRID v=1 period_ns=1000000 sent=1 holds=0 skipped=0 late=0 due_late=0 cycle_late=1 wake_ns=10000 work_ns=990001 response_ns=30000 finish_ns=1000001\n"),
                _ => panic!("duplicate record"),
            }
            true
        }));
        assert_eq!(calls, 2);
        assert!(!print_grid(&g, true, |_| false));
        assert!(!print_grid(&g, true, |s| s.starts_with(b"M1_DELAY ")));
        assert!(print_grid(&g, false, |s| s.starts_with(b"M1_DELAY ") || s.starts_with(b"M1_ABORT ")));
    }

    #[test]
    fn grid_summary_includes_all_holds_without_inventing_a_delay() {
        let mut g = Grid::default();
        for i in 1..=4 {
            let r = Release::at(i * PERIOD_NS, i * PERIOD_NS + 1).unwrap();
            g.finish_slot(r, r.wake_ns + 1, r.wake_ns + 2, 0, i != 4).unwrap();
        }
        let mut calls = 0;
        assert!(print_grid(&g, true, |line| {
            calls += 1;
            // Work starts at wake. Only finish includes the 1 ns wake delay
            // as well as both nanoseconds of command and telemetry work.
            assert_eq!(line, b"M1_GRID v=1 period_ns=1000000 sent=4 holds=3 skipped=0 late=0 due_late=0 cycle_late=0 wake_ns=1 work_ns=2 response_ns=2 finish_ns=3\n");
            true
        }));
        assert_eq!(calls, 1);
    }

    #[test]
    fn scripted_export_still_requires_all_rows_and_a_successful_sink() {
        assert!(Export::begin(|_| false, SCRIPTED, 1, 1).is_none());
        let export = Export::begin(|_| true, SCRIPTED, 1, 1).unwrap();
        assert!(export.finish(Totals::default()).is_none());
        let mut calls = 0;
        let mut export = Export::begin(|s| {
            calls += 1;
            assert!(s.ends_with(b"\n"));
            assert!(s.len() <= LINE_CAP);
            true
        }, SCRIPTED, 1, 1).unwrap();
        export.tick(1, 2, 3, 0, VETO | STALE | WORK_MISS).unwrap();
        assert!(export.tick(2, 3, 4, 0, 0).is_none());
        export.finish(Totals::default()).unwrap();
        assert_eq!(calls, 3);
        assert_eq!(WORK_LIMIT_NS, 5_000_000);
    }
}
