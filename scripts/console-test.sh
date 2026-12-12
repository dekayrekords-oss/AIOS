#!/usr/bin/env bash
# Headless interactive-session test — a REAL guest console leg, not a host stub.
#
# Boots AIOS in QEMU (x86_64 UEFI/OVMF) with the serial console attached to a
# PTY (char device), then drives the aios> shell through an expect-style
# dialog in Python: send one command, wait for the reply that follows it, assert
# inside that reply. Reboot ends the emulation (-no-reboot), so the session is
# self-terminating and its QEMU exit status is reported.
#
# What the prompt gate accepts, and why:
#   The boot banner itself contains the string "aios> " ("Type 'help' at the
#   aios> prompt. Boot shell ready."), on this profile at byte 2476 of a 727,083
#   byte stream -- 724 kB before the console exists. A gate that stops at the
#   first occurrence of that needle is satisfied by a banner, not by a console.
#   A hit counts only when BOTH of two clauses decide for it, and the gate line
#   prints which ones applied:
#     * it sits at a line start. The banner's mention is mid-sentence (preceded
#       by "elp' at the "); the real prompt is preceded by "skipped=3\r\r\n".
#     * it is not followed by the word "prompt". A line-start needle followed by
#       that word is a banner that begins a line. While the bytes after the
#       needle are a strict prefix of that word the hit is undecided and the gate
#       keeps reading -- it does not accept. The first draft of this rule had only
#       this clause, and g10-preflight's prefix walk showed a read that chunked
#       after "pro" would have opened the gate on the banner at byte 2485.
#   And once the battery's completion marker is in the stream, the prompt must
#   follow the last [TEST:SUITE_COMPLETE]. Locating that line was never a verdict:
#   the marker stream is now asserted -- completion carrying all three counters, no
#   failure marker on the wire, the counters equal to the verdict lines the kernel
#   printed, and every window it opened adjudicated -- and the battery's own bytes
#   are then handed to the runner's verdict door, so this leg cannot certify a log
#   the runner itself would reject.
#
# What is retained:
#   Every byte read from the console is appended to one growing transcript that
#   is flushed after each command, so a reply that already arrived is never
#   discarded and a mid-session abort still leaves its bytes on disk. Per-command
#   assertions search the slice that starts at their own write, so an earlier
#   command's answer cannot satisfy a later row. The bytes up to the accepted
#   prompt -- the battery and nothing after it -- are retained beside the transcript
#   as `<log>.battery` and are what the door is given: a prefix of whole lines, which
#   is the shape that makes the truncation clause decide something rather than excuse
#   the session tail.
#
# What each reply row asserts, and why it no longer asserts the old strings:
#   A third defect sat beside the prompt gate, and it is the reason the reply rows are
#   built out of labels and arithmetic instead of frozen text: three of the committed
#   needles cannot match at this revision at all. At 4bef63f the physical-memory report
#   was kernel/src/mm.rs:175 "  Used:    {} frames" and :185 "  First region: 0x{addr}"
#   (four and one spaces); at 9433d65 the same report is kernel/src/mm/pmm.rs:306 (13
#   spaces) and :315 (5 spaces). So "Used:    8 frames" and "First region: 0x…" read a
#   column width that no longer exists, "Used:    0 frames" read a total the running
#   kernel cannot have, "alloc 8 pages at 0x0000000000100000" read an address the
#   allocator hands out rather than one a script may choose, "AuthenticAMD" read the
#   host's CPUID vendor, and "Total PCI devices: 5" read one machine's enumeration.
#   The rows now key on the labels the source guarantees (mm/pmm/shell/pci cite lines are
#   beside each row) and price what the reply says: Used rises by exactly the 8 frames
#   `alloc 8` was given and returns to its own baseline after that run is freed, `free`
#   repeats back the address `alloc` named, the virtio total equals both the device lines
#   printed beside it in the same reply and the virtio-function count derived from this
#   script's own argv array, and the pci count is bounded below by that same derived floor
#   with the measured value recorded. Nothing is relaxed into "a line appeared": each row
#   still refuses on a wrong number, and the numbers it compares are the guest's, taken in
#   the same session.
#
# Teardown:
#   The python block holds the deadline and signals QEMU itself, so no background
#   sleep-watchdog is needed and none can outlive the script. Which mechanism covers
#   which path: the refused-gate and pty-not-found exits call stop_guest() and print
#   what it reported; the success path calls it too, after the final flush, so the
#   session says whether QEMU was already gone (it exits on the guest's own reboot
#   under -no-reboot) or had to be signalled; and an exception anywhere in the block
#   is caught by the shell's `kill` + `wait` pair, which runs unconditionally because
#   the block's failure is absorbed by `|| RC=$?` instead of tripping `set -e`.
#   stop_guest() treats a zombie as stopped: QEMU is the shell's child, so python can
#   see it dead only once the shell reaps it, and os.kill(pid, 0) says "alive" about a
#   zombie. The shell escalates too -- 3 s of patience after its own SIGTERM, then
#   SIGKILL, then the reap -- so a python block that died before it could signal the
#   guest cannot leave the leg waiting forever. The last line carries the real session
#   status, the real QEMU status, the byte count of the transcript, the row census and
#   the names of any refused rows.
#
# Env: QEMU, OVMF_CODE, OVMF_VARS, OVMF_DIR (see scripts/qemu.sh).
set -euo pipefail
cd "$(dirname "$0")/.."

