#![no_std]
#![no_main]

#[no_mangle]
pub extern "C" fn prog_main(_argc: isize, _argv: *const *const u8) -> isize {
    userlib::out("bad_kernel_read: reading from kernel address\n");
    let kernel_addr: *const u8 = 0xFFFF800000000000 as *const u8;
    let _ = unsafe { core::ptr::read_volatile(kernel_addr) };
    0
}
