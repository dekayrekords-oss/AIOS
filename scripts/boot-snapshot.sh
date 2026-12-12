#!/usr/bin/env bash
# Helper: boot the disk image for N seconds (default 25) with serial on stdout,
# log to target/boot.log, then kill qemu. Used to snapshot a session fast.
set -u
cd "$(dirname "$0")/.."
SECS="${1:-25}"
QEMU="${QEMU:-$HOME/aios-tools/src/qemu-build/qemu-system-x86_64-unsigned}"
CODE="$HOME/aios-tools/edk2-stable202605-r1-bin/x64/code.fd"
VARS="$HOME/aios-tools/edk2-stable202605-r1-bin/x64/vars.fd"
[ -f target/ovmf_vars.fd ] || cp -f "$VARS" target/ovmf_vars.fd

"$QEMU" \
    -machine pc,accel=tcg \
    -m 2048 \
    -display none \
    -monitor none \
    -no-reboot \
    -drive if=pflash,format=raw,readonly=on,file="$CODE" \
    -drive if=pflash,format=raw,file=target/ovmf_vars.fd \
    -drive file=target/disk.img,format=raw,if=ide \
    -device virtio-blk-pci,drive=blk0 \
    -drive if=none,id=blk0,file=target/scratch.img,format=raw \
    -nic user,model=virtio-net-pci \
    -serial stdio < /dev/null > target/boot.log 2>&1 &
GUEST=$!
sleep "$SECS"
kill "$GUEST" 2>/dev/null
wait "$GUEST" 2>/dev/null
echo "--- booted $SECS seconds; log follows ---"