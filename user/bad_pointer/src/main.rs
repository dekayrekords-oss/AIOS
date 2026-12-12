#![no_std]
#![no_main]

/// Whether argv[1] is exactly "df". The probe sets DF only after its initial
/// syscall has returned, so the fault is delivered through `exception_common`
/// rather than through `syscall_entry` (which already clears DF).
fn df_requested(argc: isize, argv: *const *const u8) -> bool {
    if argc < 2 || argv.is_null() {
        return false;
    }
    // SAFETY: the kernel builds a NUL-terminated argv array in this process.
    let arg = unsafe { *argv.offset(1) };
    if arg.is_null() {
        return false;
    }
    // SAFETY: `arg` is the kernel-provided NUL-terminated argv string.
    unsafe { *arg == b'd' && *arg.add(1) == b'f' && *arg.add(2) == 0 }
}

#[no_mangle]
pub extern "C" fn prog_main(argc: isize, argv: *const *const u8) -> isize {
    let df = df_requested(argc, argv);
    if df {
        userlib::out("bad_pointer: faulting with DF=1\n");
    } else {
        userlib::out("bad_pointer: about to dereference NULL\n");
    }
    let null_ptr: *const u8 = 0 as *const u8;
    unsafe {
        if df {
            // No `nomem`: this is also a compiler barrier for the volatile
            // faulting load that follows.
            core::arch::asm!("std", options(nostack));
        }
        let _ = core::ptr::read_volatile(null_ptr);
        // The intended load never returns. Keep the fallback safe if NULL is
        // ever mapped so a surviving probe cannot leak DF into its epilogue.
        core::arch::asm!("cld", options(nostack));
    }
    0
}
