//! One owner for the i8042 output byte while the mouse IRQ is live.
//!
//! The controller output buffer holds one byte. IRQ12 is the aux producer
//! when it keeps up. The keyboard poll is the producer when that byte is
//! still sitting there on a later poll. Those two CPUs are not the same:
//! the I/O APIC sends IRQ12 to physical APIC ID 0, and the polling CPU is
//! whichever CPU runs the shell. A local interrupt mask on the shell stops
//! the handler only when the shell is that destination.
//!
//! [`scan_controller`] and [`take_aux_irq`] both claim the owner before they
//! consume an aux byte and publish it. [`aux_port_held`] reports that claim.
//! The caller masks interrupts around the shell claim so the destination CPU
//! cannot enter the handler and wait on an owner this CPU already holds.

use core::sync::atomic::{AtomicBool, Ordering};

use crate::classify::{
    scan_byte, Class, Classifier, STATUS_AUX, STATUS_ERROR_MASK, STATUS_OBF,
};
use crate::decode::Decoder;
use crate::events::{InputEvent, InputQueue};

/// An aux byte is left for IRQ12 for one poll before the shell may read it.
const AUX_HOLD_POLLS: u32 = 1;

static OWNER: AtomicBool = AtomicBool::new(false);

struct Owner;

impl Drop for Owner {
    fn drop(&mut self) {
        OWNER.store(false, Ordering::Release);
    }
}

fn claim() -> Owner {
    while OWNER
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }
    Owner
}

struct RestoreIrqs<U: FnOnce(u64)> {
    flags: u64,
    restore: Option<U>,
}

impl<U: FnOnce(u64)> Drop for RestoreIrqs<U> {
    fn drop(&mut self) {
        if let Some(restore) = self.restore.take() {
            restore(self.flags);
        }
    }
}

/// Execute one port transaction while holding [`OWNER`] with local interrupts
/// masked on the calling CPU (`mask` runs before [`claim`], and `restore` runs
/// only after [`OWNER`] is released).
pub(crate) fn with_port_owner<T>(
    mask: impl FnOnce() -> u64,
    restore: impl FnOnce(u64),
    f: impl FnOnce() -> T,
) -> T {
    let _restore = RestoreIrqs {
        flags: mask(),
        restore: Some(restore),
    };
    let _owner = claim();
    f()
}

/// `true` while bring-up, the shell reclaim, or the mouse IRQ holds the port.
pub fn aux_port_held() -> bool {
    OWNER.load(Ordering::Acquire)
}

enum Sample {
    Idle,
    Read,
    LeaveForIrq,
    TakeAux,
}

fn aux_pending(status: u8) -> bool {
    status != 0xFF && status & STATUS_OBF != 0 && status & STATUS_AUX != 0
}

fn sample(status: u8, mouse_ready: bool, held: u32) -> (Sample, u32) {
    if status == 0xFF || status & STATUS_OBF == 0 {
        return (Sample::Idle, 0);
    }
    if mouse_ready && aux_pending(status) {
        let next = held.saturating_add(1);
        if next > AUX_HOLD_POLLS {
            return (Sample::TakeAux, 0);
        }
        return (Sample::LeaveForIrq, next);
    }
    (Sample::Read, 0)
}

/// Read one aux byte if it is still the output byte. The handler is already
/// running with interrupts cleared on its CPU.
pub fn take_aux_irq(
    mut read_status: impl FnMut() -> u8,
    mut read_data: impl FnMut() -> u8,
    mut push_aux: impl FnMut(u8),
    mut on_aux_error: impl FnMut(),
) -> bool {
    let _owner = claim();
    let status = read_status();
    if !aux_pending(status) {
        return false;
    }
    let data = read_data();
    if status & STATUS_ERROR_MASK != 0 {
        on_aux_error();
    } else {
        push_aux(data);
    }
    true
}

/// Pull keyboard bytes, and at most one stuck aux byte, for one shell poll.
///
/// `mask` runs before the aux claim and `unmask` runs after the owner is
/// released. A keyboard byte is read without that claim: IRQ12 does not
/// consume a byte whose status has the aux bit clear.
pub fn scan_controller(
    budget: u32,
    mouse_ready: bool,
    held: &mut u32,
    class: &mut Classifier,
    dec: &mut Decoder,
    queue: &mut InputQueue,
    mut read_status: impl FnMut() -> u8,
    mut read_data: impl FnMut() -> u8,
    mut note_read: impl FnMut(),
    mut push_aux: impl FnMut(u8),
    mut on_aux_error: impl FnMut(),
    mut mask: impl FnMut() -> u64,
    mut unmask: impl FnMut(u64),
) {
    for _ in 0..budget {
        let status = read_status();
        let (step, next) = sample(status, mouse_ready, *held);
        *held = next;
        match step {
            Sample::Idle | Sample::LeaveForIrq => break,
            Sample::TakeAux => {
                let flags = mask();
                let owner = claim();
                let recheck = read_status();
                if aux_pending(recheck) {
                    let data = read_data();
                    if recheck & STATUS_ERROR_MASK != 0 {
                        on_aux_error();
                    } else {
                        push_aux(data);
                    }
                }
                drop(owner);
                unmask(flags);
            }
            Sample::Read => {
                let data = read_data();
                note_read();
                match class.classify(status, data) {
                    Class::Aux(_) => {}
                    Class::StatusError { .. } | Class::Protocol(_) => {
                        dec.resync();
                    }
                    other => {
                        if let Some(byte) = scan_byte(other) {
                            if let Some(event) = dec.push(byte) {
                                queue.push(InputEvent::Key(event));
                            }
                        }
                    }
                }
            }
        }
    }
}
