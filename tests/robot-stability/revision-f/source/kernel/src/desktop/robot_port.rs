//! Optional COM3 only. The boot flag is nested under the existing local
//! desktop flag. No interrupt handler, clock change or motor output.
use super::robot_packet::ACK_BYTES;
use crate::bootcfg::{find_file, has_signature, FwCfgPort};
use core::sync::atomic::{AtomicBool, Ordering};

static ONBOARD: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);
pub(super) fn profile(port: &mut impl FwCfgPort) -> u8 {
    if !has_signature(port) {
        return 0;
    }
    let Some(f) = find_file(port, "opt/aios.onboard") else {
        return 0;
    };
    if !matches!(f.size, 6 | 7) || f.select > u16::MAX as u32 {
        return 0;
    }
    port.select(f.select as u16);
    let b: [u8; 6] = core::array::from_fn(|_| port.read_byte());
    if f.size == 7 && port.read_byte() != 0 {
        return 0;
    }
    match &b {
        b"lab-v1" => 1,
        b"run-v1" => 2,
        _ => 0,
    }
}
pub(super) fn onboard() -> u8 {
    ONBOARD.load(Ordering::Acquire)
}
static SERVO: AtomicBool = AtomicBool::new(false);
pub(super) fn servo() -> bool {
    SERVO.load(Ordering::Acquire)
}
pub(super) fn wants_servo(port: &mut impl FwCfgPort) -> bool {
    let Some(file) = find_file(port, "opt/aios.servo") else { return false; };
    if !matches!(file.size, 6 | 7) || file.select > u16::MAX as u32 { return false; }
    port.select(file.select as u16);
    b"khz-v1".iter().all(|&b| port.read_byte() == b) && (file.size == 6 || port.read_byte() == 0)
}
static VISION: AtomicBool = AtomicBool::new(false);
pub(super) fn vision() -> bool {
    VISION.load(Ordering::Acquire)
}
pub(super) fn wants_vision(port: &mut impl FwCfgPort) -> bool {
    let Some(file) = find_file(port, "opt/aios.vision") else {
        return false;
    };
    if !matches!(file.size, 6 | 7) || file.select > u16::MAX as u32 {
        return false;
    }
    port.select(file.select as u16);
    b"rgb-v1".iter().all(|&b| port.read_byte() == b) && (file.size == 6 || port.read_byte() == 0)
}
static ENABLED: AtomicBool = AtomicBool::new(false);
pub(super) fn requested(port: &mut impl FwCfgPort) -> bool {
    if !has_signature(port) {
        return false;
    }
    let Some(file) = find_file(port, "opt/aios.motion") else {
        return false;
    };
    if !matches!(file.size, 6 | 7) || file.select > u16::MAX as u32 {
        return false;
    }
    port.select(file.select as u16);
    b"sim-v1".iter().all(|&b| port.read_byte() == b) && (file.size == 6 || port.read_byte() == 0)
}
#[cfg(target_os = "uefi")]
pub(super) fn configure(port: &mut impl FwCfgPort) {
    if requested(port) {
        let mode = profile(port);
        ONBOARD.store(mode, Ordering::Release);
        if mode != 0 && wants_vision(port) {
            VISION.store(true, Ordering::Release);
            if mode==1 && wants_servo(port) {
                SERVO.store(true, Ordering::Release);
                crate::kprintln!("[SERVO] khz-v1 duration_ms={} simulated_only=true",
                    super::slide_page::SERVO_COUNT);
            }
            #[cfg(target_arch = "x86_64")]
            super::compositor::scanout_device::configure(port);
            crate::kprintln!("[VISION] rgb-v1 selected, virtual camera only");
        }
        ENABLED.store(true, Ordering::Release);
        crate::kprintln!("[SIMVIEW] sim-v1 selected, virtual COM3 telemetry only");
    }
}
pub(super) fn enabled() -> bool {
    ENABLED.load(Ordering::Acquire)
}

pub(super) trait Link {
    fn prepare(&mut self) -> bool;
    fn post(&mut self, request: &[u8; ACK_BYTES]) -> bool;
    fn read(&mut self) -> Option<u8>;
}
#[cfg(target_os = "uefi")]
pub(super) struct Com3;
#[cfg(target_os = "uefi")]
impl Com3 {
    pub(super) fn chunk(&mut self, b: &[u8]) -> bool {
        let lsr = self.get(5);
        if lsr == 0xff || lsr & 0x20 == 0 || b.len() != 16 {
            return false;
        }
        for &x in b {
            self.set(0, x);
        }
        true
    }
    const BASE: u16 = 0x3e8;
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
}
#[cfg(target_os = "uefi")]
impl Link for Com3 {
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
        self.get(5) != 0xff && self.get(2) & 0xc0 == 0xc0
    }
    // Once the transmitter FIFO is empty all eight bytes fit. Never
    // spin on the UART, and never write an incomplete credit.
    fn post(&mut self, request: &[u8; ACK_BYTES]) -> bool {
        let lsr = self.get(5);
        if lsr == 0xff || lsr & 0x20 == 0 {
            return false;
        }
        for &b in request {
            self.set(0, b)
        }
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
