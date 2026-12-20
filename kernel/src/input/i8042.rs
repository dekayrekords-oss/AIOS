//! i8042 keyboard polling and PS/2 mouse IRQ12 input.
//!
//! Ports `0x60` (data) and `0x64` (status/command). Confirmed on the host's
//! QEMU 10.0.12: `-machine pc` exposes `i8042` (property `i8042=<bool>`,
//! default on), IRQ 1 keyboard, IRQ 12 mouse. Reset leaves translation off.
//! Keyboard setup forces set-1 translation and leaves IRQ1 disabled. Mouse
//! setup enables the aux port and IRQ12. The I/O APIC delivers IRQ12 to
//! physical APIC ID 0, which is not required to be the CPU that polls the
//! keyboard. The handler and that poll share one owner around the output
//! byte and the aux publish; the shell thread drains the ring into one
//! event queue. Any keyboard timeout fails that source and the shell keeps
//! COM1; an aux failure leaves the keyboard working.
//!
//! Every wait is a bounded status poll ([`IO_SPINS`] iterations). A missing
//! device reads as `0xFF` and fails immediately. Data is read only while
//! status bit 0 (output buffer full) is set — QEMU returns a stale byte
//! otherwise.

use core::arch::asm;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, AtomicUsize, Ordering};

use aios_ps2kbd::{
    scan_controller, shell_byte, take_aux_irq, Classifier, Decoder, InputEvent, InputQueue,
    MouseButton, MouseDecoder, MousePacket, STATUS_AUX, STATUS_IBF, STATUS_OBF,
};

const DATA: u16 = 0x60;
const STATUS: u16 = 0x64;
const CMD_READ_MODE: u8 = 0x20;
const CMD_WRITE_MODE: u8 = 0x60;
const CMD_DISABLE_MOUSE: u8 = 0xA7;
const CMD_ENABLE_MOUSE: u8 = 0xA8;
const CMD_IFACE_TEST: u8 = 0xAB;
const CMD_DISABLE_KBD: u8 = 0xAD;
const CMD_ENABLE_KBD: u8 = 0xAE;
const CMD_WRITE_AUX: u8 = 0xD4;
const KBD_ENABLE_SCAN: u8 = 0xF4;
const MOUSE_ENABLE_SCAN: u8 = 0xF4;
const MOUSE_GSI: u32 = 12;

const MODE_KBD_INT: u8 = 0x01;
const MODE_MOUSE_INT: u8 = 0x02;
const MODE_SYS: u8 = 0x04;
const MODE_NO_KEYLOCK: u8 = 0x08;
const MODE_DISABLE_KBD: u8 = 0x10;
const MODE_DISABLE_MOUSE: u8 = 0x20;
const MODE_TRANSLATE: u8 = 0x40;

/// Same order of magnitude as the UART transmitter bound: a present i8042
/// answers in a handful of reads on QEMU, and a wedged port must not sit here
/// until the harness's inactivity clock fires.
const IO_SPINS: u32 = 100_000;

/// Hardware bytes pulled per shell poll.
///
/// 16 matches the PS/2 output queue (`PS2_QUEUE_SIZE` in QEMU 10
/// `hw/input/ps2.c`). Reading more cannot recover a byte the controller has
/// already dropped. [`poll_shell_byte`] returns after the first shell byte,
/// so the rest of this pull stays queued for the next call.
const SERVICE_BUDGET: u32 = 16;

static KBD_BYTES: AtomicU32 = AtomicU32::new(0);

/// Aux bytes have one producer at a time: IRQ12, or the shell when a byte
/// is still in the output buffer on a later poll. Both claim the same owner
/// before `aux_push`. The handler never touches the keyboard decoder, the
/// event queue, the framebuffer, the window manager, or the heap.
const AUX_QUEUE_CAPACITY: usize = 64;
static AUX_BUF: [AtomicU8; AUX_QUEUE_CAPACITY] = [const { AtomicU8::new(0) }; AUX_QUEUE_CAPACITY];
// A full-ring drop marks the currently empty write slot. The next byte
// published there carries the marker, so bytes queued before the loss retain
// their order and the consumer resets the decoder before any later byte.
static AUX_RESYNC: [AtomicBool; AUX_QUEUE_CAPACITY] =
    [const { AtomicBool::new(false) }; AUX_QUEUE_CAPACITY];
