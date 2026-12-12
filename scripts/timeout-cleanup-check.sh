#!/bin/sh
# Forced-timeout cleanup check.
#
# Boots a real guest with a timeout far too short for TCG to finish, then
# proves the harness leaves nothing behind:
#
#   1. a QEMU process really was started (otherwise the check is vacuous),
#   2. no qemu-system-x86_64 survives the run,
#   3. the specific pid the harness launched is gone, and
#   4. /tmp/aios-qemu-lock has been released.
#
# Usage: scripts/timeout-cleanup-check.sh [TIMEOUT_SECS]   (default 5)
#
# QEMU is located the same way the suite locates it: $QEMU, then PATH, then
# $AIOS_TOOLS/bin.

set -eu

timeout_secs="${1:-5}"
repo_root="$(cd "$(dirname "$0")/.." && pwd)"
lock="${AIOS_QEMU_LOCK:-/tmp/aios-qemu-lock}"
log="$(mktemp -t aios-timeout-check)"

# Match the way the suite finds QEMU: $QEMU, then PATH, then $AIOS_TOOLS/bin.
if [ -n "${QEMU:-}" ] && [ -x "$QEMU" ]; then
    :
elif command -v qemu-system-x86_64 >/dev/null 2>&1; then
    QEMU="$(command -v qemu-system-x86_64)"
else
    tools="${AIOS_TOOLS:-$HOME/aios-tools}"
    QEMU="$tools/bin/qemu-system-x86_64"
fi
[ -x "$QEMU" ] || { echo "FAIL: no qemu-system-x86_64 (set \$QEMU)"; exit 1; }
export QEMU
export PATH="$(dirname "$QEMU"):$PATH"

count_qemu() { pgrep -f qemu-system-x86_64 | wc -l | tr -d ' '; }

echo "=== Forced-timeout cleanup check (timeout=${timeout_secs}s) ==="
echo "QEMU: $QEMU"
echo "Baseline qemu-system-x86_64 processes: $(count_qemu)"
baseline="$(count_qemu)"

# 1 + 2: run the suite, sampling pgrep while the guest is alive.
(
    while true; do
        count_qemu >>"$log.peak" 2>/dev/null || true
        sleep 0.2
    done
) &
sampler=$!

set +e
cargo run --release --manifest-path "$repo_root/xtask/Cargo.toml" -- \
    test --timeout "$timeout_secs" >"$log" 2>&1
status=$?
set -e

kill "$sampler" 2>/dev/null || true
wait "$sampler" 2>/dev/null || true

cat "$log"

# The highest observed count, so we can prove a guest really booted.
peak="0"
if [ -f "$log.peak" ]; then
    peak="$(sort -n "$log.peak" | tail -1)"
    rm -f "$log.peak"
fi

launched="$(sed -n 's/.*Launched QEMU (PID=\([0-9]*\).*/\1/p' "$log" | head -1)"
echo
echo "--- results ---"
echo "suite exit status : $status (non-zero is expected: the run must fail)"
echo "peak qemu procs   : $peak (baseline $baseline)"
echo "launched pid      : ${launched:-none}"
echo "qemu procs now    : $(count_qemu)"
echo "lock present      : $([ -d "$lock" ] && echo yes || echo no)"

failed=0

[ "$status" -ne 0 ] || { echo "FAIL: a forced timeout must fail the run"; failed=1; }

if [ "$peak" -le "$baseline" ]; then
    echo "FAIL: no QEMU process was ever observed; the check proves nothing"
    failed=1
fi

if [ "$(count_qemu)" -ne "$baseline" ]; then
    echo "FAIL: $(count_qemu) qemu-system-x86_64 process(es) survived (baseline $baseline)"
    failed=1
fi

if [ -n "$launched" ] && kill -0 "$launched" 2>/dev/null; then
    echo "FAIL: pid $launched is still alive"
    failed=1
fi

if [ -d "$lock" ]; then
    echo "FAIL: $lock was not released"
    failed=1
fi

# A failed run must carry provenance, or the artifact is unattributable.
meta="$(ls -t "$repo_root"/artifacts/baselines/*.log.meta 2>/dev/null | head -1 || true)"
if [ -n "$meta" ]; then
    echo "newest artifact   : $meta"
    # `timeout_reason`/`since_progress_secs`/`last_marker` are the diagnosis: a
    # timeout has to say where the guest stopped, not merely that it stopped.
    for key in git_branch git_commit git_dirty validation \
        timeout_reason since_progress_secs last_marker running_test; do
        if grep -q "^$key=" "$meta"; then
            echo "  $key=$(grep "^$key=" "$meta" | head -1 | cut -d= -f2-)"
        else
            echo "FAIL: $meta has no $key"
            failed=1
        fi
    done
else
    echo "FAIL: no failure artifact was written"
    failed=1
fi

rm -f "$log"
echo
if [ "$failed" -eq 0 ]; then
    echo "PASS: forced timeout left zero QEMU descendants and released the lock"
else
    echo "FAIL: see above"
fi
exit "$failed"
