#![no_std]
#![no_main]

#[no_mangle]
pub extern "C" fn prog_main(_argc: isize, _argv: *const *const u8) -> isize {
    userlib::out("privileged_instruction: executing HLT\n");
    unsafe {
        core::arch::asm!("hlt", options(nomem, nostack, preserves_flags));
    }
    0
}
