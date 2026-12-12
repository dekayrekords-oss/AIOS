#![no_std]
#![no_main]

#[no_mangle]
pub extern "C" fn prog_main(_argc: isize, _argv: *const *const u8) -> isize {
    // Issue a syscall with an invalid/unknown number.
    // The kernel should deny with -1, not crash.
    let r = userlib::syscall(9999, 0, 0, 0);
    userlib::out("bad_syscall: got ");
    userlib::out_dec(r as u64);
    userlib::out("\n");
    0
}
