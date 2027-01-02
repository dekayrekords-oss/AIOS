//! Keyboard and PS/2 mouse input for the console and desktop.
//!
//! The keyboard keeps its polling set-1 path. The mouse uses i8042 IRQ12, but
//! its handler only moves aux bytes into an SPSC ring; the BSP shell thread
//! parses packets and owns the unified bounded event queue. No handler
//! allocates, draws, logs, or calls the window manager.
//!
//! Serial COM1 stays the fallback when the keyboard is not ready. The output
//! mirror is fed from `kprintln` while the console lock is held and drained
//! from the shell.

mod fb;
mod fallback_notice;
mod i8042;
pub(crate) mod mirror;
mod telemetry;

/// Bring up the controller. On failure the shell keeps reading COM1 only.
pub fn init() {
    i8042::init();
}

/// Stop the framebuffer console, so its entry points no-op until `begin` runs
/// again.
///
/// The console is a private module (`fb`), and a screen another owner took over
/// must stop the console from painting over it — the shell's `selftest`
/// reconcile calls this when the battery's release was refused. The wrapper
/// keeps `fb`'s privacy intact while giving the crate one audited way in.
pub(crate) fn stop_console() {
    fb::stop();
}

pub(crate) fn on_mouse_irq() {
    i8042::on_mouse_irq();
}

#[cfg(feature = "unified-desktop")]
pub(crate) fn work_controller_check() -> Result<(), (&'static str, &'static str)> {
    i8042::work_controller_check()
}

#[cfg(feature = "unified-desktop")]
pub(crate) fn work_reset() {
    i8042::work_reset();
}

#[cfg(feature = "unified-desktop")]
pub(crate) fn work_acquire() -> bool {
    i8042::work_acquire()
}

#[cfg(feature = "unified-desktop")]
pub(crate) fn work_read(buf: &mut work_owner::Batch) -> Option<(usize, work_path::Drain)> {
    i8042::work_read(buf)
}

/// Host-shared decoder fixture, plus the controller probe, as guest markers.
///
/// Both open a `[TEST:BEGIN]` window before they report. The runner treats an
/// outcome with no window as a fatal orphan (`[TEST:PASS] kbd.self_check has no
/// [TEST:BEGIN] window`), because nothing bounded when it ran or whether it ran
/// at all; before the windows existed, a keyboard probe on a machine with no
/// i8042 turned an otherwise clean battery red. The two checks are real
/// pass/fail assertions, so they join the tally with a window like `smp` and
/// `apic` do rather than dropping out of it into an untallied `[KBD]` diagnostic.
pub fn guest_checks() {
    crate::kprintln!("[TEST:BEGIN] kbd.self_check");
    match aios_ps2kbd::self_check() {
        Ok(()) => crate::kprintln!("[TEST:PASS] kbd.self_check"),
        Err(reason) => {
            crate::kprintln!("[TEST:FAIL] kbd.self_check reason=\"{reason}\"");
        }
    }
    crate::kprintln!("[TEST:BEGIN] kbd.probe");
    let probe = i8042::probe();
    // Bit 6 is the i8042 translation bit. Set means guest-visible set 1.
    if probe.ready && probe.mode_out & 0x40 != 0 {
        crate::kprintln!(
            "[TEST:PASS] kbd.probe mode_in={:#04x} mode_out={:#04x}",
            probe.mode_in,
            probe.mode_out
        );
    } else {
        crate::kprintln!("[TEST:FAIL] kbd.probe reason=\"{}\"", probe.reason);
    }

    crate::kprintln!("[TEST:BEGIN] mouse.aux_probe");
    let (lo, _) = crate::arch::x86_64::ioapic::read_redirection(12);
    let route_ok = lo & 0xFF == crate::arch::x86_64::ioapic::PS2_MOUSE_VECTOR as u32
        && lo & (1 << 16) == 0
        && crate::arch::x86_64::smp::idt_gate_present(
            crate::arch::x86_64::ioapic::PS2_MOUSE_VECTOR,
        );
    let stats = i8042::mouse_stats();
    if probe.mouse_ready && probe.mouse_ack == 0xFA && route_ok {
        crate::kprintln!(
            "[TEST:PASS] mouse.aux_probe mode_out={:#04x} irq12=on vector={:#04x} ack={:#04x} irqs={} aux_drop={} resync_drop={} overflow_drop={}",
            probe.mode_out,
            crate::arch::x86_64::ioapic::PS2_MOUSE_VECTOR,
            probe.mouse_ack,
            stats.irqs,
            stats.byte_dropped,
            stats.resync_dropped,
            stats.overflow_dropped
        );
    } else {
        crate::kprintln!(
            "[TEST:FAIL] mouse.aux_probe reason=\"{}\" mode_out={:#04x} route_lo={:#010x} ack={:#04x}",
            probe.mouse_reason,
            probe.mode_out,
            lo,
            probe.mouse_ack
        );
    }
}

