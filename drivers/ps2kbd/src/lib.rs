//! PS/2 keyboard decode for the AIOS console.
//!
//! Four layers, and they do not call each other on purpose:
//!
//! 1. [`classify`] — one i8042 data byte plus the status register that was
//!    read with it. Controller replies and mouse bytes stop here.
//! 2. [`decode`] — set-1 scan codes into [`KeyEvent`]s. No characters.
//! 3. [`translate`] — US QWERTY ASCII for a key and its modifiers.
//! 4. [`shell_byte`] — the single byte the boot shell's line editor consumes.
//!    That is the console interface. One Enter press is one `0x0A`.
//!
//! The crate does not touch ports, allocate, or know about a framebuffer.
//! The kernel driver in `kernel/src/input` owns the polling i8042 and the
//! queue that carries [`KeyEvent`]s to the shell.
//!
//! # What QEMU actually presents
//!
//! Confirmed against QEMU 10.0.12 `hw/input/pckbd.c` (the `i8042` ISA device
//! on `-machine pc`, ports `0x60`/`0x64`, keyboard IRQ 1, mouse IRQ 12):
//!
//! * Reset mode is keyboard-IRQ and mouse-IRQ enabled, **translation off**.
//! * Translation (command byte bit 6) is what turns the keyboard's set-2
//!   codes into the set-1 bytes this decoder accepts.
//! * Reading port `0x60` while the output buffer is empty returns the previous
//!   byte. The driver must test status bit 0 first.
//! * Status bit 5 marks a mouse byte. It is not a scan code.
//!
//! Firmware may already have set bit 6. The driver reads the command byte,
//! sets bit 6 if needed, and reads it back. If the bit will not stay set, the
//! keyboard source is failed and the shell keeps using COM1. This crate is
//! not fed in that case.
//!
//! # Queue
//!
//! [`EventQueue`] holds 32 events. On overflow it drops the oldest event that
//! is not a key release, counts the drop, and does not block. A queue that is
//! entirely releases drops the oldest release. No heap.
//!
//! [`edit`] records the cells of the line the shell stored. It does not read
//! ports. QEMU's 16-byte device queue is outside this crate: `ps2_queue`
//! drops a new byte when that queue is full, and a break dropped there never
//! becomes a [`KeyEvent`].

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

mod check;
mod classify;
mod decode;
mod edit;
mod events;
mod key;
mod mouse;
mod owner;
mod queue;
mod timing;
mod translate;

pub use check::{random_recover, self_check};
pub use classify::{
    scan_byte, Class, Classifier, STATUS_AUX, STATUS_ERROR_MASK, STATUS_IBF, STATUS_OBF,
    STATUS_PARITY, STATUS_TIMEOUT,
};
pub use decode::Decoder;
pub use edit::{Damage, LineEdit, MARK_CAP};
pub use events::{
    ButtonLatch, InputAudit, InputConsumer, InputEvent, InputQueue, SequencedInput,
    INPUT_QUEUE_CAPACITY,
};
pub use key::{Action, Key, KeyEvent, Modifiers};
pub use mouse::{
    aux_enabled_mode, aux_enabled_mode_verified, bring_up_i8042, classify_irq12_override_policy,
    kbd_only_mode, kbd_only_mode_verified, unmask_irq12_route, verify_masked_irq12_destination,
    verify_masked_irq12_route, I8042InitReport, Irq12RouteState, MaskedIrq12Outcome, MouseButton,
    MouseDecoder, MousePacket, PostUnmaskIrq12Fault, UnmaskIrq12Outcome, CMD_DISABLE_KBD,
    CMD_DISABLE_MOUSE, CMD_ENABLE_KBD, CMD_ENABLE_MOUSE, CMD_IFACE_TEST, CMD_READ_MODE,
    CMD_WRITE_AUX, CMD_WRITE_MODE, IOAPIC_REDIR_MASKED, IOAPIC_REDIR_MODE_MASK,
    IRQ12_OVERRIDE_CONFLICT, KBD_ENABLE_SCAN, MODE_DISABLE_KBD, MODE_DISABLE_MOUSE, MODE_KBD_INT,
    MODE_MOUSE_INT, MODE_NO_KEYLOCK, MODE_SYS, MODE_TRANSLATE, MOUSE_DISABLE_SCAN,
    MOUSE_ENABLE_SCAN, PS2_ACK,
};
pub use owner::{aux_port_held, scan_controller, take_aux_irq};
pub use queue::{EventQueue, QUEUE_CAPACITY};
pub use timing::{
    collect_spans, next_span, Record, SpanError, SpanStep, Stage, TimingLog, FLAG_EMPTY_DAMAGE,
    FLAG_KEYBOARD, FLAG_REJECTED, FLAG_SERIAL, TIMING_CAP,
};
pub use translate::{shell_byte, translate};

const _: () = assert!((Key::Unknown as u8 as usize) < 128);
