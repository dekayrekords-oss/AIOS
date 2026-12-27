#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = simulation
cd "$GITHUB_WORKSPACE"
echo "5d05a4a37c246b8585e15477a8e5ce431773b6ba16840faebb2723487b1391c3  tests/robot-stability/replay.rs" | sha256sum --check
echo "a98436148484253cad9db8f06feefc1d4824c6db830e0dfab57cb78c8343c115  tests/robot-stability/witness.py" | sha256sum --check
echo "17628ee2466bebae76b012416f66138104ed6ba171df3e72cce52df32d0fbf80  tests/robot-stability/guest.py" | sha256sum --check
echo "ff86891be248954231c0ee41730d07a5028180fc7b1984ffc08d517eb89fd2ff  tests/robot-stability/runner.py" | sha256sum --check
echo "82900464ee0432222f1fe50875f020077b82506bfd8c9ee75ba433fbbb332d25  tests/robot-stability/observer.py" | sha256sum --check
echo "bbbbfeb9f179930ca5e6671e575816dedce642a2aabad4b6a4f43cd14c393436  tests/robot-stability/recovery.py" | sha256sum --check
python3 -I -B -u tests/robot-stability/guest.py simulation
