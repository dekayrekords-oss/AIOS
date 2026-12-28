#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = package
cd "$GITHUB_WORKSPACE"
echo "3fe271915f4c91cad14c89f05816bb5d2bd8be376d4ab240653478af31896918  tests/robot-stability/runner.py" | sha256sum --check
python3 -I -B tests/robot-stability/runner.py package
shopt -s nullglob
directories=("$RUNNER_TEMP"/virtual-*/aios-host.*/output)
test "${#directories[@]}" = 1
test -d "${directories[0]}" && test ! -L "${directories[0]}"
cd "${directories[0]}"
test -f base.img && test ! -L base.img && test "$(stat -c %s base.img)" = 50331648
test -f from-fat.efi && test ! -L from-fat.efi
cmp from-fat.efi cargo/x86_64-unknown-uefi/release/aios-kernel.efi
echo "fe4256ed99e5a580995d1fc847f13e33b782b8e6e0d9ff6f9707bddcc957f3b6  base.img" | sha256sum --check
echo "525f4b96122bfbcadd9f5229e06bcbc9ce124d1e4dc763597e230ec10ca42706  from-fat.efi" | sha256sum --check
echo "525f4b96122bfbcadd9f5229e06bcbc9ce124d1e4dc763597e230ec10ca42706  cargo/x86_64-unknown-uefi/release/aios-kernel.efi" | sha256sum --check
