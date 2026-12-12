# AIOS Roadmap

Milestones below follow the Gauntlet prompt's 24 phases. Each line states the
milestone gate, the owning agent(s) per AGENT_OWNERSHIP.md, and the current
status. Status legend: 🔴 not started · 🟡 in progress · 🟢 shipped/[BOOT]/proved.

> Phase numbering is from the Gauntlet spec. Phase 0 is the pre-reqs of this
> repository itself (toolchain, layout, CI skeleton) rather than a runtime phase.

## Phase 0 — Foundation

| Phase | Milestone gate | Owner(s) | Status |
|-------|---------------|----------|--------|
| 0 | Rust toolchain (stable, UEFI target), QEMU/OVMF built from source, empty OS repo with workspace + CI skeleton, this roadmap | kernel-core supervisor | 🟢 (toolchain, repo, docs); 🟢 QEMU 10.0.12 + OVMF; 🟢 CI config (to GitHub) |

## Phase 1 — Boot & exist

- **1a** Kernel boots, serial console emits a manifest: `Architecture`, `CPU:`,
  `Memory:` (UEFI map), `PCI:`, device class enumeration → owning `kernel-core` /
  `arch-x86_64` / `ao-memory` / `ao-pci` / `ao-virtio`. — 🟢 **proven on QEMU**
  (`target/boot.log` ends with "Hardware discovery complete."); CI job written
  but not yet run on GitHub Actions.
- **1b** NOP loop holds the CPU alive after the manifest — superseded by 1c's
  REPL as the boot-phase "hold". EDN `streams` atom enumerated; kernel memory
  descriptor DB (`memory::MemoryDb`) captured once from the UEFI map; simple
  physical allocator skeleton (`mm::FrameAlloc`: first-fit bitmap over the
  merged usable regions, bitmap in UEFI pool, first MiB excluded). — 🟢
- **1c** Interactive shell on serial (`aios> `: command echo, `help`, `info`,
  `cpu`, `mem`, `memdb`, `mm`/`alloc`/`free`, `pci`, `virtio`, `manifest`,
  `reboot`, `shutdown`); no-heap line reader + tokenizer. — 🟢
  (`scripts/console-test.sh` drives it over a QEMU pty when a person runs it, not from CI — no job in `.github/workflows/ci.yml` names it — and at `fd8f6d7` its prompt assert matched boot bytes because the REPL was unreachable; `f048064` put a `return` at the end of the battery so `shell::run` is reached, and `c3d5a76` rewrote the assert so the banner cannot satisfy it, after which the shipped leg reads 24 verdict rows and 0 refused (§26.2–§26.6, §27.2 and §27.4 of [QODER_INTEGRATION_GRAPH_20261001.md](QODER_INTEGRATION_GRAPH_20261001.md) carry each reading at the revision it measured).)

## Phase 2 — Userspace minimum

- Exec-style user programs: binary loader + ELF `.runtime` format declared;
  `exec`/`wait` user-facing; shell drives processes; syscall ABI v1;
  process isolation (kernel-enforced); first capability checks for
  CLI/user-defined verbs (begins SECURITY_MODEL enforcement);
  UITest-enabled CLI tests. Owners: `ao-userspace`, `ao-shell`, `ao-root-caps`.

## Phase 3 — Kernel takes ownership

- ExitBootServices handover, interrupts (GDT/IDT), page tables, real allocator
  + heap, scheduler, HPET/IRQ routing, serial console stays. Supersedes
  ADR-0001/ADR-0002 (ADR-0005). Owners: `kernel-core`, `arch-x86_64`, `ao-memory`.

## Phase 4 — VFS & storage

- VFS core, FAT32 read/write over the IDE/virtio-blk driver, mountpoints,
  block layer. Owners: `ao-file`, `ao-storage`.

## Phase 5 — Drivers as userspace services

- Driver framework, service started for serial/ide/virtio net, capability-Axis
  for driver access, audit journey starts (receipts on driver ops).
  Owners: `ao-storage`, `ao-virtio`, `ao-serio`, `ao-root-caps`, `ao-audit`.

## Phase 6 — Networking

- virtio-net + DHCP + IPv4 + UDP/TCP, loopback, socket ABI. Owners: `ao-network`.

## Phase 7 — C ABI & legacy

