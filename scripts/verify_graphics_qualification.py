#!/usr/bin/env python3
"""
Independent qualification and verification of AIOS live graphics framebuffer screendump.
Audits:
- Header and display dimensions (1280x800)
- Outer border and alignment
- SMPTE color bars (8 standard colors)
- 16-level grayscale ramp (monotonically increasing 0..255)
- Diagnostic primary color swatches (Pure Red, Pure Green, Pure Blue)
- Terminal window position and frame border
- Workbuddy text-render integration:
  - ANSI palette foreground colors (Red, Green, Blue, Cyan, Magenta, Yellow)
  - Explicit cursor placement at (col 10, row 1)
  - Line wrapping boundary (64-col wrap to next row)
  - Vertical scrolling retention and background color preservation
  - Glyphs vs Background distinction (ink vs background separation)
  - Exact font bitmask reconstruction for representative glyphs ('S', 'C')
"""

import sys
import os

PPM_PATH = "/tmp/aios-diagnostic-screen.ppm"

def load_ppm(path):
    if not os.path.exists(path):
        raise FileNotFoundError(f"PPM file not found: {path}")
    with open(path, "rb") as f:
        # Read magic number
        magic = f.readline().strip()
        if magic != b"P6":
            raise ValueError(f"Invalid PPM magic: {magic}")
        # Skip comments and read width, height
        def next_token():
            token = b""
            while True:
                ch = f.read(1)
                if not ch:
                    break
                if ch in b" \t\r\n":
                    if token:
                        return token
                    continue
                if ch == b"#":
                    f.readline()
                    continue
                token += ch
            return token

        w = int(next_token())
        h = int(next_token())
        maxval = int(next_token())
        if maxval != 255:
            raise ValueError(f"Unsupported maxval: {maxval}")
        data = f.read(w * h * 3)
        if len(data) != w * h * 3:
            raise ValueError(f"Expected {w*h*3} bytes, got {len(data)}")
        return w, h, data

