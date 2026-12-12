.PHONY: all userspace kernel disk image qemu fmt fmt-harness lint lint-harness \
        test test-live test-hygiene test-qemu test-stress test-soak1 test-matrix \
        soak25 cleanup preflight preflight-prune acceptance m1-hw-check clean

all: disk

# Tool locations. Override on the command line or in the environment; nothing
# host-specific is baked in. QEMU is found via $QEMU, then PATH, then
# $QEMU_FALLBACK, then $(AIOS_TOOLS)/bin (see xtask/src/qemu.rs).
AIOS_TOOLS ?= $(HOME)/aios-tools
QEMU_BIN ?= $(AIOS_TOOLS)/bin

# Serialization. Two concurrent TCG + OVMF boots stall in the firmware and
# never boot (see "Concurrency" in tests/README.md), so the harness serializes
# itself: every QEMU-driving xtask command takes /tmp/aios-qemu-lock before it
# builds, prepares its run directory, or spawns a guest, and releases it when
# the command finishes.
#
# DO NOT pre-create that directory here. Since Gate 2 the harness is the lock
# owner; a wrapper that does `mkdir /tmp/aios-qemu-lock` first makes the
# harness wait for a lock that will never be released -- `make test-qemu`
# self-deadlocks and dies with "could not acquire QEMU lock ... within
# <timeout>s". To clear a genuinely stuck lock use `make cleanup` plus
# `cargo run --release --manifest-path xtask/Cargo.toml -- cleanup --release-lock`.
QEMU_LOCK ?= /tmp/aios-qemu-lock

##
# Build automation (Phases 0-2).
# Requires stable Rust with the x86_64-unknown-uefi and x86_64-unknown-none
# targets installed.
##

# Build the freestanding user programs into kernel/embedded/ (the ELF loader
# memory in kernel/src/embedded.rs ships them inside the kernel image).
userspace:
	./scripts/build-user.sh

kernel: userspace
	./scripts/build.sh

disk image: kernel
	./scripts/mkdisk.sh

qemu: disk
	./scripts/qemu.sh

# Repo-wide formatting. `cargo fmt --all -- --check` is clean at this revision
# (measured at 0731420: rc 0, no "Diff in" lines; retained in
# artifacts/qoder-combined-20260920/m6-verify-a-logs/make-fmt.log). The blame
# this comment carried was wrong twice over: the drift was 27 diffs in
# xtask/src with kernel/ at zero, and `831219c` took that drift. `make
# fmt-harness` stays as the narrower gate for the crates this lane owns.
fmt:
	cargo fmt --all -- --check

fmt-harness:
	cargo fmt -p xtask -p aios-mkdisk -- --check

# `make lint` also lints kernel/, and its count is a per-revision measurement,
# not a constant: 169 (88 clippy + 81 rustc) at `aa0caa3`, 215 (108 + 107) at
# `168665e`, both by emitting site under the pinned rustc/clippy 1.98.0.
# r3-stage/kernel-clippy-census.py returns 88/81 at `aa0caa3` -- the split
# artifacts/qoder-combined-20260920/m9-lintkinds.sh priced there and cannot
# re-price now (it aborts on modified tracked files, reads Linux-only host
# fields) -- so the +46 is source growth, not toolchain drift. Its per-lint
# breakdown, the 214 that this lane's ps2kbd `collapsible_match` fix leaves,
# and the fact that these are pre-existing rather than newly earned, are in
# docs/MASTER_PLAN.md. They are also not free to fix: a line-count change
# under kernel/ moves core::panic::Location, re-identifying disk_image_sha256
# and kernel_efi_sha256, so a kernel cleanup costs a rebuild and a re-mint.
# `make lint-harness` was red at `aa0caa3`: 116 sites folding to 70 unique
# edits in `xtask` -- 24 of them one doc-comment indentation lint in
# acceptance.rs, 13 in files this crate `#[path]`-includes rather than owns --
# plus 6 sites in four library crates no leg named at all. All of them are
# fixed at this head: the four crates have their own leg below, and
# `-A clippy::result_unit_err` is gone from every leg because the unfiltered
# census found zero sites for it in every crate (it hid nothing, and would have
# hidden a future `Result<T, ()>`). QODER_LEDGER.md section 14 keeps the
# baseline tables; section 17 has the campaign and its per-site verdicts. The
# two kernel-owned sites that surface through `xtask`'s `#[path]` includes
# (`mm/shootdown.rs:109`, `sync_diag.rs:1035`) are reported by the kernel leg
# and stay out of this host harness's gate.
lint:
	cargo clippy -p aios-kernel --target x86_64-unknown-uefi --release -- -D warnings
	cargo clippy -p aios-mkdisk --release -- -D warnings
	cargo clippy -p xtask --release --all-targets -- -D warnings
	cargo clippy -p aios-storage-block -p aios-vfs -p aios-fatfs \
		-p aios-virtio-block -p aios-decision-contracts --release --all-targets -- -D warnings