QEMU="${QEMU:-qemu-system-x86_64}"
OVMF_DIR="${OVMF_DIR:-$HOME/aios-tools/edk2-stable202605-r1-bin/x64}"
CODE="${OVMF_CODE:-$OVMF_DIR/code.fd}"
VARS="${OVMF_VARS:-$OVMF_DIR/vars.fd}"

[ -f target/disk.img ] || { echo "error: no target/disk.img (run ./scripts/mkdisk.sh first)" >&2; exit 1; }
command -v "$QEMU" >/dev/null 2>&1 || { echo "error: '$QEMU' not found; set QEMU=..." >&2; exit 1; }
command -v python3 >/dev/null 2>&1 || { echo "error: python3 required" >&2; exit 1; }
[ -f "$CODE" ] || { echo "error: OVMF code firmware not found" >&2; exit 1; }
[ -f "$VARS" ] || { echo "error: OVMF vars firmware not found" >&2; exit 1; }

LOG=target/console-test.log
rm -f "$LOG"
[ -f target/scratch.img ] || dd if=/dev/zero of=target/scratch.img bs=1 count=0 seek=$((16 * 1024 * 1024)) 2>/dev/null
cp -f "$VARS" target/ovmf_vars.fd

TIMEOUT_S=180
# Every virtio function this leg is given, written once. The count is derived from this
# array and passed to the python block, so the pci floor and the virtio total cannot be
# left asserting a device count the boot was never handed -- which is the same class of
# defect as the frozen `2 VirtIO device(s)` this script used to carry (the retained
# harness stream at 23b4fbb answers 4 device functions and `Total PCI devices: 8` for a
# wider argv).
VIRTIO_DEV=( -device virtio-blk-pci,drive=blk0 -nic user,model=virtio-net-pci )
VIRTIO_N=0
for _a in "${VIRTIO_DEV[@]}"; do
    case "$_a" in
        -device | -nic) VIRTIO_N=$((VIRTIO_N + 1)) ;;
    esac
done
"$QEMU" \
    -machine pc,accel=tcg \
    -m 2048 \
    -display none \
    -monitor none \
    -no-reboot \
    -drive if=pflash,format=raw,readonly=on,file="$CODE" \
    -drive if=pflash,format=raw,file=target/ovmf_vars.fd \
    -drive file=target/disk.img,format=raw,if=ide \
    "${VIRTIO_DEV[@]}" \
    -drive if=none,id=blk0,file=target/scratch.img,format=raw \
    -serial pty > target/qemu-pty.log 2>&1 &

GUEST=$!

# `|| RC=$?` is what keeps `set -e` from aborting before the teardown: the old
# shape put `RC=$?` on the line AFTER a failing python block, which `set -e`
# never reaches, so cleanup was unreachable and 0 was the only value a `guest rc`
# line could ever carry.
RC=0
python3 - "$LOG" "$TIMEOUT_S" "$GUEST" "$VIRTIO_N" <<'PY' || RC=$?
import os, re, select, signal, subprocess, sys, time

LOG = sys.argv[1]
TIMEOUT = float(sys.argv[2])
GUEST_PID = int(sys.argv[3])
# Counted from the argv array above, not written a second time here: the pci floor and
# the virtio total are bounded by what this boot was actually given.
VIRTIO_N = int(sys.argv[4])

NEEDLE = b"aios> "
BANNER_WORD = b"prompt"
COMPLETE = b"[TEST:SUITE_COMPLETE]"


def alive(pid):
    """(still_running, state_char). QEMU is a child of the wrapping shell, not of
    this python block, so an exited QEMU stays a *zombie* until the shell's `wait`
    reaps it -- and os.kill(pid, 0) succeeds on a zombie. Treating that as running
    would make every clean reboot burn both signal windows for nothing."""
    try:
        os.kill(pid, 0)
    except OSError:
        return False, "gone"
    state = "?"
    try:
        with os.popen("ps -o state= -p %d 2>/dev/null" % pid) as fh:
            out = fh.read().strip()
        state = out[:1] or "gone"
    except OSError:
        pass
    return state != "Z", state


