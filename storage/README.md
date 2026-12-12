# storage — Phase 4 block layer + VFS + FAT32 (salvage crate set)

Owned by the storage/VFS agent (Agent F). These three crates are **intentionally
standalone** (each declares `[workspace]` so it is NOT a member of the root
AIOS workspace). They compile `#![no_std]` + `alloc` for kernel use, but build
and `cargo test` as ordinary host crates on macOS/Linux. Nothing here is wired
into the boot path, page tables, scheduler, IPC, or syscalls — landing into the
kernel happens only after Gates A–E (per the master plan).

## What exists (inventory)

| Crate | Path | Maturity | Notes |
|-------|------|----------|-------|
| `aios-storage-block` | `storage/block` | **Real** | `BlockDevice` trait, MBR parser, GPT GUIDs, `PartitionSlice`, in-memory test double. |
| `aios-vfs` | `storage/vfs` | **Real** | `Path`, `FileSystem` trait, `MountTable`, `MemFs` reference impl. |
| `aios-fatfs` | `storage/fatfs` | **Real (FAT32 only)** | Full FAT32 read+write over `BlockDevice`. 8.3 names, no LFN/timestamps. |

## What is MISSING (gaps / risks)

- **No hardware drivers.** `drivers/` contains only a README; there is no
  `drivers/storage`, no IDE (`pio_ata`) and no `virtio-blk` implementation. The
  `BlockDevice` trait is the seam — drivers would just implement it — but no
  driver exists yet. This is the biggest risk: the stack is unverifiable on
  real hardware without one.
- **FAT12/16 not implemented.** Only FAT32 read/write exists. A FAT12/16 BPB
  recognizer / formatter is absent; the hand-built in-memory FS tests use FAT32.
- **No long filenames (LFN), no timestamps** (deferred to Phase 6 per ADR-0007).
- **Directory removal unsupported** — `remove()` rejects directories
  (`VfsError::IsDir`); only files are deletable.

## Traits defined

```rust
// aios-storage-block
pub trait BlockDevice: Send {
    fn info(&self) -> BlockInfo;                       // { sector_size, sector_count }
    fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), BlockError>;
    fn write_sector(&mut self, lba: u64, data: &[u8]) -> Result<(), BlockError>;
    fn read(&mut self, start: u64, buf: &mut [u8]) -> Result<(), BlockError>;   // convenience
    fn write(&mut self, start: u64, buf: &[u8]) -> Result<(), BlockError>;      // convenience
}

// aios-vfs
pub trait FileSystem: Send {
    fn stat(&mut self, path: &Path) -> Result<Stat, VfsError>;
    fn open(&mut self, path: &Path, flags: OpenFlags) -> Result<Handle, VfsError>;
    fn read(&mut self, handle: Handle, buf: &mut [u8]) -> Result<usize, VfsError>;
    fn write(&mut self, handle: Handle, buf: &[u8]) -> Result<usize, VfsError>;
    fn seek(&mut self, handle: Handle, pos: SeekFrom) -> Result<u64, VfsError>;
    fn close(&mut self, handle: Handle);
    fn create_dir(&mut self, path: &Path) -> Result<(), VfsError>;
    fn read_dir(&mut self, path: &Path) -> Result<Vec<DirEntry>, VfsError>;
    fn remove(&mut self, path: &Path) -> Result<(), VfsError>;
}
```

`Path` is a normalized absolute path (no `std::path` dependency); `MountTable`
maps mount points to `Box<dyn FileSystem>` and owns the system-wide handle space.

## Host test fixtures

- `MemoryBlock` — `Vec<u8>`-backed `BlockDevice` (zero-filled, supports
  read-only mode). Constructed via `MemoryBlock::sized(sectors, 512)` or
  `MemoryBlock::new(vec, sector_size)`.
- `PartitionSlice` — wraps a `BoxBlockDevice` and presents one partition with
  relative LBAs.
- FAT32 `format(spc, cluster_count)` helper (in `aios-fatfs` tests) — builds a
  valid in-memory FAT32 superfloppy / MBR-partitioned volume.

## Verification (host, no QEMU)

```
storage/block: cargo test  -> 7 passed
storage/vfs:   cargo test  -> 9 passed
storage/fatfs: cargo test  -> 10 passed
TOTAL: 26 passed; `cargo build --lib` clean (no_std, no kernel deps)
```

Run each crate's tests with `cargo test` from its directory. Each crate is a
self-contained package; do not add them to the root workspace members.
