#![no_std]
#![no_main]

#[no_mangle]
pub extern "C" fn prog_main(_argc: isize, _argv: *const *const u8) -> isize {
    userlib::out("noncanonical_pointer: accessing noncanonical address\n");
    let noncanonical: *const u8 = 0x8000_0000_0000_0000 as *const u8;
    unsafe {
        let _byte = core::ptr::read_volatile(noncanonical);
    }
    0
}
