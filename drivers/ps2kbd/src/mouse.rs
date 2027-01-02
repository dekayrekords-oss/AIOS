//! Standard three-byte PS/2 mouse packets and transactional i8042 bring-up.
//!
//! The first byte carries button/sign/overflow flags and always has bit 3 set.
//! Bytes that arrive while the decoder is looking for that sync bit are dropped
//! until a possible packet start arrives. A packet with either overflow bit set
//! is discarded: its displacement is not a valid standard three-byte report.

use crate::classify::{STATUS_AUX, STATUS_ERROR_MASK, STATUS_IBF, STATUS_OBF, STATUS_TIMEOUT};
use crate::owner::with_port_owner;

pub const CMD_READ_MODE: u8 = 0x20;
pub const CMD_WRITE_MODE: u8 = 0x60;
pub const CMD_DISABLE_MOUSE: u8 = 0xA7;
pub const CMD_ENABLE_MOUSE: u8 = 0xA8;
pub const CMD_IFACE_TEST: u8 = 0xAB;
pub const CMD_DISABLE_KBD: u8 = 0xAD;
pub const CMD_ENABLE_KBD: u8 = 0xAE;
pub const CMD_WRITE_AUX: u8 = 0xD4;

pub const KBD_ENABLE_SCAN: u8 = 0xF4;
pub const MOUSE_ENABLE_SCAN: u8 = 0xF4;
pub const MOUSE_DISABLE_SCAN: u8 = 0xF5;
pub const PS2_ACK: u8 = 0xFA;

pub const MODE_KBD_INT: u8 = 0x01;
pub const MODE_MOUSE_INT: u8 = 0x02;
pub const MODE_SYS: u8 = 0x04;
pub const MODE_NO_KEYLOCK: u8 = 0x08;
pub const MODE_DISABLE_KBD: u8 = 0x10;
pub const MODE_DISABLE_MOUSE: u8 = 0x20;
pub const MODE_TRANSLATE: u8 = 0x40;

/// Bit 16 of an I/O APIC redirection entry's low word (`REDIR_MASKED`).
pub const IOAPIC_REDIR_MASKED: u32 = 1 << 16;
/// Bits 11:8 of an I/O APIC redirection entry's low word: delivery mode
/// (`10:8`, `000` = Fixed) and destination mode (`11`, `0` = Physical).
pub const IOAPIC_REDIR_MODE_MASK: u32 = 0x0F00;
/// Maximum aux bytes drained while waiting for `0xFA` after `0xD4 0xF5`.
const AUX_DISABLE_ACK_BUDGET: u32 = 8;

/// Controller command byte for keyboard-only polling: set-1 translation on,
/// IRQ1 and IRQ12 off, keyboard clock enabled, auxiliary port disabled.
pub const fn kbd_only_mode(mode: u8) -> u8 {
    (mode | MODE_SYS | MODE_NO_KEYLOCK | MODE_DISABLE_MOUSE | MODE_TRANSLATE)
        & !MODE_KBD_INT
        & !MODE_MOUSE_INT
        & !MODE_DISABLE_KBD
}

/// Whether a command-byte readback confirms the safe keyboard-only polling
/// configuration: set-1 translation on, IRQ1 and IRQ12 off, keyboard clock
/// enabled, and auxiliary port disabled.
pub const fn kbd_only_mode_verified(mode: u8) -> bool {
    mode & MODE_TRANSLATE != 0
        && mode & MODE_KBD_INT == 0
        && mode & MODE_MOUSE_INT == 0
        && mode & MODE_DISABLE_KBD == 0
        && mode & MODE_DISABLE_MOUSE != 0
}

/// Controller command byte once the auxiliary device has acknowledged `0xF4`:
/// keeps the keyboard-only settings, enables the auxiliary port, and arms
/// controller IRQ12 generation.
pub const fn aux_enabled_mode(kbd_mode: u8) -> u8 {
    (kbd_only_mode(kbd_mode) | MODE_MOUSE_INT) & !MODE_DISABLE_MOUSE
}

/// Whether a command-byte readback confirms keyboard polling plus IRQ12 mouse
/// streaming: set-1 translation on, IRQ1 off, IRQ12 on, and both device clocks
/// enabled.
pub const fn aux_enabled_mode_verified(mode: u8) -> bool {
    mode & MODE_TRANSLATE != 0
        && mode & MODE_KBD_INT == 0
        && mode & MODE_MOUSE_INT != 0
        && mode & MODE_DISABLE_KBD == 0
        && mode & MODE_DISABLE_MOUSE == 0
}

const fn safe_fixed_vector(lo: u32, vector: u8, gate_ok: bool) -> bool {
    gate_ok && (lo & 0xFF == vector as u32) && (lo & IOAPIC_REDIR_MODE_MASK == 0)
}

