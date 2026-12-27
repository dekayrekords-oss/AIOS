#!/usr/bin/env bash
set -euo pipefail
umask 077
cd "$GITHUB_WORKSPACE"
test "$#" -eq 1
echo "cee47e7b726c79886fc84401000d8ff52ed0b0823f31b7bea51e4048657e6110  tests/robot-stability/limits.sh" | sha256sum --check
echo "409e3bddd98628a4264a2b6cd75c08bc750d6e3b576303f06f2e8446ac30c3e2  sdk/m2_gguf/src/model.rs" | sha256sum --check
case "$1" in
  bounds-debug)   worker=checked ;;
  bounds-release) worker=optimized ;;
  library|kernel) exec bash tests/robot-stability/limits.sh "$1" ;;
  *) exit 2 ;;
esac
bash tests/robot-stability/limits.sh "$1"
bash tests/robot-stability/limits.sh "worker-$worker"
echo "7dbe5ba167c91a0e825e5b4247a27100a18b1ed4223878f854e9904c5574b500  tests/robot-stability/run.sh" | sha256sum --check
source <(sed -n '1,51p' tests/robot-stability/run.sh)
echo "fee86a0f29c866925a6dc056bfdfc0f8c8a8e310bcd9678331c92fa8e7ab70f1  multipair.rs" | sha256sum --check
if [[ "$1" = bounds-debug ]]; then
    r=(rustc --edition=2021 -C opt-level=0 -C overflow-checks=on -C debug-assertions=yes)
else
    r=(rustc --edition=2021 -O -C overflow-checks=off -C debug-assertions=no)
fi
"${r[@]}" --crate-name aios_gguf --crate-type rlib "$source_dir/sdk/m2_gguf/src/lib.rs" -o "$out/libaios_gguf.rlib"
"${r[@]}" --test -Dwarnings multipair.rs --extern aios_gguf="$out/libaios_gguf.rlib" -o "$out/continued"
timeout 90 "$out/continued" --test-threads=1 --nocapture | tee "$out/continued.log"
grep -Fx 'MULTIPAIR layouts=2 widths=5 checks=1290' "$out/continued.log" >> "$GITHUB_STEP_SUMMARY"
grep -E '^CONTINUITY updates=4096 refusals=8192 differences=0 words=[1-9][0-9]+$' "$out/continued.log" >> "$GITHUB_STEP_SUMMARY"
grep -F 'test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out' "$out/continued.log" >> "$GITHUB_STEP_SUMMARY"
check_inputs
echo "752 inputs verified after $1"
