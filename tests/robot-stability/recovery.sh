#!/usr/bin/env bash
set -euo pipefail
umask 077
cd "$GITHUB_WORKSPACE"
test "$#" -eq 1
echo "ef004c1fc1179b8a83f72f3377cb0906070d2dd8aa5e812f691a96f40897fa59  user/m2_llm_worker/src/main.rs" | sha256sum --check
echo "f33524271b2c4623c59dfabc04354ec0ec5565885633817586c8e09759137db6  tests/robot-stability/admit.sh" | sha256sum --check
echo "aa96da0944d25067ee57e45c58eec97c502e73d43e195f14c236079a4011937e  tests/robot-stability/continuity.sh" | sha256sum --check
case "$1" in
  memory-debug|memory-release)
    bash tests/robot-stability/admit.sh "$1"
    exec bash tests/robot-stability/continuity.sh "bounds-${1#memory-}"
    ;;
  library|kernel) exec bash tests/robot-stability/continuity.sh "$1" ;;
  *) exit 2 ;;
esac
