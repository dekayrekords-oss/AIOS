#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = simulation
cd "$GITHUB_WORKSPACE"
echo "5d05a4a37c246b8585e15477a8e5ce431773b6ba16840faebb2723487b1391c3  tests/robot-stability/replay.rs" | sha256sum --check
echo "1e8b06f32e139c610b75cdc75d96948ff8668b0af7b78e5c35aa56b436411b01  tests/robot-stability/witness.py" | sha256sum --check
echo "c84387af347dae3c1b8f075d6c09ee1c4dd9075a6715675ca5625b433474995f  tests/robot-stability/guest.py" | sha256sum --check
echo "53ec975c6ed327f1edc7a1fb72c016fca47d1eb2017ea15d9b4e72f465603532  tests/robot-stability/runner.py" | sha256sum --check
echo "82900464ee0432222f1fe50875f020077b82506bfd8c9ee75ba433fbbb332d25  tests/robot-stability/observer.py" | sha256sum --check
python3 -I -B -u tests/robot-stability/guest.py simulation
