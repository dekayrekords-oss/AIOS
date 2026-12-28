#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = package
cd "$GITHUB_WORKSPACE"
echo "0dd91bfacd887a4939fc74db5397b373ee2b3e9314203941d750f7845cd1ae50  tests/robot-stability/runner.py" | sha256sum --check
python3 -I -B tests/robot-stability/runner.py package
shopt -s nullglob
directories=("$RUNNER_TEMP"/virtual-*/aios-host.*/output)
test "${#directories[@]}" = 1
test -d "${directories[0]}" && test ! -L "${directories[0]}"
cd "${directories[0]}"
test -f base.img && test ! -L base.img && test "$(stat -c %s base.img)" = 50331648
test -f from-fat.efi && test ! -L from-fat.efi
cmp from-fat.efi cargo/x86_64-unknown-uefi/release/aios-kernel.efi
echo "064933d79e24a462e3c50d4391d73f4d31bac9d3b0b0f2ac20b1a544cc8a664d  base.img" | sha256sum --check
echo "6c0fce098915f4f269da60d4b9a2f6ed1f9d776275bec012bc73c4e23226f506  from-fat.efi" | sha256sum --check
echo "6c0fce098915f4f269da60d4b9a2f6ed1f9d776275bec012bc73c4e23226f506  cargo/x86_64-unknown-uefi/release/aios-kernel.efi" | sha256sum --check
