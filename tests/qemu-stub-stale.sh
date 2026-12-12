#!/bin/sh
# Stub QEMU for AIOS harness self-tests. No real hypervisor is required.
#
# Leaves behind a *stale* log: it writes a complete, perfectly passing serial
# log and then backdates it to 2020. The file therefore claims
# "passed=2 failed=0" but was not written by the run reading it, which is
# exactly the failure mode a reused `/tmp/...serial.log` used to produce.
#
# The harness must reject it (run::verify_artifact -> ArtifactProblem::Stale)
# instead of reporting a pass.

log=""
for arg in "$@"; do
    case "$arg" in
        file:*) log="${arg#file:}" ;;
    esac
done

: "${log:=/tmp/qemu-stub-stale-no-serial.log}"

printf '%s\n' \
    "Hardware discovery complete." \
    "Boot shell ready." \
    "[TEST:BEGIN] boot" \
    "[TEST:PASS] boot" \
    "[TEST:BEGIN] ring3_entry" \
    "[TEST:PASS] ring3_entry" \
    "[TEST:SUITE_COMPLETE] passed=2 failed=0" >"$log"

# Backdate it: a leftover from a run that finished long ago.
touch -t 202001010000 "$log" 2>/dev/null || true

# Stay alive so the harness must terminate (and reap) the VM's process group.
while true; do
    sleep 1
done
