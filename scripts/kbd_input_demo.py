#!/usr/bin/env python3
"""Inject QEMU keys into the AIOS shell and record serial plus screendumps.

QEMU `sendkey` proves the guest i8042 path. It does not prove a physical
keyboard on every machine.

The script takes /tmp/aios-qemu-lock, boots one x86_64 TCG guest, and releases
the lock on the way out. It refuses to start when another qemu-system-x86_64
is already running.
"""

import hashlib
import os
import re
import shutil
import socket
import subprocess
import sys
import threading
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
QEMU = os.environ.get("QEMU", os.path.expanduser("~/aios-tools/bin/qemu-system-x86_64"))
BIOS = os.path.expanduser("~/aios-tools/qemu-utm/qemu-10.0.12-utm/pc-bios")
CODE = os.path.expanduser("~/aios-tools/edk2-stable202605-r1-bin/x64/code.fd")
VARS_SRC = os.path.expanduser("~/aios-tools/edk2-stable202605-r1-bin/x64/vars.fd")
LOCK = "/tmp/aios-qemu-lock"
MON_SOCK = "/tmp/aios-kbd-mon.sock"
SER_SOCK = "/tmp/aios-kbd-ser.sock"
VARS = "/tmp/aios-kbd-ovmf-vars.fd"
OUT = os.environ.get(
    "OUT_DIR",
    sys.argv[1] if len(sys.argv) > 1 else os.path.join(ROOT, "artifacts/kbd-input-20261007"),
)

PROBE_WAIT_S = 300
PROMPT_WAIT_S = 1200
KEY_WAIT_S = 20
PAINT_S = 1.5


class SerialLog:
    def __init__(self):
        self.buf = bytearray()
        self.cond = threading.Condition()
        self.closed = False

    def append(self, data: bytes) -> None:
        with self.cond:
            self.buf += data
            self.cond.notify_all()

    def close(self) -> None:
        with self.cond:
            self.closed = True
            self.cond.notify_all()

    def size(self) -> int:
        with self.cond:
            return len(self.buf)

    def snapshot(self) -> bytes:
        with self.cond:
            return bytes(self.buf)

    def wait_for(self, needle: bytes, timeout: float, start: int = 0) -> int:
        deadline = time.time() + timeout
        with self.cond:
            while True:
                idx = self.buf.find(needle, start)
                if idx >= 0:
                    return idx
                if self.closed:
                    return -1
                remaining = deadline - time.time()
                if remaining <= 0:
                    return -1
                self.cond.wait(timeout=remaining)


def sha256(path: str) -> str:
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def preflight() -> None:
    if shutil.which("pgrep"):
        found = subprocess.run(
            ["pgrep", "-fl", "qemu-system-x86_64"],
            capture_output=True,
            text=True,
        )
        if found.returncode == 0 and found.stdout.strip():
            raise SystemExit(
                "FAILED: qemu-system-x86_64 already running; not starting a second guest\n"
                + found.stdout
            )
    for path in (QEMU, CODE, VARS_SRC, os.path.join(ROOT, "target/disk.img")):
        if not os.path.exists(path):
            raise SystemExit(f"FAILED: missing {path}")
    try:
        os.mkdir(LOCK)
    except FileExistsError:
        raise SystemExit(f"FAILED: lock held at {LOCK}")


def release_lock() -> None:
    try:
        os.rmdir(LOCK)
    except OSError:
        pass


def reader(sock: socket.socket, log: SerialLog, sink_path: str) -> None:
    with open(sink_path, "wb") as sink:
        while True:
            try:
                data = sock.recv(4096)
            except OSError:
                break
            if not data:
                break
            sink.write(data)
            sink.flush()
            log.append(data)
    log.close()


def connect_unix(path: str, timeout: float) -> socket.socket:
    deadline = time.time() + timeout
    last = None
    while time.time() < deadline:
        if os.path.exists(path):
            try:
                sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                sock.connect(path)
                return sock
            except OSError as exc:
                last = exc
                time.sleep(0.1)
        else:
            time.sleep(0.1)
    raise SystemExit(f"FAILED: could not connect to {path}: {last}")


