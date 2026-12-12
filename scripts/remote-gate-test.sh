#!/usr/bin/env bash
# Shell test for remote-gate's detached worker + poll loop (no ssh, no QEMU).
#
#   scripts/remote-gate-test.sh
#
# A stub `ssh` executes the "remote" command locally under a fake HOME, a
# stub `git archive` ships a tiny tree (stub build-user.sh), and stub
# cargo/uptime in the fake HOME's .cargo/bin play the guest gate. Proves:
#   1. happy path: the detached worker streams its log over short polls,
#      exit 0 propagates, the summary table (tok_s, VALIDATION) appears;
#   2. worker failure (no Results row): the worker's exit 1 propagates as
#      'remote worker failed (exit 1...)';
#   3. a connection blip during polling is loud but survivable: warnings
#      print, the run still completes 0;
#   4. a dead connection gives up at GATE_CONN_MAX with a clear
#      'connection lost' death — and the detached worker still finishes
#      on the "remote" (worker.exit appears after the Mac side gave up).
set -uo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
REALGIT="$(command -v git)"
export REALGIT

TEST_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/aios-remote-gate-test.XXXXXX")"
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
wait_for_contains() {
  # wait_for_contains <file> <string> <tenths-of-second>
  local f="$1" s="$2" n=0 max="$3"
  while [ $n -lt "$max" ]; do
    [ -f "$f" ] && grep -qF "$s" "$f" 2>/dev/null && return 0
    sleep 0.2; n=$((n + 2))
  done
  return 1
}

# --- stubs (shared shape, per-case state dirs) -------------------------------

STUBBIN="$TEST_ROOT/bin"
mkdir -p "$STUBBIN"

cat > "$STUBBIN/ssh" <<'STUB'
#!/usr/bin/env bash
# Fake ssh: drop poll calls when the state file says so, strip -o opts and
# the host, then run the command locally under $FAKEHOME.
while [ $# -gt 0 ]; do
  case "$1" in
    -o) shift 2 ;;
    -*) shift ;;
    *) shift; break ;;
  esac
done
cmd="$*"
case "$cmd" in
  *__OFF__*)
    f="${FAKE_SSH_STATE:?FAKE_SSH_STATE unset}/drop_polls"
    n="$(cat "$f" 2>/dev/null || echo 0)"
    if [ "$n" -gt 0 ] 2>/dev/null; then
      echo $((n - 1)) > "$f"
      exit 255
    fi
    ;;
esac
HOME="${FAKEHOME:?FAKEHOME unset}" exec bash -c "$cmd"
STUB

cat > "$STUBBIN/git" <<'STUB'
#!/usr/bin/env bash
# Fake git: `archive` ships a tiny tree with a stub build-user.sh; every
# other subcommand delegates to the real git.
for a in "$@"; do
  if [ "$a" = archive ]; then
    tmp="$(mktemp -d)"
    mkdir -p "$tmp/scripts"
    printf '#!/usr/bin/env bash\nexit 0\n' > "$tmp/scripts/build-user.sh"
    chmod +x "$tmp/scripts/build-user.sh"
    tar -cf - -C "$tmp" .
    rc=$?
    rm -rf "$tmp"
    exit $rc
  fi
done
exec "${REALGIT:?REALGIT unset}" "$@"
STUB
chmod +x "$STUBBIN/ssh" "$STUBBIN/git"

