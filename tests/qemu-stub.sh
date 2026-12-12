#!/bin/sh
# Stub QEMU for AIOS harness self-tests. No real hypervisor is required.
#
# The stub mimics just enough of QEMU for the harness to exercise its full
# life-cycle: it writes a passing boot+test log to the `-serial file:PATH`
# argument, then stays alive so the harness must terminate (and reap) the VM's
# dedicated process group. After termination the stub must not survive.

log=""
for arg in "$@"; do
    case "$arg" in
        file:*) log="${arg#file:}" ;;
    esac
done

: "${log:=/tmp/qemu-stub-no-serial.log}"

printf '%s\n' \
    "Hardware discovery complete." \
    "Boot shell ready." \
    "[TEST:BEGIN] boot" \
    "[TEST:PASS] boot" \
    "[TEST:BEGIN] ring3_entry" \
    "[TEST:PASS] ring3_entry" \
    "[TEST:SUITE_COMPLETE] passed=2 failed=0" >"$log"

# Stay alive so the harness must SIGTERM/SIGKILL the new process group.
while true; do
    sleep 1
done
