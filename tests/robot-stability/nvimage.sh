#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = package
cd "$GITHUB_WORKSPACE"
echo "b8b2f30a8f896253ad4f55efc6d9f74d02083fbe814335186702ecfefe556f55  tests/robot-stability/runner.py" | sha256sum --check
python3 -I -B tests/robot-stability/runner.py package
shopt -s nullglob
directories=("$RUNNER_TEMP"/virtual-*/aios-host.*/output)
test "${#directories[@]}" = 1
test -d "${directories[0]}" && test ! -L "${directories[0]}"
cd "${directories[0]}"
test -f base.img && test ! -L base.img && test "$(stat -c %s base.img)" = 50331648
test -f from-fat.efi && test ! -L from-fat.efi
cmp from-fat.efi cargo/x86_64-unknown-uefi/release/aios-kernel.efi
echo "5a3c50f4c821fd77ba256c9f6b6abea75feb4ac78e7131f02c2a7d0d8b9b1f5a  base.img" | sha256sum --check
echo "1ec2e28ece0c557d070d456614aabc966297e04d3532e2436635711b90226cf9  from-fat.efi" | sha256sum --check
echo "1ec2e28ece0c557d070d456614aabc966297e04d3532e2436635711b90226cf9  cargo/x86_64-unknown-uefi/release/aios-kernel.efi" | sha256sum --check
