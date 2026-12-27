// Shared build.rs for user binaries: point the linker at the user image
// linker script and allow the one intentionally-unresolved runtime symbol.
// The `-T` absolute path is needed because rust-lld runs from a different cwd
// than the package directory.
fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    println!("cargo:rerun-if-changed={}/../shared/user.ld", dir);
    println!("cargo:rerun-if-changed={}/../build-bin.rs", dir);
    println!("cargo:rustc-link-arg=-T{}/../shared/user.ld", dir);
    // `--unresolved-symbols=ignore-all` lets the link succeed while `aios_syscall`
    // stays UNDEFINED; `--emit-relocs` keeps the corresponding RELA records in
    // the output so the kernel ELF loader can patch each call site to point at
    // its in-kernel export (ABI v1, direct-call).
    println!("cargo:rustc-link-arg=--unresolved-symbols=ignore-all");
    println!("cargo:rustc-link-arg=--emit-relocs");
    println!("cargo:rustc-cfg=user_binary");
}