# The part this branch owns, and the only part it can keep clean: the host
# tools plus the five library crates no other leg names.
lint-harness:
	cargo clippy -p aios-mkdisk --release -- -D warnings
	cargo clippy -p xtask --release --all-targets -- -D warnings
	cargo clippy -p aios-storage-block -p aios-vfs -p aios-fatfs \
		-p aios-virtio-block -p aios-decision-contracts --release --all-targets -- -D warnings

# Host tests: every std test harness in the workspace runs through
# `cargo xtask host-test`. It runs each suite as its own cargo run, parses that
# run's `test result:` lines, and fails unless the suite passed at least --min
# tests. Five bare `cargo test` lines are what this replaced: each exits 0 when
# *nothing* ran, so a crate whose suite goes empty shrank the green instead of
# breaking it. The xtask suite is still the one with real coverage (marker
# parsing, fatal lines, timeouts, duplicate names, artifact isolation, process
# reaping); the other five are now read by the same parser.
#
# `aios-mkdisk` is one of the six, so a broken helper crate still fails here.
# The UEFI kernel has no std test harness yet; kernel unit logic will gain a
# cfg(test) shim when it exits the UEFI world, and until then host-test's own
# suite asserts that every workspace member is either a gated suite or a named
# exemption, so a seventh crate cannot arrive ungated.
# Gate 1 (gate-hardening): `make test` must also build the kernel so a kernel
# compile error fails the host gate instead of surfacing later on a remote
# guest run. `build` runs userspace -> kernel -> disk image; a kernel compile
# error here aborts before host-test. No check-only subcommand exists in xtask,
# so `build` is the gate.
test:
	cargo run --release --manifest-path xtask/Cargo.toml -- build
	cargo run --release --manifest-path xtask/Cargo.toml -- host-test

# Live harness self-tests: the #[ignore]d tests that drive a *stub* QEMU
# through the real launch/monitor/terminate/reap path (unique run directories,
# stale-log rejection, incomplete-log rejection, artifact provenance). They
# need target/disk.img and OVMF but no real hypervisor, and they mutate $QEMU,
# so they must not run in parallel with anything else.
test-live: disk
	cargo test --release --manifest-path xtask/Cargo.toml -- \
		--ignored --test-threads=1

# Guest-behaviour proofs that need a real QEMU: one deliberately hung guest
# must fail, one slow-but-progressing guest must pass. See
# scripts/guest-behaviour-check.sh.
test-hygiene: disk
	PATH="$(QEMU_BIN):$$PATH" ./scripts/guest-behaviour-check.sh

# 25 sequential suite runs: the stability gate. Every run has to pass, no QEMU
# may survive any of them, and the lock must be free between them.
# SOAK_RUNS overrides the count.
SOAK_RUNS ?= 25
soak25: disk
	PATH="$(QEMU_BIN):$$PATH" ./scripts/soak-runs.sh $(SOAK_RUNS)

# QEMU suite. Serialized by the harness (see the lock note above), so no
# wrapper lock is taken here.
#
# No --timeout: the budget is derived by the harness (xtask/src/timeout.rs)
# from the test count, a per-test allowance and the vCPU count, and a progress
# aware inactivity clock kills only a guest that has stopped talking. The suite
# takes ~48s here, so the old flat 30s default -- and the `--timeout 60` this
# target used to pass -- were both wrong numbers to hard-code.
test-qemu: disk
	PATH="$(QEMU_BIN):$$PATH" \
		cargo run --release --manifest-path xtask/Cargo.toml -- test