static AUX_READ: AtomicUsize = AtomicUsize::new(0);
static AUX_WRITE: AtomicUsize = AtomicUsize::new(0);
static AUX_DROPPED: AtomicU32 = AtomicU32::new(0);
static MOUSE_IRQS: AtomicU32 = AtomicU32::new(0);
static MOUSE_SPURIOUS: AtomicU32 = AtomicU32::new(0);

struct Driver {
    dec: Decoder,
    queue: InputQueue,
    class: Classifier,
    mouse: MouseDecoder,
    buttons: u8,
    ready: bool,
    mouse_ready: bool,
    /// Consecutive polls that have seen a live aux byte and left it for IRQ12.
    aux_held: u32,
    mode_in: u8,
    mode_out: u8,
    iface: u8,
    ack: u8,
    mouse_ack: u8,
    reason: &'static str,
    mouse_reason: &'static str,
}

struct DriverCell(UnsafeCell<Driver>);

// The shell thread is the only caller. IRQ12 may run on another CPU. It
// publishes through the aux ring under the shared port owner and never
// accesses this cell.
unsafe impl Sync for DriverCell {}

static DRIVER: DriverCell = DriverCell(UnsafeCell::new(Driver {
    dec: Decoder::new(),
    queue: InputQueue::new(),
    class: Classifier::new(),
    mouse: MouseDecoder::new(),
    buttons: 0,
    ready: false,
    mouse_ready: false,
    aux_held: 0,
    mode_in: 0,
    mode_out: 0,
    iface: 0xFF,
    ack: 0,
    mouse_ack: 0,
    reason: "not probed",
    mouse_reason: "not probed",
}));

pub struct Probe {
    pub ready: bool,
    pub mouse_ready: bool,
    pub mode_in: u8,
    pub mode_out: u8,
    pub mouse_ack: u8,
    pub reason: &'static str,
    pub mouse_reason: &'static str,
}

pub struct MouseStats {
    pub irqs: u32,
    pub byte_dropped: u32,
    pub resync_dropped: u32,
    pub overflow_dropped: u32,
}

fn driver() -> &'static mut Driver {
    // SAFETY: only the BSP shell/desktop thread reaches Driver. The IRQ12
    // entry point uses only the separate atomic aux-byte ring.
    unsafe { &mut *DRIVER.0.get() }
}

pub fn probe() -> Probe {
    let d = driver();
    Probe {
        ready: d.ready,
        mouse_ready: d.mouse_ready,
        mode_in: d.mode_in,
        mode_out: d.mode_out,
        mouse_ack: d.mouse_ack,
        reason: d.reason,
        mouse_reason: d.mouse_reason,
    }
}

pub fn mouse_stats() -> MouseStats {
    let d = driver();
    MouseStats {
        irqs: MOUSE_IRQS.load(Ordering::Relaxed),
        byte_dropped: AUX_DROPPED.load(Ordering::Relaxed),
        resync_dropped: d.mouse.resync_dropped(),
        overflow_dropped: d.mouse.overflow_dropped(),
    }
}

pub fn init() {
    let d = driver();
    match bring_up(d) {
        Ok(()) => {
            d.ready = true;
            d.reason = "ok";
            crate::kprintln!(
                "[KBD] i8042 ports 0x60/0x64 irq1=off gsi1=masked mode_in={:#04x} mode_out={:#04x} translation=set1 iface={:#04x} ack={:#04x} queue={} overflow=drop-nonrelease-first",
                d.mode_in,
                d.mode_out,
                d.iface,
                d.ack,
                aios_ps2kbd::INPUT_QUEUE_CAPACITY
            );
            if d.mouse_ready {
                crate::kprintln!(
                    "[MOUSE] i8042 aux irq12=on vector={:#04x} ack={:#04x} stream=3-byte sync=bit3 overflow=drop-packet",
                    crate::arch::x86_64::ioapic::PS2_MOUSE_VECTOR,
                    d.mouse_ack
                );
            } else {
                crate::kprintln!(
                    "[MOUSE] unavailable ({}); keyboard continues",
                    d.mouse_reason
                );
            }
        }
        Err(reason) => {
            d.ready = false;
            d.reason = reason;
            d.class.cancel();
            crate::kprintln!(
                "[KBD] unavailable ({reason}) mode_in={:#04x} mode_out={:#04x} iface={:#04x} ack={:#04x}; serial fallback",
                d.mode_in,
                d.mode_out,
                d.iface,
                d.ack
            );
        }
    }
}

