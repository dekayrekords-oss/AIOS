#![no_std]
#![no_main]

#[no_mangle]
pub extern "C" fn prog_main(_argc: isize, _argv: *const *const u8) -> isize {
    userlib::out("nx_execution: executing from data page\n");
    let buf: [u8; 16] = [
        0x55, 0x48, 0x89, 0xe5, 0x48, 0x83, 0xec, 0x08, 0x48, 0x83, 0xc0, 0x2a, 0x5d, 0xc3, 0x90,
        0x90,
    ];
    let addr = &buf as *const [u8; 16] as *const u8;
    unsafe {
        let _ret: u64;
        core::arch::asm!(
            "call {addr}",
            addr = in(reg) addr,
            out("rax") _ret,
        );
    }
    0
}