/// Outcome of programming and verifying the still-masked IOAPIC GSI 12
/// redirection entry before unmasking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MaskedIrq12Outcome {
    /// IDT gate is present and the still-masked redirection readback confirmed
    /// `IOAPIC_REDIR_MASKED` (`1 << 16`), `vector`, and Fixed physical delivery
    /// (`bits 11:8 == 0`).
    VerifiedMasked { lo: u32 },
    /// Pre-unmask verification failed (`"irq12 gate"`, `"irq12 mask"`, or
    /// `"irq12 route"`). GSI 12 was never unmasked by this pass (and one masked
    /// write was attempted if bit 16 was unexpectedly clear).
    Refused { reason: &'static str, lo: u32 },
}

/// Outcome of the final IOAPIC GSI 12 unmask step, executed only after
/// [`verify_masked_irq12_route`] succeeded and all controller port work has
/// completed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnmaskIrq12Outcome {
    /// Unmasked readback confirmed mask bit clear, `vector`, and Fixed physical
    /// delivery (`bits 11:8 == 0`).
    Routed { lo: u32 },
    /// Unmasked readback did not match (`unmasked_lo`); one re-mask write was
    /// attempted, yielding `remasked_lo`.
    ReadbackFailed { unmasked_lo: u32, remasked_lo: u32 },
}

/// Verified state of IOAPIC GSI 12 recorded in [`I8042InitReport`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Irq12RouteState {
    /// Bring-up returned before reaching IOAPIC GSI 12 routing.
    Untouched,
    /// GSI 12 is active on `PS2_MOUSE_VECTOR` with Fixed physical delivery.
    Active { lo: u32 },
    /// GSI 12 readback confirmed `IOAPIC_REDIR_MASKED` (`1 << 16`) is set.
    VerifiedMasked { lo: u32 },
    /// A single mask/re-mask write was attempted after an unexpected unmasked
    /// or post-unmask readback mismatch, and bit 16 remained clear (`lo`).
    RemaskFailed { lo: u32 },
}

/// Diagnostic readbacks captured when the final IOAPIC GSI 12 unmask readback
/// mismatches and triggers a single re-mask attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PostUnmaskIrq12Fault {
    pub unmasked_lo: u32,
    pub remasked_lo: u32,
}

const fn classify_masked_readback(lo: u32) -> Irq12RouteState {
    if lo & IOAPIC_REDIR_MASKED != 0 {
        Irq12RouteState::VerifiedMasked { lo }
    } else {
        Irq12RouteState::RemaskFailed { lo }
    }
}

/// Program and verify IOAPIC GSI 12 redirection to `vector` while still masked:
///
/// 1. verify the IDT gate for `vector` is present; if absent, verify bit 16
///    (`IOAPIC_REDIR_MASKED`) is set on readback (attempting one masked write
///    if bit 16 was clear) and refuse with `"irq12 gate"`;
/// 2. write the masked redirection entry and read it back while still masked;
/// 3. verify bit 16 (`IOAPIC_REDIR_MASKED`) is set (otherwise attempt one
///    masked write and refuse with `"irq12 mask"`), `lo & 0xFF == vector`, and
///    Fixed physical delivery (`bits 11:8 == 0`, otherwise leave it masked and
///    refuse with `"irq12 route"`).
pub fn verify_masked_irq12_route(
    vector: u8,
    mut gate_present: impl FnMut(u8) -> bool,
    mut route_masked: impl FnMut(u8),
    mut read_lo: impl FnMut() -> u32,
) -> MaskedIrq12Outcome {
    if !gate_present(vector) {
        let current_lo = read_lo();
        if current_lo & IOAPIC_REDIR_MASKED != 0 {
            return MaskedIrq12Outcome::Refused {
                reason: "irq12 gate",
                lo: current_lo,
            };
        }
        route_masked(vector);
        let remasked_lo = read_lo();
        return MaskedIrq12Outcome::Refused {
            reason: "irq12 gate",
            lo: remasked_lo,
        };
    }

    route_masked(vector);
    let masked_lo = read_lo();
    if masked_lo & IOAPIC_REDIR_MASKED == 0 {
        route_masked(vector);
        let remasked_lo = read_lo();
        return MaskedIrq12Outcome::Refused {
            reason: "irq12 mask",
            lo: remasked_lo,
        };
    }
    if !safe_fixed_vector(masked_lo, vector, true) {
        return MaskedIrq12Outcome::Refused {
            reason: "irq12 route",
            lo: masked_lo,
        };
    }

    MaskedIrq12Outcome::VerifiedMasked { lo: masked_lo }
}

/// Distinct policy-refusal reason when MADT override conflicts/overflow forbid routing GSI 12.
pub const IRQ12_OVERRIDE_CONFLICT: &str = "irq12 override conflict";

