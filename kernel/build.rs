//! Kernel build script (Stage C). It sets the cfg that brings the thread
//! syscall entry, the pure adapter and the kernel glue into the kernel build.
//! Nothing calls them: syscall dispatch is unchanged.

fn main() {
    println!("cargo:rustc-check-cfg=cfg(thread_words)");
    println!("cargo:rustc-cfg=thread_words");
    println!("cargo:rerun-if-changed=build.rs");
    // Stage E6b: the guest battery's user program is embedded only when its
    // ELF is present. `AIOS_THREAD_SMOKE=1 scripts/build-user.sh` builds and
    // installs it; a tree without the blob (this commit carries none) builds
    // the kernel without it, and the battery's `thread.*` cases then SKIP.
    println!("cargo:rustc-check-cfg=cfg(thread_smoke_image)");
    println!("cargo:rerun-if-changed=embedded");
    let dir = std::env::var_os("CARGO_MANIFEST_DIR").map(std::path::PathBuf::from).unwrap_or_default();
    if dir.join("embedded/thread_smoke").is_file() {
        println!("cargo:rustc-cfg=thread_smoke_image");
    }
    // Native C/C++ apps (sdk/native): embedded only when both ELFs were
    // installed under embedded/native/ (a subdirectory, so the userspace
    // freshness gate, which lists only regular files there, never sees them).
    println!("cargo:rustc-check-cfg=cfg(meow_native_image)");
    if dir.join("embedded/native/meow_c").is_file() && dir.join("embedded/native/meow_cpp").is_file() {
        println!("cargo:rustc-cfg=meow_native_image");
    }
}
