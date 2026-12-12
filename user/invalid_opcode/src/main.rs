#![no_std]
#![no_main]

#[no_mangle]
pub extern "C" fn prog_main(_argc: isize, _argv: *const *const u8) -> isize {
    userlib::out("invalid_opcode: triggering #UD\n");
    unsafe {
        core::arch::asm!(".byte 0x0F, 0x0F, 0x0F", options(nostack, nomem));
    }
    0
}
