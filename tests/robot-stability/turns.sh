#!/usr/bin/env bash
set -euo pipefail
umask 077
case "${1-}" in
  checked|optimized|library|kernel) ;;
  *) exit 1 ;;
esac
test "$#" -eq 1
cd "$GITHUB_WORKSPACE"
echo "c2beaf70888ebe91aafe77412ec6d05c11c5add380f99b38983eadf2715a5623  tests/robot-stability/run.sh" | sha256sum --check
# Reuse the reviewed and pinned preparation only. No old suites run.
source <(sed -n '1,51p' tests/robot-stability/run.sh)
echo "f402668814da1995e51c4f925c7aad3156f07b86a7f9e5f6c02b728af13c871b  turns.rs" | sha256sum --check
echo "bc5f5661c3e7971df3748db81852f414ce6cc7e7afbad6a49d120c1b6e425f0e  select_worker.py" | sha256sum --check
sha256sum turns.rs select_worker.py
echo "ef004c1fc1179b8a83f72f3377cb0906070d2dd8aa5e812f691a96f40897fa59  revision-f/source/user/m2_llm_worker/src/main.rs" | sha256sum --check
sha256sum revision-f/source/user/m2_llm_worker/src/main.rs
if [[ "$1" == "kernel" ]]; then
        summary "Compile-only Linux cross-build with synthetic camera inputs."
        echo "d3a78ca3e5a0cd93fcb15c57f7c59b2c9b22dd91ede4b69db9668c79309c4fe0  servo_infer.rs" | sha256sum --check; train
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
            echo "4f199a3c6d06b239651223810718f074737a4d6ce47e3c76da03c70a905b885b  nvkernel.sh" | (cd "$work" && sha256sum --check); bash "$work/nvkernel.sh" "$work" 2>&1 | tee "$out/kernel.log"
            image="$CARGO_TARGET_DIR/x86_64-unknown-uefi/release/aios-kernel.efi"
            test -s "$image"
            "${r[@]}" --test .github/host/embedded_inventory.rs -o "$out/inventory_tests"
            suite inventory_tests 8
            "${r[@]}" .github/host/embedded_inventory.rs -o "$out/inventory"
            "$out/inventory" --image "$image" | tee "$out/inventory.log"
            grep -E '^EMBED_VERIFIED programs=34 image_bytes=[1-9][0-9]+$' "$out/inventory.log" >> "$GITHUB_STEP_SUMMARY"
            echo "ef004c1fc1179b8a83f72f3377cb0906070d2dd8aa5e812f691a96f40897fa59  user/m2_llm_worker/src/main.rs" | sha256sum --check
            cmp kernel/embedded/m2_llm_worker "$CARGO_TARGET_DIR/x86_64-unknown-none/release/m2_llm_worker"
            sha256sum kernel/embedded/m2_llm_worker "$image" | tee -a "$GITHUB_STEP_SUMMARY"
        )
elif [[ "$1" == "library" ]]; then
    "${r[@]}" --test -Dwarnings "$source_dir/sdk/m2_gguf/src/lib.rs" -o "$out/gguf"
    "$out/gguf" --test-threads=1 | tee "$out/gguf.log"
    grep -E '^test result: ok\. [1-9][0-9]+ passed; 0 failed; 0 ignored; 0 measured; 0 filtered out' "$out/gguf.log" >> "$GITHUB_STEP_SUMMARY"
fi
if [[ "$1" == "library" || "$1" == "kernel" ]]; then
    check_inputs
    echo "752 inputs verified after $1"
    exit 0
fi
python3 -I -B select_worker.py
sha256sum selected_worker.rs > "$out/proof.sha256"
if [[ "$1" == "checked" ]]; then
    r=(rustc --edition=2021 -C opt-level=0 -C overflow-checks=on -C debug-assertions=yes)
fi
root="$source_dir/sdk/m2_gguf/src/lib.rs"
"${r[@]}" --crate-type rlib --crate-name aios_gguf "$root" -o "$out/libaios_gguf.rlib"
"${r[@]}" --crate-type rlib --crate-name aios_bus "$source_dir/sdk/bus/src/lib.rs" -o "$out/libaios_bus.rlib"
"${r[@]}" --test -Dwarnings turns.rs --extern aios_gguf="$out/libaios_gguf.rlib" \
    --extern aios_bus="$out/libaios_bus.rlib" -o "$out/turns"
status=0
timeout 130 "$out/turns" --nocapture --test-threads=1 > "$out/results" 2>&1 || status=$?
cat "$out/results"
sha256sum --check "$out/proof.sha256"
check_inputs
echo "752 inputs verified after $1"
grep -E '^NATIVE ' "$out/results" >> "$GITHUB_STEP_SUMMARY"
test "$status" = 0
grep -Fx 'M2_VERIFIED' "$out/results"
grep -F 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out' "$out/results"
grep -Fx 'NATIVE pairs=1120 completed=1120 stranded=0 old_overflow=240 prefill=0 decode=0 partial=0 recovered=240 second_changed=0' "$out/results"
