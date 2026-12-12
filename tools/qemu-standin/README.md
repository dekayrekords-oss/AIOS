# qemu-standin — the one patch that wires both AIOS stand-in devices into QEMU

`qemu-standin.patch` carries **both** QEMU stand-ins in a single patch against
the pinned QEMU 11.1.4 tree:

| Device | Source | Profile |
|---|---|---|
| `amd-gfx-standin` (GPU-7, AMD Raphael iGPU) | `tools/amdgpu-standin/amd_gfx_standin.c` | `tests/machines/gpu-sim-amd.toml` |
| `nv-gsp-standin` (GPU-9, NVIDIA GA102 GSP-RM) | `tools/nv-gsp-standin/nv_gsp_standin.c` | `tests/machines/gpu-sim-nv.toml` |

It adds each device to `hw/misc/`, its `CONFIG_*` symbol to `hw/misc/Kconfig`,
and its `system_ss.add(...)` line to `hw/misc/meson.build`.

## Why one patch

One patch and one build script (`scripts/build-qemu-amdgpu-standin.sh`, which
keeps its GPU-7 name so the step-6 docs stay valid) mean a single
`qemu-system-x86_64` carries both devices and there is no second patch to
drift. The script applies this patch and treats the presence of
`hw/misc/nv_gsp_standin.c` as "already applied", so re-running it on a built
tree is a no-op.

`tools/amdgpu-standin/amd_gfx_standin.patch` is kept because it still applies
standalone to a pristine tree; the build script no longer uses it.

## Regenerating it

The patch is a plain `git diff` against a pristine QEMU 11.1.4 checkout: apply
`tools/amdgpu-standin/amd_gfx_standin.patch`, copy
`tools/nv-gsp-standin/nv_gsp_standin.c` into `hw/misc/`, add the two wiring
lines, then `git add -A && git diff --cached HEAD`.

## Licence

Both device sources are `SPDX-License-Identifier: GPL-2.0-only`, matching the
QEMU tree they are built into. Neither is ever linked into AIOS; see the
per-device READMEs for why that needs no `THIRD_PARTY_NOTICES.md` entry.
