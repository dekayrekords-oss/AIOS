#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = package
cd "$GITHUB_WORKSPACE"
echo "f92b11e84e4b6d42c74b6cad25a1b1f74e6e8a1afc5af0e3351782c3d45d1b0b  tests/robot-stability/runner.py" | sha256sum --check
python3 -I -B tests/robot-stability/runner.py package
