#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = package
cd "$GITHUB_WORKSPACE"
echo "2013ea7120b67c611f28c994180c0f0370924ef663ec4ec96866c92fe316b1bd  tests/robot-stability/runner.py" | sha256sum --check
python3 -I -B tests/robot-stability/runner.py package
shopt -s nullglob
directories=("$RUNNER_TEMP"/virtual-*/aios-host.*/output)
test "${#directories[@]}" = 1
cd "${directories[0]}"
echo "bc5006bad3648db5972e3bf0f84e7e08b8b4125f8b1ac8125f1488c989df5e7e  base.img" | sha256sum --check
echo "bf4da942d639f944ce6d30e9a79661ff0ed7178fd0295f3eb9b57122b8fd9f04  from-fat.efi" | sha256sum --check
echo "bf4da942d639f944ce6d30e9a79661ff0ed7178fd0295f3eb9b57122b8fd9f04  cargo/x86_64-unknown-uefi/release/aios-kernel.efi" | sha256sum --check
