//! GPU-9 step 9 (stand-in half): the compute channel's push buffer.
//!
//! Pure, `no_std`, no `crate::` dependencies and no allocator, so
//! `xtask/src/gpu_tests.rs` compiles this exact file through the tree's
//! `mod.rs`.
//!
//! What this holds: the method stream a compute channel executes, written the
//! way the plan's §7 step 7 writes it (`SET_QMD_VERSION` + `CHECK_QMD_VERSION`,
//! then `NO_OPERATION` + `NOTIFY` with `TYPE_WRITE_THEN_AWAKEN`), and the
//! interpreter the QEMU stand-in (`tools/nv-gsp-standin/`) mirrors, so every
//! refusal is host tested before a guest test depends on it. Nothing here
//! touches a card: the on-card half of step 9 (the real doorbell aperture, a
//! real QMD upload, `gpu.nvidia_3090_first_channel`) stays gated on meow.
//!
//! Sources, all read-only and all MIT:
//!
//! - NVIDIA `open-gpu-kernel-modules` @ `a4b95f6a2db0bba10ccaccef79190a3c18dcf14a`
//!   (the `GPU_LICENCES.md` §2 pin): `src/common/sdk/nvidia/inc/class/clc6c0.h`
//!   for the method offsets and field ranges, and
//!   `src/common/sdk/nvidia/inc/class/cl906f.h` for the push-buffer method
//!   header (`NV906F_DMA_INCR_*`, `NV906F_DMA_SEC_OP_*`).
//! - Mesa @ `a667be68f11224477d19aebaabc96ea2bc9e2fcf` (the pin
//!   `tools/nak-spike/build.sh` fetches): `src/nouveau/headers/nv_push.h` for
//!   `NVC0_FIFO_PKHDR_SQ` (the header `P_MTHD` + `P_INLINE_DATA` emit) and
//!   `SUBC_NVC6C0 1` (`:87`). Mesa's `nvidia/classes/clc6c0.h` and `cl906f.h`
//!   carry the same numbers as the NVIDIA pin.
//! - In-tree: `tools/nak-spike/crates/nak/src/qmd.rs:711`
//!   (`qmd_init!(bv, clc6c0, QMDV03_00, 3, 0)`) for the QMD version NAK writes
//!   for `clc6c0`, and `tools/nak-spike/crates/nvidia-headers/src/
//!   nvh_classes_clc6c0_qmd.rs` for where the QMD keeps it.
//!
//! Two things are labelled **ASSUMPTION**, the same way
//! [`super::standin::queue_tail`] is:
//!
//! 1. The numeric encoding of the version in `SET_QMD_VERSION` /
//!    `CHECK_QMD_VERSION`. The headers publish only the bit ranges
//!    (`CURRENT 15:0`, `OLDEST_SUPPORTED 31:16`), never how a version is
//!    packed. We pack the same byte the QMD itself carries — major in the high
//!    nibble, minor in the low nibble (`clc6c0qmd.h`: `QMD_MAJOR_VERSION
//!    583:580`, `QMD_VERSION 579:576`) — so NAK's 3.0 is `0x30`. A card
//!    readback replaces [`packed_qmd_version`] and nothing else.
//! 2. What a `NOTIFY` writes. The headers publish the notify address
//!    (`SET_NOTIFY_A` upper 8 bits, `SET_NOTIFY_B` lower 32) and the type, not
//!    the payload. The stand-in therefore writes a word the guest chooses
//!    (`standin::CTL_FENCE_VALUE`), which proves the write happened; the
//!    payload on hardware stays unverified.

use super::rpcchain::AMPERE_COMPUTE_A;

// ── the NV906F push-buffer method header (class/cl906f.h) ───────────────────

