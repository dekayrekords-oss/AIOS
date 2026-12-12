# NAK host build tool (`tools/nak-spike/`)

Build proof for card NAK-build: Mesa's NAK shader compiler extracted from its
tree and compiled as a standalone host tool, which compiles the GPU-10
exit-test-shaped matmul compute kernel for SM 8.6 (GA102 / RTX 3090) to SASS.
Design and feasibility analysis: `docs/research/NAK_SPIKE.md`; build steps,
results and the unavoidable C inventory: `docs/research/NAK_BUILD_PROOF.md`.

**This is a host build-time tool.** Nothing in this directory is compiled into
the AIOS guest image or shipped in the disk image; the SASS/QMD blobs it
produces are what future image builds would carry. Licence texts and the
per-file audit: `LICENSE-MESA` (this tree vendors Mesa source; the audit found
one non-MIT file, `softfloat.c` = Berkeley SoftFloat 3e).

## Source revision

Mesa `a667be68f11224477d19aebaabc96ea2bc9e2fcf`. `build.sh` fetches that exact
revision (shallow, blobless) over the git protocol - the GitLab web UI sits
behind an anti-bot wall - runs Mesa's own code generators, then
`cargo build --release -p nakspike`. Requires cargo, a C compiler with
libclang (`LIBCLANG_PATH`, the Xcode/CLT copy on macOS), network access
(crates.io + git), and `uv` for the mako-based generators (user-local cache;
set `MAKO=python` to use a system python3 that already has mako). No meson,
ninja, bindgen or libdrm installs are needed.

## Layout

```
build.sh            one-command reproducible build (fetch Mesa, generate, cargo build, run)
Cargo.toml/.lock    workspace + lockfile
crates/             vendored Mesa Rust: nak, compiler, mesa-util(+proc, -bindings),
                    compiler-proc, nak-bindings (trimmed), nak-ir-proc, nvidia-headers,
                    nak-latencies; each build.rs mirrors its meson.bindgen invocation
crates/nakspike/    the driver: builds the matmul NIR and calls NAK's C ABI
                    through the NVK pipeline order
out/                committed evidence: SASS binary, disassembly, proof text
```

## Deviations from the pinned tree

1. `nak_nir_lower_image_addrs.c` is not compiled: it needs `nil.h`, generated
   by cbindgen from `src/nouveau/nil/lib.rs`, and every function in it is
   `static` with no callers at this revision (dead code for a compute-only
   spike).
2. The two `#pragma GCC diagnostic error "-Wpadded"` blocks in `nak.h` are
   removed so Apple clang can parse the header (the pragma outranks any
   command-line flag, and the unions genuinely pad). Diagnostics only, no
   layout change; `uint32_t hdr[32]` and all copyright headers survive.
3. NVK's `nak_const_offsets_base` / `..._turing_graphics` tables (defined in
   `src/nouveau/vulkan/nvk_shader.c` in-tree) are stubbed to zero in the
   driver: NAK reads them only for fragment-shader sample/printf tables,
   which compute never touches.