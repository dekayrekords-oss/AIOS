#!/usr/bin/env bash
# Run an AIOS gate on a quiet remote host with one command.
#
#   scripts/remote-gate.sh --host USER@HOST --rev <commit> \
#       --machine fatfs --smp 4 --runs 3 [--accel tcg|kvm]
#
# The host may also come from AIOS_REMOTE_HOST. Nothing about a particular
# host or user is baked into this repo. The remote work happens in a fresh
# scratch dir named per user and revision under the remote $HOME; the source
# tree is shipped with `git archive` (never `git push`), the embedded user
# blobs are rebuilt on the remote for its toolchain, and each run waits for a
# quiet window before it starts (bounded by GATE_WAIT_MAX, default 2700s;
# heartbeats name load1 and the top CPU process). The gate run itself
# executes in a detached worker on the remote (setsid/nohup; worker.log,
# worker.pid, worker.exit in the scratch dir); this script polls it over
# short ssh calls, so a dropped connection fails fast and loudly without
# killing the run. Non-interactive ssh only:
# no sudo, no installs, nothing written outside the scratch dir by this script.
set -uo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"

die() { echo "remote-gate: $*" >&2; exit 1; }
usage() {
  sed -n '2,9p' "$0" | sed 's/^# \{0,1\}//'
  echo
  echo "Options:"
  echo "  --host USER@HOST   remote host (or set AIOS_REMOTE_HOST)"
  echo "  --rev <commit>     commit/archive to ship from this local repo"
  echo "  --machine NAME     xtask --machine (default: fatfs)"
  echo "  --smp N            guest CPUs (default: 4)"
  echo "  --runs N           number of boots (default: 1)"
  echo "  --accel tcg|kvm    request an accelerator; only passed through if the"
  echo "                     remote xtask supports --accel or AIOS_ACCEL"
  echo "  GATE_WAIT_MAX=N    max seconds to wait for a quiet host (default: 2700);"
  echo "                     heartbeat every 300s names load1 + top CPU process"
  echo "  GATE_POLL_SECS=N   seconds between worker-log polls (default: 10)"
  echo "  GATE_CONN_MAX=N    max seconds of consecutive poll failures before giving"
  echo "                     up with a 'connection lost' death (default: 300); the"
  echo "                     detached worker keeps running on the remote meanwhile"
  echo "  -h, --help         this help"
}

HOST="${AIOS_REMOTE_HOST:-}"
REV=""
MACHINE="fatfs"
SMP="4"
RUNS="1"
ACCEL=""
# Max seconds the remote worker waits for a quiet host before giving up
# (heartbeats every 300s name load1 + the top CPU process meanwhile).
GATE_WAIT_MAX="${GATE_WAIT_MAX:-2700}"
# Mac-side poll cadence for the detached worker's log (seconds), and how
# long consecutive poll failures may persist before declaring the
# connection lost (the worker keeps running remotely either way).
GATE_POLL_SECS="${GATE_POLL_SECS:-10}"
GATE_CONN_MAX="${GATE_CONN_MAX:-300}"

while [ $# -gt 0 ]; do
  case "$1" in
    --host)  HOST="${2:?--host needs USER@HOST}"; shift 2 ;;
    --rev)   REV="${2:?--rev needs a commit}"; shift 2 ;;
    --machine) MACHINE="${2:?--machine needs a name}"; shift 2 ;;
    --smp)   SMP="${2:?--smp needs a number}"; shift 2 ;;
    --runs)  RUNS="${2:?--runs needs a number}"; shift 2 ;;
    --accel) ACCEL="${2:?--accel needs tcg or kvm}"; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) die "unknown argument: $1 (try --help)" ;;
  esac
done

[ -n "$HOST" ] || die "no host: use --host USER@HOST or AIOS_REMOTE_HOST"
[ -n "$REV" ] || die "no revision: use --rev <commit>"
[[ "$HOST" =~ ^[A-Za-z0-9._@-]+$ ]] || die "bad --host value: $HOST"
[[ "$MACHINE" =~ ^[A-Za-z0-9._-]+$ ]] || die "bad --machine value: $MACHINE"
[[ "$SMP" =~ ^[0-9]+$ ]] || die "bad --smp value: $SMP"
[[ "$RUNS" =~ ^[0-9]+$ ]] || die "bad --runs value: $RUNS"
[[ "$GATE_WAIT_MAX" =~ ^[0-9]+$ ]] || die "bad GATE_WAIT_MAX value: $GATE_WAIT_MAX (want seconds, default 2700)"
[[ "$GATE_POLL_SECS" =~ ^[0-9]+$ ]] || die "bad GATE_POLL_SECS value: $GATE_POLL_SECS (want seconds, default 10)"
[[ "$GATE_CONN_MAX" =~ ^[0-9]+$ ]] || die "bad GATE_CONN_MAX value: $GATE_CONN_MAX (want seconds, default 300)"
case "$ACCEL" in
  ""|tcg|kvm) ;;
  *) die "--accel must be tcg or kvm" ;;
