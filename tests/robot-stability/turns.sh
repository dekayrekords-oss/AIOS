#!/usr/bin/env bash
set -euo pipefail
umask 077
case "${1-}" in
  checked|optimized) ;;
  *) exit 1 ;;
esac
test "$#" -eq 1
cd "$GITHUB_WORKSPACE"
echo "7dbe5ba167c91a0e825e5b4247a27100a18b1ed4223878f854e9904c5574b500  tests/robot-stability/run.sh" | sha256sum --check
# Reuse the reviewed and pinned preparation only. No old suites run.
source <(sed -n '1,46p' tests/robot-stability/run.sh)
echo "ce866738ee1b0fb4a452d89e0049376529162d2481a8032b535f71106fa9786d  turns.rs" | sha256sum --check
echo "2dc22cd43283831df4e61b014d67eb2583a41478fdbedb14a5bf0ac80375aab2  select_worker.py" | sha256sum --check
sha256sum turns.rs select_worker.py
python3 -I -B select_worker.py
sha256sum selected_worker.rs > "$out/proof.sha256"
if [[ "$1" == "checked" ]]; then
    r=(rustc --edition=2021 -C opt-level=0 -C overflow-checks=on -C debug-assertions=yes)
fi
root="$source_dir/sdk/m2_gguf/src/lib.rs"
"${r[@]}" --crate-type rlib --crate-name aios_gguf "$root" -o "$out/libaios_gguf.rlib"
"${r[@]}" --crate-type rlib --crate-name aios_bus "$source_dir/sdk/bus/src/lib.rs" -o "$out/libaios_bus.rlib"
"${r[@]}" --test -Dwarnings turns.rs --extern aios_gguf="$out/libaios_gguf.rlib" \
    --extern aios_bus="$out/libaios_bus.rlib" -o "$out/turns"
status=0
timeout 130 "$out/turns" --nocapture --test-threads=1 > "$out/results" 2>&1 || status=$?
cat "$out/results"
sha256sum --check "$out/proof.sha256"
check_inputs
echo "752 inputs verified after $1"
grep -E '^NATIVE ' "$out/results" >> "$GITHUB_STEP_SUMMARY"
test "$status" = 0
grep -Fx 'M2_VERIFIED' "$out/results"
grep -F 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out' "$out/results"
