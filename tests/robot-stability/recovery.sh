#!/usr/bin/env bash
set -euo pipefail
umask 077
cd "$GITHUB_WORKSPACE"
test "$#" -eq 1
echo "7bcd44151d0e4d59e56383410ecc1e8352d46b9ae41cb4b7396bdd013212cf16  user/m2_llm_worker/src/main.rs" | sha256sum --check
echo "271cb1a56aef5bc1b259773233779bf229090952ee89bb291338c865f9b42289  tests/robot-stability/admit.sh" | sha256sum --check
echo "9d9921f7f240fc02082d2c3d2ef1bb24c6979edc217d1b01b8b55a12faa78f8a  tests/robot-stability/continuity.sh" | sha256sum --check
case "$1" in
  memory-debug|memory-release)
    bash tests/robot-stability/admit.sh "$1"
    exec bash tests/robot-stability/continuity.sh "bounds-${1#memory-}"
    ;;
  library|kernel) exec bash tests/robot-stability/continuity.sh "$1" ;;
  *) exit 2 ;;
esac
