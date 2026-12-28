#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1
test "$1" = "package" -o "$1" = "simulation"
test "$PWD" = "$GITHUB_WORKSPACE"
src=tests/robot-stability
echo "a30601ac60b02397cfd1709775ac61a57afcb2760d180e01aabdade21bf2b3a0  $src/turns.sh" | sha256sum --check
echo "c450a1c2625173a5980bb32f663dba8c2e36d2afaba78b9b2769d996b99439db  $src/inputs.sha256" | sha256sum --check
# Use exactly the verified compiler and program inventory steps from the
# prior branch. Stop before the other matrix arms and keep their workdir.
test -z "${AIOS_B146_SIM_PIT+x}"
export AIOS_B146_SIM_PIT=paired-40ms-v1
source <(sed -n '8,17p;20,57p' "$src/turns.sh")
unset AIOS_B146_SIM_PIT
echo "PIT_PROFILE paired-40ms-v1 simulation-only"
check_inputs
echo "9f740cc1a706311aca175f3613654aaf46af992e18467d6537750237e9dcf252  contact.rs" | sha256sum --check
rustc --edition=2021 --crate-type rlib --crate-name aios_text_render revision-f/source/desktop/text/src/lib.rs -o "$out/libaios_text_render.rlib"
for pass in checked optimized; do
    flags=(-C debuginfo=0 -C overflow-checks=on)
    if test "$pass" = optimized; then flags=(-O); fi
    rustc --edition=2021 --test "${flags[@]}" --extern aios_text_render="$out/libaios_text_render.rlib" contact.rs -o "$out/contact-$pass"
    "$out/contact-$pass" --test-threads=1 | tee "$out/$pass.log"
    grep -Eq 'test result: ok. ([7-9]|[1-9][0-9]+) passed; 0 failed; 0 ignored; 0 measured; 0 filtered out' "$out/$pass.log"
    for name in link_open_is_not_a_model_probe lost_contact_rejects_late_old_reply_then_recovers visible_and_compact_connection_damage transport_loss_does_not_produce_or_erase_a_reply legacy_panel_is_unchanged; do
        grep -Fqx "test $name ... ok" "$out/$pass.log"
    done
    echo "CONTACT_PANEL $pass verified"
done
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
# Include upstream provenance and all notices alongside the exact EFI payload.
nv="$GITHUB_WORKSPACE/nv-upstream"
printf '%s\n' 'NVDriver v0.4.0' 'https://github.com/nvdriver/nvdriver' \
    '84225abe7d4097cf51fb43c7fbe33441f9d38603' 'Default NVIDIA PCI provider, preferred ABI 621.73.03.' \
    'No GSP firmware or device ownership. Software framebuffer and CPU remain active.' \
    'https://github.com/dekayrekords-oss/AIOS' > "$out/DRIVER.TXT"
echo "8986184b82365e801d98e0cc94a4c665638219d9077bcc25d683272ca730da58  nvfat.rs" | sha256sum --check
deps="$CARGO_TARGET_DIR/release/deps"
libs=("$deps"/libfatfs-*.rlib)
test "${#libs[@]}" -eq 1
rustc --edition=2021 -Dwarnings -C panic=abort -L dependency="$deps" --extern fatfs="${libs[0]}" nvfat.rs -o "$out/add-notices"
export LC_ALL=C
files=("$out/DRIVER.TXT" "$nv/LICENSE" "$nv/NOTICE.txt" "$nv"/licenses/*.txt)
"$out/add-notices" "$out/base.img" "${files[@]}"
for file in "${files[@]}"; do
    name="$(basename "$file")"
    mtype -i "$out/base.img" "::/NVDRIVER/$name" | cmp "$file" -
done
# Check every byte after a second independent format and metadata write.
"$CARGO_TARGET_DIR/release/aios-mkdisk" "$out/recreated.img" "$efi"
"$out/add-notices" "$out/recreated.img" "${files[@]}"
cmp "$out/base.img" "$out/recreated.img"
echo "NV_FAT timestamps=fixed identical=true"
mdir -i "$out/base.img" ::/NVDRIVER
echo "NV_NOTICES readback=verified"
set -C
mtype -i "$out/base.img" ::/EFI/BOOT/BOOTX64.EFI > "$out/from-fat.efi"
cmp "$efi" "$out/from-fat.efi"
echo "FAT_OK bytes=$(stat -c '%s' "$efi")"
sha256sum "$out/from-fat.efi" "$out/base.img"
check_inputs
printf '%s\n' "$work" > "$RUNNER_TEMP/location"
