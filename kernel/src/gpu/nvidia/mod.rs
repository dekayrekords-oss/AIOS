//! GPU-9 NVIDIA GSP-RM bring-up: pure, host-testable rules.
//!
//! Every module here has no `crate::` dependencies and no allocator, so
//! `xtask/src/gpu_tests.rs` compiles this exact tree through `#[path]` and
//! exercises the same arithmetic the kernel will run. Nothing in this tree is
//! declared by `kernel/src/main.rs`: there is no kernel wiring, so no guest
//! behaviour depends on it yet.
//!
//! Constants and field offsets cite the MIT `open-gpu-kernel-modules` tree at
//! pin `a4b95f6a2db0bba10ccaccef79190a3c18dcf14a` (driver `620.73.04`). Nothing
//! is derived from a firmware blob, which `LICENCE.nvidia` forbids
//! (`GPU_LICENCES.md` §7.1).
//!
//! | Module | GPU-9 plan step | What it holds |
//! |---|---|---|
//! | [`identify`] | 1 | GA102 classification, measured-BAR validation, the BAR1-vs-VA-window guard |
//! | [`regwin`] | 2 | the BAR0 UC register window and the BAR1 sub-range VA-window guard |
//! | [`framing`] | 3 | MCTP/NVDM headers, `GSP_MSG_QUEUE_ELEMENT`, `rpc_message_header_v03_00`, shared-block layout |
//! | `pagetable` | 4 | the shared queue block's PTE array build (host tests only until wired) |
//! | [`msgq`] | 5 | the SPSC ring send/receive protocol against a memory-region trait |
//! | [`rpcchain`] | 6 | the RPC object chain: GMCAPI handshake, ALLOC_ROOT/device/subdevice/compute, FREE |
//! | `wpr` | 7 | `GspFwWprMeta` and the WPR2 layout arithmetic (host tests only until wired) |
//! | [`events`] | 10 | GSP event decode and the timeout classifier |
//! | [`submit`] | 9 (stand-in half) | the compute push buffer: NV906F method headers, the C6C0 methods, the QMD version word, the notify address, and the interpreter the stand-in mirrors |
//! | [`standin`] | 4/5/6/9/10 | the QEMU stand-in's guest-facing contract (BAR1 control window, status bits) |

pub mod events;
pub mod framing;
pub mod identify;
pub mod msgq;
// Host-tested via `xtask/src/gpu_tests_nv.rs` (`#[cfg(test)]`); no kernel caller yet.
#[cfg(test)]
pub mod pagetable;
pub mod regwin;
pub mod rpcchain;
pub mod standin;
pub mod submit;
// Host-tested via `xtask/src/gpu_tests_nv.rs` (`#[cfg(test)]`); no kernel caller yet.
#[cfg(test)]
pub mod wpr;
