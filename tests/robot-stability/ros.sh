#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = simulation
cd "$GITHUB_WORKSPACE"
echo "5d05a4a37c246b8585e15477a8e5ce431773b6ba16840faebb2723487b1391c3  tests/robot-stability/replay.rs" | sha256sum --check
echo "4971ecce6f6c1b189bf30db3efd28178723f12c5efde63d32cd107856491e31d  tests/robot-stability/witness.py" | sha256sum --check
echo "16db6ce559620dbb3052ea68d55d2100b92991ef4de1a62278a6acb4ee1236ef  tests/robot-stability/guest.py" | sha256sum --check
echo "672f16ee211c79a885912c139e6d69fbad1b8ef13429223489ea63c7c57c22fb  tests/robot-stability/runner.py" | sha256sum --check
echo "c4713eef2c7e2dcd9220f182e24fbee5c1ddf433c23ebdaa13156bc51fbd7024  tests/robot-stability/observer.py" | sha256sum --check
echo "171f04d7f67a24a2b497b29561741de4a4ad57282a2a15735de96307716c1124  tests/robot-stability/recovery.py" | sha256sum --check
echo "1ee378e9373c9d819ee0c0460895501a6571246075a722279ee7b7136d3ba4c9  tests/robot-stability/attention.rs" | sha256sum --check
echo "0e3dc2ce74836a3f32ab065a4e3b4e2cfa637c007d66bf1a784050b2b9d9a51f  tests/robot-stability/disk.py" | sha256sum --check
echo "03bad089f00240fcd13c6fda6afe2c000899ac487159a648ee50734efd8b4a4e  tests/robot-stability/probe.py" | sha256sum --check
echo "3bf7801e9b418b20b2217ce4e01b426dbf77b2691eb9305697b127a60d73d12e  tests/robot-stability/display.py" | sha256sum --check
/usr/bin/python3 -I -B -u tests/robot-stability/guest.py simulation
