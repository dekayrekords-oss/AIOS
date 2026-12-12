# Third-Party Notices

AIOS is distributed under the MIT licence (every workspace member inherits
`license = "MIT"` from the root `[workspace.package]`). This file records the
licence of every third-party crate and every non-crate third-party source the
project reuses, references, or redistributes, so that any distribution carries
the notices those licences require.

- **Base commit:** `main` `28eac7bd` (branch `phyllis/docs-20261203`).
- **Crate data:** `cargo metadata --format-version 1` over every workspace
  manifest, taken 2026-12-03:

  ```bash
  cargo metadata --format-version 1 --manifest-path Cargo.toml              # root workspace
  cargo metadata --format-version 1 --manifest-path xtask/Cargo.toml        # xtask
  cargo metadata --format-version 1 --manifest-path user/Cargo.toml         # virtual manifest
  cargo metadata --format-version 1 --manifest-path sdk/bus/Cargo.toml      # sdk/bus
  cargo metadata --format-version 1 --manifest-path sdk/m1_infer/Cargo.toml # sdk/m1_infer
  cargo metadata --format-version 1 --manifest-path sdk/m2_gguf/Cargo.toml  # sdk/m2_gguf
  ```

  All six resolve to the same workspace: **47 members / 133 packages**,
  of which **86** are third-party (all from the
  `registry+https://github.com/rust-lang/crates.io-index`, none via `license_file`).
  `user/Cargo.toml` is a virtual manifest (shared `[workspace.package]` config,
  no members), so the root workspace is authoritative for `user/*` and `sdk/*`.
  The `license` column below is the field from each crate's own manifest, and
  every entry is checksummed in `Cargo.lock`.

## 1. First-party (AIOS) crates

All 47 workspace members are first-party and MIT-licensed:
`aios-bus`, `aios-cache-model`, `aios-decision-contracts`, `aios-fatfs`, `aios-gguf`, `aios-kernel`, `aios-mkdisk`, `aios-mm-heap`, `aios-ps2kbd`, `aios-storage-block`, `aios-text-render`, `aios-vfs`, `aios-virtio-block`, `bad_kernel_read`, `bad_kernel_write`, `bad_pointer`, `bad_pointer_write`, `bad_syscall`, `badcap`, `bus_pub`, `bus_registry`, `bus_sub`, `divide_by_zero`, `echo`, `entry_gprs`, `hello`, `invalid_opcode`, `irq_probe`, `m1_ai_worker`, `m1_infer`, `m1_rt_ctrl`, `m2_llm_worker`, `noncanonical_pointer`, `nx_execution`, `primes`, `privileged_instruction`, `ro_text_write`, `schedtask`, `syscall_bad_rsp`, `syscall_null`, `syscall_ro_write`, `syscall_safe`, `syscall_second_page`, `syscall_unmapped`, `userlib`, `world_projector`, `xtask`.

The embedded guest crates (`user/*`, `sdk/*`) pull in **no** third-party
dependency at all. Every third-party crate lands in one of three compiled
crates: `aios-kernel` (the UEFI guest image), `aios-mkdisk`, or `xtask` (host
tools). The "Pulled in by" column below names which.

## 2. Third-party Rust crates (86)

