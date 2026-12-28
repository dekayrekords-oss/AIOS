#!/usr/bin/env bash
set -euo pipefail
umask 077
case "${1-}" in
  bgr|rgb|bgra) ;;
  *) exit 1 ;;
esac
test "$#" -eq 1
cd "$GITHUB_WORKSPACE"
echo "c2beaf70888ebe91aafe77412ec6d05c11c5add380f99b38983eadf2715a5623  tests/robot-stability/run.sh" | sha256sum --check
# Reuse the reviewed and pinned preparation only. No old suites run.
source <(sed -n '1,46p' tests/robot-stability/run.sh)
echo "d34be76b7e2a3cf5770583bec80da408d2f7b09d59e31bd3ff77725eb665232b  panel.rs" | sha256sum --check
echo "2e1f30b8d14557f2a8c6911ff9bc87a82982ef0afaccffec722b1745b31fdf26  revision-f/checks/check.rs" | sha256sum --check
sha256sum panel.rs revision-f/source/kernel/src/desktop/{robot_paint,vision_feed,scanout}.rs
train
compile_libs
(set -C; cat "$build/checks/check.rs" panel.rs > "$build/checks/panel_ci.rs")
"${r[@]}" --crate-type rlib --crate-name aios_text_render "$source_dir/desktop/text/src/lib.rs" -o "$out/libaios_text_render.rlib"
"${r[@]}" --crate-type rlib --crate-name aios_ps2kbd "$source_dir/drivers/ps2kbd/src/lib.rs" \
    --extern aios_text_render="$out/libaios_text_render.rlib" -o "$out/libaios_ps2kbd.rlib"
"${r[@]}" -Dwarnings --test "$build/checks/panel_ci.rs" -L dependency="$out" \
    --extern aios_bus="$out/libaios_bus.rlib" --extern m1_infer="$out/libm1_infer.rlib" \
    --extern aios_text_render="$out/libaios_text_render.rlib" \
    --extern aios_ps2kbd="$out/libaios_ps2kbd.rlib" -o "$out/panel"
export FORMAT="$1"
timeout 85 "$out/panel" --test-threads=1 --exact end_to_end::frames_survive_worker_and_page_loss --nocapture | tee "$out/panel.log"
grep -Fx 'PANEL_VERIFIED' "$out/panel.log"
grep -F 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured;' "$out/panel.log"
grep -F 'PIPELINE steps=1500 ' "$out/panel.log"
grep -F "FRAMES format=$1 " "$out/panel.log"
grep -E '^(PIPELINE |.*FRAMES format=)' "$out/panel.log" >> "$GITHUB_STEP_SUMMARY"
check_inputs
echo "752 inputs verified after $1"
