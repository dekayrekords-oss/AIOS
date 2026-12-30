//! Source guards for the thread modules in the kernel tree (Stage A).
//!
//! `kernel/src/thread_group.rs` imports `crate::sched_model`,
//! `crate::thread_model` and `crate::waitq_model`, so the kernel root has to
//! declare `thread_model` and `thread_group` under exactly those names. The
//! syscall entry module inside `thread_group.rs` stays behind a cfg that no
//! kernel build sets yet, and the kernel root must not set it.
//!
//! Only `std` and `include_str!` paths relative to this file are used, so the
//! file also compiles on its own with `rustc --test`.

const KERNEL_MAIN: &str = include_str!("../../kernel/src/main.rs");
const KERNEL_MANIFEST: &str = include_str!("../../kernel/Cargo.toml");
const CARGO_CONFIG: &str = include_str!("../../.cargo/config.toml");
const THREAD_GROUP: &str = include_str!("../../kernel/src/thread_group.rs");

const CFG_NAME: &str = "thread_words";

/// Drop `//` line comments, so prose cannot satisfy a guard.
fn code_only(source: &str) -> String {
    source
        .lines()
        .map(|line| line.split("//").next().unwrap_or(line))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Drop `#` comments from a TOML file, so prose cannot satisfy a guard.
fn toml_code_only(source: &str) -> String {
    source
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn test_kernel_root_declares_thread_model_and_group() {
    let main = code_only(KERNEL_MAIN);
    let block = "#[allow(dead_code)]\nmod waitq_model;\n\
                 #[allow(dead_code)]\nmod thread_model;\n\
                 #[allow(dead_code)]\nmod thread_group;\n";
    assert_eq!(
        main.matches(block).count(),
        1,
        "the kernel root must declare thread_model and thread_group right after waitq_model, \
         each with #[allow(dead_code)]"
    );
    for name in ["thread_model", "thread_group"] {
        assert_eq!(
            main.matches(&format!("mod {name};")).count(),
            1,
            "{name} must be declared exactly once"
        );
        assert!(
            !main.contains(&format!("pub mod {name};")),
            "{name} stays private to the kernel crate"
        );
    }
    assert!(
        !main.contains("#[path = \"thread_"),
        "the thread modules load from their own file names, not through #[path]"
    );

    // thread_group.rs reaches its siblings through these exact root paths.
    for import in [
        "use crate::sched_model::cpu_budget",
        "use crate::thread_model as policy",
        "use crate::waitq_model",
    ] {
        assert!(
            THREAD_GROUP.contains(import),
            "thread_group.rs no longer imports `{import}`; the root names must follow it"
        );
    }

    // One build-time equality check for every constant thread_model mirrors.
    let assert_at = main
        .find("const _: () = assert!(")
        .expect("the kernel root must assert the thread_model constants");
    let assertion = &main[assert_at..];
    let assertion = &assertion[..assertion.find(");").expect("assertion ends") + 2];
    for pair in [
        "thread_model::PAGE_SIZE == mm::PAGE_SIZE",
        "thread_model::USER_STACK_VA_TOP == mm::stack::USER_STACK_VA_TOP",
        "thread_model::USER_MIN == mm::audit::USER_MIN",
        "thread_model::USER_TOP == mm::audit::USER_TOP",
    ] {
        assert!(
            assertion.contains(pair),
            "the constant assertion must compare `{pair}`"
        );
    }
}

#[test]
fn test_kernel_root_never_names_thread_words() {
    assert!(
        !KERNEL_MAIN.contains(CFG_NAME),
        "kernel/src/main.rs must not name the entry cfg, not even in a comment"
    );
    assert!(
        !CARGO_CONFIG.contains(CFG_NAME),
        ".cargo/config.toml must not set the entry cfg"
    );

    // The manifest only declares the name for check-cfg; it never enables it.
    let manifest = toml_code_only(KERNEL_MANIFEST);
    let naming: Vec<&str> = manifest
        .lines()
        .filter(|line| line.contains(CFG_NAME))
        .collect();
    assert_eq!(
        naming,
        ["unexpected_cfgs = { level = \"warn\", check-cfg = ['cfg(thread_words)'] }"],
        "kernel/Cargo.toml may name the entry cfg only in its check-cfg declaration"
    );
    let lints_at = manifest
        .find("\n[lints.rust]\n")
        .expect("kernel/Cargo.toml must carry a [lints.rust] table");
    let declaration_at = manifest.find(naming[0]).expect("declaration present");
    assert!(
        lints_at < declaration_at
            && !manifest[lints_at + 1..declaration_at].contains("\n["),
        "the check-cfg declaration must sit inside [lints.rust]"
    );
}

#[test]
fn test_thread_entry_not_compiled_without_cfg() {
    assert!(
        !KERNEL_MAIN.contains("thread_entry"),
        "the kernel root must not reach thread_entry.rs directly"
    );
    assert_eq!(
        THREAD_GROUP.matches("thread_entry").count(),
        1,
        "thread_group.rs must name thread_entry.rs once, in its gated module"
    );
    assert_eq!(
        THREAD_GROUP
            .matches("#[cfg(thread_words)]\n#[path = \"thread_entry.rs\"]\npub mod entry;\n")
            .count(),
        1,
        "the entry module must stay behind #[cfg(thread_words)]"
    );
    assert_eq!(
        THREAD_GROUP.matches(CFG_NAME).count(),
        1,
        "thread_group.rs must gate on the entry cfg in exactly one place"
    );
}
