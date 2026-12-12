// The real entry point is main() in main.c (NAK's C-ABI driver). This shim
// exists so cargo performs the final link with rust's own toolchain config.
#![no_main]

extern crate nak;

// This bin has no Rust items, so without a reference rustc elides the whole nak
// rlib from the link line and NAK's #[unsafe(no_mangle)] extern "C" entry
// points never reach the binary. Referencing one entry point pulls the archive
// in (nak_compiler_create is pub(crate)-nested, so declare it here as C).
unsafe extern "C" {
    fn nak_compiler_create(dev: *const core::ffi::c_void) -> *mut core::ffi::c_void;
}

#[used]
static KEEP_NAK: unsafe extern "C" fn(*const core::ffi::c_void) -> *mut core::ffi::c_void =
    nak_compiler_create;