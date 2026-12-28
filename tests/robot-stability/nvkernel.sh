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

work="$1"
echo "9992cffcdcb0378f0ba29a97fc70874227119ee96dcda8d917dbfb3ee4f6a2e4  $work/nvdriver.rs" | sha256sum --check
echo "fad886696338cba8cbc86ac7a21f66e99cda61363a9ec28e9e779166e835a266  $work/nvcheck.rs" | sha256sum --check
host="$out/x86_64-unknown-linux-gnu"
uefi="$out/x86_64-unknown-uefi"
rustc +1.100.0 --edition=2024 -Dwarnings -C panic=abort -O -L dependency="$host" \
    --crate-type rlib --crate-name aios_nvdriver --extern nv_rs_core="$host/libnv_rs_core.rlib" \
    "$work/nvdriver.rs" -o "$host/libaios_nvdriver.rlib"
rustc +1.100.0 --edition=2024 -Dwarnings -C panic=abort -O -L dependency="$host" \
    --extern aios_nvdriver="$host/libaios_nvdriver.rlib" --extern nv_rs_core="$host/libnv_rs_core.rlib" \
    "$work/nvcheck.rs" -o "$out/check"
"$out/check"
rustc +1.100.0 --edition=2024 -Dwarnings -C panic=abort -C opt-level=2 \
    --target x86_64-unknown-uefi --crate-name aios_nvdriver --crate-type rlib \
    -L dependency="$uefi" --extern nv_rs_core="$uefi/libnv_rs_core.rlib" \
    --remap-path-prefix="$work=/aios" "$work/nvdriver.rs" -o "$uefi/libaios_nvdriver.rlib"
# Mandatory for this image. An unavailable upstream crate is a build failure.
cargo +1.100.0 rustc --locked --offline --release --target x86_64-unknown-uefi \
    -p aios-kernel --bin aios-kernel -- --cfg aios_nvdriver --check-cfg='cfg(aios_nvdriver)' \
    -L dependency="$uefi" --extern aios_nvdriver="$uefi/libaios_nvdriver.rlib" \
    --remap-path-prefix="$work=/aios"
efi="$CARGO_TARGET_DIR/x86_64-unknown-uefi/release/aios-kernel.efi"
for marker in "NVDriver v0.4.0" "84225abe7d4097cf51fb43c7fbe33441f9d38603" "621.73.03" "NVIDIA GeForce RTX 3050 Laptop GPU"; do
    LC_ALL=C grep -aFq "$marker" "$efi"
done
echo "NV_LINKED version=0.4.0 default=yes scope=pci-discovery hardware=false"