| Crate | Version | Licence | Pulled in by |
| --- | --- | --- | --- |
| `android_system_properties` | 0.1.6 | MIT OR Apache-2.0 | `aios-mkdisk`, `xtask` |
| `autocfg` | 1.5.1 | Apache-2.0 OR MIT | `aios-mkdisk`, `xtask` |
| `bit_field` | 0.10.3 | Apache-2.0/MIT | `aios-kernel` |
| `bitflags` | 1.3.2 | MIT/Apache-2.0 | `aios-mkdisk`, `xtask` |
| `bitflags` | 2.13.1 | MIT OR Apache-2.0 | `aios-kernel`, `xtask` |
| `bumpalo` | 3.20.3 | MIT OR Apache-2.0 | `aios-mkdisk`, `xtask` |
| `byteorder` | 1.5.0 | Unlicense OR MIT | `aios-mkdisk`, `xtask` |
| `cc` | 1.4.4 | MIT OR Apache-2.0 | `aios-mkdisk`, `xtask` |
| `cfg-if` | 1.0.4 | MIT OR Apache-2.0 | `aios-kernel`, `aios-mkdisk`, `xtask` |
| `chrono` | 0.4.45 | MIT OR Apache-2.0 | `aios-mkdisk`, `xtask` |
| `core-foundation-sys` | 0.8.7 | MIT OR Apache-2.0 | `aios-mkdisk`, `xtask` |
| `either` | 1.18.0 | MIT OR Apache-2.0 | `xtask` |
| `equivalent` | 1.0.2 | Apache-2.0 OR MIT | `xtask` |
| `errno` | 0.3.14 | MIT OR Apache-2.0 | `xtask` |
| `fastrand` | 2.5.0 | Apache-2.0 OR MIT | `xtask` |
| `fatfs` | 0.3.6 | MIT | `aios-mkdisk`, `xtask` |
| `find-msvc-tools` | 0.1.11 | MIT OR Apache-2.0 | `aios-mkdisk`, `xtask` |
| `futures-core` | 0.3.34 | MIT OR Apache-2.0 | `aios-mkdisk`, `xtask` |
| `futures-task` | 0.3.34 | MIT OR Apache-2.0 | `aios-mkdisk`, `xtask` |
| `futures-util` | 0.3.34 | MIT OR Apache-2.0 | `aios-mkdisk`, `xtask` |
| `getrandom` | 0.4.3 | MIT OR Apache-2.0 | `xtask` |
| `hashbrown` | 0.17.1 | MIT OR Apache-2.0 | `xtask` |
| `home` | 0.5.12 | MIT OR Apache-2.0 | `xtask` |
| `iana-time-zone` | 0.1.65 | MIT OR Apache-2.0 | `aios-mkdisk`, `xtask` |
| `iana-time-zone-haiku` | 0.1.2 | MIT OR Apache-2.0 | `aios-mkdisk`, `xtask` |
| `indexmap` | 2.14.1 | Apache-2.0 OR MIT | `xtask` |
| `js-sys` | 0.3.104 | MIT OR Apache-2.0 | `aios-mkdisk`, `xtask` |
| `libc` | 0.2.189 | MIT OR Apache-2.0 | `aios-mkdisk`, `xtask` |
| `linux-raw-sys` | 0.12.1 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | `xtask` |
| `linux-raw-sys` | 0.4.15 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | `xtask` |
| `log` | 0.4.34 | MIT OR Apache-2.0 | `aios-kernel`, `aios-mkdisk`, `xtask` |
| `memchr` | 2.8.3 | Unlicense OR MIT | `xtask` |
| `num-traits` | 0.2.19 | MIT OR Apache-2.0 | `aios-mkdisk`, `xtask` |
| `once_cell` | 1.21.4 | MIT OR Apache-2.0 | `aios-mkdisk`, `xtask` |
| `pin-project-lite` | 0.2.17 | Apache-2.0 OR MIT | `aios-mkdisk`, `xtask` |
| `proc-macro2` | 1.0.107 | MIT OR Apache-2.0 | `aios-kernel`, `aios-mkdisk`, `xtask` |
| `ptr_meta` | 0.2.0 | MIT | `aios-kernel` |
| `ptr_meta_derive` | 0.2.0 | MIT | `aios-kernel` |
| `quote` | 1.0.47 | MIT OR Apache-2.0 | `aios-kernel`, `aios-mkdisk`, `xtask` |
| `r-efi` | 6.0.0 | MIT OR Apache-2.0 OR LGPL-2.1-or-later | `xtask` |
| `rustix` | 0.38.44 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | `xtask` |
| `rustix` | 1.1.4 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | `xtask` |
| `rustversion` | 1.0.23 | MIT OR Apache-2.0 | `aios-mkdisk`, `xtask` |
| `serde` | 1.0.229 | MIT OR Apache-2.0 | `xtask` |
| `serde_core` | 1.0.229 | MIT OR Apache-2.0 | `xtask` |
| `serde_derive` | 1.0.229 | MIT OR Apache-2.0 | `xtask` |
| `serde_spanned` | 0.6.9 | MIT OR Apache-2.0 | `xtask` |
| `shlex` | 2.0.1 | MIT OR Apache-2.0 | `aios-mkdisk`, `xtask` |
| `slab` | 0.4.12 | MIT | `aios-mkdisk`, `xtask` |
| `syn` | 1.0.109 | MIT OR Apache-2.0 | `aios-kernel` |
| `syn` | 2.0.119 | MIT OR Apache-2.0 | `aios-kernel`, `aios-mkdisk`, `xtask` |
| `syn` | 3.0.4 | MIT OR Apache-2.0 | `xtask` |
| `tempfile` | 3.27.0 | MIT OR Apache-2.0 | `xtask` |
| `toml` | 0.8.23 | MIT OR Apache-2.0 | `xtask` |
| `toml_datetime` | 0.6.11 | MIT OR Apache-2.0 | `xtask` |
| `toml_edit` | 0.22.27 | MIT OR Apache-2.0 | `xtask` |
| `toml_write` | 0.1.2 | MIT OR Apache-2.0 | `xtask` |
| `ucs2` | 0.3.3 | MPL-2.0 | `aios-kernel` |
| `uefi` | 0.33.0 | MPL-2.0 | `aios-kernel` |
| `uefi-macros` | 0.17.0 | MPL-2.0 | `aios-kernel` |
| `uefi-raw` | 0.9.0 | MPL-2.0 | `aios-kernel` |
| `uguid` | 2.2.1 | MIT OR Apache-2.0 | `aios-kernel` |
| `unicode-ident` | 1.0.24 | (MIT OR Apache-2.0) AND Unicode-3.0 | `aios-kernel`, `aios-mkdisk`, `xtask` |
| `wasm-bindgen` | 0.2.127 | MIT OR Apache-2.0 | `aios-mkdisk`, `xtask` |
| `wasm-bindgen-macro` | 0.2.127 | MIT OR Apache-2.0 | `aios-mkdisk`, `xtask` |
| `wasm-bindgen-macro-support` | 0.2.127 | MIT OR Apache-2.0 | `aios-mkdisk`, `xtask` |
| `wasm-bindgen-shared` | 0.2.127 | MIT OR Apache-2.0 | `aios-mkdisk`, `xtask` |
| `which` | 4.4.2 | MIT | `xtask` |
| `windows-core` | 0.62.2 | MIT OR Apache-2.0 | `aios-mkdisk`, `xtask` |
| `windows-implement` | 0.60.2 | MIT OR Apache-2.0 | `aios-mkdisk`, `xtask` |
| `windows-interface` | 0.59.3 | MIT OR Apache-2.0 | `aios-mkdisk`, `xtask` |
| `windows-link` | 0.2.1 | MIT OR Apache-2.0 | `aios-mkdisk`, `xtask` |
| `windows-result` | 0.4.1 | MIT OR Apache-2.0 | `aios-mkdisk`, `xtask` |
| `windows-strings` | 0.5.1 | MIT OR Apache-2.0 | `aios-mkdisk`, `xtask` |
| `windows-sys` | 0.59.0 | MIT OR Apache-2.0 | `xtask` |
| `windows-sys` | 0.61.2 | MIT OR Apache-2.0 | `xtask` |
| `windows-targets` | 0.52.6 | MIT OR Apache-2.0 | `xtask` |
| `windows_aarch64_gnullvm` | 0.52.6 | MIT OR Apache-2.0 | `xtask` |
| `windows_aarch64_msvc` | 0.52.6 | MIT OR Apache-2.0 | `xtask` |
| `windows_i686_gnu` | 0.52.6 | MIT OR Apache-2.0 | `xtask` |
| `windows_i686_gnullvm` | 0.52.6 | MIT OR Apache-2.0 | `xtask` |
| `windows_i686_msvc` | 0.52.6 | MIT OR Apache-2.0 | `xtask` |
| `windows_x86_64_gnu` | 0.52.6 | MIT OR Apache-2.0 | `xtask` |
| `windows_x86_64_gnullvm` | 0.52.6 | MIT OR Apache-2.0 | `xtask` |
| `windows_x86_64_msvc` | 0.52.6 | MIT OR Apache-2.0 | `xtask` |
| `winnow` | 0.7.15 | MIT | `xtask` |

