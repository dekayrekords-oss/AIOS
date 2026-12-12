#!/usr/bin/env bash
# Boot AIOS in QEMU on x86_64 UEFI (OVMF), serial console on stdout.
#
# Configuration via environment:
#   QEMU       path to qemu-system-x86_64   (default: qemu-system-x86_64)
#   OVMF_CODE  path to OVMF code firmware   (default: $OVMF_DIR/code.fd)
#   OVMF_VARS  path to OVMF vars firmware   (default: $OVMF_DIR/vars.fd)
#   OVMF_DIR   directory containing code.fd/vars.fd (default: ~/aios-tools/edk2-*/x64)
set -euo pipefail
cd "$(dirname "$0")/.."

QEMU="${QEMU:-qemu-system-x86_64}"
OVMF_DIR="${OVMF_DIR:-$HOME/aios-tools/edk2-stable202605-r1-bin/x64}"
CODE="${OVMF_CODE:-$OVMF_DIR/code.fd}"
VARS="${OVMF_VARS:-$OVMF_DIR/vars.fd}"
SCRATCH="${SCRATCH:-target/scratch.img}"

[ -f target/disk.img ] || { echo "error: no target/disk.img (run ./scripts/mkdisk.sh first)" >&2; exit 1; }
command -v "$QEMU" >/dev/null 2>&1 || { echo "error: '$QEMU' not found; set QEMU=..." >&2; exit 1; }
[ -f "$CODE" ] || { echo "error: OVMF code firmware not found ($CODE)" >&2; exit 1; }
[ -f "$VARS" ] || { echo "error: OVMF vars firmware not found ($VARS)" >&2; exit 1; }

if [ ! -f "$SCRATCH" ]; then
    dd if=/dev/zero of="$SCRATCH" bs=1 count=0 seek=$((16 * 1024 * 1024)) 2>/dev/null
fi
cp -f "$VARS" target/ovmf_vars.fd

exec "$QEMU" \
    -machine pc,accel=tcg \
    -m 2048 \
    -display none \
    -monitor none \
    -no-reboot \
    -drive if=pflash,format=raw,readonly=on,file="$CODE" \
    -drive if=pflash,format=raw,file=target/ovmf_vars.fd \
    -drive file=target/disk.img,format=raw,if=ide \
    -device virtio-blk-pci,drive=blk0 \
    -drive if=none,id=blk0,file="$SCRATCH",format=raw \
    -nic user,model=virtio-net-pci \
    -serial stdio \
    "$@"