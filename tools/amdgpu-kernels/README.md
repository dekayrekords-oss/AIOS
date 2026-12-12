# AMD GPU kernels — GPU-8 host-compiled code objects

Kernels for the AMD Raphael iGPU (GFX10.3 / gfx1036), compiled **ahead of time on
the host** with the LLVM AMDGPU backend — the shape the NVIDIA side already
proved (`docs/research/NAK_SPIKE.md`, `docs/research/NAK_BUILD_PROOF.md`) and
this side's `docs/research/AMD_COMPILE_SPIKE.md`. Nothing is vendored here except
our own source and our own compiled output.

## Rebuild the toolchain

```sh
scripts/build-amdgpu-llvm.sh [out-dir]      # default: $TMPDIR/aios-amdgpu-llvm
```

Pinned, sha256-verified downloads (llvm-project source, plus cmake/ninja if the
host lacks them), built AMDGPU-target-only (`llc` + `ld.lld`), never installed
system-wide.

## Rebuild a kernel

```sh
llc  -mtriple=amdgcn-amd-amdhsa -mcpu=gfx1036 -filetype=obj matmul.ll -o matmul.o
ld.lld -shared matmul.o -o matmul.hsaco
```

Toolchain that produced the checked-in fixtures: **LLVM 23.1.7** (AMDGPU target
only, Release, built by `scripts/build-amdgpu-llvm.sh`), linker `LLD 23.1.7`
(recorded in the code object's `.comment`).

Reproducibility was verified on 2026-12-04: the toolchain the script builds from
the pinned sources recompiles and relinks this `.ll` to a code object that is
**byte-identical** to the checked-in `matmul.hsaco` (same sha256
`9781ab53…`), so the parser's host tests pin behaviour, not luck.

## `matmul.ll` → `matmul.hsaco`

fp32 matmul, one work-item per output element, 16x16 workgroup, wave32-friendly
row ids. Three global-buffer pointers (`a`, `b`, `c`) + `m`, `n`, `k` scalars,
a dot-product loop. Written directly in LLVM IR so no C front end is needed.

| File | Bytes | sha256 |
|---|---|---|
| `matmul.ll` (source) | 2,475 | `99c45065c4c3a0680dd5c973452e5149f3f39192ed1ac6e29f5b8b1d2e52c684` |
| `matmul.hsaco` (code object) | 4,496 | `9781ab536c06f12a462ad2fbabb8fe05a146eb603dd62dfc7adfd908da3b0acb` |

`matmul.hsaco` is the test fixture for `kernel/src/gpu/amd/code_object.rs`
(host tests in `xtask/src/gpu_tests.rs`, `include_bytes!` on this file, so the
parser is pinned to these exact bytes and these expected values).

## Licence position

- `matmul.ll` is our own source; `matmul.hsaco` is our own compiled output (it
  contains no LLVM or third-party code — no runtime library is linked into a
  bare IR-compiled kernel; `.comment` only records the linker version).
- The **tool** is LLVM, Apache-2.0 WITH LLVM-exception (`llvm/LICENSE.TXT`), and
  it is *not* redistributed by this repo: it is fetched and built on demand into
  a scratch directory by the script above.
- Therefore **no `THIRD_PARTY_NOTICES.md` entry is needed** for these files (the
  notices file covers redistributed third-party material, e.g. the firmware
  blobs and the vendored Mesa tree). If we later vendor the toolchain itself,
  add an entry then.