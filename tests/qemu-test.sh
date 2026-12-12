#!/usr/bin/env bash
# Automated QEMU boot test for AIOS.
#
# This is a thin wrapper around the authoritative Rust harness
# (`cargo xtask test`). All isolation (unique temp directory per run, isolated
# disk / OVMF variables / scratch disk / serial log), process-group tracking,
# log stabilization, artifact preservation, and exit-status semantics live in
# xtask/src/. This script is kept only for ad-hoc local invocation.
#
# Usage:
#   tests/qemu-test.sh [FILTER] [--machine NAME]
#
# Env:
#   QEMU         path to qemu-system-x86_64 (else PATH, else QEMU_FALLBACK)
#   QEMU_FALLBACK  configurable fallback when QEMU and PATH both miss
#   OVMF_DIR     directory containing code.fd/vars.fd
#
set -euo pipefail
cd "$(dirname "$0")/.."
exec cargo xtask test "$@"
