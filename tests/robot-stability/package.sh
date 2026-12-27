#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1
test "$1" = "package" -o "$1" = "simulation"
test "$PWD" = "$GITHUB_WORKSPACE"
src=tests/robot-stability
echo "be736ac6a693f8ecf083cd360dbc5ba8d56b55a8cadf35d09c74db884a6c1ad5  $src/turns.sh" | sha256sum --check
echo "324a4b94231bc62e4805d67f26d56feb2e8b55c8986ec6cabb75d579051f830b  $src/inputs.sha256" | sha256sum --check
# Use exactly the verified compiler and program inventory steps from the
# prior branch. Stop before the other matrix arms and keep their workdir.
source <(sed -n '8,17p;20,57p' "$src/turns.sh")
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
set -C
mtype -i "$out/base.img" ::/EFI/BOOT/BOOTX64.EFI > "$out/from-fat.efi"
cmp "$efi" "$out/from-fat.efi"
echo "FAT_OK bytes=$(stat -c '%s' "$efi")"
sha256sum "$out/from-fat.efi" "$out/base.img"
check_inputs
printf '%s\n' "$work" > "$RUNNER_TEMP/location"
