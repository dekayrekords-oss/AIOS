#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = package
cd "$GITHUB_WORKSPACE"
echo "b17550ff058e2596393fb544faac3638c3aaa3672573c81eb902a0d64b8da835  tests/robot-stability/runner.py" | sha256sum --check
python3 -I -B tests/robot-stability/runner.py package
shopt -s nullglob
directories=("$RUNNER_TEMP"/virtual-*/aios-host.*/output)
test "${#directories[@]}" = 1
test -d "${directories[0]}" && test ! -L "${directories[0]}"
cd "${directories[0]}"
test -f base.img && test ! -L base.img && test "$(stat -c %s base.img)" = 50331648
test -f from-fat.efi && test ! -L from-fat.efi
cmp from-fat.efi cargo/x86_64-unknown-uefi/release/aios-kernel.efi
echo "325ed18a0e8355bfd0dddf400e352b242d91e85204b51697924c5a4c5d9bdaea  base.img" | sha256sum --check
echo "47fb60b5866c4637897e48d0855b3b73cba8e425a3390c2193542fcaeffc131f  from-fat.efi" | sha256sum --check
echo "47fb60b5866c4637897e48d0855b3b73cba8e425a3390c2193542fcaeffc131f  cargo/x86_64-unknown-uefi/release/aios-kernel.efi" | sha256sum --check
# Only these two exact pristine public build outputs may leave the builder.
dest="$RUNNER_TEMP/aios-verified-media"
mkdir -m 700 -- "$dest"
install -m 600 -- base.img from-fat.efi "$dest/"
cd "$dest"
echo "325ed18a0e8355bfd0dddf400e352b242d91e85204b51697924c5a4c5d9bdaea  base.img" | sha256sum --check
echo "47fb60b5866c4637897e48d0855b3b73cba8e425a3390c2193542fcaeffc131f  from-fat.efi" | sha256sum --check
