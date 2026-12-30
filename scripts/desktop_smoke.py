"""Desktop smoke checks on unscaled QEMU P6 frames. No image-library dependency."""
import argparse
from functools import lru_cache
import os
from pathlib import Path
import re
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
SHOT = ROOT / "scripts/desktop-shot.sh"
READY = b"[DESKTOP:READY]"
PROMPT = "aios> "
BAR_INK = bytes((232, 236, 244))
GREEN = bytes((85, 255, 85))
GREY = bytes((170, 170, 170))
WHITE = bytes((255, 255, 255))
CURSOR = bytes((112, 222, 152))
# kernel/src/desktop/{layout,session,termwin}.rs: 12px gap, 28px bar,
# 1px frame border, 20px title and 4px client padding.
X, Y, COLS, ROWS = 17, 65, 60, 20
STAGES = ("before", "typed", "after", "menu", "restored")


class CheckFailed(Exception):
    """A complete capture failed a desktop assertion."""


def require(ok, reason):
    if not ok:
        raise CheckFailed(reason)


@lru_cache(maxsize=1)
def font():
    # Read just the printable glyph literals. Never execute Rust source.
    source = (ROOT / "desktop/text/src/font.rs").read_text(encoding="utf-8")
    art = source.partition("pub const GLYPH_ART:")[2].partition("\n];")[0]
    rows = re.findall(r'"([.#]{5})"', art)
    if len(rows) != 95 * 8:
        raise ValueError("unsupported desktop font table")
    return {chr(32 + n): rows[n * 8:n * 8 + 8] for n in range(95)}


class Frame:
    def __init__(self, path):
        with path.open("rb") as stream:
            header = stream.read(128)
            match = re.match(rb"P6\s+(\d+)\s+(\d+)\s+255(?:\r\n|[\n \t])", header)
            if not match:
                raise ValueError(f"{path}: expected a QEMU P6 8-bit RGB header")
            self.w, self.h = map(int, match.groups())
            if not (0 < self.w <= 4096 and 0 < self.h <= 4096):
                raise ValueError(f"{path}: unsupported frame size")
            stream.seek(match.end())  # First pixel may itself be whitespace.
            size = 3 * self.w * self.h
            self.rgb = stream.read(size + 1)
            if len(self.rgb) != size:
                raise ValueError(f"{path}: wrong P6 raster length")

    def box(self, x, y, w, h):
        if x < 0 or y < 0 or x + w > self.w or y + h > self.h:
            raise ValueError("frame does not fit desktop layout")
        return b"".join(self.rgb[i:i + 3 * w] for i in
                        (3 * (r * self.w + x) for r in range(y, y + h)))

    def shows(self, text, x, y, scale, ink):
        # Check every display pixel, including the gaps between glyphs.
        paper = bytes((10, 12, 18)) if ink == BAR_INK else bytes(3)
        expected = bytearray()
        for row in range(8):
            dots = "".join(font()[ch][row] + "..." for ch in text)
            expected.extend(b"".join((ink if d == "#" else paper) * scale
                                     for d in dots) * scale)
        return self.box(x, y, len(text) * 8 * scale, 8 * scale) == expected


BLACK = bytes(3)
MENU = ("Terminal", "Assistant", "Files", "Monitor")
BOOT = re.compile(rb"\[DESKTOP\] boot screen=([1-9]\d{0,3})x([1-9]\d{0,3}) "
                  rb"cell=(8|16) heap free=\d+ need=\d+ peak_used=\d+")
FOOT = re.compile(rb"\[TEST:SUITE_COMPLETE\] passed=([1-9]\d*) failed=0 skipped=(0|[1-9]\d*)")
LAST = "  shutdown   cold reset (ACPI S5 later)"
PENULT = "  reboot     warm reset via UEFI ResetSystem"


@lru_cache(maxsize=1)
def help_lines():
    text = (ROOT / "kernel/src/shell.rs").read_bytes()
    body = text.split(b"\nfn print_help() {\n", 1)[1].split(b"\n}", 1)[0]
    lines = re.findall(rb'^    crate::kprintln!\("([^"\\]+)"\);$', body, re.M)
    if len(lines) != 34 or len(lines) != len(body.splitlines()):
        raise ValueError("unexpected help producer")
    return lines


