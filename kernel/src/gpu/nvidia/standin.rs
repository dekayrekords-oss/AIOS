//! The QEMU stand-in's guest-facing contract (`tools/nv-gsp-standin`).
//!
//! Pure, `no_std`, no `crate::` dependencies and no allocator, so
//! `xtask/src/gpu_tests.rs` compiles this exact file through the tree's
//! `mod.rs`.
//!
//! The stand-in is our own QEMU device, not a real NVIDIA register set: BAR0
//! carries the real `NV_PGSP` offsets, while **BAR1 is a stand-in-only control
//! window** that does not exist on hardware. It exists because we skip the
//! FWSEC/WPR2 boot, which is how the queue base addresses reach a real GSP.
//! Every constant here mirrors `tools/nv-gsp-standin/nv_gsp_standin.c`; a change
//! on either side is a one-file edit on the other.

use super::identify::regs;

/// The stand-in's PCI id. `1b36` is Red Hat's QEMU range; `docs/specs/pci-ids.rst`
/// in the pinned QEMU 11.1.4 tree assigns `0001..0014` and reserves the rest, so
/// `0015` (amd-gfx-standin) and `0016` are the next free ids. Not an NVIDIA
/// vendor id and not class `0300`, so `gpu.nvidia_identify` still skips it.
pub const STANDIN_VENDOR: u16 = 0x1b36;
pub const STANDIN_DEVICE: u16 = 0x0016;

/// BAR0 is the `NV_PGSP` window and BAR1 the stand-in control window.
///
/// BAR0 has to cover the `NV_PGSP` block, which starts 1 MiB into the window
/// (`0x110000..0x113fff`), so 2 MiB is the smallest round size that holds the
/// registers the driver touches. A real GA102 exposes 16 MiB.
pub const BAR0_BYTES: u64 = 2 * 1024 * 1024;
pub const BAR1_BYTES: u64 = 4 * 1024;

/// What `FBIF_BASE` reads on the stand-in.
pub const FBIF_BASE_VALUE: u32 = 0x0000_1000;

/// `QUEUE_TAIL(i)` — **ASSUMPTION** (`docs/plans/GPU9_GSP_BRINGUP.md` §9).
///
/// The published GA102 `dev_gsp.h` has only `NV_PGSP_QUEUE_HEAD(i)`; the driver
/// reads both through `gpuGetGspMsgQueueRegisters`, whose HAL implementation is
/// not in the files we have. The stand-in models the tail as head + 4, and so
/// does the guest side. A root readback or a later header revision replaces
/// this one function without touching anything else.
pub const fn queue_tail(i: u64) -> u64 {
    regs::queue_head(i) + 4
}

/// The four queue registers, in the msgq trait's roles. Queue 0 is the command
/// queue (CPU -> GSP), queue 1 the status queue (GSP -> CPU).
pub const TX_HEAD: u64 = regs::queue_head(0);
pub const TX_TAIL: u64 = queue_tail(0);
pub const RX_HEAD: u64 = regs::queue_head(1);
pub const RX_TAIL: u64 = queue_tail(1);

// ── BAR1: the stand-in-only control window ─────────────────────────────────

/// Command-queue base physical address, low word.
pub const CTL_TX_BASE_LO: u64 = 0x00;
/// Command-queue base physical address, high word.
pub const CTL_TX_BASE_HI: u64 = 0x04;
/// Status-queue base physical address, low word.
pub const CTL_RX_BASE_LO: u64 = 0x08;
/// Status-queue base physical address, high word.
pub const CTL_RX_BASE_HI: u64 = 0x0c;
/// Command-queue size in bytes.
pub const CTL_TX_SIZE: u64 = 0x10;
/// Status-queue size in bytes.
pub const CTL_RX_SIZE: u64 = 0x14;
/// Read-only status bits.
pub const CTL_STATUS: u64 = 0x18;
/// Read-only: the last RPC function or GMCAPI command id processed.
pub const CTL_LAST_FUNCTION: u64 = 0x1c;
/// Read-only: command messages processed.
pub const CTL_SEQ: u64 = 0x20;
/// Write 1 to process every pending command-queue message.
pub const CTL_DOORBELL: u64 = 0x24;
/// Read-only: MSI-X notifications raised.
pub const CTL_IRQ_COUNT: u64 = 0x28;
/// Write 1/2/3 to post one `POST_EVENT` / `RC_TRIGGERED` / `OS_ERROR_LOG`.
pub const CTL_EVENT_DOORBELL: u64 = 0x2c;
/// Read-only: events posted.
pub const CTL_EVENT_COUNT: u64 = 0x30;
/// Write 1 to reset every piece of device state (pointers, object table,
/// handshake, counters) so two guest tests each start from a known device.
pub const CTL_RESET: u64 = 0x34;