/// `NV906F_DMA_SEC_OP` / `NV906F_DMA_INCR_OPCODE`: bits 31:29.
pub const PKHDR_OPCODE_SHIFT: u32 = 29;
/// `NV906F_DMA_INCR_COUNT`: bits 28:16, the number of 32-bit data words that
/// follow the header. `NV906F_DMA_METHOD_COUNT` is the same field, and
/// `NV_PUSH_MAX_COUNT` is its mask.
pub const PKHDR_COUNT_SHIFT: u32 = 16;
/// `NV906F_DMA_INCR_COUNT` mask (13 bits).
pub const PKHDR_COUNT_MASK: u32 = 0x0000_1fff;
/// `NV906F_DMA_INCR_SUBCHANNEL`: bits 15:13.
pub const PKHDR_SUBCHANNEL_SHIFT: u32 = 13;
/// `NV906F_DMA_INCR_SUBCHANNEL` mask (3 bits).
pub const PKHDR_SUBCHANNEL_MASK: u32 = 0x7;
/// `NV906F_DMA_INCR_ADDRESS`: bits 11:0, and it counts **dwords** —
/// `NVC0_FIFO_PKHDR_SQ` writes `mthd >> 2`.
pub const PKHDR_ADDRESS_MASK: u32 = 0x0000_0fff;
/// The largest method offset the address field can name: 12 bits of dwords, so
/// `0x3ffc`.
pub const METHOD_MAX: u32 = PKHDR_ADDRESS_MASK << 2;

/// `NV906F_DMA_SEC_OP_INC_METHOD` / `NV906F_DMA_INCR_OPCODE_VALUE`: the
/// incrementing form `P_MTHD` + `P_INLINE_DATA` emit, and the only one this
/// module and the stand-in model.
pub const OPCODE_INCR: u32 = 1;
/// `NV906F_DMA_SEC_OP_GRP0_USE_TERT`.
#[cfg(test)]
pub const OPCODE_GRP0_USE_TERT: u32 = 0;
/// `NV906F_DMA_SEC_OP_GRP2_USE_TERT`.
#[cfg(test)]
pub const OPCODE_GRP2_USE_TERT: u32 = 2;
/// `NV906F_DMA_SEC_OP_NON_INC_METHOD`. Refused: `cl906f.h` names no field
/// layout for it, so modelling it would be a guess.
#[cfg(test)]
pub const OPCODE_NON_INC: u32 = 3;
/// `NV906F_DMA_SEC_OP_IMMD_DATA_METHOD`. Refused: its data is bits 28:16, and
/// every method modelled here takes a full 32-bit word.
#[cfg(test)]
pub const OPCODE_IMMD: u32 = 4;
/// `NV906F_DMA_SEC_OP_ONE_INC`.
#[cfg(test)]
pub const OPCODE_ONE_INC: u32 = 5;
/// `NV906F_DMA_SEC_OP_RESERVED6`.
#[cfg(test)]
pub const OPCODE_RESERVED6: u32 = 6;
/// `NV906F_DMA_SEC_OP_END_PB_SEGMENT`. Refused: the stand-in models one
/// segment, so there is nothing to end.
pub const OPCODE_END_PB_SEGMENT: u32 = 7;

/// `SUBC_NVC6C0` (`nv_push.h:87`): the compute class is pushed on subchannel 1.
pub const SUBC_NVC6C0: u32 = 1;

/// One decoded method header.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    /// `NV906F_DMA_SEC_OP`, bits 31:29.
    pub opcode: u32,
    /// The data-word count (INCR), or the immediate (IMMD).
    pub count: u32,
    /// Bits 15:13.
    pub subchannel: u32,
    /// The method offset in bytes: `ADDRESS << 2`.
    pub method: u32,
}

/// Split a header word into its fields. Every field is masked, so a word with
/// junk in the unused bits decodes to the same header the hardware would see.
#[cfg(test)]
pub fn decode_header(word: u32) -> Header {
    Header {
        opcode: word >> PKHDR_OPCODE_SHIFT,
        count: (word >> PKHDR_COUNT_SHIFT) & PKHDR_COUNT_MASK,
        subchannel: (word >> PKHDR_SUBCHANNEL_SHIFT) & PKHDR_SUBCHANNEL_MASK,
        method: (word & PKHDR_ADDRESS_MASK) << 2,
    }
}

