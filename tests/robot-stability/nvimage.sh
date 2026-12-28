#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = package
cd "$GITHUB_WORKSPACE"
echo "89448bf983a71b0dad7e745045403665c3c49ef6fcb10f2fbb79a90ba4204bf2  tests/robot-stability/runner.py" | sha256sum --check
python3 -I -B tests/robot-stability/runner.py package
shopt -s nullglob
directories=("$RUNNER_TEMP"/virtual-*/aios-host.*/output)
test "${#directories[@]}" = 1
test -d "${directories[0]}" && test ! -L "${directories[0]}"
cd "${directories[0]}"
test -f base.img && test ! -L base.img && test "$(stat -c %s base.img)" = 50331648
test -f from-fat.efi && test ! -L from-fat.efi
cmp from-fat.efi cargo/x86_64-unknown-uefi/release/aios-kernel.efi
echo "605f62a8eef0e2a57619eabeadd4a4cccceca36a0deababea041c0bdd4984d6f  base.img" | sha256sum --check
echo "d364455def480a71e536d25c92e655da0904fd925392fa17daf1b63a0f9541df  from-fat.efi" | sha256sum --check
echo "d364455def480a71e536d25c92e655da0904fd925392fa17daf1b63a0f9541df  cargo/x86_64-unknown-uefi/release/aios-kernel.efi" | sha256sum --check
