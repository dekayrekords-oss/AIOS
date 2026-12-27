#!/usr/bin/env bash
set -euo pipefail
umask 077
cd "$GITHUB_WORKSPACE"
test "$#" -eq 1
echo "f5da61cfee868ec55d1d606848e6a0ff80343c83c82982e0e9c3228cead31027  user/m2_llm_worker/src/main.rs" | sha256sum --check
echo "0e776b92177e03cbecd13f1c015c20c35bf3c0835f5995fdee656ae52b14064d  tests/robot-stability/admit.sh" | sha256sum --check
echo "02ab3ff24ddb7c33ab216d546efde77f54d7f200ba54ac041ee9e2eb934b1810  tests/robot-stability/continuity.sh" | sha256sum --check
case "$1" in
  memory-debug|memory-release)
    bash tests/robot-stability/admit.sh "$1"
    exec bash tests/robot-stability/continuity.sh "bounds-${1#memory-}"
    ;;
  library|kernel) exec bash tests/robot-stability/continuity.sh "$1" ;;
  *) exit 2 ;;
esac
