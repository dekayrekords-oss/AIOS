#![cfg_attr(not(test), no_std)]
//! The Phase 5 capability axis (ADR-0006 / SECURITY_MODEL.md).
//!
//! Each grant is a point on the axis
//! `(account × endpoint × op-set × lifetime)`, identified by a monotonic
//! nonce that crosses into audit receipts. Checks are deterministic code;
//! nothing about "may I?" is ever left to interpretation.

extern crate alloc;

pub mod cap;
pub mod grant;
pub mod opset;
