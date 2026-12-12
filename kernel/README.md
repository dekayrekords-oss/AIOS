# AIOS kernel

Freestanding, `no_std` kernel for the initial Phase 0-2 milestone:
boot on x86_64 UEFI in QEMU, log to the COM1 serial console, discover CPU and
memory from UEFI data, enumerate PCI, and print a structured hardware manifest.

Boot strategy (see `docs/decisions/ADR-0001-boot-strategy.md`): the kernel is
built as a freestanding UEFI application for the `x86_64-unknown-uefi` target
and booted directly by OVMF from `\EFI\BOOT\BOOTX64.EFI` on a FAT image.
No global allocator is used yet (see ADR-0002); firmware boot services provide
all dynamic data (the UEFI memory map).

## Layout

```
kernel/
├── src/
│   ├── main.rs               UEFI entry point
│   ├── arch.rs               Architecture trait (arch isolation)
│   ├── arch/
│   │   └── x86_64/
│   │       ├── mod.rs        x86_64 architecture initialization
│   │       ├── cpu.rs        CPUID discovery
│   │       ├── serial.rs     COM1 serial console
│   │       └── pci.rs        PCI configuration-space access (port I/O)
│   ├── cpu.rs                CPU discovery -> structured CpuInfo
│   ├── memory.rs             UEFI memory map -> MemorySummary
│   ├── logger.rs             log crate facade -> COM1
│   ├── panic.rs              panic handler -> COM1
│   └── hardware/
│       ├── mod.rs            HardwareManifest root
│       └── pci.rs            generic PCI enumeration + VirtIO detection
```

Everything above the architecture layer is architecture-neutral; x86-specific
assumptions live under `arch/x86_64/`.