#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = package
cd "$GITHUB_WORKSPACE"
echo "a61ff11265fc0ab41a84be6b5730fa1a667fb29338d6d87e87bb59c3e1fde26a  tests/robot-stability/runner.py" | sha256sum --check
python3 -I -B tests/robot-stability/runner.py package
shopt -s nullglob
directories=("$RUNNER_TEMP"/virtual-*/aios-host.*/output)
test "${#directories[@]}" = 1
test -d "${directories[0]}" && test ! -L "${directories[0]}"
cd "${directories[0]}"
test -f base.img && test ! -L base.img && test "$(stat -c %s base.img)" = 50331648
test -f from-fat.efi && test ! -L from-fat.efi
cmp from-fat.efi cargo/x86_64-unknown-uefi/release/aios-kernel.efi
echo "e498f55850b319303863caac3871e4e6e521fd5a41ad4c828f1279db3c49a1b6  base.img" | sha256sum --check
echo "ed2a9a26352fce3302b2ed6cb7a24990f37249bc98d458b8fc345f050e602799  from-fat.efi" | sha256sum --check
echo "ed2a9a26352fce3302b2ed6cb7a24990f37249bc98d458b8fc345f050e602799  cargo/x86_64-unknown-uefi/release/aios-kernel.efi" | sha256sum --check
# Only these two exact pristine public build outputs may leave the builder.
dest="$RUNNER_TEMP/aios-verified-media"
mkdir -m 700 -- "$dest"
install -m 600 -- base.img from-fat.efi "$dest/"
cd "$dest"
echo "e498f55850b319303863caac3871e4e6e521fd5a41ad4c828f1279db3c49a1b6  base.img" | sha256sum --check
echo "ed2a9a26352fce3302b2ed6cb7a24990f37249bc98d458b8fc345f050e602799  from-fat.efi" | sha256sum --check