def layout(width, height, local):
    usable = 800 if local and width >= 1024 else width
    cell = next((c for c in (16, 8) if usable >= COLS * c + 34
                 and height >= ROWS * c + 244), None)
    require(cell is not None, "no desktop grid at these dimensions")
    return cell


def unique(lines, fragment, exact=None):
    found = [i for i, line in enumerate(lines) if fragment in line]
    require(len(found) == 1, f"missing or ambiguous {fragment!r}")
    i = found[0]
    require(lines[i].count(fragment) == 1 and (exact is None or lines[i] == exact),
            f"malformed {fragment!r}")
    return i


def records(serial):
    # Serial CR is also inserted before an explicit CRLF in shell::read_line.
    lines = serial.replace(b"\r\r\n", b"\n").replace(b"\r\n", b"\n").split(b"\n")
    if lines and lines[-1] == b"":
        lines.pop()
    require(lines and b"\x00" not in serial and not any(b"\r" in x for x in lines),
            "incomplete serial record")
    require(not re.search(rb"\[TEST:FAIL(?!/FAIL)|\[(?:PANIC|FATAL|CRASH|TEST:ERROR|DESKTOP:FAIL)"
                          rb"|\bpanic(?:ked)?[:! ]|\bfailed=[1-9]|serial console only"
                          rb"|(?:^|\s)FAIL(?:ED)?(?:\s|$)", serial, re.I | re.M),
            "failure evidence present")
    return lines


def suite(lines):
    end = unique(lines, b"[TEST:SUITE_COMPLETE")
    count = FOOT.fullmatch(lines[end])
    require(count, "incomplete or unsuccessful suite")
    cases = []
    for i, line in enumerate(lines):
        if b"[TEST:PASS]" not in line and b"[TEST:SKIP]" not in line:
            continue
        event = re.fullmatch(rb"\[TEST:(PASS|SKIP)\] ([\w.:/-]+)(?: .*)?", line)
        require(i < end and event and line.count(b"[TEST:") == 1, "invalid test record")
        cases.append(event.groups())
    require(len({name for kind, name in cases}) == len(cases), "duplicate test")
    require(tuple(sum(kind == k for kind, _ in cases) for k in (b"PASS", b"SKIP"))
            == tuple(map(int, count.groups())), "test tally disagrees with serial")
    return end


def negative(serial):
    lines = records(serial)
    mode = unique(lines, b"[BOOTMODE]", b"[BOOTMODE] selftest")
    end = suite(lines)
    prompt = unique(lines, b"aios>", PROMPT.encode())
    require(mode < end < prompt == len(lines) - 1
            and not any(x in serial for x in (b"[DESKTOP:READY", b"[DESKTOP] boot screen",
                                               b"[KBD] submit", b"[DESKTOP:FAIL")),
            "expected a completed non-desktop control and a new prompt")


def submission(serial, keys, width, height, cell, machine):
    lines = records(serial)
    ready = unique(lines, b"[DESKTOP:READY", READY)
    boot = unique(lines, b"[DESKTOP] boot")
    shape = BOOT.fullmatch(lines[boot])
    require(shape and tuple(map(int, shape.groups())) == (width, height, cell),
            "frame, profile and boot log disagree")
    modes = [(i, x) for i, x in enumerate(lines) if b"[BOOTMODE]" in x]
    names = [b"[BOOTMODE] desktop", b"[BOOTMODE] desktop boot: the self-test battery is skipped"]
    if machine == "gui":
        names = [b"[BOOTMODE] selftest"]
        require(suite(lines) < boot, "expected completed pre-desktop suite")
    else:
        require(b"[TEST:SUITE_COMPLETE" not in serial, "unexpected self-test suite")
    require([x for i, x in modes] == names and modes[-1][0] < boot < ready, "wrong boot mode or order")
    command = (PROMPT + keys).encode("ascii")
    submit = f"[KBD] submit bytes={len(keys)} from_kbd={len(keys)+1}".encode()
    sent = unique(lines, b"[KBD] submit", submit)
    prompts = [i for i, x in enumerate(lines) if b"aios>" in x]
    require(sent > ready + 1 and prompts == [sent-1, len(lines)-1] and
            lines[sent-1] == command and lines[-1] == PROMPT.encode(),
            "unmatched command, keyboard submit or prompt")
    reply = lines[sent+1:-1]
    require(reply and not any(b"[DESKTOP]" in x or b"[KBD]" in x
                              for i, x in enumerate(lines) if i > ready and i != sent),
            "empty reply, focus change or extra event")
    if keys == "help":
        require(reply == help_lines() and reply[:2] == [b"AIOS boot shell", b"  help       this list"] and
                reply[-2:] == [PENULT.encode(), LAST.encode()] and
                lines.count(reply[0]) == lines.count(reply[-1]) == 1,
                "missing new complete help reply")
    text = reply[-1].decode("ascii")
    require(text.strip() and len(text) < COLS and all(ch in font() for ch in text),
            "need a printable single-row response tail")
    return text


