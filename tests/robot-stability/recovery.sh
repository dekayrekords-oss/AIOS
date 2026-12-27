#!/usr/bin/env bash
set -euo pipefail
umask 077
cd "$GITHUB_WORKSPACE"
test "$#" -eq 1
echo "ef004c1fc1179b8a83f72f3377cb0906070d2dd8aa5e812f691a96f40897fa59  user/m2_llm_worker/src/main.rs" | sha256sum --check
echo "271cb1a56aef5bc1b259773233779bf229090952ee89bb291338c865f9b42289  tests/robot-stability/admit.sh" | sha256sum --check
echo "6a60d9cc52f0cda6488bdc45e134fa259cb76343ce6ed629bbbd607a6bbb366f  tests/robot-stability/continuity.sh" | sha256sum --check
case "$1" in
  memory-debug|memory-release)
    bash tests/robot-stability/admit.sh "$1"
    exec bash tests/robot-stability/continuity.sh "bounds-${1#memory-}"
    ;;
  library|kernel) exec bash tests/robot-stability/continuity.sh "$1" ;;
  *) exit 2 ;;
esac
