//! `aios-bus`: user-space library for the AIOS robotics shared-memory bus.
//!
//! The wire format is [`header`] (`docs/ROBOTICS_BUS_SPEC.md` §4).  The three
//! transports are [`latest`] (Kind 1, four rotating buffers), [`ring`]
//! (Kind 2, single producer / single consumer with a separate tail region),
//! and [`pool`] (Kind 3, zero-copy frames carried by descriptors).
//! [`schema`] holds the small discovery-side helpers the registry (a separate
//! service) will use: topic-name validation and the compile-time schema id.
//!
//! On the AIOS user target, [`sys`] adds the types that own a `SYS_SHM_*`
//! mapping and use `userlib` for `shm_create`/`shm_map`/`shm_info`/`shm_unmap`/
//! `wait_word`/`wake_word`.  The core modules are syscall-free so the same
//! algorithms build and run under the host test suite; on the host a wait
//! reports "changed" and a wake is a no-op.
//!
//! ```ignore
//! use aios_bus::{header::Config, sys};
//!
//! let mut publisher = sys::LatestPublisher::create(
//!     Config::latest(0x1234, 1, 64).with_max_age_ns(50_000_000),
//! )?;
//! let handle = publisher.handle();          // grant READ to a subscriber
//! publisher.publish(&state_bytes, stamp_ns, trace_id)?;
//! ```

#![cfg_attr(not(test), no_std)]

pub mod header;
pub mod latest;
pub mod m1;
pub mod m2;
pub mod pool;
pub mod registry;
pub mod release;
pub mod ring;
pub mod schema;

#[cfg(all(target_arch = "x86_64", target_os = "none"))]
pub mod sys;

mod platform;

#[cfg(test)]
mod model;

pub use header::{
    Config, Error, Kind, Layout, Region, SampleHeader, SampleInfo, State, TailRegion, WaitResult,
    ABI_MAJOR, ABI_MINOR, FLAG_LOSSY, FLAG_SINGLE_WRITER, HEADER_PAGE, LATEST_BUFFERS, MAGIC,
    SAMPLE_HEADER,
};
pub use latest::{
    Publisher as LatestPublisher, Sample as LatestSample, Subscriber as LatestSubscriber,
};
pub use m1::{
    admit, freshness, lookup_topic, read_policy, register_topic, topic_def, AdvisorTarget, ClockNs,
    ControlCmd, DecodeError, Freshness, M1TelemetryRecord, PlantState, Principal, Right, TopicDef,
    ADVISOR_MAX_AGE_NS, ADVISOR_SCHEMA_ID, ADVISOR_SLOT, CONTROL_CMD_SCHEMA_ID, CONTROL_CMD_SLOT,
    PLANT_STATE_SCHEMA_ID, PLANT_STATE_SLOT, SCHEMA_VERSION, TELEMETRY_SCHEMA_ID, TELEMETRY_SLOT,
    TOPIC_ADVISOR_TARGET, TOPIC_CONTROL_CMD, TOPIC_PLANT_STATE, TOPIC_TELEMETRY,
};
// M2 names are prefixed so the M1 re-exports above stay unambiguous.
pub use m2::{
    admit as m2_admit, freshness as m2_freshness, lookup_topic as m2_lookup_topic,
    prompt_len as m2_prompt_len, read_policy as m2_read_policy,
    register_topic as m2_register_topic, topic_config as m2_topic_config,
    topic_def as m2_topic_def, with_prompt_len as m2_with_prompt_len, ContextDelta,
    ContextSnapshot, DecodeError as M2DecodeError, Freshness as M2Freshness, LlmRequest,
    LlmResponse, Principal as M2Principal, Right as M2Right, TopicDef as M2TopicDef,
    CONTEXT_DELTAS_SCHEMA_ID, CONTEXT_DELTAS_SLOT, CONTEXT_MAX_AGE_NS, CONTEXT_NOW_SCHEMA_ID,
    CONTEXT_NOW_SLOT, DELTA_FAULT, DELTA_GOAL, DELTA_STALE, DELTA_THERMAL, DELTA_VETO,
    LLM_REQUEST_SCHEMA_ID, LLM_REQUEST_SLOT, LLM_RESPONSE_SCHEMA_ID, LLM_RESPONSE_SLOT,
    NO_STOP_TOKEN, REQ_FLAG_PROMPT_TOKENS, REQ_FLAG_STOP_ON_EOS, REQ_FLAG_STREAM,
    RESP_STATUS_ABORTED, RESP_STATUS_DONE, RESP_STATUS_ERROR, RESP_STATUS_OK, RESP_STATUS_RUNNING,
    RESP_STATUS_PROMPT_TOO_LONG,
    TOPIC_CONTEXT_DELTAS, TOPIC_CONTEXT_NOW, TOPIC_LLM_REQUEST, TOPIC_LLM_RESPONSE,
};
pub use pool::{
    CheckedFrame as PoolCheckedFrame, Descriptor as FrameDescriptor, FrameInfo as PoolFrameInfo,
    FrameRead as PoolFrameRead, FrameWrite as PoolFrameWrite, Publisher as PoolPublisher,
    Subscriber as PoolSubscriber, DESCRIPTOR_BYTES as POOL_DESCRIPTOR_BYTES,
    DESCRIPTOR_SLOT_SIZE as POOL_DESCRIPTOR_SLOT_SIZE,
};
pub use registry::{
    validate_registration, Lookup, LookupError, Message as RegistryMessage, MsgType, Name,
    ReadPolicy, RegisterError, Registry, Status as RegistryStatus,
    HEADER_LEN as REGISTRY_HEADER_LEN, MAX_NAME as REGISTRY_MAX_NAME, MAX_TOPICS,
    MAX_TOPICS_PER_SENDER,
};
pub use ring::{
    Publisher as RingPublisher, Read as RingRead, ReadInfo as RingReadInfo,
    Subscriber as RingSubscriber,
};
pub use schema::{schema_id, validate_topic_name, SchemaExpectation, MAX_TOPIC_NAME};

#[cfg(test)]
pub(crate) mod test_support {
    use std::boxed::Box;

    /// A page-aligned host buffer standing in for a shared mapping.
    ///
    /// Heap-allocated on purpose: a [`crate::header::Region`] stores the
    /// address it was built from, so the backing bytes must not move when a
    /// test returns the buffer from a helper.
    #[repr(align(4096))]
    pub struct Aligned<const N: usize>(pub [u8; N]);

    impl<const N: usize> Aligned<N> {
        pub fn new() -> Box<Self> {
            Box::new(Aligned([0u8; N]))
        }
    }
}
