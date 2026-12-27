#!/usr/bin/env bash
set -euo pipefail
umask 077
cd "$GITHUB_WORKSPACE"
test "$#" -eq 1
echo "5a3e41cebaab09fa792e706609ef7b7c565320915abb0859e56930fc9c3d2198  user/m2_llm_worker/src/main.rs" | sha256sum --check
echo "0e776b92177e03cbecd13f1c015c20c35bf3c0835f5995fdee656ae52b14064d  tests/robot-stability/admit.sh" | sha256sum --check
echo "397f7435ff8cd1a3ccb7cf5781c34c49a812987760acb5c2c6e2c867ecc89f47  tests/robot-stability/continuity.sh" | sha256sum --check
case "$1" in
  memory-debug|memory-release)
    bash tests/robot-stability/admit.sh "$1"
    exec bash tests/robot-stability/continuity.sh "bounds-${1#memory-}"
    ;;
  library|kernel) exec bash tests/robot-stability/continuity.sh "$1" ;;
  *) exit 2 ;;
esac