/// Discard keys that arrived during the suite, then show the framebuffer console.
///
/// The full-screen console starts only when nothing else owns the screen: the
/// desktop session's console is its terminal window, and a compositor an
/// earlier boot stage installed and could not release is still drawing there
/// — painting the fallback console over it would corrupt a live owner. Every
/// `fb::` entry point no-ops until `begin` runs, so the shell stays on serial
/// without a second console. The output mirror is armed either way — it is
/// what the terminal window drains.
pub fn arm_shell() {
    i8042::arm_shell();
    if crate::desktop::session::is_running() {
        crate::desktop::wm::cancel_input();
    }
    if !crate::desktop::session::is_running() && crate::desktop::session::fb_takeover_allowed() {
        fb::begin();
    }
    mirror::arm();
}

/// One byte for `shell::read_line`, or `None` when the keyboard has no
/// character, editing key, or Enter waiting. Never blocks.
///
/// The desktop session's focused window is asked first, because that is where
/// the window manager routes keys; the i8042 poll is the fallback, so a
/// desktop whose unified input queue has not landed yet is still typable.
/// Once that queue is the only key source, the fallback goes away with the
/// polling driver it belongs to.
pub fn poll_shell_byte() -> Option<u8> {
    // DESKTOP-2 (keyboard half): with the session up, every key event the
    // driver decodes goes to the window manager first, so the focused window's
    // queue gets it and `Alt+Tab` can cycle focus. The shell's bytes then come
    // from the window manager's terminal queue, which converts events with the
    // same `aios_ps2kbd::shell_byte` the driver uses, so a shell line is
    // unchanged. Without a session nothing changes: the driver's own path.
    //
    // With nothing focused the window manager would DROP every event
    // (`route_key` answers `Nowhere`), so the drain is skipped and the driver's
    // own byte path runs exactly as it did before: a desktop with no window to
    // type into must not swallow the shell's input.
    if crate::desktop::session::is_running() && crate::desktop::wm::focused().is_some() {
        i8042::drain_input_events(|input| {
            let event = match input {
                aios_ps2kbd::InputEvent::Key(event) => event,
                aios_ps2kbd::InputEvent::PointerMove { dx, dy } => {
                    // The WM keeps the consumed button level. Its pointer API
                    // takes that level with every relative motion report.
                    let buttons = crate::desktop::wm::pointer_state().buttons;
                    crate::desktop::wm::handle_pointer(dx, dy, buttons);
                    return;
                }
                aios_ps2kbd::InputEvent::Button { button, pressed } => {
                    let mut buttons = crate::desktop::wm::pointer_state().buttons;
                    if pressed {
                        buttons |= button.mask();
                    } else {
                        buttons &= !button.mask();
                    }
                    crate::desktop::wm::handle_pointer(0, 0, buttons);
                    return;
                }
            };
            // `Alt+Tab` belongs to the window manager: it cycles focus and is
            // never queued, and it must not reach the launcher, which would
            // read it as a plain Tab and open its menu on a focus switch.
            if crate::desktop::wm::is_focus_chord(&event) {
                crate::desktop::wm::handle_key(&event);
                return;
            }
            // Everything else: the launcher gets first look at the byte
            // WHICHEVER window has focus, so Tab opens the menu even when the
            // terminal is closed or the assistant has focus. A byte the
            // launcher consumes is not queued at all, so it can never read
            // back as an idle keyboard; a byte it passes is queued for the
            // focused window, and a key that makes no byte (a release, a
            // modifier) is queued as it was before.
            match aios_ps2kbd::shell_byte(event) {
                Some(byte) => {
                    if crate::desktop::session::route_key(byte).is_some() {
                        crate::desktop::wm::handle_key(&event);
                    }
                }
                None => {
                    crate::desktop::wm::handle_key(&event);
                }
            }
        });
        // The launcher has already seen every byte, so the shell reads the
        // terminal queue directly. `session::poll_key` keeps taking events
        // until one yields a byte or the queue is empty, so `None` here means
        // the keyboard really was empty and `read_line` may take a COM1 byte.
        let byte = crate::desktop::session::poll_key();
        if byte.is_some() {
            i8042::note_routed_byte();
        }
        return byte;
    }
    crate::desktop::launcher::drain_consumed(
        || crate::desktop::session::poll_key().or_else(i8042::poll_shell_byte),
        crate::desktop::session::route_key,
    )
}

