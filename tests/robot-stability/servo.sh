#!/usr/bin/env bash
set -euo pipefail
umask 077
case "${1-}" in
  servo|repeat1|repeat2|repeat3) ;;
  *) exit 1 ;;
esac
profile=()
mode=()
if [[ "$#" == 2 && "$1" == servo && "$2" == minute ]]; then
    profile=(--cfg servo_minute)
    mode=(minute)
elif [[ "$#" == 2 && "$1" == servo && "$2" == complete ]]; then
    profile=(--cfg servo_minute --cfg servo_complete)
    mode=(complete)
else
    test "$#" -eq 1
fi
cd "$GITHUB_WORKSPACE"
echo "c2beaf70888ebe91aafe77412ec6d05c11c5add380f99b38983eadf2715a5623  tests/robot-stability/run.sh" | sha256sum --check
source <(sed -n '1,51p' tests/robot-stability/run.sh)
echo "5d9256d52ff4fe09eac8ad07693cb601c808aff6f043f97b12c24793c8c3eb0f  servo.rs" | sha256sum --check
echo "75d6d62f0d935a934a24d2d640df580f85051e19c275e830e79c8d6362fba4a1  servo_infer.rs" | sha256sum --check
echo "1fcd09f80bc1b20b98de2a69393b1ca8d6aaf49023bdf94d3515e3b2eb34eacd  servo_host.rs" | sha256sum --check
echo "5840e0fd0cd34b4da0d5bd536314af73dc4884d9de0fbef3c6b8d2cff611c03f  servo_check.py" | sha256sum --check
echo "619b05df8369cfe0bf239682c322977c952219295a82e53f8553338c6f0a9037  servo_lanes.py" | sha256sum --check
echo "bfc8aea0fefbb5ad606176168686aacea173a619c48d6bc77fa7ea431a64ca4c  fixtures.py" | sha256sum --check
echo "2e1f30b8d14557f2a8c6911ff9bc87a82982ef0afaccffec722b1745b31fdf26  revision-f/checks/check.rs" | sha256sum --check
echo "98fd0c3348b84151601e04b9302858ded74301ee9ff3b76a359c8d7333bd6041  $source_dir/sdk/m1_infer/weights.bin" | sha256sum --check
train
echo "bb99415fb608103f26834c74dd506599360e7a2540cd64843f762077a14da92a  $source_dir/user/shared/vision_model.bin" | sha256sum --check
echo "36821baa22d6703dcd767115db2fb49227bd3ae4fca9a3009b9abb8bce728159  $source_dir/kernel/src/desktop/vision_views.bin" | sha256sum --check
compile_libs
sha256sum servo*.rs servo*.py "$source_dir/sdk/m1_infer/weights.bin" "$source_dir/user/shared/vision_model.bin" "$source_dir/kernel/src/desktop/vision_views.bin" > "$out/servo-bind"
args=(-L dependency="$out" --extern aios_bus="$out/libaios_bus.rlib" --extern m1_infer="$out/libm1_infer.rlib")
"${r[@]}" -Dwarnings "${args[@]}" "${profile[@]}" servo_host.rs -o "$out/servo"
sha256sum "$out/servo" >> "$out/servo-bind"
check_inputs
(
    cd "$out"
    python3 -I -B "$work/servo_lanes.py" "$out/servo" "${mode[@]}"
    python3 -I -B "$work/servo_check.py" "${mode[@]}" | tee "$out/servo.log"
)
sha256sum --check --quiet "$out/servo-bind"
check_inputs
echo "752 inputs verified after $1"
grep -E '^(SERVO_GRID |SPACING_NS |SERVO_OVERLAP |SERVO_POLICY |SERVO_REPORT_GRID |SERVO_PASS )' "$out/servo.log" >> "$GITHUB_STEP_SUMMARY"
