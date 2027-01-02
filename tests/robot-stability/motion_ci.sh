#!/usr/bin/env bash
# Single public, read-only GitHub Linux job. No devices, privileged knobs,
# network installers, guest, launch retries or hardware interfaces.
set -euo pipefail
umask 077
profile=soak
duration=300
replay_limit=180
cfg=()
extra=()
if [[ "$#" = 1 && ( "$1" = hour || "$1" = two-hour ) ]]; then
    profile=$1
    duration=3600
    replay_limit=900
    cfg=(--cfg motion_endurance --cfg motion_hour --cfg motion_relief)
    extra=("$profile")
    injected=24
    starts=20001,500001,1000001,1500001,1999997,2500001,3000001,3599997
    if [[ "$profile" = two-hour ]]; then
        duration=7200
        replay_limit=1800
        cfg+=(--cfg motion_two_hour)
        injected=48
        starts=20001,500001,1000001,1500001,1999997,2500001,3000001,3599997,3620001,4100001,4600001,5100001,5599997,6100001,6600001,7199997
    fi
elif [[ "$#" = 1 && "$1" = endurance ]]; then
    profile=endurance
    duration=2000
    replay_limit=480
    cfg=(--cfg motion_endurance)
    extra=(endurance)
else
    test "$#" = 0