def stop_guest():
    """Terminate QEMU on every exit path, so this instrument never leaves a boot
    running that another agent would read as theirs. Returns how it stopped; the
    wrapping shell's `kill` + `wait` is the backstop if this ever fails."""
    for sig in (signal.SIGTERM, signal.SIGKILL):
        running, state = alive(GUEST_PID)
        if not running:
            return "already stopped (%s)" % state
        try:
            os.kill(GUEST_PID, sig)
        except OSError:
            return "signal %s refused" % sig.name
        for _ in range(40):
            time.sleep(0.05)
            running, state = alive(GUEST_PID)
            if not running:
                return "stopped after %s (%s)" % (sig.name, state)
    return "STILL RUNNING after %s" % signal.SIGKILL.name


pty_path = None
for _ in range(200):
    try:
        with open("target/qemu-pty.log") as f:
            m = re.search(r"char device redirected to (\S+)", f.read())
            if m:
                pty_path = m.group(1)
                break
    except OSError:
        pass
    time.sleep(0.1)
if pty_path is None:
    print("FAIL  could not find QEMU pty path | guest pid %d: %s" % (GUEST_PID, stop_guest()))
    sys.exit(1)
print("info  serial pty:", pty_path)

fd = os.open(pty_path, os.O_RDWR | os.O_NOCTTY | os.O_NONBLOCK)
# Raw mode: no host-side echo, no line editing, no CRLF translation.
import tty  # noqa: E402
tty.setraw(fd)

buf = b""
eof = False


def read_once(timeout=0.1):
    """Append whatever the console sent. Bytes are only ever added, never
    dropped: the transcript is the evidence and the per-command windows index
    into it instead of clearing it."""
    global buf, eof
    if eof:
        return
    r, _, _ = select.select([fd], [], [], timeout)
    if not r:
        return
    try:
        chunk = os.read(fd, 4096)
    except BlockingIOError:
        return
    except OSError:
        eof = True
        return
    if not chunk:
        eof = True
        return
    buf += chunk


def flush():
    with open(LOG, "wb") as f:
        f.write(buf)


def accepted_prompt_hits(b):
    """(accepted offsets, mid-line mentions, line-start banners, undecided-so-far).
    Each turned-away class is counted separately so the gate line can say which of
    its clauses did the work.

    Two independent clauses decide a needle occurrence, and both are evaluable on
    the bytes already read:

      line start. The prompt the shell prints is preceded by a newline. In the
        certified writer stream at 23b4fbb the real prompt at byte 727077 is
        preceded by b"skipped=3\\r\\r\\n", while the boot banner's mention at 2476 is
        preceded by b"elp' at the " -- mid-sentence. A mid-line needle is turned
        away, not accepted.

      the word after the needle. A *line-start* needle immediately followed by
        `prompt` is a banner that happens to begin a line, so it is turned away
        too. While fewer than len(BANNER_WORD) bytes have arrived and those bytes
        still spell toward `prompt`, the occurrence is *pending*: neither accepted
        nor rejected. This clause alone was not decidable on arrival -- g10's
        prefix walk measured a lookahead-only rule accepting the banner at prefix
        length 2485, where only "pro" of "prompt" had been read. Zero bytes after
        the needle is decisive and not pending, because the live prompt is the
        last thing this profile's stream holds.
    """
    hits, mid_line, word_after, pending = [], 0, 0, 0
    for m in re.finditer(re.escape(NEEDLE), b):
        if m.start() and b[m.start() - 1:m.start()] != b"\n":
            mid_line += 1
            continue
        after = b[m.end():m.end() + len(BANNER_WORD)]
        if after == BANNER_WORD:
            word_after += 1
        elif after and BANNER_WORD.startswith(after):
            pending += 1
        else:
            hits.append(m.start())
    return hits, mid_line, word_after, pending


def prompt_after(start):
    """First accepted prompt at or after `start` in the bytes read so far, or -1.
    Once the completion marker is present the prompt must follow it, so a banner
    or a mid-battery line can never close the gate."""
    hits, _, _, _ = accepted_prompt_hits(buf)
    comp = buf.rfind(COMPLETE)
    for h in hits:
        if h >= start and (comp < 0 or h > comp):
            return h
    return -1


def field(window, label):
    """(token_after_the_label, offset_of_the_label) or (None, -1).

    The report rows this driver reads are column-aligned, and the alignment is a
    property of the revision, not of the guest: at 4bef63f the physical-memory report
    was kernel/src/mm.rs:175 `"  Used:    {} frames ({} MiB)"` (four spaces) and
    `:185` `"  First region: 0x{start:016x}"` (one space), while at this head the same
    report is kernel/src/mm/pmm.rs:306 (thirteen spaces) and `:315` (five spaces). A
    needle carrying one revision's spaces cannot tell a reformat from a regression, so
    the search keys on the label and skips whatever run of spaces follows it.
    """
    i = window.find(label)
    if i < 0:
        return None, -1
    j = i + len(label)
    while j < len(window) and window[j:j + 1] in (b" ", b"\t"):
        j += 1
    k = j
    while k < len(window) and window[k:k + 1] not in (b" ", b"\t", b"\r", b"\n"):
        k += 1
    return window[j:k], i


