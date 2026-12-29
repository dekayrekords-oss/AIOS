#!/usr/bin/env bash
set -euo pipefail
umask 077
case "${1-}" in
  bgr|rgb|bgra|servo-profile) ;;
  *) exit 1 ;;
esac
test "$#" -eq 1
cd "$GITHUB_WORKSPACE"
echo "c2beaf70888ebe91aafe77412ec6d05c11c5add380f99b38983eadf2715a5623  tests/robot-stability/run.sh" | sha256sum --check
# Reuse the reviewed and pinned preparation only. No old suites run.
source <(sed -n '1,46p' tests/robot-stability/run.sh)
echo "26be6edfb4698ce247b3f2becbfe1ac6cbac5ba2e27fbc5338a57ade524fd6c9  panel.rs" | sha256sum --check
echo "47049337f141b882f75b5813f6bce95f7d5e3c4ad60787f7964ae50cb5d10a44  servo_infer.rs" | sha256sum --check
echo "98fd0c3348b84151601e04b9302858ded74301ee9ff3b76a359c8d7333bd6041  $source_dir/sdk/m1_infer/weights.bin" | sha256sum --check
echo "2e1f30b8d14557f2a8c6911ff9bc87a82982ef0afaccffec722b1745b31fdf26  revision-f/checks/check.rs" | sha256sum --check
sha256sum panel.rs revision-f/source/kernel/src/desktop/{robot_paint,vision_feed,scanout}.rs
train
compile_libs
(set -C; sed -n '/^\/\/ classifier preflight begin$/,/^\/\/ classifier preflight end$/p' \
    "$source_dir/user/m1_ai_worker/src/vision.rs" > "$build/checks/classifier_preflight.rs")
test -s "$build/checks/classifier_preflight.rs"
(set -C; cat "$build/checks/check.rs" panel.rs > "$build/checks/panel_ci.rs")
"${r[@]}" --crate-type rlib --crate-name aios_text_render "$source_dir/desktop/text/src/lib.rs" -o "$out/libaios_text_render.rlib"
"${r[@]}" --crate-type rlib --crate-name aios_ps2kbd "$source_dir/drivers/ps2kbd/src/lib.rs" \
    --extern aios_text_render="$out/libaios_text_render.rlib" -o "$out/libaios_ps2kbd.rlib"
"${r[@]}" -Dwarnings --test "$build/checks/panel_ci.rs" -L dependency="$out" \
    --extern aios_bus="$out/libaios_bus.rlib" --extern m1_infer="$out/libm1_infer.rlib" \
    --extern aios_text_render="$out/libaios_text_render.rlib" \
    --extern aios_ps2kbd="$out/libaios_ps2kbd.rlib" -o "$out/panel"
if [[ "$1" == servo-profile ]]; then
  timeout 20 "$out/panel" --test-threads=1 --exact servo_capture_requires_exact_opt_in_and_preserves_default \
    camera_boot::calibrated_startup_is_scratch_only \
    camera_boot::bad_calibration_and_false_clear_withhold_readiness | tee "$out/profile.log"
  grep -Fx 'test servo_capture_requires_exact_opt_in_and_preserves_default ... ok' "$out/profile.log"
  grep -Fx 'test camera_boot::calibrated_startup_is_scratch_only ... ok' "$out/profile.log"
  grep -Fx 'test camera_boot::bad_calibration_and_false_clear_withhold_readiness ... ok' "$out/profile.log"
  grep -F 'test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured;' "$out/profile.log"
  timeout 20 "$out/panel" --test-threads=1 --exact retained_header_matches_full_camera_and_retries | tee "$out/header.log"
  grep -Fx 'test retained_header_matches_full_camera_and_retries ... ok' "$out/header.log"
  grep -F 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured;' "$out/header.log"
  # The same freestanding integer implementation, with and without
  # overflow checking. Every output must match the original SDK exactly.
  rustc --edition=2021 -O -C overflow-checks=off -Dwarnings --test "$build/checks/panel_ci.rs" \
    -L dependency="$out" --extern aios_bus="$out/libaios_bus.rlib" --extern m1_infer="$out/libm1_infer.rlib" \
    --extern aios_text_render="$out/libaios_text_render.rlib" \
    --extern aios_ps2kbd="$out/libaios_ps2kbd.rlib" -o "$out/panel-fast"
  for variant in panel panel-fast; do
    timeout 20 "$out/$variant" --test-threads=1 --exact camera_credit_requires_uncovered_pixels | tee "$out/$variant-visible.log"
    grep -Fx 'test camera_credit_requires_uncovered_pixels ... ok' "$out/$variant-visible.log"
    grep -F 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured;' "$out/$variant-visible.log"
    timeout 50 "$out/$variant" --test-threads=1 --nocapture servo_infer::dense:: | tee "$out/$variant-model.log"
    grep -Fq 'test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured;' "$out/$variant-model.log"
    grep -Fq 'MODEL_CODES rows=1024 triples=86016 distinct=753 bytes=454656' "$out/$variant-model.log"
    grep -Fq 'MODEL_LANES extremes=729 mixed=8192' "$out/$variant-model.log"
    grep -Fq 'MODEL_VECTORS cases=771 hidden=1024 outputs=4' "$out/$variant-model.log"
    grep -Fq 'MODEL_PROPOSALS cases=256' "$out/$variant-model.log"
    echo "MODEL_MATCH $variant triples=86016 vectors=771 proposals=256"
    timeout 50 "$out/$variant" --test-threads=1 --nocapture servo_infer::row_delta:: | tee "$out/$variant-row.log"
    grep -Fq 'test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured;' "$out/$variant-row.log"
    grep -Fq 'ROW_RECONSTRUCT bytes=266240 entries=4064 table=28792' "$out/$variant-row.log"
    grep -Fq 'ROW_EQUAL cases=1027 signed=1024 hidden=1024 outputs=4' "$out/$variant-row.log"
    grep -Eq 'ROW_BENCH rounds=8 count=128 old_ns=[0-9]+ new_ns=[0-9]+ check=[0-9]+' "$out/$variant-row.log"
    echo "MODEL_ROW $variant entries=4064 table=28792 cases=1027"
    timeout 60 "$out/$variant" --test-threads=1 --nocapture wm::opaque_checks:: | tee "$out/$variant-opaque.log"
    grep -Fq 'test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured;' "$out/$variant-opaque.log"
    grep -Fq 'OPAQUE_MATCH total=1536 ' "$out/$variant-opaque.log"
    grep -Fq 'OPAQUE_CPU pixels=85432 ' "$out/$variant-opaque.log"
    echo "LAYER_MATCH $variant spans=1536 pixels=85432"
  done
  check_inputs
  echo "752 inputs verified after $1"
  exit 0
fi
export FORMAT="$1"
timeout 85 "$out/panel" --test-threads=1 --exact end_to_end::frames_survive_worker_and_page_loss --nocapture | tee "$out/panel.log"
grep -E '^PANEL_BANDS clients=1125 fresh=[0-9]+ cached=[0-9]+ changed=64592 original=97600$' "$out/panel.log"
grep -Fx 'PANEL_VERIFIED' "$out/panel.log"
grep -F 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured;' "$out/panel.log"
grep -F 'PIPELINE steps=1500 ' "$out/panel.log"
grep -F "FRAMES format=$1 " "$out/panel.log"
grep -E '^(PIPELINE |.*FRAMES format=)' "$out/panel.log" >> "$GITHUB_STEP_SUMMARY"
check_inputs
echo "752 inputs verified after $1"
