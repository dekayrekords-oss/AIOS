#!/usr/bin/env bash
set -euo pipefail
umask 077
cd "$GITHUB_WORKSPACE"
test "$#" -eq 1
echo "ef004c1fc1179b8a83f72f3377cb0906070d2dd8aa5e812f691a96f40897fa59  user/m2_llm_worker/src/main.rs" | sha256sum --check
echo "f33524271b2c4623c59dfabc04354ec0ec5565885633817586c8e09759137db6  tests/robot-stability/admit.sh" | sha256sum --check
echo "2db52ea2c358df11f574607414c3aea87a846700dafc08b5966b7566cec6e2a9  tests/robot-stability/continuity.sh" | sha256sum --check
case "$1" in
  memory-debug|memory-release)
    bash tests/robot-stability/admit.sh "$1"
    exec bash tests/robot-stability/continuity.sh "bounds-${1#memory-}"
    ;;
  library|kernel) exec bash tests/robot-stability/continuity.sh "$1" ;;
  *) exit 2 ;;
esac
