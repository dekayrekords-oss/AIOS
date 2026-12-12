#!/usr/bin/env python3
import os
import socket
import subprocess
import time
import sys

def main():
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    qemu_bin = os.path.expanduser("~/aios-tools/bin/qemu-system-x86_64")
    code_fd = os.path.expanduser("~/aios-tools/edk2-stable202605-r1-bin/x64/code.fd")
    vars_template = os.path.expanduser("~/aios-tools/edk2-stable202605-r1-bin/x64/vars.fd")
    vars_fd = "/tmp/aios-vars-diag.fd"
    bios_dir = os.path.expanduser("~/aios-tools/qemu-utm/qemu-10.0.12-utm/pc-bios")
    disk_img = os.path.join(root, "target/disk.img")
    mon_sock = "/tmp/aios-qemu-mon.sock"
    serial_log = "/tmp/aios-diag-serial.log"
    out_ppm = "/tmp/aios-diagnostic-screen.ppm"

    if os.path.exists(mon_sock):
        os.remove(mon_sock)
    if os.path.exists(out_ppm):
        os.remove(out_ppm)

    # Copy fresh vars.fd
    with open(vars_template, "rb") as f_in, open(vars_fd, "wb") as f_out:
        f_out.write(f_in.read())

    cmd = [
        qemu_bin,
        "-L", bios_dir,
        "-machine", "pc,accel=tcg",
        "-m", "512",
        "-smp", "1",
        "-display", "none",
        "-monitor", f"unix:{mon_sock},server,nowait",
        "-no-reboot",
        "-drive", f"if=pflash,format=raw,readonly=on,file={code_fd}",
        "-drive", f"if=pflash,format=raw,file={vars_fd}",
        "-drive", f"file={disk_img},format=raw,if=ide",
        "-serial", f"file:{serial_log}",
    ]

    print("Launching QEMU to capture screendump...")
    proc = subprocess.Popen(cmd)
    try:
        # Wait for monitor socket to appear and kernel to boot
        connected = False
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        for _ in range(30):
            time.sleep(0.5)
            if os.path.exists(mon_sock):
                try:
                    s.connect(mon_sock)
                    connected = True
                    break
                except Exception:
                    pass

        if not connected:
            print("Failed to connect to monitor socket")
            return 1

        print("Connected to QEMU monitor. Waiting for diagnostic pattern rendering marker in serial log...")
        pattern_rendered = False
        for _ in range(60):
            time.sleep(0.25)
            if os.path.exists(serial_log):
                with open(serial_log, "r", errors="replace") as f_ser:
                    log_text = f_ser.read()
                if "[GRAPHICS] Terminal demo rendered" in log_text:
                    pattern_rendered = True
                    break

        if not pattern_rendered:
            print("WARNING: Diagnostic pattern marker did not appear in serial log before timeout")
        else:
            print("Marker found in serial log. Allowing 0.5s for framebuffer refresh...")
            time.sleep(0.5)

        # Issue screendump
        print(f"Sending screendump {out_ppm}...")
        s.sendall(f"screendump {out_ppm}\n".encode())
        time.sleep(1.0)
        s.sendall(b"quit\n")
        time.sleep(0.5)
        s.close()

        proc.wait(timeout=5)
    finally:
        if proc.poll() is None:
            proc.terminate()
            proc.wait()
        if os.path.exists(mon_sock):
            os.remove(mon_sock)

    if not os.path.exists(out_ppm):
        print(f"ERROR: Screendump {out_ppm} was not created!")
        return 1

    size = os.path.getsize(out_ppm)
    print(f"SUCCESS: Screendump captured: {out_ppm} (size: {size} bytes)")

    # Read PPM header
    with open(out_ppm, "rb") as f:
        header_lines = []
        while len(header_lines) < 3:
            line = f.readline().decode("latin1").strip()
            if line and not line.startswith("#"):
                header_lines.append(line)
        print(f"PPM format: {header_lines[0]}, resolution: {header_lines[1]}, maxval: {header_lines[2]}")

    return 0

if __name__ == "__main__":
    sys.exit(main())
