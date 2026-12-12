#!/bin/sh
# Stub QEMU for AIOS harness self-tests. No real hypervisor is required.
#
# A *hung* guest: it prints a boot banner and then goes completely silent — no
# markers, no further output, forever. This is the failure mode a flat timeout
# and a progress-aware timeout agree on, and the harness must still report it
# as a failure rather than waiting for the whole total budget.
#
# The stub stays alive, so the harness must terminate and reap its process
# group: a hung guest must not leak a QEMU.

log=""
for arg in "$@"; do
    case "$arg" in
        file:*) log="${arg#file:}" ;;
    esac
done

: "${log:=/tmp/qemu-stub-hung-no-serial.log}"

printf '%s\n' \
    "Hardware discovery complete." \
    "Boot shell ready." \
    >"$log"

# Not a single further byte: the guest is wedged.
while true; do
    sleep 1
done