### Licence notes on the crate set

- **`uefi` / `uefi-raw` / `uefi-macros` / `ucs2` (MPL-2.0).** MPL-2.0 is
  file-level copyleft: these crates are used unmodified, and the binaries must
  keep this notice plus an offer of their source (the repository URLs in the
  table above). They are compiled into the guest kernel image, so the notice
  must ship inside the disk image as well as in a source distribution.
- **`r-efi` (MIT OR Apache-2.0 OR LGPL-2.1-or-later).** The LGPL-2.1-or-later
  alternative is not elected; AIOS relies on the MIT OR Apache-2.0 grant.
- **`unicode-ident` ((MIT OR Apache-2.0) AND Unicode-3.0).** The Unicode
  licence clause applies only to the derived Unicode data files; MIT /
  Apache-2.0 otherwise.
- **`memchr`, `byteorder` (Unlicense OR MIT).** The MIT grant is the elected
  one; Unlicense is offered by the authors as an alternative.
- **`rustix` / `linux-raw-sys` (Apache-2.0 WITH LLVM-exception OR ...).**
  Host-only (`xtask`); the LLVM exception concerns generated SysV bitcode and
  does not affect AIOS.
- **Host-only toolchain crates** (`windows-*`, `wasm-bindgen*`, `chrono`,
  `home`, `js-sys`, ...) are dependencies of the host tools via `libc` /
  `which` and are never compiled into any guest image.

