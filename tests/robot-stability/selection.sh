#!/usr/bin/env bash
set -euo pipefail
umask 077
case "${1-}" in
  selection-debug|selection-release) ;;
  *) exit 1 ;;
esac
test "$#" -eq 1
cd "$GITHUB_WORKSPACE"
echo "7dbe5ba167c91a0e825e5b4247a27100a18b1ed4223878f854e9904c5574b500  tests/robot-stability/run.sh" | sha256sum --check
source <(sed -n '1,51p' tests/robot-stability/run.sh)
echo "f2cab9fc7b938a8d2c2b4f85525384bbb81999f70b019c6a98c11e82835c6c6f  selection.rs" | sha256sum --check
echo "e17e44a8cfea765a789665ff7da2a0084366b9b772776aac50486ae8de95d891  select_par.py" | sha256sum --check
target=$(sha256sum revision-f/source/user/m2_llm_worker/src/main.rs | cut -d' ' -f1)
grep -Fx "$target  revision-f/source/user/m2_llm_worker/src/main.rs" inputs.sha256
python3 -I -B select_par.py "$target"
sha256sum sample_body.rs selection.rs > "$out/selection.sha256"
if [[ "$1" == selection-debug ]]; then
    r=(rustc --edition=2021 -C opt-level=0 -C overflow-checks=on -C debug-assertions=yes)
else
    r=(rustc --edition=2021 -O -C overflow-checks=off -C debug-assertions=no)
fi
"${r[@]}" --crate-type rlib --crate-name aios_gguf "$source_dir/sdk/m2_gguf/src/lib.rs" -o "$out/libaios_gguf.rlib"
"${r[@]}" --crate-type rlib --crate-name aios_bus "$source_dir/sdk/bus/src/lib.rs" -o "$out/libaios_bus.rlib"
"${r[@]}" -Dwarnings selection.rs --extern aios_gguf="$out/libaios_gguf.rlib" --extern aios_bus="$out/libaios_bus.rlib" -o "$out/selection"
rc=0
timeout 90 "$out/selection" > "$out/result" 2>&1 || rc=$?
head -15 "$out/result"
sha256sum --check "$out/selection.sha256"
check_inputs
echo "752 inputs verified after $1"
if [[ "$rc" != 0 ]]; then exit "$rc"; fi
grep -Fx 'SELECT finite=768 invalid=944 greedy_accepted=0 ranked_accepted=0 output_mutated=0' "$out/result" >> "$GITHUB_STEP_SUMMARY"
grep -Fx 'BATCH trials=64 valid_prefix=32 wrong_terminal=0 slot_dirty=0 invalid_advanced=0 neighbor_done=64 reusable=128' "$out/result" >> "$GITHUB_STEP_SUMMARY"
echo BATCH_NUMERIC_OK
