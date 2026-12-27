//! Phase 8-9: minimal desktop + compositor subsystem.
//!
//! `terminal` — text-mode terminal emulator (VT-100 subset, framebuffer console).
//! `vt_policy` — where the terminal's lock sits in the published lock
//! hierarchy (its class, rank, and the rules that make the rank safe).
//! `graph` — Phase 9 device graph (ROS-style nodes + directed edges).
//!
//! DESKTOP push (2026-12-10):
//! `wm` — the window manager and compositor core: pure, host-testable, no
//! device and no `crate::` item (DESKTOP-1).
//! `compositor` — the glue that puts `wm` on the GOP framebuffer; the only
//! desktop code that enters `graphics::with_surface` (DESKTOP-1).
//! `look` — the palette, the frame metrics and the text drawing (DESKTOP-6).
//! `layout` — where the session's windows go on a screen of a given size
//! (DESKTOP-3).
//! `termwin` — the shell's text grid as a window's content (DESKTOP-3).
//! `topbar`, `sysinfo` — the bar's and the info window's content (DESKTOP-3).
//! `info` — the data-provider contract behind the clock and the numbers
//! (provider: `info::read`; consumer: `session`).
//! `session` — the wiring: boot, the three windows, and the shell hosted in
//! the terminal window (DESKTOP-3).
//! `assistant` — the chat panel of the assistant window: transcript, input
//! line and per-request streaming, pure and host-testable (DESKTOP-7).
//! `assistant_window` — the panel in a real window: keys in, rows of damage
//! out (DESKTOP-7).
//! `llm_bridge` — the bounded, non-blocking kernel<->helper shuttle for the
//! assistant's LLM traffic: two single-producer rings and refusal counters,
//! pure and host-testable (DESKTOP-7).
//! `llm_bridge_glue` — the kernel that owns the shuttle region, spawns the
//! helper and the worker, and turns chunks into panel events (DESKTOP-7).
//! `llm_start_gate` — the pure start-attempt policy behind that glue, host-
//! testable like `assistant` and `llm_bridge` (DESKTOP-7).

pub mod assistant;
pub mod assistant_window;
pub mod compositor;
pub mod graph;
pub mod info;
pub mod launcher;
pub mod layout;
pub mod llm_bridge;
pub mod llm_bridge_glue;
pub mod llm_start_gate;
#[cfg(target_os = "uefi")]
pub(crate) mod local_assistant;
pub mod look;
#[cfg(target_os = "uefi")]
mod onboard;
#[cfg(target_os = "uefi")]
mod onboard_wire;
#[cfg(target_os = "uefi")]
mod robot_packet;
#[cfg(target_os = "uefi")]
mod robot_paint;
#[cfg(target_os = "uefi")]
mod robot_port;
#[cfg(target_os = "uefi")]
mod robot_view;
pub mod session;
#[cfg(target_os = "uefi")]
#[path = "../../../user/shared/slide_page.rs"]
mod slide_page;
pub mod sysinfo;
pub mod terminal;
pub mod termwin;
pub mod topbar;
#[cfg(target_os = "uefi")]
mod vision_feed;
#[cfg(target_os = "uefi")]
#[path = "../../../user/shared/vision_policy.rs"]
mod vision_policy;
#[cfg(target_os = "uefi")]
mod vision_scene;
#[cfg(target_os = "uefi")]
#[path = "../../../user/shared/vision_wire.rs"]
mod vision_wire;
pub mod vt_policy;
pub mod wm;
