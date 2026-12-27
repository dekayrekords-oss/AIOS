//! Bounded request/reply framing for a private, explicitly enabled virtual UART.
//! A checksum detects transfer errors. It is not a security or identity check.
//! Only a matching, complete printable response can reach the transcript.
use crate::bootcfg::{find_file, has_signature, FwCfgPort};

pub fn requested(port: &mut impl FwCfgPort) -> bool {
    if !has_signature(port) {
        return false;
    }
    let Some(file) = find_file(port, "opt/aios.assistant") else {
        return false;
    };
    if !matches!(file.size, 8 | 9) {
        return false;
    }
    port.select(file.select as u16);
    b"local-v1".iter().all(|&b| port.read_byte() == b) && (file.size == 8 || port.read_byte() == 0)
}

pub const BLOCK: usize = 12;
pub const ACK: u8 = 6;
pub const FINISH: u8 = 4;
pub const REJECT: u8 = 21;
pub const CANCEL: u8 = 24;
pub const STOP: u8 = 26;
pub const GREETING: &[u8] = b"\n\x02AIOS.LocalChat/2\x03\n";

/// Reception is disabled on the host until this exact delimiter has crossed
/// the UART. Preserve progress when a byte cannot be accepted this tick.
pub struct Handshake(usize);
impl Handshake {
    pub const fn new() -> Self {
        Self(0)
    }
    pub fn ready(&self) -> bool {
        self.0 == GREETING.len()
    }
    pub fn tick(&mut self, io: &mut impl Port) -> bool {
        while self.0 < GREETING.len() {
            if !io.offer(GREETING[self.0]) {
                return false;
            }
            self.0 += 1;
        }
        true
    }
}

/// A clock packet has a short deadline. A stopped inference child may take
/// much longer than this to exit. After opening or interrupting a channel,
/// forbid time and text requests until the *same* host worker that owned the
/// previous delivery has finished it. This is flow control, not authentication.
///
/// The request uses the ordinary checksum and a fresh 64-bit sequence. The
/// reply is a single 12-byte UART block (including a checksum). A sliding
/// window consumes any interrupted answer bytes without acknowledging them.
/// A retry gets its own sequence so a late reply cannot start a new turn.
pub struct Barrier {
    request: [u8; 36],
    expected: [u8; BLOCK],
    window: [u8; BLOCK],
    sent: usize,
    attempts: u8,
    started: u64,
    done: bool,
}

impl Barrier {
    pub const fn new() -> Self {
        Self {
            request: [0; 36],
            expected: [0; BLOCK],
            window: [0; BLOCK],
            sent: 0,
            attempts: 0,
            started: 0,
            done: false,
        }
    }

    pub fn ready(&self) -> bool {
        self.done
    }

    fn start(&mut self, seq: u64, now: u64) {
        self.attempts += 1;
        self.started = now;
        self.sent = 0;
        self.window.fill(0);
        self.request[..4].copy_from_slice(b"\nB1 ");
        digits(seq, &mut self.request[4..20]);
        self.request[20..27].copy_from_slice(b" ready ");
        let check = checksum(&self.request[1..26]);
        digits(u64::from(check), &mut self.request[27..35]);
        self.request[35] = b'\n';
        self.expected[0] = 0x1c;
        self.expected[1..9].copy_from_slice(&seq.to_be_bytes());
        self.expected[9..11].copy_from_slice(&(check as u16).to_be_bytes());
        self.expected[11] = 0x1d;
    }

    pub fn tick(&mut self, io: &mut impl Port, now: u64, mut next: impl FnMut() -> u64) -> bool {
        if self.done {
            return true;
        }
        if now == 0 {
            return false;
        }
        if self.attempts == 0 {
            self.start(next(), now);
        }
        // Drain before sending. Even a byte-for-byte echo received before
        // the request is on the wire cannot open this gate.
        for _ in 0..32 {
            let Some(byte) = io.read() else {
                break;
            };
            if self.sent == self.request.len() {
                self.window.rotate_left(1);
                self.window[BLOCK - 1] = byte;
                if self.window == self.expected {
                    self.done = true;
                    return true;
                }
            }
        }
        if self.sent == self.request.len() && now.saturating_sub(self.started) >= 4_000_000_000 {
            if self.attempts >= 3 {
                return false;
            }
            self.start(next(), now);
        }
        for _ in 0..32 {
            if self.sent == self.request.len() || !io.offer(self.request[self.sent]) {
                break;
            }
            self.sent += 1;
            if self.sent == self.request.len() {
                self.started = now;
            }
        }
        false
    }
}