/// Convert a masked low-word route outcome caused by a MADT override policy
/// refusal into [`IRQ12_OVERRIDE_CONFLICT`], while keeping any unmasked
/// readback (`"irq12 mask"`) or gate refusal (`"irq12 gate"`) fail-closed.
pub fn classify_irq12_override_policy(
    outcome: MaskedIrq12Outcome,
    override_refused: bool,
) -> MaskedIrq12Outcome {
    if !override_refused {
        return outcome;
    }
    match outcome {
        MaskedIrq12Outcome::Refused {
            reason: "irq12 route",
            lo,
        }
        | MaskedIrq12Outcome::VerifiedMasked { lo }
            if lo & IOAPIC_REDIR_MASKED != 0 =>
        {
            MaskedIrq12Outcome::Refused {
                reason: IRQ12_OVERRIDE_CONFLICT,
                lo,
            }
        }
        other => other,
    }
}

/// Verify the high-word destination only after the masked low word was accepted.
/// A mismatch leaves the route masked and refuses before controller unmask.
pub fn verify_masked_irq12_destination(
    outcome: MaskedIrq12Outcome,
    expected: u8,
    mut read_hi: impl FnMut() -> u32,
) -> MaskedIrq12Outcome {
    match outcome {
        MaskedIrq12Outcome::VerifiedMasked { lo } if (read_hi() >> 24) as u8 != expected => {
            MaskedIrq12Outcome::Refused { reason: "irq12 destination", lo }
        }
        other => other,
    }
}

/// Unmask a previously verified IOAPIC GSI 12 redirection entry and verify its
/// readback.
///
/// Must run only after [`verify_masked_irq12_route`] returned
/// [`MaskedIrq12Outcome::VerifiedMasked`] and all controller port work has
/// completed. On any post-unmask readback mismatch, attempts one re-mask write
/// and returns [`UnmaskIrq12Outcome::ReadbackFailed`].
pub fn unmask_irq12_route(
    vector: u8,
    mut route_masked: impl FnMut(u8),
    mut read_lo: impl FnMut() -> u32,
    mut unmask: impl FnMut(),
) -> UnmaskIrq12Outcome {
    unmask();
    let unmasked_lo = read_lo();
    if unmasked_lo & IOAPIC_REDIR_MASKED == 0 && safe_fixed_vector(unmasked_lo, vector, true) {
        return UnmaskIrq12Outcome::Routed { lo: unmasked_lo };
    }

    route_masked(vector);
    let remasked_lo = read_lo();
    UnmaskIrq12Outcome::ReadbackFailed {
        unmasked_lo,
        remasked_lo,
    }
}

/// Outcome of one [`bring_up_i8042`] controller initialization pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct I8042InitReport {
    pub ready: bool,
    pub mouse_ready: bool,
    /// `true` when pre-unmask auxiliary cleanup confirmed `kbd_only_mode_verified`
    /// on an actual controller readback (`0xA7` + safe command byte + `0xAE`).
    pub controller_isolated: bool,
    pub mode_in: u8,
    pub mode_out: u8,
    pub iface: u8,
    pub ack: u8,
    pub mouse_ack: u8,
    pub reason: &'static str,
    pub mouse_reason: &'static str,
    pub irq12_state: Irq12RouteState,
    pub post_unmask_fault: Option<PostUnmaskIrq12Fault>,
}

impl I8042InitReport {
    pub const fn initial() -> Self {
        Self {
            ready: false,
            mouse_ready: false,
            controller_isolated: false,
            mode_in: 0,
            mode_out: 0,
            iface: 0xFF,
            ack: 0,
            mouse_ack: 0,
            reason: "not probed",
            mouse_reason: "not probed",
            irq12_state: Irq12RouteState::Untouched,
            post_unmask_fault: None,
        }
    }
}

