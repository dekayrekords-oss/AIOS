"""Synthetic serial and independent RGB painting. No VM or compiler required."""
import importlib.util
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
SPEC = importlib.util.spec_from_file_location("desktop_smoke", HERE / "desktop_smoke.py")
smoke = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(smoke)
SCRIPT = HERE / "desktop-smoke.sh"
SHOT = HERE / "desktop-shot.sh"
PRELUDE = (b"[BOOTMODE] desktop\r\n"
           b"[BOOTMODE] desktop boot: the self-test battery is skipped\r\n")
MODE = b"[BOOTMODE] selftest\n"
SUITE = (b"[TEST:PASS] smp\n[TEST:PASS] mouse.aux_probe\n[TEST:SKIP] long reason=cores\n"
         b"[TEST:SUITE_COMPLETE] passed=2 failed=0 skipped=1\n")
NEGATIVE = MODE + SUITE + b"aios> "
BANNER = b"[DESKTOP] boot screen=800x600 cell=8 heap free=8388032 need=393216 peak_used=9360\n"
SERIAL = (PRELUDE + BANNER + b"[DESKTOP:READY]\r\naios> help\r\r\n"
          b"[KBD] submit bytes=4 from_kbd=5\r\n" + b"\r\n".join(smoke.help_lines()) + b"\r\naios> ")


