//! Milestone 1 wire records and the registry admission table for them.
//!
//! Payloads are fixed-size, little-endian and `#[repr(C)]`. Encode and decode
//! copy fields; they do not cast an unaligned buffer. Nothing in this module
//! allocates. On the user target, staleness calls [`crate::sys::clock_ns`]
//! (`fn clock_ns() -> u64`, `SYS_CLOCK_NS` = 38). Host tests inject a
//! [`ClockNs`] with the same signature.
//!
//! Admission is exact topic equality, not the registry's prefix match. A
//! `robot` grant would also allow `robot/ctrl/telemetry`, which `m1_ai_worker`
//! must not read.

use crate::header::{Config, Kind, SAMPLE_HEADER};
use crate::registry::{Lookup, LookupError, ReadPolicy, RegisterError, Registry};
use crate::schema::{schema_id, SchemaExpectation};

/// Schema major for every M1 record. A different major is a mismatch.
pub const SCHEMA_VERSION: u32 = 1;

pub const TOPIC_PLANT_STATE: &str = "robot/plant/state";
pub const TOPIC_ADVISOR_TARGET: &str = "ai/advisor/target";
pub const TOPIC_CONTROL_CMD: &str = "robot/ctrl/cmd";
pub const TOPIC_TELEMETRY: &str = "robot/ctrl/telemetry";

pub const PLANT_STATE_SCHEMA_ID: u64 = schema_id(TOPIC_PLANT_STATE, SCHEMA_VERSION);
pub const ADVISOR_SCHEMA_ID: u64 = schema_id(TOPIC_ADVISOR_TARGET, SCHEMA_VERSION);
pub const CONTROL_CMD_SCHEMA_ID: u64 = schema_id(TOPIC_CONTROL_CMD, SCHEMA_VERSION);
pub const TELEMETRY_SCHEMA_ID: u64 = schema_id(TOPIC_TELEMETRY, SCHEMA_VERSION);

/// Kind 1 slot: 32-byte sample header plus a 32-byte record.
pub const PLANT_STATE_SLOT: u32 = 64;
pub const ADVISOR_SLOT: u32 = 64;
pub const CONTROL_CMD_SLOT: u32 = 64;
/// Kind 2 slot: 32-byte sample header plus a 48-byte record, in the 128-byte
/// slot the milestone allows.
pub const TELEMETRY_SLOT: u32 = 128;

/// Hardware `max_age_ns` for `ai/advisor/target`. Callers may put a different
/// value in the topic header; the freshness check reads the header, not this
/// constant.
pub const ADVISOR_MAX_AGE_NS: u64 = 100_000_000;

const PLANT_BYTES: usize = 32;
const ADVISOR_BYTES: usize = 32;
const CONTROL_BYTES: usize = 32;
const TELEMETRY_BYTES: usize = 48;

/// 1D plant snapshot. Kind 1, written by `m1_rt_ctrl`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PlantState {
    pub tick: u64,
    pub pos_mm: i64,
    pub vel_mm_s: i64,
    pub obs_dist_mm: i64,
}

/// Advisory setpoint. Kind 1, written by `m1_ai_worker`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AdvisorTarget {
    pub inference_seq: u64,
    pub target_pos_mm: i64,
    pub max_vel_mm_s: i64,
    pub confidence_bp: u32,
    pub phase_flags: u32,
}

/// Command actually applied. Kind 1, written by `m1_rt_ctrl`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ControlCmd {
    pub tick: u64,
    pub applied_vel_mm_s: i64,
    pub vetoed: u8,
    pub stale_fallback: u8,
    pub _pad: [u8; 6],
    pub loop_jitter_ns: u64,
}

/// One telemetry sample. Kind 2, written by `m1_rt_ctrl`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct M1TelemetryRecord {
    pub tick: u64,
    pub wakeup_ns: u64,
    pub publish_ns: u64,
    pub jitter_ns: u64,
    pub trace_id: u64,
    pub flags: u32,
    pub _pad: u32,
}

const _: () = assert!(core::mem::size_of::<PlantState>() == PLANT_BYTES);
const _: () = assert!(core::mem::align_of::<PlantState>() == 8);
const _: () = assert!(core::mem::offset_of!(PlantState, tick) == 0);
const _: () = assert!(core::mem::offset_of!(PlantState, pos_mm) == 8);
const _: () = assert!(core::mem::offset_of!(PlantState, vel_mm_s) == 16);
const _: () = assert!(core::mem::offset_of!(PlantState, obs_dist_mm) == 24);
const _: () = assert!(PLANT_BYTES + SAMPLE_HEADER <= PLANT_STATE_SLOT as usize);

const _: () = assert!(core::mem::size_of::<AdvisorTarget>() == ADVISOR_BYTES);
const _: () = assert!(core::mem::align_of::<AdvisorTarget>() == 8);
const _: () = assert!(core::mem::offset_of!(AdvisorTarget, inference_seq) == 0);
const _: () = assert!(core::mem::offset_of!(AdvisorTarget, target_pos_mm) == 8);
const _: () = assert!(core::mem::offset_of!(AdvisorTarget, max_vel_mm_s) == 16);
const _: () = assert!(core::mem::offset_of!(AdvisorTarget, confidence_bp) == 24);
const _: () = assert!(core::mem::offset_of!(AdvisorTarget, phase_flags) == 28);
const _: () = assert!(ADVISOR_BYTES + SAMPLE_HEADER <= ADVISOR_SLOT as usize);