fn disarm_failure_reason(err: &'static str) -> &'static str {
    match err {
        "aux disarm mode" => "aux disarm mode",
        "aux disarm f5 timeout" => "aux disarm f5 timeout",
        "aux disarm f5 ack" => "aux disarm f5 ack",
        "ibf timeout" => "aux disarm ibf timeout",
        "obf timeout" => "aux disarm obf timeout",
        "status 0xff" => "aux disarm status 0xff",
        _ => "aux disarm failed",
    }
}

struct DisarmOutcome {
    controller_isolated: bool,
    err: Option<&'static str>,
}

struct PortIo<RS, RD, WC, WD> {
    spins: u32,
    read_status: RS,
    read_data: RD,
    write_cmd: WC,
    write_data: WD,
}

impl<RS, RD, WC, WD> PortIo<RS, RD, WC, WD>
where
    RS: FnMut() -> u8,
    RD: FnMut() -> u8,
    WC: FnMut(u8),
    WD: FnMut(u8),
{
    fn wait_ibf_clear(&mut self) -> Result<(), &'static str> {
        for _ in 0..self.spins {
            let status = (self.read_status)();
            if status == 0xFF {
                return Err("status 0xff");
            }
            if status & STATUS_IBF == 0 {
                return Ok(());
            }
            core::hint::spin_loop();
        }
        Err("ibf timeout")
    }

    fn cmd(&mut self, cmd: u8) -> Result<(), &'static str> {
        self.wait_ibf_clear()?;
        (self.write_cmd)(cmd);
        Ok(())
    }

    fn data(&mut self, byte: u8) -> Result<(), &'static str> {
        self.wait_ibf_clear()?;
        (self.write_data)(byte);
        Ok(())
    }

    fn read_response(&mut self) -> Result<u8, &'static str> {
        for _ in 0..self.spins {
            let status = (self.read_status)();
            if status == 0xFF {
                return Err("status 0xff");
            }
            if status & STATUS_OBF != 0 {
                let data = (self.read_data)();
                if status & STATUS_AUX != 0 {
                    continue;
                }
                return Ok(data);
            }
            core::hint::spin_loop();
        }
        Err("obf timeout")
    }

    fn read_aux_response(&mut self) -> Result<u8, &'static str> {
        for _ in 0..self.spins {
            let status = (self.read_status)();
            if status == 0xFF {
                return Err("status 0xff");
            }
            if status & STATUS_OBF != 0 {
                let data = (self.read_data)();
                if status & STATUS_AUX != 0 {
                    if status & STATUS_ERROR_MASK != 0 {
                        return Err(if status & STATUS_TIMEOUT != 0 {
                            "aux timeout"
                        } else {
                            "aux parity"
                        });
                    }
                    return Ok(data);
                }
                // Startup-input policy: `bring_up_i8042` runs at boot before
                // `arm_shell()` flushes pre-prompt bytes. A keyboard byte in
                // the shared 1-byte `0x60` latch would hardware-block the aux
                // response behind it, so pre-shell scan bytes are drained here.
                continue;
            }
            core::hint::spin_loop();
        }
        Err("aux obf timeout")
    }

    fn discard_output(&mut self, limit: u32) {
        for _ in 0..limit {
            let status = (self.read_status)();
            if status == 0xFF || status & STATUS_OBF == 0 {
                break;
            }
            let _ = (self.read_data)();
        }
    }

    fn discard_aux_output(&mut self, limit: u32) {
        for _ in 0..limit {
            let status = (self.read_status)();
            if status == 0xFF || status & STATUS_OBF == 0 || status & STATUS_AUX == 0 {
                break;
            }
            let _ = (self.read_data)();
        }
    }

    fn init_keyboard(&mut self, report: &mut I8042InitReport) -> Result<u8, &'static str> {
        let first = (self.read_status)();
        if first == 0xFF {
            return Err("status 0xff");
        }
        self.discard_output(16);
        self.cmd(CMD_DISABLE_KBD)?;
        self.cmd(CMD_DISABLE_MOUSE)?;
        self.discard_output(16);

        self.cmd(CMD_IFACE_TEST)?;
        let iface = self.read_response()?;
        report.iface = iface;
        if iface != 0x00 {
            return Err("iface test");
        }

        self.cmd(CMD_READ_MODE)?;
        let mode_in = self.read_response()?;
        report.mode_in = mode_in;

        let kbd_mode = kbd_only_mode(mode_in);
        self.cmd(CMD_WRITE_MODE)?;
        self.data(kbd_mode)?;
        if let Err(reason) = self.cmd(CMD_READ_MODE) {
            let _ = self.cmd(CMD_DISABLE_KBD);
            return Err(reason);
        }
        let kbd_mode_back = match self.read_response() {
            Ok(byte) => byte,
            Err(reason) => {
                let _ = self.cmd(CMD_DISABLE_KBD);
                return Err(reason);
            }
        };
        report.mode_out = kbd_mode_back;
        if kbd_mode_back & MODE_TRANSLATE == 0 {
            let _ = self.cmd(CMD_DISABLE_KBD);
            return Err("translation off");
        }
        if !kbd_only_mode_verified(kbd_mode_back) {
            let _ = self.cmd(CMD_DISABLE_KBD);
            return Err("kbd mode");
        }

        if let Err(reason) = self
            .cmd(CMD_ENABLE_KBD)
            .and_then(|()| self.data(KBD_ENABLE_SCAN))
        {
            let _ = self.cmd(CMD_DISABLE_KBD);
            return Err(reason);
        }
        let ack = match self.read_response() {
            Ok(byte) => byte,
            Err(reason) => {
                let _ = self.cmd(CMD_DISABLE_KBD);
                return Err(reason);
            }
        };
        report.ack = ack;
        if ack != PS2_ACK {
            let _ = self.cmd(CMD_DISABLE_KBD);
            return Err("enable ack");
        }

        // Anything that landed beside the keyboard ACK is not a key from this
        // session.
        self.discard_output(8);
        Ok(kbd_mode_back)
    }

    fn enable_aux_and_mouse(
        &mut self,
        kbd_mode: u8,
        report: &mut I8042InitReport,
        aux_replied: &mut bool,
    ) -> Result<(), &'static str> {
        // Release the auxiliary clock while keeping MODE_MOUSE_INT clear so a
        // failed or timed-out `0xF4` probe never pulses controller IRQ12.
        // Pre-shell bytes in `0x60` are drained before `CMD_READ_MODE` so they
        // cannot masquerade as the controller's command-byte reply.
        self.cmd(CMD_ENABLE_MOUSE)?;
        self.discard_output(8);
        self.cmd(CMD_READ_MODE)?;
        let port_mode = self.read_response()?;
        report.mode_out = port_mode;
        if port_mode & MODE_DISABLE_MOUSE != 0
            || port_mode & MODE_MOUSE_INT != 0
            || port_mode & MODE_KBD_INT != 0
            || port_mode & MODE_DISABLE_KBD != 0
            || port_mode & MODE_TRANSLATE == 0
        {
            return Err("aux mode");
        }
        self.discard_aux_output(16);

        self.cmd(CMD_WRITE_AUX)?;
        self.data(MOUSE_ENABLE_SCAN)?;
        let ack = self.read_aux_response()?;
        *aux_replied = true;
        report.mouse_ack = ack;
        if ack != PS2_ACK {
            return Err("aux enable ack");
        }

        let target_mode = aux_enabled_mode(kbd_mode);
        self.cmd(CMD_WRITE_MODE)?;
        self.data(target_mode)?;
        self.discard_output(8);
        self.cmd(CMD_READ_MODE)?;
        let armed_mode = self.read_response()?;
        report.mode_out = armed_mode;
        if !aux_enabled_mode_verified(armed_mode) {
            return Err("aux mode");
        }
        Ok(())
    }

    fn disarm_aux(
        &mut self,
        kbd_mode: u8,
        aux_replied: bool,
        mode_out: &mut u8,
    ) -> DisarmOutcome {
        let mut f5_err: Option<&'static str> = None;
        let mut ctrl_err: Option<&'static str> = None;
        if aux_replied {
            match self
                .cmd(CMD_WRITE_AUX)
                .and_then(|()| self.data(MOUSE_DISABLE_SCAN))
            {
                Ok(()) => {
                    let mut saw_ack = false;
                    for _ in 0..AUX_DISABLE_ACK_BUDGET {
                        match self.read_aux_response() {
                            Ok(PS2_ACK) => {
                                saw_ack = true;
                                break;
                            }
                            Ok(_) => {}
                            Err("aux obf timeout") | Err("aux timeout") => {
                                f5_err = Some("aux disarm f5 timeout");
                                break;
                            }
                            Err("aux parity") => {
                                f5_err = Some("aux disarm f5 ack");
                                break;
                            }
                            Err(err) => {
                                ctrl_err = Some(disarm_failure_reason(err));
                                break;
                            }
                        }
                    }
                    if !saw_ack && f5_err.is_none() && ctrl_err.is_none() {
                        f5_err = Some("aux disarm f5 ack");
                    }
                }
                Err(err) => {
                    ctrl_err = Some(disarm_failure_reason(err));
                }
            }
        }
        if let Err(err) = self.cmd(CMD_DISABLE_MOUSE) {
            if ctrl_err.is_none() {
                ctrl_err = Some(disarm_failure_reason(err));
            }
        }
        self.discard_aux_output(16);

        let safe_mode = kbd_only_mode(kbd_mode);
        if let Err(err) = self.cmd(CMD_WRITE_MODE).and_then(|()| self.data(safe_mode)) {
            let _ = self.cmd(CMD_DISABLE_KBD);
            return DisarmOutcome {
                controller_isolated: false,
                err: Some(ctrl_err.unwrap_or_else(|| disarm_failure_reason(err))),
            };
        }
        if let Err(err) = self.cmd(CMD_ENABLE_KBD) {
            let _ = self.cmd(CMD_DISABLE_KBD);
            return DisarmOutcome {
                controller_isolated: false,
                err: Some(ctrl_err.unwrap_or_else(|| disarm_failure_reason(err))),
            };
        }
        self.discard_output(16);
        if let Err(err) = self.cmd(CMD_READ_MODE) {
            let _ = self.cmd(CMD_DISABLE_KBD);
            return DisarmOutcome {
                controller_isolated: false,
                err: Some(ctrl_err.unwrap_or_else(|| disarm_failure_reason(err))),
            };
        }
        let read_back = match self.read_response() {
            Ok(byte) => byte,
            Err(err) => {
                let _ = self.cmd(CMD_DISABLE_KBD);
                return DisarmOutcome {
                    controller_isolated: false,
                    err: Some(ctrl_err.unwrap_or_else(|| disarm_failure_reason(err))),
                };
            }
        };
        *mode_out = read_back;
        self.discard_aux_output(16);
        if let Some(err) = ctrl_err {
            let _ = self.cmd(CMD_DISABLE_KBD);
            return DisarmOutcome {
                controller_isolated: false,
                err: Some(err),
            };
        }
        if !kbd_only_mode_verified(read_back) {
            let _ = self.cmd(CMD_DISABLE_KBD);
            return DisarmOutcome {
                controller_isolated: false,
                err: Some("aux disarm mode"),
            };
        }
        DisarmOutcome {
            controller_isolated: true,
            err: f5_err,
        }
    }
}

