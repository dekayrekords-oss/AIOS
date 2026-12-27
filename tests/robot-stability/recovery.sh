#!/usr/bin/env bash
set -euo pipefail
umask 077
cd "$GITHUB_WORKSPACE"
test "$#" -eq 1
echo "df31b7c08a85bba081befb21a82593c799285263ee9c2a31d51708941f9f7568  user/m2_llm_worker/src/main.rs" | sha256sum --check
echo "271cb1a56aef5bc1b259773233779bf229090952ee89bb291338c865f9b42289  tests/robot-stability/admit.sh" | sha256sum --check
echo "de47dfc2b47d073ba9e58c20863d8376a63dfe88edefa5577cfe62d9061c1600  tests/robot-stability/continuity.sh" | sha256sum --check
case "$1" in
  memory-debug|memory-release)
    bash tests/robot-stability/admit.sh "$1"
    exec bash tests/robot-stability/continuity.sh "bounds-${1#memory-}"
    ;;
  library|kernel) exec bash tests/robot-stability/continuity.sh "$1" ;;
  *) exit 2 ;;
esac