/// Why a header could not be encoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushError {
    /// The buffer has no room for the header and its data.
    NoRoom,
    /// The method offset is past `METHOD_MAX` or is not dword aligned.
    MethodOutOfRange,
    /// More data words than `NV906F_DMA_METHOD_COUNT` can hold.
    CountTooLarge,
    /// The subchannel does not fit bits 15:13.
    SubchannelOutOfRange,
    /// The notify address needs more than the 40 bits `SET_NOTIFY_A` +
    /// `SET_NOTIFY_B` carry.
    NotifyAddressTooWide,
    /// Not `NOTIFY_TYPE_WRITE_ONLY` or `NOTIFY_TYPE_WRITE_THEN_AWAKEN`.
    BadNotifyType,
}

/// `NVC0_FIFO_PKHDR_SQ`: an incrementing method header.
pub fn encode_incr(method: u32, count: u32, subchannel: u32) -> Result<u32, PushError> {
    if method > METHOD_MAX || method & 0x3 != 0 {
        return Err(PushError::MethodOutOfRange);
    }
    if count > PKHDR_COUNT_MASK {
        return Err(PushError::CountTooLarge);
    }
    if subchannel > PKHDR_SUBCHANNEL_MASK {
        return Err(PushError::SubchannelOutOfRange);
    }
    Ok((OPCODE_INCR << PKHDR_OPCODE_SHIFT)
        | (count << PKHDR_COUNT_SHIFT)
        | (subchannel << PKHDR_SUBCHANNEL_SHIFT)
        | (method >> 2))
}

// ── the AMPERE_COMPUTE_A methods (class/clc6c0.h) ──────────────────────────

/// `NVC6C0_SET_OBJECT`: `CLASS_ID 15:0`, `ENGINE_ID 20:16`.
pub const NVC6C0_SET_OBJECT: u32 = 0x0000;
/// `NVC6C0_NO_OPERATION`: `V 31:0`.
pub const NVC6C0_NO_OPERATION: u32 = 0x0100;
/// `NVC6C0_SET_NOTIFY_A`: `ADDRESS_UPPER 7:0`.
pub const NVC6C0_SET_NOTIFY_A: u32 = 0x0104;
/// `NVC6C0_SET_NOTIFY_B`: `ADDRESS_LOWER 31:0`.
pub const NVC6C0_SET_NOTIFY_B: u32 = 0x0108;
/// `NVC6C0_NOTIFY`: `TYPE 31:0`.
pub const NVC6C0_NOTIFY: u32 = 0x010c;
/// `NVC6C0_WAIT_FOR_IDLE`: `V 31:0`.
#[cfg(test)]
pub const NVC6C0_WAIT_FOR_IDLE: u32 = 0x0110;
/// `NVC6C0_SET_QMD_VERSION`: `CURRENT 15:0`, `OLDEST_SUPPORTED 31:16`.
pub const NVC6C0_SET_QMD_VERSION: u32 = 0x0288;
/// `NVC6C0_CHECK_QMD_VERSION`: `CURRENT 15:0`, `OLDEST_SUPPORTED 31:16`.
pub const NVC6C0_CHECK_QMD_VERSION: u32 = 0x0290;

/// `NVC6C0_NOTIFY_TYPE_WRITE_ONLY`: write the word, raise nothing.
pub const NOTIFY_TYPE_WRITE_ONLY: u32 = 0x0000_0000;
/// `NVC6C0_NOTIFY_TYPE_WRITE_THEN_AWAKEN`: write the word, then raise the
/// completion interrupt.
pub const NOTIFY_TYPE_WRITE_THEN_AWAKEN: u32 = 0x0000_0001;

/// `NVC6C0_SET_OBJECT_CLASS_ID`: bits 15:0.
pub const SET_OBJECT_CLASS_ID_MASK: u32 = 0x0000_ffff;
/// `NVC6C0_SET_OBJECT_ENGINE_ID`: bits 20:16.
pub const SET_OBJECT_ENGINE_ID_SHIFT: u32 = 16;
/// `NVC6C0_SET_OBJECT_ENGINE_ID` mask (5 bits).
pub const SET_OBJECT_ENGINE_ID_MASK: u32 = 0x1f;

