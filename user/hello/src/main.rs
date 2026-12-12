#![no_std]
#![no_main]

/// Classic smoke test: greet the serial console from user space.
#[no_mangle]
pub extern "C" fn prog_main(_argc: isize, _argv: *const *const u8) -> isize {
    userlib::out("hello, aios userland!\n");
    userlib::out("pid=");
    userlib::out_hex(userlib::getpid());
    userlib::out("\n");
    0
}