esac

FULL_REV="$(git -C "$ROOT" rev-parse --verify "${REV}^{commit}" 2>/dev/null)" \
  || die "$REV is not a commit in $ROOT"
SHORT_REV="$(git -C "$ROOT" rev-parse --short=8 "$FULL_REV")"
REMOTE_USER="${HOST%%@*}"
[ -n "$REMOTE_USER" ] || REMOTE_USER="$(id -un)"
SCRATCH="aios-remote-gate-${REMOTE_USER}-${SHORT_REV}"

SSH_OPTS=(-o BatchMode=yes -o ConnectTimeout=20 -o ServerAliveInterval=30 -o ServerAliveCountMax=4)
# ServerAlive*: a silently dropped connection is declared dead after ~4x30s
# of silence instead of hanging the Mac ssh for hours (the remote worker
# itself runs detached — see the launch/poll phases below).
rsh() { ssh "${SSH_OPTS[@]}" "$HOST" "$@"; }

echo "remote-gate: host=$HOST rev=$SHORT_REV machine=$MACHINE smp=$SMP runs=$RUNS gate_wait_max=${GATE_WAIT_MAX}s"
echo "remote-gate: scratch=\$HOME/$SCRATCH"

# (1) Fresh scratch dir on the remote (only the dir this script owns).
rsh "rm -rf \"\$HOME/$SCRATCH\" && mkdir -p \"\$HOME/$SCRATCH/tree\"" \
  || die "could not create remote scratch dir (connection lost?)"

# (2) Ship the tree with git archive over ssh. No git push, nothing on a
#     branch or in a repo on the remote is touched.
echo "remote-gate: shipping $SHORT_REV via git archive"
git -C "$ROOT" archive --format=tar "$FULL_REV" | gzip \
  | rsh "tar -xz -C \"\$HOME/$SCRATCH/tree\"" \
  || die "git archive over ssh failed (connection lost?)"

# (3) Detect accelerator support in the shipped xtask, then rebuild the
#     embedded user blobs on the remote for its own toolchain.
MECH="$(rsh "cd \"\$HOME/$SCRATCH/tree\" && \
  { grep -rq -- '--accel' xtask/src 2>/dev/null && echo cli; } ; \
  { grep -rq 'AIOS_ACCEL' xtask/src 2>/dev/null && echo env; }" | tr '\n' ' ')"
if [ -n "$ACCEL" ]; then
  if [ -z "$MECH" ]; then
    echo "remote-gate: WARNING: --accel $ACCEL requested but this xtask has no"
    echo "remote-gate:   --accel / AIOS_ACCEL support; running its default (tcg)."
    ACCEL=""
  else
    echo "remote-gate: accelerator pass-through enabled ($MECH)"
  fi
fi

echo "remote-gate: rebuilding kernel/embedded blobs on the remote"
rsh "cd \"\$HOME/$SCRATCH/tree\" && \
  export PATH=\"\$HOME/.cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin\" && \
  unset CARGO_TARGET_DIR && ./scripts/build-user.sh > \"\$HOME/$SCRATCH/build-user.log\" 2>&1" \
  || { echo "remote-gate: build-user.sh FAILED, tail:" >&2
       rsh "tail -30 \"\$HOME/$SCRATCH/build-user.log\"" >&2
       die "could not rebuild embedded blobs"; }

# (4) Ship the worker script (below, verbatim) into the scratch dir over a
# short ssh. It runs detached in step (5) — never again over a long-lived
# ssh, so a dropped connection cannot take the guest run with it. The
# worker guards each boot, samples peak load, kills only QEMU it started,
# writes worker.pid + worker.exit, and prints the summary table.
# Positional args are simple tokens (validated above), safe inside the
# ssh command line at launch.
rsh "cat > \"\$HOME/$SCRATCH/worker.sh\"" <<'REMOTE' || die "could not ship the remote worker script (connection lost?)"
#!/usr/bin/env bash
set -uo pipefail
SCRATCH="$1"; MACHINE="$2"; SMP="$3"; RUNS="$4"; ACCEL="$5"; MECH="$6"; REV="$7"
GATE_WAIT_MAX="${8:-2700}"
GATE_WAIT_POLL=30
GATE_WAIT_REPORT=300
TREE="$HOME/$SCRATCH/tree"
D="$HOME/$SCRATCH"
export PATH="$HOME/.cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
unset CARGO_TARGET_DIR
echo $$ > "$D/worker.pid"