def has_cursor(frame, x, y, cell):
    return frame.box(x, y, cell, cell) == BLACK * (cell * (cell-2)) + CURSOR * (2 * cell)


def check_panel(frame, scale):
    for i, label in enumerate(MENU):
        require(frame.shows(label, 12 + 26 * scale, 40 + (12 + 12*i) * scale, scale, BAR_INK),
                f"launcher row {label} missing")


def judge(frames, serial, keys="help", local=False, machine="desktop"):
    before, typed, after, menu, restored = frames
    require(len({(f.w, f.h) for f in frames}) == 1, "frame size changed")
    w, h = before.w, before.h
    cell = layout(w, h, local)
    response = submission(serial, keys, w, h, cell, machine)
    scale = cell // 8
    bar = 2 if w >= 964 else 1
    key_names(keys)
    for frame in frames:
        require(frame.shows("AIOS", 12+14*bar, 14-4*bar, bar, BAR_INK), "missing top bar")
    row, start = Y + cell, X + len(PROMPT) * cell
    grid = (X, Y, COLS * cell, ROWS * cell)
    for frame in (before, typed):
        require(frame.shows("AIOS desktop terminal", X, Y, scale, bytes((255,255,85))),
                "missing terminal banner")
        require(frame.shows(PROMPT, X, row, scale, GREEN), "terminal lost focus or prompt")
        require(not any(frame.box(X, row+cell, COLS*cell, (ROWS-2)*cell)),
                "prior output on a fresh desktop")
    width = (COLS-len(PROMPT)) * cell
    require(has_cursor(before, start, row, cell) and
            not any(before.box(start+cell, row, width-cell, cell)), "baseline input not empty")
    stop = start + len(keys)*cell
    require(typed.shows(keys, start, row, scale, GREY) and has_cursor(typed, stop, row, cell)
            and not any(typed.box(stop+cell, row, width-(len(keys)+1)*cell, cell)),
            "typed command does not match before Enter")
    require(before.box(X, Y, COLS*cell, cell) == typed.box(X, Y, COLS*cell, cell),
            "terminal changed outside the input")
    rows = [r for r in range(2, ROWS)
            if after.shows(PROMPT, X, Y+r*cell, scale, GREEN)
            and has_cursor(after, start, Y+r*cell, cell)]
    require(len(rows) == 1, "no unique new prompt")
    r = rows[0]
    require(after.shows(response.ljust(COLS), X, Y+(r-1)*cell, scale, WHITE),
            "no matching reply in terminal immediately before prompt")
    if keys == "help":
        require(r == ROWS-1 and after.shows(PENULT.ljust(COLS), X, Y+(r-2)*cell, scale, WHITE),
                "incomplete scrolled help")
    require(not any(after.box(start+cell, Y+r*cell, width-cell, cell)), "trailing prompt input")
    zoom = 2 if w >= 480 else 1
    check_panel(menu, zoom)
    panel = (12, 40, 228*zoom, 68*zoom)
    require(menu.box(*panel) != after.box(*panel) and restored.box(*panel) == after.box(*panel)
            and restored.box(*grid) == after.box(*grid), "menu dismissal did not restore pixels")
    return f"{w}x{h} cell={cell} typed={keys!r} reply=ok launcher=open/restore"


def key_names(keys):
    if not keys.strip() or len(keys) >= COLS - len(PROMPT):
        raise ValueError("--keys must fit a single non-empty prompt line")
    names = []
    for ch in keys:
        if ch in "abcdefghijklmnopqrstuvwxyz0123456789":
            names.append(ch)
        elif ch in "ABCDEFGHIJKLMNOPQRSTUVWXYZ":
            names.append("shift-" + ch.lower())
        elif ch in " -./_":
            names.append({" ": "spc", "-": "minus", ".": "dot", "/": "slash",
                          "_": "shift-minus"}[ch])
        else:
            raise ValueError(f"unsupported --keys character {ch!r}")
    return names


