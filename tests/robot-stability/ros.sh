#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = simulation
cd "$GITHUB_WORKSPACE"
echo "5d05a4a37c246b8585e15477a8e5ce431773b6ba16840faebb2723487b1391c3  tests/robot-stability/replay.rs" | sha256sum --check
echo "93b04265d5cc5a312d7a09ecce6e3c9ca7b80abe6853314f50025761c2a13e5d  tests/robot-stability/witness.py" | sha256sum --check
echo "dcbae58b7c6d24dbf7b1a5b4f6ec113df87b77c1c85439924d79873bfe983e22  tests/robot-stability/guest.py" | sha256sum --check
echo "ff86891be248954231c0ee41730d07a5028180fc7b1984ffc08d517eb89fd2ff  tests/robot-stability/runner.py" | sha256sum --check
echo "82900464ee0432222f1fe50875f020077b82506bfd8c9ee75ba433fbbb332d25  tests/robot-stability/observer.py" | sha256sum --check
echo "171f04d7f67a24a2b497b29561741de4a4ad57282a2a15735de96307716c1124  tests/robot-stability/recovery.py" | sha256sum --check
echo "1ee378e9373c9d819ee0c0460895501a6571246075a722279ee7b7136d3ba4c9  tests/robot-stability/attention.rs" | sha256sum --check
echo "0e3dc2ce74836a3f32ab065a4e3b4e2cfa637c007d66bf1a784050b2b9d9a51f  tests/robot-stability/disk.py" | sha256sum --check
echo "828111aa942139efeba180d1b34adfb72892d13a7655f79753b16e32b46350e3  tests/robot-stability/probe.py" | sha256sum --check
python3 -I -B -u tests/robot-stability/guest.py simulation