load1() { uptime | sed -E 's/.*load averages?: ([0-9.]+).*/\1/'; }
qemu_pids() { ps -eo pid,args | grep '[q]emu-system-x86_64' | awk '{print $1}'; }
OUR_IDS=()
kill_ours() {
  for id in ${OUR_IDS[@]+"${OUR_IDS[@]}"}; do
    ps -eo pid,args | grep -F "$id" | grep '[q]emu-system-x86_64' \
      | awk '{print $1}' | xargs -r kill 2>/dev/null
  done
}
finish_worker() {
  local rc=$?
  kill_ours
  printf '%s\n' "$rc" > "$D/worker.exit"
}
trap finish_worker EXIT
cd "$TREE" || exit 1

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

# Wait for a quiet window: load1 < 4 and no QEMU on the host. Prints a
# heartbeat naming load1, the QEMU count, and the top CPU process every
# GATE_WAIT_REPORT seconds, and gives up (return 1) after GATE_WAIT_MAX
# seconds, so a busy host fails loudly instead of hanging silently.
wait_quiet() {
  local waited=0 l q next_report=0
  case "$GATE_WAIT_MAX" in
    ''|*[!0-9]*) echo "remote-gate worker: bad GATE_WAIT_MAX='$GATE_WAIT_MAX' (want seconds, default 2700)" >&2; return 1 ;;
  esac
  while :; do
    l="$(load1)"; q="$(qemu_pids | wc -l | tr -d ' ')"
    if awk -v v="$l" 'BEGIN{exit !(v<4)}' && [ "$q" -eq 0 ]; then return 0; fi
    if [ $waited -ge $next_report ]; then
      echo "waiting: load1=$l qemu=$q (need load1<4, qemu=0) waited=${waited}s top_cpu: $(top_cpu_process)"
      next_report=$((waited + GATE_WAIT_REPORT))
    fi
    sleep "$GATE_WAIT_POLL"; waited=$((waited + GATE_WAIT_POLL))
    if [ $waited -ge "$GATE_WAIT_MAX" ]; then
      echo "GUARD TIMEOUT: no quiet window after ${waited}s (GATE_WAIT_MAX=${GATE_WAIT_MAX}s); last load1=$(load1) qemu=$(qemu_pids | wc -l | tr -d ' ') top_cpu: $(top_cpu_process)" >&2
      return 1
    fi
  done
}

echo ""
echo "=== remote-gate: rev=$REV machine=$MACHINE smp=$SMP runs=$RUNS ==="
echo "=== accelerator requested=${ACCEL:-none} support=${MECH:-none} ==="
echo "| run | Results | tok_s | VALIDATION | peak load1 | accelerator | kernel_efi_sha256 | FAIL/TIMEOUT lines (verbatim) |"
echo "|-----|---------|-------|------------|------------|-------------|-------------------|-------------------------------|"

KERNEL_SHA=""
row_number=0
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
  wait_quiet || { echo "remote-gate worker: giving up waiting for a quiet host (see GUARD TIMEOUT above)" >&2; exit 1; }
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
    ${ACCEL_ARGS[@]+"${ACCEL_ARGS[@]}"} > "$LOG" 2>&1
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
  # Anchor to those xtask lines so bare TIMEOUT mentions (e.g. compiler warnings
  # merely mentioning TIMEOUT like XID_GSP_RPC_TIMEOUT) do not count.
  FAILS="$(grep -E '^  FAIL:|^  TIMEOUT|VALIDATION: FAIL' "$LOG")"
  A="$(grep -oE 'accel=[a-z]+' "$ACCELF" | head -1 | cut -d= -f2)"
  [ -z "$A" ] && A="${ACCEL:-tcg}"

  if [ -z "$KERNEL_SHA" ] && [ -n "$ARTIFACT" ] && [ -f "$ARTIFACT/manifest.txt" ]; then
    KERNEL_SHA="$(grep 'kernel_efi_sha256=' "$ARTIFACT/manifest.txt" | head -1 | cut -d= -f2)"
  fi
  row_number=$i
  CELL="none"; [ -n "$FAILS" ] && CELL="$(echo "$FAILS" | paste -sd'; ' -)"
  echo "| $i | $RESULTS | $TOKS | $VALIDATION | $PEAK | $A | ${KERNEL_SHA:0:12} | $CELL |"
  echo "  run $i rc=$rc start=$STAMP artifacts=$ARTIFACT tok_s=$TOKS"
  if [ -n "$FAILS" ]; then echo "$FAILS" | sed 's/^/    /'; fi
done

echo ""
echo "=== remote-gate: kernel_efi_sha256 (once): $KERNEL_SHA ==="
echo "=== remote-gate: done $(date -u +%Y-%m-%dT%H:%M:%SZ) ==="
REMOTE

