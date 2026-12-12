//! Opt-in timestamps for the keyboard-to-console path.
//!
//! The feature `kbd-telemetry` compiles the recorder. It stays off until the
//! shell command `kbdtime on`. `note` does not allocate, log, or take the
//! framebuffer lock. The shell thread is the only caller: keyboard IRQ is
//! masked, so nothing records from a handler.
//!
//! The clock is `rdtsc`. One tick is the resolution. `tsc_hz` is the LAPIC
//! calibration; zero means the dump prints ticks and does not invent
//! nanoseconds. `this_cpu_id` is stored with every record. Qualification
//! boots one vCPU. A span whose records name two cpu ids is refused by
//! `collect_spans`, because those counters are not one clock. QEMU TCG does
//! not make a cross-vCPU TSC comparable.

#[cfg(feature = "kbd-telemetry")]
use core::cell::UnsafeCell;

#[cfg(feature = "kbd-telemetry")]
use aios_ps2kbd::{Record, Stage, TimingLog, FLAG_KEYBOARD, FLAG_SERIAL, TIMING_CAP};

#[cfg(feature = "kbd-telemetry")]
struct State {
    log: TimingLog,
    poll_id: u32,
    event_id: u32,
    cmd_id: u32,
}

#[cfg(feature = "kbd-telemetry")]
struct Slot(UnsafeCell<State>);

// Shell thread only, same rule as the console cell.
#[cfg(feature = "kbd-telemetry")]
unsafe impl Sync for Slot {}

#[cfg(feature = "kbd-telemetry")]
static STATE: Slot = Slot(UnsafeCell::new(State {
    log: TimingLog::new(),
    poll_id: 0,
    event_id: 0,
    cmd_id: 0,
}));

#[cfg(feature = "kbd-telemetry")]
fn state() -> &'static mut State {
    unsafe { &mut *STATE.0.get() }
}

#[cfg(feature = "kbd-telemetry")]
fn cpu_id() -> u32 {
    let cpu = crate::arch::x86_64::smp::this_cpu_id();
    if cpu == usize::MAX {
        u32::MAX
    } else {
        cpu as u32
    }
}

#[cfg(feature = "kbd-telemetry")]
fn stamp(stage: Stage, event_id: u32, cmd_id: u32, flags: u16) {
    let cpu = cpu_id();
    let tsc = crate::arch::x86_64::apic::rdtsc();
    let st = state();
    let _ = st.log.push(Record {
        seq: 0,
        poll_id: st.poll_id,
        event_id,
        cmd_id,
        tsc,
        cpu,
        stage,
        flags,
    });
}

/// Start of one `poll_shell_byte`. Controller reads in that poll share the id.
pub fn begin_poll() {
    #[cfg(feature = "kbd-telemetry")]
    {
        let st = state();
        if st.log.enabled() {
            st.poll_id = st.poll_id.saturating_add(1);
        }
    }
}

/// One byte has been read from port `0x60`. This is not a host `sendkey` ack.
pub fn controller_read() {
    #[cfg(feature = "kbd-telemetry")]
    {
        let st = state();
        if st.log.enabled() {
            let cmd = st.cmd_id;
            // event_id 0: this read is not yet an accepted event. Pair it
            // with the accept that shares poll_id, not with event_id.
            stamp(Stage::ControllerRead, 0, cmd, FLAG_KEYBOARD);
        }
    }
}

/// The shell accepted one byte. Keyboard and serial are different flags.
pub fn accepted(keyboard: bool) {
    #[cfg(not(feature = "kbd-telemetry"))]
    let _ = keyboard;
    #[cfg(feature = "kbd-telemetry")]
    {
        let st = state();
        if !st.log.enabled() {
            return;
        }
        st.event_id = st.event_id.saturating_add(1);
        let event = st.event_id;
        let cmd = st.cmd_id;
        let flags = if keyboard { FLAG_KEYBOARD } else { FLAG_SERIAL };
        stamp(Stage::Accepted, event, cmd, flags);
    }
}

/// `LineEdit` has returned. `flags` carries empty-damage or rejected.
pub fn edit_done(flags: u16) {
    #[cfg(not(feature = "kbd-telemetry"))]
    let _ = flags;
    #[cfg(feature = "kbd-telemetry")]
    {
        let st = state();
        if st.log.enabled() {
            let event = st.event_id;
            let cmd = st.cmd_id;
            stamp(Stage::EditDone, event, cmd, flags);
        }
    }
}

