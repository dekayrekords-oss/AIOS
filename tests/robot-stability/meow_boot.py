"""One isolated TCG boot of the production EFI, with no fw_cfg override."""
import base64
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import socket
import struct
import subprocess
import tempfile
import time
import zlib


def require(check, problem):
    if not check:
        raise RuntimeError(problem)


def png_log(name, rgb):
    def chunk(tag, data):
        crc = struct.pack(">I", zlib.crc32(tag + data))
        return struct.pack(">I", len(data)) + tag + data + crc

    header = struct.pack(">IIBBBBB", 1280, 800, 8, 2, 0, 0, 0)
    rows = b"".join(b"\0" + rgb[i:i+3840] for i in range(0, len(rgb), 3840))
    png = (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header)
           + chunk(b"IDAT", zlib.compress(rows, 9)) + chunk(b"IEND", b""))
    packed = base64.b64encode(zlib.compress(png, 9)).decode("ascii")
    require(len(packed) <= 900000, "unexpectedly large capture")
    print("MEOW_FRAME_BEGIN", name, hashlib.sha256(png).hexdigest(), len(png))
    for i in range(0, len(packed), 3072):
        print("MEOW_FRAME_DATA", name, i, packed[i:i+3072])
    print("MEOW_FRAME_END", name)


class Guest:
    def __init__(self, root):
        self.root = root
        self.log = root / "serial.log"
        self.deadline = time.monotonic() + 210
        self.index = 0
        self.conn = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.conn.settimeout(8)
        self.stream = None

    def command(self):
        return [
            "/usr/bin/qemu-system-x86_64", "-no-user-config", "-machine", "pc",
            "-accel", "tcg,thread=multi", "-smp", "4", "-m", "1024",
            "-display", "none", "-vga", "std", "-serial", "file:serial.log",
            "-monitor", "none", "-qmp", "unix:control,server=on,wait=off",
            "-no-reboot", "-no-shutdown", "-nic", "none",
            "-sandbox", "on,obsolete=deny,elevateprivileges=deny,spawn=deny,resourcecontrol=deny",
            "-drive", "if=pflash,format=raw,readonly=on,file=code.fd",
            "-drive", "if=pflash,format=raw,file=vars.fd",
            "-drive", "if=ide,format=raw,snapshot=on,file=boot.img",
        ]

    def start(self):
        args = self.command()
        print("MEOW_TCG", *args)
        self.process = subprocess.Popen(args, cwd=self.root, stdin=subprocess.DEVNULL,
                                        env={"PATH": "/usr/bin:/bin", "HOME": str(self.root)})
        for _ in range(200):
            self.running()
            try:
                self.conn.connect(str(self.root / "control"))
                break
            except (ConnectionRefusedError, FileNotFoundError):
                time.sleep(0.05)
        else:
            raise TimeoutError("no QMP socket")
        self.stream = self.conn.makefile("rb")
        require("QMP" in self.receive(), "missing QMP greeting")
        self.qmp("qmp_capabilities")

    def running(self):
        require(self.process.poll() is None, "QEMU stopped")
        require(time.monotonic() < self.deadline, "guest time budget exceeded")

    def receive(self):
        raw = self.stream.readline(65537)
        require(0 < len(raw) <= 65536, "invalid QMP reply")
        return json.loads(raw)

    def qmp(self, name, **args):
        self.index += 1
        cmd = {"execute": name, "arguments": args, "id": self.index}
        self.conn.sendall(json.dumps(cmd).encode() + b"\r\n")
        for _ in range(64):
            obj = self.receive()
            if "event" in obj:
                continue
            require(obj.get("id") == self.index and "return" in obj, str(obj)[:200])
            return obj["return"]
        raise RuntimeError("too many QMP events")

    def serial(self):
        if not self.log.exists():
            return b""
        require(self.log.stat().st_size <= 2000000, "serial overflow")
        return self.log.read_bytes().replace(b"\r", b"")

    def wait_for(self, pattern, start=0, seconds=12):
        until = time.monotonic() + seconds
        while time.monotonic() < until:
            self.running()
            log = self.serial()
            require(b"panicked at" not in log and b"[PANIC]" not in log, "kernel panic")
            m = re.search(pattern, log[start:])
            if m:
                print("MEOW_SERIAL", m[0].decode("ascii", "replace")[:190])
                return start + m.end()
            require(b"[MEOW] END" not in log[start:], "workspace stopped unexpectedly")
            time.sleep(0.08)
        raise TimeoutError("missing serial marker " + repr(pattern))

    def keys(self, *codes, prompt=False):
        start = len(self.serial())
        self.qmp("send-key", keys=[dict(type="qcode", data=k) for k in codes],
                 **{"hold-time": 65})
        if prompt:
            pos = self.wait_for(rb"\[MEOW\] PROMPT \d+", start)
            self.wait_for(rb"\[MEOW\] QUIET \d+", pos)
        else:
            self.wait_for(rb"\[MEOW\] FRAME \d+", start)
        time.sleep(0.16)

    def screen(self):
        self.running()
        name = "shot-%d.ppm" % self.index
        self.qmp("screendump", filename=name)
        ppm = (self.root / name).read_bytes()
        header = re.match(rb"P6\s+1280\s+800\s+255\n", ppm)
        require(header and len(ppm) - header.end() == 1280 * 800 * 3,
                "unexpected GOP display " + repr(ppm[:22]))
        return ppm[header.end():]

    def compare(self, name, refs):
        expected = (refs / (name + ".rgb")).read_bytes()
        require(len(expected) == 1280 * 800 * 3, "invalid reference length")
        for _ in range(10):
            rgb = self.screen()
            if rgb == expected:
                print("MEOW_PIXELS", name, "matched=1024000", hashlib.sha256(rgb).hexdigest())
                if name in ("boot", "notes", "prompt"):
                    png_log(name, rgb)
                return rgb
            time.sleep(0.2)
        diffs = sum(a != b for a, b in zip(rgb, expected))
        png_log("mismatch", rgb)
        raise RuntimeError(f"{name}: {diffs} channel differences")

    def mouse_settings(self, before):
        def event(kind, **data):
            return {"type": kind, "data": data}

        # Driver starts at (0, 0). Bounded PS/2 movements land on Settings.
        for i in range(8):
            delta = [event("rel", axis="x", value=115)]
            if i == 0:
                delta.append(event("rel", axis="y", value=31))
            start = len(self.serial())
            self.qmp("input-send-event", events=delta)
            self.wait_for(rb"\[MEOW\] FRAME \d+", start)
        for down in (True, False):
            start = len(self.serial())
            self.qmp("input-send-event", events=[event("btn", button="left", down=down)])
            self.wait_for(rb"\[MEOW\] FRAME \d+", start)
            time.sleep(0.15)
        rgb = self.screen()
        def tile(data, i):
            x = (9 * 1280 + 230 + i * 178) * 3
            return data[x:x+3]
        require(tile(rgb, 4) == tile(before, 0) != tile(before, 4)
                and tile(rgb, 0) != tile(before, 0), "Settings did not take focus")
        start = 1280 * 100 * 3
        require(sum(a != b for a, b in zip(rgb[start:], before[start:])) > 10000,
                "client area did not change")
        print("MEOW_POINTER Settings acquired focus and repainted")
        png_log("settings", rgb)

    def exercise(self, refs):
        self.wait_for(rb"\[MEOW\] READY", seconds=105)
        first = self.serial()
        require(b"[DESKTOP:READY]" not in first and b"[MEOW] END" not in first,
                "unexpected boot path")
        self.compare("boot", refs)
        self.keys("alt", "2")
        self.compare("editor", refs)
        for key in "meow":
            self.keys(key)
        self.compare("notes", refs)
        self.keys("alt", "1")
        self.compare("back", refs)
        self.keys("ctrl", "q", prompt=True)
        self.compare("prompt", refs)
        self.keys("esc")
        before = self.compare("cancel", refs)
        self.mouse_settings(before)
        self.keys("ctrl", "q", prompt=True)
        start = len(self.serial())
        self.qmp("send-key", keys=[dict(type="qcode", data=x) for x in ("ctrl", "ret")],
                 **{"hold-time": 65})
        end = self.wait_for(rb"\[MEOW\] END [^\n]+\n", start)
        line = self.serial()[start:end].split(b"[MEOW] END")[-1]
        require(b"Ok(())" in line and b"cleared=true" in line, "unclean leave")
        self.wait_for(rb"\[DESKTOP:READY\]", end, seconds=30)

    def finish(self):
        try:
            if hasattr(self, "process"):
                if self.process.poll() is None:
                    try:
                        self.qmp("quit")
                    except (OSError, RuntimeError, AttributeError, ValueError):
                        pass
                try:
                    code = self.process.wait(timeout=8)
                except subprocess.TimeoutExpired:
                    self.process.terminate()
                    try:
                        self.process.wait(timeout=4)
                    except subprocess.TimeoutExpired:
                        self.process.kill()
                        self.process.wait()
                    raise
                print("MEOW_QEMU_REAPED", code)
                require(code == 0, "QEMU exited with error")
        finally:
            if self.stream:
                self.stream.close()
            self.conn.close()


