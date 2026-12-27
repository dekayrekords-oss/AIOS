#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = package
cd "$GITHUB_WORKSPACE"
echo "ee18741d9e4d6b8b430021b4cc2883b03133924a8f647cb8774d21cd6fdefb3a  tests/robot-stability/prepare.py" | sha256sum --check
python3 -I -B tests/robot-stability/prepare.py package
