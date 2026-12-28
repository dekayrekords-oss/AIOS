#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = package
cd "$GITHUB_WORKSPACE"
echo "852056a9e80bd6e4feb33c7481d05624cc0fd4edebdb56475310f31aea07d5be  tests/robot-stability/runner.py" | sha256sum --check
python3 -I -B tests/robot-stability/runner.py package
shopt -s nullglob
directories=("$RUNNER_TEMP"/virtual-*/aios-host.*/output)
test "${#directories[@]}" = 1
test -d "${directories[0]}" && test ! -L "${directories[0]}"
cd "${directories[0]}"
test -f base.img && test ! -L base.img && test "$(stat -c %s base.img)" = 50331648
test -f from-fat.efi && test ! -L from-fat.efi
cmp from-fat.efi cargo/x86_64-unknown-uefi/release/aios-kernel.efi
echo "9dd9f04e467bd5d75ab35332723e234361360f641a3e71be68be145effa12f9e  base.img" | sha256sum --check
echo "f305d591e55fcc6dd3a43872fe7d31154dfba7703af6466a5bf29d06c49e91dc  from-fat.efi" | sha256sum --check
echo "f305d591e55fcc6dd3a43872fe7d31154dfba7703af6466a5bf29d06c49e91dc  cargo/x86_64-unknown-uefi/release/aios-kernel.efi" | sha256sum --check
