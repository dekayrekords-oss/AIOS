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
echo "87654f7023de632991626f1cbd5c2cd884f2ffe42970605b5b0d723ce8406c53  base.img" | sha256sum --check
echo "6d65220534abaace62913f6ec7891e609bd3b0a1a0de68234c3e2000609229f7  from-fat.efi" | sha256sum --check
echo "6d65220534abaace62913f6ec7891e609bd3b0a1a0de68234c3e2000609229f7  cargo/x86_64-unknown-uefi/release/aios-kernel.efi" | sha256sum --check
# Only these two exact pristine public build outputs may leave the builder.
dest="$RUNNER_TEMP/aios-verified-media"
mkdir -m 700 -- "$dest"
install -m 600 -- base.img from-fat.efi "$dest/"
cd "$dest"
echo "87654f7023de632991626f1cbd5c2cd884f2ffe42970605b5b0d723ce8406c53  base.img" | sha256sum --check
echo "6d65220534abaace62913f6ec7891e609bd3b0a1a0de68234c3e2000609229f7  from-fat.efi" | sha256sum --check