/// The `SET_OBJECT` data word. The engine id is carried, never checked: the
/// header publishes the field, and we have no citable value for a compute
/// engine id, so guessing one would be a second assumption for nothing.
pub const fn set_object_word(class_id: u32, engine_id: u32) -> u32 {
    (class_id & SET_OBJECT_CLASS_ID_MASK)
        | ((engine_id & SET_OBJECT_ENGINE_ID_MASK) << SET_OBJECT_ENGINE_ID_SHIFT)
}

/// The class a `SET_OBJECT` word binds.
#[cfg(test)]
pub const fn set_object_class(word: u32) -> u32 {
    word & SET_OBJECT_CLASS_ID_MASK
}

/// Whether this module (and the stand-in) models the method at all.
#[cfg(test)]
pub const fn is_modelled_method(method: u32) -> bool {
    matches!(
        method,
        NVC6C0_SET_OBJECT
            | NVC6C0_NO_OPERATION
            | NVC6C0_SET_NOTIFY_A
            | NVC6C0_SET_NOTIFY_B
            | NVC6C0_NOTIFY
            | NVC6C0_WAIT_FOR_IDLE
            | NVC6C0_SET_QMD_VERSION
            | NVC6C0_CHECK_QMD_VERSION
    )
}

// ── the QMD version word ───────────────────────────────────────────────────

/// The QMD major version NAK writes for `clc6c0` (`qmd.rs:711`).
pub const NAK_QMD_MAJOR: u32 = 3;
/// The QMD minor version NAK writes for `clc6c0` (`qmd.rs:711`).
pub const NAK_QMD_MINOR: u32 = 0;
/// Each half of the packed version is a nibble, as in the QMD itself.
pub const QMD_VERSION_NIBBLE_MASK: u32 = 0xf;
/// `NVC6C0_SET_QMD_VERSION_CURRENT` / `CHECK_QMD_VERSION_CURRENT`: bits 15:0.
pub const QMD_VERSION_CURRENT_MASK: u32 = 0x0000_ffff;
/// `NVC6C0_SET_QMD_VERSION_OLDEST_SUPPORTED`: bits 31:16.
pub const QMD_VERSION_OLDEST_SHIFT: u32 = 16;

/// **ASSUMPTION** — pack a major/minor pair the way the QMD carries it at byte
/// 576 (`QMD_MAJOR_VERSION 583:580`, `QMD_VERSION 579:576`). The method word's
/// encoding is not published; a card readback replaces this function.
pub const fn packed_qmd_version(major: u32, minor: u32) -> u32 {
    ((major & QMD_VERSION_NIBBLE_MASK) << 4) | (minor & QMD_VERSION_NIBBLE_MASK)
}

/// NAK's QMD version for `clc6c0`, packed: 3.0 -> `0x30`.
pub const NAK_QMD_VERSION: u32 = packed_qmd_version(NAK_QMD_MAJOR, NAK_QMD_MINOR);

/// The `SET_QMD_VERSION` / `CHECK_QMD_VERSION` data word.
pub const fn qmd_version_word(current: u32, oldest_supported: u32) -> u32 {
    ((oldest_supported & QMD_VERSION_CURRENT_MASK) << QMD_VERSION_OLDEST_SHIFT)
        | (current & QMD_VERSION_CURRENT_MASK)
}

/// The word the exit test writes to both methods: NAK's version as `CURRENT`
/// and as `OLDEST_SUPPORTED`, because the driver submits nothing older than
/// what it packs.
pub const fn nak_qmd_version_word() -> u32 {
    qmd_version_word(NAK_QMD_VERSION, NAK_QMD_VERSION)
}

/// The `CURRENT` half of a version word.
#[cfg(test)]
pub const fn qmd_version_current(word: u32) -> u32 {
    word & QMD_VERSION_CURRENT_MASK
}

/// The `OLDEST_SUPPORTED` half of a version word.
#[cfg(test)]
pub const fn qmd_version_oldest(word: u32) -> u32 {
    (word >> QMD_VERSION_OLDEST_SHIFT) & QMD_VERSION_CURRENT_MASK
}