/// Initialize the i8042 keyboard (polled, set-1 translation, IRQ1 off) and,
/// independently, the PS/2 mouse on the auxiliary port (3-byte stream mode,
/// IRQ12 on).
///
/// # Ordering, startup-input, and fail-closed cleanup policy
///
/// * **All port work precedes GSI 12 unmask**: keyboard setup, AUX probe/enable,
///   and any AUX cleanup (`disarm_aux`) run strictly **before** IOAPIC GSI 12 is
///   ever unmasked, and every port transaction holds the shared i8042 port owner
///   (`OWNER`) with local interrupts disabled (`mask_irqs` before claiming
///   `OWNER`, `restore_irqs` after releasing `OWNER`) so `on_mouse_irq` can
///   never interleave with status/data reads or steal an ACK byte.
/// * **Verify while masked, unmask last**: `prepare_irq12` programs and reads
///   back the still-masked GSI 12 redirection entry (`IOAPIC_REDIR_MASKED`,
///   `PS2_MOUSE_VECTOR`, Fixed physical delivery, and present IDT gate). On any
///   mismatch, AUX is disarmed under `OWNER` before unmask. A destination-only
///   mismatch with a verified masked route and successful isolation retains the
///   keyboard; other mismatches or cleanup failures fall back to serial.
///   Only after masked verification succeeds are the port callbacks
///   dropped and `unmask_irq12` invoked as the final step; if the unmasked
///   readback mismatches, one re-mask is attempted, no post-unmask port cleanup
///   runs, and bring-up records [`PostUnmaskIrq12Fault`] and fails closed to
///   serial fallback.
/// * **Pre-shell bytes**: `bring_up_i8042` runs once during boot (`input::init`)
///   before `input::arm_shell()` flushes pre-prompt bytes and resets the
///   decoder. Because the i8042 has one 1-byte output latch (`0x60`) shared by
///   controller replies, keyboard bytes, and aux bytes, any scan bytes arriving
///   during this boot probe are drained so they cannot block aux ACKs or
///   masquerade as `CMD_READ_MODE` replies. Post-bring-up keyboard continuity
///   applies once `bring_up_i8042` returns.
/// * **Device `0xF5` vs. controller isolation**: whenever an aux device answered
///   `0xF4` and a later pre-unmask step fails, cleanup sends `0xD4 0xF5` and
///   requires a `0xFA` ACK within [`AUX_DISABLE_ACK_BUDGET`] aux bytes, while
///   **always** still executing and verifying controller isolation (`0xA7` +
///   safe command byte + `0xAE` + verified `CMD_READ_MODE` readback). Policy:
///   an unacknowledged `0xF5` (`"aux disarm f5 timeout"` or
///   `"aux disarm f5 ack"`) **fails closed** (`ready = false`, serial fallback)
///   even when `controller_isolated` is `true`, because device-side streaming
///   stop was not confirmed.
pub fn bring_up_i8042(
    spins: u32,
    read_status: impl FnMut() -> u8,
    read_data: impl FnMut() -> u8,
    write_cmd: impl FnMut(u8),
    write_data: impl FnMut(u8),
    mut mask_irqs: impl FnMut() -> u64,
    mut restore_irqs: impl FnMut(u64),
    mut prepare_irq12: impl FnMut() -> MaskedIrq12Outcome,
    mut unmask_irq12: impl FnMut() -> UnmaskIrq12Outcome,
) -> I8042InitReport {
    let mut report = I8042InitReport::initial();
    let mut io = PortIo {
        spins,
        read_status,
        read_data,
        write_cmd,
        write_data,
    };

    let kbd_mode_back = match with_port_owner(&mut mask_irqs, &mut restore_irqs, || {
        io.init_keyboard(&mut report)
    }) {
        Ok(mode) => mode,
        Err(reason) => {
            report.reason = reason;
            return report;
        }
    };

    report.ready = true;
    report.reason = "ok";

    let mut aux_replied = false;
    let aux_setup = with_port_owner(&mut mask_irqs, &mut restore_irqs, || {
        match io.enable_aux_and_mouse(kbd_mode_back, &mut report, &mut aux_replied) {
            Ok(()) => Ok(()),
            Err(reason) => {
                let disarm = io.disarm_aux(kbd_mode_back, aux_replied, &mut report.mode_out);
                Err((reason, disarm))
            }
        }
    });
    if let Err((reason, disarm)) = aux_setup {
        report.mouse_reason = reason;
        report.controller_isolated = disarm.controller_isolated;
        if let Some(err) = disarm.err {
            report.ready = false;
            report.reason = err;
        }
        return report;
    }

    match prepare_irq12() {
        MaskedIrq12Outcome::VerifiedMasked { lo } => {
            report.irq12_state = Irq12RouteState::VerifiedMasked { lo };
        }
        MaskedIrq12Outcome::Refused { reason, lo } => {
            report.irq12_state = classify_masked_readback(lo);
            report.mouse_reason = reason;
            let disarm = with_port_owner(&mut mask_irqs, &mut restore_irqs, || {
                io.disarm_aux(kbd_mode_back, aux_replied, &mut report.mode_out)
            });
            report.controller_isolated = disarm.controller_isolated;
            if (reason == "irq12 destination" || reason == IRQ12_OVERRIDE_CONFLICT)
                && lo & IOAPIC_REDIR_MASKED != 0
                && disarm.controller_isolated
                && disarm.err.is_none()
            {
                // Keyboard setup succeeded and the mouse route was never unmasked.
                return report;
            }
            report.ready = false;
            report.reason = disarm.err.unwrap_or(reason);
            return report;
        }
    }

    // All controller port I/O (keyboard setup, AUX probe/enable, and any AUX
    // cleanup) has completed while GSI 12 is still masked. Drop the port and
    // IRQ-mask handles before unmasking so no port work can run afterwards.
    drop(io);
    drop(mask_irqs);
    drop(restore_irqs);

    match unmask_irq12() {
        UnmaskIrq12Outcome::Routed { lo } => {
            report.irq12_state = Irq12RouteState::Active { lo };
            report.mouse_ready = true;
            report.mouse_reason = "ok";
        }
        UnmaskIrq12Outcome::ReadbackFailed {
            unmasked_lo,
            remasked_lo,
        } => {
            let state = classify_masked_readback(remasked_lo);
            let reason = match state {
                Irq12RouteState::VerifiedMasked { .. } => "irq12 unmask",
                _ => "irq12 remask",
            };
            report.irq12_state = state;
            report.post_unmask_fault = Some(PostUnmaskIrq12Fault {
                unmasked_lo,
                remasked_lo,
            });
            report.mouse_ready = false;
            report.mouse_reason = reason;
            report.ready = false;
            report.reason = reason;
        }
    }
    report
}

