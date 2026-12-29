#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = package
cd "$GITHUB_WORKSPACE"
echo "efa464597cb014f0d73f1b7fd230368867e62b8219d68df4a1634240607f2d78  tests/robot-stability/runner.py" | sha256sum --check
python3 -I -B tests/robot-stability/runner.py package
shopt -s nullglob
directories=("$RUNNER_TEMP"/virtual-*/aios-host.*/output)
test "${#directories[@]}" = 1
test -d "${directories[0]}" && test ! -L "${directories[0]}"
cd "${directories[0]}"
test -f base.img && test ! -L base.img && test "$(stat -c %s base.img)" = 50331648
test -f from-fat.efi && test ! -L from-fat.efi
cmp from-fat.efi cargo/x86_64-unknown-uefi/release/aios-kernel.efi
echo "7eabb256fa89bd08ced44a3812b9eefc2fc803f2b4592089130cac88e80bdca5  base.img" | sha256sum --check
echo "1edd4690439880daf7ab4b0d5371f755578a68d1d0812790e5ea23331a2e028b  from-fat.efi" | sha256sum --check
echo "1edd4690439880daf7ab4b0d5371f755578a68d1d0812790e5ea23331a2e028b  cargo/x86_64-unknown-uefi/release/aios-kernel.efi" | sha256sum --check
# Only these two exact pristine public build outputs may leave the builder.
dest="$RUNNER_TEMP/aios-verified-media"
mkdir -m 700 -- "$dest"
install -m 600 -- base.img from-fat.efi "$dest/"
cd "$dest"
echo "7eabb256fa89bd08ced44a3812b9eefc2fc803f2b4592089130cac88e80bdca5  base.img" | sha256sum --check
echo "1edd4690439880daf7ab4b0d5371f755578a68d1d0812790e5ea23331a2e028b  from-fat.efi" | sha256sum --check