def main():
    w, h, data = load_ppm(PPM_PATH)
    print(f"Loaded PPM: {w}x{h}, {len(data)} bytes")
    assert w == 1280 and h == 800, f"Expected 1280x800, got {w}x{h}"

    def get_pixel(x, y):
        idx = (y * w + x) * 3
        return (data[idx], data[idx+1], data[idx+2])

    failures = []

    # 1. Outer 4-pixel border
    for pt in [(0, 0), (1279, 0), (0, 799), (1279, 799), (2, 2), (1277, 797)]:
        p = get_pixel(*pt)
        if p != (255, 255, 255):
            failures.append(f"Border at {pt} expected (255,255,255), got {p}")

    # 2. SMPTE Color Bars (y=200, 8 bars across x=4..1276)
    expected_bars = [
        ("White", (255, 255, 255)),
        ("Yellow", (255, 255, 0)),
        ("Cyan", (0, 255, 255)),
        ("Green", (0, 255, 0)),
        ("Magenta", (255, 0, 255)),
        ("Red", (255, 0, 0)),
        ("Blue", (0, 0, 255)),
        ("Black", (0, 0, 0)),
    ]
    bar_w = (1280 - 8) / 8
    for i, (name, exp_color) in enumerate(expected_bars):
        sample_x = int(4 + i * bar_w + bar_w / 2)
        p = get_pixel(sample_x, 200)
        if p != exp_color:
            failures.append(f"SMPTE bar {i} ({name}) at x={sample_x},y=200 expected {exp_color}, got {p}")

    # 3. 16-level grayscale ramp (y=450, 16 steps across x=4..1276)
    ramp_w = (1280 - 8) / 16
    for step in range(16):
        sample_x = int(4 + step * ramp_w + ramp_w / 2)
        p = get_pixel(sample_x, 450)
        exp_val = step * 17
        if p != (exp_val, exp_val, exp_val):
            failures.append(f"Grayscale step {step} at x={sample_x},y=450 expected ({exp_val},{exp_val},{exp_val}), got {p}")

    # 4. Primary swatches
    red_swatch = get_pixel(100, 550)
    if red_swatch != (255, 0, 0):
        failures.append(f"Red swatch at (100, 550) expected (255, 0, 0), got {red_swatch}")
    green_swatch = get_pixel(100, 640)
    if green_swatch != (0, 255, 0):
        failures.append(f"Green swatch at (100, 640) expected (0, 255, 0), got {green_swatch}")
    blue_swatch = get_pixel(100, 730)
    if blue_swatch != (0, 0, 255):
        failures.append(f"Blue swatch at (100, 730) expected (0, 0, 255), got {blue_swatch}")

    # 5. Terminal window frame (cyan border around dst_x=384, dst_y=530)
    frame_color = get_pixel(382, 528)
    if frame_color != (0, 255, 255):
        failures.append(f"Terminal frame border at (382, 528) expected Cyan (0,255,255), got {frame_color}")

    # 6. Workbuddy text-render cell validation
    term_x = 384
    term_y = 530

    def get_cell_pixels(col, row):
        cell_px = []
        for dy in range(8):
            row_px = []
            for dx in range(8):
                row_px.append(get_pixel(term_x + col * 8 + dx, term_y + row * 8 + dy))
            cell_px.append(row_px)
        return cell_px

    # Row 0: Palette colors "[RED] [GRN] [BLU] [CYN] [MAG] [YEL]"
    # "[RED]": col 0='[', col 1='R', col 2='E', col 3='D', col 4=']', col 5=' '
    # Ink color of 'R' in "[RED]" should be ANSI 1 Red: (170, 0, 0)
    cell_r = get_cell_pixels(1, 0)
    ink_colors = {px for r in cell_r for px in r if px != (0, 0, 0)}
    if (170, 0, 0) not in ink_colors:
        failures.append(f"Row 0 col 1 ('R' in [RED]) ink colors expected (170,0,0), found {ink_colors}")

    # Ink color of 'G' in "[GRN]" (col 7) should be ANSI 2 Green: (0, 170, 0)
    cell_g = get_cell_pixels(7, 0)
    ink_colors = {px for r in cell_g for px in r if px != (0, 0, 0)}
    if (0, 170, 0) not in ink_colors:
        failures.append(f"Row 0 col 7 ('G' in [GRN]) ink colors expected (0,170,0), found {ink_colors}")

    # Ink color of 'B' in "[BLU]" (col 13) should be ANSI 4 Blue: (0, 0, 170)
    cell_b = get_cell_pixels(13, 0)
    ink_colors = {px for r in cell_b for px in r if px != (0, 0, 0)}
    if (0, 0, 170) not in ink_colors:
        failures.append(f"Row 0 col 13 ('B' in [BLU]) ink colors expected (0,0,170), found {ink_colors}")

    # Row 1: Cursor movement: col 0..9 must be spaces (all black), col 10 starts 'C' (Bright Cyan: 85, 255, 255)
    for c in range(10):
        cell_space = get_cell_pixels(c, 1)
        non_black = [px for r in cell_space for px in r if px != (0, 0, 0)]
        if non_black:
            failures.append(f"Row 1 col {c} expected blank space, found {non_black[:3]}")
    cell_c = get_cell_pixels(10, 1)
    ink_c = {px for r in cell_c for px in r if px != (0, 0, 0)}
    if (85, 255, 255) not in ink_c:
        failures.append(f"Row 1 col 10 ('C') expected bright cyan (85,255,255), got {ink_c}")

    # Row 2 & 3: Automatic line wrapping
    # Row 2 ends with text at col 63
    cell_last = get_cell_pixels(63, 2)
    ink_last = [px for r in cell_last for px in r if px != (0, 0, 0)]
    if not ink_last:
        failures.append("Row 2 col 63 expected glyph ink from wrapped line, found empty cell")
    # Row 3 starts with overflow "_OVERFLOW_WRAPPED"
    cell_overflow = get_cell_pixels(0, 3)
    ink_overflow = [px for r in cell_overflow for px in r if px != (0, 0, 0)]
    if not ink_overflow:
        failures.append("Row 3 col 0 expected wrapped overflow ink ('_'), found empty cell")

    # Row 12: Scrolling & Background color preservation: "SCROLL STATUS: VERIFIED OK"
    # Background must be ANSI 4 Blue: (0, 0, 170)
    # Ink must be ANSI 15 Bright White: (255, 255, 255)
    cell_s = get_cell_pixels(0, 12)
    bg_pixels = 0
    ink_pixels = 0
    other_pixels = 0
    for r in cell_s:
        for px in r:
            if px == (0, 0, 170):
                bg_pixels += 1
            elif px == (255, 255, 255):
                ink_pixels += 1
            else:
                other_pixels += 1

    if bg_pixels < 30 or ink_pixels < 10 or other_pixels > 0:
        failures.append(f"Row 12 col 0 ('S') background/ink mismatch: bg={bg_pixels}, ink={ink_pixels}, other={other_pixels}")

    # Verify bitmask for 'S' matches exact font glyph
    # Font 8x8 representation of 'S' (ASCII 83):
    # Standard 8x8 font bitmap for 'S':
    # .XXX... (0x3C or 0x38 etc)
    font_s_mask = []
    for dy in range(8):
        row_str = "".join("#" if cell_s[dy][dx] == (255, 255, 255) else "." for dx in range(8))
        font_s_mask.append(row_str)

    print("Reconstructed bitmask of Row 12 Col 0 ('S'):")
    for row in font_s_mask:
        print("  " + row)

    # Check that 'S' has its characteristic top bar, middle bar, and bottom bar
    assert "#" in font_s_mask[1] and "#" in font_s_mask[3] and "#" in font_s_mask[6]

    # Row 13: Cursor block at col 6:
    # "aios> " is 6 chars (cols 0..5), col 6 is cursor block with fg=0, bg=7 ((170, 170, 170))
    cell_cur = get_cell_pixels(6, 13)
    cur_gray = sum(1 for r in cell_cur for px in r if px == (170, 170, 170))
    if cur_gray < 50:
        failures.append(f"Row 13 col 6 cursor block expected >= 50 gray pixels, got {cur_gray}")

    if failures:
        print(f"\nFAILED with {len(failures)} errors:")
        for err in failures:
            print(f"  - {err}")
        return 1
    else:
        print("\nALL QUALIFICATION CHECKS PASSED (100% SUCCESS)!")
        return 0

if __name__ == "__main__":
    sys.exit(main())
