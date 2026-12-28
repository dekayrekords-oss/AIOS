#!/usr/bin/env bash
# Only invoked on the read-only, branch-pinned host job in the AIOS project.
set -euo pipefail
umask 077
test "$GITHUB_REPOSITORY" = dekayrekords-oss/AIOS
test "$GITHUB_EVENT_NAME" = workflow_dispatch
test "$RUNNER_OS" = Linux
test "$(uname -m)" = x86_64
test "$(git rev-parse HEAD)" = "$SOURCE_SHA"
git diff --exit-code HEAD --
test "$(rustc -V | cut -d' ' -f2)" = 1.98.0
export RUSTUP_TOOLCHAIN=1.98.0
project="$GITHUB_WORKSPACE/tests/robot-stability"
work=$(mktemp -d "$RUNNER_TEMP/aios-host.XXXXXXXX")
build="$work/revision-f"
source_dir="$build/source"
out="$work/output"
mkdir -p "$source_dir" "$out"
export CARGO_TARGET_DIR="$out/cargo"
mkdir "$CARGO_TARGET_DIR"
# Restore a disposable tree from the pinned Git object and the reviewed text
# overlay. Embedded programs, the model and camera pixels are handled below.
git archive "$SOURCE_SHA" -- . ':!tests/robot-stability' | tar -xf - -C "$source_dir"
cp -R "$project"/. "$work"/
cd "$work"
check_inputs() {
    test "$(wc -l < inputs.sha256)" -eq 752
    sha256sum --check --quiet inputs.sha256
}
check_inputs
echo "752 inputs verified before $1"
summary() {
    printf '%s\n' "$*" | tee -a "$GITHUB_STEP_SUMMARY"
}
r=(rustc --edition=2021 -O -C overflow-checks=on)
train() {
    python3 -I -B fixtures.py
    "${r[@]}" -Dwarnings "$build/checks/learn.rs" -o "$out/learn"
    "$out/learn" fit train.raw development.raw "$source_dir/user/shared/vision_model.bin"
    test "$(wc -c < "$source_dir/user/shared/vision_model.bin")" -eq 24288
    sha256sum "$source_dir/user/shared/vision_model.bin" "$source_dir/kernel/src/desktop/vision_views.bin"
}
compile_libs() {
    "${r[@]}" --crate-type rlib --crate-name aios_bus "$source_dir/sdk/bus/src/lib.rs" -o "$out/libaios_bus.rlib"
    "${r[@]}" --crate-type rlib --crate-name m1_infer "$source_dir/sdk/m1_infer/src/lib.rs" -o "$out/libm1_infer.rlib"
}
suite() {
    local name=$1 count=$2
    "$out/$name" --test-threads=1 | tee "$out/$name.log"
    grep -F "test result: ok. $count passed; 0 failed; 0 ignored; 0 measured; 0 filtered out" "$out/$name.log" >> "$GITHUB_STEP_SUMMARY"
}
case "$1" in
    scanout)
        summary "Hidden-page reuse, prior damage, interrupted copies, readback refusal and partial logical updates."
        "${r[@]}" --test -Dwarnings "$build/checks/scanout.rs" -o "$out/scanout"
        "$out/scanout" --test-threads=1 --nocapture | tee "$out/scanout.log"
        grep -F "test result: ok. 6 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out" "$out/scanout.log" >> "$GITHUB_STEP_SUMMARY"
        grep -F "600 full-screen comparisons, 32 short writes," "$out/scanout.log" >> "$GITHUB_STEP_SUMMARY"
        ;;
    host-tests)
        summary "Controller, camera and compositor. Synthetic RGB565 patterns."
        train
        compile_libs
        "${r[@]}" --crate-type rlib --crate-name aios_text_render "$source_dir/desktop/text/src/lib.rs" -o "$out/libaios_text_render.rlib"
        "${r[@]}" --crate-type rlib --crate-name aios_ps2kbd "$source_dir/drivers/ps2kbd/src/lib.rs" \
            --extern aios_text_render="$out/libaios_text_render.rlib" -o "$out/libaios_ps2kbd.rlib"
        "${r[@]}" -Dwarnings --test "$build/checks/check.rs" -L dependency="$out" \
            --extern aios_bus="$out/libaios_bus.rlib" --extern m1_infer="$out/libm1_infer.rlib" \
            --extern aios_text_render="$out/libaios_text_render.rlib" \
            --extern aios_ps2kbd="$out/libaios_ps2kbd.rlib" -o "$out/original"
        suite original 99
        ;;
    bridge-worker-kernel)
        summary "Compile-only Linux cross-build with synthetic camera inputs."
        train
        (
            cd "$source_dir"
            mapfile -t names < <(find kernel/embedded -mindepth 1 -maxdepth 1 -type f -printf '%f\n' | LC_ALL=C sort)
            test "${#names[@]}" = 34
            packages=()
            for name in "${names[@]}"; do
                [[ "$name" =~ ^[a-z0-9_]+$ ]]
                if [[ "$name" = imgfilter_sse2 ]]; then continue; fi
                test -f "user/$name/Cargo.toml"
                packages+=(-p "$name")
            done
            test "${#packages[@]}" = 66
            cmp kernel/embedded/imgfilter_sse2 "$GITHUB_WORKSPACE/kernel/embedded/imgfilter_sse2"
            # Cargo resolves only dependencies pinned by the public lockfile.
            cargo fetch --locked --target x86_64-unknown-none --target x86_64-unknown-uefi
            CARGO_BUILD_RUSTFLAGS="-C panic=abort -C relocation-model=static -C opt-level=3 --remap-path-prefix=$PWD=/aios" \
                cargo build --locked --offline --release --target x86_64-unknown-none "${packages[@]}"
            for name in "${names[@]}"; do
                if [[ "$name" = imgfilter_sse2 ]]; then continue; fi
                binary="$CARGO_TARGET_DIR/x86_64-unknown-none/release/$name"
                test -s "$binary"
                cp "$binary" "kernel/embedded/$name"
                cmp "$binary" "kernel/embedded/$name"
            done
            summary "33 programs rebuilt. The public baseline supplies the separate SSE2 fixture."
            cargo build --locked --offline --release --target x86_64-unknown-uefi -p aios-kernel 2>&1 | tee "$out/kernel.log"
            image="$CARGO_TARGET_DIR/x86_64-unknown-uefi/release/aios-kernel.efi"
            test -s "$image"
            "${r[@]}" --test .github/host/embedded_inventory.rs -o "$out/inventory_tests"
            suite inventory_tests 8
            "${r[@]}" .github/host/embedded_inventory.rs -o "$out/inventory"
            "$out/inventory" --image "$image" | tee "$out/inventory.log"
            grep -E '^EMBED_VERIFIED programs=34 image_bytes=[1-9][0-9]+$' "$out/inventory.log" >> "$GITHUB_STEP_SUMMARY"
            sha256sum "$image" >> "$GITHUB_STEP_SUMMARY"
        )
        ;;
    physical-ranges)
        summary "Image isolation, calibration and obstructed center. Synthetic data only."
        train
        "$out/learn" score "$source_dir/user/shared/vision_model.bin" test.raw "$out/results.csv" | tee "$out/score.log"
        test "$(wc -l < "$out/results.csv")" = 12321
        grep '^accepted correct ' "$out/score.log" >> "$GITHUB_STEP_SUMMARY"
        "${r[@]}" --test -Dwarnings clearance/unit_driver.rs -o "$out/clearance_unit"
        suite clearance_unit 12
        "${r[@]}" -Dwarnings stability/visibility_f.rs -o "$out/center"
        "$out/center" "$out/center.csv" | tee "$out/center.log"
        test "$(wc -l < "$out/center.csv")" = 3481
        awk -F, 'NR>1 {if(NF!=14 || $11+$12+$13+$14!=0) exit 1; if($6>0) useful++} END{if(NR!=3481 || useful==0)exit 1}' "$out/center.csv"
        grep '^sequences 3480 exposures 24360 ' "$out/center.log" >> "$GITHUB_STEP_SUMMARY"
        ;;
    reservations)
        summary "Inference recovery, canceled transfers, stale camera readings and bounded queues."
        # The bridge suite forbids starting a process or making a socket.
        for round in 1 2 3; do
            report="$work/stability/pass-$round.json"
            python3 -B -I stability/recovery_b.py "$report"
            python3 -B -I verify_bridge.py "$report"
        done
        summary "Three complete 12-group bridge trials with scripted model endpoints."
        bus_src="$source_dir/sdk/bus/src/lib.rs"
        "${r[@]}" --crate-type rlib --crate-name aios_bus "$bus_src" -o "$out/libaios_bus.rlib"
        "${r[@]}" --test --crate-name aios_bus "$bus_src" -o "$out/aios_bus"
        suite aios_bus 133
        "${r[@]}" --test --crate-name m1_infer "$source_dir/sdk/m1_infer/src/lib.rs" --extern aios_bus="$out/libaios_bus.rlib" -o "$out/m1_infer"
        suite m1_infer 6
        ;;
    concurrent)
        summary "Concurrent controller, two Latest topics, independent observer, vision and dense CPU inference."
        echo "3c82b5f78eb53cb2b0a0362f5e76b3ea880b2fc046c2263a6d27d89f393a3cae  parallel.rs" | sha256sum --check --quiet
        train
        compile_libs
        "${r[@]}" --test -Dwarnings parallel.rs \
            --extern aios_bus="$out/libaios_bus.rlib" \
            --extern m1_infer="$out/libm1_infer.rlib" -o "$out/parallel"
        for trial in 1 2 3; do
            summary "TRIAL $trial nominal_ms=4 duration_ms=17000 synthetic_inputs=true"
            timeout 55 "$out/parallel" --test-threads=1 --exact concurrent_paths --nocapture | tee "$out/trial-$trial.log"
            grep -Fx 'CONCURRENT_OK' "$out/trial-$trial.log"
            grep -F 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured;' "$out/trial-$trial.log"
            grep -E '^(GRID |POLICY |STOP |PROGRESS |CROSSCHECK )' "$out/trial-$trial.log" >> "$GITHUB_STEP_SUMMARY"
        done
        echo "3c82b5f78eb53cb2b0a0362f5e76b3ea880b2fc046c2263a6d27d89f393a3cae  parallel.rs" | sha256sum --check --quiet
        ;;
    endurance)
        summary "Two hours of logical time, all controller periods, camera deadlines, journal turnover and delayed recovery."
        sha256sum --check --quiet window.sha256
        train
        compile_libs
        (set -C; cat parallel.rs window_driver.rs > duration_root.rs)
        "${r[@]}" --test -Dwarnings duration_root.rs \
            --extern aios_bus="$out/libaios_bus.rlib" \
            --extern m1_infer="$out/libm1_infer.rlib" -o "$out/endurance"
        timeout 360 "$out/endurance" --test-threads=1 --exact long_window::spans_full_session --nocapture | tee "$out/duration.log"
        grep -Fxq 'ENDURANCE_OK' "$out/duration.log"
        grep -Fq 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured;' "$out/duration.log"
        grep -E '^(WINDOW |OBSERVE |STREAM )' "$out/duration.log" >> "$GITHUB_STEP_SUMMARY"
        sha256sum --check --quiet window.sha256
        ;;
    pairs)
        sha256sum --check --quiet pairs.sha256
        train
        "${r[@]}" -Dwarnings --test pairwise/development.rs -o "$out/pair_unit"
        suite pair_unit 13
        "${r[@]}" -Dwarnings pairwise/development.rs -o "$out/pair_fit"
        "$out/pair_fit" train.raw development.raw paired.bin development.jsonl | tee "$out/fit.log"
        "$out/pair_fit" train.raw development.raw second.bin repeated.jsonl > "$out/repeat.log"
        cmp paired.bin second.bin
        cmp development.jsonl repeated.jsonl
        cmp "$out/fit.log" "$out/repeat.log"
        test "$(wc -c < paired.bin)" = 223424
        python3 -I -B pairwise/review.py
        (set -C; cat pairwise/development.rs pairwise/generated.rs > pairwise/probe.rs)
        "${r[@]}" -Dwarnings --test pairwise/probe.rs -o "$out/pair_probe"
        "$out/pair_probe" --test-threads=1 --exact generated::independent_veto_and_crop_check --nocapture | tee "$out/paired.log"
        grep -Fq 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured;' "$out/paired.log"
        grep '^SYNTHETIC ' "$out/paired.log" >> "$GITHUB_STEP_SUMMARY"
        sha256sum --check --quiet pairs.sha256
        summary "PAIRED_OK. Repeated fit matched. Only generated targets were used."
        ;;
    receipt-age)
        sha256sum --check --quiet age.sha256
        "${r[@]}" -Dwarnings --test age_driver.rs -o "$out/age_test"
        timeout 90 "$out/age_test" --test-threads=1 --exact exposure_time_at_the_instant_of_relaxation --nocapture | tee "$out/age.log"
        grep -Fq 'test result: ok. 1 passed; 0 failed; 0 ignored;' "$out/age.log"
        grep -E '^(CLOCK |AGE )' "$out/age.log" >> "$GITHUB_STEP_SUMMARY"
        sha256sum --check --quiet age.sha256
        summary "AGE_OK. All cases agree with the independent controller clock."
        ;;
    dialog)
        sha256sum --check --quiet reset.sha256
        status=0
        timeout 120 python3 -I -B reset.py | tee "$out/boundary.log" || status=$?
        sha256sum --check --quiet reset.sha256
        check_inputs
        echo "752 original inputs and 3 dialog inputs verified again" | tee -a "$GITHUB_STEP_SUMMARY"
        grep -E '^BOUNDARY(_END)? ' "$out/boundary.log" >> "$GITHUB_STEP_SUMMARY"
        test "$status" = 0
        grep -Fxq 'BOUNDARY_END checks=12 violations=0 invalid_controls=24 alive=0' "$out/boundary.log"
        ;;
    *) exit 2 ;;
esac
check_inputs
git -C "$GITHUB_WORKSPACE" diff --exit-code HEAD --
summary "752 inputs verified again after $1. No guest or device was started."
