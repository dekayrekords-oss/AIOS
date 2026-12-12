#!/usr/bin/env bash
# Build the AIOS kernel for the x86_64 UEFI target.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
case "$TARGET_DIR" in
    /*) ;;
    *) TARGET_DIR="$ROOT/$TARGET_DIR" ;;
esac
# `set -u` rejects an empty "${FEATURES[@]}" on bash 3.2, so the two
# invocations stay separate.
#
# KBD_TELEMETRY is the only route selector this script reads, and it is an
# environment value, so no build-input digest can see it: measured at
# a1e1a57, `KBD_TELEMETRY=1` produces a 2051584-byte EFI whose sha256 is
# 55081fd45f4a... while the unset route produces 2022400 bytes at
# 32ded79e3b49..., from the same commit with the same `git_dirty=1` and
# the same dirty-tree `source_digest`. xtask::provenance records the resolved route as
# `kernel_route=` in the resolved target directory's `disk.img.provenance` and refuses to boot an
# image whose recorded route is not the one this environment selects, so
# this case has to agree with `xtask::provenance::kernel_route_of`, which
# reads the inherited environment of the same process that built here.
# Anything other than the four spellings below is refused rather than
# silently folded into the default route: `KBD_TELEMETRY=true` used to
# build an unrecorded default-route kernel and read like a recorder run.
case "${KBD_TELEMETRY-}" in
    ""|0)
        cargo build -p aios-kernel --target x86_64-unknown-uefi --release --target-dir "$TARGET_DIR"
        route=default
        ;;
    1)
        cargo build -p aios-kernel --target x86_64-unknown-uefi --release --features kbd-telemetry --target-dir "$TARGET_DIR"
        route=kbd-telemetry
        ;;
    *)
        echo "refused: KBD_TELEMETRY=${KBD_TELEMETRY} is not one of unset, \"\", \"0\", \"1\"; this script builds either the default kernel or the kbd-telemetry one, and the provenance record says which" >&2
        exit 2
        ;;
esac
echo "kernel: $TARGET_DIR/x86_64-unknown-uefi/release/aios-kernel.efi route=$route"