- C ABI boundary (`*.c` surviving, `compatibility/`), running external C
  programs echo → on AHICI test cases. Owners: `ao-userspace`, `compatibility`.

## Phase 8 — Working de

- Minimal desktop + terminal emulator + window manager; memory budgeting
  per-app; session snapshot ledger live. Owners: `ao-gpu`, `ao-shell`,
  `ao-collab(limited)`, `ao-audit`.

## Phase 9 — compositor & device graphs

- Compositor subsystem; devices as ROS-style graph nodes; a driver registering
  as a "device" (Keyboard/pen) becomes pluggable. Owners: `ao-gpu`, `ao-pci`.

## Phase 10 — interactive debugger

- `tech-debug` mode: stepping, breakpoints, memory/registers, terminal
  hotkeys; run under QEMU GDB stub in later CI. Owners: `kernel-core`.

## Phase 11 — agent protocol v1

- Agent-to-OS session: request → capability check → action → receipt (ledger
  writes). Owners: `ao-ml`, `ao-root-caps`, `ao-audit`.

## Phase 12 — package manager

- Package format, signed manifest, repo server, `aios install/remove/upgrade`,
  rollback via snapshots. Owners: `ao-package`.

## Phase 13 — accounts & attestation

- Account registry, auth (user → session), SEV-SNP attestation for hardware
  trust. Owners: `ao-accounts`, `ao-hardsec`.

## Phase 14 — smart compositor UI

- Compositor renders app-defined blocks + ML features (layout from agent
  intent); snapshot chemistry preserved. Owners: `ao-gpu`, `ao-ml`.

## Phase 15 — kernel-based persistence

- Apps checkpoint/restore: kernel-snap home-dir/process trees, receipts
  compare. Owners: `ao-file`, `ao-audit`, `ao-memory`.

## Phase 16 — concurrency MVP

- Threads (kernel), async per-service model, debugger integrated for tracing.
  Owners: `kernel-core`, `arch-x86_64`.

## Phase 17 — auditing contract

- Receipts are first-class kernel citizen; every action produced a verifiable
  audit trail; `/admin` shows aggregated audit. Owners: `ao-audit`, `ao-gandva`.

## Phase 18 — multitenancy on GPU

- GPU fan-out/scheduling (Tensor/ML units), agent GPU budgets enforced by
  capability. Owners: `ao-ml`, `ao-gpu`, `ao-root-caps`.

## Phase 19 — technology reach: film playback (early AI taught)

- (Side-project; B-indexed demo) video decode/playback beats toolchain
  hurdles; kept as a stretch. Owners: `ao-file`, `ao-gpu`, `ao-ml`.

## Phase 20 — full agent parenting

- Humans delegate to agents: supervisor chain, approvals, parallel agents,
  agent-helat murder books. Owners: `ao-ml`, `ao-gandva`, `ao-audit`.

## Phase 21 — AI app store

- Curated store with signed receipts, permissions declared in package manifest.
  Owners: `ao-package`, `ao-apps`.

## Phase 22 — social collab

- Chat spaces bridging people/AI; sessions synced to NW, encrypted at rest;
  presence + collaborations. Owners: `ao-collab`, `ao-network`.

## Phase 23 — full network cabling

- Remote management, distributed ledger of receipts, multi-device fleet admin.
  Owners: `ao-gandva`, `ao-audit`, `ao-network`.

## Phase 24 — long-haul

- Power-loss resilient; kernel snapshots to storage; daily backups; battery
  awareness; resilience week (kill tests). Owners: `ao-file`, `ao-storage`,
  `ao-memory`, `ao-gandva`.

## Standing: test matrix

Every phase maintains its CI parallel: `make fmt`, `make lint`, `make test`;
the boot milestone's QEMU CI is the one `qemu` job in `.github/workflows/ci.yml`: `xtask test`,
`soak1 --count 3` and stub-QEMU harness self-tests, over `-serial file:`/stdio
(`xtask/src/qemu.rs:451-459`); `scripts/console-test.sh`'s pty session is hand-run, not a CI job.

## Sequence note

Phases are a guide, not a straitjacket; the supervisor may run them staged or
in parallel when agent scopes don't overlap (e.g. ao-gpu planning during
ao-network implementation). Any deviation deletes age of this table and
records a justification in GAUNTLET_STATUS.md.