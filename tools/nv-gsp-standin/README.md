# nv-gsp-standin — a QEMU stand-in for an NVIDIA GA102 GSP-RM

A small QEMU device that emulates just enough of a GA102's GSP-RM for the AIOS
GPU-9 steps 4, 5, 6, 9 and 10 to be tested with no real card: the NV_PGSP
register window, a DMA-backed command/status message-queue pair, the GMCAPI
handshake, the RM RPC object chain, the GSP event path, one compute channel's
submit path, and one MSI-X vector. Design:
`docs/plans/GPU9_GSP_BRINGUP.md` §9 (GPU-9 stand-in, approved 2026-12-09).

## Files

| File | What |
|---|---|
| `nv_gsp_standin.c` | the device source, as it goes into `hw/misc/` |

The QEMU build wiring (this device **and** `amd-gfx-standin`) is the one
combined patch `tools/qemu-standin/qemu-standin.patch`; there is no
per-device patch for this one, because one patch and one build script carry
both stand-ins.

## Licence — GPL-2.0, and why it never reaches AIOS

QEMU is GPL-2.0, so a device built into it is part of a GPL-2.0 combined work.
The source carries `SPDX-License-Identifier: GPL-2.0-only`. The device is
never linked into, compiled into, or shipped with the AIOS kernel or any other
AIOS artifact: what the guest consumes is register semantics (BAR0 NV_PGSP
window, queue head/tail, MSI-X), which are hardware facts, not code. For that
reason there is no `THIRD_PARTY_NOTICES.md` entry — nothing third-party is
redistributed by the AIOS tree, and this is our own code licensed to match its
build environment.

## Build it

```sh
scripts/build-qemu-amdgpu-standin.sh [out-dir]   # default $TMPDIR/aios-qemu-standin
```

(the script keeps its GPU-7 name; it now builds both stand-ins.) Then:

```sh
QEMU=<out-dir>/bin/qemu-system-x86_64 cargo run --manifest-path xtask/Cargo.toml -- \
    test --machine gpu-sim-nv
```

Stock QEMU rejects `-device nv-gsp-standin`, which is the signal that this
profile cannot run there.

## The device

PCI function `1b36:0016`, class "other". `docs/specs/pci-ids.rst` in the
pinned QEMU 11.1.4 tree assigns `1b36:0001..0014` and then reserves everything
else, so `0015` (amd-gfx-standin) and `0016` are the next unassigned ids. It is
not an NVIDIA vendor id and not class `0x0300`, so `gpu.nvidia_identify` still
skips it.

**BAR0 (2 MiB)** is the NV_PGSP window at its real BAR0-relative offsets:
`FALCON_MAILBOX0 0x110040`, `FALCON_MAILBOX1 0x110044`, `FALCON_ENGINE
0x1103c0` (bit 0 = RESET, reads clear), `FBIF_BASE 0x110600`, `MAILBOX(i)
0x110804 + i*4`, and `QUEUE_HEAD(i) 0x110c00 + i*8` with `QUEUE_TAIL(i) =
QUEUE_HEAD(i) + 4`. **The tail offset is an ASSUMPTION** — the published GA102
`dev_gsp.h` has only `QUEUE_HEAD`, so see `docs/plans/GPU9_GSP_BRINGUP.md` §9.
Queue 0 is the command queue (the CPU writes `QUEUE_HEAD(0)`, the device writes
`QUEUE_TAIL(0)`); queue 1 is the status queue (the device writes
`QUEUE_HEAD(1)`, the CPU writes `QUEUE_TAIL(1)`).

**BAR1 (4 KiB) is a stand-in-only control window and is NOT a real NVIDIA
register.** On hardware the queue base addresses reach the GSP through the
FWSEC/WPR2 boot the stand-in skips, so the guest hands them over explicitly:

| Offset | Register |
|---|---|
| `0x00`/`0x04` | command-queue base PA (lo/hi) |
| `0x08`/`0x0c` | status-queue base PA (lo/hi) |
| `0x10`/`0x14` | command/status queue size in bytes |
| `0x18` | `STATUS` (read-only): `ARMED`, `BAD_QUEUE_HEADER`, `BAD_MESSAGE`, `DMA_ERROR`, `RPC_REFUSED`, `UNSUPPORTED_FUNCTION`, `RX_FULL` |
| `0x1c` | `LAST_FUNCTION` (read-only) |
| `0x20` | `SEQ` — command messages processed (read-only) |
| `0x24` | `DOORBELL` — write 1 to process every pending command message |
| `0x28` | `IRQ_COUNT` — MSI-X notifications raised (read-only) |
| `0x2c` | `EVENT_DOORBELL` — write 1/2/3 to post one `POST_EVENT` / `RC_TRIGGERED` / `OS_ERROR_LOG` |
| `0x30` | `EVENT_COUNT` (read-only) |

The MSI-X table is at `BAR1+0xfe0` and the PBA at `BAR1+0xff0`; there is
exactly one vector.

On a doorbell the device DMA-reads the 32-byte msgq header the driver wrote at
each queue base and validates it the way `msgqRxLink` does (version major 2,
`entryOff` inside the ring, `msgCount` agreeing with the arithmetic). It then
fetches every pending command element with `pci_dma_read`, answers each one
into the status queue with `pci_dma_write`, publishes `QUEUE_TAIL(0)` and
`QUEUE_HEAD(1)`, and raises MSI-X vector 0 once for the batch.