/// `present` has returned. Call this after the framebuffer lock is released.
pub fn present_done(flags: u16) {
    #[cfg(not(feature = "kbd-telemetry"))]
    let _ = flags;
    #[cfg(feature = "kbd-telemetry")]
    {
        let st = state();
        if st.log.enabled() {
            let event = st.event_id;
            let cmd = st.cmd_id;
            stamp(Stage::PresentDone, event, cmd, flags);
        }
    }
}

/// The line was submitted. Returns the command id stamped on the record.
pub fn submit() -> u32 {
    #[cfg(feature = "kbd-telemetry")]
    {
        let st = state();
        if !st.log.enabled() {
            return 0;
        }
        st.cmd_id = st.cmd_id.saturating_add(1);
        let cmd = st.cmd_id;
        let event = st.event_id;
        stamp(Stage::Submit, event, cmd, 0);
        return cmd;
    }
    #[cfg(not(feature = "kbd-telemetry"))]
    0
}

pub fn command_done(cmd_id: u32) {
    #[cfg(not(feature = "kbd-telemetry"))]
    let _ = cmd_id;
    #[cfg(feature = "kbd-telemetry")]
    {
        let st = state();
        // `kbdtime on` clears cmd_id. The arming command's id then no
        // longer matches, so that command does not leave a CommandDone in
        // the capture it just emptied.
        if st.log.enabled() && cmd_id != 0 && cmd_id == st.cmd_id {
            let event = st.event_id;
            stamp(Stage::CommandDone, event, cmd_id, 0);
        }
    }
}

pub fn console_status() {
    #[cfg(not(feature = "kbd-telemetry"))]
    {
        crate::kprintln!("[KBD] t feature=off");
    }
    #[cfg(feature = "kbd-telemetry")]
    {
        let st = state();
        crate::kprintln!(
            "[KBD] t feature=on enabled={} len={} dropped={} cap={} tsc_hz={} poll={} ev={} cmd={}",
            st.log.enabled() as u8,
            st.log.len(),
            st.log.dropped(),
            TIMING_CAP,
            crate::arch::x86_64::apic::tsc_hz(),
            st.poll_id,
            st.event_id,
            st.cmd_id
        );
    }
}

pub fn console_on() {
    #[cfg(not(feature = "kbd-telemetry"))]
    {
        crate::kprintln!("[KBD] t feature=off");
    }
    #[cfg(feature = "kbd-telemetry")]
    {
        let st = state();
        st.log.enable();
        st.poll_id = 0;
        st.event_id = 0;
        st.cmd_id = 0;
        crate::kprintln!(
            "[KBD] t on cap={} tsc_hz={}",
            TIMING_CAP,
            crate::arch::x86_64::apic::tsc_hz()
        );
    }
}

pub fn console_off() {
    #[cfg(feature = "kbd-telemetry")]
    {
        state().log.disable();
    }
    crate::kprintln!("[KBD] t off");
}

pub fn console_dump() {
    #[cfg(not(feature = "kbd-telemetry"))]
    {
        crate::kprintln!("[KBD] t feature=off");
    }
    #[cfg(feature = "kbd-telemetry")]
    {
        let st = state();
        crate::kprintln!(
            "[KBD] t clock tsc_hz={} enabled={} len={} dropped={} cap={}",
            crate::arch::x86_64::apic::tsc_hz(),
            st.log.enabled() as u8,
            st.log.len(),
            st.log.dropped(),
            TIMING_CAP
        );
        // Copy the header fields, then print records. `kprintln` may take
        // the console lock; the timing notes themselves do not.
        let len = st.log.len() as usize;
        let dropped = st.log.dropped();
        let mut i = 0;
        while i < len {
            let rec = st.log.records()[i];
            crate::kprintln!(
                "[KBD] t seq={} poll={} ev={} cmd={} stage={} tsc={} cpu={} flags={}",
                rec.seq,
                rec.poll_id,
                rec.event_id,
                rec.cmd_id,
                rec.stage.name(),
                rec.tsc,
                rec.cpu,
                rec.flags
            );
            i += 1;
            if st.log.dropped() != dropped {
                // A record landed during the dump. Stop rather than pair
                // across the shift. The drop count is already in the header.
                break;
            }
        }
    }
}
