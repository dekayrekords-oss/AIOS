#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1
test "$1" = "package" -o "$1" = "simulation"
test "$PWD" = "$GITHUB_WORKSPACE"
src=tests/robot-stability
echo "eca5e00a94014c921a8dcc603a81674752470e50cfa76bc7203ac0d9063630e6  $src/turns.sh" | sha256sum --check
echo "6be29ec32dca481cfce3551430bbca5b9523a34cfbc5bac1946f76c3568cf493  $src/inputs.sha256" | sha256sum --check
# Use exactly the verified compiler and program inventory steps from the
# prior branch. Stop before the other matrix arms and keep their workdir.
source <(sed -n '8,17p;20,57p' "$src/turns.sh")
check_inputs
efi="$CARGO_TARGET_DIR/x86_64-unknown-uefi/release/aios-kernel.efi"
test -s "$efi" && test -f "$out/inventory.log"
test "$(stat -c '%a' "$work")" = 700
test ! -e "$out/base.img"
(
    cd "$source_dir"
    cargo fetch --locked --target x86_64-unknown-linux-gnu
    cargo build --locked --offline --release -p aios-mkdisk
)
"$CARGO_TARGET_DIR/release/aios-mkdisk" "$out/base.img" "$efi"
test "$(stat -c '%s %a' "$out/base.img")" = "50331648 600"
set -C
mtype -i "$out/base.img" ::/EFI/BOOT/BOOTX64.EFI > "$out/from-fat.efi"
cmp "$efi" "$out/from-fat.efi"
echo "FAT_OK bytes=$(stat -c '%s' "$efi")"
sha256sum "$out/from-fat.efi" "$out/base.img"
check_inputs
printf '%s\n' "$work" > "$RUNNER_TEMP/location"
