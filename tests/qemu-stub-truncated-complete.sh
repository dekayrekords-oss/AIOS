#!/bin/sh
# Stub QEMU for AIOS harness self-tests. No real hypervisor is required.
#
# Leaves behind a log that is *truncated on a success*: every marker is a PASS
# and the suite-complete line is present and well formed, but the file's final
# line has no newline, so the log was cut short while the guest was writing.
#
# This is the sharpest form of "the harness killed the guest while it was
# reporting success". The truncation rule used to be skipped when the suite
# had completed, so this log certified a run: the harness must refuse it.

log=""
for arg in "$@"; do
    case "$arg" in
        file:*) log="${arg#file:}" ;;
    esac
done

: "${log:=/tmp/qemu-stub-truncated-no-serial.log}"

# Deliberately no trailing newline on the last line.
printf '%s' "Hardware discovery complete.
Boot shell ready.
[TEST:BEGIN] boot
[TEST:PASS] boot
[TEST:BEGIN] ring3_entry
[TEST:PASS] ring3_entry
[TEST:SUITE_COMPLETE] passed=2 failed=0" >"$log"

# Stay alive so the harness must terminate (and reap) the VM's process group.
while true; do
    sleep 1
done
