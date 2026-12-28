#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = package
cd "$GITHUB_WORKSPACE"
echo "f81fab91b2da1a2a964ad2aec08536d91a09152a82bd652937ec64db2a9d68b5  tests/robot-stability/runner.py" | sha256sum --check
python3 -I -B tests/robot-stability/runner.py package
shopt -s nullglob
directories=("$RUNNER_TEMP"/virtual-*/aios-host.*/output)
test "${#directories[@]}" = 1
test -d "${directories[0]}" && test ! -L "${directories[0]}"
cd "${directories[0]}"
test "$(stat -c %s from-fat.efi)" = 4379648
test -f base.img && test ! -L base.img && test "$(stat -c %s base.img)" = 50331648
test -f from-fat.efi && test ! -L from-fat.efi
cmp from-fat.efi cargo/x86_64-unknown-uefi/release/aios-kernel.efi
echo "e6c0d38f5bb87fb309889efce66f7e85e13efb6fa173554c69cc45f8b4d094cd  base.img" | sha256sum --check
echo "1a0ddaf68918d2f72da4f6b38e39676a0f2a081e20a566ac32de1f3be5a4dc24  from-fat.efi" | sha256sum --check
echo "1a0ddaf68918d2f72da4f6b38e39676a0f2a081e20a566ac32de1f3be5a4dc24  cargo/x86_64-unknown-uefi/release/aios-kernel.efi" | sha256sum --check