/// A PS/2 button tracked by the desktop input contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

impl MouseButton {
    pub const ALL: [MouseButton; 3] = [MouseButton::Left, MouseButton::Right, MouseButton::Middle];

    /// The button's bit in a PS/2 packet and in the WM's `buttons` argument.
    pub const fn mask(self) -> u8 {
        match self {
            MouseButton::Left => 1 << 0,
            MouseButton::Right => 1 << 1,
            MouseButton::Middle => 1 << 2,
        }
    }
}

/// One complete, non-overflowing mouse packet.
///
/// `dx` and `dy` use screen coordinates: right and down are positive. PS/2's
/// Y axis has the opposite sign, so the decoder negates it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MousePacket {
    pub dx: i32,
    pub dy: i32,
    pub buttons: u8,
}

/// Streaming decoder for standard three-byte PS/2 mouse packets.
#[derive(Clone, Debug)]
pub struct MouseDecoder {
    bytes: [u8; 3],
    len: usize,
    packets: u32,
    resync_dropped: u32,
    overflow_dropped: u32,
}

impl MouseDecoder {
    pub const fn new() -> Self {
        Self {
            bytes: [0; 3],
            len: 0,
            packets: 0,
            resync_dropped: 0,
            overflow_dropped: 0,
        }
    }