// ── the notify address ─────────────────────────────────────────────────────

/// `NVC6C0_SET_NOTIFY_A_ADDRESS_UPPER`: bits 7:0.
#[cfg(test)]
pub const NOTIFY_ADDRESS_UPPER_MASK: u32 = 0x0000_00ff;
/// The two methods together carry 8 + 32 bits.
pub const NOTIFY_ADDRESS_BITS: u32 = 40;

/// The address `SET_NOTIFY_A` (upper) and `SET_NOTIFY_B` (lower) name.
#[cfg(test)]
pub const fn notify_address(upper: u32, lower: u32) -> u64 {
    (((upper & NOTIFY_ADDRESS_UPPER_MASK) as u64) << 32) | (lower as u64)
}

/// The `SET_NOTIFY_A` data word for an address.
pub const fn notify_address_upper(addr: u64) -> u32 {
    (addr >> 32) as u32
}

/// The `SET_NOTIFY_B` data word for an address.
pub const fn notify_address_lower(addr: u64) -> u32 {
    addr as u32
}

/// Whether the 40 published bits can carry the address.
pub const fn notify_address_fits(addr: u64) -> bool {
    (addr >> NOTIFY_ADDRESS_BITS) == 0
}

// ── building a stream ──────────────────────────────────────────────────────

/// Writes method calls into a caller-owned word buffer, one incrementing
/// header plus its data words per call, on the compute subchannel.
pub struct PushBuilder<'a> {
    words: &'a mut [u32],
    len: usize,
}

impl<'a> PushBuilder<'a> {
    /// Start at the front of `words`.
    pub fn new(words: &'a mut [u32]) -> Self {
        Self { words, len: 0 }
    }

    /// Words written so far (headers included).
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether nothing has been written.
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The stream written so far.
    #[cfg(test)]
    pub fn words(&self) -> &[u32] {
        &self.words[..self.len]
    }

    /// One method call with its data words. A refusal leaves the stream as it
    /// was: nothing is written until the header and every data word fit.
    pub fn method(&mut self, method: u32, data: &[u32]) -> Result<(), PushError> {
        if data.len() > PKHDR_COUNT_MASK as usize {
            return Err(PushError::CountTooLarge);
        }
        if self.len + 1 + data.len() > self.words.len() {
            return Err(PushError::NoRoom);
        }
        let header = encode_incr(method, data.len() as u32, SUBC_NVC6C0)?;
        self.words[self.len] = header;
        for (i, word) in data.iter().enumerate() {
            self.words[self.len + 1 + i] = *word;
        }
        self.len += 1 + data.len();
        Ok(())
    }

    /// `SET_OBJECT`: bind the class to the subchannel.
    pub fn set_object(&mut self, class_id: u32, engine_id: u32) -> Result<(), PushError> {
        self.method(NVC6C0_SET_OBJECT, &[set_object_word(class_id, engine_id)])
    }

    /// `NO_OPERATION` with a zero `V`.
    pub fn no_operation(&mut self) -> Result<(), PushError> {
        self.method(NVC6C0_NO_OPERATION, &[0])
    }

    /// `WAIT_FOR_IDLE` with a zero `V`.
    #[cfg(test)]
    pub fn wait_for_idle(&mut self) -> Result<(), PushError> {
        self.method(NVC6C0_WAIT_FOR_IDLE, &[0])
    }

    /// `SET_QMD_VERSION` with a version word.
    pub fn set_qmd_version(&mut self, word: u32) -> Result<(), PushError> {
        self.method(NVC6C0_SET_QMD_VERSION, &[word])
    }

    /// `CHECK_QMD_VERSION` with a version word.
    pub fn check_qmd_version(&mut self, word: u32) -> Result<(), PushError> {
        self.method(NVC6C0_CHECK_QMD_VERSION, &[word])
    }

