#!/usr/bin/env bash
# Run an AIOS gate locally on this Mac with one command.
#
#   scripts/local-gate.sh --machine fatfs --smp 2 --runs 1 [--accel tcg|kvm]
#
# Mirrors scripts/remote-gate.sh's args and table output (Results, tok_s,
# VALIDATION, kernel_efi_sha256, FAIL lines) but runs xtask locally. It takes a
# single-slot lock (mkdir is atomic; macOS has no flock by default, so the lock
# dir holds the owner pid and a stale pid is cleaned up) so only one guest run
# happens at a time on this Mac, and waits for load1 < 8 before each boot
# (GATE_WAIT_MAX, default 2700s, bounds that wait; heartbeats name the
# top CPU process).
# Nothing is pushed. The lock and its helpers can be sourced by
# scripts/local-gate-test.sh, which exercises them without booting a guest.
set -uo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"

LOCK_ROOT="${AIOS_LOCAL_GATE_LOCK_ROOT:-/tmp}"
LOCK_DIR="$LOCK_ROOT/aios-local-gate.lock"
PID_FILE="$LOCK_DIR/pid"
LOCK_RETRY_SECS="${AIOS_LOCAL_GATE_LOCK_RETRY:-5}"
LOCK_WAIT_MAX="${AIOS_LOCAL_GATE_LOCK_WAIT:-600}"
# Quiet-host wait bounds (seconds). GATE_WAIT_MAX is the give-up deadline;
# the wait heartbeats every GATE_WAIT_REPORT seconds naming load1 and the
# top CPU process, so a busy host explains itself instead of hanging mute.
GATE_WAIT_MAX="${GATE_WAIT_MAX:-2700}"
GATE_WAIT_POLL="${GATE_WAIT_POLL:-30}"
GATE_WAIT_REPORT="${GATE_WAIT_REPORT:-300}"

die() { echo "local-gate: $*" >&2; exit 1; }
usage() {
  sed -n '2,9p' "$0" | sed 's/^# \{0,1\}//'
  echo
  echo "Options:"
  echo "  --machine NAME     xtask --machine (default: fatfs)"
  echo "  --smp N            guest CPUs (default: 2)"
  echo "  --runs N           number of boots (default: 1)"
  echo "  --accel tcg|kvm    request an accelerator; only passed through if the"
  echo "                     local xtask supports --accel or AIOS_ACCEL"
  echo "  GATE_WAIT_MAX=N    max seconds to wait for a quiet host (default: 2700);"
  echo "                     heartbeat every 300s names load1 + top CPU process"
  echo "  -h, --help         this help"
}

# --- single-slot lock -------------------------------------------------------
# mkdir is the atomic operation on macOS (no flock). The winner writes its pid
# into PID_FILE; a lock whose pid file is missing, malformed, or names a dead
# process is stale and is removed. Losers poll until the holder releases.
acquire_lock() {
  local waited=0 owner
  while :; do
    if mkdir "$LOCK_DIR" 2>/dev/null; then
      echo $$ > "$PID_FILE"
      return 0
    fi
    owner="$(cat "$PID_FILE" 2>/dev/null)"
    if [[ "$owner" =~ ^[0-9]+$ ]] && ! kill -0 "$owner" 2>/dev/null; then
      # A live owner is never evicted; only a dead (or malformed) one.
      :
    elif [ -n "$owner" ] && ! [[ "$owner" =~ ^[0-9]+$ ]]; then
      :
    elif [ -z "$owner" ]; then
      :
    else
      if [ $waited -eq 0 ]; then
        echo "local-gate: waiting for lock held by pid $owner"
      fi
      sleep "$LOCK_RETRY_SECS"; waited=$((waited+LOCK_RETRY_SECS))
      if [ $waited -ge "$LOCK_WAIT_MAX" ]; then
        die "timed out waiting for local-gate lock (pid $owner)"
      fi
      continue
    fi
    rm -rf "$LOCK_DIR" 2>/dev/null
  done
}

release_lock() {
  rm -rf "$LOCK_DIR" 2>/dev/null
}

# --- guest helpers ----------------------------------------------------------
qemu_pids() { ps -eo pid,args | grep '[q]emu-system-x86_64' | awk '{print $1}'; }
OUR_IDS=()
kill_ours() {
  local id pid
  # ${arr[@]+...} keeps bash 3.2 + set -u from erroring on an empty array.
  for id in ${OUR_IDS[@]+"${OUR_IDS[@]}"}; do
    ps -eo pid,args | grep -F "$id" | grep '[q]emu-system-x86_64' \
      | awk '{print $1}' | while read -r pid; do kill "$pid" 2>/dev/null; done
  done
}
load1() { uptime | sed -E 's/.*load averages?: ([0-9.]+).*/\1/'; }