## 3. Third-party non-crate sources (GPU programme)

Pinned revisions and per-file SPDX evidence are recorded in
[`docs/research/GPU_LICENCES.md`](docs/research/GPU_LICENCES.md) (read at the
pinned trees on 2026-12-01). Summary for notice purposes:

| Source | Licence | Reuse in AIOS |
| --- | --- | --- |
| NVIDIA `open-gpu-kernel-modules` | MIT per file (`COPYING` default MIT; one Apache-2.0 WITH LLVM-exception shim) | Yes - keep `COPYING` and per-file copyright lines |
| Linux `drivers/gpu/drm/nouveau` | MIT core (456 SPDX MIT + 793 inline MIT); 1 GPL-2.0-only `Kconfig`; 1 `GPL-2.0 OR MIT`; 54 files unverified | Yes for the MIT core; never the GPL-only `Kconfig`; check the 54 before any copy |
| Linux `drivers/gpu/nova-core` | **GPL-2.0** on all 88 Rust files | **No - read-only reference.** See the correction below |
| Linux `drivers/gpu/drm/amd` | MIT majority; KFD `GPL-2.0 OR MIT`; GPL-only islands (`amdgpu_vkms.c/.h`, `amdgpu_atpx_handler.c`); 7 files unverified | Yes electing MIT; never the GPL-only files |
| Mesa NVK/NAK, RADV/ACO, NIR | MIT only (`docs/license.rst` lines 31-35) | Yes - keep copyright + MIT text |
| LLVM | Apache-2.0 with LLVM exception | Yes - host-side build tool only |

### The nova-core correction