# Boot soak: N isolated boots in sequence (default 10).
test-stress: disk
	PATH="$(QEMU_BIN):$$PATH" \
		cargo run --release --manifest-path xtask/Cargo.toml -- stress-boot --count 10

# One-vCPU soak: the same soak pinned to a single CPU. This is the profile CI
# can afford on every push; the wider ones live in test-matrix.
SOAK_COUNT ?= 10
test-soak1: disk
	PATH="$(QEMU_BIN):$$PATH" \
		cargo run --release --manifest-path xtask/Cargo.toml -- stress-boot \
			--count $(SOAK_COUNT) --smp 1

# CPU-count matrix: smp1, smp2, smp4, smp8 in that order.
test-matrix: disk
	PATH="$(QEMU_BIN):$$PATH" \
		cargo run --release --manifest-path xtask/Cargo.toml -- smp-matrix

# Report leftover runs and the QEMU processes that own them (`--kill` reaps).
cleanup:
	cargo run --release --manifest-path xtask/Cargo.toml -- cleanup

# Worktree/ref integrity preflight (CP1): classifies every registered worktree
# and exits 1 when a checked-out branch moved behind its checkout (or a
# worktree is uninspectable), so CI/tools can gate on it. Read-only.
# `prune` additionally deregisters stale temp-worktree paths.
preflight:
	cargo run --release --manifest-path xtask/Cargo.toml -- preflight

preflight-prune:
	git worktree prune
	cargo run --release --manifest-path xtask/Cargo.toml -- preflight

# Full C2 acceptance gate (CP5): build -> host suite -> profile matrix ->
# persistence -> bounded soak -> required coverage -> manifest. Fails rc=1 on
# any stage failure; requires OVMF_DIR (or AIOS_TOOLS discovery).
acceptance:
	cargo run --release --manifest-path xtask/Cargo.toml -- acceptance

# Validate a captured Tier 3A bare-metal serial log against Milestone 1
# functional and hardware jitter budgets (usage: make m1-hw-check LOG=path.log).
m1-hw-check:
	@test -n "$(LOG)" || (echo "usage: make m1-hw-check LOG=path/to/serial.log" >&2; exit 2)
	cargo run --release --manifest-path xtask/Cargo.toml -- m1-check "$(LOG)" --hw

# Run the Milestone 2 end-to-end coexistence gate (boots once with the
# generated read-only micro-GGUF fixture attached).
m2-check:
	cargo run --release --manifest-path xtask/Cargo.toml -- m2-check

# Re-apply the M2 gate and Tier 3A latency budgets to a captured serial log.
m2-hw-check:
	@test -n "$(LOG)" || (echo "usage: make m2-hw-check LOG=path/to/serial.log" >&2; exit 2)
	cargo run --release --manifest-path xtask/Cargo.toml -- m2-check "$(LOG)" --hw

# Run the Milestone 3 gate (boots once, --smp 4 by default). Until the
# M3-1..M3-6 guest tests emit `m3:` markers this prints SKIP, never PASS.
# Add SOAK=10 to follow the gate with a 10-minute bounded boot soak.
m3-check:
	cargo run --release --manifest-path xtask/Cargo.toml -- m3-check $(if $(SOAK),--soak $(SOAK),)

# Re-apply the M3 gate and Tier 3A hardware budgets to a captured serial log.
# Add MINUTES=10 to require that much soak evidence in the capture.
m3-hw-check:
	@test -n "$(LOG)" || (echo "usage: make m3-hw-check LOG=path/to/serial.log [MINUTES=10]" >&2; exit 2)
	cargo run --release --manifest-path xtask/Cargo.toml -- m3-check "$(LOG)" --hw $(if $(MINUTES),--soak $(MINUTES),)

clean:
	cargo clean
	# Not this workspace's output since the user programs joined the root
	# workspace: a checkout built before that still holds a nested `user/target`
	# that `cargo clean` cannot reach, and a stale ELF there reads as a fresh one.
	rm -rf user/target
	rm -f target/disk.img target/ovmf_vars.fd target/scratch.img
	rm -f target/host-test-summary.txt