# Top CPU process as "pid=<pid> user=<user> cpu=<pct>% cmd=<args, <=100c>",
# for the wait heartbeats. Informational only; never fatal.
top_cpu_process() {
  local line
  line="$(ps -eo pid,user,%cpu,args 2>/dev/null | tail -n +2 | sort -k3,3nr | head -1)"
  if [ -z "$line" ]; then
    echo "pid=? user=? cpu=? cmd=<none>"
    return 0
  fi
  echo "$line" | awk '{pid=$1; user=$2; cpu=$3; $1=$2=$3=""; sub(/^ +/,"");
    printf "pid=%s user=%s cpu=%s%% cmd=%s", pid, user, cpu, substr($0,1,100)}'
}

# Wait for a quiet window: load1 < 8. The single-slot lock already guarantees
# only one local-gate guest runs at a time on this Mac. Prints a heartbeat
# naming load1 and the top CPU process every GATE_WAIT_REPORT seconds, and
# gives up (return 1) after GATE_WAIT_MAX seconds, so a busy host fails
# loudly instead of hanging silently for hours.
wait_quiet() {
  local waited=0 l next_report=0
  case "$GATE_WAIT_MAX" in
    ''|*[!0-9]*) echo "local-gate: bad GATE_WAIT_MAX='$GATE_WAIT_MAX' (want seconds, default 2700)" >&2; return 1 ;;
  esac
  case "$GATE_WAIT_POLL" in
    ''|*[!0-9]*|0) echo "local-gate: bad GATE_WAIT_POLL='$GATE_WAIT_POLL' (want seconds >= 1)" >&2; return 1 ;;
  esac
  case "$GATE_WAIT_REPORT" in
    ''|*[!0-9]*|0) echo "local-gate: bad GATE_WAIT_REPORT='$GATE_WAIT_REPORT' (want seconds >= 1)" >&2; return 1 ;;
  esac
  while :; do
    l="$(load1)"
    if awk -v v="$l" 'BEGIN{exit !(v<8)}'; then return 0; fi
    if [ $waited -ge $next_report ]; then
      echo "waiting: load1=$l (need load1<8) waited=${waited}s top_cpu: $(top_cpu_process)"
      next_report=$((waited + GATE_WAIT_REPORT))
    fi
    sleep "$GATE_WAIT_POLL"; waited=$((waited + GATE_WAIT_POLL))
    if [ $waited -ge "$GATE_WAIT_MAX" ]; then
      echo "GUARD TIMEOUT: no quiet window after ${waited}s (GATE_WAIT_MAX=${GATE_WAIT_MAX}s); last load1=$(load1) top_cpu: $(top_cpu_process)" >&2
      return 1
    fi
  done
}

