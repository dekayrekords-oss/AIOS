#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = package
cd "$GITHUB_WORKSPACE"
echo "e33e18482d8cb8efa55a1fc2a589d7a8944d87a3af9a670b6852e05209b98159  tests/robot-stability/runner.py" | sha256sum --check
python3 -I -B tests/robot-stability/runner.py package
shopt -s nullglob
directories=("$RUNNER_TEMP"/virtual-*/aios-host.*/output)
test "${#directories[@]}" = 1
cd "${directories[0]}"
echo "e66b20194df9b06def9f0adf1f89011a50d72d58f4e19079eb315f9cc72fd05a  base.img" | sha256sum --check
echo "1238d51ca3bc56d2c1397f4ddbc431876258e184279bda46340a55e247c72ac5  from-fat.efi" | sha256sum --check
echo "1238d51ca3bc56d2c1397f4ddbc431876258e184279bda46340a55e247c72ac5  cargo/x86_64-unknown-uefi/release/aios-kernel.efi" | sha256sum --check
