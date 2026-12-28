#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = package
cd "$GITHUB_WORKSPACE"
echo "e7f60f636eedfc43f9e6749175e0ef8dcdbcec4f8feb1aa48952e3d5f0a5efc7  tests/robot-stability/runner.py" | sha256sum --check
python3 -I -B tests/robot-stability/runner.py package
shopt -s nullglob
directories=("$RUNNER_TEMP"/virtual-*/aios-host.*/output)
test "${#directories[@]}" = 1
test -d "${directories[0]}" && test ! -L "${directories[0]}"
cd "${directories[0]}"
test -f base.img && test ! -L base.img && test "$(stat -c %s base.img)" = 50331648
test -f from-fat.efi && test ! -L from-fat.efi
cmp from-fat.efi cargo/x86_64-unknown-uefi/release/aios-kernel.efi
echo "e27d869835d6c12a702edcbd77b1a3174ada292ff7281586753eeee7669ddfe1  base.img" | sha256sum --check
echo "2299939c84865a26a69b74a489b315ceaa1b50544fffc063301a6936580d5fef  from-fat.efi" | sha256sum --check
echo "2299939c84865a26a69b74a489b315ceaa1b50544fffc063301a6936580d5fef  cargo/x86_64-unknown-uefi/release/aios-kernel.efi" | sha256sum --check
