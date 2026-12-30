//! Kernel build script (Stage C). It sets the cfg that brings the thread
//! syscall entry, the pure adapter and the kernel glue into the kernel build.
//! Nothing calls them: syscall dispatch is unchanged.

fn main() {
    println!("cargo:rustc-check-cfg=cfg(thread_words)");
    println!("cargo:rustc-cfg=thread_words");
    println!("cargo:rerun-if-changed=build.rs");
}
