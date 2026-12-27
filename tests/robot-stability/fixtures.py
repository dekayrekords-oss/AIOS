"""Generate synthetic targets only inside an ephemeral host-test workspace.

The real camera archive, trained parameters, and language model are never
inputs to public CI. All camera examples here are small geometric patterns.
"""
import hashlib
import math
from pathlib import Path
import struct

COLORS = (
    (26, 7, 3), (3, 51, 6), (2, 6, 26), (26, 50, 4),
    (4, 51, 26), (26, 6, 25), (27, 26, 3), (13, 53, 3),
    (2, 52, 15), (3, 26, 27), (13, 5, 26), (26, 5, 12),
)
CLASSES = tuple((i, i) for i in range(1, 13))
OTHER = tuple((0, i) for i in range(13, 101))
SECTORS = {
    "train": (0, 5, 10, 15, 65, 70, 75, 80, 85),
    "development": (20, 60),
    "test": (30, 35, 40, 45, 50),
    "display": (25, 55),
}
assert len({a for group in SECTORS.values() for a in group}) == 18


def tile(identity, angle):
    """Different poses share a palette, with small moving highlights."""
    result = bytearray()
    theta = math.radians(angle)
    hx, hy = 19 + round(10 * math.cos(theta)), 19 + round(10 * math.sin(theta))
    for y in range(40):
        for x in range(40):
            u, v = x - 19.5, y - 19.5
            word = 0
            if abs(u) < 17 and abs(v) < 17 and abs(u) + abs(v) <= 29:
                if identity <= len(COLORS):
                    r, g, b = COLORS[identity - 1]
                else:
                    # Neutral checkerboards never share a known color.
                    size = 2 + identity % 8
                    gray = 12 if ((x + identity) // size + y // size) % 2 else 23
                    r, g, b = gray, 2 * gray, gray
                if (x-hx)**2 + (y-hy)**2 < 12:
                    r, g, b = r + 2, g + 4, b + 2
                assert 0 <= r < 32 and 0 <= g < 64 and 0 <= b < 32
                word = (r << 11) | (g << 5) | b
            result.extend(struct.pack("<H", word))
    assert len(result) == 3200
    return result


def write(path, payload):
    with Path(path).open("xb") as dest:
        dest.write(payload)
    print(str(path), len(payload), hashlib.sha256(payload).hexdigest())


def main():
    assert __debug__
    for group, expected in (("train", 432), ("development", 448), ("test", 1120)):
        ids = CLASSES
        if group != "train":
            ids += tuple(pair for pair in OTHER if pair[1] % 2 == int(group == "test"))
        buf = bytearray()
        for label, ident in ids:
            for a in range(0, 360, 5):
                if a % 90 in SECTORS[group]:
                    buf += struct.pack("<HHH", label, ident, a)
                    buf += tile(ident, a)
        assert len(buf) == expected * 3206
        write(group + ".raw", buf)
    views = bytearray()
    # 12 display samples per object use additional poses. They do not enter training or calibration.
    for obj in (*range(1, 13), 13, 15, 17, 19):
        for n in range(12):
            a = 90 * (n % 4) + (25, 55, 27)[n // 4]
            views += tile(obj, a)
    assert len(views) == 16 * 12 * 3200
    write("revision-f/source/kernel/src/desktop/vision_views.bin", views)


if __name__ == "__main__":
    main()
