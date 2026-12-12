#!/usr/bin/env bash
# Guest-behaviour proofs for the timeout model, driven through the real
# launch/monitor/terminate/reap path.
#
#   1. the standard suite passes with no --timeout argument at all,
#   2. a deliberately hung guest still fails (and is diagnosed),
#   3. a slow-but-progressing guest does not fail prematurely.
#
# (2) and (3) are #[ignore]d live tests, so they are run by name; (1) is the
# command a developer and CI actually run. All three go through the harness,
# which serializes them on /tmp/aios-qemu-lock. This script must NOT take that
# lock itself -- the harness owns it.
#
# Usage: PATH="/path/to/qemu/bin:$PATH" ./scripts/guest-behaviour-check.sh

set -uo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
LOGDIR="${SOAK_LOGDIR:-$ROOT/artifacts/soak}"
mkdir -p "$LOGDIR"
STAMP="$(date +%Y%m%d-%H%M%S)"
FAILED=0

XTASK="cargo run --release --manifest-path $ROOT/xtask/Cargo.toml --"
export AIOS_QEMU_LOCK_TIMEOUT="${AIOS_QEMU_LOCK_TIMEOUT:-900}"

report() {
    local name=$1 status=$2
    if [ "$status" -eq 0 ]; then
        echo "PASS: $name"
    else
        echo "FAIL: $name"
        FAILED=$((FAILED + 1))
    fi
}

echo "=== 1/3: the standard suite, no timeout argument ==="
log="$LOGDIR/behaviour-suite-$STAMP.log"
$XTASK test >"$log" 2>&1
status=$?
passed="$(sed -n 's/^Results: \([0-9]*\) passed.*/\1/p' "$log" | head -1)"
verdict="$(sed -n 's/^VALIDATION: //p' "$log" | head -1)"
budget="$(sed -n 's/^Budget: //p' "$log" | head -1)"
echo "  log:     $log"
echo "  budget:  ${budget:-unknown}"
echo "  results: ${passed:-0} passed, verdict=${verdict:-none}"
[ "$status" -eq 0 ] && [ "$verdict" = "PASS" ] && [ -n "$passed" ] && [ "$passed" -gt 0 ]
report "standard suite passes with a derived budget" $?

echo
echo "=== 2/3: a hung guest fails ==="
log="$LOGDIR/behaviour-hung-$STAMP.log"
cargo test --release --manifest-path "$ROOT/xtask/Cargo.toml" -- \
    --ignored --test-threads=1 test_a_hung_guest_fails_and_is_diagnosed >"$log" 2>&1
status=$?
grep -E "^test result:|^\[harness\] run killed" "$log" | sed 's/^/  /'
[ "$status" -eq 0 ]
report "a silent guest is killed by the inactivity clock" $?

echo
echo "=== 3/3: a slow but progressing guest passes ==="
log="$LOGDIR/behaviour-slow-$STAMP.log"
cargo test --release --manifest-path "$ROOT/xtask/Cargo.toml" -- \
    --ignored --test-threads=1 test_a_slow_but_progressing_guest_passes >"$log" 2>&1
status=$?
grep -E "^test result:" "$log" | sed 's/^/  /'
[ "$status" -eq 0 ]
report "a slow-but-progressing guest is not killed" $?

echo
if [ "$FAILED" -eq 0 ]; then
    echo "guest behaviour: PASS (3/3)"
    exit 0
fi
echo "guest behaviour: FAIL ($FAILED/3)"
exit 1