main() {
  MACHINE="fatfs"; SMP="2"; RUNS="1"; ACCEL=""
  while [ $# -gt 0 ]; do
    case "$1" in
      --machine) MACHINE="${2:?--machine needs a name}"; shift 2 ;;
      --smp)     SMP="${2:?--smp needs a number}"; shift 2 ;;
      --runs)    RUNS="${2:?--runs needs a number}"; shift 2 ;;
      --accel)   ACCEL="${2:?--accel needs tcg or kvm}"; shift 2 ;;
      -h|--help) usage; exit 0 ;;
      *) die "unknown argument: $1 (try --help)" ;;
    esac
  done

  [[ "$MACHINE" =~ ^[A-Za-z0-9._-]+$ ]] || die "bad --machine value: $MACHINE"
  [[ "$SMP" =~ ^[0-9]+$ ]] || die "bad --smp value: $SMP"
  [[ "$RUNS" =~ ^[0-9]+$ ]] || die "bad --runs value: $RUNS"
  case "$ACCEL" in
    ""|tcg|kvm) ;;
    *) die "--accel must be tcg or kvm" ;;
  esac

  echo "local-gate: machine=$MACHINE smp=$SMP runs=$RUNS accel=${ACCEL:-none}"
  echo "local-gate: lock=$LOCK_DIR"

  acquire_lock
  trap release_lock EXIT

  # Only the lock holder reaches here, so these QEMU pids are ours.
  export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
  unset CARGO_TARGET_DIR
  cd "$ROOT" || exit 1

  # Detect accelerator support in this xtask, as remote-gate does.
  MECH=""
  { grep -rq -- '--accel' xtask/src 2>/dev/null && MECH="$MECH cli"; }
  { grep -rq 'AIOS_ACCEL' xtask/src 2>/dev/null && MECH="$MECH env"; }
  if [ -n "$ACCEL" ] && [ -z "$MECH" ]; then
    echo "local-gate: WARNING: --accel $ACCEL requested but this xtask has no"
    echo "local-gate:   --accel / AIOS_ACCEL support; running its default (tcg)."
    ACCEL=""
  fi

  D="$LOCK_ROOT/aios-local-gate-$$"
  mkdir -p "$D"

  echo ""
  echo "=== local-gate: rev=$(git rev-parse --short=8 HEAD) machine=$MACHINE smp=$SMP runs=$RUNS ==="
  echo "=== accelerator requested=${ACCEL:-none} support=${MECH:-none} ==="
  echo "| run | Results | tok_s | VALIDATION | peak load1 | accelerator | kernel_efi_sha256 | FAIL/TIMEOUT lines (verbatim) |"
  echo "|-----|---------|-------|------------|------------|-------------|-------------------|-------------------------------|"

  KERNEL_SHA=""
  ACCEL_ARGS=()
  if [ -n "$ACCEL" ]; then
    case " $MECH " in
      *" cli "*) ACCEL_ARGS+=(--accel "$ACCEL") ;;
    esac
    case " $MECH " in
      *" env "*) export AIOS_ACCEL="$ACCEL" ;;
    esac
  fi

  for ((i=1; i<=RUNS; i++)); do
    wait_quiet || die "gave up waiting for a quiet host (see GUARD TIMEOUT above)"
    STAMP="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
    LOADF="$D/load-$i.txt"; : > "$LOADF"; ACCELF="$D/accel-$i.txt"; : > "$ACCELF"
    (
      while :; do
        load1 >> "$LOADF"
        ps -eo args | grep '[q]emu-system-x86_64' | grep -oE 'accel=[a-z]+' | head -1 >> "$ACCELF"
        sleep 20
      done
    ) & sampler=$!

    LOG="$D/run-$i.log"
    AIOS_MAX_GUESTS=1 cargo run -q --release --manifest-path xtask/Cargo.toml -- \
      test --machine "$MACHINE" --smp "$SMP" --memory 2048 --keep-artifacts \
      ${ACCEL_ARGS[@]+"${ACCEL_ARGS[@]}"} < /dev/null > "$LOG" 2>&1
    rc=$?
    kill $sampler 2>/dev/null; wait $sampler 2>/dev/null

    RUN_ID="$(grep '^Run id:' "$LOG" | awk '{print $3}' | head -1)"
    [ -n "$RUN_ID" ] && OUR_IDS+=("$RUN_ID")
    kill_ours

    PEAK="$(sort -gr "$LOADF" | head -1)"
    RESULTS="$(grep '^Results:' "$LOG" | head -1 | sed 's/^Results: //')"
    if [ -z "$RESULTS" ]; then
      echo "run $i: no Results row in $LOG" >&2
      exit 1
    fi
    VALIDATION="$(grep '^VALIDATION:' "$LOG" | head -1)"
    # tok_s=<decimal> from xtask's m2 gguf line in this run's own log
    # (e.g. "  m2.gguf_inference_under_rt_load: tokens=4 tok_s=4.45 ...").
    TOKS="$(grep -E 'gguf' "$LOG" | grep -oE 'tok_s=[0-9]+\.[0-9]+' | head -1 | cut -d= -f2)"
    if [ -z "$TOKS" ]; then
      TOKS="$(grep -oE 'tok_s_x100=[0-9]+' "$LOG" | head -1 | cut -d= -f2 | awk '{printf "%.2f", $1/100}')"
    fi
    [ -z "$TOKS" ] && TOKS="MISSING"
    ARTIFACT="$(grep 'Artifacts:' "$LOG" | head -1 | sed 's/.*Artifacts: //')"
    # xtask prints failures as "  FAIL: <name>" and timeouts as "  TIMEOUT: <name>"
    # (xtask/src/runner.rs); anchoring avoids matching compiler warnings that
    # merely mention TIMEOUT (e.g. XID_GSP_RPC_TIMEOUT).
    FAILS="$(grep -E '^  FAIL:|^  TIMEOUT|VALIDATION: FAIL' "$LOG")"
    A="$(grep -oE 'accel=[a-z]+' "$ACCELF" | head -1 | cut -d= -f2)"
    [ -z "$A" ] && A="${ACCEL:-tcg}"

    if [ -z "$KERNEL_SHA" ] && [ -n "$ARTIFACT" ] && [ -f "$ARTIFACT/manifest.txt" ]; then
      KERNEL_SHA="$(grep 'kernel_efi_sha256=' "$ARTIFACT/manifest.txt" | head -1 | cut -d= -f2)"
    fi
    CELL="none"; [ -n "$FAILS" ] && CELL="$(echo "$FAILS" | paste -sd'; ' -)"
    echo "| $i | $RESULTS | $TOKS | $VALIDATION | $PEAK | $A | ${KERNEL_SHA:0:12} | $CELL |"
    echo "  run $i rc=$rc start=$STAMP artifacts=$ARTIFACT tok_s=$TOKS"
    if [ -n "$FAILS" ]; then echo "$FAILS" | sed 's/^/    /'; fi
  done

  echo ""
  echo "=== local-gate: kernel_efi_sha256 (once): $KERNEL_SHA ==="
  echo "=== local-gate: done $(date -u +%Y-%m-%dT%H:%M:%SZ) ==="
}

# Library guard: only run the gate when executed directly, not when sourced by
# scripts/local-gate-test.sh.
if [ "${BASH_SOURCE[0]}" = "$0" ]; then
  main "$@"
fi
