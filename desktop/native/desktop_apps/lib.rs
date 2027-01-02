//! Shared production app types for the kernel's in-memory desktop.
#![no_std]
extern crate alloc;

#[path = "../../../kernel/src/desktop/wm.rs"]
pub mod wm;
#[path = "../../../kernel/src/desktop/look.rs"]
pub mod look;
#[path = "../../../kernel/src/desktop/client_windows.rs"]
pub mod clients;
#[path = "../../../kernel/src/desktop/app_surface.rs"]
pub mod app_surface;
#[path = "../../../kernel/src/desktop/files_client.rs"]
pub mod files_client;
#[path = "../../../kernel/src/desktop/notes_client.rs"]
pub mod notes_client;