# (5) Launch the worker detached: setsid (new session, no controlling tty,
# so no SIGHUP can reach it) when available, nohup otherwise; stdin is
# /dev/null and output appends to worker.log in the scratch dir. The
# if/else picks exactly one launcher — never a retry chain, which would
# relaunch the whole gate if the chosen worker exited non-zero.
echo "remote-gate: launching detached worker on $HOST (scratch: \$HOME/$SCRATCH)"
rsh "cd \"\$HOME/$SCRATCH\"; if command -v setsid >/dev/null 2>&1; then setsid nohup bash worker.sh '$SCRATCH' '$MACHINE' '$SMP' '$RUNS' '$ACCEL' '$MECH' '$SHORT_REV' '$GATE_WAIT_MAX'; else nohup bash worker.sh '$SCRATCH' '$MACHINE' '$SMP' '$RUNS' '$ACCEL' '$MECH' '$SHORT_REV' '$GATE_WAIT_MAX'; fi >>\"\$HOME/$SCRATCH/worker.log\" 2>&1 </dev/null &" \
  || die "could not launch the remote worker (connection lost?)"

# (6) Poll the detached worker over short ssh calls: each poll returns the
# log's byte count and exit code first (the __OFF__/__EXIT__ sentinels),
# then any new log bytes past our offset. A failed poll is loud but
# patient — the worker is detached and runs straight through a network
# blip; only GATE_CONN_MAX seconds of consecutive failure gives up, with
# a clear 'connection lost' death naming where the run continues.
off=0
launched_at=$(date +%s)
conn_deadline=0
worker_rc="none"
while [ "$worker_rc" = "none" ]; do
  poll_ok=1
  resp="$(rsh "log=\"\$HOME/$SCRATCH/worker.log\"; n=\$(wc -c < \"\$log\" 2>/dev/null | tr -d ' '); printf '__OFF__=%s\n' \"\${n:-0}\"; printf '__EXIT__=%s\n' \"\$(cat \"\$HOME/$SCRATCH/worker.exit\" 2>/dev/null || echo none)\"; tail -c +$((off + 1)) \"\$log\" 2>/dev/null; true" 2>/dev/null)" || poll_ok=0
  chunk=""; new_off=$off; new_rc="none"
  if [ $poll_ok -eq 1 ]; then
    off_line="$(printf '%s\n' "$resp" | sed -n '1p')"
    case "$off_line" in
      __OFF__=[0-9]*) new_off="${off_line#__OFF__=}" ;;
      *) poll_ok=0 ;;
    esac
  fi
  if [ $poll_ok -eq 1 ]; then
    exit_line="$(printf '%s\n' "$resp" | sed -n '2p')"
    case "$exit_line" in
      __EXIT__=*) new_rc="${exit_line#__EXIT__=}" ;;
      *) poll_ok=0 ;;
    esac
    chunk="$(printf '%s\n' "$resp" | sed -n '3,$p')"
  fi
  now=$(date +%s)
  if [ $poll_ok -ne 1 ]; then
    [ $conn_deadline -eq 0 ] && conn_deadline=$((now + GATE_CONN_MAX))
    echo "remote-gate: WARNING: connection to $HOST lost while polling (worker continues detached in \$HOME/$SCRATCH); retrying..." >&2
    if [ $now -ge $conn_deadline ]; then
      die "connection lost: $HOST unreachable for ${GATE_CONN_MAX}s. The detached worker keeps running in \$HOME/$SCRATCH on $HOST (worker.log / worker.exit / worker.pid). ssh $HOST and tail the log to watch it, or re-run remote-gate for a fresh run."
    fi
    sleep "$GATE_POLL_SECS"
    continue
  fi
  conn_deadline=0
  [ -n "$chunk" ] && printf '%s\n' "$chunk"
  off=$new_off
  worker_rc=$new_rc
  if [ "$worker_rc" = "none" ] && [ $((now - launched_at)) -gt 180 ]; then
    # Polls connect but the worker never started (launch silently failed)?
    # It writes worker.pid as its first action; absence 180s after launch
    # means it never ran. Re-arm while it is merely long-running.
    alive="$(rsh "test -f \"\$HOME/$SCRATCH/worker.pid\" && echo yes; true" 2>/dev/null || true)"
    [ -n "$alive" ] || die "remote worker vanished: no worker.pid/worker.exit in \$HOME/$SCRATCH on $HOST 180s after launch (see worker.log there)"
    launched_at=$now
  fi
  [ "$worker_rc" = "none" ] && sleep "$GATE_POLL_SECS"
done

if [ "$worker_rc" != "0" ]; then
  die "remote worker failed (exit $worker_rc; quiet-host wait timeout or a run failure — see worker output above; GATE_WAIT_MAX=${GATE_WAIT_MAX}s)"
fi
echo "remote-gate: worker exited 0"
