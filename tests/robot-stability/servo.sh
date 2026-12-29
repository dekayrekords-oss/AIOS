#!/usr/bin/env bash
set -euo pipefail
umask 077
case "${1-}" in
  servo|repeat1|repeat2|repeat3) ;;
  *) exit 1 ;;
esac
profile=()
mode=()
if [[ "$#" == 2 && "$1" == servo && "$2" == watch ]]; then
    profile=(--cfg servo_minute --cfg servo_complete --cfg servo_watch)
    mode=(complete)
elif [[ "$#" == 2 && "$1" == servo && "$2" == longwatch ]]; then
    profile=(--cfg servo_soak --cfg servo_complete --cfg servo_watch)
    mode=(soak)
elif [[ "$#" == 2 && "$1" == servo && "$2" == minute ]]; then
    profile=(--cfg servo_minute)
    mode=(minute)
elif [[ "$#" == 2 && "$1" == servo && ( "$2" == complete || "$2" == pair ) ]]; then
    profile=(--cfg servo_minute --cfg servo_complete)
    mode=(complete)
elif [[ "$#" == 2 && "$1" == servo && "$2" == soak ]]; then
    profile=(--cfg servo_soak --cfg servo_complete)
    mode=(soak)
else
    test "$#" -eq 1
fi
cd "$GITHUB_WORKSPACE"
echo "c2beaf70888ebe91aafe77412ec6d05c11c5add380f99b38983eadf2715a5623  tests/robot-stability/run.sh" | sha256sum --check
source <(sed -n '1,51p' tests/robot-stability/run.sh)
echo "54c327d0630ca7aed0836d059025b8373659ffad114e4b747d44bc09d5254b50  servo.rs" | sha256sum --check
echo "d3a78ca3e5a0cd93fcb15c57f7c59b2c9b22dd91ede4b69db9668c79309c4fe0  servo_infer.rs" | sha256sum --check
echo "4e70a97a2b15a0a56f6a14ddfae936cb65a685854b903b66b74625eeec0929b8  servo_host.rs" | sha256sum --check
echo "19f385f8e68a4c324e27d8c1a48e617a319b71060de8e83e8395a4c73668e2d0  servo_check.py" | sha256sum --check
echo "c087a3bf5c47a139ed7f0fa8232459368a39de72854f71d87171b5166aa5eac1  servo_lanes.py" | sha256sum --check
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
    lanes=("${mode[@]}")
    if [[ "${2-}" == pair ]]; then lanes=(pair); fi
    if [[ "${2-}" == watch || "${2-}" == longwatch ]]; then
        lanes=("$2")
        echo "WATCH_SETTLE seconds=36 before_survey=true"
        sleep 36
    fi
    python3 -I -B "$work/servo_lanes.py" "$out/servo" "${lanes[@]}"
    protected=(servo-{control,window,eyes,brain}.bin)
    if [[ "${mode[0]-}" == complete || "${mode[0]-}" == soak ]]; then
        protected+=(servo-report.bin)
    fi
    (set -C; sha256sum "${protected[@]}" > servo-retired.sha256)
    python3 -I -B "$work/servo_check.py" "${mode[@]}" | tee "$out/servo.log"
    if [[ "${mode[0]-}" == complete || "${mode[0]-}" == soak ]]; then
        sha256sum --check --quiet servo-retired.sha256
        timeout 180 "$out/servo" --verify-retired | tee -a "$out/servo.log"
        grep -Eq '^M1_REPLAY .* refused=16 retired=true$' "$out/servo.log"
    fi
    sha256sum --check --quiet servo-retired.sha256
    echo "SERVO_RETIRED unchanged=${#protected[@]}"
)
sha256sum --check --quiet "$out/servo-bind"
check_inputs
echo "752 inputs verified after $1"
grep -E '^(SERVO_GRID |SPACING_NS |SERVO_OVERLAP |SERVO_POLICY |SERVO_REPORT_GRID |SERVO_PASS |M1_REPLAY )' "$out/servo.log" >> "$GITHUB_STEP_SUMMARY"
