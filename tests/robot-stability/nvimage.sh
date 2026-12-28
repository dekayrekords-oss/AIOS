#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = package
cd "$GITHUB_WORKSPACE"
echo "484de0a83d818e69bf8520b72d3b8395939ae0dea58afa72e8c33da40a8edcf8  tests/robot-stability/runner.py" | sha256sum --check
python3 -I -B tests/robot-stability/runner.py package
shopt -s nullglob
directories=("$RUNNER_TEMP"/virtual-*/aios-host.*/output)
test "${#directories[@]}" = 1
test -d "${directories[0]}" && test ! -L "${directories[0]}"
cd "${directories[0]}"
test -f base.img && test ! -L base.img && test "$(stat -c %s base.img)" = 50331648
test -f from-fat.efi && test ! -L from-fat.efi
cmp from-fat.efi cargo/x86_64-unknown-uefi/release/aios-kernel.efi
echo "46cfbc8e642e07246ab6565c2af3a4dc0140e5c082d09a3d003db6836b91fbcb  base.img" | sha256sum --check
echo "13cffce6f7fa9dc730eb5c5b9fc14d2454cee30854ebf55749bc26a315da64a7  from-fat.efi" | sha256sum --check
echo "13cffce6f7fa9dc730eb5c5b9fc14d2454cee30854ebf55749bc26a315da64a7  cargo/x86_64-unknown-uefi/release/aios-kernel.efi" | sha256sum --check
