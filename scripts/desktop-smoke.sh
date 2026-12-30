#!/usr/bin/env bash
# Interactive desktop capture starts a guest. Host-only modes are --plan,
# --self-test and (for the smoke verifier) --check-frames.
set -euo pipefail
umask 077
HERE="$(cd "$(dirname "$0")" && pwd)"
if [[ ${1:-} == --self-test ]]; then
  [[ $# == 1 ]] || exit 2
  bash -n "$HERE/desktop-smoke.sh"
  bash -n "$HERE/desktop-shot.sh"
  python3 -I -B "$HERE/test_desktop_smoke.py" -v
  echo "[self-test] PASS"
  exit 0
fi
exec python3 -I -B "$HERE/desktop_smoke.py" smoke "$@"
