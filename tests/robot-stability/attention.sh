#!/usr/bin/env bash
set -euo pipefail
umask 077
case "${1-}" in
  attention-debug|attention-release) ;;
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
echo "1ee378e9373c9d819ee0c0460895501a6571246075a722279ee7b7136d3ba4c9  attention.rs" | sha256sum --check
sha256sum selected_disk.rs attention.rs > "$out/disk.sha256"
if [[ "$1" == attention-debug ]]; then
    r=(rustc --edition=2021 -C opt-level=0 -C overflow-checks=on -C debug-assertions=yes)
else
    r=(rustc --edition=2021 -O -C overflow-checks=off -C debug-assertions=no)
fi
"${r[@]}" --crate-name aios_gguf --crate-type rlib "$source_dir/sdk/m2_gguf/src/lib.rs" -o "$out/libaios_gguf.rlib"
"${r[@]}" --crate-name aios_bus --crate-type rlib "$source_dir/sdk/bus/src/lib.rs" -o "$out/libaios_bus.rlib"
"${r[@]}" -Dwarnings attention.rs --extern aios_gguf="$out/libaios_gguf.rlib" --extern aios_bus="$out/libaios_bus.rlib" -o "$out/attention"
rc=0
timeout 90 "$out/attention" verify > "$out/result" 2>&1 || rc=$?
head -10 "$out/result"
sha256sum --check "$out/disk.sha256"
check_inputs
if [[ "$rc" != 0 ]]; then echo "752 inputs verified after $1"; exit "$rc"; fi
grep -F 'ATTENTION pairs=3721 correct=[1830, 61, 1830]' "$out/result" >> "$GITHUB_STEP_SUMMARY"
printf '1 8 7 ok\n2 8 9 bad\n3 8 9 ok\n4 8 8 ok\n' | timeout 5 "$out/attention" sample > "$out/lines"
printf 'ATTENTION_READY\n1 left\n2 invalid\n3 right\n4 same\n' | cmp - "$out/lines"
check_inputs
echo "752 inputs verified after $1"
echo ATTENTION_STREAM_OK