/// Keyboard-sourced bytes included in the line just finished. Clears the counter.
pub fn take_line_kbd_bytes() -> u32 {
    i8042::take_line_kbd_bytes()
}

/// The shell's prompt, on the desktop's terminal window when the session is
/// up, on the framebuffer console otherwise.
pub fn fb_prompt() {
    if crate::desktop::session::is_running() {
        crate::desktop::session::prompt();
    } else {
        fb::prompt();
    }
}

/// One typed byte, on the desktop's terminal window or the console.
pub fn fb_insert(byte: u8) {
    if crate::desktop::session::is_running() {
        crate::desktop::session::insert(byte);
    } else {
        fb::insert(byte);
    }
}

/// One erased character, on the desktop's terminal window or the console.
pub fn fb_backspace() {
    if crate::desktop::session::is_running() {
        crate::desktop::session::backspace();
    } else {
        fb::backspace();
    }
}

/// One finished input line, on the desktop's terminal window or the console.
pub fn fb_newline() {
    if crate::desktop::session::is_running() {
        crate::desktop::session::newline();
    } else {
        fb::newline();
    }
}

/// Cumulative blit accounting: full redraws versus bounded transfers.
pub fn fb_presentation_stats() -> Option<crate::graphics::viewport::PresentationStats> {
    fb::presentation_stats()
}

/// Arm or disarm the per-presentation stage timestamps (rasterize, lock, copy).
pub fn fb_timing_enable(enable: bool) {
    fb::enable_timing(enable);
}

pub fn fb_timing_is_enabled() -> bool {
    fb::is_timing_enabled()
}

/// The most recent completed presentation's stage record, when armed.
pub fn fb_latest_timing() -> Option<fb::PresentationTimings> {
    fb::latest_timing()
}

pub fn telemetry_status() {
    telemetry::console_status();
}

pub fn telemetry_on() {
    telemetry::console_on();
}

pub fn telemetry_off() {
    telemetry::console_off();
}

pub fn telemetry_dump() {
    telemetry::console_dump();
}

pub fn telemetry_accepted(keyboard: bool) {
    telemetry::accepted(keyboard);
}

pub fn telemetry_submit() -> u32 {
    telemetry::submit()
}

pub fn telemetry_command_done(cmd_id: u32) {
    telemetry::command_done(cmd_id);
}

/// The shell kept a byte out of the line. No present follows.
pub fn telemetry_rejected() {
    telemetry::edit_done(aios_ps2kbd::FLAG_REJECTED);
}

/// Paint any mirrored command output that arrived while the shell was waiting.
///
/// With the desktop session up this is the session's whole service step: drain
/// the mirror into the terminal window, refresh the clock, recompose and blit.
pub fn fb_service() {
    crate::arch::x86_64::smp::report_latched_ap_halts();
    if crate::desktop::session::is_running() {
        crate::desktop::session::service();
    } else if mirror::pending() {
        fb::flush_output();
    }
}

/// Drain and paint everything a finished command produced.
pub fn fb_flush() {
    if crate::desktop::session::is_running() {
        crate::desktop::session::service();
    } else {
        fb::flush_output();
    }
}