def pre_field(window, label):
    """(token_before_the_label, offset_after_it) or (None, -1). The virtio total
    puts its number *before* its label -- kernel/src/hardware/pci.rs:227 is
    `"  {} VirtIO device(s)"` -- so `field`'s forward read cannot price it."""
    i = window.find(label)
    if i < 0:
        return None, -1
    j = i
    while j > 0 and window[j - 1:j] in (b" ", b"\t"):
        j -= 1
    k = j
    while k > 0 and window[k - 1:k] not in (b" ", b"\t", b"\r", b"\n"):
        k -= 1
    return window[k:j], j


def is_hex16(tok):
    return tok is not None and len(tok) == 18 and tok.startswith(b"0x") and all(
        c in b"0123456789abcdefABCDEF" for c in tok[2:])


def as_int(tok):
    """int() refuses bytes, so a field read out of the transcript has to be decoded
    before it can be compared; returning None on anything unparsable is what makes
    the rows fail closed rather than arithmetic on a zero nobody measured."""
    if tok is None:
        return None
    try:
        return int(tok.decode("ascii"))
    except (ValueError, UnicodeDecodeError):
        return None


# The four predicates the reply rows price. They are functions rather than inline
# expressions so g11-console-row-preflight.py can drive the shipped code over fixtures
# composed from the kernel's own format strings; a predicate the pre-flight re-types is
# a predicate the pre-flight does not test.
def used_frames(window):
    """The `Used:` count of kernel/src/mm/pmm.rs:306, or None if the reply has no such
    field -- None, never 0, so an absent census cannot read as an allocator holding
    nothing."""
    tok, _ = field(window, b"Used:")
    return as_int(tok)


def pci_count(window):
    tok, _ = field(window, b"Total PCI devices:")
    return as_int(tok)


def virtio_reply_holds(window, n):
    """True when the virtio report's own total, the device lines beside it, and the n
    virtio functions this script's argv was built with all say the same number."""
    tok, _ = pre_field(window, b"VirtIO device(s)")
    total = as_int(tok)
    return total is not None and total == window.count(b"  VirtIO ") == n


def is_vendor_word(tok):
    """kernel/src/cpu.rs:16 declares `vendor: [u8; 12]` and `:47-50` fill it from CPUID
    leaf 0's three 4-byte registers, so the field is exactly twelve ASCII letters. The
    WORD itself is the host's (AuthenticAMD here, GenuineIntel on an Intel box), which is
    why the shape is what the row asserts and the value is what it records."""
    return tok is not None and len(tok) == 12 and all(
        65 <= c <= 90 or 97 <= c <= 122 for c in tok)


asserts = []
names = []


def check(name, ok, detail=""):
    print(("PASS  %s" if ok else "FAIL  %s") % name)
    if detail:
        print("      %s" % detail)
    asserts.append(bool(ok))
    names.append(name)


# ── gate: wait for a console, not for a banner ───────────────────────────────
gate_deadline = time.time() + TIMEOUT
gate_at = -1
while time.time() < gate_deadline:
    gate_at = prompt_after(0)
    if gate_at >= 0:
        break
    if eof:
        break
    read_once()

if gate_at < 0:
    hits, mid_line, word_after, pending = accepted_prompt_hits(buf)
    print("FAIL  no console prompt within %.0f s" % TIMEOUT)
    print("      needle occurrences: %d | accepted-shape: %d | turned away: %d mid-line, %d "
          "followed by %r | still undecided at end of read: %d | [TEST:SUITE_COMPLETE] at: %d "
          "| bytes read: %d | console eof: %s"
          % (len(re.findall(re.escape(NEEDLE), buf)), len(hits), mid_line, word_after,
             BANNER_WORD, pending, buf.rfind(COMPLETE), len(buf), eof))
    flush()
    print("      guest reaped: %s" % stop_guest())
    sys.exit(1)

_, mid_line, word_after, _ = accepted_prompt_hits(buf[:gate_at])
comp = buf.rfind(COMPLETE, 0, gate_at)
print("info  prompt gate: accepted byte %d -- a needle at a line start that is not followed by "
      "%r; %d mid-line mention(s) and %d %r-led mention(s) turned away on the way; %s"
      % (gate_at, BANNER_WORD, mid_line, word_after, BANNER_WORD,
         "and after %r at byte %d" % (COMPLETE, comp) if comp >= 0 else
         "no completion marker in the stream yet, so the marker clause did not apply"))

# Boot-level rows search the boot section only -- bytes up to the accepted
# prompt -- so they are the boot's own output and cannot be satisfied later.
boot = buf[:gate_at]
for name, needle in (("AIOS Kernel", b"AIOS Kernel"),
                     ("Architecture: x86_64", b"Architecture: x86_64"),
                     ("Hardware discovery complete.", b"Hardware discovery complete.")):
    at = boot.find(needle)
    check(name, at >= 0, "byte %d of the %d-byte boot section before the prompt" % (at, len(boot)))


