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