const _: () = assert!(core::mem::size_of::<ControlCmd>() == CONTROL_BYTES);
const _: () = assert!(core::mem::align_of::<ControlCmd>() == 8);
const _: () = assert!(core::mem::offset_of!(ControlCmd, tick) == 0);
const _: () = assert!(core::mem::offset_of!(ControlCmd, applied_vel_mm_s) == 8);
const _: () = assert!(core::mem::offset_of!(ControlCmd, vetoed) == 16);
const _: () = assert!(core::mem::offset_of!(ControlCmd, stale_fallback) == 17);
const _: () = assert!(core::mem::offset_of!(ControlCmd, _pad) == 18);
const _: () = assert!(core::mem::offset_of!(ControlCmd, loop_jitter_ns) == 24);
const _: () = assert!(CONTROL_BYTES + SAMPLE_HEADER <= CONTROL_CMD_SLOT as usize);

const _: () = assert!(core::mem::size_of::<M1TelemetryRecord>() == TELEMETRY_BYTES);
const _: () = assert!(core::mem::align_of::<M1TelemetryRecord>() == 8);
const _: () = assert!(core::mem::offset_of!(M1TelemetryRecord, tick) == 0);
const _: () = assert!(core::mem::offset_of!(M1TelemetryRecord, wakeup_ns) == 8);
const _: () = assert!(core::mem::offset_of!(M1TelemetryRecord, publish_ns) == 16);
const _: () = assert!(core::mem::offset_of!(M1TelemetryRecord, jitter_ns) == 24);
const _: () = assert!(core::mem::offset_of!(M1TelemetryRecord, trace_id) == 32);
const _: () = assert!(core::mem::offset_of!(M1TelemetryRecord, flags) == 40);
const _: () = assert!(core::mem::offset_of!(M1TelemetryRecord, _pad) == 44);
const _: () = assert!(TELEMETRY_BYTES + SAMPLE_HEADER <= TELEMETRY_SLOT as usize);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DecodeError {
    /// The buffer is not the record's fixed size.
    Truncated,
}

fn put_u64(buf: &mut [u8], off: usize, value: u64) {
    buf[off..off + 8].copy_from_slice(&value.to_le_bytes());
}

fn put_i64(buf: &mut [u8], off: usize, value: i64) {
    buf[off..off + 8].copy_from_slice(&value.to_le_bytes());
}

fn put_u32(buf: &mut [u8], off: usize, value: u32) {
    buf[off..off + 4].copy_from_slice(&value.to_le_bytes());
}

fn get_u64(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(buf[off..off + 8].try_into().unwrap())
}

fn get_i64(buf: &[u8], off: usize) -> i64 {
    i64::from_le_bytes(buf[off..off + 8].try_into().unwrap())
}

fn get_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
}

fn need(buf: &[u8], len: usize) -> Result<(), DecodeError> {
    if buf.len() == len {
        Ok(())
    } else {
        Err(DecodeError::Truncated)
    }
}

fn room(buf: &mut [u8], len: usize) -> Result<(), DecodeError> {
    if buf.len() >= len {
        Ok(())
    } else {
        Err(DecodeError::Truncated)
    }
}

impl PlantState {
    pub const BYTES: usize = PLANT_BYTES;

    pub fn to_bytes(self, out: &mut [u8]) -> Result<(), DecodeError> {
        room(out, Self::BYTES)?;
        put_u64(out, 0, self.tick);
        put_i64(out, 8, self.pos_mm);
        put_i64(out, 16, self.vel_mm_s);
        put_i64(out, 24, self.obs_dist_mm);
        Ok(())
    }

    pub fn from_bytes(buf: &[u8]) -> Result<Self, DecodeError> {
        need(buf, Self::BYTES)?;
        Ok(PlantState {
            tick: get_u64(buf, 0),
            pos_mm: get_i64(buf, 8),
            vel_mm_s: get_i64(buf, 16),
            obs_dist_mm: get_i64(buf, 24),
        })
    }
}

impl AdvisorTarget {
    pub const BYTES: usize = ADVISOR_BYTES;

    pub fn to_bytes(self, out: &mut [u8]) -> Result<(), DecodeError> {
        room(out, Self::BYTES)?;
        put_u64(out, 0, self.inference_seq);
        put_i64(out, 8, self.target_pos_mm);
        put_i64(out, 16, self.max_vel_mm_s);
        put_u32(out, 24, self.confidence_bp);
        put_u32(out, 28, self.phase_flags);
        Ok(())
    }

    pub fn from_bytes(buf: &[u8]) -> Result<Self, DecodeError> {
        need(buf, Self::BYTES)?;
        Ok(AdvisorTarget {
            inference_seq: get_u64(buf, 0),
            target_pos_mm: get_i64(buf, 8),
            max_vel_mm_s: get_i64(buf, 16),
            confidence_bp: get_u32(buf, 24),
            phase_flags: get_u32(buf, 28),
        })
    }
}

impl ControlCmd {
    pub const BYTES: usize = CONTROL_BYTES;

    pub fn to_bytes(self, out: &mut [u8]) -> Result<(), DecodeError> {
        room(out, Self::BYTES)?;
        put_u64(out, 0, self.tick);
        put_i64(out, 8, self.applied_vel_mm_s);
        out[16] = self.vetoed;
        out[17] = self.stale_fallback;
        out[18..24].copy_from_slice(&self._pad);
        put_u64(out, 24, self.loop_jitter_ns);
        Ok(())
    }

    pub fn from_bytes(buf: &[u8]) -> Result<Self, DecodeError> {
        need(buf, Self::BYTES)?;
        let mut pad = [0u8; 6];
        pad.copy_from_slice(&buf[18..24]);
        Ok(ControlCmd {
            tick: get_u64(buf, 0),
            applied_vel_mm_s: get_i64(buf, 8),
            vetoed: buf[16],
            stale_fallback: buf[17],
            _pad: pad,
            loop_jitter_ns: get_u64(buf, 24),
        })
    }
}

