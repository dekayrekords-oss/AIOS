#![no_std]
#![no_main]

//! Read-only destination for a syscall that writes to user memory.
//!
//! Sends an IPC message to its own port and receives it into a .rodata buffer.
//!
//! # What changed, and why the expectation changed with it
//!
//! `SYS_IPC_RECV` is supposed to reject a destination it could never write to
//! *before* parking on it, and it validated that destination with
//! `validate_user_range(.., UserAccess::Write)` — a call that accepted the
//! access kind and discarded it. Bounds and ownership passed (`.rodata` belongs
//! to the caller), the thread parked, and the fault only arrived later, in
//! `deliver_pending`, on another process's CPU, with the message already
//! consumed.
//!
//! The writability check is now real, so the expected outcome moved from
//! "the kernel kills us during delivery" to "the syscall returns -1 here" — a
//! deterministic error instead of an asynchronous death. Both are contained, and
//! the harness accepts exit 0 or -1; this program now aims at 0 and treats -1 as
//! a failure to refuse rather than as success.
//!
//! Two more things are checked, because refusing is only half of what has to be
//! true:
//!
//! * the rejected buffer is untouched — the kernel did not write what it refused;
//! * a *subsequent* receive into a writable buffer still delivers the same
//!   message, which proves the refusal was side-effect-free and not a partial
//!   consumption of somebody's message.

#[no_mangle]
#[link_section = ".rodata"]
static DEST: [u8; 32] = [0; 32];

use userlib::{ipc_create_port, ipc_recv, ipc_send, out, out_dec, out_hex};

#[no_mangle]
pub extern "C" fn prog_main(_argc: isize, _argv: *const *const u8) -> isize {
    out("syscall_ro_write: receiving into a read-only buffer\n");

    let port = match ipc_create_port() {
        Some(p) => p,
        None => {
            out("  INCONCLUSIVE: no ipc port\n");
            return 2;
        }
    };
    if ipc_send(port, b"payload").is_none() {
        out("  INCONCLUSIVE: ipc send failed\n");
        return 2;
    }

    let dest = unsafe { core::slice::from_raw_parts_mut(DEST.as_ptr() as *mut u8, 32) };
    match ipc_recv(port, dest) {
        Some(n) => {
            // The kernel wrote into a read-only page instead of refusing.
            out("syscall_ro_write: NOT CONTAINED, wrote ");
            out_hex(n as u64);
            out(" bytes\n");
            1
        }
        None => {
            out("  refused with an error, as intended\n");
            // Did it refuse *and* leave the buffer alone? A refusal that wrote
            // first would still return an error, and only the destination can
            // tell the two apart.
            for i in 0..DEST.len() {
                if DEST[i] != 0 {
                    out("syscall_ro_write: NOT CONTAINED, wrote to 0x+");
                    out_dec(i as u64);
                    out(" before refusing\n");
                    return 1;
                }
            }

            // And the refusal must not have consumed the message: the same
            // bytes have to arrive on a receive the kernel *can* honour.
            let mut good = [0u8; 32];
            match ipc_recv(port, &mut good) {
                Some(n) if n == 7 && &good[..7] == b"payload" => {
                    out("  subsequent valid recv delivered the message\n");
                    0
                }
                Some(n) => {
                    out("syscall_ro_write: valid recv delivered ");
                    out_dec(n as u64);
                    out(" unexpected bytes\n");
                    1
                }
                None => {
                    out("syscall_ro_write: refusal swallowed the message\n");
                    1
                }
            }
        }
    }
}
