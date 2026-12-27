#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = simulation
cd "$GITHUB_WORKSPACE"
echo "5d05a4a37c246b8585e15477a8e5ce431773b6ba16840faebb2723487b1391c3  tests/robot-stability/replay.rs" | sha256sum --check
echo "a98436148484253cad9db8f06feefc1d4824c6db830e0dfab57cb78c8343c115  tests/robot-stability/witness.py" | sha256sum --check
echo "9fd36f3d30f3302ee5654f4c36273c5363c0a759a30ac9949e3fe2bb94f79e93  tests/robot-stability/guest.py" | sha256sum --check
echo "3a6c72d1700b2751827cb3cc65c692d46362dbf1ce7ebb5d37e091af0ebe216e  tests/robot-stability/runner.py" | sha256sum --check
echo "82900464ee0432222f1fe50875f020077b82506bfd8c9ee75ba433fbbb332d25  tests/robot-stability/observer.py" | sha256sum --check
echo "bbbbfeb9f179930ca5e6671e575816dedce642a2aabad4b6a4f43cd14c393436  tests/robot-stability/recovery.py" | sha256sum --check
python3 -I -B -u tests/robot-stability/guest.py simulation
