#![no_std]
#![no_main]

#[no_mangle]
pub extern "C" fn prog_main(_argc: isize, _argv: *const *const u8) -> isize {
    userlib::out("bad_kernel_write: writing to kernel address\n");
    let kernel_addr: *mut u8 = 0xFFFF800000000000 as *mut u8;
    unsafe { core::ptr::write_volatile(kernel_addr, 0x42) };
    0
}
