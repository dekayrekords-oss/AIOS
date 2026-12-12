#![no_std]
#![no_main]

#[no_mangle]
#[link_section = ".text.ro_text_write_marker"]
static MARKER: u8 = 0;

#[no_mangle]
pub extern "C" fn prog_main(_argc: isize, _argv: *const *const u8) -> isize {
    userlib::out("ro_text_write: writing to code segment\n");
    let code_addr: *mut u8 = prog_main as *const () as *mut u8;
    unsafe {
        core::ptr::write_volatile(code_addr.add(0x10), 0x42);
    }
    0
}
