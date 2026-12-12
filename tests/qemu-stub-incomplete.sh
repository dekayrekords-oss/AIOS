#!/bin/sh
# Stub QEMU for AIOS harness self-tests. No real hypervisor is required.
#
# Leaves behind an *incomplete* log: the guest is killed mid-write, so the
# final line has no newline and no [TEST:SUITE_COMPLETE] marker was ever
# emitted. Every marker that is present says PASS.
#
# The harness must refuse to pass this: an unfinished suite is a failure, and
# a log cut off mid-line is a failure, even though nothing in the log says
# FAIL.

log=""
for arg in "$@"; do
    case "$arg" in
        file:*) log="${arg#file:}" ;;
    esac
done

: "${log:=/tmp/qemu-stub-incomplete-no-serial.log}"

# Deliberately no trailing newline on the last line: the write was cut short.
printf '%s' "Hardware discovery complete.
Boot shell ready.
[TEST:BEGIN] boot
[TEST:PASS] boot
[TEST:BEGIN] ring3_entry
[TEST:PASS] ring3_entry
[TEST:BEGIN] syscall
[TEST:PA" >"$log"

# Stay alive so the harness must terminate (and reap) the VM's process group.
while true; do
    sleep 1
done
