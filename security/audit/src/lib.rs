#![cfg_attr(not(test), no_std)]
//! The audit journey (ADR-0006): receipts on driver ops, bounded ring,
//! append-only ledger with before/after snapshot compare.
//!
//! A mutating op yields a `Receipt` that pins the authorizing grant nonce;
//! snapshots let a reader prove what changed and who authorized it.

extern crate alloc;

pub mod ledger;
pub mod receipt;
pub mod ring;
