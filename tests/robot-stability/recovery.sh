#!/usr/bin/env bash
set -euo pipefail
umask 077
cd "$GITHUB_WORKSPACE"
test "$#" -eq 1
echo "93291b6e716c1fb5c96bce7a317885e817537a83ec455fd767f7c54857c3f27b  user/m2_llm_worker/src/main.rs" | sha256sum --check
echo "f33524271b2c4623c59dfabc04354ec0ec5565885633817586c8e09759137db6  tests/robot-stability/admit.sh" | sha256sum --check
echo "674d6a21fe78adedf0b65a8c10de43aa1b4bdbe72ece309022f35664d3fae7f4  tests/robot-stability/continuity.sh" | sha256sum --check
case "$1" in
  memory-debug|memory-release)
    bash tests/robot-stability/admit.sh "$1"
    exec bash tests/robot-stability/continuity.sh "bounds-${1#memory-}"
    ;;
  library|kernel) exec bash tests/robot-stability/continuity.sh "$1" ;;
  *) exit 2 ;;
esac
