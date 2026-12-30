#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = package
cd "$GITHUB_WORKSPACE"
echo "b261b678f7d978bc0dee25e456fea516374ddea57c5c03c9dbf75032d18eb115  tests/robot-stability/runner.py" | sha256sum --check
python3 -I -B tests/robot-stability/runner.py package
shopt -s nullglob
directories=("$RUNNER_TEMP"/virtual-*/aios-host.*/output)
test "${#directories[@]}" = 1
test -d "${directories[0]}" && test ! -L "${directories[0]}"
cd "${directories[0]}"
test -f base.img && test ! -L base.img && test "$(stat -c %s base.img)" = 50331648
test -f from-fat.efi && test ! -L from-fat.efi
cmp from-fat.efi cargo/x86_64-unknown-uefi/release/aios-kernel.efi
echo "53cc762da4f8c5f6fc0bb50ea7c2311306582efa3f9464db641177c2ae6a95ed  base.img" | sha256sum --check
echo "69e8ec9f3066b1fce66aef7f7e4e291f54a57c633f1c1fec9b51482384eebe85  from-fat.efi" | sha256sum --check
echo "69e8ec9f3066b1fce66aef7f7e4e291f54a57c633f1c1fec9b51482384eebe85  cargo/x86_64-unknown-uefi/release/aios-kernel.efi" | sha256sum --check
# Only these two exact pristine public build outputs may leave the builder.
dest="$RUNNER_TEMP/aios-verified-media"
mkdir -m 700 -- "$dest"
install -m 600 -- base.img from-fat.efi "$dest/"
cd "$dest"
echo "53cc762da4f8c5f6fc0bb50ea7c2311306582efa3f9464db641177c2ae6a95ed  base.img" | sha256sum --check
echo "69e8ec9f3066b1fce66aef7f7e4e291f54a57c633f1c1fec9b51482384eebe85  from-fat.efi" | sha256sum --check
