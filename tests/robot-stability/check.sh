#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = package
cd "$GITHUB_WORKSPACE"
echo "2013ea7120b67c611f28c994180c0f0370924ef663ec4ec96866c92fe316b1bd  tests/robot-stability/runner.py" | sha256sum --check
python3 -I -B tests/robot-stability/runner.py package
