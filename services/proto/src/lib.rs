#![cfg_attr(not(test), no_std)]
//! AIOS Phase 5 service protocol (ADR-0006).
//!
//! Drivers are capability-gated services: an `EndpointId` owns a closed
//! `OpTable`, requests travel as typed `Frame`s, and the `ServiceRegistry`
//! runs a `CapabilityGate` before every dispatch. This crate is pure, host
//! testable, and consumed by the kernel once the Phase-2 IPC layer lands.

extern crate alloc;

pub mod catalog;
pub mod dispatch;
pub mod envelope;
pub mod frame;
pub mod ids;
pub mod op;
pub mod registry;
