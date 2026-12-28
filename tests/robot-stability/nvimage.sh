#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = package
cd "$GITHUB_WORKSPACE"
echo "37d01734af387a95f5f3433283341c9493ecf0b824cce00429a577b821ff01b5  tests/robot-stability/runner.py" | sha256sum --check
python3 -I -B tests/robot-stability/runner.py package
shopt -s nullglob
directories=("$RUNNER_TEMP"/virtual-*/aios-host.*/output)
test "${#directories[@]}" = 1
test -d "${directories[0]}" && test ! -L "${directories[0]}"
cd "${directories[0]}"
test -f base.img && test ! -L base.img && test "$(stat -c %s base.img)" = 50331648
test -f from-fat.efi && test ! -L from-fat.efi
cmp from-fat.efi cargo/x86_64-unknown-uefi/release/aios-kernel.efi
echo "a1665b31e3b335766a69c05d8ad6607c929101c849ed34dc5adddbcc1ab3bbb8  base.img" | sha256sum --check
echo "c1a30b1da9773f1766157a81dedfff49afe87daaddbbc4b764fb06818c3facc4  from-fat.efi" | sha256sum --check
echo "c1a30b1da9773f1766157a81dedfff49afe87daaddbbc4b764fb06818c3facc4  cargo/x86_64-unknown-uefi/release/aios-kernel.efi" | sha256sum --check
