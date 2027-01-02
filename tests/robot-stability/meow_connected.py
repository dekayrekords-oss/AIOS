"""Exercise production MEOW project saves and the real local assistant on public TCG CI."""
import hashlib
import os
from pathlib import Path
import re
import runpy
import shutil
import subprocess
import sys
import tempfile
import time

boot = runpy.run_path(str(Path(__file__).with_name("meow_boot.py")))
Guest, require, png_log = (boot[k] for k in ("Guest", "require", "png_log"))
LABEL = "9acb6934d7fb42fab211c4793d05ed07"
OTHER = "42cb6934d7fb42fab211c4793d05ed07"
MESSAGE = "quartztrail"
NAME = "field"
W, H = 1280, 800
INK = bytes.fromhex("1c1f26")
SOFT = bytes.fromhex("514d46")
MINT = bytes.fromhex("245d44")
FONT = Path("desktop/text/src/font.rs").read_text().split("pub const GLYPH_ART:", 1)[1].split("];\n", 1)[0]
ROWS = re.findall(r'"([.#]{5})"', FONT)
require(len(ROWS) == 95 * 8, "unexpected font geometry")


def digest(path):
    with path.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def visible(rgb, text, color=INK, box=(0, 0, W, H), scale=1):
    # Compare ink and paper in each glyph against the published ASCII bitmap.
    # No expected answer is ever passed to the model or guest.
    x0, y0, x1, y1 = box
    width = (len(text) * 8 - 3) * scale
    masks = []
    for row in range(8):
        pattern = "...".join(ROWS[(ord(c) - 32) * 8 + row] for c in text)
        masks.append(bytes(int(c == "#") for c in pattern for _ in range(scale)))
    left = next(i for i, mask in enumerate(masks) if any(mask))
    offset = masks[left].index(1)
    pos = 3 * (y0 * W + x0)
    while True:
        hit = rgb.find(color, pos, y1 * W * 3)
        if hit < 0:
            return False
        pos = hit + 1
        if hit % 3:
            continue
        y, x = divmod(hit // 3, W)
        x -= offset
        y -= left * scale
        if not (x0 <= x <= x1 - width and y0 <= y <= y1 - scale * 8):
            continue
        for r in range(8 * scale):
            i = 3 * ((y + r) * W + x)
            match = masks[r // scale]
            if any((rgb[i+col*3:i+col*3+3] == color) != bool(bit) for col, bit in enumerate(match)):
                break
        else:
            return True


class Connected(Guest):
    def __init__(self, root, phase, temp, tools):
        super().__init__(root)
        self.phase, self.temp, self.tools = phase, temp, tools
        self.model = None
        self.log_model = self.root / "companion.log"
        self.deadline = time.monotonic() + 300

    def command(self):
        tag = OTHER if self.phase == "wrong" else LABEL
        args = super().command() + [
            "-drive", "if=none,id=project,format=raw,file=../project.raw,cache=writeback",
            "-device", "virtio-blk-pci,disable-legacy=on,addr=0x5,drive=project",
            "-fw_cfg", "name=opt/meow.workspace,string=project-v1-" + tag,
        ]
        if self.phase == "assistant":
            args += ["-S", "-chardev", "socket,id=chat,path=chat.sock,server=on,wait=off",
                     "-serial", "chardev:chat", "-fw_cfg", "name=opt/aios.assistant,string=local-v1"]
        return args

    def launch_model(self):
        with self.log_model.open("xb") as log:
            self.model = subprocess.Popen(
                [self.tools / "meow_companion", self.temp / "model.gguf", "chat.sock"],
                cwd=self.root, stdin=subprocess.DEVNULL, stdout=log, stderr=log,
                env={"PATH": "/usr/bin:/bin", "HOME": str(self.root)})
        for _ in range(300):
            self.running()
            require(self.model.poll() is None, "companion failed to load")
            if b"MEOW_MODEL_READY arch=qwen2 layers=24" in self.log_model.read_bytes():
                self.qmp("cont")
                return
            time.sleep(0.1)
        raise TimeoutError("model failed to start")

    def stop_model(self):
        if self.model is None:
            return
        if self.model.poll() is None:
            self.model.terminate()
            try:
                self.model.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.model.kill()
                self.model.wait()
                raise
        print("MEOW_COMPANION_REAPED", self.model.returncode)
        self.model = None

    def type_text(self, text, modal=False):
        for c in text:
            self.keys("spc" if c == " " else c, prompt=modal)

    def recover(self):
        self.keys("ret", prompt=True)
        self.keys("ctrl", "ret")
        self.keys("end")  # Move the one-pixel caret away from the first glyph.
        screen = self.screen()
        if self.phase == "reopen":
            png_log("reopened", screen)
        require(visible(screen, MESSAGE, box=(0, 120, W, 720)), "missing recovered text in Notes")
        require(visible(screen, NAME + ".txt"), "missing saved filename")
        print("MEOW_COLD_OPEN verified name and contents rendered in Notes")

    def leave(self):
        self.keys("ctrl", "q", prompt=True)
        start = len(self.serial())
        self.qmp("send-key", keys=[dict(type="qcode", data=s) for s in ("ctrl", "ret")],
                 **{"hold-time": 65})
        self.wait_for(rb"\[MEOW\] END outcome=Ok\(\(\)\) cleared=true.*\n\[MEOW\] PROJECT PARK", start)
        require(b"[DESKTOP:READY]" not in self.serial(), "mounted return to shell")

    def save(self):
        self.keys("alt", "2")
        self.type_text(MESSAGE)
        self.keys("ctrl", "s", prompt=True)
        self.type_text(NAME, modal=True)
        self.keys("ctrl", "ret")
        screen = self.screen()
        png_log("saved", screen)
        require(visible(screen, "Saved to the project volume and verified.", MINT),
                "missing durable save acknowledgment")
        require(visible(screen, MESSAGE), "missing typed text")
        require(b"[MEOW AI]" not in self.serial(), "unexpected model traffic")
        print("MEOW_PROJECT_SAVED stopping QEMU with Notes still open")

    def ask(self, question, wanted, frame):
        self.type_text(question)
        start = len(self.serial())
        self.keys("ret")
        self.wait_for(rb"\[MEOW AI\] SEND id=\d+ seq=\d+ bytes=\d+", start)
        pos = self.wait_for(rb"\[MEOW AI\] REPLY id=\d+ bytes=\d+ crc=[0-9a-f]{8}", start, 90)
        self.wait_for(rb"\[MEOW\] FRAME \d+", pos)
        log = self.serial()[start:]
        sends = re.findall(rb"\[MEOW AI\] SEND id=(\d+) seq=(\d+) bytes=(\d+)", log)
        replies = re.findall(rb"\[MEOW AI\] REPLY id=(\d+) bytes=(\d+) crc=(\w+)", log)
        require(len(sends) == len(replies) == 1, "not a single request/reply")
        req, seq, size = sends[0]
        reply, length, crc = replies[0]
        require(req == reply and int(size) == len(question), "mismatched request")
        require(self.model.poll() is None, "worker stopped")
        host = self.log_model.read_bytes()
        pattern = (rb"MEOW_FORWARD seq=" + seq + rb" input_tokens=[1-9]\d* generated_tokens=[1-9]\d* ms=\d+ bytes="
                   + length + rb" crc=" + crc + rb"\n")
        require(re.search(pattern, host), "no matching real model forward record")
        require(b"MEOW_DELIVERY seq=" + seq + b" accepted=true" in host, "reply not acknowledged")
        screen = self.screen()
        png_log(frame, screen)
        require(visible(screen, question, box=(288, 222, 968, 287)), "question not visible in panel")
        require(any(visible(screen, name, box=(288, 336, 966, 552))
                    for name in (wanted, wanted.lower(), wanted.upper())), "model answer not on display")
        print("MEOW_AI_VERIFIED", frame, "visible_answer=" + wanted, "seq=" + seq.decode(),
              "bytes=" + length.decode(), "crc=" + crc.decode())

    def chat(self):
        self.wait_for(rb"\[MEOW AI\] ONLINE", seconds=15)
        self.keys("alt", "a")
        require(visible(self.screen(), "Local AI is off for this session", scale=2), "consent not off")
        self.keys("esc")
        self.keys("alt", "5")
        self.keys("ret", prompt=True)
        png_log("consent", self.screen())
        require(b"[MEOW AI] SEND" not in self.serial(), "prompt sent before consent")
        self.keys("ctrl", "ret")
        self.keys("alt", "a")
        self.ask("what is the capital of france", "Paris", "answer")
        self.ask("what is the capital of japan", "Tokyo", "followup")
        start = len(self.serial())
        self.stop_model()
        end = self.wait_for(rb"\[MEOW AI\] OFFLINE", start)
        self.wait_for(rb"\[MEOW\] FRAME \d+", end)
        screen = self.screen()
        png_log("disconnected", screen)
        require(visible(screen, "Local AI worker unavailable", scale=2), "lost worker not shown")
        self.qmp("send-key", keys=[dict(type="qcode", data="ret")], **{"hold-time": 65})
        time.sleep(0.35)
        self.keys("esc")
        self.keys("alt", "2")
        require(visible(self.screen(), MESSAGE), "Notes not preserved across inference")
        require(self.serial().count(b"[MEOW AI] SEND") == 2, "extra transmission or stale grant")
        require(self.log_model.read_bytes().count(b"MEOW_FORWARD ") == 2, "unexpected inference")
        print("MEOW_DISCONNECT revoked=true Notes=preserved")

    def exercise(self):
        if self.phase == "assistant":
            self.launch_model()
        if self.phase == "wrong":
            self.wait_for(rb"\[MEOW\] PROJECT REFUSED Volume\(Identity\)", seconds=110)
            require(b"[MEOW] READY" not in self.serial(), "wrong volume opened")
            require(b"[DESKTOP:READY]" not in self.serial(), "storage fallback")
            return
        self.wait_for(rb"\[MEOW\] READY", seconds=110)
        log = self.serial()
        hit = re.search(rb"\[MEOW\] PROJECT MOUNTED version=(\d+)", log)
        require(hit and (int(hit[1]) == 1 if self.phase == "save" else int(hit[1]) > 1),
                "wrong persistent generation")
        require(b"[DESKTOP:READY]" not in log and b"[MEOW] END" not in log, "desktop bypass")
        if self.phase == "save":
            self.save()
        else:
            self.recover()
            if self.phase == "assistant":
                self.chat()
            self.leave()


def run(temp, base, tools, phase):
    root = Path(tempfile.mkdtemp(dir=base, prefix=phase + "-"))
    fw = Path("/usr/share/OVMF")
    for path, name in [(fw / "OVMF_CODE_4M.fd", "code.fd"), (fw / "OVMF_VARS_4M.fd", "vars.fd"),
                       (temp / "boot.img", "boot.img")]:
        shutil.copyfile(path, root / name)
    fixed = [root / "code.fd", root / "boot.img"]
    before = list(map(digest, fixed))
    print("MEOW_BOOT_PHASE", phase, *before)
    g = Connected(root, phase, temp, tools)
    try:
        g.start()
        g.exercise()
    except Exception:
        print("MEOW_SERIAL_TAIL", repr(g.serial()[-1700:]))
        try:
            if phase != "wrong" and g.stream:
                png_log("failure", g.screen())
        except (OSError, RuntimeError, ValueError):
            pass
        raise
    finally:
        try:
            g.finish()
        finally:
            g.stop_model()
            if g.log_model.is_file():
                print(g.log_model.read_text()[-1600:])
    require(before == list(map(digest, fixed)), "changed boot media")
    require(b"[PANIC]" not in g.serial() and b"panicked at" not in g.serial(), "kernel panic")


def main():
    require(os.getenv("GITHUB_ACTIONS") == "true" and os.getenv("RUNNER_OS") == "Linux"
            and os.getenv("GITHUB_REPOSITORY") == "dekayrekords-oss/AIOS"
            and os.getenv("MEOW_RUNNER_KIND") == "github-hosted", "public runner only")
    os.umask(0o077)
    temp = Path(os.environ["RUNNER_TEMP"])
    tools = Path(os.environ["CARGO_TARGET_DIR"]) / "release/examples"
    base = temp / "project-check"
    volume = base / "project.raw"

    def check(*cmd, expected=True):
        args = [tools / "meow_volume", cmd[0], volume, LABEL, *cmd[1:]]
        result = subprocess.run(args, input=MESSAGE.encode(), capture_output=True, timeout=8)
        require((result.returncode == 0) if expected else (result.returncode == 1),
                "volume result " + repr(result.stderr[:400]))
        print(result.stdout.decode().strip() if expected else "MEOW_CREATE_REFUSED")
        if expected and cmd[0] == "verify":
            require(b"draft=false" in result.stdout and b"exact=true" in result.stdout,
                    "named readback failed or draft still present")

    if sys.argv[1:] == ["project"]:
        base.mkdir(mode=0o700)
        check("init")
        before = digest(volume)
        check("init", expected=False)
        require(digest(volume) == before, "re-provision modified volume")
        run(temp, base, tools, "save")
        saved = digest(volume)
        require(before != saved, "project volume unchanged after save")
        check("verify", NAME + ".txt")
        run(temp, base, tools, "wrong")
        require(digest(volume) == saved, "wrong identity wrote to disk")
        print("MEOW_PROJECT_REFUSED wrong-label no-write")
        run(temp, base, tools, "reopen")
        check("verify", NAME + ".txt")
        require(digest(volume) == saved, "read or exit unexpectedly changed project")
        print("MEOW_PROJECT_VERIFIED before=" + before, "after=" + saved)
    elif sys.argv[1:] == ["assistant"]:
        check("verify", NAME + ".txt")
        saved = digest(volume)
        run(temp, base, tools, "assistant")
        check("verify", NAME + ".txt")
        require(digest(volume) == saved, "assistant changed project media")
        print("MEOW_SERVICES_VERIFIED two real model replies and unchanged disk=" + saved)
    else:
        raise ValueError("expected project or assistant")


if __name__ == "__main__":
    main()