    /// `SET_NOTIFY_A` + `SET_NOTIFY_B`: the 40-bit notify address.
    pub fn set_notify_address(&mut self, addr: u64) -> Result<(), PushError> {
        if !notify_address_fits(addr) {
            return Err(PushError::NotifyAddressTooWide);
        }
        self.method(NVC6C0_SET_NOTIFY_A, &[notify_address_upper(addr)])?;
        self.method(NVC6C0_SET_NOTIFY_B, &[notify_address_lower(addr)])
    }

    /// `NOTIFY` with one of the two published types.
    pub fn notify(&mut self, notify_type: u32) -> Result<(), PushError> {
        if notify_type != NOTIFY_TYPE_WRITE_ONLY && notify_type != NOTIFY_TYPE_WRITE_THEN_AWAKEN {
            return Err(PushError::BadNotifyType);
        }
        self.method(NVC6C0_NOTIFY, &[notify_type])
    }
}

/// The plan's §7 step 7 stream, in the order the plan writes it: bind the
/// class, `SET_QMD_VERSION` + `CHECK_QMD_VERSION`, `NO_OPERATION`, then the
/// notify address and a `TYPE_WRITE_THEN_AWAKEN` `NOTIFY`. Returns the number
/// of words written.
pub fn build_exit_test_stream(
    words: &mut [u32],
    qmd_version: u32,
    notify_addr: u64,
) -> Result<usize, PushError> {
    let mut builder = PushBuilder::new(words);
    builder.set_object(AMPERE_COMPUTE_A, 0)?;
    builder.set_qmd_version(qmd_version)?;
    builder.check_qmd_version(qmd_version)?;
    builder.no_operation()?;
    builder.set_notify_address(notify_addr)?;
    builder.notify(NOTIFY_TYPE_WRITE_THEN_AWAKEN)?;
    Ok(builder.len())
}

// ── interpreting a stream (what the stand-in mirrors) ──────────────────────

/// What a stream did, in the order it ran.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Outcome {
    /// Methods that executed.
    pub methods: u32,
    /// `NO_OPERATION` methods.
    pub noops: u32,
    /// `WAIT_FOR_IDLE` methods.
    pub wait_for_idle: u32,
    /// `NOTIFY` methods that wrote their word.
    pub notify_count: u32,
    /// Of those, the `TYPE_WRITE_THEN_AWAKEN` ones: each raises one completion
    /// interrupt.
    pub awaken: u32,
    /// The last notify address the stream assembled, 0 when it set none.
    pub notify_addr: u64,
    /// The last `SET_QMD_VERSION` word, 0 when the stream set none.
    pub qmd_version: u32,
    /// The class `SET_OBJECT` bound, 0 when the stream bound none.
    pub set_object: u32,
}

/// Why a stream was refused. Every variant stops the stream: nothing after the
/// offending word runs. A `NOTIFY` that already ran before the refusal keeps its
/// write and its interrupt — the engine executes in order — so a caller that has
/// to know what already happened reads [`interpret_with_outcome`] instead of
/// this alone.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitError {
    /// An opcode this module does not model (anything but `OPCODE_INCR`).
    UnsupportedOpcode(u32),
    /// A header on a subchannel other than `SUBC_NVC6C0`.
    BadSubchannel(u32),
    /// A method's data words run past the end of the stream.
    Truncated,
    /// A modelled method carried a data count other than 1.
    WrongDataCount { method: u32, count: u32 },
    /// A method this module does not model.
    UnsupportedMethod(u32),
    /// `SET_OBJECT` named a class other than `AMPERE_COMPUTE_A`.
    BadClass(u32),
    /// `NOTIFY` carried a type other than the two published ones.
    BadNotifyType(u32),
    /// `NOTIFY` before both `SET_NOTIFY_A` and `SET_NOTIFY_B`.
    NotifyAddressUnset,
    /// `CHECK_QMD_VERSION` before `SET_QMD_VERSION`.
    QmdVersionNotSet,
    /// `CHECK_QMD_VERSION` disagreeing with `SET_QMD_VERSION`.
    QmdVersionMismatch { set: u32, check: u32 },
}

