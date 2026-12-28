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
echo "1eba077e848fa504e15943d38f0c2a360ee529ebc300196dfa4433f95855525c  base.img" | sha256sum --check
echo "81256052ee413a4449123c8dd69fd656ba08b5282c26836514aa1298f079b63b  from-fat.efi" | sha256sum --check
echo "81256052ee413a4449123c8dd69fd656ba08b5282c26836514aa1298f079b63b  cargo/x86_64-unknown-uefi/release/aios-kernel.efi" | sha256sum --check
