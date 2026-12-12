#![no_std]
#![no_main]

#[no_mangle]
pub extern "C" fn prog_main(_argc: isize, _argv: *const *const u8) -> isize {
    userlib::out("divide_by_zero: triggering #DE\n");
    unsafe {
        core::arch::asm!(
            "xor rax, rax
                         div rax",
            options(nostack)
        );
    }
    0
}
