#!/usr/bin/env bash
set -euo pipefail
umask 077
case "${1-}" in
  fresh-debug|fresh-release) ;;
  *) exit 1 ;;
esac
test "$#" -eq 1
cd "$GITHUB_WORKSPACE"
echo "c2beaf70888ebe91aafe77412ec6d05c11c5add380f99b38983eadf2715a5623  tests/robot-stability/run.sh" | sha256sum --check
source <(sed -n '1,51p' tests/robot-stability/run.sh)
echo "38b5b89bf644af332b375e16b5259a494370e24f0fd19b09553ada4e2b367d0f  freshness.rs" | sha256sum --check
echo "8523a45520f634199d69bf5045540f9f6265f49dacd041212d7f5113fa9051b7  select_freshness.py" | sha256sum --check
echo "a58f5e7f52d7ed75e0994e9f12db04c67d4c784458727d10c9df1c53e695a8ba  turns.sh" | sha256sum --check
# Use only the verified input hashes from the existing worker suite.
source <(sed -n '13,17p' turns.sh)
python3 -I -B select_worker.py
target=$(sha256sum revision-f/source/user/m2_llm_worker/src/main.rs | cut -d' ' -f1)
python3 -I -B select_freshness.py "$target"
sha256sum selected_worker.rs arrival.rs fresh_turns.rs freshness.rs > "$out/fresh.sha256"
if [[ "$1" == fresh-debug ]]; then
    r=(rustc --edition=2021 -C opt-level=0 -C overflow-checks=on -C debug-assertions=yes)
else
    r=(rustc --edition=2021 -O -C overflow-checks=off -C debug-assertions=no)
fi
"${r[@]}" --crate-type rlib --crate-name aios_gguf "$source_dir/sdk/m2_gguf/src/lib.rs" -o "$out/libaios_gguf.rlib"
"${r[@]}" --crate-type rlib --crate-name aios_bus "$source_dir/sdk/bus/src/lib.rs" -o "$out/libaios_bus.rlib"
"${r[@]}" -Dwarnings --test freshness.rs --extern aios_gguf="$out/libaios_gguf.rlib" --extern aios_bus="$out/libaios_bus.rlib" -o "$out/fresh"
rc=0
timeout 140 "$out/fresh" --nocapture --test-threads=1 > "$out/result" 2>&1 || rc=$?
head -40 "$out/result"
sha256sum --check "$out/fresh.sha256"
check_inputs
echo "752 inputs verified after $1"
if [[ "$rc" != 0 ]]; then exit "$rc"; fi
grep -Fx 'NATIVE pairs=1120 completed=1120 stranded=0 old_overflow=240 prefill=0 decode=0 partial=0 recovered=240 second_changed=0' "$out/result"
grep -Fx 'M2_VERIFIED' "$out/result"
grep -Fx 'ENVELOPE_OK' "$out/result"
grep -F 'test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out' "$out/result"
grep -E 'ENVELOPE good=|^NATIVE ' "$out/result" >> "$GITHUB_STEP_SUMMARY"
