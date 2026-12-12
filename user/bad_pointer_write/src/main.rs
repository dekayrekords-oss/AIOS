#![no_std]
#![no_main]

#[no_mangle]
pub extern "C" fn prog_main(_argc: isize, _argv: *const *const u8) -> isize {
    userlib::out("bad_pointer_write: writing to NULL\n");
    let null_ptr: *mut u8 = 0 as *mut u8;
    unsafe {
        core::ptr::write_volatile(null_ptr, 0x42);
    }
    0
}