pub fn arm_shell() {
    let d = driver();
    if d.ready {
        if d.mouse_ready {
            discard_keyboard_output(16);
        } else {
            discard_output(16);
        }
    }
    aux_clear();
    d.dec = Decoder::new();
    d.mouse = MouseDecoder::new();
    d.buttons = 0;
    d.queue.clear();
    d.class.cancel();
    d.aux_held = 0;
    KBD_BYTES.store(0, Ordering::Relaxed);
}

pub fn poll_shell_byte() -> Option<u8> {
    // One id for every data-port read this poll drains. Disabled builds and
    // a disarmed recorder do not store a record here.
    super::telemetry::begin_poll();
    let d = driver();
    if !d.ready {
        return None;
    }
    let dropped_before = d.queue.dropped();
    service(d, SERVICE_BUDGET);
    let dropped_now = d.queue.dropped();
    if dropped_now != dropped_before {
        // Shell thread only. `service` itself does not log, allocate, or draw.
        crate::kprintln!("[KBD] queue overflow dropped={dropped_now}");
    }
    while let Some(event) = d.queue.pop() {
        // Without a desktop, pointer events are drained and ignored rather
        // than mistaken for keys. The keyboard's original byte path is intact.
        if let InputEvent::Key(event) = event {
            if let Some(byte) = shell_byte(event) {
                KBD_BYTES.fetch_add(1, Ordering::Relaxed);
                return Some(byte);
            }
        }
    }
    None
}

/// Service the port and hand every unified input event to `f`, in order.
///
/// The shell's own byte path ([`poll_shell_byte`]) converts key events itself.
/// The desktop uses this to route keys and pointer reports to the window
/// manager from the shell thread, leaving nothing behind for a second consumer.
/// Returns how many events were handed over.
pub fn drain_input_events<F: FnMut(InputEvent)>(mut f: F) -> u32 {
    // One id for every data-port read this drain pulls, like `poll_shell_byte`.
    super::telemetry::begin_poll();
    let d = driver();
    if !d.ready {
        return 0;
    }
    service(d, SERVICE_BUDGET);
    let mut handed = 0u32;
    while let Some(event) = d.queue.pop() {
        f(event);
        handed += 1;
    }
    handed
}

/// Count a byte the shell took from a routed key event, so the per-line
/// keyboard telemetry stays true when bytes arrive through the window
/// manager's queue instead of this driver's own path.
pub fn note_routed_byte() {
    KBD_BYTES.fetch_add(1, Ordering::Relaxed);
}

pub fn take_line_kbd_bytes() -> u32 {
    KBD_BYTES.swap(0, Ordering::Relaxed)
}

fn service(d: &mut Driver, budget: u32) {
    scan_controller(
        budget,
        d.mouse_ready,
        &mut d.aux_held,
        &mut d.class,
        &mut d.dec,
        &mut d.queue,
        || in_port(STATUS),
        || in_port(DATA),
        || super::telemetry::controller_read(),
        aux_push,
        mask_for_aux_reclaim,
        restore_after_aux_reclaim,
    );
    for _ in 0..budget {
        let Some((byte, resync)) = aux_pop() else {
            break;
        };
        if resync {
            d.mouse.resync();
        }
        if let Some(packet) = d.mouse.push(byte) {
            push_mouse_packet(d, packet);
        }
    }
}

fn push_mouse_packet(d: &mut Driver, packet: MousePacket) {
    // Motion comes first so a release is delivered at the packet's final
    // position; a press likewise starts at the position where it happened.
    if packet.dx != 0 || packet.dy != 0 {
        d.queue.push(InputEvent::PointerMove {
            dx: packet.dx,
            dy: packet.dy,
        });
    }
    let changed = d.buttons ^ packet.buttons;
    for button in MouseButton::ALL {
        if changed & button.mask() != 0 {
            d.queue.push(InputEvent::Button {
                button,
                pressed: packet.buttons & button.mask() != 0,
            });
        }
    }
    d.buttons = packet.buttons;
}

/// IRQ12 entry. The I/O APIC sends this vector to physical APIC ID 0, which
/// may be a parked AP rather than the shell CPU. The shared owner, not a
/// local interrupt mask, keeps this read exclusive with the shell reclaim.
///
/// This reads at most one aux byte and performs one publish. It deliberately
/// does not call `driver()`: the shell thread may own that cell.
pub fn on_mouse_irq() {
    MOUSE_IRQS.fetch_add(1, Ordering::Relaxed);
    if !take_aux_irq(|| in_port(STATUS), || in_port(DATA), aux_push) {
        MOUSE_SPURIOUS.fetch_add(1, Ordering::Relaxed);
    }
}

