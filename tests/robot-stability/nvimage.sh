#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = package
cd "$GITHUB_WORKSPACE"
echo "f81fab91b2da1a2a964ad2aec08536d91a09152a82bd652937ec64db2a9d68b5  tests/robot-stability/runner.py" | sha256sum --check
python3 -I -B tests/robot-stability/runner.py package
shopt -s nullglob
directories=("$RUNNER_TEMP"/virtual-*/aios-host.*/output)
test "${#directories[@]}" = 1
test -d "${directories[0]}" && test ! -L "${directories[0]}"
cd "${directories[0]}"
test -f base.img && test ! -L base.img && test "$(stat -c %s base.img)" = 50331648
test -f from-fat.efi && test ! -L from-fat.efi
cmp from-fat.efi cargo/x86_64-unknown-uefi/release/aios-kernel.efi
echo "38238a72c96c264f6821080a58c599b709ba87016ca0648d46241925d49a6101  base.img" | sha256sum --check
echo "ca7641d257bbab711df7242bd6e8a03408974c895e9963013bd2e696a24dd17c  from-fat.efi" | sha256sum --check
echo "ca7641d257bbab711df7242bd6e8a03408974c895e9963013bd2e696a24dd17c  cargo/x86_64-unknown-uefi/release/aios-kernel.efi" | sha256sum --check