setup_case() {
  # setup_case <name>: fresh fake HOME (stub cargo/uptime), fresh ssh state.
  CASE="$TEST_ROOT/$1"
  FAKEHOME="$CASE/home"
  FAKE_SSH_STATE="$CASE/state"
  mkdir -p "$FAKEHOME/.cargo/bin" "$FAKE_SSH_STATE"
  echo 0 > "$FAKE_SSH_STATE/drop_polls"
  cat > "$FAKEHOME/.cargo/bin/cargo" <<'STUB'
#!/usr/bin/env bash
# Stub cargo: play one guest run. FAKE_CARGO_MODE=empty prints no Results
# row (the worker must then exit 1); FAKE_CARGO_SLEEP stretches the run.
sleep "${FAKE_CARGO_SLEEP:-2}"
[ "${FAKE_CARGO_MODE:-}" = empty ] && exit 0
echo "Run id: stub-1"
echo "Results: 1 passed, 0 failed"
echo "VALIDATION: PASS"
echo "  m2.gguf_inference_under_rt_load: tokens=4 tok_s=4.45 prefill_ms=1 decode_ms=1"
exit 0
STUB
  printf '#!/usr/bin/env bash\necho " 12:00 up 1 day,  load average: 0.42, 0.50, 0.60"\n' \
    > "$FAKEHOME/.cargo/bin/uptime"
  # Stub ps: a quiet host regardless of what this machine is really running
  # (other people's QEMUs must not make wait_quiet spin here).
  printf '#!/usr/bin/env bash\necho "  PID USER CPU ARGS"\necho "  999 prog 1.0 fake-process"\n' \
    > "$FAKEHOME/.cargo/bin/ps"
  chmod +x "$FAKEHOME/.cargo/bin/cargo" "$FAKEHOME/.cargo/bin/uptime" "$FAKEHOME/.cargo/bin/ps"
  OUT="$CASE/out.log"
}

run_gate() {
  # run_gate <conn_max>: invoke remote-gate under the stubs; sets rc.
  PATH="$STUBBIN:$PATH" \
  FAKEHOME="$FAKEHOME" FAKE_SSH_STATE="$FAKE_SSH_STATE" \
  GATE_POLL_SECS=1 GATE_CONN_MAX="$1" \
    "$ROOT/scripts/remote-gate.sh" --host fake@fakehost --rev HEAD \
      --machine fatfs --smp 4 > "$OUT" 2>&1
  rc=$?
}

scratch() { echo "$FAKEHOME"/aios-remote-gate-fake-*; }

echo "=== remote-gate detached-worker test (root=$TEST_ROOT) ==="

# 1. Happy path: stream + exit 0 + summary row.
setup_case happy
run_gate 30
check "$rc" "happy path exits 0"
grep -qF 'VALIDATION: PASS' "$OUT"
check $? "worker log streamed to the Mac (VALIDATION line)"
grep -qF '| 4.45 |' "$OUT"
check $? "summary row carries the stub tok_s"
grep -qF 'remote-gate: worker exited 0' "$OUT"
check $? "clean-exit line printed"

# 2. Worker failure propagates its exit code.
setup_case workerfail
FAKE_CARGO_MODE=empty run_gate 30
[ $rc -ne 0 ]
check $? "empty guest log makes remote-gate exit non-zero"
grep -qF 'remote worker failed (exit 1' "$OUT"
check $? "worker exit 1 named in the death message"

# 3. Connection blip during polling: loud, survivable, still exits 0.
setup_case blip
echo 4 > "$FAKE_SSH_STATE/drop_polls"
FAKE_CARGO_SLEEP=5 run_gate 30
check "$rc" "blip run still exits 0"
grep -qF 'connection to fake@fakehost lost while polling' "$OUT"
check $? "blip warned loudly while polling"
grep -qF 'VALIDATION: PASS' "$OUT"
check $? "run completed after the blip"

# 4. Dead connection: fail fast/loud at GATE_CONN_MAX, worker survives.
setup_case deadconn
echo 9999 > "$FAKE_SSH_STATE/drop_polls"
run_gate 4
[ $rc -ne 0 ]
check $? "dead connection exits non-zero"
grep -qF 'remote-gate: connection lost:' "$OUT"
check $? "'connection lost' death message printed"
echo 0 > "$FAKE_SSH_STATE/drop_polls"
wait_for_contains "$(scratch)/worker.exit" "0" 200
check $? "detached worker finished anyway (worker.exit=0)"

if [ $failed -eq 0 ]; then
  echo "remote-gate-test: all checks passed"
else
  echo "remote-gate-test: FAILURES (logs under $TEST_ROOT were removed)" >&2
fi
exit $failed
