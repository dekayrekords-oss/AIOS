//! Source guards for Stage E0, over the real kernel sources.
//!
//! S3: `live::Live::leaf`, the walk behind syscalls 43-46, is the every-level
//! `walk_user_page` over `mm::vmm::read_entry`, and nothing else.
//! S2: an accepted set-TLS (46) installs its base under G1 through
//! `proc::set_current_fs_base_locked`, which checks the base, saves it in the
//! thread and loads `IA32_FS_BASE`; `run_thread` loads the saved base at every
//! switch-in, and a new or reaped thread starts from 0.
//!
//! `proc.rs` cannot build on the host, so the per-task rule is also run once
//! as a model below; the guards pin the real code to the same steps.
//!
//! Only `std` and `include_str!` paths relative to this file are used, so the
//! file also compiles on its own with `rustc --test`.

const GLUE: &str = include_str!("../../kernel/src/thread_kernel.rs");
const PROC: &str = include_str!("../../kernel/src/proc.rs");

/// The text from `start` up to, not including, the next `end`.
fn between<'a>(source: &'a str, start: &str, end: &str) -> &'a str {
    let at = once(source, start);
    let rest = &source[at..];
    let stop = rest
        .find(end)
        .unwrap_or_else(|| panic!("missing `{end}` after `{start}`"));
    &rest[..stop]
}

/// Offset of `needle`, which must occur exactly once in `text`.
fn once(text: &str, needle: &str) -> usize {
    assert_eq!(text.matches(needle).count(), 1, "`{needle}` must appear exactly once");
    text.find(needle).unwrap_or(0)
}

fn in_order(text: &str, needles: &[&str]) {
    let at: Vec<usize> = needles.iter().map(|n| once(text, n)).collect();
    assert!(at.windows(2).all(|w| w[0] < w[1]), "out of order: {needles:?}");
}

#[test]
fn test_live_leaf_is_the_every_level_walk() {
    let live = between(GLUE, "#[cfg(target_os = \"uefi\")]\npub(crate) mod live {", "\n}\n");
    once(
        live,
        "        fn leaf(&self, pin: &AspacePin, page: u64) -> Option<Leaf> {\n            \
         super::walk_user_page(pin.pml4(), page, crate::mm::vmm::read_entry)\n        }\n",
    );
    // The walk itself is outside `live`, so the host suites build and run it.
    let walk = once(GLUE, "pub fn walk_user_page(pml4: u64, page: u64, read: impl Fn(u64, usize) -> u64) -> Option<Leaf> {");
    assert!(walk < once(GLUE, "#[cfg(target_os = \"uefi\")]\npub(crate) mod live {"));
    let body = between(GLUE, "pub fn walk_user_page(", "\n}\n");
    for needle in [
        "for level in 0..4u32 {",
        "if entry & PRESENT == 0 {\n            return None;",
        "user &= entry & USER != 0;",
        "writable &= entry & WRITABLE != 0;",
        "executable &= entry & NO_EXECUTE == 0;",
        "if large && level == 0 {\n            return None;",
    ] {
        once(body, needle);
    }
    for (name, value) in [("PRESENT", "1;"), ("WRITABLE", "1 << 1;"), ("USER", "1 << 2;"), ("LARGE", "1 << 7;"),
                          ("NO_EXECUTE", "1 << 63;"), ("ADDRESS", "0x000f_ffff_ffff_f000;")] {
        once(GLUE, &format!("const {name}: u64 = {value}\n"));
    }
    assert_eq!(GLUE.matches("vmm::walk(").count(), 0, "the leaf-only walk is gone");
    assert_eq!(GLUE.matches("fn leaf(").count(), 3, "the trait, `Pinned` and `Live` only");
}

#[test]
fn test_set_tls_installs_under_g1() {
    let run = between(GLUE, "pub fn run<K: Kernel>", "\npub fn call<");
    in_order(run, &[
        "let mut g1 = k.lock();",
        "let route = table.settle(who.pid, frame, result);",
        "if frame.rax == SET_TLS && matches!(route, Route::Return(_)) {",
        "if policy::tls_base_valid(frame.rdi) && K::install_tls(&mut g1, frame.rdi) {",
        "Err(Fault::Invalid)",
        "drop(g1);",
    ]);
    assert_eq!(GLUE.matches("install_tls(").count(), 3, "trait, run, Live");
    once(GLUE, "    fn install_tls(guard: &mut Self::Guard, base: u64) -> bool;\n");
    once(
        GLUE,
        "        fn install_tls(guard: &mut SchedGuard, base: u64) -> bool {\n            \
         proc::set_current_fs_base_locked(guard, base)\n        }\n",
    );
}

