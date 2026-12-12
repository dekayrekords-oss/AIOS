#!/usr/bin/env bash
# Capture one frame of the AIOS desktop from a local QEMU run.
#
#   scripts/desktop-shot.sh [--wait SECS] [--out PNG] [--machine NAME]
#                           [--smp N] [--memory MB] [--require-marker]
#                           [--settle SECS] [--sendkey KEYS] [--monitor-line LINE]
#                           [--self-test]
#
# Boots a machine profile through `cargo xtask qemu` with the QEMU monitor on
# stdio, waits for the guest's serial log to carry `[DESKTOP:READY]` (or for
# SECS seconds to pass), asks the monitor for a screendump, quits the guest,
# converts the PPM QEMU wrote to a PNG with `cargo xtask ppm-to-png`, and
# reports whether the marker appeared.
#
# This is the quick local screenshot that shows a milestone;
# scripts/desktop-smoke.sh (DESKTOP-4) is the smoke test that judges a run. The
# QEMU lock and the machine-wide guest slot cap are the harness's own; this
# script adds no guest of its own and kills none.
#
# Why the monitor is driven from a pipe: xtask's `--screendump` mode puts the
# monitor on stdio and inherits stdin, so a feeder can type `screendump` into
# it. Nothing in the harness sends that command itself. `--serial-log` is what
# makes that combination legal at all: QEMU refuses two character devices on
# stdio, and the guest's serial would otherwise be the second one.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
WAIT=240
SETTLE=3
OUT="${TMPDIR:-/tmp}/aios-desktop-shot.png"
MONITOR_LINES=()
MACHINE=gui
SMP=1
MEM=2048
REQUIRE_MARKER=0

usage() {
  cat <<USAGE
Usage: scripts/desktop-shot.sh [--wait SECS] [--out PNG] [--machine NAME]
                               [--smp N] [--memory MB] [--require-marker]
                               [--self-test]

  --wait SECS        How long to wait for [DESKTOP:READY] before shooting anyway (default 240)
  --out PNG          Where the PNG goes (default \$TMPDIR/aios-desktop-shot.png)
  --machine NAME     Machine profile from tests/machines/ (default gui)
  --smp N            vCPU count (default 1)
  --memory MB        Guest memory in MiB (default 2048)
  --require-marker   Fail unless the serial log carried [DESKTOP:READY]
  --settle SECS      How long to wait after the marker before the first key (default 3)
  --sendkey KEYS     Type a key into the guest through the QEMU monitor
                     (`sendkey KEYS`); repeatable, sent in order
  --monitor-line L   Send one monitor command verbatim; repeatable, sent in order
                     after the keys. A `screendump PATH` line shoots an extra frame.
  --self-test        Check the script's own syntax and exit
USAGE
}

self_test() {
  bash -n "$0"
  echo "[self-test] desktop-shot syntax OK"
  echo "[self-test] PASS"
  exit 0
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --wait) WAIT="$2"; shift 2 ;;
    --out) OUT="$2"; shift 2 ;;
    --machine) MACHINE="$2"; shift 2 ;;
    --smp) SMP="$2"; shift 2 ;;
    --memory) MEM="$2"; shift 2 ;;
    --require-marker) REQUIRE_MARKER=1; shift ;;
    --settle) SETTLE="$2"; shift 2 ;;
    --sendkey) MONITOR_LINES+=("sendkey $2"); shift 2 ;;
    --monitor-line) MONITOR_LINES+=("$2"); shift 2 ;;
    --self-test) self_test ;;
    -h|--help) usage; exit 0 ;;
    *) echo "unknown arg: $1" >&2; usage; exit 2 ;;
  esac
done

PPM="${OUT%.png}.ppm"
LOG="${OUT%.png}.xtask.log"
SERIAL="${OUT%.png}.serial.log"
rm -f "$PPM" "$SERIAL"
cd "$ROOT"

echo "desktop-shot: machine=$MACHINE smp=$SMP mem=$MEM wait=${WAIT}s out=$OUT"
{
  # The desktop comes up after the guest's self-test battery, which takes a
  # minute or more under TCG, so the marker — not a stopwatch — says when to
  # shoot. The serial file appears once QEMU starts; until then the grep finds
  # nothing and the loop keeps waiting.
  DEADLINE=$(( $(date +%s) + WAIT ))
  while [[ $(date +%s) -lt $DEADLINE ]]; do
    if grep -q '\[DESKTOP:READY\]' "$SERIAL" 2>/dev/null; then
      break
    fi
    sleep 1
  done
  # Let the shell's first prompt and the first frames land.
  sleep "$SETTLE"
  # Anything the caller asked for, in order, a second apart: the guest polls its
  # keyboard, so a key sent back to back with the next command would race it.
  for line in ${MONITOR_LINES+"${MONITOR_LINES[@]}"}; do
    printf '%s\n' "$line"
    sleep 1
  done
  printf 'screendump %s\n' "$PPM"
  sleep 2
  printf 'quit\n'
} | cargo run --release --manifest-path xtask/Cargo.toml -- \
      qemu --machine "$MACHINE" --smp "$SMP" --memory "$MEM" \
      --serial-log "$SERIAL" --screendump "$PPM" \
      > "$LOG" 2>&1

if [[ ! -s "$PPM" ]]; then
  echo "desktop-shot: FAIL - QEMU wrote no screendump at $PPM (see $LOG)" >&2
  exit 1
fi

cargo run --release --manifest-path xtask/Cargo.toml -- ppm-to-png --in "$PPM" --out "$OUT"

MARKER=no
if [[ -s "$SERIAL" ]]; then
  if grep -q '\[DESKTOP:READY\]' "$SERIAL"; then
    MARKER=yes
  fi
  echo "desktop-shot: serial=$SERIAL marker=$MARKER"
else
  echo "desktop-shot: no serial log at $SERIAL"
fi

if [[ "$REQUIRE_MARKER" == 1 && "$MARKER" != yes ]]; then
  echo "desktop-shot: FAIL - [DESKTOP:READY] did not appear" >&2
  exit 1
fi

echo "desktop-shot: DONE $OUT"
