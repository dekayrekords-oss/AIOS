#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = nvdisplay
cd "$GITHUB_WORKSPACE"
echo "5d05a4a37c246b8585e15477a8e5ce431773b6ba16840faebb2723487b1391c3  tests/robot-stability/replay.rs" | sha256sum --check
echo "4971ecce6f6c1b189bf30db3efd28178723f12c5efde63d32cd107856491e31d  tests/robot-stability/witness.py" | sha256sum --check
echo "22c62c63ecd99fff553853d46f6d5894314d48d3600f022844fec13eaf6e85c6  tests/robot-stability/nv_capture.py" | sha256sum --check
echo "4178ec8a062b825589c7df785f3ddb337eaa87378849548aabea1d8240d1dac8  tests/robot-stability/nv_monitor.py" | sha256sum --check
echo "04a897c37e74c45edd40b4223b14983e0fd52de71a653bc9ecedc837a750897e  tests/robot-stability/runner.py" | sha256sum --check
echo "4e40d08ddad9d812c3b78d9589c929490c6ac7e587eacd2b9314cb449b576af4  tests/robot-stability/observer.py" | sha256sum --check
echo "171f04d7f67a24a2b497b29561741de4a4ad57282a2a15735de96307716c1124  tests/robot-stability/recovery.py" | sha256sum --check
echo "1ee378e9373c9d819ee0c0460895501a6571246075a722279ee7b7136d3ba4c9  tests/robot-stability/attention.rs" | sha256sum --check
echo "0e3dc2ce74836a3f32ab065a4e3b4e2cfa637c007d66bf1a784050b2b9d9a51f  tests/robot-stability/disk.py" | sha256sum --check
echo "5f7d07c5cceeeb7e6611fb70babc98ec1ebdf8891e650292464e6ae007fee3c8  tests/robot-stability/probe.py" | sha256sum --check
echo "3bf7801e9b418b20b2217ce4e01b426dbf77b2691eb9305697b127a60d73d12e  tests/robot-stability/display.py" | sha256sum --check
/usr/bin/python3 -I -B -u tests/robot-stability/nv_monitor.py simulation