/// A close survives dropping the window. A close also overrides a pending
/// keyboard stop. Only the single desktop thread touches the virtual UART.
pub struct Control(core::sync::atomic::AtomicU8);
impl Control {
    pub const fn new() -> Self {
        Self(core::sync::atomic::AtomicU8::new(0))
    }
    pub fn ready(&self) -> bool {
        self.0.load(core::sync::atomic::Ordering::Acquire) == 0
    }
    pub fn enqueue(&self, command: u8) {
        use core::sync::atomic::Ordering;
        if command == CANCEL {
            self.0.store(CANCEL, Ordering::Release);
        } else if command == STOP {
            let _ = self
                .0
                .compare_exchange(0, STOP, Ordering::AcqRel, Ordering::Acquire);
        }
    }
    pub fn flush(&self, io: &mut impl Port) -> bool {
        use core::sync::atomic::Ordering;
        let command = self.0.load(Ordering::Acquire);
        if command == 0 {
            return true;
        }
        io.offer(command)
            && self
                .0
                .compare_exchange(command, 0, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
    }
}
pub const TIMEOUT_NS: u64 = 85_000_000_000;
pub const QUESTION: usize = 192;
pub const ANSWER: usize = 768;
const HEADER: usize = 20; // kind, space, 16 hex digits, space
const TRAILER: usize = 9; // space, 8 checksum digits
const HEX: &[u8; 16] = b"0123456789abcdef";

fn printable(x: u8) -> bool {
    (b' '..=b'~').contains(&x)
}
pub fn checksum(b: &[u8]) -> u32 {
    let mut c = !0u32;
    for &x in b {
        c ^= u32::from(x);
        for _ in 0..8 {
            c = (c >> 1) ^ (0xedb88320 & 0u32.wrapping_sub(c & 1));
        }
    }
    !c
}
fn digits(mut n: u64, out: &mut [u8]) {
    for x in out.iter_mut().rev() {
        *x = HEX[n as usize & 15];
        n >>= 4;
    }
}
pub trait Port {
    /// Return true only when the byte has been accepted.
    fn offer(&mut self, byte: u8) -> bool;
    fn read(&mut self) -> Option<u8>;
}

pub struct Delivery<'a> {
    pub req: u64,
    pub preview: bool,
    pub deferred: Option<u8>,
    pub interrupted: bool,
    pub result: Result<&'a str, &'a str>,
}
pub struct Channel {
    first: bool,
    active: Option<u64>,
    started: u64,
    tx: [u8; 2 + HEADER + QUESTION + TRAILER],
    sent: usize,
    len: usize,
    rx: [u8; HEADER + ANSWER + TRAILER],
    used: usize,
    bad: bool,
    ack: bool,
    fragment: usize,
    complete: bool,
    next_frame: bool,
}
impl Channel {
    pub const fn new() -> Self {
        Self {
            first: true,
            active: None,
            started: 0,
            tx: [0; 2 + HEADER + QUESTION + TRAILER],
            sent: 0,
            len: 0,
            rx: [0; HEADER + ANSWER + TRAILER],
            used: 0,
            bad: false,
            ack: false,
            fragment: 0,
            complete: false,
            next_frame: false,
        }
    }
    pub fn idle(&self) -> bool {
        self.active.is_none()
    }

