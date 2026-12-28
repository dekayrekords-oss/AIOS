#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = package
cd "$GITHUB_WORKSPACE"
echo "dca1f8c1201e9bd305dac5f4dea6691a41f2299981cd3ff4c49a25a0a9a8c4f6  tests/robot-stability/runner.py" | sha256sum --check
python3 -I -B tests/robot-stability/runner.py package
shopt -s nullglob
directories=("$RUNNER_TEMP"/virtual-*/aios-host.*/output)
test "${#directories[@]}" = 1
test -d "${directories[0]}" && test ! -L "${directories[0]}"
cd "${directories[0]}"
test -f base.img && test ! -L base.img && test "$(stat -c %s base.img)" = 50331648
test -f from-fat.efi && test ! -L from-fat.efi
cmp from-fat.efi cargo/x86_64-unknown-uefi/release/aios-kernel.efi
echo "e48e9250c0122043d4cee0dd16b4883420ca37556ef1e510628f4d1682b39858  base.img" | sha256sum --check
echo "3fdd24df0aaaadbef921b83f329a7401b373aad6692a7d1be38f2a11f02f5998  from-fat.efi" | sha256sum --check
echo "3fdd24df0aaaadbef921b83f329a7401b373aad6692a7d1be38f2a11f02f5998  cargo/x86_64-unknown-uefi/release/aios-kernel.efi" | sha256sum --check