#[test]
fn test_proc_saves_fs_base_per_thread() {
    let thread = between(PROC, "struct Thread {\n", "\n}\n");
    once(thread, "    fs_base: u64,\n");
    let empty = between(PROC, "impl Thread {\n", "\n}\n");
    once(empty, "            fs_base: 0,\n");
    // Every write: spawn and reap reset it, set-TLS sets it, and (Stage
    // E5b) a spawned thread starts with the TLS base of its spawn.
    assert_eq!(PROC.matches(".fs_base = ").count(), 4);
    let spawned = between(PROC, "pub(crate) fn spawn_user_thread_locked(", "\n}\n");
    once(spawned, "        t.fs_base = start.tls;\n");
    // Stage E4c1: the spawn reset is factored into `init_thread_slot_locked`.
    once(PROC, "    t.fpu.init_clean();\n    t.fs_base = 0;\n");
    // Stage E4c2: the reap reset is factored into `clear_thread_slot_locked`.
    once(PROC, "    t.fpu.sanitize_zero();\n    t.fs_base = 0;\n");
    once(PROC, "    threads(sg)[tid as usize].fs_base = base;\n");
}

#[test]
fn test_proc_loads_fs_base_at_every_switch_in() {
    let body = between(PROC, "\nfn run_thread(tid: u16) {", "\nfn finish_thread(");
    in_order(body, &[
        "                t.fs_base,\n",
        "let Some((cr3, has_ctx, entry, user_rsp, argc, argv, saved, enter_pid, fpu_ptr, fs_base)) =",
        "    write_fs_base(fs_base);\n",
        "let _code = if has_ctx {",
        "arch::x86_64::resume_user(",
        "arch::jump_user(",
    ]);
    assert_eq!(PROC.matches("write_fs_base(").count(), 3, "definition, set-TLS, switch-in");
}

#[test]
fn test_proc_fs_base_write_is_checked() {
    let write = between(PROC, "\nfn write_fs_base(base: u64) -> bool {", "\n}\n");
    in_order(write, &[
        "const IA32_FS_BASE: u32 = 0xC000_0100;",
        "if !canonical_user(base) {\n        return false;\n    }",
        "\"wrmsr\",",
        "in(\"ecx\") IA32_FS_BASE,",
        "in(\"eax\") base as u32,",
        "in(\"edx\") (base >> 32) as u32,",
    ]);
    let set = between(PROC, "\npub(crate) fn set_current_fs_base_locked(sg: &mut SchedGuard, base: u64) -> bool {", "\n}\n");
    in_order(set, &[
        "if !canonical_user(base) {\n        return false;\n    }",
        "percpu::current().current_thread",
        "resolve_thread_locked(sg, packed)",
        "threads(sg)[tid as usize].fs_base = base;",
        "write_fs_base(base)",
    ]);
    once(PROC, "fn canonical_user(addr: u64) -> bool {\n    addr >> 47 == 0\n}\n");
    assert_eq!(PROC.matches("\"wrmsr\"").count(), 1, "one MSR write in proc.rs");
    assert_eq!(PROC.matches("set_current_fs_base_locked(").count(), 1, "called from the glue only");
}

/// The per-task rule of `proc.rs`, run as a model: one MSR, two threads.
struct Cpu {
    msr: u64,
    writes: u32,
    saved: [u64; 2],
}

impl Cpu {
    fn canonical_user(addr: u64) -> bool {
        addr >> 47 == 0
    }
    fn write(&mut self, base: u64) -> bool {
        if !Self::canonical_user(base) {
            return false;
        }
        self.msr = base;
        self.writes += 1;
        true
    }
    fn set(&mut self, current: usize, base: u64) -> bool {
        if !Self::canonical_user(base) {
            return false;
        }
        self.saved[current] = base;
        self.write(base)
    }
    fn switch_in(&mut self, tid: usize) {
        let base = self.saved[tid];
        assert!(self.write(base));
    }
}

#[test]
fn test_fs_base_model_per_task() {
    let mut cpu = Cpu { msr: 0x5eed, writes: 0, saved: [0, 0] };
    cpu.switch_in(0);
    assert_eq!(cpu.msr, 0, "a new thread starts from 0, not the last value");
    assert!(cpu.set(0, 0x7000_1000));
    assert_eq!(cpu.msr, 0x7000_1000);
    let mut switches = 0;
    let mut restored = 0;
    for (tid, want) in [(1, 0), (0, 0x7000_1000), (1, 0)] {
        cpu.switch_in(tid);
        switches += 1;
        restored += u32::from(cpu.msr == want);
    }
    assert!(cpu.set(1, 0x6000_2000));
    for (tid, want) in [(0, 0x7000_1000), (1, 0x6000_2000)] {
        cpu.switch_in(tid);
        switches += 1;
        restored += u32::from(cpu.msr == want);
    }
    let mut refused = 0;
    for bad in [1 << 47, 0xffff_8000_0000_0000, u64::MAX] {
        let writes = cpu.writes;
        refused += u32::from(!cpu.set(1, bad) && cpu.writes == writes && cpu.saved[1] == 0x6000_2000);
    }
    cpu.saved[0] = 0; // reaped, then reused by a spawn
    cpu.switch_in(0);
    let reset = u32::from(cpu.msr == 0);
    assert_eq!((switches, restored, refused, reset), (5, 5, 3, 1));
    println!("STAGEE0_SWITCH tasks=2 switches={switches} restored={restored} refused={refused} reset={reset}");
}