def paint_fixture(base, width=800, height=600, cell=8, zoom=2):
    rgb = bytearray(width * height * 3)

    def rect(x, y, w, h, colour):
        for j in range(y, y + h):
            start = (j * width + x) * 3
            rgb[start:start + 3*w] = colour * w

    def paint(text, x, y, scale, colour):
        for i, ch in enumerate(text):
            for dy, row in enumerate(smoke.font()[ch]):
                for dx, bit in enumerate(row):
                    if bit == "#":
                        rect(x + (i*8+dx)*scale, y + dy*scale, scale, scale, colour)

    def save(suffix):
        Path(base+suffix).write_bytes(f"P6\n{width} {height}\n255\n".encode() + rgb)

    rect(0, 0, width, 28, b"\x0a\x0c\x12")
    if width >= 964:
        paint("AIOS", 40, 6, 2, smoke.BAR_INK)
    else:
        paint("AIOS", 26, 10, 1, smoke.BAR_INK)
    paint("AIOS desktop terminal", 17, 65, cell//8, bytes((255,255,85)))
    paint("aios> ", 17, 65+cell, cell//8, smoke.GREEN)
    rect(17+6*cell, 63+2*cell, cell, 2, smoke.CURSOR)
    save(".before.ppm")
    rect(17+6*cell, 63+2*cell, cell, 2, bytes(3))
    paint("help", 17+6*cell, 65+cell, cell//8, smoke.GREY)
    rect(17+10*cell, 63+2*cell, cell, 2, smoke.CURSOR)
    save(".typed.ppm")
    rect(17, 65, 60*cell, 20*cell, bytes(3))
    paint("  reboot     warm reset via UEFI ResetSystem", 17, 65+17*cell, cell//8, smoke.WHITE)
    paint("  shutdown   cold reset (ACPI S5 later)", 17, 65+18*cell, cell//8, smoke.WHITE)
    paint("aios> ", 17, 65+19*cell, cell//8, smoke.GREEN)
    rect(17+6*cell, 63+20*cell, cell, 2, smoke.CURSOR)
    save(".after.ppm")
    save(".ppm")
    rect(12, 40, 228*zoom, 68*zoom, b"\x0a\x0c\x12")
    for i, text in enumerate(("Terminal", "Assistant", "Files", "Monitor")):
        paint(text, 12+26*zoom, 40+(12+12*i)*zoom, zoom, smoke.BAR_INK)
    save(".menu.ppm")
    Path(base+".serial.log").write_bytes(SERIAL.replace(b"800x600 cell=8",
                                         f"{width}x{height} cell={cell}".encode()))


class Smoke(unittest.TestCase):
    def setUp(self):
        run = tempfile.TemporaryDirectory()
        self.addCleanup(run.cleanup)
        self.base = str(Path(run.name) / "fixture")
        self.out = self.base+".png"

    def cli(self, *args, rc=0, path=SCRIPT, out=None):
        # An accidentally unguarded path cannot reach a compiler or a guest.
        result = subprocess.run(["bash", str(path), "--out", out or self.out, *args],
                                capture_output=True, text=True, timeout=15, env={"PATH": "/usr/bin:/bin"})
        self.assertEqual(result.returncode, rc, (result.stdout, result.stderr))
        return result.stdout

    def frames(self):
        return [smoke.Frame(Path(self.base + s + ".ppm"))
                for s in (".before", ".typed", ".after", ".menu", "")]

    def test_limits_and_profiles(self):
        for w, h, expected in ((514,404,8),(993,564,8),(994,563,8),(994,564,16),
                               (1023,800,16),(1024,800,8),(1280,800,8)):
            self.assertEqual(smoke.layout(w, h, True), expected)
        for w, h in ((513,404),(514,403)):
            with self.assertRaises(smoke.CheckFailed):
                smoke.layout(w, h, False)
        for w, h, cell, flags in ((514,404,8,()), (963,564,8,()), (964,564,8,()),
                                  (994,564,16,()), (1023,800,16,("--local-assistant",)),
                                  (1024,800,8,("--local-assistant",)),
                                  (1280,800,8,("--local-assistant",)), (1280,800,16,())):
            paint_fixture(self.base, w, h, cell)
            self.assertIn("RESULT=PASS", self.cli("--check-frames", *flags))
            if w >= 1024:
                self.cli("--check-frames", *(("--local-assistant",) if not flags else ()), rc=1)

    def test_serial_order_attribution_and_focus(self):
        self.assertEqual(smoke.submission(SERIAL, "help", 800, 600, 8, "desktop"), smoke.LAST)
        self.assertEqual(smoke.submission(SERIAL.replace(PRELUDE, MODE+SUITE), "help",
                                          800,600,8,"gui"), smoke.LAST)
        for needle, other in ((b"from_kbd=5", b"from_kbd=4"), (b"bytes=4", b"bytes=5"),
                              (b"aios> help", b"aios> test"), (b"AIOS boot shell", b"reply"),
                              (b"[DESKTOP:READY]", b"[DESKTOP:READY]\naios> help"),
                              (b"aios> help", b"[DESKTOP] launcher: assistant opened\naios> help"),
                              (b"aios> help", b"[KBD] focus lost\naios> help"),
                              (b"AIOS boot shell", b"[KBD] focus lost\nAIOS boot shell"),
                              (b"[KBD] submit", b"[KBD] submit bytes=4 from_kbd=5\n[KBD] submit"),
                              (b"[KBD] submit", b"[KBD] submit\naios> \n[KBD] submit"),
                              (b"cell=8", b"cell=16"), (b"cell=8", b"cell=08"),
                              (BANNER, b""), (BANNER, BANNER*2), (BANNER, BANNER+b"[PANIC]\n"),
                              (b"[DESKTOP:READY]", b"[DESKTOP:READY]\n[DESKTOP:READY]"),
                              (b"[DESKTOP:READY]", b"stale [DESKTOP:READY]"),
                              (b"  shutdown", b"  reboot"), (PRELUDE, b"")):
            with self.subTest(other=other), self.assertRaises(smoke.CheckFailed):
                smoke.submission(SERIAL.replace(needle, other), "help", 800,600,8,"desktop")
        for s in (SERIAL[:-6], SERIAL+b"help", SERIAL+SERIAL, BANNER+SERIAL):
            with self.assertRaises(smoke.CheckFailed):
                smoke.submission(s, "help", 800,600,8,"desktop")

    def test_each_capture_and_serial_required(self):
        paint_fixture(self.base)
        for suffix in (".before.ppm",".typed.ppm",".after.ppm",".menu.ppm",".ppm",".serial.log"):
            f = Path(self.base+suffix)
            old = f.rename(f.with_suffix(".saved"))
            self.cli("--check-frames", rc=2)
            f.symlink_to(old)
            self.cli("--check-frames", rc=2)
            f.unlink()
            old.rename(f)

    def test_stale_noise_cursor_only_and_wrong_region(self):
        paint_fixture(self.base)
        frames = self.frames()
        for i, j in ((0,2),(1,0),(1,2),(2,1),(3,2),(4,3)):
            bad = frames.copy()
            bad[i] = frames[j]
            with self.subTest(i=i,j=j), self.assertRaises(smoke.CheckFailed):
                smoke.judge(bad, SERIAL)
        for i,x,y in ((0,17,65+18*8),(1,66,76),(1,97,79),(2,17,65+17*8),
                      (2,284,65+18*8),(2,17,65+19*8),(2,65,65+20*8-1),(4,490,160),
                      (3,64,64),(3,64,88),(3,64,112),(3,64,136)):
            target = frames[i]
            with self.subTest(stage=i,x=x,y=y), patch.object(target, "rgb", changed(target,x,y)):
                with self.assertRaises(smoke.CheckFailed):
                    smoke.judge(frames, SERIAL)
        with patch.object(frames[4], "rgb", changed(frames[4], 760, 14)):
            smoke.judge(frames, SERIAL)
        # A blink over an earlier answer with a fresh clock is not a new reply.
        with patch.object(frames[1], "rgb", changed(frames[2], 65, 65+20*8-1)):
            with self.assertRaises(smoke.CheckFailed):
                smoke.judge(frames, SERIAL)

    def test_labels_at_both_scales(self):
        for scale in (1,2):
            paint_fixture(self.base, zoom=scale)
            menu = self.frames()[3]
            smoke.check_panel(menu,scale)
            for row in range(4):
                with patch.object(menu, "rgb", changed(menu,12+26*scale,40+(12+12*row)*scale)):
                    with self.assertRaises(smoke.CheckFailed):
                        smoke.check_panel(menu,scale)

    def test_capture_errors_cannot_pass_the_negative_control(self):
        from types import SimpleNamespace
        args = SimpleNamespace(machine="minimal", keys="help", expect="FAIL", shot=False,
                               check_frames=False, plan=False, out=self.out)
        with patch.object(smoke, "capture", side_effect=subprocess.CalledProcessError(1,"driver")):
            with self.assertRaises(subprocess.CalledProcessError):
                smoke.run(args)
        with patch.object(smoke, "capture", return_value=None):
            with self.assertRaises(FileNotFoundError):
                smoke.run(args)

    def test_control_requires_clean_completed_suite(self):
        smoke.negative(NEGATIVE)
        for bad in (b"", SERIAL, NEGATIVE[:-6], NEGATIVE+NEGATIVE, NEGATIVE+b"\n[TEST:FAIL] bad",
                    NEGATIVE.replace(b"passed=2", b"passed=3"),
                    NEGATIVE.replace(b"passed=2", b"passed=0"),
                    NEGATIVE.replace(b"failed=0", b"failed=1"),
                    NEGATIVE.replace(b"SKIP", b"PASS"), NEGATIVE.replace(b"smp", b"mouse.aux_probe"),
                    NEGATIVE.replace(MODE,b""), MODE+b"aios> \n"+SUITE):
            with self.assertRaises(smoke.CheckFailed):
                smoke.negative(bad)
        for extra in (b"[TEST:FAIL] late", b"[FATAL]", b"panic: crash", b"[DESKTOP:READY]",
                      b"[TEST:SUITE_COMPLETE] passed=2 failed=0 skipped=1", b"[KBD] submit"):
            with self.assertRaises(smoke.CheckFailed):
                smoke.negative(MODE+extra+b"\n"+SUITE+b"aios> ")
        args = ("--expect","FAIL","--machine","minimal","--check-frames")
        self.cli(*args, rc=2)
        paint_fixture(self.base)
        self.cli(*args, rc=1)
        Path(self.base+".serial.log").write_bytes(NEGATIVE)
        self.assertIn("expected negative control",self.cli(*args))

    def test_p6_integrity_and_canvas(self):
        f = Path(self.base+".ppm")
        f.write_bytes(b"P6\n1 1\n255\n\n\t ")
        self.assertEqual(smoke.Frame(f).rgb, b"\n\t ")
        for payload in (b"", b"P3\n3 3\n255\n", b"P6\n4097 1\n255\n", b"P6\n1 1\n255\nab",
                        b"P6\n1 1\n255\nabcd", b"P6\n1 1\n254\nabc"):
            f.write_bytes(payload)
            with self.assertRaises(ValueError):
                smoke.Frame(f)
        paint_fixture(self.base)
        frames = self.frames()
        with patch.object(frames[2],"w",799), self.assertRaises(smoke.CheckFailed):
            smoke.judge(frames,SERIAL)
        with patch.object(frames[0],"rgb",bytes(len(frames[0].rgb))), self.assertRaises(smoke.CheckFailed):
            smoke.judge(frames,SERIAL)

    def test_plan_order_and_refusals(self):
        plan = self.cli("--plan").replace(self.base,"F").splitlines()
        self.assertEqual(plan, ["screendump F.before.ppm","sendkey h","sendkey e","sendkey l",
                                "sendkey p","screendump F.typed.ppm","sendkey ret",
                                "screendump F.after.ppm","sendkey tab","screendump F.menu.ppm",
                                "sendkey tab","screendump F.ppm"])
        self.assertEqual(self.cli("--plan",path=SHOT).strip(), "screendump "+self.base+".ppm")
        for key in ("", " ", "x"*54, "a\nret", ";", "\r"):
            self.cli("--plan","--keys",key,rc=2)
        self.assertEqual(smoke.key_names("A b-_./1"),
                         ["shift-a","spc","b","minus","shift-minus","dot","slash","1"])
        for args in (("--dump",self.base+".ppm"),("--sendkey","a\nquit"),
                     ("--monitor-line","quit"),("--monitor-line","screendump x\nquit")):
            self.cli("--plan",*args,rc=2,path=SHOT)
        self.assertEqual(list(Path(self.base).parent.iterdir()), [])

    def test_preserve_standalone_and_intermediates(self):
        for i, suffix in enumerate((".png",".ppm",".serial.log",".xtask.log",".before.ppm",
                                    ".typed.ppm",".after.ppm",".menu.ppm",".after.png",".menu.png")):
            base = self.base+str(i)
            f = Path(base+suffix)
            f.write_bytes(b"existing")
            self.cli("--plan",out=base+".png",rc=2)
            self.assertEqual(f.read_bytes(),b"existing")
        f = Path(self.base+".separate.ppm")
        f.symlink_to(self.base+".nonexistent")
        self.cli("--plan","--dump",str(f),path=SHOT,rc=2)
        self.cli("--plan","--monitor-line","screendump "+str(f),path=SHOT,rc=2)
        self.assertTrue(f.is_symlink())


def changed(frame,x,y):
    data = bytearray(frame.rgb)
    data[3*(y*frame.w+x)] ^= 1
    return bytes(data)


if __name__ == "__main__":
    unittest.main()
