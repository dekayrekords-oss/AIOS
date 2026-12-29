#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = package
cd "$GITHUB_WORKSPACE"
echo "fd1ae67998beff17396b600bcf12de69bc8ce737bacb65a868943d2eac8db387  tests/robot-stability/runner.py" | sha256sum --check
python3 -I -B tests/robot-stability/runner.py package
shopt -s nullglob
directories=("$RUNNER_TEMP"/virtual-*/aios-host.*/output)
test "${#directories[@]}" = 1
test -d "${directories[0]}" && test ! -L "${directories[0]}"
cd "${directories[0]}"
test -f base.img && test ! -L base.img && test "$(stat -c %s base.img)" = 50331648
test -f from-fat.efi && test ! -L from-fat.efi
cmp from-fat.efi cargo/x86_64-unknown-uefi/release/aios-kernel.efi
echo "2f17d9d73125bb74bddcaa9e351bebbddfb78775fc8fae960e7b5a418296ebf0  base.img" | sha256sum --check
echo "b716231f35734c2bcf6c5f7b610b45813e8fd8cb1db92f948c307ed826596946  from-fat.efi" | sha256sum --check
echo "b716231f35734c2bcf6c5f7b610b45813e8fd8cb1db92f948c307ed826596946  cargo/x86_64-unknown-uefi/release/aios-kernel.efi" | sha256sum --check
# Only these two exact pristine public build outputs may leave the builder.
dest="$RUNNER_TEMP/aios-verified-media"
mkdir -m 700 -- "$dest"
install -m 600 -- base.img from-fat.efi "$dest/"
cd "$dest"
echo "2f17d9d73125bb74bddcaa9e351bebbddfb78775fc8fae960e7b5a418296ebf0  base.img" | sha256sum --check
echo "b716231f35734c2bcf6c5f7b610b45813e8fd8cb1db92f948c307ed826596946  from-fat.efi" | sha256sum --check
