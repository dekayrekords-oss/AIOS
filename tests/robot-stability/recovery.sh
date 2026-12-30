#!/usr/bin/env bash
set -euo pipefail
umask 077
cd "$GITHUB_WORKSPACE"
test "$#" -eq 1
echo "ea5061249c699533babb748b0507e3e472d1d1a6af0b988a20cc56e99440e4b7  user/m2_llm_worker/src/main.rs" | sha256sum --check
echo "f33524271b2c4623c59dfabc04354ec0ec5565885633817586c8e09759137db6  tests/robot-stability/admit.sh" | sha256sum --check
echo "468fd03cba218876236186363b94b0a9291104f116b57bca3266a22bab362959  tests/robot-stability/continuity.sh" | sha256sum --check
case "$1" in
  memory-debug|memory-release)
    bash tests/robot-stability/admit.sh "$1"
    exec bash tests/robot-stability/continuity.sh "bounds-${1#memory-}"
    ;;
  library|kernel) exec bash tests/robot-stability/continuity.sh "$1" ;;
  *) exit 2 ;;
esac
