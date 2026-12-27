//! Explicit QEMU desktop profile only. No network stack, OS command or
//! firmware service is involved in delivering model text to the panel.
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[path = "local_wire.rs"]
mod wire;
use wire::Port;
use super::assistant::LocalContact;

static ENABLED: AtomicBool = AtomicBool::new(false);
static SEQUENCE: AtomicU64 = AtomicU64::new(1);
static CONTROL: wire::Control = wire::Control::new();

/// Also called while the panel is closed so backpressure cannot discard a
/// stop. Never touch a port outside the explicitly opted-in virtual session.
pub(super) fn flush_control() {
    if enabled() && !CONTROL.ready() {
        CONTROL.flush(&mut Com2);
    }
}

/// Called once on the BSP, only after a QEMU desktop boot was explicitly selected.
pub(crate) fn configure(port: &mut impl crate::bootcfg::FwCfgPort) {
    if wire::requested(port) {
        ENABLED.store(true, Ordering::Release);
        super::robot_port::configure(port);
        crate::kprintln!("[LOCALAI] local-v1 requested, virtual COM2, text only");
    }
}
pub(crate) fn enabled() -> bool {
    ENABLED.load(Ordering::Acquire)
}

/// Dedicated virtual COM2. Only the desktop thread owns it in the local profile.
struct Com2;
impl Com2 {
    const BASE: u16 = 0x2f8;
    fn get(&mut self, offset: u16) -> u8 {
        let val: u8;
        // SAFETY: fixed virtual UART registers, only after explicit opt-in.
        unsafe {
            core::arch::asm!("in al, dx", in("dx") Self::BASE + offset, out("al") val,
            options(nomem, nostack, preserves_flags));
        }
        val
    }
    fn set(&mut self, offset: u16, val: u8) {
        // SAFETY: same port ownership as get. No user-selected addresses.
        unsafe {
            core::arch::asm!("out dx, al", in("dx") Self::BASE + offset, in("al") val,
            options(nomem, nostack, preserves_flags));
        }
    }
    fn prepare(&mut self) -> bool {
        if self.get(5) == 0xff {
            return false;
        }
        self.set(3, 3);
        self.set(1, 0); // no interrupts
        self.set(3, 0x80);
        self.set(0, 1); // divisor 1, 115200 8N1
        self.set(1, 0);
        self.set(3, 3);
        self.set(2, 0xc7); // reset, enable both FIFOs, 14-byte trigger
        self.set(4, 3);
        self.get(5) != 0xff
    }
}
impl Port for Com2 {
    fn offer(&mut self, byte: u8) -> bool {
        let status = self.get(5);
        if status == 0xff || status & 0x20 == 0 {
            return false;
        }
        self.set(0, byte);
        true
    }
    fn read(&mut self) -> Option<u8> {
        let status = self.get(5);
        if status != 0xff && status & 1 != 0 {
            Some(self.get(0))
        } else {
            None
        }
    }
}

pub(super) struct Link {
    channel: wire::Channel,
    device: Com2,
    greeting: wire::Handshake,
    barrier: wire::Barrier,
    initialized: bool,
    opened: Option<u64>,
    next_sync: u64,
    clock_start: u64,
}
impl Drop for Link {
    fn drop(&mut self) {
        if self.initialized {
            CONTROL.enqueue(wire::CANCEL);
            CONTROL.flush(&mut self.device);
        }
    }
}
impl Link {
    pub(super) fn for_window() -> Option<Self> {
        enabled().then(|| Self {
            channel: wire::Channel::new(),
            device: Com2,
            greeting: wire::Handshake::new(),
            barrier: wire::Barrier::new(),
            initialized: false,
            opened: None,
            next_sync: 0,
            clock_start: 0,
        })
    }
    fn resynchronize(&mut self) {
        self.barrier = wire::Barrier::new();
        self.opened = None;
        self.next_sync = 0;
    }
    pub(super) fn contact(&self) -> LocalContact {
        let answered = self.greeting.ready() && CONTROL.ready() && self.barrier.ready();
        let now = if answered { 0 } else { crate::syscall::clock_ns_now() };
        LocalContact::observe(answered, self.opened, now)
    }
    pub(super) fn idle(&self) -> bool {
        match self.contact() {
            LocalContact::Answered => self.channel.idle(),
            LocalContact::Checking => false,
            // Keep the existing bounded handoff to send(), which will
            // settle the queued request with its original unavailable error.
            LocalContact::NoReply => true,
        }
    }
    pub(super) fn stop(&mut self) -> Option<u64> {
        let id = self.channel.stop_question()?;
        self.resynchronize();
        CONTROL.enqueue(wire::STOP);
        CONTROL.flush(&mut self.device);
        Some(id)
    }
    pub(super) fn send(&mut self, id: u64, text: &str) -> Result<(), &'static str> {
        if !self.greeting.ready() || !CONTROL.ready() || !self.barrier.ready() {
            return Err("Local model channel unavailable");
        }
        let seq = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        self.channel
            .begin(id, seq, text, crate::syscall::clock_ns_now())
    }
    pub(super) fn poll(&mut self) -> Option<wire::Delivery<'_>> {
        let now = crate::syscall::clock_ns_now();
        self.opened.get_or_insert(now);
        if !CONTROL.ready() {
            return None;
        }
        if !self.initialized {
            self.initialized = self.device.prepare();
            if !self.initialized {
                return None;
            }
        }
        if !self.greeting.tick(&mut self.device) {
            return None;
        }
        if !self.barrier.tick(&mut self.device, now, || {
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        }) {
            return None;
        }
        // The service gives pending questions priority. Clock replies are
        // timestamp samples, never messages, and never reach the model.
        if now != 0 && self.channel.idle() && now >= self.next_sync {
            self.next_sync = now.saturating_add(3_000_000_000);
            if self.send(0, "localtime").is_ok() {
                self.clock_start = now;
            }
        }
        let result = self.channel.poll(&mut self.device, now)?;
        if result.interrupted {
            self.barrier = wire::Barrier::new();
            self.opened = None;
            self.next_sync = 0;
        }
        if let Some(command) = result.deferred {
            CONTROL.enqueue(command);
        }
        if result.req != 0 {
            return Some(result);
        }
        if let Ok(text) = result.result {
            let received = crate::syscall::clock_ns_now();
            if super::info::align_local_time(text, self.clock_start, received) {
                self.next_sync = received.saturating_add(20_000_000_000);
            }
        }
        None
    }
}