    /// Consume one aux byte. Returns a packet only after all three bytes have
    /// arrived and both overflow flags are clear.
    pub fn push(&mut self, byte: u8) -> Option<MousePacket> {
        if self.len == 0 {
            if byte & (1 << 3) == 0 {
                self.resync_dropped = self.resync_dropped.saturating_add(1);
                return None;
            }
            self.bytes[0] = byte;
            self.len = 1;
            return None;
        }
        self.bytes[self.len] = byte;
        self.len += 1;
        if self.len != 3 {
            return None;
        }

        self.len = 0;
        let flags = self.bytes[0];
        if flags & 0b1100_0000 != 0 {
            self.overflow_dropped = self.overflow_dropped.saturating_add(1);
            return None;
        }

        // The sign flags are the ninth bit of each displacement. Use them
        // explicitly rather than assuming a malformed packet kept them in
        // sync with bit 7 of the low byte.
        let x = self.bytes[1] as i32;
        let y = self.bytes[2] as i32;
        let dx = if flags & (1 << 4) != 0 { x - 256 } else { x };
        let ps2_dy = if flags & (1 << 5) != 0 { y - 256 } else { y };
        let dy = -ps2_dy;
        self.packets = self.packets.saturating_add(1);
        Some(MousePacket {
            dx,
            dy,
            buttons: flags & 0b111,
        })
    }

