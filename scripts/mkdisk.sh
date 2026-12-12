#!/usr/bin/env bash
# Build the host-side disk image tool and produce the FAT boot image.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
case "$TARGET_DIR" in
    /*) ;;
    *) TARGET_DIR="$ROOT/$TARGET_DIR" ;;
esac
cargo build -p aios-mkdisk --release --target-dir "$TARGET_DIR"
"$TARGET_DIR/release/aios-mkdisk" "$TARGET_DIR/disk.img" "$TARGET_DIR/x86_64-unknown-uefi/release/aios-kernel.efi"
echo "boot image: $TARGET_DIR/disk.img"
