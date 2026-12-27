#!/usr/bin/env bash
set -euo pipefail
umask 077
case "${1-}" in
  memory-debug|memory-release) ;;
  *) exit 1 ;;
esac
test "$#" -eq 1
cd "$GITHUB_WORKSPACE"
echo "7dbe5ba167c91a0e825e5b4247a27100a18b1ed4223878f854e9904c5574b500  tests/robot-stability/run.sh" | sha256sum --check
# Reuse the reviewed and pinned preparation only. No old suites run.
source <(sed -n '1,51p' tests/robot-stability/run.sh)
echo "72798301090adff6856bf574032e9ed511439a13c44ade7b6107c3c6ff65eb17  admit.rs" | sha256sum --check
echo "0e3dc2ce74836a3f32ab065a4e3b4e2cfa637c007d66bf1a784050b2b9d9a51f  disk.py" | sha256sum --check
echo "409e3bddd98628a4264a2b6cd75c08bc750d6e3b576303f06f2e8446ac30c3e2  revision-f/source/sdk/m2_gguf/src/model.rs" | sha256sum --check
target=$(sha256sum revision-f/source/user/m2_llm_worker/src/main.rs | cut -d' ' -f1)
grep -Fx "$target  revision-f/source/user/m2_llm_worker/src/main.rs" inputs.sha256
python3 -I -B disk.py "$target"
sha256sum selected_disk.rs > "$out/disk.sha256"
if [[ "$1" == memory-debug ]]; then
    r=(rustc --edition=2021 -C opt-level=0 -C overflow-checks=on -C debug-assertions=yes)
else
    r=(rustc --edition=2021 -O -C overflow-checks=off -C debug-assertions=no)
fi
"${r[@]}" --crate-name aios_gguf --crate-type rlib "$source_dir/sdk/m2_gguf/src/lib.rs" -o "$out/libaios_gguf.rlib"
"${r[@]}" --crate-name aios_bus --crate-type rlib "$source_dir/sdk/bus/src/lib.rs" -o "$out/libaios_bus.rlib"
"${r[@]}" --test -Dwarnings admit.rs --extern aios_gguf="$out/libaios_gguf.rlib" --extern aios_bus="$out/libaios_bus.rlib" -o "$out/admit"
rc=0
timeout 120 "$out/admit" --nocapture --test-threads=1 > "$out/result" 2>&1 || rc=$?
grep -E '^(SIZING |BUDGET |test result: |error|FAIL)' "$out/result" | tee -a "$GITHUB_STEP_SUMMARY" || true
if [[ "$rc" != 0 ]]; then
    head -10 "$out/result"
    tail -17 "$out/result"
fi
sha256sum --check "$out/disk.sha256"
check_inputs
echo "752 inputs verified after $1"
test "$rc" = 0
grep -Fx 'SIZING models=72 requests=216 good=48 exact=12 refused=168 panic=0 wrong=0 recovery=ok' "$out/result"
grep -F 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out' "$out/result"