def cmd(text, needles, budget=8.0, closing_prompt=True, name=None):
    """Send one line, then read until every needle has arrived and -- when the
    command is expected to return control -- until the prompt that closes its
    reply. Assertions see only buf[mark:end], the reply to THIS command.
    `closing_prompt=False` is for the command that ends the session: reboot
    resets the guest and -no-reboot makes QEMU exit, so no prompt can follow.
    A resend happens only when the shell itself says "unknown command".
    Returns the reply window so the caller can price what the reply *says*, not
    only that a string appeared in it; `mm` is sent three times, so `name` keeps
    those rows distinguishable in the census."""
    global eof
    label = name or text
    if isinstance(needles, (bytes, str)):
        needles = [needles]
    sent = 0
    end = time.time() + budget
    mark = len(buf)
    while True:
        sent += 1
        os.write(fd, (text + "\n").encode())
        while time.time() < end:
            read_once()
            tail = buf[mark:]
            if all(n in tail for n in needles):
                if not closing_prompt:
                    break
                if prompt_after(mark) >= 0:
                    break
            if b"unknown command" in tail:
                break
            if eof:
                break
        tail = buf[mark:]
        if all(n in tail for n in needles) or b"unknown command" not in tail or sent == 2:
            break
        print("info  %s: shell answered unknown command, resending once" % text)
        end = time.time() + budget
        mark = len(buf)

    close = prompt_after(mark) if closing_prompt else -1
    window = buf[mark:close] if close >= 0 else buf[mark:]
    missing = [n for n in needles if n not in window]
    if missing:
        check(label, False, "reply %d byte(s) after %d send(s), needle(s) absent: %s | "
                           "console eof seen: %s | reply tail: %r"
                           % (len(window), sent, [n.decode() for n in missing], eof,
                              window[-300:]))
    else:
        check(label, True, "reply %d byte(s) after %d send(s), %s%s"
                           % (len(window), sent,
                              "%d needle(s) present" % len(needles),
                              ", closed by prompt at byte %d" % close if close >= 0 else
                              ", no closing prompt expected"))
    flush()
    return window


cmd("help", b"reboot     warm reset via UEFI ResetSystem")
cmd("info", b"Serial console: COM1 @ 115200 8N1")

# `cpu` prints kernel/src/cpu.rs:104 `  Vendor: {}` over `vendor: [u8; 12]` (cpu.rs:16)
# filled from CPUID leaf 0 (ebx/edx/ecx, cpu.rs:47-50), so the word the guest answers is
# the *host's* 12-byte vendor string: this lane's retained guest streams say
# AuthenticAMD 15 times, where an Intel host answers GenuineIntel. Pinning either one
# would make the row measure the host rather than the kernel, so the row asserts what
# the kernel guarantees about the field -- twelve ASCII letters, no NUL padding leaking
# into the token -- and records which word this boot answered.
w = cmd("cpu", b"Vendor:")
vendor, _ = field(w, b"Vendor:")
check("cpu reports a cpuid vendor word", is_vendor_word(vendor),
      "vendor field: %r (%d byte(s), expected the 12-byte CPUID string)"
      % (vendor, 0 if vendor is None else len(vendor)))
cmd("mem", b"Usable RAM")
cmd("memdb", b"atom[", budget=12.0)
cmd("manifest", b"AIOS Kernel")

# ── the frame allocator, priced as a contract rather than as a snapshot ───────
# `mm` runs three times. The old script froze three numbers into it
# ("First region: 0x0000000000100000", "Used:    8 frames", "Used:    0 frames"),
# which measured a machine from 2026-08-28; what the shell contract actually promises
# is an arithmetic relation, so that is what is asserted here:
#     alloc 8  -> Used rises by exactly 8, and the reply names the frame run it gave
#     free A 8 -> the reply repeats that same address back and says ok
#     mm       -> Used is exactly the baseline again (the frames went back)
# The report's own labels and the alloc/free line shapes come from this revision:
# kernel/src/mm/pmm.rs:292 (`FrameAlloc:`), `:306` (`Used:`), `:315` (`First region:`),
# kernel/src/shell.rs:56 (`alloc {pages} pages at 0x{addr:016x}`) and `:69`
# (`free 0x{addr:016x} {pages} pages: {ok|ignored}`).
w = cmd("mm", [b"FrameAlloc:", b"Used:", b"First region:"], name="mm baseline")
region0, _ = field(w, b"First region:")
base = used_frames(w)
check("mm baseline fields parse", base is not None and is_hex16(region0),
      "Used=%r First region=%r -- the baseline the two later mm rows are measured against; "
      "an unparsable Used leaves base None so the relations below refuse instead of "
      "arithmetic on a number nobody read" % (base, region0))
