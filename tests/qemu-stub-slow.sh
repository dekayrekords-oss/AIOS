#!/bin/sh
# Stub QEMU for AIOS harness self-tests. No real hypervisor is required.
#
# A *slow but progressing* guest: it emits a test marker every
# $AIOS_STUB_DELAY seconds (default 12) and finishes the suite long after a
# flat 30-second timeout would have killed it, while never staying silent for
# longer than one delay. Everything it eventually emits is a PASS.
#
# This is the case the budget model exists for: a guest that is slow is not a
# guest that is hung, and the harness must not report the two the same way.
# It stays alive after the suite-complete marker, so the harness must
# terminate and reap its process group.

log=""
for arg in "$@"; do
    case "$arg" in
        file:*) log="${arg#file:}" ;;
    esac
done

: "${log:=/tmp/qemu-stub-slow-no-serial.log}"
: "${AIOS_STUB_DELAY:=12}"
: "${AIOS_STUB_TESTS:=4}"

printf '%s\n' "Hardware discovery complete." "Boot shell ready." >"$log"

i=1
while [ "$i" -le "$AIOS_STUB_TESTS" ]; do
    printf '[TEST:BEGIN] slow_test_%s\n' "$i" >>"$log"
    sleep "$AIOS_STUB_DELAY"
    printf '[TEST:PASS] slow_test_%s\n' "$i" >>"$log"
    i=$((i + 1))
done

printf '[TEST:SUITE_COMPLETE] passed=%s failed=0\n' "$AIOS_STUB_TESTS" >>"$log"

while true; do
    sleep 1
done
