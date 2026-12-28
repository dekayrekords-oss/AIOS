#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = package
cd "$GITHUB_WORKSPACE"
echo "c9ab1cf28ae0823bcac04c4cab7d75a783225096aec8eac6aa2f30256d67093f  tests/robot-stability/runner.py" | sha256sum --check
python3 -I -B tests/robot-stability/runner.py package
shopt -s nullglob
directories=("$RUNNER_TEMP"/virtual-*/aios-host.*/output)
test "${#directories[@]}" = 1
test -d "${directories[0]}" && test ! -L "${directories[0]}"
cd "${directories[0]}"
test -f base.img && test ! -L base.img && test "$(stat -c %s base.img)" = 50331648
test -f from-fat.efi && test ! -L from-fat.efi
cmp from-fat.efi cargo/x86_64-unknown-uefi/release/aios-kernel.efi
echo "7d62fef70f9743f1ef625916980b40662a1ebeac5476071807470cfd38e69198  base.img" | sha256sum --check
echo "87ca263d339af7f6fe9b4ab6df3bd4f83be5ed7f3b063df9deb0dc9b6a04b771  from-fat.efi" | sha256sum --check
echo "87ca263d339af7f6fe9b4ab6df3bd4f83be5ed7f3b063df9deb0dc9b6a04b771  cargo/x86_64-unknown-uefi/release/aios-kernel.efi" | sha256sum --check