// ── the one compute channel (GPU-9 step 9, stand-in half) ──────────────────
//
// Stand-in-only, like the queue bases above: which BAR aperture carries a
// compute doorbell on a GA102 is unverified (`docs/plans/GPU9_GSP_BRINGUP.md`
// §9, step 11), so the channel doorbell lives here and guesses no aperture.

/// The compute object handle the push buffer belongs to. The device refuses a
/// doorbell whose handle is not a live `AMPERE_COMPUTE_A` object.
pub const CTL_CHANNEL_HANDLE: u64 = 0x38;
/// Push-buffer base physical address, low word.
pub const CTL_PUSH_BASE_LO: u64 = 0x3c;
/// Push-buffer base physical address, high word.
pub const CTL_PUSH_BASE_HI: u64 = 0x40;
/// Push-buffer size in bytes: a non-zero multiple of 4, at most 64 KiB.
pub const CTL_PUSH_SIZE: u64 = 0x44;
/// Write 1 to fetch the push buffer and execute its method stream.
pub const CTL_CHANNEL_DOORBELL: u64 = 0x48;
/// The 32-bit word a `NOTIFY` writes. A stand-in convention: the headers
/// publish the notify address and the type, never the payload.
pub const CTL_FENCE_VALUE: u64 = 0x4c;
/// Read-only, per submit: methods that executed.
pub const CTL_CHANNEL_METHODS: u64 = 0x50;
/// Read-only, per submit: `NO_OPERATION` methods.
pub const CTL_CHANNEL_NOOPS: u64 = 0x54;
/// Read-only, per submit: the notify address the last `NOTIFY` used, low word.
pub const CTL_CHANNEL_NOTIFY_ADDR_LO: u64 = 0x58;
/// Read-only, per submit: the notify address the last `NOTIFY` used, high word.
pub const CTL_CHANNEL_NOTIFY_ADDR_HI: u64 = 0x5c;
/// Read-only, per submit: notify writes performed.
pub const CTL_CHANNEL_NOTIFY_COUNT: u64 = 0x60;
/// Read-only, per submit: the last `SET_QMD_VERSION` word.
pub const CTL_CHANNEL_QMD_VERSION: u64 = 0x64;
/// Read-only, cumulative: completion interrupts raised by the channel.
pub const CTL_CHANNEL_COMPLETIONS: u64 = 0x68;
/// Write 1 to clear the five channel status bits, and only those. The status
/// bits are sticky so one submit's refusal outlives the next submit; clearing
/// them lets a guest test prove each refusal on its own.
pub const CTL_CHANNEL_CLEAR: u64 = 0x6c;

/// The largest push buffer the device will fetch.
#[cfg(test)]
pub const PUSH_MAX_BYTES: u32 = 64 * 1024;

/// Both queues are programmed and both headers validated.
pub const STATUS_ARMED: u32 = 1 << 0;
/// A queue header failed the `msgqRxLink` checks.
pub const STATUS_BAD_QUEUE_HEADER: u32 = 1 << 1;
/// An element's magic, MCTP/NVDM header or payload size was refused.
pub const STATUS_BAD_MESSAGE: u32 = 1 << 2;
/// A DMA read or write failed.
pub const STATUS_DMA_ERROR: u32 = 1 << 3;
/// An RPC was refused (order, parent, class, duplicate handle, double free,
/// live child, second handshake).
#[cfg(test)]
pub const STATUS_RPC_REFUSED: u32 = 1 << 4;
/// A function or GMCAPI command the stand-in does not implement.
pub const STATUS_UNSUPPORTED_FUNCTION: u32 = 1 << 5;
/// The status queue had no room for an answer.
pub const STATUS_RX_FULL: u32 = 1 << 6;
/// A push buffer the device could not execute: an opcode other than the
/// incrementing one, a subchannel other than the compute one, a data count that
/// runs past the end of the buffer, a data count other than 1 on a modelled
/// method, a `SET_OBJECT` naming another class, a notify type the header does
/// not publish, or a size that is zero, not a multiple of 4, or over
/// `PUSH_MAX_BYTES`.
pub const STATUS_BAD_PUSH: u32 = 1 << 7;
/// A method the stand-in does not model.
pub const STATUS_UNSUPPORTED_METHOD: u32 = 1 << 8;
/// `CHECK_QMD_VERSION` before `SET_QMD_VERSION`, or disagreeing with it.
pub const STATUS_QMD_VERSION_MISMATCH: u32 = 1 << 9;
/// `NOTIFY` before both `SET_NOTIFY_A` and `SET_NOTIFY_B`.
pub const STATUS_NOTIFY_UNSET: u32 = 1 << 10;
/// A channel doorbell whose handle is not a live `AMPERE_COMPUTE_A` object.
pub const STATUS_NO_CHANNEL: u32 = 1 << 11;