    /// The sequence is unique across windows, unlike panel request numbers.
    /// A leading newline discards any partial request left by a closed window.
    pub fn begin(&mut self, id: u64, seq: u64, prompt: &str, now: u64) -> Result<(), &'static str> {
        if !self.idle() {
            return Err("Local assistant busy");
        }
        let b = prompt.as_bytes();
        if now == 0 {
            return Err("Local assistant needs a calibrated clock");
        }
        if b.len() > QUESTION || prompt.trim().is_empty() || !b.iter().copied().all(printable) {
            return Err("Enter a question using printable English keyboard characters");
        }
        // The panel numbers questions from one. Zero is a private time
        // exchange: it cannot consume or reset the first-turn marker.
        if id == 0 && prompt != "localtime" {
            return Err("Invalid time request");
        }
        self.tx[..4].copy_from_slice(if id == 0 {
            b"\nT1 "
        } else if self.first {
            b"\nN1 "
        } else {
            b"\nQ1 "
        });
        digits(seq, &mut self.tx[4..20]);
        self.tx[20] = b' ';
        let end = 1 + HEADER + b.len();
        self.tx[21..end].copy_from_slice(b);
        let crc = checksum(&self.tx[1..end]);
        self.tx[end] = b' ';
        digits(u64::from(crc), &mut self.tx[end + 1..end + TRAILER]);
        self.len = end + TRAILER + 1; // end already includes the leading newline
        self.tx[self.len - 1] = b'\n';
        self.sent = 0;
        self.used = 0;
        self.fragment = 0;
        self.bad = false;
        self.ack = false;
        self.complete = false;
        self.next_frame = false;
        self.started = now;
        self.active = Some(id);
        Ok(())
    }
    pub fn stop_question(&mut self) -> Option<u64> {
        let req = self.active?;
        if req == 0 {
            return None;
        }
        self.active = None;
        Some(req)
    }
    fn expire(&mut self, req: u64, deferred: Option<u8>) -> Delivery<'_> {
        self.active = None;
        if req != 0 {
            self.first = true;
        }
        Delivery {
            req,
            preview: false,
            deferred,
            interrupted: true,
            result: Err("Local model timed out. Try again."),
        }
    }
    fn decode(&self) -> Result<&str, &str> {
        let bad = "Local link error. Try again.";
        let b = &self.rx[..self.used];
        if self.bad || b.len() <= HEADER + TRAILER || b[19] != b' ' {
            return Err(bad);
        }
        let end = b.len() - TRAILER;
        let mut code = [0; 8];
        digits(u64::from(checksum(&b[..end])), &mut code);
        if b[end] != b' ' || b[end + 1..] != code {
            return Err(bad);
        }
        let content = core::str::from_utf8(&b[HEADER..end]).map_err(|_| bad)?;
        if content.trim().is_empty() {
            return Err(bad);
        }
        match &b[..3] {
            b"R1 " => Ok(content),
            b"P1 " if matches!(self.active, Some(id) if id != 0) => Ok(content),
            b"E1 " => Err(content),
            _ => Err(bad),
        }
    }
    /// No waits or allocations. Backpressure after twelve bytes leaves four
    /// hardware FIFO slots free even when the desktop thread is descheduled.
    pub fn poll(&mut self, io: &mut impl Port, now: u64) -> Option<Delivery<'_>> {
        let req = self.active?;
        let deadline = if req == 0 { 1_000_000_000 } else { TIMEOUT_NS };
        if now.saturating_sub(self.started) >= deadline {
            let command = if req == 0 { STOP } else { CANCEL };
            let deferred = (!io.offer(command)).then_some(command);
            return Some(self.expire(req, deferred));
        }
        if self.next_frame {
            self.next_frame = false;
            self.used = 0;
            self.complete = false;
            self.bad = false;
            self.fragment = 0;
            self.ack = false;
        }
        for _ in 0..32 {
            if self.sent == self.len {
                break;
            }
            if !io.offer(self.tx[self.sent]) {
                return None;
            }
            self.sent += 1;
        }
        if self.sent < self.len {
            return None;
        }
        for _ in 0..=BLOCK {
            if self.complete {
                // A final status is distinct from flow control, even if LF is
                // byte twelve. Do not commit host context on a corrupt reply.
                let status = if self.decode().is_ok() {
                    FINISH
                } else {
                    REJECT
                };
                if !io.offer(status) {
                    return None;
                }
                // A preview is a full visible prefix, never an instruction
                // or a final answer. Retain its borrow until the next tick.
                let preview = status == FINISH && req != 0 && self.rx.starts_with(b"P1 ");
                if preview {
                    self.next_frame = true;
                } else {
                    self.active = None;
                    if req != 0 {
                        self.first = false;
                    }
                }
                return Some(Delivery {
                    req,
                    preview,
                    deferred: None,
                    interrupted: false,
                    result: self.decode(),
                });
            }
            if self.ack {
                if !io.offer(ACK) {
                    return None;
                }
                self.ack = false;
            }
            let b = io.read()?;
            if b == b'\n' {
                self.fragment = 0;
                if self.used >= 19 && self.rx[3..19] == self.tx[4..20] {
                    self.complete = true;
                    continue;
                }
                // Stale response from a previous window or expired request.
                self.bad = false;
                self.used = 0;
                continue;
            }
            if self.used < self.rx.len() {
                self.rx[self.used] = b;
                self.used += 1;
                if !printable(b) {
                    self.bad = true;
                }
            } else {
                self.bad = true;
            }
            self.fragment += 1;
            if self.fragment == BLOCK {
                self.fragment = 0;
                self.ack = true;
            }
        }
        None
    }
}
