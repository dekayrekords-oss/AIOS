#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = package
cd "$GITHUB_WORKSPACE"
echo "b8ee35310184d3c9d823b059783be337ea513331e0c2b5134f52c2bb2a0ce4db  tests/robot-stability/runner.py" | sha256sum --check
python3 -I -B tests/robot-stability/runner.py package
shopt -s nullglob
directories=("$RUNNER_TEMP"/virtual-*/aios-host.*/output)
test "${#directories[@]}" = 1
test -d "${directories[0]}" && test ! -L "${directories[0]}"
cd "${directories[0]}"
test -f base.img && test ! -L base.img && test "$(stat -c %s base.img)" = 50331648
test -f from-fat.efi && test ! -L from-fat.efi
cmp from-fat.efi cargo/x86_64-unknown-uefi/release/aios-kernel.efi
echo "79f250a1d9699e4fc887f18fc67cdb05747086690e30c164308d00dc85b3a609  base.img" | sha256sum --check
echo "aa68960db483da215a16917841f0617fe6b0ea39fa00402ee9a050ae1d676956  from-fat.efi" | sha256sum --check
echo "aa68960db483da215a16917841f0617fe6b0ea39fa00402ee9a050ae1d676956  cargo/x86_64-unknown-uefi/release/aios-kernel.efi" | sha256sum --check