/// The `EVENT_DOORBELL` values.
pub const EVENT_DOORBELL_POST_EVENT: u32 = 1;
pub const EVENT_DOORBELL_RC_TRIGGERED: u32 = 2;
pub const EVENT_DOORBELL_OS_ERROR_LOG: u32 = 3;

/// The GMCAPI header's `union` field (offset 16) carries the refusal, because
/// GMCAPI has no status word of its own. A stand-in convention, documented in
/// `tools/nv-gsp-standin/README.md`; `0` is success and the value on a refusal
/// is the `nvstatuscodes` word.
pub const GMCAPI_UNION_OK: u32 = 0;

/// The MSI-X table and PBA live at the top of BAR1; there is exactly one vector.
#[cfg(test)]
pub const MSIX_TABLE_OFFSET: u64 = BAR1_BYTES - 32;
pub const MSIX_PBA_OFFSET: u64 = BAR1_BYTES - 16;

/// The stand-in's queue geometry is whatever the msgq header says; these are
/// the values the guest asks for, and they are the real silicon defaults
/// (`framing::DEFAULT_COMMAND_QUEUE_SIZE` / `DEFAULT_STATUS_QUEUE_SIZE`).
pub const ELEMENT_BYTES: u32 = 4096;
pub const HEADER_ALIGN: u32 = 4;
pub const ENTRY_ALIGN: u32 = 12;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_registers_are_two_pairs_four_bytes_apart() {
        assert_eq!(TX_TAIL, TX_HEAD + 4);
        assert_eq!(RX_TAIL, RX_HEAD + 4);
        assert_eq!(RX_HEAD - TX_HEAD, 8);
        // The assumption is the tail offset and nothing else: the head offsets
        // are the published ones.
        assert_eq!(TX_HEAD, regs::queue_head(0));
        assert_eq!(RX_HEAD, regs::queue_head(1));
    }

    #[test]
    fn control_window_offsets_do_not_collide_with_the_msix_table() {
        let last = CTL_CHANNEL_CLEAR;
        assert!(last < MSIX_TABLE_OFFSET);
        assert_eq!(MSIX_PBA_OFFSET - MSIX_TABLE_OFFSET, 16);
        for (name, at) in [
            ("tx_lo", CTL_TX_BASE_LO),
            ("tx_hi", CTL_TX_BASE_HI),
            ("rx_lo", CTL_RX_BASE_LO),
            ("rx_hi", CTL_RX_BASE_HI),
            ("tx_size", CTL_TX_SIZE),
            ("rx_size", CTL_RX_SIZE),
            ("status", CTL_STATUS),
            ("last_fn", CTL_LAST_FUNCTION),
            ("seq", CTL_SEQ),
            ("doorbell", CTL_DOORBELL),
            ("irq", CTL_IRQ_COUNT),
            ("event_db", CTL_EVENT_DOORBELL),
            ("events", CTL_EVENT_COUNT),
            ("reset", CTL_RESET),
            ("channel_handle", CTL_CHANNEL_HANDLE),
            ("push_lo", CTL_PUSH_BASE_LO),
            ("push_hi", CTL_PUSH_BASE_HI),
            ("push_size", CTL_PUSH_SIZE),
            ("channel_db", CTL_CHANNEL_DOORBELL),
            ("fence_value", CTL_FENCE_VALUE),
            ("channel_methods", CTL_CHANNEL_METHODS),
            ("channel_noops", CTL_CHANNEL_NOOPS),
            ("notify_lo", CTL_CHANNEL_NOTIFY_ADDR_LO),
            ("notify_hi", CTL_CHANNEL_NOTIFY_ADDR_HI),
            ("notify_count", CTL_CHANNEL_NOTIFY_COUNT),
            ("qmd_version", CTL_CHANNEL_QMD_VERSION),
            ("completions", CTL_CHANNEL_COMPLETIONS),
            ("channel_clear", CTL_CHANNEL_CLEAR),
        ] {
            assert_eq!(at % 4, 0, "{name} is dword aligned");
            assert!(at < BAR1_BYTES, "{name} is inside BAR1");
        }
    }

    #[test]
    fn status_bits_are_distinct() {
        let all = [
            STATUS_ARMED,
            STATUS_BAD_QUEUE_HEADER,
            STATUS_BAD_MESSAGE,
            STATUS_DMA_ERROR,
            STATUS_RPC_REFUSED,
            STATUS_UNSUPPORTED_FUNCTION,
            STATUS_RX_FULL,
            STATUS_BAD_PUSH,
            STATUS_UNSUPPORTED_METHOD,
            STATUS_QMD_VERSION_MISMATCH,
            STATUS_NOTIFY_UNSET,
            STATUS_NO_CHANNEL,
        ];
        let mut seen = 0u32;
        for bit in all {
            assert_eq!(bit.count_ones(), 1);
            assert_eq!(seen & bit, 0, "bits do not overlap");
            seen |= bit;
        }
    }
}
