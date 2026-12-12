#!/usr/bin/env bash
# Ad-hoc interactive session to smoke Phase 2 verbs (PTY harness).
QEMU="${QEMU:-$HOME/aios-tools/src/qemu-build/qemu-system-x86_64-unsigned}"
CODE="${OVMF_CODE:-$HOME/aios-tools/edk2-stable202605-r1-bin/x64/code.fd}"
VARS="${OVMF_VARS:-$HOME/aios-tools/edk2-stable202605-r1-bin/x64/vars.fd}"
cd "$(dirname "$0")/.."
[ -f target/ovmf_vars.fd ] || cp -f "$VARS" target/ovmf_vars.fd
[ -f target/scratch.img ] || truncate -s 16M target/scratch.img
rm -f target/qemu-pty.log target/pty-session.log

"$QEMU" -machine pc,accel=tcg -m 2048 -display none -monitor none -no-reboot \
  -drive if=pflash,format=raw,readonly=on,file="$CODE" \
  -drive if=pflash,format=raw,file=target/ovmf_vars.fd \
  -drive file=target/disk.img,format=raw,if=ide \
  -device virtio-blk-pci,drive=blk0 \
  -drive if=none,id=blk0,file=target/scratch.img,format=raw \
  -nic user,model=virtio-net-pci \
  -serial pty > target/qemu-pty.log 2>&1 &
GUEST=$!
( sleep 150; kill "$GUEST" 2>/dev/null ) &
WATCH=$!

python3 - <<'PY'
import os, re, select, sys, time
pty_path = None
for _ in range(200):
    try:
        m = re.search(r"char device redirected to (\S+)", open("target/qemu-pty.log").read())
        if m: pty_path = m.group(1); break
    except OSError: pass
    time.sleep(0.1)
assert pty_path, "no pty"
fd = os.open(pty_path, os.O_RDWR|os.O_NOCTTY|os.O_NONBLOCK)
import termios, tty
tty.setraw(fd)
buf = b""
cursor = 0

def drain(deadline, until=None):
    global buf
    while time.time() < deadline:
        r,_,_ = select.select([fd],[],[],0.1)
        if r:
            try: chunk = os.read(fd, 4096)
            except OSError: chunk = b""
            if not chunk: break
            buf += chunk
        if until is not None and until in buf:
            return True
    return False if until is None else until in buf

def send(text):
    global cursor
    cursor = len(buf)
    try:
        os.write(fd, (text+"\n").encode())
    except OSError as e:
        os.write(2, ("\n[warn] os.write failed: %s\n" % e).encode()); raise

def expect(text, needle, tmo=8.0):
    global cursor, rc
    deadline = time.time()+tmo
    while needle not in buf[cursor:] and time.time() < deadline:
        drain(min(deadline, time.time()+0.25))
    ok = needle in buf[cursor:]
    print(("%s  %s" % ("PASS" if ok else "FAIL", text)), flush=True)
    if not ok:
        rc = 1
    return ok

rc = 0
try:
    ok = drain(time.time()+90, b"aios> ")
    if not ok: raise SystemExit("no prompt")
    send("list"); expect("list", b"programs: hello primes echo badcap")
    send("run hello"); expect("run hello", b"hello, aios userland!"); expect("exit 0 -> run hello", b"run hello: exit 0")
    send("run primes 199"); expect("primes primes", b"primes up to 199: 46"); expect("primes exit", b"run primes: exit 46")
    send("run echo a b c"); expect("echo argv0", b"[0] echo"); expect("echo a", b"[1] a"); expect("echo b", b"[2] b"); expect("echo c", b"[3] c")
    send("run badcap"); expect("badcap gate", b"badcap: gate answered 18446744073709551615"); expect("badcap enforced", b"badcap: capability gate enforced"); expect("badcap exit", b"run badcap: exit 0")
    send("spawn hello"); expect("spawn pid", b"spawn hello: pid 1")
    send("ps"); expect("ps hello zombie", b"hello")
    send("caps 1"); expect("caps", b"write|read")
    send("wait 1"); expect("wait exit 0", b"wait 1: exit 0")
    send("audit"); expect("audit denial", b"denied op 5")
    send("uitest"); expect("uitest tally", b"uitest: 5/5 ok")
except SystemExit as e:
    print("STOP", e); rc = 1
finally:
    time.sleep(0.5)
    open("target/pty-session.log","wb").write(buf)
    try: os.close(fd)
    except OSError: pass

print("---- session tail ----")
sys.stdout.write(buf[-1500:].decode("utf-8", "replace"))
raise SystemExit(rc)
PY
RC=$?
kill "$GUEST" 2>/dev/null; kill "$WATCH" 2>/dev/null
echo "session rc=$RC"
exit $RC