def paths(out, extra):
    if out.suffix != ".png" or "\n" in str(out) or "\r" in str(out):
        raise ValueError("--out must end in .png")
    base = str(out)[:-4]
    result = [out, Path(base+".ppm"), Path(base+".serial.log"), Path(base+".xtask.log")]
    for f in extra:
        if f.suffix != ".ppm" or f.parent != out.parent:
            raise ValueError("extra dumps must be .ppm files alongside --out")
        result.extend([f, f.with_suffix(".png")])
    if len(set(result)) != len(result):
        raise ValueError("duplicate output")
    return result


def guards(files):
    for f in files:
        if os.path.lexists(f):
            raise ValueError(f"refusing to reuse {f}")
    if not files[0].parent.is_dir() or files[0].parent.is_symlink():
        raise ValueError("need an existing output directory")


def events(args, out):
    if args.shot:
        program = []
        for name, value in args.commands or []:
            if name == "--monitor-line":
                op, _, value = value.partition(" ")
                name = {"screendump": "--dump", "sendkey": "--sendkey"}.get(op)
            if name == "--sendkey" and re.fullmatch(r"[a-zA-Z0-9_]+(?:-[a-zA-Z0-9_]+)*", value):
                program.append(("sendkey", value))
            elif name == "--dump" and value and not any(c in value for c in "\n\r"):
                program.append(("screendump", Path(value).absolute()))
            else:
                raise ValueError("expected a key sequence or a named screendump")
        return program
    keys = key_names(args.keys)
    if args.expect == "FAIL":
        if args.machine != "minimal":
            raise ValueError("use --machine minimal for the negative control")
        return []
    if args.machine not in ("desktop", "gui"):
        raise ValueError("pass profile must be desktop or gui")
    def snap(stage):
        return "screendump", Path(str(out)[:-4] + "." + stage + ".ppm")
    return [snap("before"), *(("sendkey", key) for key in keys), snap("typed"),
            ("sendkey", "ret"), snap("after"), ("sendkey", "tab"), snap("menu"),
            ("sendkey", "tab")]


def validate_file(path):
    import stat
    mode = path.lstat()
    if not stat.S_ISREG(mode.st_mode) or mode.st_size == 0:
        raise ValueError(f"missing, empty or non-regular output {path}")


def capture(args, files, program):
    # HMP only sees generated basenames inside a fresh private spool. Preserve
    # it even on error. Link out with no replacement, including after a race.
    import tempfile
    guards(files)
    private = Path(tempfile.mkdtemp(prefix=".desktop-", dir=files[0].parent)).resolve()
    print("desktop-shot: capture directory", private, flush=True)
    if not re.fullmatch(r"/[A-Za-z0-9_./-]+", str(private)):
        raise ValueError("choose an output directory without HMP metacharacters")
    inside = {f: private / f"{i}{f.suffix}" for i, f in enumerate(files)}
    out, final, serial, log = [inside[f] for f in files[:4]]
    script = [f"{op} {inside.get(value, value)}" for op, value in program]
    script += [f"screendump {final}"]
    cargo = ["cargo", "run", "--locked", "--release", "--manifest-path", "xtask/Cargo.toml", "--"]
    feeder = r"""set -euo pipefail
seconds=$1; settle=$2; serial=$3
shift 3
deadline=$((SECONDS + seconds))
while ((SECONDS < deadline)); do
    if grep -Fxq '[DESKTOP:READY]' "$serial" 2>/dev/null ||
       grep -Eq '^\[DESKTOP:READY\][[:space:]]*$' "$serial" 2>/dev/null; then break; fi
    sleep 1
done
sleep "$settle"
for cmd in "$@"; do
    printf '%s\n' "$cmd"
    sleep 1
done
sleep 1
printf 'quit\n'
"""
    with log.open("xb") as output:
        with subprocess.Popen(["bash", "-c", feeder, "capture", str(args.wait),
                               str(args.settle), str(serial), *script], cwd=ROOT,
                              stdout=subprocess.PIPE) as driver:
            try:
                subprocess.run(cargo + ["qemu", "--machine", args.machine,
                               "--smp", str(args.smp), "--memory", str(args.memory),
                               "--serial-log", str(serial), "--screendump", str(final)],
                               stdin=driver.stdout, cwd=ROOT, stdout=output,
                               stderr=subprocess.STDOUT, check=True)
            finally:
                driver.stdout.close()
            if driver.wait() != 0:
                raise ValueError("incomplete monitor feed")
    for f, raw in inside.items():
        if f.suffix == ".ppm":
            validate_file(raw)
            Frame(raw)
            png = inside[f.with_suffix(".png")]
            subprocess.run(cargo + ["ppm-to-png", "--in", str(raw), "--out", str(png)],
                           cwd=ROOT, check=True)
    for f in inside.values():
        validate_file(f)
    for f, saved in inside.items():
        os.link(saved, f, follow_symlinks=False)


