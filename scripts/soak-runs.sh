#!/usr/bin/env bash
# Stability soak: N sequential QEMU suite runs, each checked for a clean exit,
# a released QEMU lock, and no surviving guest.
#
# This is the gate's "25 sequential runs" evidence. It is deliberately *not* a
# parallel stress test: two concurrent TCG + OVMF boots stall in the firmware
# (see "Concurrency" in tests/README.md), so the runs are serialized by the
# harness's own lock and this script simply waits its turn like any other
# caller would.
#
# IMPORTANT: this script must never take /tmp/aios-qemu-lock itself. The
# harness owns that lock; a wrapper that mkdir's it first deadlocks the run
# (see the note in the Makefile). All this script does is invoke the harness.
#
# Usage:  PATH="/path/to/qemu/bin:$PATH" ./scripts/soak-runs.sh [RUNS]
#         SOAK_LOGDIR=... to move the per-run logs.
#
# Exit status: 0 if every run passed with a clean teardown, 1 otherwise.

set -uo pipefail

RUNS="${1:-25}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
STAMP="$(date +%Y%m%d-%H%M%S)"
LOGDIR="${SOAK_LOGDIR:-$ROOT/artifacts/soak}"
# Fail fast on lock contention rather than waiting the harness default of 1800s.
LOCK_TIMEOUT="${AIOS_QEMU_LOCK_TIMEOUT:-900}"
TMPROOT="${TMPDIR:-/tmp}"

if ! command -v qemu-system-x86_64 >/dev/null 2>&1; then
    echo "soak: qemu-system-x86_64 not on PATH; run with PATH=<qemu bin>:\$PATH" >&2
    exit 1
fi

mkdir -p "$LOGDIR"
SUMMARY="$LOGDIR/soak-$STAMP.summary"
: >"$SUMMARY"

PASS=0
FAIL=0
LEAKS=0
LOCK_STUCK=0
DIRS_LEFT=0
FAILED_RUNS=""

say() {
    echo "$*"
    echo "$*" >>"$SUMMARY"
}

say "# AIOS sequential suite soak"
say "started=$(date -u +%Y-%m-%dT%H:%M:%SZ)"
say "runs=$RUNS"
say "host=$(uname -srm)"
say "qemu=$(qemu-system-x86_64 --version | head -1)"
say "provenance=$(git -C "$ROOT" rev-parse --short HEAD 2>/dev/null) ($(git -C "$ROOT" rev-parse --abbrev-ref HEAD 2>/dev/null))"
say "lock_timeout=${LOCK_TIMEOUT}s"
say ""

for i in $(seq 1 "$RUNS"); do
    log="$LOGDIR/run-$STAMP-$i.log"
    started=$(date +%s)

    # No --timeout: the budget is derived by the harness. That is the whole
    # point of the gate.
    AIOS_QEMU_LOCK_TIMEOUT="$LOCK_TIMEOUT" \
        cargo run --release --manifest-path "$ROOT/xtask/Cargo.toml" -- test \
        >"$log" 2>&1
    status=$?
    elapsed=$(( $(date +%s) - started ))

    run_id="$(sed -n 's/^Run id: //p' "$log" | head -1)"
    results="$(sed -n 's/^Results: //p' "$log" | head -1)"
    verdict="$(sed -n 's/^VALIDATION: //p' "$log" | head -1)"
    budget="$(sed -n 's/^Budget: //p' "$log" | head -1)"
    slowest="$(sed -n 's/^Longest silence: //p' "$log" | head -1)"

    # A leaked guest is one whose argv still names *this* run's serial log.
    # Matching the run id avoids blaming a concurrent run by another caller.
    leaked=""
    if [ -n "$run_id" ]; then
        leaked="$(pgrep -fl qemu-system-x86_64 2>/dev/null | grep -c "$run_id" || true)"
    fi

    # The lock must be free once the command has returned: it is released after
    # the guest is reaped, so a directory left behind means a leaked run.
    lock_present="no"
    [ -e "${AIOS_QEMU_LOCK:-/tmp/aios-qemu-lock}" ] && lock_present="yes"

    # A successful run removes its own directory.
    dir_left="no"
    [ -n "$run_id" ] && [ -d "$TMPROOT/aios-harness/$run_id" ] && dir_left="yes"

    ok=yes
    [ "$status" -ne 0 ] && ok=no
    [ "$verdict" = "PASS" ] || ok=no
    [ "${leaked:-0}" -eq 0 ] || ok=no
    [ "$lock_present" = "no" ] || ok=no
    [ "$dir_left" = "no" ] || ok=no

    if [ "$ok" = yes ]; then
        PASS=$((PASS + 1))
        printf 'run %2d/%d: PASS  %3ss  %s  silence=%s  %s\n' \
            "$i" "$RUNS" "$elapsed" "${results:-no results}" "${slowest:-?}" "${run_id:-no-run-id}"
        printf 'run %2d/%d: PASS  %3ss  %s  silence=%s  %s\n' \
            "$i" "$RUNS" "$elapsed" "${results:-no results}" "${slowest:-?}" "${run_id:-no-run-id}" >>"$SUMMARY"
    else
        FAIL=$((FAIL + 1))
        FAILED_RUNS="$FAILED_RUNS $i"
        printf 'run %2d/%d: FAIL  %3ss  exit=%d verdict=%s leaked=%s lock=%s dir=%s (%s)\n' \
            "$i" "$RUNS" "$elapsed" "$status" "${verdict:-none}" "${leaked:-0}" \
            "$lock_present" "$dir_left" "${run_id:-no-run-id}"
        printf 'run %2d/%d: FAIL  %3ss  exit=%d verdict=%s leaked=%s lock=%s dir=%s (%s)\n' \
            "$i" "$RUNS" "$elapsed" "$status" "${verdict:-none}" "${leaked:-0}" \
            "$lock_present" "$dir_left" "${run_id:-no-run-id}" >>"$SUMMARY"
    fi

    [ "${leaked:-0}" -ne 0 ] && LEAKS=$((LEAKS + 1))
    [ "$lock_present" = "yes" ] && LOCK_STUCK=$((LOCK_STUCK + 1))
    [ "$dir_left" = "yes" ] && DIRS_LEFT=$((DIRS_LEFT + 1))
done

say ""
say "passed=$PASS"
say "failed=$FAIL"
say "runs_with_a_leaked_guest=$LEAKS"
say "runs_with_the_lock_still_held=$LOCK_STUCK"
say "runs_with_a_leftover_run_dir=$DIRS_LEFT"
say "budget=$budget"

# Anything still alive at the end, and the harness's own orphan report.
orphans="$(pgrep -fl qemu-system-x86_64 2>/dev/null || true)"
if [ -n "$orphans" ]; then
    say "qemu_processes_at_end=yes"
    echo "$orphans" | sed 's/^/  /' >>"$SUMMARY"
else
    say "qemu_processes_at_end=no"
fi

say ""
say "verdict=$([ "$FAIL" -eq 0 ] && echo PASS || echo "FAIL (runs:$FAILED_RUNS)")"

echo
echo "$SUMMARY"
if [ "$FAIL" -eq 0 ]; then
    echo "soak: $PASS/$RUNS runs passed with a clean teardown"
    exit 0
fi
echo "soak: $FAIL/$RUNS runs failed (see $LOGDIR/run-$STAMP-*.log)" >&2
exit 1
