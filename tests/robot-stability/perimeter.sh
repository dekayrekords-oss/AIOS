#!/usr/bin/env bash
set -euo pipefail
umask 077
case "${1-}" in
  perimeter-debug|perimeter-release) ;;
  *) exit 1 ;;
esac
test "$#" -eq 1
cd "$GITHUB_WORKSPACE"
echo "c2beaf70888ebe91aafe77412ec6d05c11c5add380f99b38983eadf2715a5623  tests/robot-stability/run.sh" | sha256sum --check
source <(sed -n '1,51p' tests/robot-stability/run.sh)
echo "9eaecc0668e119874ccf782af0140962ae2c8421e059d602e2c2d36f09e2f891  perimeter.rs" | sha256sum --check
echo "bfc8aea0fefbb5ad606176168686aacea173a619c48d6bc77fa7ea431a64ca4c  fixtures.py" | sha256sum --check
echo "2e1f30b8d14557f2a8c6911ff9bc87a82982ef0afaccffec722b1745b31fdf26  revision-f/checks/check.rs" | sha256sum --check
train
if [[ "$1" == perimeter-debug ]]; then
    r=(rustc --edition=2021 -C opt-level=0 -C overflow-checks=on -C debug-assertions=yes)
else
    r=(rustc --edition=2021 -O -C overflow-checks=off -C debug-assertions=no)
fi
compile_libs
test ! -e "$build/checks/with_perimeter.rs"
cat "$build/checks/check.rs" perimeter.rs > "$build/checks/with_perimeter.rs"
sha256sum perimeter.rs "$build/checks/with_perimeter.rs" "$source_dir/user/shared/vision_model.bin" "$source_dir/kernel/src/desktop/vision_views.bin" > "$out/margin.sha256"
"${r[@]}" --crate-type rlib --crate-name aios_text_render "$source_dir/desktop/text/src/lib.rs" -o "$out/libaios_text_render.rlib"
"${r[@]}" --crate-type rlib --crate-name aios_ps2kbd "$source_dir/drivers/ps2kbd/src/lib.rs" \
    --extern aios_text_render="$out/libaios_text_render.rlib" -o "$out/libaios_ps2kbd.rlib"
"${r[@]}" -Dwarnings --test "$build/checks/with_perimeter.rs" -L dependency="$out" \
    --extern aios_bus="$out/libaios_bus.rlib" --extern m1_infer="$out/libm1_infer.rlib" \
    --extern aios_text_render="$out/libaios_text_render.rlib" \
    --extern aios_ps2kbd="$out/libaios_ps2kbd.rlib" -o "$out/perimeter"
rc=0
timeout 180 "$out/perimeter" --exact vehicle_clearance_includes_the_dark_edges --nocapture --test-threads=1 > "$out/result" 2>&1 || rc=$?
head -22 "$out/result"
sha256sum --check "$out/margin.sha256"
check_inputs
echo "752 inputs verified after $1"
if [[ "$rc" != 0 ]]; then exit "$rc"; fi
grep -F 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured;' "$out/result"
grep -F 'PERIMETER trials=2880 clean=17280 altered=8640 permits=[0, 0, 0] center_permits=0 early=[0, 0, 0] held_until_fresh=2880' "$out/result" >> "$GITHUB_STEP_SUMMARY"
