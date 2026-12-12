#!/bin/sh
# Concurrency check: two suites launched at the same instant must serialize
# behind /tmp/aios-qemu-lock instead of booting two guests at once.
#
# Two concurrent TCG + OVMF boots stall in the firmware and never hand off to
# the kernel (BdsDxe cannot read the IDE disk and parks on the boot-manager
# prompt), so the lock is load-bearing: a suite that raced would burn its
# whole timeout and fail. This script proves the serialization holds.
#
# It launches two suites simultaneously and samples, every 100ms, how many of
# the QEMU pids the two suites reported are alive at the same instant. That
# count must never exceed 1. Both suites must also pass: a stalled firmware
# boot cannot validate, so two green suites is itself evidence that neither
# raced.
#
# Usage: scripts/concurrency-check.sh [TIMEOUT_SECS]   (default 60)
#
# The sample tracks only the pids *these two suites* reported in their own
# "Launched QEMU (PID=...)" lines, not a bare `pgrep -f qemu-system-x86_64`:
# other worktrees legitimately run QEMU on this host, and counting those would
# report their guests as a serialization failure here.

set -eu

timeout_secs="${1:-60}"
repo_root="$(cd "$(dirname "$0")/.." && pwd)"
lock="${AIOS_QEMU_LOCK:-/tmp/aios-qemu-lock}"
work="$(mktemp -d -t aios-concurrency)"

# Locate QEMU the same way the suite does: $QEMU, then PATH, then $AIOS_TOOLS/bin.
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

echo "=== Concurrency check (two suites, ${timeout_secs}s budget each) ==="
echo "QEMU: $QEMU"
echo "Lock: $lock"
echo "Baseline qemu-system-x86_64 processes: $(pgrep -f qemu-system-x86_64 | wc -l | tr -d ' ')"
echo

# Start both suites back to back, as close to simultaneously as possible.
for n in 1 2; do
    cargo run --release --manifest-path "$repo_root/xtask/Cargo.toml" -- \
        test --timeout "$timeout_secs" >"$work/suite$n.log" 2>&1 &
    eval "pid$n=$!"
done

echo "suite 1 pid $pid1, suite 2 pid $pid2"

# Sample, every 100ms, which of the guests *these suites* launched are alive.
# The pids come from the suites' own "Launched QEMU (PID=...)" lines, so a
# guest belonging to another worktree can never be counted against this check.
# One line per sample: "<epoch> <space-separated live pids>", '-' when none.
: >"$work/timeline"
(
    while true; do
        line='-'
        for n in 1 2; do
            # `head -1` is not enough: a suite that retries logs more than one
            # launch, and every guest it started has to be counted.
            launched="$(sed -n 's/.*Launched QEMU (PID=\([0-9]*\).*/\1/p' \
                "$work/suite$n.log" 2>/dev/null)"
            for q in $launched; do
                if kill -0 "$q" 2>/dev/null; then
                    if [ "$line" = '-' ]; then line="$q"; else line="$line $q"; fi
                fi
            done
        done
        echo "$(date +%s) $line" >>"$work/timeline"
        sleep 0.1
    done
) &
sampler=$!

# `set -e` would abort on the first non-zero `wait`; a failing suite is a
# result to be reported, not a reason to bail out before printing it.
set +e
wait "$pid1"; status1=$?
wait "$pid2"; status2=$?
set -e
kill "$sampler" 2>/dev/null || true
wait "$sampler" 2>/dev/null || true

# Fields 2.. are the live pids, so NF tells us how many guests shared one
# instant. Highest such count over the whole run is the peak overlap.
peak_overlap="$(awk '{ n = ($2 == "-") ? 0 : NF - 1; if (n > m) m = n } END { print m + 0 }' "$work/timeline")"
observed="$(awk '{ if ($2 != "-") s++ } END { print s + 0 }' "$work/timeline")"
# Distinct pids seen across the whole run; exactly two means both suites
# launched a guest, so neither result is vacuous.
distinct="$(awk '{ if ($2 != "-") for (i = 2; i <= NF; i++) print $i }' "$work/timeline" | sort -u | wc -l | tr -d ' ')"

pid1_qemu="$(sed -n 's/.*Launched QEMU (PID=\([0-9]*\).*/\1/p' "$work/suite1.log" | head -1 || true)"
pid2_qemu="$(sed -n 's/.*Launched QEMU (PID=\([0-9]*\).*/\1/p' "$work/suite2.log" | head -1 || true)"

echo
echo "--- suite results ---"
for n in 1 2; do
    echo "[suite $n] $(grep -E '^(Run id|VALIDATION|Summary):' "$work/suite$n.log" | tr '\n' ' ')"
done

echo
echo "--- results ---"
echo "suite 1 exit      : $status1   (qemu pid ${pid1_qemu:-none})"
echo "suite 2 exit      : $status2   (qemu pid ${pid2_qemu:-none})"
echo "samples w/ a guest: $observed"
echo "distinct guests   : $distinct (must be 2: both suites booted)"
echo "peak simultaneous : $peak_overlap (guests alive at one instant; must be <= 1)"
echo "qemu procs now    : $(pgrep -f qemu-system-x86_64 | wc -l | tr -d ' ') (host-wide; other worktrees included)"
echo "lock present      : $([ -d "$lock" ] && echo yes || echo no)"

failed=0

[ "$status1" -eq 0 ] || { echo "FAIL: suite 1 did not pass (serialization broken?)"; failed=1; }
[ "$status2" -eq 0 ] || { echo "FAIL: suite 2 did not pass (serialization broken?)"; failed=1; }

[ "$peak_overlap" -le 1 ] || {
    echo "FAIL: $peak_overlap guests were alive at once; the lock did not serialize them"
    failed=1
}

# Both suites must have booted a guest, or the check is vacuous.
[ "$distinct" -eq 2 ] || {
    echo "FAIL: expected 2 distinct guests, saw $distinct; the check proves nothing"
    failed=1
}

# Every guest either suite launched, not just the first: a suite that retried
# must not be allowed to leave its second guest behind.
for q in $(sed -n 's/.*Launched QEMU (PID=\([0-9]*\).*/\1/p' "$work/suite1.log" "$work/suite2.log" 2>/dev/null | sort -u); do
    if kill -0 "$q" 2>/dev/null; then
        echo "FAIL: qemu pid $q survived"
        failed=1
    fi
done

if [ -d "$lock" ]; then
    echo "FAIL: $lock was not released"
    failed=1
fi

echo
if [ "$failed" -eq 0 ]; then
    echo "PASS: the two suites serialized behind the lock and released it"
else
    echo "FAIL: see above; logs in $work"
    exit "$failed"
fi
rm -rf "$work"
