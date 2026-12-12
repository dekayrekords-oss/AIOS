# AIOS Architecture

Status: **Phase 0 shipped; Phase 1a (manifest boot) + 1b (memory DB/allocator) + 1c (interactive shell) proven on QEMU**

## Design Principles

1. **Microkernel trajectory**: minimal privileged core; drivers and services run
   outside the kernel as isolated processes. Phase 0-2 runs a single
   (boot-loaded, UEFI-world) kernel that exhibits the full hardware manifest
   path, not yet process isolation.
2. **Rust-first**: kernel, drivers, and userspace are Rust. Stable channel
   only. Where unsafe is unavoidable (port I/O, UEFI protocols), it is wrapped
   in a small trusted seam with a safety contract.
3. **Architecture isolation**: all hardware-dependent code lives behind the
   `Architecture` trait (`kernel/src/arch/`). Generic kernel logic (manifest,
   discovery, logs) calls it; switching targets means implementing the trait,
   not rewriting the kernel.
4. **Determinism and accountability drive the security story**: see
   SECURITY_MODEL.md — every privileged action carries a validated capability
   on an auditable ledger.
5. **Everything has an owner and a milestone** (AGENT_OWNERSHIP.md, ROADMAP.md).

## Runtime Topology (current phase)

```
 QEMU (x86_64, TC nographic)
   └─ OVMF (UEFI firmware, code.fd)
        └─ BOOTX64.EFI (= aios-kernel.efi, PE32+ EFI application)
             ├─ serial:  COM1 @0x3F8, 115200 8N1
             ├─ memory:  UEFI memory map (read-only)
             ├─ cpu:     CPUID via stdarch __cpuid
             ├─ pci:     CF8/CFC config access, recursive bus scan
             └─ virtio:  special class detection during PCI scan
```

The kernel runs in the UEFI boot universe (Boot Services active, identity
mapping) — see ADR-0001/ADR-0002.

## Kernel Module Map

| Path                              | Responsibility                                        |
|-----------------------------------|-------------------------------------------------------|
| `kernel/src/main.rs`              | `#[entry] efi_main`, orchestration, manifest print   |
| `kernel/src/arch/mod.rs`          | `Architecture` trait (uniform interface)             |
| `kernel/src/arch/x86_64/`         | isas: CPUID, COM1 UART, PCI CF8/CFC, NOP-fallback   |
| `kernel/src/arch/aarch64.rs`      | placeholder (UEFI SerialI/O variant, future)          |
| `kernel/src/cpu.rs`               | CPUID decode (vendor, family/model, feature flags)   |
| `kernel/src/memory.rs`            | UEFI memory-map walk → regions + totals              |
| `kernel/src/hardware/pci.rs`      | recursive bus/bridge scan, vendor/class naming, env  |
| `kernel/src/logger.rs`            | `log` crate plumbing → serial                         |
| `kernel/src/panic.rs`             | panic handler: line/column → serial                  |
| `kernel/src/serial.rs`            | UART abstraций (x86_64 COM1 impl)                    |

The VMs 1-2 scope is: architecture name, CPU ID/features, memory summary, PCI
bus map, and VirtIO device presence — the "hardware manifest."

## Hardware Manifest

Emitted over serial when the kernel boots:

```
AIOS Kernel
Architecture: x86_64
CPU: <vendor-model-family features>
Memory: <region table + usable/reserved totals MiB>
PCI: <bus addr class vendor device [desc]>
VirtIO: <detected virtio devices>
Hardware discovery complete.
```

GAUNTLET_STATUS.md records the exact pass/fail proof state of each line.

## Manifest to the Built Milestone

- **Phase 0** (this file's changes are < contained>): toolchain, OVMF/QEMU,
  boot disk tooling, kernel that emits the manifest.
- **Phase 1** (interactive shell, real console; 🟢): kernel parks in an
  interactive `aios> ` REPL after the manifest (serial RX, command echo,
  `help/info/mem/memdb/mm/pci/virtio/manifest/reboot`); memory descriptor DB +
  first-fit frame-allocator skeleton keep the boot-phase record alive for the
  next milestone. CANNED plans: real vesa console, simple block driver,
  binary loader + ELF runtime probe, userspace with `exec`.
- **Phase 2** (first services): kernel exposes a syscall ABI, IPC, and process
  model; the shell is a real task. Security gates (capabilities) start here.
- **Phase 3+**: ExitBootServices handover, interrupts, page tables, scheduler,
  drivers in userspace, packages, desktop, AI services per ROADMAP.md.

## Service Architecture Preview (phase 2→)

Topology builds on this milestone's foundations: drivers/services are separate
processes communicating over kernel-managed channels; the kernel enforces
capability transfers rather than identity trust (see SECURITY_MODEL.md).

## C ABI Compatibility (later)

Phases 7-10 will pair with `compatibility/` to run AHICI binaries. The manifest
path today doesn't expose a C ABI; that's intentionally deferred behind the
syscall boundary that phase 2 introduces.