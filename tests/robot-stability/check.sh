#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = package
cd "$GITHUB_WORKSPACE"
echo "789aa6ccc5172ea6f0d3ff0f2aebbd33fed2ad8dba0dda88c59e626e7be3ae1f  tests/robot-stability/runner.py" | sha256sum --check
python3 -I -B tests/robot-stability/runner.py package
