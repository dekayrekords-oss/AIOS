#!/usr/bin/env bash
set -euo pipefail
umask 077
case "${1-}" in
  queue-debug|queue-release) ;;
  *) exit 1 ;;
esac
test "$#" -eq 1
cd "$GITHUB_WORKSPACE"
echo "c2beaf70888ebe91aafe77412ec6d05c11c5add380f99b38983eadf2715a5623  tests/robot-stability/run.sh" | sha256sum --check
source <(sed -n '1,51p' tests/robot-stability/run.sh)
echo "414113583bc52bacbd501aa02f7b429c092159f513104f26d93500175698211f  queue.rs" | sha256sum --check
echo "8e9f8f532af5c24ad882a798d6e01709d204f320914d14b48fb5d6030afb20e7  select_queue.py" | sha256sum --check
target=$(sha256sum revision-f/source/user/m2_llm_worker/src/main.rs | cut -d' ' -f1)
grep -Fx "$target  revision-f/source/user/m2_llm_worker/src/main.rs" inputs.sha256
python3 -I -B select_queue.py "$target"
sha256sum native_queue.rs queue.rs > "$out/queue.sha256"
if [[ "$1" == queue-debug ]]; then
    r=(rustc --edition=2021 -C opt-level=0 -C overflow-checks=on -C debug-assertions=yes)
else
    r=(rustc --edition=2021 -O -C overflow-checks=off -C debug-assertions=no)
fi
"${r[@]}" --crate-type rlib --crate-name aios_gguf "$source_dir/sdk/m2_gguf/src/lib.rs" -o "$out/libaios_gguf.rlib"
"${r[@]}" --crate-type rlib --crate-name aios_bus "$source_dir/sdk/bus/src/lib.rs" -o "$out/libaios_bus.rlib"
"${r[@]}" -Dwarnings queue.rs --extern aios_gguf="$out/libaios_gguf.rlib" --extern aios_bus="$out/libaios_bus.rlib" -o "$out/queue"
rc=0
timeout 90 "$out/queue" > "$out/result" 2>&1 || rc=$?
head -15 "$out/result"
sha256sum --check "$out/queue.sha256"
check_inputs
echo "752 inputs verified after $1"
if [[ "$rc" != 0 ]]; then exit "$rc"; fi
grep -Fx 'ADMISSION_OK' "$out/result"
grep '^ADMISSION trials=' "$out/result" >> "$GITHUB_STEP_SUMMARY"
