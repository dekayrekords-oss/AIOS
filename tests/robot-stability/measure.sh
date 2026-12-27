#!/usr/bin/env bash
set -euo pipefail
umask 077
case "${1-}" in
  fresh|quiet|absent) ;;
  *) exit 1 ;;
esac
test "$#" -eq 1
cd "$GITHUB_WORKSPACE"
echo "7dbe5ba167c91a0e825e5b4247a27100a18b1ed4223878f854e9904c5574b500  tests/robot-stability/run.sh" | sha256sum --check
# Reuse the reviewed and pinned preparation only. No old suites run.
source <(sed -n '1,46p' tests/robot-stability/run.sh)
echo "6e797e8de3db3f0752024f2cdba2e4ca53d572af37ce0c35b5436e6698b49c5d  routes.py" | sha256sum --check
sha256sum --check reset.sha256
sha256sum records/{vision_reply,eye}.py routes.py
export PROFILE="$1"
echo "ea15e9224c9f4aca13aa0918213aa10ec5100b366d7a820559d1338cb2817895  additional.py" | sha256sum --check
echo "25c00682f771f2c1a3a4f5697ebda3360b796e00865938c7bf1700709c8ef278  variant.py" | sha256sum --check
python3 -I -B variant.py "$out/candidate"
(
    cd "$out/candidate"
    sha256sum routes.py additional.py verify_bridge.py reset.py stability/{recovery_b.py,pinned.json} records/{eye,vision_reply}.py > "$out/bindings"
    echo "61989fbcadee8e20f168292d258c1b0d892ae6c54703227c0dd1e487e16faf22  records/vision_reply.py" | sha256sum --check
    timeout 95 python3 -I -B routes.py | tee "$out/routes.log"
    grep -E "^ROUTES profile=$1 checks=95 wrong=0 alive=0$" "$out/routes.log"
    case "$1" in
    fresh)
        timeout 65 python3 -I -B additional.py | tee "$out/more.log"
        grep -F 'EXTRA normalized=636 legacy=13 compound=7 previews_declined=8 expiry=4 restored=4 alive=0' "$out/more.log"
        ;;
    quiet)
        timeout 80 python3 -I -B reset.py | tee "$out/reset.log"
        grep -F 'BOUNDARY_END checks=12 violations=0 invalid_controls=24 alive=0' "$out/reset.log"
        ;;
    absent)
        timeout 95 python3 -I -B stability/recovery_b.py "$out/candidate/stability/report.json"
        python3 -I -B verify_bridge.py stability/report.json
        ;;
    esac
    sha256sum --check "$out/bindings"
)
check_inputs
echo "752 inputs verified after $1"
echo "VERIFIED_PROFILE $1"
grep -E '^ROUTES profile=' "$out/routes.log" >> "$GITHUB_STEP_SUMMARY"
