#!/bin/sh
# Stub QEMU for AIOS harness self-tests. No real hypervisor is required.
#
# Leaves behind a *foreign* log. Instead of writing the run's serial log, the
# stub points that path at a file outside every run directory: brand new,
# complete, and claiming "passed=2 failed=0".
#
# This is the shape of a shared or reused serial path — two runs racing onto
# one path, or a harness bug that resolves the log outside its own run
# directory. The content is fresh and green, so only the provenance check
# (run::verify_artifact -> ArtifactProblem::Foreign) can catch it. The harness
# must refuse to certify the run.

log=""
for arg in "$@"; do
    case "$arg" in
        file:*) log="${arg#file:}" ;;
    esac
done

: "${log:=/tmp/qemu-stub-foreign-no-serial.log}"
: "${TMPDIR:=/tmp}"

# Outside the per-run directory ($TMPDIR/aios-harness/aios-run-*/) on purpose.
foreign="${TMPDIR%/}/aios-foreign-serial.log"

printf '%s\n' \
    "Hardware discovery complete." \
    "Boot shell ready." \
    "[TEST:BEGIN] boot" \
    "[TEST:PASS] boot" \
    "[TEST:BEGIN] ring3_entry" \
    "[TEST:PASS] ring3_entry" \
    "[TEST:SUITE_COMPLETE] passed=2 failed=0" >"$foreign"

# Redirect the run's own serial-log path onto the foreign file.
rm -f "$log"
ln -s "$foreign" "$log"

# Stay alive so the harness must terminate (and reap) the VM's process group.
while true; do
    sleep 1
done
