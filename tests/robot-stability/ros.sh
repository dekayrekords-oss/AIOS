#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = simulation
cd "$GITHUB_WORKSPACE"
echo "5d05a4a37c246b8585e15477a8e5ce431773b6ba16840faebb2723487b1391c3  tests/robot-stability/replay.rs" | sha256sum --check
echo "ba61a27c216e12dc2b4e790714e5470ca84f28a90fc1116b8aea797edc5acc06  tests/robot-stability/witness.py" | sha256sum --check
echo "bc250c01d0c77d08cdaf44cd0d987369010572f69e49b6961304ac8969d3eb9c  tests/robot-stability/guest.py" | sha256sum --check
echo "3a6c72d1700b2751827cb3cc65c692d46362dbf1ce7ebb5d37e091af0ebe216e  tests/robot-stability/runner.py" | sha256sum --check
echo "82900464ee0432222f1fe50875f020077b82506bfd8c9ee75ba433fbbb332d25  tests/robot-stability/observer.py" | sha256sum --check
python3 -I -B -u tests/robot-stability/guest.py simulation