baseline = base or 0

w = cmd("alloc 8", b"alloc 8 pages at 0x", name="alloc 8")
addr, _ = field(w, b"alloc 8 pages at")
check("alloc 8 names a 16-hex-digit frame run", is_hex16(addr),
      "reply field: %r" % addr)

w = cmd("mm", b"Used:", name="mm after alloc 8")
charged_now = used_frames(w)
check("the eight frames are charged", charged_now == baseline + 8,
      "Used went %d -> %r (expected %d)" % (baseline, charged_now, baseline + 8))

# The run to release is the one `alloc 8` named, so the request is composed from the
# guest's own reply and the reply is asserted against the exact line
# kernel/src/shell.rs:69 produces for it. If the address never arrived the row refuses
# rather than inventing one to free: guessing 0x100000 would test whatever the kernel
# happened to hand back, which is the kind of agreement with the expectation that this
# whole rewrite exists to remove.
if addr is None:
    check("free the run alloc 8 handed back (not sent)", False,
          "the alloc reply carries no parsable 16-hex address, so there is no run to "
          "release | alloc reply tail: %r" % w[-300:])
else:
    free_cmd = "free %s 8" % addr.decode()
    expected_free = ("free %s 8 pages: ok" % addr.decode()).encode()
    w = cmd(free_cmd, expected_free, name="free the run alloc 8 handed back")

w = cmd("mm", b"Used:", name="mm after free")
returned_now = used_frames(w)
check("the eight frames are returned", returned_now == baseline,
      "Used went %d -> %r -> %r (the last must equal the baseline %d, which is what makes "
      "this the allocator returning the run rather than the counter never moving)"
      % (baseline, charged_now, returned_now, baseline))

# `pci` prints kernel/src/hardware/pci.rs:201 `  Total PCI devices: {n}` over whatever
# the machine enumerates, so the count is not derivable from this script's argv --
# this lane's harness argv reports 6 and 8 where this argv reported 5 at 4bef63f. The
# row therefore asserts the floor the argv does guarantee (this script passes
# virtio-blk-pci and a virtio-net-pci, both PCI devices) and records the count.
w = cmd("pci", b"Total PCI devices:")
n_pci = pci_count(w)
check("pci census counts the virtio functions this argv passes, at minimum",
      n_pci is not None and n_pci >= VIRTIO_N,
      "Total PCI devices=%r, argv virtio functions=%d -- the count is recorded, not pinned: "
      "the enumeration belongs to the machine (the retained harness stream at 23b4fbb answers "
      "8 with four virtio functions), so only the floor derived from this script's own argv is "
      "asserted" % (n_pci, VIRTIO_N))

# `virtio` prints one `  {vid}:{did}  VirtIO {name}` line per device (pci.rs:212-219)
# and then the total (pci.rs:227), and the argv array above is what decides how many
# virtio functions this boot was given. So both the arithmetic inside the reply and the
# argv-derived count are checkable, unlike the frozen `2 VirtIO device(s)` the old script
# carried -- which a wider argv satisfied by luck and a narrower one would have failed.
w = cmd("virtio", b"VirtIO device(s)")
n_v, _ = pre_field(w, b"VirtIO device(s)")
items = w.count(b"  VirtIO ")
check("virtio total equals the devices it lists and the argv passes",
      virtio_reply_holds(w, VIRTIO_N),
      "total=%r, item lines in the reply=%d, argv virtio functions=%d (counted from the "
      "VIRTIO_DEV array that builds this QEMU command): the reply has to agree with itself "
      "and with what this boot was given" % (n_v, items, VIRTIO_N))

# Reboot ends the emulation (-no-reboot), so this row cannot wait for a prompt.
cmd("reboot", b"rebooting...", budget=6.0, closing_prompt=False)
time.sleep(2)
flush()
reaped = stop_guest()
try:
    os.close(fd)
except OSError:
    pass

# ── gate: the battery's own evidence ─────────────────────────────────────────
# What every row above decides is what the REPL answered. None of them decided
# that the suite ran, that it finished, or that it reported zero failures:
# COMPLETE was read only to name a byte in the gate's info line, so a boot with a
# `[TEST:FAIL]` on the wire -- or with no completion line at all, or with the
# line cut off mid-write -- still collected a green session rc as long as the
# prompt answered every verb. These rows decide from the kernel's marker stream
# alone, over `boot`, the bytes before the accepted prompt, so a later console
# command cannot satisfy a battery row any more than the boot banner can satisfy
# the prompt.
#
# The functions are lifted, not re-typed, on the same terms as the reply
# predicates above: artifacts/integ-20261001/g13-console-battery-preflight.py
# drives them over fixtures composed from the kernel's own marker print sites,
# with no boot and no pty.
MARKER_RE = re.compile(rb"\[TEST:(BEGIN|PASS|FAIL|SKIP)\] ([^\r\n]*)")
FIELD_RE = re.compile(rb"([a-z_]+)=(\d+)")
TALLY_KEYS = ("passed", "failed", "skipped")