The `MILESTONE_GPU.md` plan draft read Linux `drivers/gpu/nova-core` as
"MIT OR GPL-2.0". That is **wrong**: all 88 Rust files in the tree carry
`// SPDX-License-Identifier: GPL-2.0` (the deprecated id the kernel licence
rules treat as its GPLv2), e.g. `drivers/gpu/nova-core/nova_core.rs:1` at
Linux `693c2e04e3f1d4c59af236e1211b7b8cb165a790`. nova-core is therefore a
**read-only reference** for GSP/FMC boot sequencing - no code may be copied into
MIT-licensed AIOS; the same facts come from the MIT NVIDIA tree above.
`docs/plans/MILESTONE_GPU.md` section 6 has been corrected to match, and the
second correction in `GPU_LICENCES.md` section 8 also stands: amdgpu is mostly
MIT with GPL-only islands, not uniformly MIT.

## 4. Firmware redistributed with the image

Firmware blobs are binary-only redistribution terms, not open-source reuse
(`WHENCE` quotes and licence clauses are in `GPU_LICENCES.md` section 7):

- **`linux-firmware` `nvidia/ga102/gsp/*`** (GSP-RM): redistributable under
  `LICENCE.nvidia` - unmodified binaries only, licence text must accompany them,
  **no reverse engineering** (clause 2.1.2 + "No Reverse Engineering").
- **`linux-firmware` `amdgpu/gc_10_3_6_*`** (Raphael microcode, six blobs;
  `gc_10_3_7_*` is the sibling part, same licence):
  redistributable under `LICENSE.amdgpu` - binary form only, copyright/permission
  notice in the distribution materials, **no disassembly**.
- Version note carried from `GPU_LICENCES.md`: the pinned `WHENCE` tops out at
  GSP `570.144` while `meow` runs driver `595.91.07`; a `595.x` blob must come
  from the matching `NVIDIA-Linux-x86_64-595.91.07.run` package under the same
  licence.

These terms are compatible with shipping an MIT OS image provided the licence
texts travel with the blobs; they are a release-checklist item, not a blocker.

## 5. Vendored Mesa source (host-only NAK build tool)

`tools/nak-spike/` (card NAK-build) vendors parts of the Mesa project so the
host tool can compile NAK offline. **None of it is compiled into the guest
image or shipped in the disk image** - it is a host build-time tool on the
GPU-10 ahead-of-time path.

- **Upstream revision:** `a667be68f11224477d19aebaabc96ea2bc9e2fcf`
  (gitlab.freedesktop.org/mesa/mesa; fetched by `tools/nak-spike/build.sh`).
- **Vendored in-tree:** 158 `.rs` files under `tools/nak-spike/crates/`
  (`nak` 54,939 LOC from `src/nouveau/compiler/nak/`, `compiler`,
  `mesa-util`, `nvidia-headers`, `nak-latencies`, and the bindgen/proc-macro
  crates). All MIT; per-copyright list in `tools/nak-spike/LICENSE-MESA`.
