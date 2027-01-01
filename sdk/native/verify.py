"""Check the SDK's restricted, statically linked ELF profile before publication."""
import struct
import sys
from pathlib import Path


def require(condition, message):
    if not condition:
        raise ValueError(message)


def check(blob):
    def read(fmt, offset):
        return struct.unpack_from("<" + fmt, blob, offset)

    ident, kind, arch, ver, entry, ph, sh, _, ehsize, ps, pn, ss, sn, _ = read(
        "16sHHIQQQIHHHHHH", 0
    )
    require(ident[:7] == b"\x7fELF\x02\x01\x01" and (kind, arch, ver) == (2, 62, 1),
            "expected x86-64 ELF64 little-endian ET_EXEC")
    require((ehsize, ps, ss) == (64, 56, 64) and 1 <= pn <= 16 and sn > 0,
            "bad ELF tables")
    require(ph + ps * pn <= len(blob) and sh + ss * sn <= len(blob), "truncated tables")
    executable = False
    loads = 0
    end = 0x400000
    for i in range(pn):
        tag, flags, offset, va, _, size, mem, alignment = read("IIQQQQQQ", ph + i * ps)
        require(tag == 1, "unexpected segment type")
        # As in the Rust loader, a zero-size PT_LOAD occupies no page. LLD
        # can leave one for a program with no writable storage or constants.
        if mem == 0:
            require(size == 0, "file data without memory")
            continue
        loads += 1
        require(flags in (4, 5, 6), "unexpected segment permissions")
        require(va >= end and va % 4096 == offset % 4096 == 0 and alignment == 4096,
                "overlapping or misaligned mapping")
        require(size <= mem and mem > 0 and va + mem <= 0x800000, "bad memory span")
        require(not size or offset + size <= len(blob), "bad file span")
        end = (va + mem + 4095) & ~4095
        executable |= flags == 5 and va <= entry < va + size
    require(executable and entry == 0x400000, "bad entry")
    sections = [read("IIQQQQIIQQ", sh + i * ss) for i in range(sn)]
    found = False
    for _, tag, flags, _, offset, size, link, _, _, stride in sections:
        require(tag not in (4, 6, 9, 11, 19) and not flags & 0x400,
                "runtime relocation, dynamic section or TLS")
        require(tag == 8 or offset + size <= len(blob), "section outside image")
        if tag != 2:
            continue
        require(0 < link < sn and sections[link][1] == 3 and stride == 24 and
                size >= 48 and size % stride == 0, "bad static symbol table")
        strings, length = sections[link][4:6]
        require(strings + length <= len(blob), "invalid symbol strings")
        for pos in range(offset + stride, offset + size, stride):
            name, info, _, ndx, value, _ = read("IBBHQQ", pos)
            require(ndx != 0 and info & 15 != 10, "undefined symbol or IFUNC")
            require(name < length, "bad symbol string index")
            if blob[strings + name:strings + name + 7] == b"_start\0":
                found = value == entry
    require(found, "missing entry symbol or stripped image")
    return loads


if __name__ == "__main__":
    try:
        data = Path(sys.argv[1]).read_bytes()
        print(f"MEOW_ELF_OK loads={check(data)} bytes={len(data)}")
    except (ValueError, struct.error, OSError) as error:
        sys.exit(f"native ELF check failed: {error}")
