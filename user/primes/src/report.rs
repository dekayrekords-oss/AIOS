//! Primes report and the console chunking that respects `CONSOLE_MAX`.
//!
//! No `userlib` and no allocator. The guest calls this, and the host xtask
//! tests compile this same file and drive it with the kernel's refuse rule.

/// Must match `CONSOLE_MAX` in `kernel/src/syscall.rs`. One call larger than
/// this returns `u64::MAX` and commits no bytes.
pub const CONSOLE_MAX: usize = 256;

/// Worst case is every integer through the sieve cap of 4095: four digits
/// plus a space, and the trailer. 24576 covers that. The console chunks the
/// write; this buffer still holds the whole report.
const REPORT_CAP: usize = 24576;

pub struct Report {
    data: [u8; REPORT_CAP],
    len: usize,
    count: usize,
}

impl Report {
    pub fn as_slice(&self) -> &[u8] {
        &self.data[..self.len]
    }

    pub fn count(&self) -> usize {
        self.count
    }
}

/// Sieve up to `limit`, clamped the way `prog_main` clamps: at least 2, and
/// at most 4095 because the sieve has 4096 slots and slot 0 is unused.
pub fn format_report(limit: usize) -> Report {
    let cap = limit.max(2).min(4095);
    let mut sieve = [false; 4096]; // sieve[i] == false  =>  i prime
    let mut i = 2usize;
    while i <= cap {
        if !sieve[i] {
            let mut j = i * i;
            while j <= cap {
                sieve[j] = true;
                j += i;
            }
        }
        i += 1;
    }

    let mut report = Report {
        data: [0; REPORT_CAP],
        len: 0,
        count: 0,
    };
    for n in 2usize..=cap {
        if !sieve[n] {
            report.push_dec(n as u64);
            report.push(b" ");
            report.count += 1;
        }
    }
    report.push(b"\nprimes up to ");
    report.push_dec(cap as u64);
    report.push(b": ");
    report.push_dec(report.count as u64);
    report.push(b"\n");
    report
}

/// Write `bytes` in `CONSOLE_MAX` chunks. A short or refused call stops the
/// report; the kernel does not accept a partial console write.
pub fn write_chunks(bytes: &[u8], mut emit: impl FnMut(&[u8]) -> i64) -> bool {
    let mut off = 0;
    while off < bytes.len() {
        let end = (off + CONSOLE_MAX).min(bytes.len());
        let n = emit(&bytes[off..end]);
        if n < 0 || n as usize != end - off {
            return false;
        }
        off = end;
    }
    true
}

impl Report {
    fn push(&mut self, bytes: &[u8]) {
        let end = self.len + bytes.len();
        // Tied to the 4095 sieve cap above. Overflow is a programming error,
        // not a guest input: `parse_limit` never asks for a larger report.
        debug_assert!(
            end <= self.data.len(),
            "primes report exceeded the 24576-byte buffer"
        );
        self.data[self.len..end].copy_from_slice(bytes);
        self.len = end;
    }

    fn push_dec(&mut self, mut v: u64) {
        let mut tmp = [0u8; 20];
        let mut i = tmp.len();
        if v == 0 {
            i -= 1;
            tmp[i] = b'0';
        } else {
            while v > 0 {
                i -= 1;
                tmp[i] = b'0' + (v % 10) as u8;
                v /= 10;
            }
        }
        self.push(&tmp[i..]);
    }
}
