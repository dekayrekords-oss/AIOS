#!/usr/bin/env bash
# Shell test for the local-gate single-slot lock (no guest boot, no QEMU).
#
#   scripts/local-gate-test.sh
#
# Sources scripts/local-gate.sh (the library guard keeps its main() from
# running) and proves, in an isolated lock root:
#   1. a stale lock (dead pid) is cleaned up and re-acquired,
#   2. a malformed or empty pid file is treated as stale,
#   3. a live owner keeps the lock: a second acquirer waits, then takes over
#      only after the first releases, taking ownership of the pid file,
#   4. wait_quiet on a stubbed busy host heartbeats (naming load1 and the
#      top CPU process) and gives up non-zero at GATE_WAIT_MAX; on a stubbed
#      quiet host it returns 0 immediately.
set -uo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
source "$ROOT/scripts/local-gate.sh"

TEST_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/aios-local-gate-test.XXXXXX")"
LOCK_ROOT="$TEST_ROOT/locks"
LOCK_DIR="$LOCK_ROOT/aios-local-gate.lock"
PID_FILE="$LOCK_DIR/pid"
LOCK_RETRY_SECS=1
LOCK_WAIT_MAX=15
mkdir -p "$LOCK_ROOT"
trap 'rm -rf "$TEST_ROOT"' EXIT

failed=0
check() {
  if [ "$1" -eq 0 ]; then
    echo "PASS: $2"
  else
    echo "FAIL: $2"
    failed=1
  fi
}
wait_for() {
  local f="$1" n=0
  while [ ! -e "$f" ] && [ $n -lt 150 ]; do sleep 0.1; n=$((n+1)); done
  [ -e "$f" ]
}

echo "=== local-gate lock test (root=$TEST_ROOT) ==="

# 1. stale pid: a dead owner must not block a new acquirer.
mkdir -p "$LOCK_DIR"; echo 99999999 > "$PID_FILE"
acquire_lock
check $? "stale dead-pid lock cleaned up and re-acquired"
check "$([ "$(cat "$PID_FILE" 2>/dev/null)" = "$$" ] && echo 0 || echo 1)" \
  "pid file names the new owner"
release_lock
check "$([ ! -e "$LOCK_DIR" ] && echo 0 || echo 1)" "release removes the lock dir"

# 2. malformed / empty pid files are stale too.
for junk in "not-a-pid" ""; do
  mkdir -p "$LOCK_DIR"; printf '%s\n' "$junk" > "$PID_FILE"
  acquire_lock
  check $? "stale pid file '${junk:-<empty>}' cleaned up and re-acquired"
  release_lock
done

# 3. a live owner holds the single slot; a second acquirer waits its turn.
acquire_lock
mark="$TEST_ROOT/child-got-lock"
# A separate `bash -c` process (not a subshell: $$ in a subshell is the
# parent's pid) so the pid file really names the second acquirer.
bash -c '
  source "$1/scripts/local-gate.sh"
  LOCK_ROOT="$2"; LOCK_DIR="$2/aios-local-gate.lock"; PID_FILE="$LOCK_DIR/pid"
  LOCK_RETRY_SECS=1; LOCK_WAIT_MAX=15
  acquire_lock || exit 2
  echo ok > "$3"
  sleep 2
  release_lock
' _ "$ROOT" "$LOCK_ROOT" "$mark" &
child=$!
sleep 2
check "$([ ! -e "$mark" ] && echo 0 || echo 1)" "second acquirer waits while lock is held"
check "$([ "$(cat "$PID_FILE" 2>/dev/null)" = "$$" ] && echo 0 || echo 1)" \
  "live owner's pid file is not stolen"
release_lock
wait_for "$mark"
check $? "second acquirer takes the lock after release"
check "$([ "$(cat "$PID_FILE" 2>/dev/null)" = "$child" ] && echo 0 || echo 1)" \
  "pid file now names the second owner"
wait "$child"
check "$([ ! -e "$LOCK_DIR" ] && echo 0 || echo 1)" "second owner released the lock"

# 4. wait_quiet: busy host heartbeats and times out; quiet host returns at once.
# load1/top_cpu_process are stubbed (hermetic, fast: 1s poll/report, 3s cap).
_saved_load1="$(declare -f load1)"
_saved_top_cpu="$(declare -f top_cpu_process)"
load1() { echo 99; }
top_cpu_process() { echo "pid=4242 user=ollama cpu=1000.0% cmd=llama-server (stubbed)"; }
GATE_WAIT_MAX=3; GATE_WAIT_POLL=1; GATE_WAIT_REPORT=1
out="$(wait_quiet 2>&1)"; rc=$?
check "$([ $rc -ne 0 ] && echo 0 || echo 1)" "busy stubbed load: wait_quiet gives up non-zero"
echo "$out" | grep -q "GUARD TIMEOUT"
check $? "timeout message names the guard"
echo "$out" | grep -q "waiting: load1=99"
check $? "busy wait heartbeats naming load1 while waiting"
echo "$out" | grep -q "top_cpu: pid=4242 user=ollama"
check $? "heartbeat names the top CPU process (pid, user)"
echo "$out" | grep -q "cmd=llama-server"
check $? "heartbeat names the top command"
load1() { echo 0.5; }
wait_quiet >/dev/null 2>&1; rc2=$?
check "$([ $rc2 -eq 0 ] && echo 0 || echo 1)" "quiet stubbed load: wait_quiet returns 0 immediately"
eval "$_saved_load1"; eval "$_saved_top_cpu"
GATE_WAIT_MAX=2700; GATE_WAIT_POLL=30; GATE_WAIT_REPORT=300
top_out="$(top_cpu_process)"
echo "$top_out" | grep -qE '^pid=[0-9]+ user=[^ ]+ cpu=[0-9.]+% cmd=..+'
check $? "real top_cpu_process formats pid/user/cpu/cmd on this host"
echo "top_cpu_process (real): $top_out"

echo "=== local-gate lock test: $([ $failed -eq 0 ] && echo PASS || echo FAIL) ==="
exit "$failed"
