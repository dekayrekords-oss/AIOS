#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = package
cd "$GITHUB_WORKSPACE"
echo "3071432c211c8ad7bc2671e8103015236e53e7061dea56c14c6d2916fc586f24  tests/robot-stability/runner.py" | sha256sum --check
python3 -I -B tests/robot-stability/runner.py package
