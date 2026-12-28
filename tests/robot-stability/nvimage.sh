#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = package
cd "$GITHUB_WORKSPACE"
echo "644f0e92780b623e6a5ada683106a4961f16d6c177a2cd866c5e963a4295cab9  tests/robot-stability/runner.py" | sha256sum --check
python3 -I -B tests/robot-stability/runner.py package
shopt -s nullglob
directories=("$RUNNER_TEMP"/virtual-*/aios-host.*/output)
test "${#directories[@]}" = 1
test -d "${directories[0]}" && test ! -L "${directories[0]}"
cd "${directories[0]}"
test -f base.img && test ! -L base.img && test "$(stat -c %s base.img)" = 50331648
test -f from-fat.efi && test ! -L from-fat.efi
cmp from-fat.efi cargo/x86_64-unknown-uefi/release/aios-kernel.efi
echo "49bbb4a42681cf04b47fcd50ed144cf5ccba8c72a5461654f4c22aaeb9df5825  base.img" | sha256sum --check
echo "7ba35fc1d59ecb5e79f3190ea07e39ad7964b50207d5be2369d7b06273b47faf  from-fat.efi" | sha256sum --check
echo "7ba35fc1d59ecb5e79f3190ea07e39ad7964b50207d5be2369d7b06273b47faf  cargo/x86_64-unknown-uefi/release/aios-kernel.efi" | sha256sum --check