def marker_lines(section):
    """[(kind, name)] in the order the kernel wrote them.

    The name is the first token because the verdict lines carry a reason beside it
    -- kernel/src/multicore_test.rs:106 prints `[TEST:SKIP] {name} reason="…"` --
    while kernel/src/shell.rs:1018 opens the window as `[TEST:BEGIN] boot`."""
    rows = []
    for m in MARKER_RE.finditer(section):
        tokens = m.group(2).strip().split()
        rows.append((m.group(1).decode("ascii"),
                     tokens[0].decode("utf-8", "replace") if tokens else ""))
    return rows


def tally_fields(line):
    """The completion line's three counters, None for a field that is absent or
    unparsable -- never 0, so a tally nobody read cannot agree with a stream that
    has no verdicts either."""
    found = {m.group(1).decode("ascii"): as_int(m.group(2)) for m in FIELD_RE.finditer(line)}
    return {k: found.get(k) for k in TALLY_KEYS}


def battery_rows(section):
    """[(name, ok, detail)] decided from the marker stream, with no console reply
    and no host-side guess about what the suite meant to run."""
    lines = marker_lines(section)
    counts = {k: sum(1 for g, _ in lines if g == k)
              for k in ("BEGIN", "PASS", "FAIL", "SKIP")}
    adjudicated = {name for g, name in lines if g != "BEGIN"}
    unadjudicated = sorted({name for g, name in lines
                            if g == "BEGIN" and name not in adjudicated})
    comp_at = section.rfind(COMPLETE)
    comp_line = b""
    if comp_at >= 0:
        nl = section.find(b"\n", comp_at)
        comp_line = section[comp_at:(nl if nl >= 0 else len(section))]
    tally = tally_fields(comp_line)
    read = " ".join("%s=%s" % (k, tally[k]) for k in TALLY_KEYS)
    observed = ("observed PASS=%d FAIL=%d SKIP=%d over %d opened window(s)"
                % (counts["PASS"], counts["FAIL"], counts["SKIP"], counts["BEGIN"]))
    rows = [
        ("battery printed its completion line with all three counters",
         comp_at >= 0 and all(tally[k] is not None for k in TALLY_KEYS),
         "completion marker at byte %d of the %d-byte boot section | %s | line: %r"
         % (comp_at, len(section), read, comp_line[:160])),
        ("the battery reported no failures",
         tally["failed"] == 0,
         "%s, and %s -- the two are read independently, so a tally that hides a "
         "failure and a failure the tally does not report are both refusals"
         % (read, observed)),
        ("no failure marker reached the console",
         counts["FAIL"] == 0,
         "%s | %s" % (read, observed)),
        ("the completion tally equals the verdict lines the kernel printed",
         all(tally[k] is not None and tally[k] == c for k, c in
             (("passed", counts["PASS"]), ("failed", counts["FAIL"]),
              ("skipped", counts["SKIP"]))),
         "%s vs %s. The reported passed is seeded at kernel/src/shell.rs:996 from the "
         "windows the boot path opened before the battery, so a disagreement here means "
         "the suite total does not describe this stream -- it is not a pass nobody counted"
         % (read, observed)),
        ("every window the battery opened reached a verdict",
         not unadjudicated,
         "%s | windows that opened and never adjudicated: %s"
         % (observed, ", ".join(unadjudicated) if unadjudicated else "none")),
    ]
    return rows


def verdict_door(prefix, manifest="xtask/Cargo.toml"):
    """(rc, tail) from the runner's own re-certification door over one transcript.

    This is not a second copy of the rules above -- `cargo xtask log-verdict` is
    the no-boot entry to `TestReport::validate()`, the same contract a live run
    folds through, and it carries the single truncation rule the runner applies.
    A session whose rows all pass over a log the door refuses has started
    disagreeing with the runner about what its own bytes say, which is exactly how
    a torn tail re-certified as PASS before the rule was shared.

    `rc=None` means the door never ran, which is a refusal, not a pass.
    """
    argv = ["cargo", "run", "--release", "--manifest-path", manifest, "--",
            "log-verdict", prefix]
    try:
        done = subprocess.run(argv, capture_output=True, text=True, timeout=900)
    except (OSError, subprocess.SubprocessError) as err:
        return None, "%s -> %s" % (" ".join(argv), err)
    tail = [ln for ln in (done.stdout + done.stderr).splitlines() if ln.strip()][-12:]
    return done.returncode, " / ".join(tail)


