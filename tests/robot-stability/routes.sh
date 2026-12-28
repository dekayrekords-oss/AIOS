#!/usr/bin/env bash
set -euo pipefail
umask 077
case "${1-}" in
  fresh|quiet|absent) ;;
  *) exit 1 ;;
esac
test "$#" -eq 1
cd "$GITHUB_WORKSPACE"
echo "c2beaf70888ebe91aafe77412ec6d05c11c5add380f99b38983eadf2715a5623  tests/robot-stability/run.sh" | sha256sum --check
# Reuse the reviewed and pinned preparation only. No old suites run.
source <(sed -n '1,46p' tests/robot-stability/run.sh)
echo "6e797e8de3db3f0752024f2cdba2e4ca53d572af37ce0c35b5436e6698b49c5d  routes.py" | sha256sum --check
sha256sum --check reset.sha256
sha256sum records/{vision_reply,eye}.py routes.py
export PROFILE="$1"
result=0
timeout 95 python3 -I -B routes.py > "$out/routes.log" 2>&1 || result=$?
cat "$out/routes.log"
check_inputs
echo "752 inputs verified after $1"
grep -E '^ROUTES profile=' "$out/routes.log" >> "$GITHUB_STEP_SUMMARY"
test "$result" = 0
grep -E "^ROUTES profile=$1 checks=[0-9]+ wrong=0 alive=0$" "$out/routes.log"
