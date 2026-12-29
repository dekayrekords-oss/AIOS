#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = package
cd "$GITHUB_WORKSPACE"
echo "fbf69a5e3aa8e23a96f25490f5737f71f79d1f419b7e5fc51791132b4bdd602d  tests/robot-stability/runner.py" | sha256sum --check
python3 -I -B tests/robot-stability/runner.py package
shopt -s nullglob
directories=("$RUNNER_TEMP"/virtual-*/aios-host.*/output)
test "${#directories[@]}" = 1
test -d "${directories[0]}" && test ! -L "${directories[0]}"
cd "${directories[0]}"
test -f base.img && test ! -L base.img && test "$(stat -c %s base.img)" = 50331648
test -f from-fat.efi && test ! -L from-fat.efi
cmp from-fat.efi cargo/x86_64-unknown-uefi/release/aios-kernel.efi
echo "bc5915e27f9eddfb8f8e6bc23ea5f30d4fe47ea6df88c44a3f1bd73b6f14529b  base.img" | sha256sum --check
echo "16ea0075869d733fbd7cd562b0106d5693e690e87bf15b77d939724dc36984b6  from-fat.efi" | sha256sum --check
echo "16ea0075869d733fbd7cd562b0106d5693e690e87bf15b77d939724dc36984b6  cargo/x86_64-unknown-uefi/release/aios-kernel.efi" | sha256sum --check
# Only these two exact pristine public build outputs may leave the builder.
dest="$RUNNER_TEMP/aios-verified-media"
mkdir -m 700 -- "$dest"
install -m 600 -- base.img from-fat.efi "$dest/"
cd "$dest"
echo "bc5915e27f9eddfb8f8e6bc23ea5f30d4fe47ea6df88c44a3f1bd73b6f14529b  base.img" | sha256sum --check
echo "16ea0075869d733fbd7cd562b0106d5693e690e87bf15b77d939724dc36984b6  from-fat.efi" | sha256sum --check