fi
test "$GITHUB_ACTIONS" = true
test "$GITHUB_EVENT_NAME" = workflow_dispatch
test "$GITHUB_REPOSITORY" = dekayrekords-oss/AIOS
test "$RUNNER_OS" = Linux
test "$(uname -m)" = x86_64
cd "$GITHUB_WORKSPACE"
test "$(git rev-parse HEAD)" = "$SOURCE_SHA"
git diff --exit-code HEAD --
export RUSTUP_TOOLCHAIN=1.98.0
test "$(rustc -V | cut -d' ' -f2)" = 1.98.0
project=tests/robot-stability
list="$GITHUB_WORKSPACE/$project/motion.sha256"
sha256sum -c --quiet "$list"
work=$(mktemp -d "$RUNNER_TEMP/meow-motion.XXXXXXXX")
out="$work/out"
mkdir "$out"
# Keep the revision-F camera and rail beside the current SDK and R3 clock.
# Only exact pinned files enter this separate test's disposable directory.
while read -r digest file; do
    [[ "$digest" =~ ^[a-f0-9]{64}$ && "$file" =~ ^[a-zA-Z0-9_./-]+$ && "$file" != *..* ]]
    test -f "$file" && test ! -L "$file" || exit 2
    case "$file" in
        tests/robot-stability/*) path=$(cut -d/ -f3- <<<"$file");;
        sdk/*|user/m1_rt_ctrl/src/timing.rs) path="revision-f/source/$file";;
        *) exit 2;;
    esac
    test ! -e "$work/$path"
    install -D -m 600 "$file" "$work/$path"
    printf '%s  %s\n' "$digest" "$path" >> "$out/source.sha256"
done < "$list"

cd "$work"
sha256sum --check --quiet "$out/source.sha256"
echo "MOTION_BASE source=$SOURCE_SHA pins=$(wc -l < "$out/source.sha256")"
source_dir=revision-f/source
r=(rustc --edition=2021 -O -C overflow-checks=on -Dwarnings)
python3 -I -B fixtures.py
"${r[@]}" revision-f/checks/learn.rs -o "$out/learn"
"$out/learn" fit train.raw development.raw "$source_dir/user/shared/vision_model.bin"
printf '%s\n' \
    "98fd0c3348b84151601e04b9302858ded74301ee9ff3b76a359c8d7333bd6041  $source_dir/sdk/m1_infer/weights.bin" \
    "bb99415fb608103f26834c74dd506599360e7a2540cd64843f762077a14da92a  $source_dir/user/shared/vision_model.bin" \
    "36821baa22d6703dcd767115db2fb49227bd3ae4fca9a3009b9abb8bce728159  $source_dir/kernel/src/desktop/vision_views.bin" > "$out/models.sha256"
sha256sum --check "$out/models.sha256"
"${r[@]}" --crate-type rlib --crate-name aios_bus "$source_dir/sdk/bus/src/lib.rs" -o "$out/libaios_bus.rlib"
"${r[@]}" --crate-type rlib --crate-name m1_sdk "$source_dir/sdk/m1_infer/src/lib.rs" -o "$out/libm1_sdk.rlib"
"${r[@]}" --crate-type rlib --crate-name m1_infer --extern m1_sdk="$out/libm1_sdk.rlib" \
    motion_infer.rs -o "$out/libm1_infer.rlib"
"${r[@]}" --extern aios_bus="$out/libaios_bus.rlib" --extern m1_infer="$out/libm1_infer.rlib" \
    -L dependency="$out" --cfg servo_soak --cfg servo_complete --cfg motion_peer "${cfg[@]}" servo_host.rs -o "$out/servo"
sha256sum "$out/servo" "$out"/*.rlib > "$out/products.sha256"
sha256sum --check --quiet "$out/source.sha256" "$out/models.sha256" "$out/products.sha256"
cd "$out"
echo "MOTION_ARM seconds=$duration hz=1000 camera_hz=30 unprivileged=true hardware=false"
python3 -I -B -u "$work/servo_lanes.py" "$out/servo" "$profile" | tee live.log
sha256sum servo-{control,window,eyes,brain,report,choices}.bin | tee retired.sha256
if [[ "$profile" = hour || "$profile" = two-hour ]]; then
    sha256sum servo-owners.bin | tee -a retired.sha256
fi
# Keep all diagnostics on failures. Raw dumps stay private to this run.
audit=0
python3 -I -B -u "$work/motion_audit.py" "${extra[@]}" | tee motion.log || audit=$?
strict=0
python3 -I -B -u "$work/servo_check.py" "$profile" > strict.log || strict=$?
grep -vE '^SERVO_(REPORT_)?CHUNK ' strict.log || true
sha256sum strict.log
sha256sum --check --quiet retired.sha256
replay=0
timeout "$replay_limit" "$out/servo" --verify-retired | tee replay.log || replay=$?
sha256sum --check --quiet retired.sha256 products.sha256
cd "$work"
sha256sum --check --quiet "$out/source.sha256" "$out/models.sha256"
cd "$GITHUB_WORKSPACE"
sha256sum --check --quiet "$list"
git diff --exit-code HEAD --
cd "$out"
echo "MOTION_RESULT audit=$audit strict=$strict replay=$replay original_inputs_preserved=true"
grep -hE '^(PEER_|MOTION_|SERVO_(GRID|RAW|REPORT_GRID|POLICY|PASS)|M1_REPLAY )' \
    live.log motion.log strict.log replay.log >> "$GITHUB_STEP_SUMMARY"
test "$audit" = 0
test "$strict" = 0
test "$replay" = 0
test "$(grep -c '^MOTION_SELECT ' live.log)" = 1
grep -Fqx 'PEER_CONTROLS isolated=true primary_gap=3 duplicates_refused=2 stale_refused=2' live.log
grep -Eq '^PEER_RESULT primary=[0-9]+ reserve=[0-9]+ absent=0 duplicates_discarded=[0-9]+ confirmed_late=0 ' live.log
if [[ "$profile" = hour || "$profile" = two-hour ]]; then
    ticks=$((duration * 1000))
    grep -Fqx 'PEER_RELAY_TESTS start_guard=true forced=7 second_required=2' live.log
    grep -Eq "^MOTION_RELAY commands=$ticks lead=[0-9]+ first=[0-9]+ second=[0-9]+$" motion.log
    grep -Eq '^MOTION_COVER forced=7 other=[0-9]+ peak_ns=[0-9]+$' motion.log
    test "$(sed -n 's/^PEER_RELAY //p' live.log)" = "$(sed -n 's/^MOTION_RELAY //p' motion.log)"
    grep -Fqx "PEER_WATCH_CONTROLS windows=9 withheld=$injected guard_ns=40000" live.log
    grep -Fqx "PEER_INJECT starts=$starts length=3 live=true" live.log
    grep -Eq "^MOTION_ELECTION ticks=$ticks .* late=0$" motion.log
    grep -Eq "^MOTION_LOAD .* overlap_blocks $((duration / 10)) " motion.log
    grep -Eq "^MOTION_RECOVERY injected=$injected standby_live=$injected other_standby=[0-9]+$" motion.log
    grep -Fqx "SERVO_PASS 1000Hz windows=$ticks missed=0 late=0 simulated_plant=true" strict.log
    grep -Fqx "M1_REPLAY decisions=$ticks votes=$((ticks * 4)) offsets=$ticks exposures=$((duration * 30)) refused=16 retired=true" replay.log
    test "$(grep -c '^MOTION_MINUTE ' motion.log)" = "$((duration / 60))"
    test "$(grep -c '^PEER_MARGIN ' live.log)" = 1
    test "$(grep -c '^MOTION_MARGIN ' motion.log)" = 1
    test "$(sed -n 's/^PEER_MARGIN //p' live.log)" = "$(sed -n 's/^MOTION_MARGIN //p' motion.log)"
    grep -Eq '^MOTION_TAIL previous_ns=925753 improvement_ns=[1-9][0-9]* ' motion.log
elif [[ "$profile" = endurance ]]; then
    grep -Eq '^MOTION_ELECTION ticks=2000000 .* late=0$' motion.log
    grep -Fqx 'PEER_INJECT starts=20001,500001,1000001,1500001,1999997 length=3 live=true' live.log
    grep -Eq '^MOTION_LOAD .* overlap_blocks 200 ' motion.log
    grep -Eq '^MOTION_RECOVERY injected=15 standby_live=15 other_standby=[0-9]+$' motion.log
    grep -Fqx 'SERVO_PASS 1000Hz windows=2000000 missed=0 late=0 simulated_plant=true' strict.log
    grep -Fqx 'M1_REPLAY decisions=2000000 votes=8000000 offsets=2000000 exposures=60000 refused=16 retired=true' replay.log
else
    grep -Eq '^MOTION_ELECTION ticks=300000 .* late=0$' motion.log
    grep -Fqx 'PEER_INJECT primary_withheld=20001..20003 live=true' live.log
    grep -Eq '^MOTION_LOAD .* overlap_blocks 30 ' motion.log
    grep -Eq '^MOTION_RECOVERY injected=3 standby_live=3 other_standby=[0-9]+$' motion.log
    grep -Fqx 'SERVO_PASS 1000Hz windows=300000 missed=0 late=0 simulated_plant=true' strict.log
    grep -Eq '^M1_REPLAY decisions=300000 votes=1200000 offsets=300000 exposures=900[01] refused=16 retired=true$' replay.log
fi
grep -Fqx 'MOTION_CROSSCHECK matched=true synthetic=true hardware=false' motion.log
echo "MOTION_PASS complete_seconds=$duration missed=0 late=0"
