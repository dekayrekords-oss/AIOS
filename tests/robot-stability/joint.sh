#!/usr/bin/env bash
set -euo pipefail
umask 077
case "${1-}" in
  ordinary|full|retry) ;;
  *) exit 1 ;;
esac
test "$#" -eq 1
cd "$GITHUB_WORKSPACE"
echo "c2beaf70888ebe91aafe77412ec6d05c11c5add380f99b38983eadf2715a5623  tests/robot-stability/run.sh" | sha256sum --check
# Reuse the reviewed and pinned preparation only. No old suites run.
source <(sed -n '1,51p' tests/robot-stability/run.sh)
echo "72798301090adff6856bf574032e9ed511439a13c44ade7b6107c3c6ff65eb17  admit.rs" | sha256sum --check
echo "0e3dc2ce74836a3f32ab065a4e3b4e2cfa637c007d66bf1a784050b2b9d9a51f  disk.py" | sha256sum --check
echo "409e3bddd98628a4264a2b6cd75c08bc750d6e3b576303f06f2e8446ac30c3e2  revision-f/source/sdk/m2_gguf/src/model.rs" | sha256sum --check
target=$(sha256sum revision-f/source/user/m2_llm_worker/src/main.rs | cut -d' ' -f1)
grep -Fx "$target  revision-f/source/user/m2_llm_worker/src/main.rs" inputs.sha256
python3 -I -B disk.py "$target"
sha256sum selected_disk.rs > "$out/disk.sha256"
echo "73ad5ab3c47a94fb5398874aa0bbc1230e0c65f8134734fef3806a27ea26f297  revision-f/source/user/m2_llm_worker/src/main.rs" | sha256sum --check
echo "e17a3293b297d2d394cdaf6a827df6f0942db5b10a05a4a0a42d3c4776f85232  join.py" | sha256sum --check
python3 -I -B join.py
sha256sum measured.rs joint.rs parallel.rs admit.rs > "$out/test.sha256"
train
compile_libs
"${r[@]}" --crate-name aios_gguf --crate-type rlib "$source_dir/sdk/m2_gguf/src/lib.rs" -o "$out/libaios_gguf.rlib"
"${r[@]}" --test -Dwarnings measured.rs --extern aios_gguf="$out/libaios_gguf.rlib" --extern aios_bus="$out/libaios_bus.rlib" --extern m1_infer="$out/libm1_infer.rlib" -o "$out/run"
export JOINT="$1"
rc=0
timeout 70 "$out/run" --exact concurrent_paths --nocapture --test-threads=1 > "$out/result" 2>&1 || rc=$?
cat "$out/result"
sha256sum --check "$out/disk.sha256" "$out/test.sha256"
check_inputs
echo "752 inputs verified after $1"
test "$rc" = 0
grep -Fx 'CONCURRENT_OK' "$out/result"
grep -Fx 'JOINT_VERIFIED' "$out/result"
grep -F 'test result: ok. 1 passed; 0 failed; 0 ignored;' "$out/result"
grep -E '^(JOINT |GRID |STALL |POLICY |CROSSCHECK |STOP |PROGRESS |.*RUN releases=)' "$out/result" >> "$GITHUB_STEP_SUMMARY"