impl M1TelemetryRecord {
    pub const BYTES: usize = TELEMETRY_BYTES;

    pub fn to_bytes(self, out: &mut [u8]) -> Result<(), DecodeError> {
        room(out, Self::BYTES)?;
        put_u64(out, 0, self.tick);
        put_u64(out, 8, self.wakeup_ns);
        put_u64(out, 16, self.publish_ns);
        put_u64(out, 24, self.jitter_ns);
        put_u64(out, 32, self.trace_id);
        put_u32(out, 40, self.flags);
        put_u32(out, 44, self._pad);
        Ok(())
    }

    pub fn from_bytes(buf: &[u8]) -> Result<Self, DecodeError> {
        need(buf, Self::BYTES)?;
        Ok(M1TelemetryRecord {
            tick: get_u64(buf, 0),
            wakeup_ns: get_u64(buf, 8),
            publish_ns: get_u64(buf, 16),
            jitter_ns: get_u64(buf, 24),
            trace_id: get_u64(buf, 32),
            flags: get_u32(buf, 40),
            _pad: get_u32(buf, 44),
        })
    }
}

/// A failure in the controller's post-run telemetry check.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TelemetryAuditError {
    Schema,
    Gap,
    Payload,
    Record,
    Read,
}

/// Inspect the entire first batch after its sole publisher has stopped writing.
/// The world projector owns the live SPSC tail. Its reads advance the tail but
/// never erase a slot. Before the first wrap, tick n must still be in slot n
/// with sequence n + 1, even if the projector has drained the whole batch.
/// A longer run needs a separate recorder, not a partial replay of this ring.
pub fn audit_retained_telemetry(
    publisher: &mut crate::ring::Publisher,
    ticks: u64,
) -> Result<(), TelemetryAuditError> {
    use crate::header::SlotRead;
    use TelemetryAuditError::*;

    let data = publisher.region();
    let layout = data.layout();
    if layout.schema_id != TELEMETRY_SCHEMA_ID || layout.schema_version != SCHEMA_VERSION {
        return Err(Schema);
    }
    if ticks == 0 || ticks > publisher.capacity() || data.head() != ticks {
        return Err(Gap);
    }
    if publisher.tail_region().tail() > ticks {
        return Err(Read);
    }
    let mut payload = [0u8; M1TelemetryRecord::BYTES];
    // Capacity is a u32 slot count. The bound above makes this cast exact.
    for tick in 0..ticks {
        let slot = data.read_slot(tick as u32, &mut payload).map_err(|_| Read)?;
        let SlotRead::Sample(info) = slot else {
            return Err(Read);
        };
        if info.seq != tick + 1 {
            return Err(Gap);
        }
        if info.len != payload.len() {
            return Err(Payload);
        }
        let rec = M1TelemetryRecord::from_bytes(&payload).map_err(|_| Payload)?;
        if rec.tick != tick
            || rec.publish_ns < rec.wakeup_ns
            || rec.publish_ns != info.stamp_ns
            || rec.trace_id != info.trace_id
        {
            return Err(Record);
        }
    }
    Ok(())
}

/// Bus time in nanoseconds. The user-target clock is
/// [`crate::sys::clock_ns`], whose signature is `fn clock_ns() -> u64`
/// (monotonic nanoseconds since boot, 0 before TSC calibration). Host tests
/// pass a closure or a function of that same shape.
pub trait ClockNs {
    fn now_ns(&self) -> u64;
}

impl<F: Fn() -> u64> ClockNs for F {
    fn now_ns(&self) -> u64 {
        self()
    }
}

/// Same boundary as [`Sample`]: age `== max_age_ns` is fresh, and one
/// nanosecond past it is stale. `max_age_ns == 0` is never stale.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Freshness {
    Fresh { age_ns: u64 },
    Stale { age_ns: u64 },
}

pub fn freshness<C: ClockNs + ?Sized>(clock: &C, stamp_ns: u64, max_age_ns: u64) -> Freshness {
    let age_ns = clock.now_ns().saturating_sub(stamp_ns);
    if max_age_ns != 0 && age_ns > max_age_ns {
        Freshness::Stale { age_ns }
    } else {
        Freshness::Fresh { age_ns }
    }
}

/// Staleness using [`crate::sys::clock_ns`]. M1-1 fills that function from
/// `SYS_CLOCK_NS` (38); this call site does not change when the body does.
#[cfg(all(target_arch = "x86_64", target_os = "none"))]
pub fn freshness_now(stamp_ns: u64, max_age_ns: u64) -> Freshness {
    freshness(&crate::sys::clock_ns, stamp_ns, max_age_ns)
}

/// Who is asking the registry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Principal {
    /// `user/m1_rt_ctrl`
    RtCtrl,
    /// `user/m1_ai_worker`
    AiWorker,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Right {
    Read,
    Write,
}

const RT_WRITE: &[&str] = &[TOPIC_PLANT_STATE, TOPIC_CONTROL_CMD, TOPIC_TELEMETRY];
const RT_READ: &[&str] = &[TOPIC_ADVISOR_TARGET];
const AI_WRITE: &[&str] = &[TOPIC_ADVISOR_TARGET];
const AI_READ: &[&str] = &[TOPIC_PLANT_STATE, TOPIC_CONTROL_CMD];

/// Exact grant. A longer name under the same prefix is refused.
pub fn admit(principal: Principal, topic: &str, right: Right) -> bool {
    let allowed = match (principal, right) {
        (Principal::RtCtrl, Right::Write) => RT_WRITE,
        (Principal::RtCtrl, Right::Read) => RT_READ,
        (Principal::AiWorker, Right::Write) => AI_WRITE,
        (Principal::AiWorker, Right::Read) => AI_READ,
    };
    allowed.iter().any(|name| *name == topic)
}

