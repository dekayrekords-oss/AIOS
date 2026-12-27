#!/usr/bin/env bash
set -euo pipefail
umask 077
case "${1-}" in
  bounds-debug|bounds-release|library|kernel|worker-checked|worker-optimized) ;;
  *) exit 1 ;;
esac
test "$#" -eq 1
cd "$GITHUB_WORKSPACE"
echo "7dbe5ba167c91a0e825e5b4247a27100a18b1ed4223878f854e9904c5574b500  tests/robot-stability/run.sh" | sha256sum --check
# Reuse the reviewed and pinned preparation only. No old suites run.
source <(sed -n '1,51p' tests/robot-stability/run.sh)
echo "d2cabe48cc911aab34098d28d6ac4b95b6c58385f8aa8c15a68133e306541f42  limits.rs" | sha256sum --check
echo "eca5e00a94014c921a8dcc603a81674752470e50cfa76bc7203ac0d9063630e6  turns.sh" | sha256sum --check
sha256sum limits.rs revision-f/source/sdk/m2_gguf/src/model.rs
if [[ "$1" == "bounds-debug" ]]; then
    r=(rustc --edition=2021 -C opt-level=0 -C overflow-checks=on -C debug-assertions=yes)
elif [[ "$1" == "bounds-release" ]]; then
    r=(rustc --edition=2021 -O -C overflow-checks=off -C debug-assertions=no)
else
    # Run the unchanged two-turn integration and UEFI cross-build entrypoint.
    cd "$GITHUB_WORKSPACE"
    bash tests/robot-stability/turns.sh "${1#worker-}"
    cd "$work"
    check_inputs
    echo "752 inputs verified after $1"
    exit 0
fi
"${r[@]}" --crate-name aios_gguf --crate-type rlib "$source_dir/sdk/m2_gguf/src/lib.rs" -o "$out/libaios_gguf.rlib"
"${r[@]}" --test -Dwarnings limits.rs --extern aios_gguf="$out/libaios_gguf.rlib" -o "$out/bounds"
rc=0
timeout 90 "$out/bounds" --nocapture --test-threads=1 > "$out/result" 2>&1 || rc=$?
grep -E '^(REFUSAL |ROTATION |test result: |error|FAIL)' "$out/result" | tee -a "$GITHUB_STEP_SUMMARY" || true
if [[ "$rc" != 0 ]]; then
    head -12 "$out/result"
    tail -16 "$out/result"
fi
check_inputs
echo "752 inputs verified after $1"
test "$rc" = 0
test "$(grep -Ec '^REFUSAL [A-Za-z]+ cases=48 failures=0 changed=0 panics=0 wrong_error=0 divergence=0$' "$out/result")" = 6
grep -Fx 'ROTATION checks=64 failures=0' "$out/result"
grep -F 'test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out' "$out/result"
