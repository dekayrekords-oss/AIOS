//! i8042 keyboard polling and PS/2 mouse IRQ12 input.
//!
//! Ports `0x60` (data) and `0x64` (status/command). Confirmed on the host's
//! QEMU 10.0.12: `-machine pc` exposes `i8042` (property `i8042=<bool>`,
//! default on), IRQ 1 keyboard, IRQ 12 mouse. Reset leaves translation off.
//! Keyboard setup forces set-1 translation and leaves IRQ1 disabled. Mouse
//! setup enables the aux port and IRQ12. The I/O APIC targets the BSP.
//! The handler and the keyboard poll share one owner around the output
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
    bring_up_i8042, classify_irq12_override_policy, scan_controller, shell_byte, take_aux_irq,
    unmask_irq12_route, verify_masked_irq12_destination, verify_masked_irq12_route, Classifier,
    Decoder, InputEvent, InputQueue, MaskedIrq12Outcome, MouseButton, MouseDecoder, MousePacket,
    PostUnmaskIrq12Fault, UnmaskIrq12Outcome, IOAPIC_REDIR_MASKED, STATUS_AUX, STATUS_OBF,
};

#[path = "aux_service.rs"]
mod aux_service;

const DATA: u16 = 0x60;
const STATUS: u16 = 0x64;
const MOUSE_GSI: u32 = 12;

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
    button_latch: aios_ps2kbd::ButtonLatch,
    ready: bool,
    mouse_ready: bool,
    controller_isolated: bool,
    post_unmask_fault: Option<PostUnmaskIrq12Fault>,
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
    button_latch: aios_ps2kbd::ButtonLatch::new(),
    ready: false,
    mouse_ready: false,
    controller_isolated: false,
    post_unmask_fault: None,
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
            if let Some(fault) = d.post_unmask_fault {
                log_irq12_unmask_fault(fault);
            }
            if d.mouse_reason != "not probed" {
                if d.post_unmask_fault.is_some() {
                    crate::kprintln!(
                        "[MOUSE] unavailable ({}); post-unmask readback failed ({reason}) aux_cleanup=skipped_after_unmask mode_out={:#04x} ack={:#04x}",
                        d.mouse_reason,
                        d.mode_out,
                        d.mouse_ack
                    );
                } else if d.controller_isolated {
                    crate::kprintln!(
                        "[MOUSE] unavailable ({}); fail-closed ({reason}) controller_isolated=true mode_out={:#04x} ack={:#04x}",
                        d.mouse_reason,
                        d.mode_out,
                        d.mouse_ack
                    );
                } else {
                    crate::kprintln!(
                        "[MOUSE] unavailable ({}); aux cleanup failed ({reason}) controller_isolated=false mode_out={:#04x} ack={:#04x}",
                        d.mouse_reason,
                        d.mode_out,
                        d.mouse_ack
                    );
                }
            }
            let fadt_note = match crate::acpi::fadt_i8042() {
                crate::acpi::FadtI8042::Absent => "; fadt says absent",
                crate::acpi::FadtI8042::Present | crate::acpi::FadtI8042::Unknown => "",
            };
            crate::kprintln!(
                "[KBD] unavailable ({reason}{fadt_note}) mode_in={:#04x} mode_out={:#04x} iface={:#04x} ack={:#04x}; serial fallback",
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
    d.button_latch.cancel(d.buttons);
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
    while let Some(next) = d.queue.pop_for(aios_ps2kbd::InputConsumer::Shell) {
        let event = next.event;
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
    while let Some(next) = d.queue.pop_for(aios_ps2kbd::InputConsumer::Desktop) {
        let event = next.event;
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
    let before = d.queue.audit();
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
        aux_drop_corrupt,
        mask_for_aux_reclaim,
        restore_after_aux_reclaim,
    );
    // Move the decoder out while the callback updates the remaining Driver fields.
    // IRQ12 only publishes to the aux ring and never accesses the Driver.
    let mut mouse = core::mem::replace(&mut d.mouse, MouseDecoder::new());
    let interrupted = core::cell::Cell::new(!d.mouse_ready);
    let discarded = aux_service::drain(
        budget,
        d.mouse_ready,
        &mut mouse,
        || {
            let (byte, gap) = aux_pop()?;
            if gap {
                interrupted.set(true);
            }
            Some((byte, gap))
        },
        |mut packet| {
            if interrupted.replace(false) {
                cancel_contact(d);
            }
            packet.buttons = d.button_latch.filter(packet.buttons);
            push_mouse_packet(d, packet);
        },
    );
    if interrupted.get() {
        cancel_contact(d);
    }
    d.mouse = mouse;
    if discarded != 0 {
        AUX_DROPPED.fetch_add(discarded, Ordering::Relaxed);
    }
    // A missing movement only reduces resolution. Missing an edge makes
    // pending contact and key ownership ambiguous. Retire this burst and
    // demand a fresh make; never replay an unknown held contact as a click.
    let after = d.queue.audit();
    if before.state_lost != after.state_lost || (!before.exhausted && after.exhausted) {
        d.queue.clear();
        d.button_latch.cancel(d.buttons);
        d.buttons = 0;
        if crate::desktop::session::is_running() {
            crate::desktop::wm::cancel_input();
        }
    }
}

fn cancel_contact(d: &mut Driver) {
    if d.buttons != 0 {
        d.button_latch.cancel(d.buttons);
        push_mouse_packet(d, MousePacket { dx: 0, dy: 0, buttons: 0 });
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

/// IRQ12 entry. The I/O APIC targets the BSP. The shared owner, not a
/// local interrupt mask, keeps this read exclusive with the shell reclaim,
/// including if the polling thread runs on another CPU.
///
/// This reads at most one aux byte and performs one publish. It deliberately
/// does not call `driver()`: the shell thread may own that cell.
pub fn on_mouse_irq() {
    MOUSE_IRQS.fetch_add(1, Ordering::Relaxed);
    if !take_aux_irq(
        || in_port(STATUS),
        || in_port(DATA),
        aux_push,
        aux_drop_corrupt,
    ) {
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

fn aux_drop_corrupt() {
    // Called only under the shared port owner when an aux byte arrives with
    // controller parity/timeout status bits set. Drop the corrupted byte and
    // mark the next published slot so the consumer resyncs its 3-byte packet.
    let write = AUX_WRITE.load(Ordering::Relaxed);
    AUX_RESYNC[write].store(true, Ordering::Relaxed);
    AUX_DROPPED.fetch_add(1, Ordering::Relaxed);
}

fn bring_up(d: &mut Driver) -> Result<(), &'static str> {
    let report = bring_up_i8042(
        IO_SPINS,
        || in_port(STATUS),
        || in_port(DATA),
        |cmd| {
            out_u8(STATUS, cmd);
            io_pause();
        },
        |byte| {
            out_u8(DATA, byte);
            io_pause();
        },
        mask_for_aux_reclaim,
        restore_after_aux_reclaim,
        prepare_mouse_irq12,
        unmask_mouse_irq12,
    );
    d.mouse_ready = report.mouse_ready;
    d.controller_isolated = report.controller_isolated;
    d.post_unmask_fault = report.post_unmask_fault;
    d.mode_in = report.mode_in;
    d.mode_out = report.mode_out;
    d.iface = report.iface;
    d.ack = report.ack;
    d.mouse_ack = report.mouse_ack;
    d.mouse_reason = report.mouse_reason;
    if report.ready {
        Ok(())
    } else {
        Err(report.reason)
    }
}

fn prepare_mouse_irq12() -> MaskedIrq12Outcome {
    let outcome = verify_masked_irq12_route(
        crate::arch::x86_64::ioapic::PS2_MOUSE_VECTOR,
        crate::arch::x86_64::smp::idt_gate_present,
        |vector| crate::arch::x86_64::ioapic::route_redirection(MOUSE_GSI, vector),
        || crate::arch::x86_64::ioapic::read_redirection(MOUSE_GSI).0,
    );
    let outcome = classify_irq12_override_policy(
        outcome,
        crate::arch::x86_64::ioapic::is_override_refused(MOUSE_GSI),
    );
    verify_masked_irq12_destination(
        outcome,
        crate::arch::x86_64::ioapic::bsp_apic_id(),
        || crate::arch::x86_64::ioapic::read_redirection(MOUSE_GSI).1,
    )
}

fn unmask_mouse_irq12() -> UnmaskIrq12Outcome {
    unmask_irq12_route(
        crate::arch::x86_64::ioapic::PS2_MOUSE_VECTOR,
        |vector| crate::arch::x86_64::ioapic::route_redirection(MOUSE_GSI, vector),
        || crate::arch::x86_64::ioapic::read_redirection(MOUSE_GSI).0,
        || crate::arch::x86_64::ioapic::unmask(MOUSE_GSI),
    )
}

fn write_raw_serial_bounded(bytes: &[u8]) -> bool {
    for &byte in bytes {
        if !crate::arch::x86_64::serial::write_byte_raw_bounded(byte) {
            return false;
        }
    }
    true
}

fn write_raw_hex_u32(val: u32) -> bool {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut buf = [b'0', b'x', 0, 0, 0, 0, 0, 0, 0, 0];
    for i in 0..8 {
        let nibble = ((val >> ((7 - i) * 4)) & 0xF) as usize;
        buf[2 + i] = HEX[nibble];
    }
    write_raw_serial_bounded(&buf)
}

fn log_irq12_unmask_fault(fault: PostUnmaskIrq12Fault) {
    let flags = mask_for_aux_reclaim();
    let remasked = fault.remasked_lo & IOAPIC_REDIR_MASKED != 0;
    let _ = write_raw_serial_bounded(
        b"\r\n[BOOT] ERROR: IOAPIC GSI 12 unmask readback mismatch unmasked_lo=",
    ) && write_raw_hex_u32(fault.unmasked_lo)
        && write_raw_serial_bounded(b" remasked_lo=")
        && write_raw_hex_u32(fault.remasked_lo)
        && write_raw_serial_bounded(if remasked {
            b" remasked=true; serial fallback\r\n"
        } else {
            b" remasked=false; serial fallback\r\n"
        });
    restore_after_aux_reclaim(flags);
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
            options(nostack, preserves_flags)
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

#[cfg(feature = "unified-desktop")]
include!("../../../tests/robot-stability/work_events.rs");

#[cfg(feature = "unified-desktop")]
pub(crate) fn work_controller_check() -> Result<(), (&'static str, &'static str)> {
    let d = driver();
    if !d.ready {
        return Err(("keyboard", d.reason));
    }
    if !d.mouse_ready {
        return Err(("mouse", d.mouse_reason));
    }
    if d.post_unmask_fault.is_some() {
        return Err(("irq12", "post-unmask fault"));
    }
    Ok(())
}
