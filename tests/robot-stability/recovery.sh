#!/usr/bin/env bash
set -euo pipefail
umask 077
cd "$GITHUB_WORKSPACE"
test "$#" -eq 1
echo "73ad5ab3c47a94fb5398874aa0bbc1230e0c65f8134734fef3806a27ea26f297  user/m2_llm_worker/src/main.rs" | sha256sum --check
echo "f33524271b2c4623c59dfabc04354ec0ec5565885633817586c8e09759137db6  tests/robot-stability/admit.sh" | sha256sum --check
echo "1c8be670520ba61591ea73508c0861ae5037c03d3f6072d8ada482eac5a2d4a4  tests/robot-stability/continuity.sh" | sha256sum --check
case "$1" in
  memory-debug|memory-release)
    bash tests/robot-stability/admit.sh "$1"
    exec bash tests/robot-stability/continuity.sh "bounds-${1#memory-}"
    ;;
  library|kernel) exec bash tests/robot-stability/continuity.sh "$1" ;;
  *) exit 2 ;;
esac
