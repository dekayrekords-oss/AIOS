#![no_std]
#![no_main]

/// Prove the capability gate: request an op no user process is granted
/// (`SYS_TESTSEC`). The kernel MUST answer an error (»-1»); a correct
/// process prints the expected result and exits 0, a broken one exits 9.
#[no_mangle]
pub extern "C" fn prog_main(_argc: isize, _argv: *const *const u8) -> isize {
    let r = userlib::test_security_denial();
    userlib::out("badcap: gate answered ");
    userlib::out_dec(r as u64);
    userlib::out("\n");
    if r == -1 {
        userlib::out("badcap: capability gate enforced\n");
        0
    } else {
        userlib::out("badcap: capability gate NOT enforced\n");
        9
    }
}
