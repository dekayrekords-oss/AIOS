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
echo "60cf10d587d19a9f452c5a423b7ec44a7d4a7a18659f521b7fa32051ccdea7c8  base.img" | sha256sum --check
echo "707ebf45817b46c3898a487ba7693b4b7df6bd5fd218eb2c13a61b9b6a429d4e  from-fat.efi" | sha256sum --check
echo "707ebf45817b46c3898a487ba7693b4b7df6bd5fd218eb2c13a61b9b6a429d4e  cargo/x86_64-unknown-uefi/release/aios-kernel.efi" | sha256sum --check