# Retained beside the transcript rather than only asserted in memory: the door
# takes a path, and `buf[:gate_at]` ends on the newline the prompt gate required
# before the accepted needle, so what is handed over is whole lines. The sink is
# rewritten (`wb` truncates) once per run, next to the log it is a prefix of.
BATTERY_LOG = LOG + ".battery"
with open(BATTERY_LOG, "wb") as fh:
    fh.write(boot)
for row_name, row_ok, row_detail in battery_rows(boot):
    check(row_name, row_ok, row_detail)
door_rc, door_tail = verdict_door(BATTERY_LOG)
check("the runner's verdict door certifies the battery section of this transcript",
      door_rc == 0,
      "log-verdict %s: rc=%s | %s (the door is the same validate() a live run folds "
      "through, so this row is the leg agreeing with the runner rather than grading "
      "itself)" % (BATTERY_LOG, door_rc, door_tail))

bad = [i for i, a in enumerate(asserts) if not a]
print("info  transcript bytes retained: %d (log: %s) | rows: %d asserted, %d refused %s | guest "
      "reaped: %s" % (len(buf), LOG, len(asserts), len(bad),
                      ("(row index/label: %s)" % ", ".join(
                          "%d:%s" % (i, names[i]) for i in bad)) if bad else "", reaped))
sys.exit(0 if all(asserts) else 1)
PY

kill "$GUEST" 2>/dev/null || true
# Bounded escalation instead of the old unbounded sleep-watchdog: if the python block
# died before it could signal QEMU, a bare SIGTERM might be ignored and `wait` below
# would then hang the leg forever. 3 s of patience, then SIGKILL, then reap.
for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30; do
    kill -0 "$GUEST" 2>/dev/null || break
    sleep 0.1
done
kill -9 "$GUEST" 2>/dev/null || true
QEMU_RC=0
wait "$GUEST" 2>/dev/null || QEMU_RC=$?
# `kill -0` succeeds on a zombie, so this loop always spends its full budget when the
# guest is already dead-but-unreaped. That is 3 s, not a hang, and the alternative --
# trusting a bare `wait` after one SIGTERM -- is what could hang the leg.

BYTES=$(( $(wc -c < "$LOG" 2>/dev/null || echo 0) ))
# The battery prefix is the sink the verdict door was handed, so its own byte count
# goes on the same line as the transcript's: a reader can then see how many bytes
# were certified instead of inferring them. "absent" is printed as itself, because
# a leg that died before the gate opened has no prefix and a zero would read as an
# empty one.
# `tr -d ' '` because this host's `wc -c` right-justifies into field width: the census
# is a number a reader (and the driver at
# `artifacts/qoder-acceptfailclosed-20261011/g2-rc-fold-driver.sh`) compares, and a
# padded one does not equal the byte count it names. `$BYTES` above needs no such
# treatment -- it is folded through `$(( ))`, which discards the spaces.
BATTERY_BYTES=absent
[ -f "$LOG.battery" ] && BATTERY_BYTES=$(wc -c < "$LOG.battery" | tr -d ' ')
echo "session log: $LOG (bytes=$BYTES, battery prefix: $LOG.battery bytes=$BATTERY_BYTES, session rc=$RC, qemu rc=$QEMU_RC)"
# The leg's status has to carry the guest's own exit, or a session that answered
# every verb over a QEMU that reported failure reads green. What a healthy run of
# this script looks like is measured rather than assumed: the guest's own reboot
# under -no-reboot makes QEMU exit 0, and every retained taking reads `qemu rc=0`
# (`artifacts/integ-20261001/g12-console-leg-9433d65-c1.log`, `-c2-c3d5a76.log`,
# `artifacts/qoder-consoleintegration-20261008/p4-nokbd-console-leg-6002aa4-*.txt`),
# so a nonzero value is not this leg's shape. Two statuses are the exception: 143 and
# 137, because those are what this script's own teardown produces -- it sends SIGTERM
# and then SIGKILL above, and a shell reports signal death as 128+signal. They say
# nothing about the guest and must not be folded in as though they did; the runner draws
# the same line (`RunOutcome::is_unclean_exit` believes an `Exited` status only).
# The membership is enumerated rather than written as `-gt 128`: that form would also
# excuse status 255, and 255 is not a signal death (no signal is 127) but QEMU's own
# `exit(-1)`, which is precisely the guest-side failure this clause exists to catch. A
# foreign kill producing 137/143 is indistinguishable from this leg's, which is the cost
# of the exception; both branches print, because a teardown that had to kill a guest
# that should have rebooted itself is worth reading either way.
if [ "$QEMU_RC" = 137 ] || [ "$QEMU_RC" = 143 ]; then
    echo "note: qemu was terminated by this leg's teardown (signal $((QEMU_RC - 128))); its status is not evidence about the guest"
elif [ "$QEMU_RC" -ne 0 ] && [ "$RC" -eq 0 ]; then
    echo "FAIL: every session row passed, but qemu exited on its own with status $QEMU_RC"
    RC="$QEMU_RC"
fi
exit "$RC"
