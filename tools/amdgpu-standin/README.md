# amd-gfx-standin — a QEMU stand-in for the AMD Raphael iGPU (GFX10.3)

A small QEMU device that emulates just enough of a `gfx1036` compute GPU for the
AIOS GPU-7 steps 7+ to be tested with no real card: the CP/HQD register window,
a doorbell, the SH register file, a PM4 interpreter for the packets step 7
needs, and one MSI-X vector. Design: `docs/plans/GPU7_AMD_RAPHAEL.md` §12
(GPU-7 step 6, approved 2026-12-05).

## Files

| File | What |
|---|---|
| `amd_gfx_standin.c` | the device source, as it goes into `hw/misc/` |
| `amd_gfx_standin.patch` | the same change as a `git`-format patch for the pinned QEMU tree, including the `hw/misc/meson.build` + `hw/misc/Kconfig` wiring |

## Licence — GPL-2.0, and why it never reaches AIOS

QEMU is GPL-2.0, so a device built into it is part of a GPL-2.0 combined work.
Both files here carry `SPDX-License-Identifier: GPL-2.0-only`. The device is
never linked into, compiled into, or shipped with the AIOS kernel or any other
AIOS artifact: what the guest consumes is register semantics (BAR0 window,
doorbell, MSI-X), which are hardware facts, not code. For that reason there is
no `THIRD_PARTY_NOTICES.md` entry — nothing third-party is redistributed by the
AIOS tree, and this is our own code licensed to match its build environment.

## Build it

```sh
scripts/build-qemu-amdgpu-standin.sh [out-dir]      # default $TMPDIR/aios-qemu-standin
```

Pinned QEMU 11.1.4 tarball by sha256; dependencies come from the host's
`pkg-config` when they are there (meow, Linux x86-64) and from pinned prebuilt
conda-forge packages otherwise (this Mac: `glib`, `pixman`, `pkgconf`,
`libffi`, `gettext`, `zlib`), plus a pinned `meson` source tarball and a pinned
`ninja` prebuilt. Scratch dir only: nothing is installed system-wide, no root,
nothing is fetched from `meow`. The script prints the built
`qemu-system-x86_64 --version`.

```sh
QEMU=<out-dir>/bin/qemu-system-x86_64 cargo run --manifest-path xtask/Cargo.toml -- \
    test --machine gpu-sim-amd
```

(`$QEMU` is the first entry in xtask's QEMU search order, so no xtask change is
needed to use the custom binary.)

## The device, in one paragraph

PCI function `1b36:0015` (class "other" — `docs/specs/pci-ids.rst`'s 1b36 list
ends at `0014`; `1b36:0006` is Rocker, so this id is unassigned, and it is not
an AMD vendor id, so GPU-side "is this an AMD card?" checks skip it). BAR0 is a
4 KiB window: dwords `0x000..0x0dc` are the compute MQD's CP block (MQD words
128..183, dword-for-dword the range `hqd_load_v10_3` copies on hardware);
`0x0100` is the doorbell; `0x200..0x7fc` is the SH register file (SH space
`[0xB000,0xC000)`, dword k = register `0xB000 + 4k`, the space
`PACKET3_SET_SH_REG` addresses with its dword field
`((reg - 0xB000) >> 2)`); `0xf00..0xf08` are status/last-error and a GC-version
register reading `0x000a_3600` (major bits 19:16, minor 15:12, revision 11:8).
The PM4 interpreter handles `PACKET3_NOP 0x10`, `PACKET3_WRITE_DATA 0x37`,
`PACKET3_RELEASE_MEM 0x49` (writes the fence and ends the pipe),
`PACKET3_SET_SH_REG 0x76`, `PACKET3_EVENT_WRITE 0x46` (ends the pipe and raises
MSI-X vector 0), and `PACKET3_DISPATCH_DIRECT 0x15` (acknowledged, not
computed). On EOP the device writes the fence word, reports the queue's read
pointer to its report address, and raises the MSI-X vector exactly once.