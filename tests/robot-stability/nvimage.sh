#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = package
cd "$GITHUB_WORKSPACE"
echo "c7d5fc5372684aab0574c2a8997d0665ab8c177161331b547749d231eecd62d7  tests/robot-stability/runner.py" | sha256sum --check
python3 -I -B tests/robot-stability/runner.py package
shopt -s nullglob
directories=("$RUNNER_TEMP"/virtual-*/aios-host.*/output)
test "${#directories[@]}" = 1
test -d "${directories[0]}" && test ! -L "${directories[0]}"
cd "${directories[0]}"
test -f base.img && test ! -L base.img && test "$(stat -c %s base.img)" = 50331648
test -f from-fat.efi && test ! -L from-fat.efi
cmp from-fat.efi cargo/x86_64-unknown-uefi/release/aios-kernel.efi
echo "f5768abfee177a25b6105c11fcbcff588a3a1dd508a1db4ab701d18c78f0b61d  base.img" | sha256sum --check
echo "dd211dbc9bcaad628d266bb508b3a90501f08cd10595618561cc1951ef3bf9c5  from-fat.efi" | sha256sum --check
echo "dd211dbc9bcaad628d266bb508b3a90501f08cd10595618561cc1951ef3bf9c5  cargo/x86_64-unknown-uefi/release/aios-kernel.efi" | sha256sum --check