/// Clear IF around an aux reclaim without `nomem`, so the port read cannot
/// move ahead of `cli`. `pushfq` writes the stack, so this asm is not
/// `nostack` either.
fn mask_for_aux_reclaim() -> u64 {
    let flags: u64;
    unsafe {
        asm!("pushfq", "pop {}", "cli", out(reg) flags);
    }
    flags
}

fn restore_after_aux_reclaim(flags: u64) {
    unsafe {
        asm!("push {}", "popfq", in(reg) flags);
    }
}

fn aux_push(byte: u8) {
    let write = AUX_WRITE.load(Ordering::Relaxed);
    let read = AUX_READ.load(Ordering::Acquire);
    let next = (write + 1) % AUX_QUEUE_CAPACITY;
    if next == read {
        // Do not let the consumer combine bytes on either side of this loss
        // into a shifted packet. The marker publishes with the next byte.
        AUX_RESYNC[write].store(true, Ordering::Relaxed);
        AUX_DROPPED.fetch_add(1, Ordering::Relaxed);
        return;
    }
    AUX_BUF[write].store(byte, Ordering::Relaxed);
    AUX_WRITE.store(next, Ordering::Release);
}

fn aux_pop() -> Option<(u8, bool)> {
    let read = AUX_READ.load(Ordering::Relaxed);
    let write = AUX_WRITE.load(Ordering::Acquire);
    if read == write {
        return None;
    }
    let byte = AUX_BUF[read].load(Ordering::Relaxed);
    let resync = AUX_RESYNC[read].swap(false, Ordering::AcqRel);
    AUX_READ.store((read + 1) % AUX_QUEUE_CAPACITY, Ordering::Release);
    Some((byte, resync))
}

fn aux_clear() {
    // The BSP is the sole reader. Discard everything published so far without
    // resetting the producer's index underneath a concurrent IRQ12.
    let write = AUX_WRITE.load(Ordering::Acquire);
    AUX_READ.store(write, Ordering::Release);
}

fn bring_up(d: &mut Driver) -> Result<(), &'static str> {
    let first = in_u8(STATUS);
    if first == 0xFF {
        return Err("status 0xff");
    }
    discard_output(16);
    write_cmd(CMD_DISABLE_KBD)?;
    write_cmd(CMD_DISABLE_MOUSE)?;
    discard_output(16);

    // Replies below are read with `read_response` and never passed to the
    // decoder. The classifier stays idle so the first real scan code is a key.
    write_cmd(CMD_IFACE_TEST)?;
    let iface = read_response()?;
    d.iface = iface;
    if iface != 0x00 {
        return Err("iface test");
    }

    write_cmd(CMD_READ_MODE)?;
    let mode_in = read_response()?;
    d.mode_in = mode_in;

    let mode_out = (mode_in | MODE_SYS | MODE_NO_KEYLOCK | MODE_MOUSE_INT | MODE_TRANSLATE)
        & !MODE_KBD_INT
        & !MODE_DISABLE_KBD
        & !MODE_DISABLE_MOUSE;
    write_cmd(CMD_WRITE_MODE)?;
    write_data(mode_out)?;

    write_cmd(CMD_READ_MODE)?;
    let mode_back = read_response()?;
    d.mode_out = mode_back;
    if mode_back & MODE_TRANSLATE == 0 {
        return Err("translation off");
    }

    write_cmd(CMD_ENABLE_KBD)?;
    write_data(KBD_ENABLE_SCAN)?;
    let ack = read_response()?;
    d.ack = ack;
    if ack != 0xFA {
        return Err("enable ack");
    }
    // Anything that landed beside the keyboard ACK is not a key from this
    // session. Mouse setup is independent: an aux failure must not take the
    // already-working keyboard away from the shell.
    discard_output(8);
    match enable_mouse(d) {
        Ok(()) => {
            crate::arch::x86_64::ioapic::route_redirection(
                MOUSE_GSI,
                crate::arch::x86_64::ioapic::PS2_MOUSE_VECTOR,
            );
            let (lo, _) = crate::arch::x86_64::ioapic::read_redirection(MOUSE_GSI);
            if lo & 0xFF == crate::arch::x86_64::ioapic::PS2_MOUSE_VECTOR as u32 {
                d.mouse_ready = true;
                d.mouse_reason = "ok";
                crate::arch::x86_64::ioapic::unmask(MOUSE_GSI);
            } else {
                d.mouse_reason = "irq12 route";
            }
        }
        Err(reason) => {
            d.mouse_reason = reason;
        }
    }
    Ok(())
}