/// Read capability installed for `principal`. Patterns are the exact topic
/// names. The registry still treats a pattern as a prefix, so a lookup of a
/// longer name must go through [`lookup_topic`], which checks [`admit`] first.
pub fn read_policy(principal: Principal) -> ReadPolicy {
    let mut policy = ReadPolicy::deny_all();
    let topics = match principal {
        Principal::RtCtrl => RT_READ,
        Principal::AiWorker => AI_READ,
    };
    for topic in topics {
        let added = policy.add(topic);
        debug_assert!(added);
    }
    policy
}

/// Canonical description of one M1 topic.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TopicDef {
    pub name: &'static str,
    pub kind: Kind,
    pub schema_id: u64,
    pub schema_version: u32,
    pub slot_size: u32,
    pub max_age_ns: u64,
}

pub fn topic_def(name: &str) -> Option<TopicDef> {
    Some(match name {
        TOPIC_PLANT_STATE => TopicDef {
            name: TOPIC_PLANT_STATE,
            kind: Kind::Latest,
            schema_id: PLANT_STATE_SCHEMA_ID,
            schema_version: SCHEMA_VERSION,
            slot_size: PLANT_STATE_SLOT,
            max_age_ns: 0,
        },
        TOPIC_ADVISOR_TARGET => TopicDef {
            name: TOPIC_ADVISOR_TARGET,
            kind: Kind::Latest,
            schema_id: ADVISOR_SCHEMA_ID,
            schema_version: SCHEMA_VERSION,
            slot_size: ADVISOR_SLOT,
            max_age_ns: ADVISOR_MAX_AGE_NS,
        },
        TOPIC_CONTROL_CMD => TopicDef {
            name: TOPIC_CONTROL_CMD,
            kind: Kind::Latest,
            schema_id: CONTROL_CMD_SCHEMA_ID,
            schema_version: SCHEMA_VERSION,
            slot_size: CONTROL_CMD_SLOT,
            max_age_ns: 0,
        },
        TOPIC_TELEMETRY => TopicDef {
            name: TOPIC_TELEMETRY,
            kind: Kind::Ring,
            schema_id: TELEMETRY_SCHEMA_ID,
            schema_version: SCHEMA_VERSION,
            slot_size: TELEMETRY_SLOT,
            max_age_ns: 0,
        },
        _ => return None,
    })
}

pub fn topic_config(name: &str) -> Option<Config> {
    let def = topic_def(name)?;
    let config = match def.kind {
        Kind::Latest => Config::latest(def.schema_id, def.schema_version, def.slot_size),
        Kind::Ring => Config::ring(def.schema_id, def.schema_version, def.slot_size, 16),
        Kind::Pool => return None,
    };
    Some(config.single_writer().with_max_age_ns(def.max_age_ns))
}

/// Register `name` if `principal` is its writer. The schema id and kind come
/// from [`topic_def`], not from the caller.
pub fn register_topic(
    registry: &mut Registry,
    principal: Principal,
    name: &str,
    region_size: u64,
    handle: u64,
) -> Result<Option<u64>, RegisterError> {
    if !admit(principal, name, Right::Write) {
        return Err(RegisterError::Unauthorized);
    }
    let def = topic_def(name).ok_or(RegisterError::InvalidName)?;
    registry.register(
        name,
        def.schema_id,
        def.schema_version,
        def.kind,
        region_size,
        handle,
    )
}

/// Look up `name` if `principal` may read it. A miss of the admission table
/// is [`LookupError::Denied`] even when the registry's own policy is wider.
pub fn lookup_topic(
    registry: &Registry,
    principal: Principal,
    name: &str,
) -> Result<Lookup, LookupError> {
    if !admit(principal, name, Right::Read) {
        return Err(LookupError::Denied);
    }
    let def = topic_def(name).ok_or(LookupError::NotFound)?;
    registry.lookup(
        name,
        SchemaExpectation::new(def.schema_id, def.schema_version),
    )
}

/// Default 1D obstacle position (mm) and CBF parameters for Milestone 1.
pub const DEFAULT_OBSTACLE_POS_MM: i64 = 1_000;
pub const DEFAULT_CBF_D_MIN_MM: i64 = 400;
pub const DEFAULT_CBF_ALPHA_PER_S: i64 = 2;
pub const DEFAULT_TRACK_KP_PER_S: i64 = 25;
pub const DEFAULT_DEADLINE_NS: u64 = 5_000_000;

/// Telemetry record flags bitmask (`M1TelemetryRecord.flags`).
pub const TELEM_FLAG_VETOED: u32 = 1 << 0;
pub const TELEM_FLAG_STALE_FALLBACK: u32 = 1 << 1;
pub const TELEM_FLAG_DEADLINE_MISS: u32 = 1 << 2;

/// Closed-form 1D Control Barrier Function (CBF) safety limit:
/// `v_limit = max(0, alpha_per_s * (obs_dist_mm - d_min_mm))`.
#[inline]
pub fn cbf_velocity_limit_mm_s(obs_dist_mm: i64, d_min_mm: i64, alpha_per_s: i64) -> i64 {
    let margin_mm = obs_dist_mm.saturating_sub(d_min_mm);
    if margin_mm <= 0 || alpha_per_s <= 0 {
        0
    } else {
        margin_mm.saturating_mul(alpha_per_s)
    }
}

