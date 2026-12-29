#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = package
cd "$GITHUB_WORKSPACE"
echo "884ea7966811f989865995e6ab0cee09b1c442c7950892bba86ee035bfc64649  tests/robot-stability/runner.py" | sha256sum --check
python3 -I -B tests/robot-stability/runner.py package
shopt -s nullglob
directories=("$RUNNER_TEMP"/virtual-*/aios-host.*/output)
test "${#directories[@]}" = 1
test -d "${directories[0]}" && test ! -L "${directories[0]}"
cd "${directories[0]}"
test -f base.img && test ! -L base.img && test "$(stat -c %s base.img)" = 50331648
test -f from-fat.efi && test ! -L from-fat.efi
cmp from-fat.efi cargo/x86_64-unknown-uefi/release/aios-kernel.efi
echo "e361c43a598aaff88cb9a46d3f69a9610c9d97c179d2f2f97dbb22d9397b7fdc  base.img" | sha256sum --check
echo "0cdd2a36dd180fb3d45640d7001fa0b5caa662f8687df3dcad4d03deeb0df992  from-fat.efi" | sha256sum --check
echo "0cdd2a36dd180fb3d45640d7001fa0b5caa662f8687df3dcad4d03deeb0df992  cargo/x86_64-unknown-uefi/release/aios-kernel.efi" | sha256sum --check
# Only these two exact pristine public build outputs may leave the builder.
dest="$RUNNER_TEMP/aios-verified-media"
mkdir -m 700 -- "$dest"
install -m 600 -- base.img from-fat.efi "$dest/"
cd "$dest"
echo "e361c43a598aaff88cb9a46d3f69a9610c9d97c179d2f2f97dbb22d9397b7fdc  base.img" | sha256sum --check
echo "0cdd2a36dd180fb3d45640d7001fa0b5caa662f8687df3dcad4d03deeb0df992  from-fat.efi" | sha256sum --check