    /// Discard a partial packet after the transport reports a lost aux byte.
    /// The next byte with bit 3 set starts a new packet.
    pub fn resync(&mut self) {
        self.len = 0;
    }

    pub fn packets(&self) -> u32 {
        self.packets
    }

    pub fn resync_dropped(&self) -> u32 {
        self.resync_dropped
    }

    pub fn overflow_dropped(&self) -> u32 {
        self.overflow_dropped
    }

    pub const fn work_aligned(&self) -> bool {
        self.len == 0
    }
}

impl Default for MouseDecoder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(decoder: &mut MouseDecoder, bytes: [u8; 3]) -> Option<MousePacket> {
        assert_eq!(decoder.push(bytes[0]), None);
        assert_eq!(decoder.push(bytes[1]), None);
        decoder.push(bytes[2])
    }

    #[test]
    fn decodes_motion_buttons_and_screen_y() {
        let mut d = MouseDecoder::new();
        assert_eq!(
            packet(&mut d, [0b0010_1001, 0x7f, 0xff]),
            Some(MousePacket {
                dx: 127,
                dy: 1,
                buttons: 1,
            })
        );
        assert_eq!(
            packet(&mut d, [0b0011_1110, 0x80, 0x80]),
            Some(MousePacket {
                dx: -128,
                dy: 128,
                buttons: 6,
            })
        );
        assert_eq!(
            packet(&mut d, [0x08, 0xff, 0x00]),
            Some(MousePacket {
                dx: 255,
                dy: 0,
                buttons: 0,
            })
        );
        assert_eq!(d.packets(), 3);
    }

    #[test]
    fn waits_for_sync_without_decoding_partial_packets() {
        let mut d = MouseDecoder::new();
        for byte in [0x00, 0x01, 0x02, 0x07] {
            assert_eq!(d.push(byte), None);
        }
        assert_eq!(d.resync_dropped(), 4);
        assert_eq!(packet(&mut d, [0x08, 3, 4]).unwrap().dx, 3);
        assert_eq!(d.resync_dropped(), 4);
    }

    #[test]
    fn drops_either_overflow_and_resynchronizes_on_the_next_packet() {
        let mut d = MouseDecoder::new();
        assert_eq!(packet(&mut d, [0x48, 0x12, 0x34]), None);
        assert_eq!(packet(&mut d, [0x88, 0x12, 0x34]), None);
        assert_eq!(d.overflow_dropped(), 2);
        assert_eq!(
            packet(&mut d, [0x08, 0x12, 0x34]),
            Some(MousePacket {
                dx: 18,
                dy: -52,
                buttons: 0,
            })
        );
    }

    #[test]
    fn a_valid_header_ending_in_zero_still_decodes() {
        let mut d = MouseDecoder::new();
        assert_eq!(
            packet(&mut d, [0x08, 0, 0]),
            Some(MousePacket {
                dx: 0,
                dy: 0,
                buttons: 0,
            })
        );
    }

    #[test]
    fn dropped_mid_packet_byte_resynchronizes_without_a_shifted_packet() {
        let mut d = MouseDecoder::new();
        assert_eq!(d.push(0x09), None);
        assert_eq!(d.push(0x11), None);
        // The transport drops the first packet's final byte (0x22). Its
        // resync marker must take effect before the next queued byte.
        d.resync();
        assert_eq!(d.push(0x08), None);
        assert_eq!(d.push(0x33), None);
        assert_eq!(
            d.push(0x44),
            Some(MousePacket {
                dx: 0x33,
                dy: -0x44,
                buttons: 0,
            })
        );
        assert_eq!(d.packets(), 1);
    }
}
