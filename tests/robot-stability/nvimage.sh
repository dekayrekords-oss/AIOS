#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = package
cd "$GITHUB_WORKSPACE"
echo "ce37cd53ecd0df9df553d8b1d61c89699861091655167a65948e111e6cdbff40  tests/robot-stability/runner.py" | sha256sum --check
python3 -I -B tests/robot-stability/runner.py package
shopt -s nullglob
directories=("$RUNNER_TEMP"/virtual-*/aios-host.*/output)
test "${#directories[@]}" = 1
test -d "${directories[0]}" && test ! -L "${directories[0]}"
cd "${directories[0]}"
test -f base.img && test ! -L base.img && test "$(stat -c %s base.img)" = 50331648
test -f from-fat.efi && test ! -L from-fat.efi
cmp from-fat.efi cargo/x86_64-unknown-uefi/release/aios-kernel.efi
echo "6de1e065c1277ed8091c06430b15eeaa166cb4de4693eab2be94fea31afa2049  base.img" | sha256sum --check
echo "d1ae4adaf84ede11582f5424765c5a0bcde7b2eb5414244b0cc87b350cb50445  from-fat.efi" | sha256sum --check
echo "d1ae4adaf84ede11582f5424765c5a0bcde7b2eb5414244b0cc87b350cb50445  cargo/x86_64-unknown-uefi/release/aios-kernel.efi" | sha256sum --check
# Only these two exact pristine public build outputs may leave the builder.
dest="$RUNNER_TEMP/aios-verified-media"
mkdir -m 700 -- "$dest"
install -m 600 -- base.img from-fat.efi "$dest/"
cd "$dest"
echo "6de1e065c1277ed8091c06430b15eeaa166cb4de4693eab2be94fea31afa2049  base.img" | sha256sum --check
echo "d1ae4adaf84ede11582f5424765c5a0bcde7b2eb5414244b0cc87b350cb50445  from-fat.efi" | sha256sum --check
