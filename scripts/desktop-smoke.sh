#!/usr/bin/env bash
# Desktop smoke harness (DESKTOP-4).
#
# Judges a real, unattended desktop boot through scripts/desktop-shot.sh (which
# owns the QEMU/QMP boot, the [DESKTOP:READY] wait and the screendumps):
#   1. boot the desktop machine (boots straight into the session; `gui` runs
#      the self-test battery first), require [DESKTOP:READY], baseline frame;
#   2. type a command through QMP `sendkey`, take a second frame;
#   3. judge PASS only if the baseline is non-blank, the top bar/title has
#      pixels, and the terminal region changed after the keys.
# A negative control (--machine minimal) must be reported as FAIL.
#
#   scripts/desktop-smoke.sh [--self-test] [--machine NAME] [--smp N]
#                            [--memory MB] [--wait SECS] [--out PNG]
#                            [--keys STR] [--expect PASS|FAIL]
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"

MACHINE=desktop
SMP=1
MEM=2048
WAIT=240
KEYS=help
EXPECT=PASS
OUT="${TMPDIR:-/tmp}/aios-desktop-smoke.png"

usage() {
  cat <<USAGE
Usage: scripts/desktop-smoke.sh [--self-test] [--machine NAME] [--smp N]
                                [--memory MB] [--wait SECS] [--out PNG]
                                [--keys STR] [--expect PASS|FAIL]
USAGE
}

self_test() {
  bash -n "$0"
  bash -n "$ROOT/scripts/desktop-shot.sh"
  echo "[self-test] desktop-smoke syntax OK"
  echo "[self-test] PASS"
  exit 0
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --self-test) self_test ;;
    --machine) MACHINE="$2"; shift 2 ;;
    --smp) SMP="$2"; shift 2 ;;
    --memory) MEM="$2"; shift 2 ;;
    --wait) WAIT="$2"; shift 2 ;;
    --out) OUT="$2"; shift 2 ;;
    --keys) KEYS="$2"; shift 2 ;;
    --expect) EXPECT="$2"; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "unknown arg: $1" >&2; usage; exit 2 ;;
  esac
done

case "$EXPECT" in PASS|FAIL) ;; *) echo "bad --expect: $EXPECT" >&2; exit 2 ;; esac

BASE="${OUT%.png}"
PPM1="${BASE}.before.ppm"
PPM2="${BASE}.after.ppm"
PNG1="${BASE}.before.png"
PNG2="${BASE}.after.png"
SERIAL="${BASE}.serial.log"
rm -f "$PPM1" "$PPM2" "$PNG1" "$PNG2" "$SERIAL"

# Monitor script: baseline frame (before keys), then the keys, then a second
# frame. desktop-shot appends its own final screendump to OUT after these.
MON_ARGS=(--monitor-line "screendump $PPM1")
for ((i = 0; i < ${#KEYS}; i++)); do
  c="${KEYS:$i:1}"
  case "$c" in
    ' ') MON_ARGS+=(--sendkey spc) ;;
    $'\n') MON_ARGS+=(--sendkey ret) ;;
    *) MON_ARGS+=(--sendkey "$c") ;;
  esac
done
MON_ARGS+=(--sendkey ret)
MON_ARGS+=(--monitor-line "screendump $PPM2")

echo "desktop-smoke: machine=$MACHINE smp=$SMP mem=$MEM wait=${WAIT}s keys='$KEYS' expect=$EXPECT"
echo "desktop-smoke: out=$OUT serial=$SERIAL"

shot_rc=0
"$ROOT/scripts/desktop-shot.sh" --machine "$MACHINE" --smp "$SMP" --memory "$MEM" \
  --wait "$WAIT" --out "$OUT" --require-marker \
  ${MON_ARGS[@]+"${MON_ARGS[@]}"} || shot_rc=$?

if [[ $shot_rc -ne 0 ]]; then
  echo "desktop-smoke: FAIL - desktop-shot exited $shot_rc"
  if [[ "$EXPECT" == FAIL ]]; then
    echo "desktop-smoke: RESULT=FAIL (expected negative control) rc=0"
    exit 0
  fi
  echo "desktop-smoke: RESULT=FAIL rc=1"
  exit 1
fi

# Convert the two extra PPMs (desktop-shot converts only the final one).
for pair in "$PPM1:$PNG1" "$PPM2:$PNG2"; do
  p="${pair%%:*}"; g="${pair##*:}"
  if [[ ! -s "$p" ]]; then
    echo "desktop-smoke: FAIL - no screendump at $p" >&2
    if [[ "$EXPECT" == FAIL ]]; then echo "desktop-smoke: RESULT=FAIL rc=0"; exit 0; fi
    echo "desktop-smoke: RESULT=FAIL rc=1"; exit 1
  fi
  cargo run --release --manifest-path xtask/Cargo.toml -- ppm-to-png --in "$p" --out "$g" >/dev/null 2>&1
done

# Judge the frames.
set +e
python3 - "$PNG1" "$PNG2" <<'PY'
import sys
from PIL import Image

fail = []
try:
    a = Image.open(sys.argv[1]).convert("RGB")
    b = Image.open(sys.argv[2]).convert("RGB")
except Exception as exc:
    print(f"desktop-smoke: FAIL - cannot open PNGs: {exc}", file=sys.stderr)
    sys.exit(2)

w, h = a.size
colors = a.getcolors(maxcolors=1 << 24)
if colors is not None and len(colors) == 1:
    fail.append("baseline screendump is blank (single color)")
band = [a.getpixel((x, y)) for y in range(0, min(40, h)) for x in range(0, w, 4)]
bright = [c for c in band if sum(c) > 60]
if len(bright) < 50:
    fail.append("top bar / window title pixels missing")
y0 = int(h * 0.4)
ra = [a.getpixel((x, y)) for y in range(y0, h) for x in range(0, w, 4)]
rb = [b.getpixel((x, y)) for y in range(y0, h) for x in range(0, w, 4)]
diff = sum(1 for ca, cb in zip(ra, rb) if ca != cb)
print(f"desktop-smoke: baseline={w}x{h} colors={'single' if colors is not None and len(colors)==1 else 'many'} top_bright={len(bright)} terminal_diff={diff}")
if diff < 100:
    fail.append("terminal did not change after typing keys")

if fail:
    for f in fail:
        print("desktop-smoke: FAIL - " + f, file=sys.stderr)
    sys.exit(1)
print("desktop-smoke: pixel checks PASS")
PY
judge_rc=$?
set -e

if [[ $judge_rc -ne 0 ]]; then
  echo "desktop-smoke: FAIL - pixel judgement exited $judge_rc"
  if [[ "$EXPECT" == FAIL ]]; then echo "desktop-smoke: RESULT=FAIL (expected) rc=0"; exit 0; fi
  echo "desktop-smoke: RESULT=FAIL rc=1"; exit 1
fi

echo "desktop-smoke: marker=present screendump=ok keys=ok pixels=ok"
echo "desktop-smoke: RESULT=PASS rc=0"
if [[ "$EXPECT" == FAIL ]]; then
  echo "desktop-smoke: FAIL - unexpected pass on negative control" >&2
  echo "desktop-smoke: RESULT=FAIL rc=1"; exit 1
fi
exit 0