def run(args):
    out = Path(args.out).absolute()
    program = events(args, out)
    extra = [x for op, x in program if op == "screendump"]
    files = paths(out, extra)
    if args.plan:
        guards(files)
        for op, name in program + [("screendump", files[1])]:
            print(op, name)
        return
    if not args.check_frames:
        capture(args, files, program)
    for f in [files[2], files[1], *extra]:
        validate_file(f)
    if files[2].stat().st_size > 16 * 1024 * 1024:
        raise ValueError("serial log too large")
    serial = files[2].read_bytes()
    final = Frame(files[1])
    if args.shot:
        if args.require_marker:
            unique(records(serial), b"[DESKTOP:READY", READY)
        print("desktop-shot: DONE", out)
    elif args.expect == "FAIL":
        negative(serial)
        print("desktop-smoke: RESULT=FAIL (expected negative control) rc=0")
    else:
        result = judge([Frame(p) for p in extra] + [final], serial, args.keys,
                       args.local_assistant, args.machine)
        print(f"desktop-smoke: {result} RESULT=PASS rc=0")


class Ordered(argparse.Action):
    def __call__(self, parser, args, value, option_string=None):
        args.commands = [*(args.commands or []), (option_string, value)]


def main():
    os.umask(0o077)
    p = argparse.ArgumentParser(description=__doc__, allow_abbrev=False,
                                epilog="The default mode starts a guest. Use --plan for a dry run or "
                                       "--check-frames to read existing captures.")
    p.add_argument("action", choices=("smoke", "shot"))
    modes = p.add_mutually_exclusive_group()
    modes.add_argument("--plan", action="store_true")
    modes.add_argument("--check-frames", action="store_true")
    p.add_argument("--machine")
    p.add_argument("--memory", type=int, default=2048)
    p.add_argument("--smp", type=int, default=1)
    p.add_argument("--wait", type=int, default=240)
    p.add_argument("--settle", type=int, default=3)
    p.add_argument("--keys", default="help")
    p.add_argument("--local-assistant", action="store_true",
                   help="expect the local assistant grid in an already configured build")
    p.add_argument("--out")
    p.add_argument("--expect", choices=("PASS", "FAIL"), default="PASS")
    p.add_argument("--require-marker", action="store_true")
    p.add_argument("--sendkey", "--dump", "--monitor-line", dest="commands", action=Ordered)
    args = p.parse_args()
    args.shot = args.action == "shot"
    if not args.machine:
        args.machine = "gui" if args.shot else "desktop"
    if args.out is None:
        args.out = os.path.join(os.getenv("TMPDIR") or "/tmp", "aios-desktop-"+args.action+".png")
    if (min(args.wait, args.memory, args.smp) <= 0 or args.settle < 0
            or not re.fullmatch("[a-zA-Z0-9_-]+", args.machine)
            or (not args.shot and args.commands)
            or (args.shot and (args.expect != "PASS" or args.check_frames or args.local_assistant))
            or (args.expect == "FAIL" and args.require_marker)):
        p.error("invalid machine, timing or mode")
    try:
        run(args)
    except CheckFailed as exc:
        print(f"desktop-{args.action}: RESULT=FAIL rc=1 - {exc}", file=sys.stderr)
        return 1
    except (OSError, ValueError, subprocess.CalledProcessError) as exc:
        print(f"desktop-{args.action}: ERROR rc=2 - {exc}", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())
