#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = simulation
cd "$GITHUB_WORKSPACE"
echo "5d05a4a37c246b8585e15477a8e5ce431773b6ba16840faebb2723487b1391c3  tests/robot-stability/replay.rs" | sha256sum --check
echo "12f059d5358eb79cd5e8872c918e06a85dca25c694bbc98f664883480e831828  tests/robot-stability/witness.py" | sha256sum --check
echo "556938c346a681d31c2d0e7984245a3c4b57c6de3fd75a068bb39267bc43a118  tests/robot-stability/guest.py" | sha256sum --check
echo "92552753ea206ebe9453c649233eadf64d272b0f4738103dc66049ef10abd6bd  tests/robot-stability/runner.py" | sha256sum --check
echo "05e966d30f37ecd2e540ae7e02306ec1026135b85851c3d1e606b30db50006c6  tests/robot-stability/observer.py" | sha256sum --check
echo "171f04d7f67a24a2b497b29561741de4a4ad57282a2a15735de96307716c1124  tests/robot-stability/recovery.py" | sha256sum --check
echo "1ee378e9373c9d819ee0c0460895501a6571246075a722279ee7b7136d3ba4c9  tests/robot-stability/attention.rs" | sha256sum --check
echo "0e3dc2ce74836a3f32ab065a4e3b4e2cfa637c007d66bf1a784050b2b9d9a51f  tests/robot-stability/disk.py" | sha256sum --check
echo "eb44eadb61ecbdb67e764f5901a2da58c868302325f3e038d499737ed1e13eeb  tests/robot-stability/probe.py" | sha256sum --check
python3 -I -B -u tests/robot-stability/guest.py simulation
