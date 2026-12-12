#![allow(
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    dead_code,
    unused_imports
)]
include!(concat!(env!("OUT_DIR"), "/util_bindings.rs"));

// Bindgen 0.71.1 (which Mesa pins) emits a rustified enum for pipe_format with
// a bitflags-style newtype and TryFrom<u32>; 0.72 dropped that generator.
// Mesa's compiler/rust/nir.rs does `get_const_index(NIR_INTRINSIC_FORMAT)
// .try_into()` on a u32, so restore the one trait it relies on. The enum is
// repr(u32) and every alias/alias-group lives below PIPE_FORMAT_COUNT, so an
// in-range cast is exact; out-of-range ids are reported as Err, same as the
// generated TryFrom would.
impl std::convert::TryFrom<u32> for pipe_format {
    type Error = ();
    fn try_from(v: u32) -> Result<Self, Self::Error> {
        if v < PIPE_FORMAT_COUNT {
            Ok(unsafe { std::mem::transmute::<u32, pipe_format>(v) })
        } else {
            Err(())
        }
    }
}