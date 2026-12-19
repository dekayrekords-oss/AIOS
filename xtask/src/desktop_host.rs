//! Host stand-ins for the `crate::` paths in `session.rs` and `assistant_window.rs`.
//!
//! Those files keep the guest paths. Compiled into this crate, `crate` is xtask,
//! so the unit tests re-export this module from the crate root. The rollback
//! fixture is a different crate and keeps its own stubs. None of this is linked
//! into the kernel.
//!
//! `boot`, `step_scheduler`, and `session::service` are compiled with those
//! files and are not called by the host tests. The items only they name stay
//! so those functions typecheck: `rdtsc`, `tsc_hz`, `peak_used_bytes`,
//! `sched_step`, `pop`, and `take_truncated`.

// `session.rs` and `assistant_window.rs` call `crate::kprintln!`. Exporting
// the macro puts that path at this crate's root for the unit tests. The body
// only typechecks the format string. The guest logger is a different crate.
#[macro_export]
macro_rules! kprintln {
    ($($arg:tt)*) => {{
        let _ = format_args!($($arg)*);
    }};
}

pub mod arch {
    pub mod x86_64 {
        pub mod apic {
            pub fn rdtsc() -> u64 {
                0
            }

            pub fn tsc_hz() -> u64 {
                0
            }
        }
    }
}

pub mod graphics {
    pub struct Descriptor {
        pub width: usize,
        pub height: usize,
    }

    pub fn descriptor() -> Option<Descriptor> {
        Some(Descriptor {
            width: 1280,
            height: 800,
        })
    }
}

pub mod mm {
    pub mod heap {
        pub fn size_bytes() -> usize {
            usize::MAX
        }

        pub fn used_bytes() -> usize {
            0
        }

        pub fn peak_used_bytes() -> usize {
            0
        }
    }
}

pub mod proc {
    pub fn sched_step() -> bool {
        false
    }
}

pub mod input {
    pub mod mirror {
        pub fn pop() -> Option<u8> {
            None
        }

        pub fn take_truncated() -> bool {
            false
        }
    }
}