- **Compiled at tool-build time from the fetched tree** (not vendored): all
  236 `src/compiler/nir/*.c`, the 14 `nak_nir*.c`, and a `src/compiler/` +
  `src/util` subset. 279 of the 280 C files are MIT (66 SPDX, 97 Intel,
  85 plain text, 4 generated, 1 headerless under the tree's MIT terms).
- **The one non-MIT file:** `src/util/softfloat.c` is Berkeley SoftFloat
  Release 3e (Regents of the University of California, 3-clause BSD-style).
  Its full text is in `tools/nak-spike/LICENSE-MESA` section 4; it is
  compiled into a host tool only, never the guest image.
- Two in-tree files carry no inline licence header
  (`nak/sm30_instr_latencies.rs`, `nir/nir_shader_bisect.c`); both sit in an
  otherwise MIT tree per Mesa's `docs/license.rst`.
- The build makes three documented source deviations (listed in
  `tools/nak-spike/README.md`); none touches a licence header.

## 6. First-party boundary items and the 2026-12-09 audit

Audited at base `efc42aac` (2026-12-09) against sections 2-5 above. The
crate table in section 2 was re-derived from `cargo metadata`: 47 workspace
members, 86 third-party packages, no drift. The items below are first-party
or build-time-only material that a reader could mistake for uncredited
third-party content; each states why no further notice is owed, or where
the credit already lives.

### 6.1 `tools/amdgpu-standin/` (GPL-2.0-only, QEMU-only)

- `amd_gfx_standin.c` and `amd_gfx_standin.patch` are first-party AIOS code
  (GPU-7 step 6), each carrying `SPDX-License-Identifier: GPL-2.0-only`
  because a device built into QEMU forms part of a GPL-2.0 combined work.
- The device is compiled only into a host-side QEMU binary by
  `scripts/build-qemu-amdgpu-standin.sh` (QEMU 11.1.4 plus meson/ninja and
  host libraries, all sha256-pinned downloads into a scratch dir). It is
  never linked into, compiled into, or shipped with the AIOS kernel or any
  guest image; the guest consumes register semantics (hardware facts) only.
  QEMU itself is therefore not redistributed by this tree.
- Tree-wide check (2026-12-09): these two files are the only files in the
  tree carrying a GPL SPDX identifier (the vendored Mesa tree in
  `tools/nak-spike/` is MIT/SoftFloat-BSD per section 5). `kernel/` contains
  no C/H sources, takes no dependency outside the workspace path crates and
  section 2, and embeds only first-party ELFs from `kernel/embedded/` - no
  GPL code is linked into the guest kernel.

### 6.2 Register-level derivations in `kernel/src/gpu/`

Provenance for the generic section 3 credits, per area (the files carry
in-line citations to their sources; they carry no SPDX headers):

- `kernel/src/gpu/nvidia/*.rs` - NVIDIA GA102/GSP structures and sequences
  from NVIDIA `open-gpu-kernel-modules` (MIT; pin and per-file evidence in
  `docs/research/GPU_LICENCES.md` section 2; cited e.g. in `rpcchain.rs`).
- `kernel/src/gpu/amd/*.rs`, `kernel/src/gpu/amd_identify.rs` - AMD register
  definitions and discovery IDs transcribed from Linux DRM AMD headers
  (`soc15d.h`, `soc15_hw_ip.h`) and `amdgpu` semantics (MIT per
  `GPU_LICENCES.md` section 5; the GPL-only islands named there are not
  used). The same `soc15d.h` constants are cited by `tools/amdgpu-standin/`.
- `tools/amdgpu-kernels/matmul.ll` / `matmul.hsaco` - first-party LLVM IR
  source and its own compiled output (the GPU-8 fixture for
  `kernel/src/gpu/amd/code_object.rs`). LLVM (Apache-2.0 WITH
  LLVM-exception, section 3) is a build-time tool fetched by
  `scripts/build-amdgpu-llvm.sh`; no LLVM code is redistributed.

### 6.3 Data files, `sdk/`, and `tests/`

- `sdk/m1_infer/weights.bin` (266,240 bytes) is first-party synthetic data:
  generated to match the `weight_formula` in `sdk/m1_infer/src/lib.rs`,
  which the host tests check the blob against. Not third-party model weights.
- `sdk/{bus,m1_infer,m2_gguf}` declare no registry dependencies (path-only,
  see section 1). No model or test-data files are checked into `sdk/`; the
  M2 test model `/data/M2_MICRO.GGUF` is generated at image-build time by
  `xtask/src/fatfs_fixture.rs`, and no GGUF weights are embedded in the
  kernel (`kernel/src/m2_test.rs`).
- `tests/` (`qemu-stub*.sh`, `machines/*.toml`, `qemu-test.sh`) is
  first-party harness code and configuration.
- No font, image, or firmware blob files are present in the tree at this
  base. Section 4's redistribution terms apply unchanged if firmware blobs
  are added for a release.

## 7. Regenerating this file

The crate table is generated from `cargo metadata` output - it is measured, not
hand-maintained. To refresh after a dependency change, rerun the metadata
commands from the header, take the packages whose `source` is non-null
(`jq -r '.packages[] | select(.source != null)'`), and keep the `license` and
`version` of each. Every entry resolves from the crates.io registry index, so
the source URL is `https://crates.io/crates/<crate>`; nothing outside sections
2 and 5 changes without a dependency edit or a `tools/nak-spike/` revision bump.