def main():
    require(os.getenv("GITHUB_ACTIONS") == "true" and os.getenv("RUNNER_OS") == "Linux"
            and os.getenv("GITHUB_REPOSITORY") == "dekayrekords-oss/AIOS"
            and os.getenv("MEOW_RUNNER_KIND") == "github-hosted", "public runner only")
    os.umask(0o077)
    temp = Path(os.environ["RUNNER_TEMP"])
    root = Path(tempfile.mkdtemp(dir=temp, prefix="meow-"))
    fw = Path("/usr/share/OVMF")
    shutil.copyfile(fw / "OVMF_CODE_4M.fd", root / "code.fd")
    shutil.copyfile(fw / "OVMF_VARS_4M.fd", root / "vars.fd")
    shutil.copyfile(temp / "boot.img", root / "boot.img")
    def fixed_hashes():
        return [hashlib.sha256((root / n).read_bytes()).hexdigest() for n in ("code.fd", "boot.img")]
    before = fixed_hashes()
    print("MEOW_MEDIA", *before)
    guest = Guest(root)
    try:
        guest.start()
        guest.exercise(temp / "reference")
    except Exception:
        print("MEOW_SERIAL_TAIL", repr(guest.serial()[-1300:]))
        raise
    finally:
        guest.finish()
    require(before == fixed_hashes(), "immutable firmware or boot image changed")
    print("MEOW_BOOT_VERIFIED default UEFI / Files / Notes / Settings / confirmed exit")


if __name__ == "__main__":
    main()
