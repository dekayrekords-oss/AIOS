//! Builtin user-program images (Phase 2 ABI v1).
//!
//! User binaries are built by the `user/` workspace from `user/userlib` and
//! copied into `kernel/embedded/` by `scripts/build-user.sh`. The kernel
//! cannot enumerate a FAT volume yet (that's the block driver milestone), so
//! the ELF blobs ship inside the kernel image; `proc::spawn` loads them with
//! `crate::elf`.

/// (name, ELF bytes) for every embedded user binary.
pub const PROGRAMS: &[(&str, &[u8])] = &PROGRAM_TABLE;

// Give the table a single address. A promoted slice literal at each use can
// carry another copy of every ELF into that code generation unit's read-only data.
static PROGRAM_TABLE: [(&str, &[u8]); 34] = [
    ("hello", include_bytes!("../embedded/hello")),
    ("entry_gprs", include_bytes!("../embedded/entry_gprs")),
    ("primes", include_bytes!("../embedded/primes")),
    ("irq_probe", include_bytes!("../embedded/irq_probe")),
    ("echo", include_bytes!("../embedded/echo")),
    ("schedtask", include_bytes!("../embedded/schedtask")),
    ("badcap", include_bytes!("../embedded/badcap")),
    ("bus_pub", include_bytes!("../embedded/bus_pub")),
    ("bus_registry", include_bytes!("../embedded/bus_registry")),
    ("bus_sub", include_bytes!("../embedded/bus_sub")),
    ("llm_bridge", include_bytes!("../embedded/llm_bridge")),
    (
        "bad_kernel_read",
        include_bytes!("../embedded/bad_kernel_read"),
    ),
    (
        "bad_kernel_write",
        include_bytes!("../embedded/bad_kernel_write"),
    ),
    ("bad_pointer", include_bytes!("../embedded/bad_pointer")),
    (
        "bad_pointer_write",
        include_bytes!("../embedded/bad_pointer_write"),
    ),
    ("bad_syscall", include_bytes!("../embedded/bad_syscall")),
    (
        "privileged_instruction",
        include_bytes!("../embedded/privileged_instruction"),
    ),
    (
        "divide_by_zero",
        include_bytes!("../embedded/divide_by_zero"),
    ),
    (
        "invalid_opcode",
        include_bytes!("../embedded/invalid_opcode"),
    ),
    (
        "noncanonical_pointer",
        include_bytes!("../embedded/noncanonical_pointer"),
    ),
    ("nx_execution", include_bytes!("../embedded/nx_execution")),
    ("ro_text_write", include_bytes!("../embedded/ro_text_write")),
    ("syscall_safe", include_bytes!("../embedded/syscall_safe")),
    ("syscall_null", include_bytes!("../embedded/syscall_null")),
    (
        "syscall_unmapped",
        include_bytes!("../embedded/syscall_unmapped"),
    ),
    (
        "syscall_second_page",
        include_bytes!("../embedded/syscall_second_page"),
    ),
    (
        "syscall_ro_write",
        include_bytes!("../embedded/syscall_ro_write"),
    ),
    (
        "syscall_bad_rsp",
        include_bytes!("../embedded/syscall_bad_rsp"),
    ),
    ("m1_ai_worker", include_bytes!("../embedded/m1_ai_worker")),
    ("m1_rt_ctrl", include_bytes!("../embedded/m1_rt_ctrl")),
    (
        "world_projector",
        include_bytes!("../embedded/world_projector"),
    ),
    ("m2_llm_worker", include_bytes!("../embedded/m2_llm_worker")),
    ("imgfilter", include_bytes!("../embedded/imgfilter")),
    (
        "imgfilter_sse2",
        include_bytes!("../embedded/imgfilter_sse2"),
    ),
];

/// Find a program by name.
#[cfg(not(meow_native_image))] pub fn find(name: &str) -> Option<&'static [u8]> {
    for (n, bytes) in PROGRAMS {
        if *n == name {
            return Some(bytes);
        }
    }
    extra(name)
}

// Stage E6b: the guest battery's thread program. It is kept out of
// `PROGRAMS`, so the listed inventory is unchanged, and it is present only
// when `kernel/build.rs` found its ELF and set `cfg(thread_smoke_image)`.
#[cfg(thread_smoke_image)]
static THREAD_SMOKE: &[u8] = include_bytes!("../embedded/thread_smoke");

#[cfg(thread_smoke_image)]
fn extra(name: &str) -> Option<&'static [u8]> {
    (name == "thread_smoke").then_some(THREAD_SMOKE)
}

#[cfg(not(thread_smoke_image))]
fn extra(_name: &str) -> Option<&'static [u8]> {
    None
}

/// List program names (delimiter-separated).
pub fn list_names() -> alloc::string::String {
    let mut s = alloc::string::String::new();
    for (i, (n, _)) in PROGRAMS.iter().enumerate() {
        if i > 0 {
            s.push(' ');
        }
        s.push_str(n);
    }
    s
}

// Native C/C++ apps built by `sdk/native/build.sh` and installed under
// `kernel/embedded/native/`. Present only under `cfg(meow_native_image)`,
// which `kernel/build.rs` sets when both ELFs exist; like `thread_smoke` they
// stay out of `PROGRAMS`, so the listed inventory is unchanged.
#[cfg(meow_native_image)]
static MEOW_C: &[u8] = include_bytes!("../embedded/native/meow_c");

#[cfg(meow_native_image)]
static MEOW_CPP: &[u8] = include_bytes!("../embedded/native/meow_cpp");

/// Find a program by name (native build: the table, `extra`, then the native apps).
#[cfg(meow_native_image)]
pub fn find(name: &str) -> Option<&'static [u8]> {
    for (n, bytes) in PROGRAMS {
        if *n == name {
            return Some(bytes);
        }
    }
    extra(name).or(match name {
        "meow_c" => Some(MEOW_C),
        "meow_cpp" => Some(MEOW_CPP),
        _ => None,
    })
}
