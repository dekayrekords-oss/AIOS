#!/usr/bin/env bash
# Build the freestanding user programs and install the ELF blobs into the
# kernel image tree (kernel/embedded/), where kernel/src/embedded.rs embeds
# them with include_bytes!.
#
# Env: CARGO_BUILD_RUSTFLAGS is set by this script itself (see below);
# CARGO_TARGET_DIR selects the output directory and falls back to $ROOT/target.
# The user programs are members of the ROOT workspace, so the build runs at the
# repo root and lands in ${CARGO_TARGET_DIR:-$ROOT/target}/x86_64-unknown-none/release --
# it is no longer the nested `user/` workspace's output, and `user/.cargo/config.toml`
# is not consulted because the working directory is the root.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
case "$TARGET_DIR" in
    /*) ;;
    *) TARGET_DIR="$ROOT/$TARGET_DIR" ;;
esac

# Reproducibility fix, and what it does and does not cover. Two worktree
# clones of identical source once produced different embedded schedtask bytes
# (96144 vs 96128, different sha256), from panic!/assert!/.unwrap() call sites
# embedding their source location (file!()) as a string constant: cargo passes
# rustc the absolute path of the path-dependency crate they live in (in the
# clone that saw this, the `system/` native contracts), as seen from that
# checkout's location. --remap-path-prefix canonicalizes every absolute path
# under the repo root to /aios in those strings. Root is computed from this
# script's own location, not $PWD, so this is correct however the script is
# invoked. Verified via `strings`: no worktree-specific path remains in the
# output.
#
# The three flags before the remap (-C panic=abort, -C relocation-model=static,
# -C opt-level=3) are the whole story now. They used to be repeated here because
# CARGO_BUILD_RUSTFLAGS fully overrides `user/.cargo/config.toml`'s [build]
# rustflags (env always wins over config) and the build ran inside `user/`; the
# programs are root-workspace members and this script cd's to the repo root, so
# cargo never looks in `user/` and that file is not read at all. Nothing else
# supplies them, which is why they are here rather than inherited.
#
# That is also a trap membership opened, and it is measured, not assumed. Before
# the repair `cargo build -p hello --target x86_64-unknown-none` from the repo
# root could not resolve the package at all, and from `user/` the nested
# workspace supplied the flags through its own config. Now the root resolves it,
# and root `.cargo/config.toml` sets rustflags only for `x86_64-unknown-uefi`, so
# a manual root-cwd build compiles with none of the three flags: measured at
# 168665e it produced an 8096-byte hello (`405100b7cc7e8b76…`) where this script
# produces the committed blob. It does not go undetected -- the drift gate compares
# the committed blob against a build this script's own flags produced, so a foreign
# ELF in `target/` reads as Stale rather than as a match.
#
# `user/Cargo.toml`, `user/.cargo/config.toml` and `user/Cargo.lock` survive the
# repair as leftovers of the nested workspace and are inert in the ways that
# matter: every table in `user/Cargo.toml` is duplicated by the root manifest
# (`version`, `edition`, `license`, `panic = "abort"` for both profiles); its
# `unsafe_op_in_unsafe_fn = "deny"` was never active, because no member opted in
# with `lints.workspace = true`, before or after; `user/.cargo/config.toml` is read
# only for a cwd under `user/`, which cannot build -- cargo calls that manifest
# virtual with no members, so `-p hello` there matches nothing; and `user/Cargo.lock`
# is not consulted, because the root lock covers all 36 packages now. Deleting any
# of the three would move no artifact byte and would erase the shape of what the
# repair replaced, so all three are kept and named here. Beware what that costs: a
# `cargo metadata` run *inside* `user/` treats the manifest as a memberless
# workspace and rewrites its lock down to a three-line stub -- measured, and
# restored from HEAD afterwards.
#
# Measured across checkouts (2026-09-23; artifacts/qoder-integ-20260922/
# p2-identity-after-rebuild.txt vs p2-identity-crosspath.txt): a clean build at
# a second absolute path produced byte-identical kernel/embedded blobs (23/23),
# kernel EFI and disk image, the gate inside that second checkout compared the
# committed blobs against its own fresh build and passed, and cargo passed
# identical `-C metadata` values at both paths. That reading was scoped to the
# tree it was taken on, and it stopped holding here: `user/schedtask/Cargo.toml`
# links aios-decision-contracts at ../../system/decision-engine/contracts, which
# is outside the `user/` workspace's own member set, so the same source built at
# two paths produced two different schedtask blobs at 168665e (`f75dae56e22ec3de…`
# and `38e2a52c3e74c26f…`) while the other 22 programs stayed identical. What
# identity does NOT span is the host toolchain: the kernel EFI embeds the
# crates.io registry paths of the Cargo home that built it, so certifying a
# release still means naming one toolchain location, and the practical
# convention is one canonical build path plus one Cargo home per
# certification.
#
# Both build sites -- this script and xtask::provenance::ensure_fresh_userspace
# -- must keep the same flags and the same remap root-relative form: the env var
# is the only thing that sets these flags now, so changing one site alone makes
# the gate's reference build and the committed blob drift on flags alone.
#
# An earlier version of this comment, carried in from Workbuddy's lane, claimed a
# second and *unfixable* cause: that Cargo's per-path-dependency StableCrateId
# hash makes the blobs checkout-relative "no matter what", so only a canonical
# build path works. That claim was wrong, and the fix that disproves it is in the
# root Cargo.toml. The hash is not sensitive to a dependency's path when the
# crate is a workspace *member*: membership is what put `../../system/...` in the
# stable crate id at all, because the nested `user/` workspace made a root member
# a foreign path dependency. Joining the 24 user crates to the root workspace
# removed the foreign dependency, so no canonical path is required. Measured
# 2026-10-07/08 at 168665e across three checkouts of one revision -- the canonical
# path plus two paths that had never held this tree -- the post-repair build
# reproduces the same schedtask (`6f7f4ae7ef5456b9…`, 110568 bytes), kernel EFI
# (`555d4afaf38c7427…`) and disk image (`e910fb7dd90fb2bf…`) at all three. So the
# second-path rebuild that comment said was owed is paid; this script's output no
# longer depends on where the checkout lives.
#
# What membership does cost: it re-identifies **all 23** embedded blobs, not just
# schedtask. Every user crate's stable crate id changed when it moved from the
# nested workspace to the root one, so every `-C metadata`, every CGU name and so
# every linked ELF moved with it. A refreshed tree therefore shows 23 changed
# files under kernel/embedded/, and each one rides into the kernel EFI via
# kernel/src/embedded.rs' include_bytes! and on into the disk image. An edit
# anywhere in the contracts crate still re-identifies kernel/embedded/schedtask,
# so `make userspace` remains part of the build-input scope of any contracts
# change, not an optional step. What still differs across hosts is the linker's
# producer string -- see docs/QODER_INTEGRATION_GRAPH_20261001.md §13, which is
# why this lane rebuilds and commits them rather than trusting a copy.
export CARGO_BUILD_RUSTFLAGS="-C panic=abort -C relocation-model=static -C opt-level=3 --remap-path-prefix=${ROOT}=/aios"

# Stage E6b: the thread_smoke guest program is not committed as a blob. It is
# built and installed only when AIOS_THREAD_SMOKE=1, as the CI guest job sets.
# Installed, it is an untracked kernel/embedded/thread_smoke, which the embedded
# inventory of tests/robot-stability refuses; delete it before running those.
# Without it the kernel's thread.* cases SKIP ("thread_smoke not embedded").
THREAD_SMOKE_PKG=""
THREAD_SMOKE_ELF=""
if [ "${AIOS_THREAD_SMOKE:-0}" = 1 ]; then
    THREAD_SMOKE_PKG="-p thread_smoke"
    THREAD_SMOKE_ELF="thread_smoke"
fi

cargo build \
    -p bad_kernel_read \
    -p bad_kernel_write \
    -p bad_pointer \
    -p bad_pointer_write \
    -p bad_syscall \
    -p badcap \
    -p bus_pub \
    -p bus_registry \
    -p bus_sub \
    -p m1_ai_worker \
    -p m1_rt_ctrl \
    -p m2_llm_worker \
    -p llm_bridge \
    -p world_projector \
    -p aios-bus \
    -p aios-gguf \
    -p divide_by_zero \
    -p echo \
    -p entry_gprs \
    -p hello \
    -p invalid_opcode \
    -p irq_probe \
    -p noncanonical_pointer \
    -p nx_execution \
    -p primes \
    -p imgfilter \
    -p privileged_instruction \
    -p ro_text_write \
    -p schedtask \
    -p syscall_bad_rsp \
    -p syscall_null \
    -p syscall_ro_write \
    -p syscall_safe \
    -p syscall_second_page \
    -p syscall_unmapped \
    $THREAD_SMOKE_PKG \
    -p userlib \
    --target x86_64-unknown-none --release --target-dir "$TARGET_DIR"

OUT="$TARGET_DIR/x86_64-unknown-none/release"
for p in hello irq_probe primes echo entry_gprs badcap bus_pub bus_registry bus_sub m1_ai_worker m1_rt_ctrl m2_llm_worker llm_bridge world_projector bad_kernel_read bad_kernel_write bad_pointer bad_pointer_write bad_syscall privileged_instruction divide_by_zero invalid_opcode noncanonical_pointer nx_execution ro_text_write syscall_safe syscall_null syscall_unmapped syscall_second_page syscall_ro_write syscall_bad_rsp schedtask imgfilter $THREAD_SMOKE_ELF; do
    [ -f "$OUT/$p" ] || { echo "error: user/$p did not produce an ELF" >&2; exit 1; }
    if ! cmp -s "$OUT/$p" "$ROOT/kernel/embedded/$p"; then
        cp -f "$OUT/$p" "$ROOT/kernel/embedded/$p"
    fi
done

echo "userspace: installed hello irq_probe primes echo badcap schedtask imgfilter + fault injection tests into kernel/embedded"

# Opt-in SSE2 image of the same imgfilter source. The default target above is
# unchanged (x86_64-unknown-none, soft-float, SSE off). Rebuilding this ELF
# needs nightly rustc plus rust-src: a custom target json on rustc 1.99+ needs
# -Zjson-target-spec, and this triple has no prebuilt core (`-Zbuild-std`).
# targets/x86_64-aios-sse2.json enables +sse,+sse2 and drops
# rustc-abi=softfloat, so the float ABI matches the instructions. The kernel
# is never built with this spec.
#
# A normal build, including meow's remote-gate, does not have that toolchain.
# It keeps the checked-in blob. xtask refuses the blob unless its sha256 is
# SSE2_EMBEDDED_SHA256 in xtask/src/provenance.rs. Set AIOS_USER_SSE2=1 to
# rebuild, then update that constant in the same commit.
if [ "${AIOS_USER_SSE2:-}" = "1" ]; then
    SSE2_TARGET="$ROOT/targets/x86_64-aios-sse2.json"
    SSE2_DIR="$TARGET_DIR/user-sse2"
    cargo +nightly -Zjson-target-spec -Zbuild-std=core,compiler_builtins build -p imgfilter \
        --target "$SSE2_TARGET" --release --target-dir "$SSE2_DIR"
    SSE2_BIN="$SSE2_DIR/x86_64-aios-sse2/release/imgfilter"
    [ -f "$SSE2_BIN" ] || { echo "error: SSE2 imgfilter did not produce an ELF" >&2; exit 1; }
    cp -f "$SSE2_BIN" "$ROOT/kernel/embedded/imgfilter_sse2"
    echo "userspace: installed imgfilter_sse2 (SSE2 target)"
else
    echo "userspace: keeping checked-in imgfilter_sse2 (set AIOS_USER_SSE2=1 to rebuild)"
fi