/// Compute the nominal tracking velocity `v_cmd` (mm/s) from the current plant
/// position and a fresh [`AdvisorTarget`], then clamp it with the closed-form 1D
/// CBF safety limit `v_safe = min(v_cmd, alpha * (d_obs - d_min))`.
///
/// Returns `(v_safe_mm_s, vetoed)`.
#[inline]
pub fn apply_cbf_supervisor(
    plant: &PlantState,
    target: &AdvisorTarget,
    d_min_mm: i64,
    alpha_per_s: i64,
) -> (i64, bool) {
    let max_vel = target.max_vel_mm_s.max(0);
    let pos_err_mm = target.target_pos_mm.saturating_sub(plant.pos_mm);
    let v_cmd = pos_err_mm
        .saturating_mul(DEFAULT_TRACK_KP_PER_S)
        .clamp(-max_vel, max_vel);
    let v_limit = cbf_velocity_limit_mm_s(plant.obs_dist_mm, d_min_mm, alpha_per_s);
    if v_cmd > v_limit {
        (v_limit, true)
    } else {
        (v_cmd, false)
    }
}

/// Step the 1D plant by `dt_ms` milliseconds under `applied_vel_mm_s` toward a
/// stationary obstacle at `obstacle_pos_mm`, advancing `tick` to `next_tick`.
#[inline]
pub fn step_plant_1d(
    plant: &PlantState,
    applied_vel_mm_s: i64,
    dt_ms: i64,
    obstacle_pos_mm: i64,
    next_tick: u64,
) -> PlantState {
    let dt_ms = dt_ms.max(1);
    let mut delta_mm = (applied_vel_mm_s.saturating_mul(dt_ms)) / 1_000;
    if delta_mm == 0 && applied_vel_mm_s != 0 {
        delta_mm = applied_vel_mm_s.signum();
    }
    let next_pos = plant.pos_mm.saturating_add(delta_mm).min(obstacle_pos_mm);
    let next_obs_dist = obstacle_pos_mm.saturating_sub(next_pos).max(0);
    PlantState {
        tick: next_tick,
        pos_mm: next_pos,
        vel_mm_s: applied_vel_mm_s,
        obs_dist_mm: next_obs_dist,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::header::Region;
    use crate::latest::{Publisher, Sample, Subscriber};
    use crate::test_support::Aligned;

    fn plant() -> PlantState {
        PlantState {
            tick: 0x0807_0605_0403_0201,
            pos_mm: -1,
            vel_mm_s: 25,
            obs_dist_mm: 42,
        }
    }

    fn advisor() -> AdvisorTarget {
        AdvisorTarget {
            inference_seq: 7,
            target_pos_mm: -64,
            max_vel_mm_s: 1_000,
            confidence_bp: 9_500,
            phase_flags: 0x11,
        }
    }

    fn command() -> ControlCmd {
        ControlCmd {
            tick: 3,
            applied_vel_mm_s: -8,
            vetoed: 1,
            stale_fallback: 0,
            _pad: [0xAB; 6],
            loop_jitter_ns: 250_000,
        }
    }

    fn telemetry() -> M1TelemetryRecord {
        M1TelemetryRecord {
            tick: 9,
            wakeup_ns: 1_000,
            publish_ns: 1_400,
            jitter_ns: 400,
            trace_id: 0xAABB,
            flags: 0x3,
            _pad: 0,
        }
    }

    fn with_telemetry_ring(f: impl FnOnce(&mut crate::RingPublisher, &crate::RingSubscriber)) {
        let mut data_buf = Aligned::<8192>::new();
        let mut tail_buf = Aligned::<4096>::new();
        let config = topic_config(TOPIC_TELEMETRY).unwrap();
        // One producer, one consumer. Both mappings outlive their raw views.
        unsafe {
            let data = Region::init(data_buf.0.as_mut_ptr(), 8192, config).unwrap();
            let tail = crate::TailRegion::init(tail_buf.0.as_mut_ptr(), 4096).unwrap();
            let mut producer = crate::RingPublisher::new(data, tail).unwrap();
            let projector = crate::RingSubscriber::new(data, tail).unwrap();
            f(&mut producer, &projector);
        }
    }

    fn publish_tick(writer: &mut crate::RingPublisher, tick: u64) {
        let rec = M1TelemetryRecord {
            tick,
            ..telemetry()
        };
        let mut bytes = [0; M1TelemetryRecord::BYTES];
        rec.to_bytes(&mut bytes).unwrap();
        writer.publish(&bytes, rec.publish_ns, rec.trace_id).unwrap();
    }

    #[test]
    fn retained_telemetry_preserves_every_projector_prefix() {
        use TelemetryAuditError::Gap;

        for consumed in 0..=16 {
            with_telemetry_ring(|writer, projector| {
                assert_eq!(writer.capacity(), 16);
                let mut bytes = [0; M1TelemetryRecord::BYTES];
                let read_tick = |tick, bytes: &mut [u8]| {
                    let crate::RingRead::Sample(info) = projector.read(bytes).unwrap() else {
                        panic!("missing projector record");
                    };
                    assert_eq!(info.dropped, 0);
                    assert_eq!(M1TelemetryRecord::from_bytes(bytes).unwrap().tick, tick);
                };
                for tick in 0..16 {
                    publish_tick(writer, tick);
                    if tick < consumed {
                        read_tick(tick, &mut bytes);
                    }
                }
                let tail = projector.tail_region();
                assert_eq!(tail.tail(), consumed);
                let before = (tail.tail(), tail.notify(), writer.region().notify());
                assert_eq!(audit_retained_telemetry(writer, 16), Ok(()));
                assert_eq!((tail.tail(), tail.notify(), writer.region().notify()), before);
                for tick in consumed..16 {
                    read_tick(tick, &mut bytes);
                }
                assert_eq!(projector.read(&mut bytes), Ok(crate::RingRead::Empty));
                assert_eq!(audit_retained_telemetry(writer, 16), Ok(()));
                publish_tick(writer, 16);
                assert_eq!(audit_retained_telemetry(writer, 16), Err(Gap));
                assert_eq!(audit_retained_telemetry(writer, 17), Err(Gap));
                read_tick(16, &mut bytes);
            });
        }
    }

    #[test]
    fn retained_telemetry_rejects_corrupt_ring_state() {
        use TelemetryAuditError::*;
        for (seq, tail_pos, foreign, error) in [
            (2, 0, false, Gap),
            (1, 2, false, Read),
            (1, 0, true, Schema),
        ] {
            let mut data_buf = Aligned::<8192>::new();
            let mut tail_buf = Aligned::<4096>::new();
            let mut config = topic_config(TOPIC_TELEMETRY).unwrap();
            if foreign {
                config.schema_id = PLANT_STATE_SCHEMA_ID;
            }
            let mut payload = [0; M1TelemetryRecord::BYTES];
            let mut rec = telemetry();
            rec.tick = 0;
            rec.to_bytes(&mut payload).unwrap();
            // Construct the broken fixture before transferring the only
            // writer view. No subscriber or live producer races these writes.
            unsafe {
                let data = Region::init(data_buf.0.as_mut_ptr(), 8192, config).unwrap();
                let tail = crate::TailRegion::init(tail_buf.0.as_mut_ptr(), 4096).unwrap();
                data.write_sample(0, seq, rec.publish_ns, 0, rec.trace_id, &payload)
                    .unwrap();
                data.set_head(1);
                tail.set_tail(tail_pos);
                let mut writer = crate::RingPublisher::new(data, tail).unwrap();
                assert_eq!(audit_retained_telemetry(&mut writer, 1), Err(error));
            }
        }
    }

    #[test]
    fn retained_telemetry_rejects_missing_short_and_inconsistent_samples() {
        use TelemetryAuditError::*;
        with_telemetry_ring(|writer, _| {
            assert_eq!(audit_retained_telemetry(writer, 0), Err(Gap));
            publish_tick(writer, 0);
            assert_eq!(audit_retained_telemetry(writer, 2), Err(Gap));
            writer.publish(&[1], 1, 1).unwrap();
            assert_eq!(audit_retained_telemetry(writer, 2), Err(Payload));
        });
        for bad in 0..4 {
            with_telemetry_ring(|writer, _| {
                let mut rec = telemetry();
                rec.tick = if bad == 0 { 1 } else { 0 };
                if bad == 1 {
                    rec.wakeup_ns = rec.publish_ns + 1;
                }
                let mut bytes = [0; M1TelemetryRecord::BYTES];
                rec.to_bytes(&mut bytes).unwrap();
                let stamp = rec.publish_ns + u64::from(bad == 2);
                let trace = rec.trace_id + u64::from(bad == 3);
                writer.publish(&bytes, stamp, trace).unwrap();
                assert_eq!(audit_retained_telemetry(writer, 1), Err(Record));
                assert_eq!(writer.tail_region().tail(), 0);
            });
        }
    }

    #[test]
    fn records_round_trip_little_endian() {
        let mut buf = [0u8; 64];
        plant().to_bytes(&mut buf).unwrap();
        assert_eq!(&buf[..8], &0x0807_0605_0403_0201u64.to_le_bytes());
        assert_eq!(&buf[8..16], &(-1i64).to_le_bytes());
        assert_eq!(
            PlantState::from_bytes(&buf[..PlantState::BYTES]).unwrap(),
            plant()
        );

        advisor().to_bytes(&mut buf).unwrap();
        assert_eq!(&buf[24..28], &9_500u32.to_le_bytes());
        assert_eq!(
            AdvisorTarget::from_bytes(&buf[..AdvisorTarget::BYTES]).unwrap(),
            advisor()
        );

        command().to_bytes(&mut buf).unwrap();
        assert_eq!(buf[16], 1);
        assert_eq!(&buf[18..24], &[0xAB; 6]);
        assert_eq!(
            ControlCmd::from_bytes(&buf[..ControlCmd::BYTES]).unwrap(),
            command()
        );

        telemetry().to_bytes(&mut buf).unwrap();
        assert_eq!(&buf[32..40], &0xAABBu64.to_le_bytes());
        assert_eq!(
            M1TelemetryRecord::from_bytes(&buf[..M1TelemetryRecord::BYTES]).unwrap(),
            telemetry()
        );
    }

    #[test]
    fn a_short_or_long_buffer_is_refused() {
        let mut short = [0u8; 31];
        assert_eq!(plant().to_bytes(&mut short), Err(DecodeError::Truncated));
        assert_eq!(
            PlantState::from_bytes(&[0u8; 31]),
            Err(DecodeError::Truncated)
        );
        assert_eq!(
            PlantState::from_bytes(&[0u8; 33]),
            Err(DecodeError::Truncated)
        );
        assert_eq!(
            M1TelemetryRecord::from_bytes(&[0u8; 47]),
            Err(DecodeError::Truncated)
        );
        let mut wide = [0u8; 64];
        assert!(telemetry().to_bytes(&mut wide).is_ok());
    }

    #[test]
    fn schema_ids_follow_the_topic_and_version() {
        assert_eq!(PLANT_STATE_SCHEMA_ID, schema_id(TOPIC_PLANT_STATE, 1));
        assert_ne!(PLANT_STATE_SCHEMA_ID, schema_id(TOPIC_PLANT_STATE, 2));
        assert_ne!(PLANT_STATE_SCHEMA_ID, ADVISOR_SCHEMA_ID);
        assert_ne!(CONTROL_CMD_SCHEMA_ID, TELEMETRY_SCHEMA_ID);
        let def = topic_def(TOPIC_TELEMETRY).unwrap();
        assert_eq!(def.kind, Kind::Ring);
        assert_eq!(def.slot_size, TELEMETRY_SLOT);
        assert_eq!(
            topic_def(TOPIC_ADVISOR_TARGET).unwrap().max_age_ns,
            ADVISOR_MAX_AGE_NS
        );
        assert!(topic_def("robot/plant/state/extra").is_none());
    }

    #[test]
    fn freshness_matches_the_sample_boundary() {
        let stamp = 1_000u64;
        let max_age = ADVISOR_MAX_AGE_NS;
        let at_limit = stamp + max_age;
        let past = at_limit + 1;
        assert_eq!(
            freshness(&|| at_limit, stamp, max_age),
            Freshness::Fresh { age_ns: max_age }
        );
        assert_eq!(
            freshness(&|| past, stamp, max_age),
            Freshness::Stale {
                age_ns: max_age + 1
            }
        );
        assert_eq!(
            freshness(&|| u64::MAX, stamp, 0),
            Freshness::Fresh {
                age_ns: u64::MAX - stamp
            }
        );
        // A stamp ahead of the clock is age 0, not a wrap.
        assert_eq!(
            freshness(&|| 10, 11, max_age),
            Freshness::Fresh { age_ns: 0 }
        );
        // Same shape as `sdk/bus::sys::clock_ns() -> u64`. No captures.
        fn clock_ns() -> u64 {
            1_000 + ADVISOR_MAX_AGE_NS + 1
        }
        assert_eq!(
            freshness(&clock_ns, 1_000, ADVISOR_MAX_AGE_NS),
            Freshness::Stale {
                age_ns: ADVISOR_MAX_AGE_NS + 1
            }
        );
    }

    #[test]
    fn advisor_sample_is_fresh_on_the_age_limit_and_stale_past_it() {
        let mut buf = Aligned::<8192>::new();
        let config = topic_config(TOPIC_ADVISOR_TARGET).unwrap();
        assert_eq!(config.max_age_ns, ADVISOR_MAX_AGE_NS);
        assert_eq!(config.schema_id, ADVISOR_SCHEMA_ID);
        let region = unsafe { Region::init(buf.0.as_mut_ptr(), 8192, config) }.unwrap();
        let mut publisher = unsafe { Publisher::new(region) }.unwrap();
        let subscriber = unsafe { Subscriber::new(region) }.unwrap();

        let mut payload = [0u8; AdvisorTarget::BYTES];
        advisor().to_bytes(&mut payload).unwrap();
        let stamp = 5_000u64;
        publisher.publish(&payload, stamp, 99).unwrap();

        let mut out = [0u8; 64];
        let at_limit = stamp + ADVISOR_MAX_AGE_NS;
        let sample = subscriber.latest(at_limit, &mut out).unwrap();
        assert!(matches!(sample, Sample::Fresh(_)));
        assert_eq!(
            freshness(&|| at_limit, stamp, ADVISOR_MAX_AGE_NS),
            Freshness::Fresh {
                age_ns: ADVISOR_MAX_AGE_NS
            }
        );
        assert_eq!(
            AdvisorTarget::from_bytes(&out[..AdvisorTarget::BYTES]).unwrap(),
            advisor()
        );

        let past = at_limit + 1;
        match subscriber.latest(past, &mut out).unwrap() {
            Sample::Stale { info, age_ns } => {
                assert_eq!(info.stamp_ns, stamp);
                assert_eq!(info.trace_id, 99);
                assert_eq!(age_ns, ADVISOR_MAX_AGE_NS + 1);
                assert_eq!(
                    freshness(&|| past, stamp, ADVISOR_MAX_AGE_NS),
                    Freshness::Stale { age_ns }
                );
            }
            other => panic!("expected Stale, got {other:?}"),
        }
    }

    #[test]
    fn registry_admission_splits_rt_write_from_ai_read() {
        let mut reg = Registry::with_policy(read_policy(Principal::AiWorker));
        register_topic(&mut reg, Principal::RtCtrl, TOPIC_PLANT_STATE, 8192, 1).unwrap();
        register_topic(&mut reg, Principal::RtCtrl, TOPIC_CONTROL_CMD, 8192, 2).unwrap();
        register_topic(&mut reg, Principal::RtCtrl, TOPIC_TELEMETRY, 8192, 3).unwrap();
        register_topic(&mut reg, Principal::AiWorker, TOPIC_ADVISOR_TARGET, 8192, 4).unwrap();

        assert_eq!(
            register_topic(&mut reg, Principal::AiWorker, TOPIC_CONTROL_CMD, 8192, 5),
            Err(RegisterError::Unauthorized)
        );
        assert_eq!(
            register_topic(&mut reg, Principal::AiWorker, TOPIC_PLANT_STATE, 8192, 6),
            Err(RegisterError::Unauthorized)
        );
        assert_eq!(
            register_topic(&mut reg, Principal::AiWorker, TOPIC_TELEMETRY, 8192, 7),
            Err(RegisterError::Unauthorized)
        );
        assert_eq!(
            register_topic(&mut reg, Principal::RtCtrl, TOPIC_ADVISOR_TARGET, 8192, 8),
            Err(RegisterError::Unauthorized)
        );
        // The refused command registration did not replace the owner's handle.
        assert_eq!(
            reg.lookup(
                TOPIC_CONTROL_CMD,
                SchemaExpectation::new(CONTROL_CMD_SCHEMA_ID, SCHEMA_VERSION)
            )
            .unwrap()
            .handle,
            2
        );

        let plant = lookup_topic(&reg, Principal::AiWorker, TOPIC_PLANT_STATE).unwrap();
        assert_eq!(plant.handle, 1);
        assert_eq!(plant.kind, Kind::Latest);
        assert_eq!(plant.schema_id, PLANT_STATE_SCHEMA_ID);
        let cmd = lookup_topic(&reg, Principal::AiWorker, TOPIC_CONTROL_CMD).unwrap();
        assert_eq!(cmd.handle, 2);

        assert_eq!(
            lookup_topic(&reg, Principal::AiWorker, TOPIC_TELEMETRY),
            Err(LookupError::Denied)
        );
        assert_eq!(
            lookup_topic(&reg, Principal::AiWorker, TOPIC_ADVISOR_TARGET),
            Err(LookupError::Denied)
        );
        assert_eq!(
            reg.lookup(
                TOPIC_TELEMETRY,
                SchemaExpectation::new(TELEMETRY_SCHEMA_ID, SCHEMA_VERSION)
            ),
            Err(LookupError::Denied)
        );
        // Prefix leakage is not an M1 grant.
        assert!(!admit(
            Principal::AiWorker,
            "robot/plant/state/extra",
            Right::Read
        ));
        assert_eq!(
            lookup_topic(&reg, Principal::AiWorker, "robot/plant/state/extra"),
            Err(LookupError::Denied)
        );

        assert!(admit(Principal::RtCtrl, TOPIC_PLANT_STATE, Right::Write));
        assert!(admit(Principal::RtCtrl, TOPIC_CONTROL_CMD, Right::Write));
        assert!(admit(Principal::RtCtrl, TOPIC_TELEMETRY, Right::Write));
        assert!(admit(Principal::RtCtrl, TOPIC_ADVISOR_TARGET, Right::Read));
        assert!(!admit(
            Principal::RtCtrl,
            TOPIC_ADVISOR_TARGET,
            Right::Write
        ));
        assert!(admit(
            Principal::AiWorker,
            TOPIC_ADVISOR_TARGET,
            Right::Write
        ));
        assert!(!admit(Principal::AiWorker, TOPIC_TELEMETRY, Right::Read));

        let mut rt = Registry::with_policy(read_policy(Principal::RtCtrl));
        register_topic(&mut rt, Principal::AiWorker, TOPIC_ADVISOR_TARGET, 8192, 4).unwrap();
        let advisor = lookup_topic(&rt, Principal::RtCtrl, TOPIC_ADVISOR_TARGET).unwrap();
        assert_eq!(advisor.handle, 4);
        assert_eq!(advisor.schema_id, ADVISOR_SCHEMA_ID);
        assert_eq!(
            lookup_topic(&rt, Principal::RtCtrl, TOPIC_PLANT_STATE),
            Err(LookupError::Denied)
        );
        assert_eq!(
            lookup_topic(&rt, Principal::RtCtrl, TOPIC_CONTROL_CMD),
            Err(LookupError::Denied)
        );
        assert_eq!(
            lookup_topic(&rt, Principal::RtCtrl, TOPIC_TELEMETRY),
            Err(LookupError::Denied)
        );
        assert!(!read_policy(Principal::RtCtrl).permits(TOPIC_TELEMETRY));
    }

    #[test]
    fn cbf_supervisor_clamps_unsafe_advisor_and_allows_safe_tracking() {
        let p = PlantState {
            tick: 0,
            pos_mm: 0,
            vel_mm_s: 0,
            obs_dist_mm: DEFAULT_OBSTACLE_POS_MM,
        };
        let safe_target = AdvisorTarget {
            inference_seq: 0,
            target_pos_mm: 8,
            max_vel_mm_s: 500,
            confidence_bp: 9_000,
            phase_flags: 0,
        };
        let (v_safe, vetoed) = apply_cbf_supervisor(
            &p,
            &safe_target,
            DEFAULT_CBF_D_MIN_MM,
            DEFAULT_CBF_ALPHA_PER_S,
        );
        assert!(!vetoed);
        assert_eq!(v_safe, 200);

        let unsafe_target = AdvisorTarget {
            inference_seq: 4,
            target_pos_mm: p.pos_mm + 1_000_000,
            max_vel_mm_s: 5_000,
            confidence_bp: 1_000,
            phase_flags: 1,
        };
        let (v_clamped, vetoed) = apply_cbf_supervisor(
            &p,
            &unsafe_target,
            DEFAULT_CBF_D_MIN_MM,
            DEFAULT_CBF_ALPHA_PER_S,
        );
        assert!(vetoed);
        assert_eq!(v_clamped, 1_200);

        // At or inside d_min, the barrier clamps forward speed to 0.
        let at_barrier = PlantState {
            tick: 5,
            pos_mm: 600,
            vel_mm_s: 100,
            obs_dist_mm: DEFAULT_CBF_D_MIN_MM,
        };
        let (v_zero, vetoed_at_barrier) = apply_cbf_supervisor(
            &at_barrier,
            &unsafe_target,
            DEFAULT_CBF_D_MIN_MM,
            DEFAULT_CBF_ALPHA_PER_S,
        );
        assert!(vetoed_at_barrier);
        assert_eq!(v_zero, 0);

        let next = step_plant_1d(&p, v_clamped, 2, DEFAULT_OBSTACLE_POS_MM, 1);
        assert_eq!(next.tick, 1);
        assert_eq!(next.pos_mm, 2);
        assert_eq!(next.vel_mm_s, 1_200);
        assert_eq!(next.obs_dist_mm, 998);
    }
}