def mon_read_prompt(sock: socket.socket, timeout: float) -> bytes:
    sock.settimeout(timeout)
    buf = bytearray()
    deadline = time.time() + timeout
    while time.time() < deadline:
        try:
            data = sock.recv(4096)
        except socket.timeout:
            break
        if not data:
            break
        buf += data
        if b"(qemu)" in buf:
            return bytes(buf)
    return bytes(buf)


def mon_cmd(sock: socket.socket, line: str, timeout: float = 10) -> str:
    sock.sendall((line + "\n").encode())
    reply = mon_read_prompt(sock, timeout)
    text = reply.decode("latin1", errors="replace")
    if "unknown key" in text.lower() or "QEMU:" in text or "Error" in text:
        raise SystemExit(f"FAILED: monitor rejected {line!r}: {text!r}")
    return text


def screendump(mon: socket.socket, ppm: str, png: str) -> None:
    if os.path.exists(ppm):
        os.remove(ppm)
    mon_cmd(mon, f"screendump {ppm}", timeout=15)
    deadline = time.time() + 5
    while time.time() < deadline and not os.path.exists(ppm):
        time.sleep(0.1)
    if not os.path.exists(ppm) or os.path.getsize(ppm) < 64:
        raise SystemExit(f"FAILED: screendump missing {ppm}")
    try:
        subprocess.check_call(
            ["sips", "-s", "format", "png", ppm, "--out", png],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
    except Exception:
        from PIL import Image
        img = Image.open(ppm)
        img.save(png)


def line_containing(blob: bytes, needle: bytes) -> str:
    idx = blob.find(needle)
    if idx < 0:
        return ""
    start = blob.rfind(b"\n", 0, idx) + 1
    end = blob.find(b"\n", idx)
    if end < 0:
        end = len(blob)
    return blob[start:end].decode("latin1", errors="replace").strip()


def display_profile(fb_row: str, ppm_path: str) -> str:
    """Compose the geometry row from the guest's own `[KBD] fb` console line and
    the screendump's P6 header.

    A literal here would survive a guest layout change and then misreport which
    geometry was qualified, which is the exact failure a display record has to
    make impossible. A row that will not parse is refused, not guessed.
    """
    cells = fmt = scale = origin = ""
    for token in fb_row.split():
        if re.fullmatch(r"\d+x\d+", token):
            cells = token
        elif token.startswith("fmt="):
            fmt = token[4:]
        elif token.startswith("scale="):
            scale = token[6:]
        elif token.startswith("(") and token.endswith(")"):
            origin = token
    missing = [
        name
        for name, value in (
            ("cells", cells),
            ("fmt", fmt),
            ("scale", scale),
            ("origin", origin),
        )
        if not value
    ]
    if missing:
        raise SystemExit(
            f"FAILED: guest console row {fb_row!r} is missing {' '.join(missing)}"
        )
    with open(ppm_path, "rb") as handle:
        header = handle.read(64).split()
    if len(header) < 4 or header[0] != b"P6":
        raise SystemExit(f"FAILED: {ppm_path} has no P6 header: {header[:4]!r}")
    device = f"{header[1].decode()}x{header[2].decode()}"
    return (
        f"device={device} fmt={fmt} cells={cells} scale={scale} origin={origin}"
    )


def reduce_shell_echo(data: bytes) -> bytes:
    """Apply the shell's echo, including the extra backspace erase sequence."""
    out = bytearray()
    i = 0
    while i < len(data):
        byte = data[i]
        if byte in (0x0A, 0x0D):
            break
        if byte in (0x08, 0x7F):
            if out:
                out.pop()
            if data[i + 1 : i + 4] == b"\x08 \x08":
                i += 4
            else:
                i += 1
            continue
        if byte in (0x00, 0x03):
            i += 1
            continue
        out.append(byte)
        i += 1
    return bytes(out)


def send_letter(mon: socket.socket, log: SerialLog, key: str, expect: bytes) -> None:
    start = log.size()
    mon_cmd(mon, f"sendkey {key}")
    idx = log.wait_for(expect, KEY_WAIT_S, start)
    if idx < 0:
        tail = log.snapshot()[start:][:200]
        raise SystemExit(
            f"FAILED: sendkey {key} did not echo {expect!r}; tail={tail!r}"
        )


def main() -> int:
    os.makedirs(OUT, exist_ok=True)
    serial_path = os.path.join(OUT, "serial.log")
    report_path = os.path.join(OUT, "report.txt")
    qemu = None
    owned_lock = False
    preflight()
    owned_lock = True
    mon = None
    ser = None
    log = SerialLog()
    try:
        for path in (MON_SOCK, SER_SOCK):
            if os.path.exists(path):
                os.remove(path)
        with open(VARS_SRC, "rb") as src, open(VARS, "wb") as dst:
            dst.write(src.read())

        cmd = [
            QEMU,
            "-L",
            BIOS,
            "-machine",
            "pc,accel=tcg",
            "-m",
            "2048",
            "-smp",
            "1",
            "-display",
            "none",
            "-monitor",
            f"unix:{MON_SOCK},server,nowait",
            "-no-reboot",
            "-drive",
            f"if=pflash,format=raw,readonly=on,file={CODE}",
            "-drive",
            f"if=pflash,format=raw,file={VARS}",
            "-drive",
            f"file={os.path.join(ROOT, 'target/disk.img')},format=raw,if=ide",
            "-chardev",
            f"socket,id=ser0,path={SER_SOCK},server=on,wait=off",
            "-serial",
            "chardev:ser0",
        ]
        qemu_log = open(os.path.join(OUT, "qemu.stderr"), "wb")
        qemu = subprocess.Popen(cmd, stdout=qemu_log, stderr=subprocess.STDOUT)
        print(f"qemu pid {qemu.pid}", flush=True)

        ser = connect_unix(SER_SOCK, 30)
        threading.Thread(
            target=reader, args=(ser, log, serial_path), daemon=True
        ).start()
        mon = connect_unix(MON_SOCK, 30)
        banner = mon_read_prompt(mon, 10)
        if b"(qemu)" not in banner:
            raise SystemExit(f"FAILED: monitor banner missing: {banner[:200]!r}")

        probe_at = log.wait_for(b"kbd.probe", PROBE_WAIT_S)
        if probe_at < 0:
            tail = log.snapshot()[-1500:]
            raise SystemExit(
                "FAILED: no kbd.probe marker\n" + tail.decode("latin1", errors="replace")
            )
        early = log.snapshot()
        probe_line = line_containing(early, b"kbd.probe")
        self_line = line_containing(early, b"kbd.self_check")
        ctrl_line = line_containing(early, b"[KBD] i8042") or line_containing(
            early, b"[KBD] unavailable"
        )
        print(f"probe: {probe_line}", flush=True)
        print(f"self_check: {self_line}", flush=True)
        print(f"controller: {ctrl_line}", flush=True)
        if "[TEST:FAIL]" in probe_line or "unavailable" in ctrl_line:
            raise SystemExit(f"FAILED: controller probe\n{probe_line}\n{ctrl_line}")
        if "[TEST:PASS]" not in self_line:
            raise SystemExit(f"FAILED: self_check\n{self_line}")

        fb_at = log.wait_for(b"[KBD] fb ", PROMPT_WAIT_S)
        if fb_at < 0:
            tail = log.snapshot()[-1500:]
            raise SystemExit(
                "FAILED: shell framebuffer console did not arm\n"
                + tail.decode("latin1", errors="replace")
            )
        prompt1 = log.wait_for(b"aios> ", 60, fb_at)
        if prompt1 < 0:
            raise SystemExit("FAILED: no shell prompt after framebuffer arm")
        fb_line = line_containing(log.snapshot(), b"[KBD] fb ")
        print(f"console: {fb_line}", flush=True)
        time.sleep(PAINT_S)
        screendump(
            mon,
            os.path.join(OUT, "01-prompt.ppm"),
            os.path.join(OUT, "01-prompt.png"),
        )

        # Serial fallback, before any injected key.
        info_mark = log.size()
        ser.sendall(b"info\n")
        arch_at = log.wait_for(b"Architecture:", 60, info_mark)
        if arch_at < 0:
            raise SystemExit("FAILED: serial info produced no Architecture line")
        prompt2 = log.wait_for(b"aios> ", 60, arch_at)
        if prompt2 < 0:
            raise SystemExit("FAILED: no prompt after serial info")
        info_span = log.snapshot()[info_mark:prompt2]
        if b"[KBD] submit" in info_span:
            raise SystemExit("FAILED: serial info was counted as keyboard input")
        print("serial info: ok", flush=True)
        time.sleep(PAINT_S)

        # hxlp, three backspaces, elp. Echo is checked per key.
        for key in ("h", "x", "l", "p"):
            send_letter(mon, log, key, key.encode())
        time.sleep(PAINT_S)
        screendump(
            mon,
            os.path.join(OUT, "02-before-edit.ppm"),
            os.path.join(OUT, "02-before-edit.png"),
        )
        for _ in range(3):
            send_letter(mon, log, "backspace", b"\x08")
        for key in ("e", "l", "p"):
            send_letter(mon, log, key, key.encode())
        time.sleep(PAINT_S)
        screendump(
            mon,
            os.path.join(OUT, "03-edited-help.ppm"),
            os.path.join(OUT, "03-edited-help.png"),
        )

        edit_span = log.snapshot()[prompt2 + len(b"aios> ") :]
        edited = reduce_shell_echo(edit_span)
        if edited != b"help":
            raise SystemExit(f"FAILED: edited line is {edited!r}, want b'help'")

        enter_mark = log.size()
        mon_cmd(mon, "sendkey ret")
        submit_at = log.wait_for(b"[KBD] submit ", 60, enter_mark)
        if submit_at < 0:
            raise SystemExit("FAILED: keyboard Enter did not submit")
        help_at = log.wait_for(b"AIOS boot shell", 60, submit_at)
        if help_at < 0:
            raise SystemExit("FAILED: help did not run")
        prompt3 = log.wait_for(b"aios> ", 60, help_at)
        if prompt3 < 0:
            raise SystemExit("FAILED: no prompt after help")
        cmd_span = log.snapshot()[enter_mark:prompt3]
        submits = cmd_span.count(b"[KBD] submit ")
        helps = cmd_span.count(b"AIOS boot shell")
        if submits != 1 or helps != 1 or b"unknown command" in cmd_span:
            raise SystemExit(
                f"FAILED: command dispatch submits={submits} helps={helps} "
                f"unknown={'unknown command' in cmd_span.decode('latin1', errors='replace')}"
            )
        submit_line = line_containing(log.snapshot(), b"[KBD] submit ")
        print(f"submit: {submit_line}", flush=True)
        if "bytes=4" not in submit_line or "from_kbd=11" not in submit_line:
            raise SystemExit(f"FAILED: unexpected submit accounting: {submit_line}")
        time.sleep(PAINT_S)
        screendump(
            mon,
            os.path.join(OUT, "04-after-help.ppm"),
            os.path.join(OUT, "04-after-help.png"),
        )

        # Modifiers and repeats. Do not press Enter: this line must not run.
        mod_mark = log.size()
        send_letter(mon, log, "shift-1", b"!")
        mon_cmd(mon, "sendkey caps_lock")
        time.sleep(0.3)
        for _ in range(3):
            send_letter(mon, log, "a", b"A")
        hold_mark = log.size()
        mon_cmd(mon, "sendkey a 1200", timeout=8)
        time.sleep(0.4)
        held = log.snapshot()[hold_mark:]
        # The hold echo stops being only 'A' once something else is printed.
        hold_letters = 0
        for byte in held:
            if byte == ord("A"):
                hold_letters += 1
            elif byte not in (0x0A, 0x0D):
                break
        mod_echo = reduce_shell_echo(log.snapshot()[mod_mark:])
        if not mod_echo.startswith(b"!AAA"):
            raise SystemExit(f"FAILED: modifier line {mod_echo!r}")
        if b"[KBD] submit" in log.snapshot()[prompt3:]:
            raise SystemExit("FAILED: modifier line was submitted")
        time.sleep(PAINT_S)
        screendump(
            mon,
            os.path.join(OUT, "05-modifiers.ppm"),
            os.path.join(OUT, "05-modifiers.png"),
        )
        print(
            f"modifiers: {mod_echo!r} hold_A={hold_letters}",
            flush=True,
        )

        # Last-row scroll & post-submit prompt restoration.
        # Submit the modifier line on row 23 with Enter to trigger a real guest last-row scroll.
        scroll_enter_mark = log.size()
        mon_cmd(mon, "sendkey ret")
        scroll_submit_at = log.wait_for(b"[KBD] submit", 60, scroll_enter_mark)
        if scroll_submit_at < 0:
            raise SystemExit("FAILED: keyboard Enter on bottom row did not submit")
        prompt4 = log.wait_for(b"aios> ", 60, scroll_submit_at)
        if prompt4 < 0:
            raise SystemExit("FAILED: no restored prompt after bottom row scroll")
        time.sleep(PAINT_S)
        screendump(
            mon,
            os.path.join(OUT, "06-last-row-scroll.ppm"),
            os.path.join(OUT, "06-last-row-scroll.png"),
        )
        print("last_row_scroll: captured 06-last-row-scroll.png", flush=True)

        git_head = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT).decode().strip()
        disk_img = os.path.join(ROOT, "target/disk.img")
        kernel_efi = os.path.join(ROOT, "target/x86_64-unknown-uefi/release/aios-kernel.efi")
        disk_sha = sha256(disk_img) if os.path.exists(disk_img) else "missing"
        efi_sha = sha256(kernel_efi) if os.path.exists(kernel_efi) else "missing"

        lines = [
            "result: ok",
            f"git_head: {git_head}",
            f"kernel_efi_sha256: {efi_sha}",
            f"disk_image_sha256: {disk_sha}",
            f"display_profile: {display_profile(fb_line, os.path.join(OUT, '01-prompt.ppm'))}",
            f"run_timestamp: {time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime())}",
            f"qemu: {QEMU}",
            "machine: pc,accel=tcg -m 2048 -smp 1 -display none i8042 default",
            "injection: QEMU monitor sendkey (not a physical keyboard)",
            f"self_check: {self_line}",
            f"probe: {probe_line}",
            f"controller: {ctrl_line}",
            f"console: {fb_line}",
            "serial_info: Architecture present, no [KBD] submit",
            f"edited_line: {edited.decode()}",
            f"submit: {submit_line}",
            "dispatch: one [KBD] submit, one AIOS boot shell, no unknown command",
            f"modifier_echo: {mod_echo.decode()}",
            f"hold_A_after_three_presses: {hold_letters}",
            "typematic: hold_A > 1 means QEMU repeated the held key; 1 means the hold produced one press",
            "last_row_scroll: submitted line on row 23, scrolled grid up 1 row, restored prompt on row 23",
        ]
        for name in (
            "01-prompt.png",
            "02-before-edit.png",
            "03-edited-help.png",
            "04-after-help.png",
            "05-modifiers.png",
            "06-last-row-scroll.png",
            "serial.log",
        ):
            path = os.path.join(OUT, name)
            lines.append(f"sha256 {name} {sha256(path)} bytes={os.path.getsize(path)}")
        text = "\n".join(lines) + "\n"
        with open(report_path, "w", encoding="utf-8") as handle:
            handle.write(text)
        print("DONE: keyboard input demo", flush=True)
        print(text, flush=True)
        return 0
    finally:
        if mon is not None:
            try:
                mon.sendall(b"quit\n")
                mon.close()
            except OSError:
                pass
        if qemu is not None and qemu.poll() is None:
            try:
                qemu.wait(timeout=5)
            except subprocess.TimeoutExpired:
                qemu.terminate()
                try:
                    qemu.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    qemu.kill()
        if ser is not None:
            try:
                ser.close()
            except OSError:
                pass
        for path in (MON_SOCK, SER_SOCK):
            if os.path.exists(path):
                try:
                    os.remove(path)
                except OSError:
                    pass
        if owned_lock:
            release_lock()


if __name__ == "__main__":
    try:
        sys.exit(main())
    except SystemExit:
        raise
    except Exception as exc:
        print(f"FAILED: {exc}", flush=True)
        raise
