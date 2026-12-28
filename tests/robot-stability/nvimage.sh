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
echo "c68d5d46d10abd2613c85af0dad9d390b4b6caf1c48041c037209b8aa14ae6f7  base.img" | sha256sum --check
echo "4a6371a2f03a5c23cca58f7c7d716468910786aa399307950481bd985b6762c4  from-fat.efi" | sha256sum --check
echo "4a6371a2f03a5c23cca58f7c7d716468910786aa399307950481bd985b6762c4  cargo/x86_64-unknown-uefi/release/aios-kernel.efi" | sha256sum --check
