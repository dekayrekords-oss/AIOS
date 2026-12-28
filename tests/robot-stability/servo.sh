#!/usr/bin/env bash
set -euo pipefail
umask 077
case "${1-}" in
  servo|repeat1|repeat2|repeat3) ;;
  *) exit 1 ;;
esac
test "$#" -eq 1
cd "$GITHUB_WORKSPACE"
echo "c2beaf70888ebe91aafe77412ec6d05c11c5add380f99b38983eadf2715a5623  tests/robot-stability/run.sh" | sha256sum --check
source <(sed -n '1,51p' tests/robot-stability/run.sh)
echo "228cd9b88523690d66ba62f432197bdab5b9a9460967c94ce4ac68caa057b365  servo.rs" | sha256sum --check
echo "75d6d62f0d935a934a24d2d640df580f85051e19c275e830e79c8d6362fba4a1  servo_infer.rs" | sha256sum --check
echo "afafb8bf0632b3ec2f7d9b2364dd7603bb153e9b2effddc9f9e67ebe440b51de  servo_host.rs" | sha256sum --check
echo "b050e8f6671c6c6617e1934a523c864060380a7b61eaebb26b5a138d45f3a23b  servo_check.py" | sha256sum --check
echo "96ebc32f49f5b99497aa12f3a76dbb71b3740131bd256995662b9b704b2a3763  servo_lanes.py" | sha256sum --check
echo "bfc8aea0fefbb5ad606176168686aacea173a619c48d6bc77fa7ea431a64ca4c  fixtures.py" | sha256sum --check
echo "2e1f30b8d14557f2a8c6911ff9bc87a82982ef0afaccffec722b1745b31fdf26  revision-f/checks/check.rs" | sha256sum --check
echo "98fd0c3348b84151601e04b9302858ded74301ee9ff3b76a359c8d7333bd6041  $source_dir/sdk/m1_infer/weights.bin" | sha256sum --check
train
echo "bb99415fb608103f26834c74dd506599360e7a2540cd64843f762077a14da92a  $source_dir/user/shared/vision_model.bin" | sha256sum --check
echo "36821baa22d6703dcd767115db2fb49227bd3ae4fca9a3009b9abb8bce728159  $source_dir/kernel/src/desktop/vision_views.bin" | sha256sum --check
compile_libs
sha256sum servo*.rs servo*.py "$source_dir/sdk/m1_infer/weights.bin" "$source_dir/user/shared/vision_model.bin" "$source_dir/kernel/src/desktop/vision_views.bin" > "$out/servo-bind"
args=(-L dependency="$out" --extern aios_bus="$out/libaios_bus.rlib" --extern m1_infer="$out/libm1_infer.rlib")
"${r[@]}" -Dwarnings "${args[@]}" servo_host.rs -o "$out/servo"
sha256sum "$out/servo" >> "$out/servo-bind"
check_inputs
(
    cd "$out"
    python3 -I -B "$work/servo_lanes.py" "$out/servo"
    python3 -I -B "$work/servo_check.py" | tee "$out/servo.log"
)
sha256sum --check --quiet "$out/servo-bind"
check_inputs
echo "752 inputs verified after $1"
grep -E '^(SERVO_GRID |SPACING_NS |SERVO_OVERLAP |SERVO_POLICY |SERVO_PASS )' "$out/servo.log" >> "$GITHUB_STEP_SUMMARY"
