#![no_std]
#![no_main]

/// Print each command-line argument on its own line, then 0. Exercises the
/// loader's argv/string table and the `write` syscall.
#[no_mangle]
pub extern "C" fn prog_main(argc: isize, argv: *const *const u8) -> isize {
    for i in 0..argc.max(0) {
        let p = unsafe { *argv.add(i as usize) };
        let mut len = 0usize;
        loop {
            if unsafe { *p.add(len) } == 0 {
                break;
            }
            len += 1;
        }
        let s = unsafe { core::slice::from_raw_parts(p, len) };
        userlib::out("[");
        userlib::out_dec(i as u64);
        userlib::out("] ");
        let _ = userlib::write(userlib::STDOUT_FD, s);
        userlib::out("\n");
    }
    0
}
