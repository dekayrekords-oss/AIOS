#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1
test "$1" = "package" -o "$1" = "simulation"
test "$PWD" = "$GITHUB_WORKSPACE"
src=tests/robot-stability
echo "6b1f237fcc7424a3fb9c09b54966a823b670f2ff7d050420e1c9adb891989582  $src/turns.sh" | sha256sum --check
echo "efc7fc0efe77a869d07d6159dd5bb604107eb6d7b9b41fe17b306849e4fb69e1  $src/inputs.sha256" | sha256sum --check
# Use exactly the verified compiler and program inventory steps from the
# prior branch. Stop before the other matrix arms and keep their workdir.
test -z "${AIOS_B146_SIM_PIT+x}"
export AIOS_B146_SIM_PIT=paced-40ms-v2
test -z "${MEOW_OS_M1_LAB_PROFILE+x}"
if [[ "$1" = package ]]; then
    export MEOW_OS_M1_LAB_PROFILE=uninterrupted-1800-v1
else
    export MEOW_OS_M1_LAB_PROFILE=uninterrupted-60-v1
fi
source <(sed -n '8,17p;20,57p' "$src/turns.sh")
unset AIOS_B146_SIM_PIT MEOW_OS_M1_LAB_PROFILE
if [[ "$1" = package ]]; then
    echo "M1_BUILD profile=uninterrupted-1800-v1 windows=1800000 replies=45000"
else
    echo "M1_BUILD profile=uninterrupted-60-v1 windows=60000 replies=1500"
fi
# Check the exact ELF just rebuilt and verified in the kernel inventory.
# Charge *all* file growth relative to the scalar build against the weight
# budget too, so a second full bank cannot pass a struct-only size check.
python3 -I -B - "$source_dir/kernel/embedded/m1_ai_worker" "$source_dir/sdk/m1_infer/weights.bin" "$out/inventory.log" <<'PY'
import hashlib, sys
from pathlib import Path
worker, weights, inventory = (Path(x).read_bytes() for x in sys.argv[1:])
if len(weights) != 266240 or hashlib.sha256(weights).hexdigest() != '98fd0c3348b84151601e04b9302858ded74301ee9ff3b76a359c8d7333bd6041':
    raise SystemExit('wrong M1 weights')
if not worker.startswith(b'\x7fELF') or worker.count(weights) != 1:
    raise SystemExit('expected exactly one full M1 weight bank')
if inventory.splitlines().count(f'EMBED_PRESENT m1_ai_worker {len(worker)}'.encode()) != 1:
    raise SystemExit('M1 worker and embedded inventory disagree')
growth = len(worker) - 362384
tables = 28792
budget_used = len(weights) + max(growth, tables)
if not (0 < growth < 188416) or budget_used > 512 * 1024:
    raise SystemExit(f'M1 budget mismatch growth={growth} budget_used={budget_used}')
print(f'MODEL_FOOTPRINT worker={len(worker)} copies=1 model={len(weights)} tables={tables} budget_used={budget_used}')
PY
echo "PIT_PROFILE paced-40ms-v2 simulation-only"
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
