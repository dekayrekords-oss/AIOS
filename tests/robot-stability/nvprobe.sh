#!/usr/bin/env bash
# Build only the OS-independent Rust crates. No kernel modules, device access,
# upstream build scripts, runtime downloads of firmware, or host installation.
set -euo pipefail
nv="$GITHUB_WORKSPACE/nv-upstream"
out="$RUNNER_TEMP/nv-rust"
mkdir -m700 "$out"
test "$(git -C "$nv" rev-parse HEAD)" = 84225abe7d4097cf51fb43c7fbe33441f9d38603
test "$(git -C "$nv" rev-parse 'HEAD^{tree}')" = 5966a75832e35ae4c25e9541221b5aedd3338e6e
test "$(git -C "$nv" rev-parse HEAD:Cargo.toml)" = c61b10e079536fa9393ac139e17eff6e0b65cc71
test "$(git -C "$nv" rev-parse HEAD:LICENSE)" = 0a0beaae94cc36f5cd7aed954fa2c42fe8dbe3d6
test "$(git -C "$nv" rev-parse HEAD:NOTICE.txt)" = e799cc8533398484ddde5313415d4840e8732ee1
test "$(git -C "$nv" rev-parse HEAD:licenses)" = 326ec4e03878899f7e6d1cbbd17816670fc853ee
test "$(git -C "$nv" rev-parse HEAD:rust-toolchain.toml)" = b048586c7b0fb9c496bacbbacda18852ce09afcd
test "$(git -C "$nv" rev-parse HEAD:src/common/abi/src)" = 2efa0013f41a283e7db73367cc43ee11ff32f1f1
test "$(git -C "$nv" rev-parse HEAD:src/nvidia/src)" = 93693f08a737470c676357d7ed75ef6b2633a00f
git -C "$nv" diff --exit-code HEAD --
test -z "$(git -C "$nv" ls-files --others)"
git -C "$nv" log -1 --format='NVDRIVER v0.4.0 commit=%H tree=%T'
sha256sum "$nv/LICENSE" "$nv/NOTICE.txt"
rustup toolchain install 1.100.0 --no-self-update --profile minimal --target x86_64-unknown-uefi
rustc +1.100.0 -Vv
for target in x86_64-unknown-linux-gnu x86_64-unknown-uefi; do
    dest="$out/$target"
    mkdir -m700 "$dest"
    common=(+1.100.0 --target "$target" --edition=2024 -C panic=abort -C opt-level=2 -C embed-bitcode=yes --remap-path-prefix="$nv=/nvdriver" --crate-type=rlib)
    rustc "${common[@]}" --crate-name nv_rs_abi "$nv/src/common/abi/src/lib.rs" -o "$dest/libnv_rs_abi.rlib"
    rustc "${common[@]}" --crate-name nv_rs_core "$nv/src/nvidia/src/lib.rs" --extern nv_rs_abi="$dest/libnv_rs_abi.rlib" -o "$dest/libnv_rs_core.rlib"
    sha256sum "$dest"/*.rlib
    du -h "$dest"/*.rlib
done
cat >"$out/check.rs" <<'RUST'
use nv_rs_core::{inventory::{card_info, EmptyInventory}, profile};
fn main() {
    let index = profile::newest_first().next().unwrap();
    assert_eq!(profile::PROFILES[index].version, "621.73.03");
    assert!(profile::active().is_none());
    profile::select(Some(index));
    assert_eq!(profile::current().version, "621.73.03");
    profile::select(None);
    assert!(profile::active().is_none());
    let mut buf = [0xaa; 73];
    assert_eq!(card_info(&mut buf, &EmptyInventory), 0);
    assert_eq!(buf[..72], [0; 72]);
    assert_eq!(buf[72], 0xaa);
    println!("NVDRIVER_PROBE default_candidate={} profiles={} inventory=empty hardware=none",
             profile::PROFILES[index].version, profile::PROFILES.len());
}
RUST
host="$out/x86_64-unknown-linux-gnu"
rustc +1.100.0 --edition=2024 -C panic=abort -L dependency="$host" --extern nv_rs_core="$host/libnv_rs_core.rlib" "$out/check.rs" -o "$out/check"
"$out/check"
