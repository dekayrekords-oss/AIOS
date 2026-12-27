#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = simulation
cd "$GITHUB_WORKSPACE"
echo "5d05a4a37c246b8585e15477a8e5ce431773b6ba16840faebb2723487b1391c3  tests/robot-stability/replay.rs" | sha256sum --check
echo "12f059d5358eb79cd5e8872c918e06a85dca25c694bbc98f664883480e831828  tests/robot-stability/witness.py" | sha256sum --check
echo "56dc1e770ecb106728bc6cbfbc3d67c1bba5f7268b7000d4859160e9091f2023  tests/robot-stability/guest.py" | sha256sum --check
echo "b56e169c0f16d69d602be7822ceb13688eb33a99deabc909b71fcefbf75d3726  tests/robot-stability/runner.py" | sha256sum --check
echo "b482ecb321c08d7250fadc3eb05a237d59bb56a8b57e17c6b505ebdd794f11d3  tests/robot-stability/observer.py" | sha256sum --check
echo "171f04d7f67a24a2b497b29561741de4a4ad57282a2a15735de96307716c1124  tests/robot-stability/recovery.py" | sha256sum --check
echo "1ee378e9373c9d819ee0c0460895501a6571246075a722279ee7b7136d3ba4c9  tests/robot-stability/attention.rs" | sha256sum --check
echo "0e3dc2ce74836a3f32ab065a4e3b4e2cfa637c007d66bf1a784050b2b9d9a51f  tests/robot-stability/disk.py" | sha256sum --check
echo "eb44eadb61ecbdb67e764f5901a2da58c868302325f3e038d499737ed1e13eeb  tests/robot-stability/probe.py" | sha256sum --check
python3 -I -B -u tests/robot-stability/guest.py simulation
