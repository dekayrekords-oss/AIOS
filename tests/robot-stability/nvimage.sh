#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = package
cd "$GITHUB_WORKSPACE"
echo "f8e8a71fb294a4bb37b8ccd4c95f6c7db9e0d237efac09201b0f754db031973e  tests/robot-stability/runner.py" | sha256sum --check
python3 -I -B tests/robot-stability/runner.py package
shopt -s nullglob
directories=("$RUNNER_TEMP"/virtual-*/aios-host.*/output)
test "${#directories[@]}" = 1
test -d "${directories[0]}" && test ! -L "${directories[0]}"
cd "${directories[0]}"
test -f base.img && test ! -L base.img && test "$(stat -c %s base.img)" = 50331648
test -f from-fat.efi && test ! -L from-fat.efi
cmp from-fat.efi cargo/x86_64-unknown-uefi/release/aios-kernel.efi
echo "e2b79a93b8a202c681275e94c3b68c71197b472238c41ded6696ce63e449af66  base.img" | sha256sum --check
echo "bd3579df8bd851cab2281cd796c282bf01cfa1a909bdabbb35874632f8bbd3d3  from-fat.efi" | sha256sum --check
echo "bd3579df8bd851cab2281cd796c282bf01cfa1a909bdabbb35874632f8bbd3d3  cargo/x86_64-unknown-uefi/release/aios-kernel.efi" | sha256sum --check
# Only these two exact pristine public build outputs may leave the builder.
dest="$RUNNER_TEMP/aios-verified-media"
mkdir -m 700 -- "$dest"
install -m 600 -- base.img from-fat.efi "$dest/"
cd "$dest"
echo "e2b79a93b8a202c681275e94c3b68c71197b472238c41ded6696ce63e449af66  base.img" | sha256sum --check
echo "bd3579df8bd851cab2281cd796c282bf01cfa1a909bdabbb35874632f8bbd3d3  from-fat.efi" | sha256sum --check
