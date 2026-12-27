#!/usr/bin/env bash
set -euo pipefail
umask 077
case "${1-}" in
  advice|vision|camera) ;;
  *) exit 1 ;;
esac
test "$#" -eq 1
cd "$GITHUB_WORKSPACE"
echo "7dbe5ba167c91a0e825e5b4247a27100a18b1ed4223878f854e9904c5574b500  tests/robot-stability/run.sh" | sha256sum --check
# Reuse the reviewed and pinned preparation only. No old suites run.
source <(sed -n '1,46p' tests/robot-stability/run.sh)
echo "28c036a7b7c3ddaa85e426081feca7d042b429f7bdb6f30dc12935150c87960f  process_loss.rs" | sha256sum --check
echo "3c82b5f78eb53cb2b0a0362f5e76b3ea880b2fc046c2263a6d27d89f393a3cae  parallel.rs" | sha256sum --check
sha256sum process_loss.rs parallel.rs revision-f/source/user/shared/{vision_wire,vision_policy,slide_control,slide_cdr,slide_page}.rs
train
compile_libs
(set -C; cat parallel.rs process_loss.rs > process_test.rs)
"${r[@]}" --test -Dwarnings process_test.rs \
  --extern aios_bus="$out/libaios_bus.rlib" \
  --extern m1_infer="$out/libm1_infer.rlib" -o "$out/loss"
test ! -e private-virtual-pages
export TARGET_LOSS="$1"
timeout 75 "$out/loss" --test-threads=1 --exact process_loss::holds_after_loss --nocapture | tee "$out/loss.log"
grep -Fx 'LOSS_VERIFIED' "$out/loss.log"
grep -F 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured;' "$out/loss.log"
grep -F 'FRESH_EPOCH samples=48 frames=6 stale_inputs_rejected=2 moved_after_three=true' "$out/loss.log"
grep -F "LOSS worker=$1 " "$out/loss.log"
grep -E '^(CONTROL |SAMPLING |SURVIVORS |FRESH_EPOCH |.*LOSS worker=)' "$out/loss.log" >> "$GITHUB_STEP_SUMMARY"
check_inputs
echo "752 inputs verified after $1"