**RPC behaviour.** The GMCAPI handshake `GMCAPI_CMD_GSP_INIT` (`0x00010001`) is
accepted once; a second one is refused. `GSP_RM_ALLOC` (103) enforces the chain
`NV01_ROOT_CLIENT 0x41` → `NV01_DEVICE_0 0x80` → `NV20_SUBDEVICE_0 0x2080` →
`AMPERE_COMPUTE_A 0xC6C0`, each parented to the handle the previous step
created; `FREE` (10) is last-allocated-first and parent-matched; `GSP_RM_CONTROL`
(76) is whitelisted and minimal; `NOP` (0) answers `NV_OK`. Every other
function — **including the legacy `SET_GUEST_SYSTEM_INFO` (1) and `ALLOC_ROOT`
(2)** — is refused with `NV_ERR_INVALID_ARGUMENT`, because the real GSP-RM on a
GA102 never accepts them and a stand-in that did would let a guest test pass on
a path meow's card refuses.

**Two stand-in conventions, both labelled in the source.** GMCAPI has no status
word of its own, so a refusal travels in the header's `union` field (offset 16)
as the `nvstatuscodes` value. And the root-client allocation's `hParent` is not
checked, because on hardware it names the RM root handle the stand-in does not
model; every later step's parent is checked.

**Events** are RM RPC messages whose `function` field *is* the event number
(`POST_EVENT 0x1003`, `RC_TRIGGERED 0x1004`, `OS_ERROR_LOG 0x1006`), with the
event body after the 32-byte RPC header, exactly as `kernel/src/gpu/nvidia/events.rs`
decodes them.

**The compute channel (step 9's stand-in half).** One channel, one submitted
no-op. The guest programs the channel in the same control window:

| Offset | Register |
|---|---|
| `0x38` | `CHANNEL_HANDLE` — the compute object the push buffer is for |
| `0x3c`/`0x40` | push-buffer base PA (lo/hi) |
| `0x44` | push-buffer size in bytes (non-zero, a multiple of 4, at most 64 KiB) |
| `0x48` | `CHANNEL_DOORBELL` — write 1 to fetch the push buffer and execute it |
| `0x4c` | `FENCE_VALUE` — the word a `NOTIFY` writes |
| `0x50`..`0x68` | read-only per submit: `METHODS`, `NOOPS`, `NOTIFY_ADDR` (lo/hi), `NOTIFY_COUNT`, `QMD_VERSION`; cumulative: `COMPLETIONS` |
| `0x6c` | `CHANNEL_CLEAR` — write 1 to clear the five channel status bits, and only those |

A doorbell is refused (`STATUS_NO_CHANNEL`) unless `CHANNEL_HANDLE` names a live
`AMPERE_COMPUTE_A` object, so the channel can only exist after the handshake and
the whole object chain. The device then DMA-reads the push buffer and executes
the method stream, mirroring `kernel/src/gpu/nvidia/submit.rs` exactly: the
NV906F incrementing header (`class/cl906f.h`: opcode 1 in 31:29, data-word
count in 28:16, subchannel in 15:13, method in dwords in 11:0) on subchannel 1
(`SUBC_NVC6C0`, `nv_push.h:87`), and the eight `NVC6C0` methods the exit test
needs (`class/clc6c0.h`), each with one 32-bit data word. `SET_QMD_VERSION` must
be followed by a `CHECK_QMD_VERSION` that agrees with it; `SET_NOTIFY_A` +
`SET_NOTIFY_B` name the 40-bit notify address; a `NOTIFY` writes the fence word
and, for `TYPE_WRITE_THEN_AWAKEN`, raises MSI-X vector 0. A refused stream stops
where it was refused, so a refusal can never reach a later `NOTIFY`, and a
refusal raises no interrupt: `STATUS_BAD_PUSH`, `STATUS_UNSUPPORTED_METHOD`,
`STATUS_QMD_VERSION_MISMATCH`, `STATUS_NOTIFY_UNSET` and `STATUS_NO_CHANNEL`
carry it instead. The channel bits are sticky, so one submit's refusal is
still visible after the next one starts; `CHANNEL_CLEAR` clears exactly those
five, which is what lets a guest test prove each refusal on its own. Every other
opcode is refused on purpose: `cl906f.h`
publishes no field layout for `NON_INC`, `IMMD`'s data is only 13 bits wide
while every modelled method takes a full word, and there is one segment for
`END_PB_SEGMENT` to end.

**Two more stand-in conventions, both labelled in the source.** What a `NOTIFY`
writes is one: the headers publish the notify address and the type, never the
payload, so the device writes the guest's `FENCE_VALUE`, which is what lets a
test prove the write happened. The channel doorbell is the other: which BAR
aperture carries a compute doorbell on a GA102 is unverified (plan §9,
step 11), so it lives in this control window and guesses no aperture.

Deliberately not emulated: FWSEC/WPR2 boot, the GSP firmware, any real compute
(no QMD is read, no shader runs, no work is scheduled), and the legacy vGPU RPC
path.