fn enable_mouse(d: &mut Driver) -> Result<(), &'static str> {
    if d.mode_out & MODE_MOUSE_INT == 0 || d.mode_out & MODE_DISABLE_MOUSE != 0 {
        return Err("aux mode");
    }
    write_cmd(CMD_ENABLE_MOUSE)?;
    write_cmd(CMD_WRITE_AUX)?;
    write_data(MOUSE_ENABLE_SCAN)?;
    let ack = read_aux_response()?;
    d.mouse_ack = ack;
    if ack != 0xFA {
        return Err("aux enable ack");
    }
    Ok(())
}

fn discard_output(limit: u32) {
    for _ in 0..limit {
        let status = in_u8(STATUS);
        if status == 0xFF || status & STATUS_OBF == 0 {
            break;
        }
        let _ = in_u8(DATA);
    }
}

fn discard_keyboard_output(limit: u32) {
    for _ in 0..limit {
        let status = in_u8(STATUS);
        if status == 0xFF || status & STATUS_OBF == 0 || status & STATUS_AUX != 0 {
            break;
        }
        let _ = in_u8(DATA);
    }
}

fn write_cmd(cmd: u8) -> Result<(), &'static str> {
    wait_ibf_clear()?;
    out_u8(STATUS, cmd);
    io_pause();
    Ok(())
}

fn write_data(byte: u8) -> Result<(), &'static str> {
    wait_ibf_clear()?;
    out_u8(DATA, byte);
    io_pause();
    Ok(())
}

fn read_response() -> Result<u8, &'static str> {
    wait_obf()?;
    Ok(in_u8(DATA))
}

fn read_aux_response() -> Result<u8, &'static str> {
    for _ in 0..IO_SPINS {
        let status = in_u8(STATUS);
        if status == 0xFF {
            return Err("status 0xff");
        }
        if status & STATUS_OBF != 0 {
            let data = in_u8(DATA);
            if status & STATUS_AUX != 0 {
                return Ok(data);
            }
            // A key arriving during init is not a controller response. Drop it
            // here just as the existing keyboard init drains stray bytes.
            continue;
        }
        core::hint::spin_loop();
    }
    Err("aux obf timeout")
}

fn wait_ibf_clear() -> Result<(), &'static str> {
    for _ in 0..IO_SPINS {
        let status = in_u8(STATUS);
        if status == 0xFF {
            return Err("status 0xff");
        }
        if status & STATUS_IBF == 0 {
            return Ok(());
        }
        core::hint::spin_loop();
    }
    Err("ibf timeout")
}

fn wait_obf() -> Result<(), &'static str> {
    for _ in 0..IO_SPINS {
        let status = in_u8(STATUS);
        if status == 0xFF {
            return Err("status 0xff");
        }
        if status & STATUS_OBF != 0 {
            if status & STATUS_AUX != 0 {
                let _ = in_u8(DATA);
                continue;
            }
            return Ok(());
        }
        core::hint::spin_loop();
    }
    Err("obf timeout")
}

fn io_pause() {
    for _ in 0..4 {
        let _ = in_u8(0x80);
    }
}

fn out_u8(port: u16, val: u8) {
    unsafe {
        asm!(
            "out dx, al",
            in("dx") port,
            in("al") val,
            options(nomem, nostack, preserves_flags)
        );
    }
}

/// Status and data reads on the shell/IRQ path. Not `nomem`: the shared
/// owner and `cli` are memory orderings this instruction must not pass.
fn in_port(port: u16) -> u8 {
    let value: u8;
    unsafe {
        asm!(
            "in al, dx",
            out("al") value,
            in("dx") port,
            options(nostack, preserves_flags)
        );
    }
    value
}

fn in_u8(port: u16) -> u8 {
    let value: u8;
    unsafe {
        asm!(
            "in al, dx",
            out("al") value,
            in("dx") port,
            options(nomem, nostack, preserves_flags)
        );
    }
    value
}