/// Walk a stream the way the stand-in does and report what it did.
///
/// The checks run in a fixed order, because a stream can be wrong in more than
/// one way and the guest test asserts the specific refusal: opcode, subchannel,
/// truncation, then the method itself (unknown method first, data count second).
/// An empty stream is legal here and does nothing; the device refuses a
/// zero-length push buffer before it ever gets here.
///
/// A refusal drops the outcome: a stream that already ran a `NOTIFY` before the
/// offending word did write its word and did raise its interrupt, and this
/// signature cannot say so. [`interpret_with_outcome`] is the one that can.
#[cfg(test)]
pub fn interpret(words: &[u32]) -> Result<Outcome, SubmitError> {
    let (outcome, result) = interpret_with_outcome(words);
    result.map(|()| outcome)
}

/// The same walk, with the outcome returned even when the stream was refused.
///
/// The stand-in latches a `WRITE_THEN_AWAKEN` notify that already ran and still
/// raises its interrupt when a later method is refused, because the engine
/// executes methods in order and an interrupt already raised is not withdrawn.
/// This is the signature that models that: `outcome` says what ran before the
/// refusal, `result` says why the walk stopped.
#[cfg(test)]
pub fn interpret_with_outcome(words: &[u32]) -> (Outcome, Result<(), SubmitError>) {
    let mut out = Outcome::default();
    let mut at = 0usize;
    let mut upper: Option<u32> = None;
    let mut lower: Option<u32> = None;
    let mut qmd_set: Option<u32> = None;

    while at < words.len() {
        let header = decode_header(words[at]);
        at += 1;

        if header.opcode != OPCODE_INCR {
            return (out, Err(SubmitError::UnsupportedOpcode(header.opcode)));
        }
        if header.subchannel != SUBC_NVC6C0 {
            return (out, Err(SubmitError::BadSubchannel(header.subchannel)));
        }
        if header.count as usize > words.len() - at {
            return (out, Err(SubmitError::Truncated));
        }
        if !is_modelled_method(header.method) {
            return (out, Err(SubmitError::UnsupportedMethod(header.method)));
        }
        if header.count != 1 {
            return (
                out,
                Err(SubmitError::WrongDataCount {
                    method: header.method,
                    count: header.count,
                }),
            );
        }
        let data = words[at];
        at += 1;

        match header.method {
            NVC6C0_SET_OBJECT => {
                let class_id = set_object_class(data);
                if class_id != AMPERE_COMPUTE_A {
                    return (out, Err(SubmitError::BadClass(class_id)));
                }
                out.set_object = class_id;
            }
            NVC6C0_NO_OPERATION => out.noops += 1,
            NVC6C0_WAIT_FOR_IDLE => out.wait_for_idle += 1,
            NVC6C0_SET_NOTIFY_A => upper = Some(data & NOTIFY_ADDRESS_UPPER_MASK),
            NVC6C0_SET_NOTIFY_B => lower = Some(data),
            NVC6C0_NOTIFY => {
                let (Some(upper), Some(lower)) = (upper, lower) else {
                    return (out, Err(SubmitError::NotifyAddressUnset));
                };
                if data != NOTIFY_TYPE_WRITE_ONLY && data != NOTIFY_TYPE_WRITE_THEN_AWAKEN {
                    return (out, Err(SubmitError::BadNotifyType(data)));
                }
                out.notify_addr = notify_address(upper, lower);
                out.notify_count += 1;
                if data == NOTIFY_TYPE_WRITE_THEN_AWAKEN {
                    out.awaken += 1;
                }
            }
            NVC6C0_SET_QMD_VERSION => {
                qmd_set = Some(data);
                out.qmd_version = data;
            }
            NVC6C0_CHECK_QMD_VERSION => {
                let Some(set) = qmd_set else {
                    return (out, Err(SubmitError::QmdVersionNotSet));
                };
                if data != set {
                    return (
                        out,
                        Err(SubmitError::QmdVersionMismatch { set, check: data }),
                    );
                }
            }
            // `is_modelled_method` above is the exhaustive guard for this match.
            other => return (out, Err(SubmitError::UnsupportedMethod(other))),
        }
        out.methods += 1;
    }
    (out, Ok(()))
}
