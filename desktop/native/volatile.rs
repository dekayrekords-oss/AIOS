// Match the established volatile session profile of the shared service
// sources. Keep this local to these two crates, away from global RUSTFLAGS.
fn main() {
    println!("cargo:rerun-if-changed=../volatile.rs");
    println!("cargo:rustc-cfg=volatile_turn");
    if env!("CARGO_PKG_NAME") == "vault" {
        println!("cargo:rustc-cfg=work_profile");
    }
}
