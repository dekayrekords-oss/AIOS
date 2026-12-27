#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = simulation
cd "$GITHUB_WORKSPACE"
echo "5d05a4a37c246b8585e15477a8e5ce431773b6ba16840faebb2723487b1391c3  tests/robot-stability/replay.rs" | sha256sum --check
echo "ee366b121936e2160b5cd50375c57517b9a955f06dcc449f2cfa624735bb2863  tests/robot-stability/witness.py" | sha256sum --check
echo "ab8d80c27155902d8ae25d169e5d0fa75983ab850c83746f1324cc65aaea438b  tests/robot-stability/guest.py" | sha256sum --check
echo "39d66828badd25bea6b3b46a1b94058ba3d9df1d45fd65462fbdc69c6f1866fe  tests/robot-stability/runner.py" | sha256sum --check
echo "b482ecb321c08d7250fadc3eb05a237d59bb56a8b57e17c6b505ebdd794f11d3  tests/robot-stability/observer.py" | sha256sum --check
echo "171f04d7f67a24a2b497b29561741de4a4ad57282a2a15735de96307716c1124  tests/robot-stability/recovery.py" | sha256sum --check
echo "1ee378e9373c9d819ee0c0460895501a6571246075a722279ee7b7136d3ba4c9  tests/robot-stability/attention.rs" | sha256sum --check
echo "0e3dc2ce74836a3f32ab065a4e3b4e2cfa637c007d66bf1a784050b2b9d9a51f  tests/robot-stability/disk.py" | sha256sum --check
echo "828111aa942139efeba180d1b34adfb72892d13a7655f79753b16e32b46350e3  tests/robot-stability/probe.py" | sha256sum --check
python3 -I -B -u tests/robot-stability/guest.py simulation
