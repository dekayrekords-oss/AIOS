//! Source-level regression guards for the harness.
//!
//! These are not unit tests of a function; they are invariants over the
//! harness's own source, of the kind that a code review would otherwise have
//! to catch by eye every time.
//!
//! The first one comes from `feature/qemu-harness-isolation`, which scanned
//! six modules for `/Users/`. It is extended here to every module in the
//! crate and to `/home/` as well, because the point is machine independence:
//! a path that only exists on one laptop is equally wrong as one that only
//! exists on one CI image.

/// Every module of the crate, with its source, for the scan below.
///
/// `include_str!` is resolved relative to this file, so all of these sit next
/// to it. A new module has to be added here to be guarded, which is the only
/// thing keeping this list honest.
const MODULES: [(&str, &str); 21] = [
    ("audit_tests.rs", include_str!("audit_tests.rs")),
    ("build.rs", include_str!("build.rs")),
    ("host_test.rs", include_str!("host_test.rs")),
    ("machine.rs", include_str!("machine.rs")),
    ("main.rs", include_str!("main.rs")),
    ("metadata.rs", include_str!("metadata.rs")),
    ("persist.rs", include_str!("persist.rs")),
    ("process.rs", include_str!("process.rs")),
    ("progress.rs", include_str!("progress.rs")),
    ("protocol.rs", include_str!("protocol.rs")),
    ("provenance.rs", include_str!("provenance.rs")),
    ("qemu.rs", include_str!("qemu.rs")),
    ("refcheck.rs", include_str!("refcheck.rs")),
    ("run.rs", include_str!("run.rs")),
    ("runner.rs", include_str!("runner.rs")),
    ("smp_matrix.rs", include_str!("smp_matrix.rs")),
    ("shm_alloc_tests.rs", include_str!("shm_alloc_tests.rs")),
    ("soak.rs", include_str!("soak.rs")),
    ("stress.rs", include_str!("stress.rs")),
    ("timeout.rs", include_str!("timeout.rs")),
    ("twoboot.rs", include_str!("twoboot.rs")),
];

/// Reservations must precede DMA publication; reset/completion paths use
/// capacity already admitted for every pending request.
#[test]
fn block_request_storage_is_reserved_before_frames_and_transport_publication() {
    let dma = include_str!("../../kernel/src/storage/dma.rs");
    let state = include_str!("../../kernel/src/storage/dma_state.rs");
    let adapter = include_str!("../../kernel/src/storage/adapter.rs");
    let session = include_str!("../../storage/block/src/session.rs");
    assert_ordered(&rust_body_without_comments(state, "from_allocator"), &[
        "frames.try_reserve_exact(count).ok()?", "for _ in 0..count", "addr: allocate()?",
    ]);
    assert_ordered(&rust_body_without_comments(dma, "with_port"), &[
        "DmaPoolState::from_allocator(port_id, count, ||", "crate::mm::alloc_frame_range(1)",
    ]);
    let attach = rust_body_without_comments(adapter, "attach_on");
    assert_ordered(&attach, &[
        "session.reserve_requests(DMA_FRAMES)",
        "session.reserve_completion_stash(&mut stash, DMA_FRAMES)",
        "DmaPool::with_port(port_id, DMA_FRAMES)",
    ]);
    for name in ["read_blocking", "submit_read", "write_blocking", "try_write"] {
        let body = rust_body_without_comments(adapter, name);
        assert_ordered(&body, &[
            "self.session.reserve_completion_stash(&mut self.stash, 1)",
            ".map_err(PortError::Submit)?", "self.pool.alloc()",
        ]);
    }
    let implementation = session.split_once("impl<T: BlockTransport> BlockIoSession<T> {").unwrap().1;
    let submit = rust_body_without_comments(implementation, "submit");
    assert_ordered(&submit, &[
        "self.validate(", "if self.owns(token)", "self.reserve_requests(1)?",
        "let id = RequestId(self.next_request)", "self.ledger.push(token)", "self.push_to_transport(",
    ]);
    let admission = rust_body_without_comments(session, "reserve_requests_with");
    assert_ordered(&admission, &[
        "self.in_flight.len()", "self.parked.len()", "self.ready.len()", "checked_add(additional)",
        "self.in_flight.try_reserve(", "self.parked.try_reserve(", "self.ready.try_reserve(", "self.ledger.try_reserve(",
    ]);
    assert!(rust_body_without_comments(session, "reserve_completion_stash").contains("self.ready.len()"));
}

#[test]
fn acceptance_locks_before_building() {
    let source = include_str!("main.rs");
    let acceptance = source.split("fn cmd_acceptance(").nth(1).unwrap();
    let lock = acceptance
        .find("let _slot = guest_slot_for_command(")
        .unwrap();
    let build = acceptance.find("build::build_all()").unwrap();
    assert!(lock < build);
}

fn without_comments(source: &str) -> String {
    source
        .lines()
        .map(|line| {
            let rust = line.split("//").next().unwrap_or(line);
            rust.split('#').next().unwrap_or(rust)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Strip Rust comments without treating string contents or `#` as comments.
/// Replace comment bytes with spaces, preserving newlines and byte offsets for
/// guards that compare a raw block's end with a position in the filtered body.
/// The legacy `without_comments` remains the assembly-comment filter.
fn without_rust_comments(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut out = bytes.to_vec();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"//") {
            while i < bytes.len() && bytes[i] != b'\n' {
                out[i] = b' ';
                i += 1;
            }
        } else if bytes[i..].starts_with(b"/*") {
            let mut depth = 1;
            let start = i;
            i += 2;
            while depth != 0 {
                assert!(i < bytes.len(), "unterminated Rust block comment");
                if bytes[i..].starts_with(b"/*") {
                    depth += 1;
                    i += 2;
                } else if bytes[i..].starts_with(b"*/") {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            for byte in &mut out[start..i] {
                if *byte != b'\n' && *byte != b'\r' {
                    *byte = b' ';
                }
            }
        } else if bytes[i] == b'r' {
            // Also reached at the r in br#"..."# or cr#"..."#.
            let mut quote = i + 1;
            while bytes.get(quote) == Some(&b'#') {
                quote += 1;
            }
            if bytes.get(quote) != Some(&b'"') {
                i += 1;
                continue;
            }
            let hashes = quote - i - 1;
            i = quote + 1;
            loop {
                assert!(i < bytes.len(), "unterminated Rust raw string");
                if bytes[i] == b'"'
                    && bytes.get(i + 1..i + 1 + hashes)
                        .is_some_and(|tail| tail.iter().all(|&b| b == b'#'))
                {
                    i += 1 + hashes;
                    break;
                }
                i += 1;
            }
        } else if bytes[i] == b'"' {
            i += 1;
            loop {
                assert!(i < bytes.len(), "unterminated Rust string");
                match bytes[i] {
                    b'\\' => i += 2,
                    b'"' => {
                        i += 1;
                        break;
                    }
                    _ => i += 1,
                }
            }
        } else if bytes[i] == b'\'' {
            // Distinguish chars (including escapes) from lifetimes and labels.
            let mut end = i + 1;
            if bytes.get(end) == Some(&b'\\') {
                end += 2;
                if bytes.get(i + 2) == Some(&b'x') {
                    end += 2;
                } else if bytes.get(i + 2) == Some(&b'u')
                    && bytes.get(end) == Some(&b'{')
                {
                    while end < bytes.len() && bytes[end] != b'}' {
                        end += 1;
                    }
                    end += 1;
                }
            } else if let Some(c) = source[end..].chars().next() {
                end += c.len_utf8();
            }
            if bytes.get(end) == Some(&b'\'') {
                i = end + 1;
            } else {
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    String::from_utf8(out).expect("comment filtering preserves UTF-8")
}

/// Match braces on intact source; only then remove Rust comments.
fn rust_body_without_comments(source: &str, name: &str) -> String {
    without_rust_comments(fn_body(source, name))
}

#[test]
fn rust_comment_filter_preserves_literals_and_separates_asm_hash_comments() {
    let source = concat!(
        "fn victim<'a>() {\n",
        "    log!(\"{:#x} // /* literal */\", cap_names(caps)); // removed_line\n",
        "    let raw = br##\"quoted \\\" // # /* raw */\"##;\n",
        "    /* removed_braces } /* { */ } */ after_comment();\n",
        "    let plain = r\"plain } { // # /* literal */\";\n",
        "    let hashed = r#\"interior \" } // /* literal */\"#;\n",
        "    let two_hashes = br##\"interior \"# } // /* literal */\"##;\n",
        "    let slash = '/'; let quote = '\\\''; let unicode = '\\u{23}';\n",
        "    let borrowed: &'a str = \"#\"; 'label: loop { break 'label; }\n",
        "    before(); /* removed_outer /* removed_nested */ tail */ after();\n",
        "}\n",
        "fn after_victim() { outside(); }\n",
    );
    let raw = fn_body(source, "victim<'a>");
    let body = rust_body_without_comments(source, "victim<'a>");
    assert_eq!(body.len(), raw.len());
    assert_eq!(body.find("after();"), raw.find("after();"));
    for literal in [
        "{:#x} // /* literal */",
        "cap_names(caps)",
        "// # /* raw */",
        "plain } { // # /* literal */",
        "interior \" } // /* literal */",
        "interior \"# } // /* literal */",
        "after_comment();",
        "let slash = '/'",
        "let quote = '\\\''",
        "'\\u{23}'",
        "&'a str",
        "'label:",
    ] {
        assert!(body.contains(literal), "lost live Rust: {literal}");
    }
    for comment in ["removed_line", "removed_outer", "removed_nested", "removed_braces", "tail */"] {
        assert!(!body.contains(comment), "retained comment: {comment}");
    }
    assert!(!body.contains("outside()"));
    let asm = without_comments("cli # not_hlt\ncld // not_sti");
    assert!(asm.contains("cli") && asm.contains("cld"));
    assert!(!asm.contains("not_hlt") && !asm.contains("not_sti"));
}

fn assert_ordered(source: &str, needles: &[&str]) {
    let mut from = 0usize;
    for needle in needles {
        let Some(relative) = source[from..].find(needle).map(|offset| from + offset) else {
            panic!("missing or out-of-order entry instruction: {needle}\n{source}");
        };
        from = relative + needle.len();
    }
}

#[test]
fn kernel_entry_stubs_clear_user_df_and_ac() {
    let idt = include_str!("../../kernel/src/arch/x86_64/idt.rs");
    let exception_block = idt
        .split("exception_common:")
        .nth(1)
        .expect("exception_common must exist");
    let exception_block = exception_block
        .split("extern \"C\"")
        .next()
        .unwrap_or(exception_block);
    let exception_raw = exception_block
        .split(".Lexception_halt")
        .next()
        .unwrap_or(exception_block);
    let exception = without_comments(exception_raw);
    assert_ordered(
        &exception,
        &[
            "cld",
            "pushfq",
            "and qword ptr [rsp], {sanitize_mask}",
            "popfq",
        ],
    );
    assert!(without_comments(exception_block)
        .contains("sanitize_mask = const crate::sched_model::RFLAGS_KERNEL_ENTRY_MASK"));

    let apic = include_str!("../../kernel/src/arch/x86_64/apic.rs");
    let irq_block = apic
        .split("apic_irq_common:")
        .nth(1)
        .expect("apic_irq_common must exist");
    let irq_block = irq_block.split("extern \"C\"").next().unwrap_or(irq_block);
    let irq_raw = irq_block.split("\"#,").next().unwrap_or(irq_block);
    let irq = without_comments(irq_raw);
    assert_ordered(
        &irq,
        &[
            "cld",
            "pushfq",
            "and qword ptr [rsp], {sanitize_mask}",
            "popfq",
        ],
    );
    assert!(without_comments(irq_block)
        .contains("sanitize_mask = const crate::sched_model::RFLAGS_KERNEL_ENTRY_MASK"));

    let arch = include_str!("../../kernel/src/arch/x86_64/mod.rs");
    let syscall_raw = arch
        .split("syscall_entry:")
        .nth(1)
        .expect("syscall_entry must exist");
    let syscall_raw = syscall_raw
        .split("# Save all 15 GPRs")
        .next()
        .unwrap_or(syscall_raw);
    let syscall = without_comments(syscall_raw);
    assert_ordered(&syscall, &["cld", "sti"]);
    let fmask_raw = arch
        .split("let fmask = (RFLAGS_IF")
        .nth(1)
        .expect("SYSCALL FMASK must be programmed");
    let fmask_raw = fmask_raw
        .split("asm!(\"wrmsr\"")
        .next()
        .unwrap_or(fmask_raw);
    let fmask = without_comments(fmask_raw);
    assert!(fmask.contains("RFLAGS_DF"), "FMASK must clear live DF");
    assert!(fmask.contains("RFLAGS_AC"), "FMASK must clear live AC");

    let resume_block = arch
        .split("aios_resume_kernel:")
        .nth(1)
        .expect("aios_resume_kernel must exist");
    let resume_block = resume_block
        .split("// ── User thread resume")
        .next()
        .unwrap_or(resume_block);
    let resume_raw = resume_block
        .split("# IF stays clear")
        .next()
        .unwrap_or(resume_block);
    let resume = without_comments(resume_raw);
    assert_ordered(
        &resume,
        &[
            "cli",
            "cld",
            "pushfq",
            "and qword ptr [rsp], {entry_mask}",
            "popfq",
            "mov cr3, r8",
        ],
    );
    assert!(without_comments(resume_block)
        .contains("entry_mask = const crate::sched_model::RFLAGS_KERNEL_ENTRY_MASK"));
}

#[test]
fn df_guest_probe_observes_handler_and_scheduler() {
    let idt = include_str!("../../kernel/src/arch/x86_64/idt.rs");
    let handler = rust_body_without_comments(idt, "generic_exception_handler");
    let from_user = handler
        .find("let from_user = (cs & 0x3) == 0x3;")
        .expect("handler must classify CPL");
    let observe = handler
        .find("observe_user_df_fault(vector, from_user, rflags);")
        .expect("handler must observe the one-shot DF probe");
    let repair = handler
        .find("take_handshake_fixup(rip)")
        .expect("repair path must remain");
    assert!(
        from_user < observe && observe < repair,
        "DF evidence must be captured before repair/termination decisions"
    );

    let proc_raw = include_str!("../../kernel/src/proc.rs");
    let run = rust_body_without_comments(proc_raw, "run_thread");
    let entered = run
        .find("arch::jump_user(")
        .expect("thread entry must exist");
    let observe_sched = run
        .find("idt::observe_scheduler_df();")
        .expect("scheduler must observe DF after non-returning resume");
    let finish = observe_sched
        + run[observe_sched..]
            .find("finish_thread(tid);")
            .expect("thread finalization must exist");
    assert!(
        entered < observe_sched && observe_sched < finish,
        "scheduler DF evidence must be captured before finalization"
    );

    let probe_raw = include_str!("../../user/bad_pointer/src/main.rs");
    let probe = without_rust_comments(probe_raw);
    assert!(probe.contains("asm!(\"std\""));
    assert!(probe.contains("read_volatile(null_ptr)"));

    let multicore_raw = include_str!("../../kernel/src/multicore_test.rs");
    let test = rust_body_without_comments(multicore_raw, "test_df_fault_cleared_in_handler_and_scheduler");
    let arm = test
        .find("arm_df_fault_probe();")
        .expect("probe must be armed");
    let spawn = test
        .find("proc::spawn_pinned(\"bad_pointer\"")
        .expect("faulting child must be pinned before publication");
    assert!(
        arm < spawn,
        "probe must be armed before the child can fault"
    );
    assert!(test.contains("proc::spawn_pinned(\"hello\""));
    assert!(test.contains("probe.cpu == fault_cpu as u32"));
    assert!(test.contains("probe.scheduler_seen == 1"));
    assert!(without_rust_comments(idt).contains("DF_PROBE_SCHED_SEEN"));
}

#[test]
fn pinned_spawn_sets_affinity_before_runqueue_publication() {
    let proc_raw = include_str!("../../kernel/src/proc.rs");
    let wrapper = rust_body_without_comments(proc_raw, "spawn_pinned");
    assert!(wrapper.contains("!cpu_schedules(cpu)"));
    assert!(wrapper.contains("Some(1u32 << cpu)"));

    let body = rust_body_without_comments(proc_raw, "spawn_with_grants_affinity");
    let affinity = body
        .find("if let Some(mask) = affinity")
        .expect("spawn must accept a pre-publication affinity");
    let runnable = affinity
        + body[affinity..]
            .find("t.state = ThreadState::Runnable")
            .expect("spawn must publish Runnable state");
    let push = affinity
        + body[affinity..]
            .find("runq_push(&mut sg, tid)")
            .expect("spawn must publish to a runqueue");
    assert!(
        affinity < runnable && runnable < push,
        "affinity must be installed before the thread can be dispatched"
    );
}

#[test]
fn scheduler_pick_masks_irqs_before_queue_bookkeeping() {
    let proc_raw = include_str!("../../kernel/src/proc.rs");
    let pick = rust_body_without_comments(proc_raw, "sched_step_pick");
    let cli = pick
        .find("asm!(\"cli\"")
        .expect("scheduler pick must mask IRQs before bookkeeping");
    let cpu = pick
        .find("let cpu = this_cpu()")
        .expect("scheduler pick must resolve its CPU");
    let lock = pick
        .find("lock_sched()")
        .expect("scheduler pick must take the queue lock");
    let claim = pick
        .find("claim_thread_for_cpu")
        .expect("scheduler pick must claim residency under the lock");
    let run = pick
        .find("run_thread(tid)")
        .expect("scheduler pick must enter the claimed thread");
    assert!(
        cli < cpu && cpu < lock && lock < claim && claim < run,
        "IRQs must be masked before CPU resolution, queue mutation, or thread entry"
    );

    // The guard is defense in depth: current Ring-0 preemption refusal is why
    // the old prologue window was unreachable, and this pins that documented
    // premise so a policy change cannot silently invalidate the rationale.
    let model_raw = include_str!("../../kernel/src/sched_model.rs");
    // The old open-ended slice found the refusal in the following callee.
    // Pin the wrapper's delegation and the callee's actual refusal separately.
    let wrapper = rust_body_without_comments(model_raw, "preemption_decision");
    assert!(wrapper.contains("preemption_decision_with_class("));
    // The delegated result must be the wrapper's tail expression: merely
    // calling it, discarding its error and returning Ok would not be safe.
    assert_eq!(
        wrapper.split_whitespace().collect::<String>(),
        concat!(
            "{preemption_decision_with_class(",
            "in_syscall,from_user,current,current_state,start_tick,now,false,",
            ")}"
        )
    );
    let decision = rust_body_without_comments(model_raw, "preemption_decision_with_class");
    assert!(decision.contains("PreemptBlock::FromKernel"));
    // Pin the top-level conditional returns, before any other body code.
    // A token in a string or an unreachable nested block cannot satisfy it.
    assert!(decision.split_whitespace().collect::<String>().starts_with(concat!(
        "{ifin_syscall{returnErr(PreemptBlock::InSyscallWindow);}",
        "if!from_user{returnErr(PreemptBlock::FromKernel);}"
    )));
}

#[test]
fn irq_preempt_honours_disallowed_affinity_for_lone_thread() {
    let proc_raw = include_str!("../../kernel/src/proc.rs");
    let body = rust_body_without_comments(proc_raw, "irq_preempt");

    let kill_check = body
        .find("t.kill_requested")
        .expect("irq_preempt must check t.kill_requested");
    let affinity_check = body
        .find("!cpu_allowed(t.affinity, this_cpu())")
        .expect("irq_preempt must check !cpu_allowed(t.affinity, this_cpu())");
    let gate = body
        .find("sched_model::switch_worthwhile(")
        .expect("irq_preempt must gate skip with sched_model::switch_worthwhile");
    let consume = body
        .find("percpu::current().take_reschedule()")
        .expect("irq_preempt must consume reschedule only on taken switch");
    assert!(
        kill_check < gate && affinity_check < gate && gate < consume,
        "kill_requested and disallowed affinity checks must feed switch_worthwhile before consuming reschedule"
    );

    let multicore_raw = include_str!("../../kernel/src/multicore_test.rs");
    let multicore = without_rust_comments(multicore_raw);
    assert!(multicore.contains("run!(test_migrate_lone_remote_hog());"));
    assert!(multicore.contains("fn test_migrate_lone_remote_hog()"));
}

#[test]
fn m1_sched_class_and_rt_isolation_guards() {
    let model_raw = include_str!("../../kernel/src/sched_model.rs");
    let model = without_rust_comments(model_raw);
    assert!(model.contains("pub enum SchedClass"));
    assert!(model.contains("pub const fn cpu_admits_class("));
    assert!(model.contains("pub fn preemption_decision_with_class("));

    let proc_raw = include_str!("../../kernel/src/proc.rs");
    let body = rust_body_without_comments(proc_raw, "irq_preempt");
    let expire = body
        .find("expire_higher_class_sleepers(")
        .expect("irq_preempt must wake higher-class sleepers");
    let decide = body
        .find("sched_model::preemption_decision_with_class(")
        .expect("irq_preempt must use class-aware preemption decision");
    assert!(
        expire < decide && body.contains("cpu_admits_class("),
        "higher-class sleeper wake must precede preemption_decision_with_class"
    );

    let multicore_raw = include_str!("../../kernel/src/multicore_test.rs");
    let multicore = without_rust_comments(multicore_raw);
    assert!(multicore.contains("run!(test_rt_isolated_core());"));
    assert!(multicore.contains("fn test_rt_isolated_core()"));
    assert!(multicore.contains("run!(test_rt_preempts_best_effort());"));
    assert!(multicore.contains("fn test_rt_preempts_best_effort()"));

    let bus_test_raw = include_str!("../../kernel/src/bus_test.rs");
    let worker_spawn = rust_body_without_comments(bus_test_raw, "spawn_m1_ai_worker");
    assert!(
        worker_spawn.contains("SchedClass::BestEffort"),
        "m1_ai_worker must be spawned in SchedClass::BestEffort"
    );
}

#[test]
fn m1_gate_and_parser_guards() {
    let m1_test = without_comments(include_str!("../../kernel/src/m1_test.rs"));
    assert!(m1_test.contains("m1.rt_control_under_ai_load"));
    assert!(m1_test.contains("m1.rogue_ai_write_contained"));
    assert!(m1_test.contains("m1.shared_core_rt_preemption"));
    assert!(m1_test.contains("SchedClass::Rt"));
    assert!(m1_test.contains("SchedClass::BestEffort"));

    let shell = without_comments(include_str!("../../kernel/src/shell.rs"));
    assert!(
        shell.contains("crate::m1_test::run_all()"),
        "kernel shell selftest must invoke crate::m1_test::run_all()"
    );

    let runner = without_comments(include_str!("runner.rs"));
    assert!(
        runner.contains("report.m1_gate_violations = parsed.m1_gate_violations;"),
        "runner must fold parsed m1_gate_violations onto TestReport"
    );
    assert!(
        runner.contains("!self.m1_gate_violations.is_empty()"),
        "TestReport::validate must reject M1 gate violations"
    );
}

#[test]
fn spawn_grant_failures_release_image_and_lifecycle_state() {
    let proc_raw = include_str!("../../kernel/src/proc.rs");
    let body_raw = fn_body(proc_raw, "spawn_with_grants_affinity");
    let body = without_rust_comments(body_raw);
    let early = body
        .find("image.release();")
        .expect("early grant rollback must release the image");
    let destroy = early
        + body[early..]
            .find("shootdown_rt::destroy_space(pid);")
            .expect("early rollback must destroy the shootdown registration");
    let release_slot = destroy
        + body[destroy..]
            .find("release_pid(&mut sg, pid);")
            .expect("early rollback must eventually release reserved slots");
    assert!(early < destroy && destroy < release_slot);

    let failure = without_rust_comments(headed_block(body_raw, "if grant_failed {").0);
    assert!(
        !failure.contains("publish_pml4(pid, 0)"),
        "rollback must keep the PML4 published until reap clears it"
    );
    assert!(failure.contains("p.handles = crate::ipc::HandleTable::new();"));
    assert!(failure.contains("p.state = S_ZOMBIE;"));
    assert!(failure.contains("t.state = ThreadState::Terminated;"));

    let clear_handles = body
        .find("p.handles = crate::ipc::HandleTable::new();")
        .expect("rollback must clear handles before closing files/reaping");
    let close_file = clear_handles
        + body[clear_handles..]
            .find("crate::fileio::close(object_id)")
            .expect("rollback must close File handles");
    let reap = close_file
        + body[close_file..]
            .find("reap(pid)")
            .expect("post-publication rollback must use production teardown");
    assert!(clear_handles < close_file && close_file < reap);
    assert!(body.contains("if reap(pid).is_none()"));
    assert!(body.contains("startup grant rollback could not reap pid={pid}"));
}

#[test]
fn boot_artifact_consumers_use_the_resolved_target_directory() {
    for (file, source) in [
        ("qemu.rs", include_str!("qemu.rs")),
        ("runner.rs", include_str!("runner.rs")),
        ("twoboot.rs", include_str!("twoboot.rs")),
        ("main.rs", include_str!("main.rs")),
    ] {
        let code = source.split("\n#[cfg(test)]").next().unwrap_or(source);
        assert!(
            !code.contains(".join(\"target\").join(\"disk.img\")"),
            "{file} selects the default-target boot image directly"
        );
        assert!(
            !code.contains(".join(\"target/disk.img\")"),
            "{file} selects the default-target boot image directly"
        );
        assert!(
            source.contains("ArtifactPaths::resolve"),
            "{file} does not resolve the Cargo target directory"
        );
    }
}

#[test]
fn nonreturning_exit_recovers_heap_before_scheduler_cleanup() {
    let proc = include_str!("../../kernel/src/proc.rs");
    let prepare = proc
        .split("fn prepare_current_for_nonreturning_exit()")
        .nth(1)
        .expect("non-returning exit preparation must exist");
    let prepare = prepare
        .split("/// Mark the current thread")
        .next()
        .unwrap_or(prepare);
    assert!(prepare.contains("registry.overflowed()"));
    assert!(prepare.contains("for_each_held_by"));
    assert!(prepare.contains("nonreturning_exit_policy"));
    assert!(prepare.contains("release_abandoned_allocator"));
    assert!(!prepare.contains("Vec"));
    assert!(!prepare.contains("format!"));

    let exit = proc
        .split("pub fn exit_current(code: i64) -> !")
        .nth(1)
        .expect("exit_current must exist");
    let exit = exit.split("/// Terminate a process").next().unwrap_or(exit);
    let prepare_at = exit
        .find("prepare_current_for_nonreturning_exit();")
        .expect("exit_current must invoke recovery");
    let sched_at = exit
        .find("lock_sched()")
        .expect("exit_current must still take the scheduler lock");
    assert!(
        prepare_at < sched_at,
        "allocator recovery must precede scheduler cleanup, which may allocate"
    );
}

#[test]
fn repairable_pf_returns_before_nonreturning_exit_cleanup() {
    let idt = include_str!("../../kernel/src/arch/x86_64/idt.rs");
    let handler = idt
        .split("pub extern \"C\" fn generic_exception_handler")
        .nth(1)
        .expect("exception handler must exist");
    let handler = handler
        .split("/// Common exception entry assembly")
        .next()
        .unwrap_or(handler);
    let repair = handler
        .find("take_handshake_fixup(rip)")
        .expect("guarded-read repair must remain first");
    let returned = handler[repair..]
        .find("return true;")
        .expect("repair must return through iretq");
    let exit = handler[repair..]
        .find("exit_current(-1i64)")
        .expect("terminating fault paths must remain");
    assert!(
        returned < exit,
        "a repairable #PF must not run non-returning lock cleanup"
    );
}

#[test]
fn allocator_held_pf_control_never_enables_interrupts() {
    let source = include_str!("../../kernel/src/multicore_test.rs");
    let held = source
        .split("crate::mm::heap::with_test_allocator(|| unsafe {")
        .nth(1)
        .expect("repair control must hold the real allocator");
    let held = held.split("let owner_after").next().unwrap_or(held);
    assert!(held.contains("&mut if_off, 0"));
    assert!(
        !held.contains("&mut if_on, 1"),
        "the STI probe must run outside the IRQ-masking allocator guard"
    );
}

#[test]
fn heap_recovery_requires_a_quiescent_free_list() {
    let heap = include_str!("../../kernel/src/mm/heap.rs");
    assert!(heap.contains("static HEAP_MUTATING: AtomicBool"));
    assert!(
        heap.matches("HeapMutation::begin()").count() >= 4,
        "init/alloc/dealloc/realloc must all mark free-list mutation"
    );
    assert!(heap.contains("pub(crate) unsafe fn release_abandoned_allocator"));
    let release = heap
        .split("pub(crate) unsafe fn release_abandoned_allocator")
        .nth(1)
        .expect("allocator abandonment release must exist");
    let release = release
        .split("/// Run a non-allocating probe")
        .next()
        .unwrap_or(release);
    let busy = release
        .find("HEAP_MUTATING.load(Ordering::Acquire)")
        .expect("recovery must inspect the mutation flag");
    let unlock = release
        .find("ALLOCATOR.release_abandoned(cpu)")
        .expect("recovery must use owner-checked release");
    assert!(
        busy < unlock,
        "a busy heap must be refused before unlocking"
    );

    let drop = heap
        .split("impl Drop for HeapMutation")
        .nth(1)
        .expect("mutation marker must clear on normal scope exit");
    let drop = drop.split("pub fn init()").next().unwrap_or(drop);
    assert!(drop.contains("HEAP_MUTATING.store(false, Ordering::Release)"));
}

#[test]
fn heap_pf_syscall_is_one_shot_and_process_bound() {
    let syscall = include_str!("../../kernel/src/syscall.rs");
    assert!(syscall.contains("pub const SYS_TEST_HEAP_PF: u64 = 37;"));
    let arm = syscall
        .split("SYS_TEST_HEAP_PF =>")
        .nth(1)
        .expect("test syscall must be dispatched");
    assert!(arm.contains("proc::pid_pack(pid)"));
    assert!(arm.contains("heap::HEAP_PF_TEST_VA"));
    let take = arm
        .find("take_heap_pf_test(identity, a0)")
        .expect("syscall must consume the one-shot arm");
    let fault = arm
        .find("test_fault_under_allocator(a0)")
        .expect("armed syscall must take the real fault");
    assert!(take < fault, "the fault must never run while disarmed");

    let heap = include_str!("../../kernel/src/mm/heap.rs");
    assert!(heap.contains("static HEAP_PF_IDENTITY: AtomicU64"));
    assert!(heap.contains("fn disarm_heap_pf_test(identity: u64)"));
    assert!(
        heap.matches("identity == HEAP_PF_DISARMED").count() >= 3,
        "arm, take, and disarm must all reject the disarmed sentinel"
    );
    let take = heap
        .split("pub(crate) fn take_heap_pf_test")
        .nth(1)
        .expect("one-shot consumer must exist");
    let take = take
        .split("pub(crate) fn disarm_heap_pf_test")
        .next()
        .unwrap_or(take);
    assert!(take.contains("va == HEAP_PF_TEST_VA"));
    assert!(take.contains("identity == HEAP_PF_DISARMED"));
    let cas = take
        .split("compare_exchange(")
        .nth(1)
        .expect("consumer must CAS the arm");
    let cas = cas.split(')').next().unwrap_or(cas);
    let compact: String = cas.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(
        compact.starts_with("identity,HEAP_PF_DISARMED,"),
        "consumer must atomically replace its exact identity with disarmed: {compact}"
    );
}

#[test]
fn heap_pf_guest_is_gated_until_the_probe_is_armed() {
    let multicore_raw = include_str!("../../kernel/src/multicore_test.rs");
    let test = rust_body_without_comments(multicore_raw, "test_heap_pf_release");
    let spawn = test
        .find("proc::spawn_with_grants(")
        .expect("faulting child must receive its gate before publication");
    let parked = test
        .find("port_waiter_count(gate_port)")
        .expect("faulting child must be observed parked on its gate");
    let pin = test
        .find("proc::set_affinity(pid, 1u32 << fault_cpu)")
        .expect("faulting child must be pinned while parked, before release");
    let arm = test
        .find("arm_heap_pf_test(identity)")
        .expect("process-bound probe must be armed");
    let go = test
        .find("port_send(gate_port")
        .expect("gated child must be released only after arming");
    assert!(
        spawn < parked && parked < pin && pin < arm && arm < go,
        "the child must be spawned, parked, pinned, armed, and only then released"
    );
    assert!(test.contains("proc::thread_blocked_on"));
    assert!(test.contains("proc::sched_step_once()"));
    assert!(test.contains("proc::spawn_pinned(\"schedtask\""));

    let user_raw = include_str!("../../user/schedtask/src/main.rs");
    let mode = without_rust_comments(headed_block(user_raw, "\"heap_pf\" =>").0);
    let recv = mode
        .find("ipc_recv(gate")
        .expect("guest must park on its gate before faulting");
    let fault = mode
        .find("heap_pf_probe(va)")
        .expect("guest must take the armed fault after the gate");
    assert!(
        recv < fault,
        "the faulting syscall must follow the gate receive"
    );
}

#[cfg(unix)]
#[test]
fn userspace_install_preserves_unchanged_files_and_refreshes_changed_files() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;
    use std::time::{Duration, SystemTime};

    let root = crate::run::temp_base().join(format!(
        "aios-install-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    // One root workspace builds the freestanding programs, so the release
    // output lands in the root `target/`, matching scripts/build-user.sh's OUT.
    let output = root.join("target/x86_64-unknown-none/release");
    let embedded = root.join("kernel/embedded");
    for dir in [&output, &embedded, &root.join("scripts"), &root.join("bin")] {
        fs::create_dir_all(dir).unwrap();
    }
    let script = include_str!("../../scripts/build-user.sh");
    fs::write(root.join("scripts/build-user.sh"), script).unwrap();
    fs::write(root.join("bin/cargo"), "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(root.join("bin/cargo"), fs::Permissions::from_mode(0o755)).unwrap();
    let names = script
        .split("for p in ")
        .nth(1)
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
    for name in names.split_whitespace() {
        fs::write(output.join(name), b"fresh ELF").unwrap();
        fs::write(embedded.join(name), b"fresh ELF").unwrap();
        fs::File::options()
            .write(true)
            .open(embedded.join(name))
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(old))
            .unwrap();
    }
    // The default path keeps the checked-in SSE2 blob and must not ask the
    // stubbed cargo for a nightly rebuild. The copy loop above is what this
    // test is about.
    let sse2_blob = embedded.join("imgfilter_sse2");
    fs::write(&sse2_blob, b"checked-in sse2").unwrap();
    let invoke = || {
        Command::new("bash")
            .arg(root.join("scripts/build-user.sh"))
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    root.join("bin").display(),
                    std::env::var("PATH").unwrap()
                ),
            )
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("AIOS_USER_SSE2")
            .output()
            .unwrap()
    };
    let kept = invoke();
    assert!(
        kept.status.success(),
        "{}",
        String::from_utf8_lossy(&kept.stderr)
    );
    assert!(
        String::from_utf8_lossy(&kept.stdout).contains("keeping checked-in imgfilter_sse2"),
        "default build should keep the checked-in SSE2 blob"
    );
    assert_eq!(fs::read(&sse2_blob).unwrap(), b"checked-in sse2");
    for name in names.split_whitespace() {
        assert_eq!(
            fs::metadata(embedded.join(name))
                .unwrap()
                .modified()
                .unwrap(),
            old
        );
    }
    fs::write(output.join("hello"), b"changed ELF").unwrap();
    fs::remove_file(embedded.join("primes")).unwrap();
    assert!(invoke().status.success());
    assert_eq!(fs::read(embedded.join("hello")).unwrap(), b"changed ELF");
    assert_eq!(fs::read(embedded.join("primes")).unwrap(), b"fresh ELF");
    assert_eq!(fs::read(&sse2_blob).unwrap(), b"checked-in sse2");
    // The opt-in path still replaces the blob, and it fails closed when the
    // nightly link did not produce an ELF. The stubbed cargo exits 0.
    let sse2_out = root.join("target/user-sse2/x86_64-aios-sse2/release");
    fs::create_dir_all(&sse2_out).unwrap();
    fs::write(sse2_out.join("imgfilter"), b"sse2 ELF").unwrap();
    let rebuilt = Command::new("bash")
        .arg(root.join("scripts/build-user.sh"))
        .env(
            "PATH",
            format!(
                "{}:{}",
                root.join("bin").display(),
                std::env::var("PATH").unwrap()
            ),
        )
        .env_remove("CARGO_TARGET_DIR")
        .env("AIOS_USER_SSE2", "1")
        .output()
        .unwrap();
    assert!(
        rebuilt.status.success(),
        "{}",
        String::from_utf8_lossy(&rebuilt.stderr)
    );
    assert_eq!(fs::read(&sse2_blob).unwrap(), b"sse2 ELF");
    fs::remove_file(sse2_out.join("imgfilter")).unwrap();
    let missing = Command::new("bash")
        .arg(root.join("scripts/build-user.sh"))
        .env(
            "PATH",
            format!(
                "{}:{}",
                root.join("bin").display(),
                std::env::var("PATH").unwrap()
            ),
        )
        .env_remove("CARGO_TARGET_DIR")
        .env("AIOS_USER_SSE2", "1")
        .output()
        .unwrap();
    assert!(!missing.status.success());
    fs::remove_file(output.join("hello")).unwrap();
    assert!(!invoke().status.success());
    assert_eq!(fs::read(embedded.join("hello")).unwrap(), b"changed ELF");
    fs::remove_dir_all(root).unwrap();
}

/// Path prefixes that exist on one machine and not another.
const MACHINE_SPECIFIC: [&str; 2] = ["/Users/", "/home/"];

/// No harness source may embed a machine-specific path.
///
/// QEMU, OVMF and the bios directory are discovered from `PATH`, `HOME` and
/// the `QEMU`/`OVMF_DIR`/`AIOS_TOOLS`/`QEMU_BIOS_DIR` variables precisely so
/// the suite runs anywhere. A hard-coded prefix silently takes that away, and
/// it fails on someone else's machine rather than on the author's — which is
/// exactly the failure a host test exists to catch early.
#[test]
fn no_machine_specific_path_is_hardcoded() {
    for (file, source) in MODULES {
        // Only the non-test part: the guard itself has to name the patterns
        // it is looking for, and tests legitimately fabricate absolute paths.
        let code = source.split("\n#[cfg(test)]").next().unwrap_or(source);
        for needle in MACHINE_SPECIFIC {
            assert!(
                !code.contains(needle),
                "{file} hardcodes the machine-specific path prefix {needle:?}"
            );
        }
    }
}

/// The guard must not quietly stop covering a module, so it has to name every
/// module the compiler actually builds.
#[test]
fn the_scan_covers_every_module() {
    for module in [
        "audit_tests",
        "build",
        "host_test",
        "machine",
        "metadata",
        "process",
        "progress",
        "protocol",
        "provenance",
        "qemu",
        "refcheck",
        "run",
        "runner",
        "smp_matrix",
        "soak",
        "persist",
        "stress",
        "timeout",
        "twoboot",
    ] {
        let file = format!("{module}.rs");
        assert!(
            MODULES.iter().any(|(name, _)| *name == file),
            "{file} is not covered by no_machine_specific_path_is_hardcoded"
        );
    }
}

/// The guest's IPC summary line and the soak parser are one contract with two
/// owners, and `9c421b0` / `c618279` is the proof that nothing tested the seam.
///
/// That commit widened `IPC: N port(s), M pending message(s)` into a phrasing
/// that no longer contained the `" port(s), "` token `soak.rs` keys on. The
/// parser found nothing, `ipc_ports`/`ipc_messages` came back empty, and the
/// soak still reported `growth=ok` -- "no counter grew" is trivially true when
/// no counter was read. Every layer tested itself: the kernel test calls
/// `port_table_stats()` directly, `ipc.status_output` only asserts that the
/// print does not panic, and the parser's unit tests assert against their own
/// fixture. None of them could see the other side move.
///
/// So this reads the format string out of the kernel as it stands today, fills
/// its placeholders in order with distinct numbers, and checks what the parser
/// makes of the result. A rewording that loses the token, a reordered argument,
/// or a changed placeholder count fails the host suite -- no guest, no QEMU,
/// and nothing machine-specific about it.
#[test]
fn the_ipc_summary_line_still_feeds_the_soak_parser() {
    let kernel = include_str!("../../kernel/src/ipc.rs");
    let status = kernel
        .split("pub fn status()")
        .nth(1)
        .expect("no `pub fn status()` in kernel/src/ipc.rs");
    let start = status
        .find("\"IPC: ")
        .expect("status() no longer prints the soak prefix")
        + 1;
    let after_quote = &status[start..];
    let format = &after_quote[..after_quote.find('"').expect("unterminated format literal")];

    // soak.rs locates the line by `rfind("IPC: ")` before the port token, then
    // reads up to `" pending message(s)"`. Both halves are this contract.
    assert!(
        format.starts_with("IPC: "),
        "the guest line no longer starts with the prefix soak.rs looks for: {format}"
    );
    assert!(
        format.contains(" port(s), "),
        "the guest line lost the token soak.rs keys on: {format}"
    );
    assert!(
        format.contains(" pending message(s)"),
        "the guest line lost the terminator soak.rs reads up to: {format}"
    );

    // Distinct values, so a reordering shows up as a wrong number rather than
    // a still-plausible one. The parser stops after the second field, which is
    // what lets the retained-slot and issued-id counts trail the terminator.
    const FIELDS: [u64; 4] = [11, 22, 33, 44];
    let placeholders = format.matches("{}").count();
    assert_eq!(
        placeholders,
        FIELDS.len(),
        "guest line has {placeholders} placeholders, this guard models {}",
        FIELDS.len()
    );
    let mut line = String::new();
    for (i, chunk) in format.split("{}").enumerate() {
        line.push_str(chunk);
        if i < FIELDS.len() {
            line.push_str(&FIELDS[i].to_string());
        }
    }

    let metrics = crate::soak::parse_resource_summary(&line);
    assert_eq!(
        metrics.ipc_ports,
        Some(FIELDS[0]),
        "soak read {line:?} as ports {:?}, not the first field",
        metrics.ipc_ports
    );
    assert_eq!(
        metrics.ipc_messages,
        Some(FIELDS[1]),
        "soak read {line:?} as messages {:?}, not the second field",
        metrics.ipc_messages
    );
}

/// The usage text and the dispatcher are two lists of the same thing, and one
/// of them went stale for exactly that reason: nothing compared them. Every
/// subcommand the dispatcher accepts must appear in the Commands block, and the
/// help aliases that make `cargo xtask --help` exit 0 (register 1.18) must stay
/// in the dispatcher.
#[test]
fn usage_lists_every_subcommand_the_dispatcher_accepts() {
    let source = include_str!("main.rs");
    let start = source
        .find("let result = match args.first()")
        .expect("dispatcher not found in main.rs");
    let dispatch = &source[start
        ..start
            + source[start..]
                .find("fn print_usage()")
                .expect("print_usage does not follow the dispatcher")];
    let usage_start = source
        .find("eprintln!(\"Commands:\")")
        .expect("Commands block not found in main.rs");
    // Bounded at the next block, so "listed somewhere in 1,900 lines of main"
    // cannot satisfy a check that means "listed in the Commands block".
    let commands_len = source[usage_start..]
        .find("QEMU options:")
        .expect("the Commands block runs past the QEMU options block");
    let usage = &source[usage_start..usage_start + commands_len];

    let mut names: Vec<String> = Vec::new();
    let mut rest = dispatch;
    while let Some(at) = rest.find("Some(\"") {
        let after = &rest[at + 6..];
        let Some(end) = after.find('"') else {
            break;
        };
        let name = &after[..end];
        if !name.starts_with('-') && !names.iter().any(|seen| seen == name) {
            names.push(name.to_string());
        }
        rest = &rest[at + 6..];
    }

    assert!(
        names.len() >= 12,
        "the dispatcher parsed only {names:?}; the scan is broken, not the usage text"
    );
    for name in &names {
        // Matched on the quoted entry rather than `eprintln!("  {name} `:
        // rustfmt rewrites a long call as `eprintln!(\n    "  two-boot ..."\n);`,
        // so the macro name and the text are not contiguous in the source.
        assert!(
            usage.contains(&format!("\"  {name} ")),
            "subcommand {name} is dispatched but never listed in the usage text"
        );
    }
    for alias in ["\"help\"", "\"--help\"", "\"-h\""] {
        assert!(
            dispatch.contains(alias),
            "the dispatcher no longer matches {alias}, so `cargo xtask --help` is a red exit again"
        );
    }
}

/// The real `mm/shared_channel.rs`, so the guard below is about production code
/// rather than a restatement of it in a test.
const SHARED_CHANNEL: &str = include_str!("../../kernel/src/mm/shared_channel.rs");
const ADDRESS_SPACE: &str = include_str!("../../kernel/src/mm/address_space.rs");
const IPC: &str = include_str!("../../kernel/src/ipc.rs");
const PROC: &str = include_str!("../../kernel/src/proc.rs");
const SYSCALL: &str = include_str!("../../kernel/src/syscall.rs");
const SMP: &str = include_str!("../../kernel/src/arch/x86_64/smp.rs");

/// Body of `fn <name>`, by brace matching from its declaration.
///
/// Accepts any visibility — `pub fn`, `pub(crate) fn` or a bare `fn` — because
/// the lifetime repairs put the load-bearing logic in `pub(crate)` helpers
/// (`wake_object_locked`, `settle`) and a guard that could only see `pub fn`
/// would silently stop checking them.
///
/// This skips ordinary/raw strings, char literals, line comments and nested
/// block comments while counting. Raw-string quotes close only when followed
/// by the opening delimiter's number of hashes; backslashes do not escape.
///
/// That is not decoration. A naive counter terminates on the first `}` that is
/// *not* code, and these bodies are full of `kprintln!` format strings with
/// `{region_id}` and `{phys:x}` in them. A `"}"` or a lone `"}"` inside any
/// literal would end the match early and hand the caller a truncated body — at
/// which point an assertion like "the free is after the gate" would compare
/// offsets inside the first few bytes and pass without ever seeing the code it
/// claims to check. A guard that cannot fail is worse than no guard, so the
/// matcher has to be right rather than convenient.
fn fn_body<'a>(source: &'a str, name: &str) -> &'a str {
    // Match an exact name followed by parameters or generic parameters.
    // Keep the earliest declaration, preferring its most explicit visibility.
    let start = ["pub fn ", "pub(crate) fn ", "fn "]
        .iter()
        .flat_map(|prefix| {
            ['(', '<'].into_iter().filter_map(move |suffix| {
                source
                    .find(&format!("{prefix}{name}{suffix}"))
                    .map(|at| (at, prefix.len()))
            })
        })
        .min_by_key(|(at, len)| (*at, std::cmp::Reverse(*len)))
        .map(|(at, _)| at)
        .unwrap_or_else(|| panic!("{name} not found"));
    let rest = &source[start..];
    let open = rest.find('{').expect("fn body");
    let bytes = rest.as_bytes();
    let mut depth = 0usize;
    let mut i = open;
    while i < bytes.len() {
        match bytes[i] {
            // Line comment.
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                let mut comments = 1usize;
                i += 2;
                while comments != 0 {
                    assert!(i < bytes.len(), "unterminated block comment in {name}");
                    if bytes[i..].starts_with(b"/*") {
                        comments += 1;
                        i += 2;
                    } else if bytes[i..].starts_with(b"*/") {
                        comments -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            }
            // Also reached at the r in br#"..."# and cr#"..."#.
            b'r' => {
                let mut quote = i + 1;
                while bytes.get(quote) == Some(&b'#') {
                    quote += 1;
                }
                if bytes.get(quote) != Some(&b'"') {
                    i += 1;
                    continue;
                }
                let hashes = quote - i - 1;
                i = quote + 1;
                loop {
                    assert!(i < bytes.len(), "unterminated raw string in {name}");
                    if bytes[i] == b'"'
                        && bytes.get(i + 1..i + 1 + hashes)
                            .is_some_and(|tail| tail.iter().all(|&b| b == b'#'))
                    {
                        i += 1 + hashes;
                        break;
                    }
                    i += 1;
                }
            }
            // A lifetime or label starts with an apostrophe too. A single
            // identifier character followed by a quote is a char literal.
            b'\'' if bytes.get(i + 1).is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
                && bytes.get(i + 2) != Some(&b'\'') =>
            {
                i += 1;
            }
            // String or char literal. `\` escapes the next byte, so a `\"` or
            // a `'\''` does not end it early.
            b'"' | b'\'' => {
                let quote = bytes[i];
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == quote {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'{' => {
                depth += 1;
                i += 1;
            }
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return &rest[open..i + 1];
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    panic!("unbalanced braces in {name}")
}

/// Isolate intact Rust before the line-oriented comment filter can truncate a
/// quoted `#` or `//` and leave the brace matcher with an unterminated literal.
fn body_without_comments(source: &str, name: &str) -> String {
    without_comments(fn_body(source, name))
}

#[test]
fn raw_body_extraction_survives_quoted_comment_markers() {
    let source = concat!(
        "fn victim() {\n",
        "    let text = \"{:#x} // still a literal }\";\n",
        "    // stripped_line_comment }\n",
        "    if ready() { finish(); } // stripped_inline_comment\n",
        "}\n",
        "fn after() { outside(); }\n",
    );
    let raw = fn_body(source, "victim");
    assert!(raw.contains("\"{:#x} // still a literal }\""));
    assert!(raw.contains("if ready() { finish(); }"));
    assert!(!raw.contains("outside()"));

    let body = body_without_comments(source, "victim");
    assert!(body.contains("if ready() { finish(); }"));
    assert!(body.ends_with('}'));
    assert!(!body.contains("stripped_line_comment"));
    assert!(!body.contains("stripped_inline_comment"));
    assert!(!body.contains("outside()"));
}

#[test]
fn raw_body_extraction_survives_quoted_comment_markers_in_generic_functions() {
    let expected = r#"{ let text = "{:#x} // }"; // removed_generic_comment
    first(); }"#;
    for visibility in ["pub fn ", "pub(crate) fn ", "fn "] {
        let source = format!(
            "fn foo_bar() {{ wrong(); }}\n\
             {visibility}foo<'a>(value: &'a str) {expected}\n\
             pub fn foo() {{ later(); }}"
        );
        assert_eq!(fn_body(&source, "foo"), expected);
        let filtered = rust_body_without_comments(&source, "foo");
        assert!(filtered.contains("\"{:#x} // }\""));
        assert!(filtered.contains("first();"));
        assert!(!filtered.contains("removed_generic_comment"));
        assert!(!filtered.contains("wrong();") && !filtered.contains("later();"));
    }
    // A later generic declaration must not displace an earlier plain one.
    let plain_first = "fn foo() { first(); }\npub fn foo<'a>() { later(); }";
    assert_eq!(fn_body(plain_first, "foo"), "{ first(); }");
    let plain = "fn foo_bar() { wrong(); }\nfn foo() { right(); }";
    assert_eq!(fn_body(plain, "foo"), "{ right(); }");
    assert!(std::panic::catch_unwind(|| fn_body("fn foo_bar() { wrong(); }", "foo")).is_err());
}

/// `fn_body` is what a text guard calls to isolate one function, so it gets its
/// own proof: a body full of literal braces and comments has to come back
/// whole. The guards World B wrote against it keyed on `unmap_cr3` shapes this
/// tree does not have (§6), so this test is currently its only caller.
#[test]
fn the_body_matcher_survives_braces_inside_literals() {
    let src = concat!(
        "pub fn earlier() { let word: &'static str = \"}\"; let c = 'z'; }\n",
        "pub fn named() { let _: &'a str = \"{\"; 'done: loop { break 'done; } }\n",
        "pub fn victim() -> u8 {\n",
        "    let s = \"}\";\n",
        "    let t = \"a {b} c\";\n",
        "    let u = '\\'';\n",
        "    // a } in a comment\n",
        "    if true { 1 } else { 2 }\n",
        "}\n",
        "pub fn after() -> u8 { 9 }\n",
    );
    assert_eq!(fn_body(src, "earlier"), "{ let word: &'static str = \"}\"; let c = 'z'; }");
    assert_eq!(fn_body(src, "named"), "{ let _: &'a str = \"{\"; 'done: loop { break 'done; } }");
    let body = fn_body(src, "victim");
    assert!(body.contains("if true"), "body was truncated: {body:?}");
    assert!(body.contains("a {b} c"), "body was truncated: {body:?}");
    assert!(
        !body.contains("pub fn after"),
        "body ran past its own close"
    );
    assert_eq!(fn_body(src, "after"), "{ 9 }");
}

/// `unmap_cr3_impl` must not return a region's physical frames to the allocator
/// until a *cross-CPU* shootdown has completed. The public `unmap_cr3` wrapper
/// must enter that helper through the address-space read lease.
///
/// The defect this pins down: the unmap path used to punch out the PTE, issue a
/// local-only `invlpg`, and then free the frames on the last reference. On SMP
/// another CPU may still hold a translation for those frames, so the reclaim
/// handed a live `USER_RW` alias to whatever the PMM allocated next.
///
/// A source guard rather than a unit test because the thing being asserted is
/// an *ordering* property of production code across a function boundary — the
/// shootdown call and the free must both be present, and the free must be
/// reachable only after the shootdown's result has been tested.
#[test]
fn shared_unmap_does_not_reclaim_before_a_cross_cpu_shootdown() {
    let wrapper = fn_body(SHARED_CHANNEL, "unmap_cr3");
    assert!(
        wrapper.contains("acquire_aspace_read(cr3)") && wrapper.contains("unmap_cr3_impl"),
        "unmap_cr3 must hold the address-space read lease around the production helper"
    );
    let body = fn_body(SHARED_CHANNEL, "unmap_cr3_impl");
    assert!(
        body.contains("shootdown_global"),
        "unmap_cr3_impl must invalidate remote CPUs' TLBs before it can free frames"
    );
    // The gate has to be a real branch, not an ignored call.
    assert!(
        body.contains("!outcome.is_complete()"),
        "unmap_cr3_impl must test the shootdown result and take a retain path when a CPU is missing"
    );
    // ...and the free must be behind that gate, i.e. after it in source order.
    // The return is `retire_frames`, which now also gives the charged process
    // its SHM pages back (`MUST 2`) *after* the frame return, so the quota is
    // never credited while the frames are still pinned.
    let gate = body.find("!outcome.is_complete()").expect("gate");
    let free = body
        .find("retire_frames(phys, pages, charge)")
        .expect("unmap_cr3_impl must free the frames once the shootdown completed");
    assert!(
        free > gate,
        "unmap_cr3_impl frees frames before the shootdown gate — that is the defect"
    );
}

/// Numeric CR3 values are reusable. Raw mutation/destroy entry points must stay
/// unsafe so a caller cannot deschedule before a lease lookup and resume against
/// a recycled root without explicitly accepting the same-root lifetime contract.
#[test]
fn raw_cr3_mutators_require_an_explicit_lifetime_contract() {
    for signature in [
        "pub unsafe fn map_into_cr3(",
        "pub unsafe fn map_into_cr3_with_prot(",
        "pub unsafe fn unmap_cr3(",
        "pub unsafe fn unmap_region_for_cr3(",
        "pub unsafe fn destroy(region_id",
    ] {
        assert!(
            SHARED_CHANNEL.contains(signature),
            "raw CR3 mutator lost its unsafe lifetime contract: {signature}"
        );
    }
}

/// The retain path must keep the mapping record, so the frames stay pinned and
/// a later unmap/destroy can retry the shootdown rather than leaking the
/// region forever or freeing it unsafely.
#[test]
fn an_incomplete_shootdown_retains_rather_than_frees() {
    let body = fn_body(SHARED_CHANNEL, "unmap_cr3_impl");
    assert!(
        body.contains("frames retained"),
        "unmap_cr3_impl must name the retain path so the refusal is diagnosable"
    );
    assert!(
        body.contains("UNMAP_RETAINED.fetch_add"),
        "an incomplete shootdown must be counted, so a reader can tell 0 from 'never happened'"
    );
}

/// The registry is shared mutable state reached from several CPUs. Handing out
/// `&mut` from a bare `UnsafeCell` was the second half of this defect (a data
/// race on the region `Vec` and the refcount), and `docs/lock-ordering.md`
/// already listed it as outstanding.
#[test]
fn the_shared_registry_is_behind_a_lock() {
    assert!(
        !SHARED_CHANNEL.contains("unsafe impl Sync for SharedWrapper"),
        "shared_channel must not hand out `&mut` from an UnsafeCell with no lock"
    );
    assert!(
        SHARED_CHANNEL.contains("DiagSpinLock<SharedState"),
        "the shared registry must be guarded by a SpinLock"
    );
}

/// A dead address space must retire its shared-mapping records, and it must do
/// so *before* the PML4 frame goes back to the allocator.
///
/// The second half is the load-bearing part. `cr3` is a physical frame, not an
/// identity: the allocator is first-fit, so the frame freed at the end of
/// `destroy` is the natural candidate for the next `new_user()`. A record that
/// outlives that call is indistinguishable from a live one, and `unmap_cr3`
/// would authorise tearing down a region in whichever process inherited the
/// frame. Moving the call below the free reopens exactly that hole.
#[test]
fn address_space_destroy_retires_shared_records_before_freeing_the_pml4() {
    let body = fn_body(ADDRESS_SPACE, "destroy");
    // Match the *statement*, not the bare identifier. Searching for
    // `forget_cr3` or `free_table_hierarchy` alone also matches that text
    // inside a comment explaining why the ordering matters — which is exactly
    // the kind of comment a future reader is most likely to add here.
    // Requiring the call-with-arguments form means only real code can satisfy
    // it.
    let lease = body
        .find("acquire_aspace_write(pml4_phys)")
        .expect("AddressSpace::destroy must exclude raw SHM map/unmap operations");
    let preflight = body
        .find("prepare_cr3_for_destroy_locked(pml4_phys)")
        .expect("AddressSpace::destroy must resolve retained SHM unmaps under the lease");
    let release = body
        .find("forget_cr3(pml4_phys);")
        .expect("AddressSpace::destroy must retire the space's shared mapping records");
    let free_root = body
        .find("free_table_hierarchy(pml4_phys);")
        .expect("AddressSpace::destroy must still free the page-table hierarchy");
    assert!(
        lease < preflight && preflight < release && release < free_root,
        "the teardown lease, SHM preflight, and record retirement must precede the \
         cr3 frame return, or a raw map/unmap can race a recycled page-table root"
    );
}

/// The registry must stay the single place that knows about mapping records.
///
/// `forget_cr3` is what makes teardown safe, so it has to exist; a guard
/// here is cheaper than rediscovering the ABA from the interleaving.
#[test]
fn shared_channel_exposes_a_way_to_retire_records_for_a_dying_space() {
    assert!(
        SHARED_CHANNEL.contains("pub(crate) fn forget_cr3"),
        "shared_channel must expose forget_cr3 so address-space teardown can \
         retire mapping records before the cr3 frame is recycled"
    );
    assert!(
        SHARED_CHANNEL.contains("pub fn mapping_count"),
        "shared_channel must expose mapping_count so a test can observe that a \
         record did not outlive its address space"
    );
}

/// A handle must not stay valid across a close and the slot's reallocation.
///
/// `allocate` returns the slot index, so before this check a handle kept across
/// a `close` silently addressed whatever later occupied that slot — and with
/// the *new* occupant's rights. Deleting the comparison in `get` reopens that
/// exactly, and no other test in the tree would notice: the stale-handle case
/// needs a specific allocate/close/allocate sequence.
#[test]
fn handle_lookup_checks_the_generation_not_just_the_slot() {
    let body = fn_body(IPC, "get");
    assert!(
        body.contains("entry.generation != generation"),
        "HandleTable::get must compare the slot's generation, or a stale handle \
         silently targets whatever now occupies the slot"
    );
    // The generation must be advanced on every allocation, or a reallocated
    // slot would mint a handle indistinguishable from the previous one.
    //
    // `allocate` now delegates to `allocate_with_object`, so the advance lives
    // there; the guard follows the code rather than pinning a shape it no
    // longer has. `a_granted_handle_also_advances_its_slot_generation` pins the
    // delegated body directly.
    let alloc = fn_body(IPC, "allocate_with_object");
    assert!(
        alloc.contains("entry.generation = entry.generation.wrapping_add(1)"),
        "the shared allocation path must advance the slot generation on every \
         handout, or a reallocated slot would mint a handle indistinguishable \
         from the previous one"
    );
    // And a stale close must not be allowed to retire the new occupant.
    let close = fn_body(IPC, "close");
    assert!(
        close.contains("stale handle"),
        "HandleTable::close must refuse a handle whose generation no longer matches, \
         or a stale close destroys a live object"
    );
}

/// The syscall gate must not reach a port except through the authorization check.
///
/// This is the load-bearing guard for B2. The defect was one line — `let port = a0;`
/// — and it is invisible to every other test in the tree, because a suite that
/// only exercises legitimate IPC passes just as happily when any process may
/// touch any port. So the shape of the gate is pinned here as text.
///
/// The guest `ipc_authz.stranger_cannot_receive` case does drive the real path,
/// but it needs a full boot; this runs in CI.
#[test]
fn the_ipc_syscall_gate_resolves_a_handle_before_touching_a_port() {
    let syscalls = fn_body(SYSCALL, "dispatch_syscall");
    // `a0` must be resolved, not adopted.
    assert!(
        !syscalls.contains("let port = a0;"),
        "SYS_IPC_SEND/SYS_IPC_RECV must not adopt a0 as a port id: a raw global \
         id is enumerable and carries no rights, which is exactly defect B2"
    );
    // Both directions must go through the same resolver. `resolve_port_op` is
    // the guarded form: it takes the operation reference and hands back a
    // `PortOp` that releases it on drop, so an early return cannot leak one.
    // Either spelling is accepted, but only these two — a call to some other
    // resolver would mean a second place that decides authority.
    for (arm, right) in [("SEND", "RIGHT_SEND"), ("RECV", "RIGHT_RECV")] {
        let via_op = syscalls.contains(&format!("resolve_port_op(pid, a0, proc::{right})"));
        let via_plain = syscalls.contains(&format!("resolve_port(pid, a0, proc::{right})"));
        assert!(
            via_op || via_plain,
            "SYS_IPC_{arm} must resolve a0 to a port with the {right} right"
        );
    }

    // And the guarded form, once used, must actually be guarded: the arm has to
    // hold the value it got back, or the destructor fires immediately and the
    // reference protects nothing.
    assert!(
        syscalls.contains("let op = match proc::resolve_port_op"),
        "the guarded resolver's result must be bound; a discarded PortOp drops \
         at once and leaves the operation unprotected"
    );
    assert!(
        syscalls.contains("guard.into_waiter()"),
        "the blocking receive must transfer the PortOp to a waiter reference \
         explicitly; letting the guard drop as well would release a reference \
         the parked thread now owns"
    );

    // The hand-maintained `end_port_op` must not still be paired by hand: that
    // is the failure mode the guard exists to remove, and leaving the old calls
    // in place would double-release.
    assert!(
        !syscalls.contains("proc::end_port_op("),
        "the syscall gate must not release operation references by hand; the \
         PortOp destructor owns that. A stray end_port_op double-releases."
    );
    // The wait key must stay the port id, or sender and receiver — which hold
    // different handles for the same object — would never rendezvous.
    assert!(
        syscalls.contains("sched_block_on(port,"),
        "the blocking receive must park on the resolved port id, not on the \
         handle: the two peers never share a handle value"
    );
}

/// A grant must be reduced against what the granter actually holds.
///
/// Without the intersection a process could hand out authority it does not have,
/// which would make the grant mechanism a privilege-escalation primitive rather
/// than delegation.
#[test]
fn a_grant_is_reduced_to_what_the_granter_holds() {
    let proc_src = include_str!("../../kernel/src/proc.rs");
    let body = fn_body(proc_src, "grant_port_handle");
    assert!(
        body.contains("entry.rights & mask"),
        "grant_port_handle must reduce the requested rights against the \
         granter's own rights"
    );
    assert!(
        body.contains("Rights::GRANT"),
        "delegating must require the GRANT right, or any holder of a port could \
         share it whether or not it was theirs to share"
    );
    assert!(
        body.contains("cannot grant to self"),
        "granting to self must be refused: it is always a bug and would let a \
         process manufacture a second name for its own authority"
    );
}

/// The generation must advance on `allocate_with_object` too, not only on
/// `allocate`.
///
/// The two are separate functions now, so a guard that only checked `allocate`
/// would pass while a *granted* handle reused a slot without advancing — which
/// is precisely how a stale grant comes back to life.
#[test]
fn a_granted_handle_also_advances_its_slot_generation() {
    let body = fn_body(IPC, "allocate_with_object");
    assert!(
        body.contains("entry.generation = entry.generation.wrapping_add(1)"),
        "allocate_with_object must advance the generation exactly as allocate \
         does, or a granted handle can collide with the slot's next occupant"
    );
}

/// The registry must be reached only under the scheduler lock.
///
/// The IPC registry used to be a bare `UnsafeCell` with no synchronization at
/// all. Adding a refcount underneath that would have turned a latent SMP race
/// into a use-after-free, so the lock is part of the lifetime design rather than
/// incidental tidying — and a regression here would be silent.
#[test]
fn the_ipc_registry_is_guarded_by_the_scheduler_lock() {
    for (name, body) in [
        ("port_create", fn_body(IPC, "port_create")),
        ("port_close", fn_body(IPC, "port_close")),
        ("port_send", fn_body(IPC, "port_send")),
        ("port_recv", fn_body(IPC, "port_recv")),
        ("port_exists", fn_body(IPC, "port_exists")),
        ("port_pending_count", fn_body(IPC, "port_pending_count")),
        // `port_has_messages` was deleted as dead by the W-d warning batch; its
        // only surviving form is `port_has_messages_locked`, checked below.
    ] {
        assert!(
            body.contains("lock_sched_pub()"),
            "ipc::{name} reads or writes the registry without the scheduler lock; \\
             the registry is shared mutable state and every entry point must hold it"
        );
    }
    // The deleted `port_has_messages` wrapper took the lock itself. Its registry
    // read survives only as `port_has_messages_locked`, which now takes the
    // scheduler guard as a parameter: a caller without the guard does not
    // compile, so the precondition is checked by the compiler and not by a
    // sentence in a comment. This check only pins that the parameter is still
    // there.
    let signature = IPC
        .split_once("fn port_has_messages_locked(")
        .expect("port_has_messages_locked must exist")
        .1;
    let signature = &signature[..signature.find('{').expect("a body follows the signature")];
    assert!(
        signature.contains("&mut ") && signature.contains("SchedGuard"),
        "port_has_messages_locked must take the scheduler guard by &mut reference: \
         the lock-held precondition has to be a parameter, so a caller without \
         the guard does not compile"
    );

    // The contract is still worth writing down for the next reader; the guard
    // parameter is what enforces it.
    assert!(
        IPC.contains("with the scheduler lock already held."),
        "port_has_messages_locked must keep its caller-holds-the-scheduler-lock \
         contract next to the definition; the guard parameter is what enforces it"
    );
    // `ipc_state()` hands out a `&'static mut`; its contract is "caller holds the
    // lock", so that must be written down where a caller will read it.
    assert!(
        IPC.contains("/// The registry state. **Callers must already hold the scheduler lock.**"),
        "ipc_state() returns a &mut to shared state; its lock precondition must be \\
         documented on the function, not only in a module comment"
    );
}

/// The W-d warning batch deleted several helpers; their doc links must not be
/// left pointing at names that no longer resolve. Rustdoc cannot run under the
/// static-only boundary, so the absence of the exact link spellings is pinned
/// here instead of waiting for a documentation build.
#[test]
fn no_dangling_doc_links_to_deleted_ipc_helpers() {
    for (file, source, dead_link) in [
        ("ipc.rs", IPC, "[`Self::reduce_rights`]"),
        ("proc.rs", PROC, "[`wake_object`]"),
        ("ipc.rs", IPC, "[`port_has_messages`]"),
    ] {
        assert!(
            !source.contains(dead_link),
            "{file} still links to {dead_link}, a helper deleted by the W-d warning batch"
        );
    }
}

/// A wake must happen inside a single critical section that also covers the
/// queue access it decides.
///
/// This guard used to forbid waking under the registry lock, because
/// `wake_object` took that lock itself and nesting on a non-reentrant spinlock
/// self-deadlocks. That is still true — and it is why the locked variants
/// `wake_object_locked` / `wake_object_port_closed_locked` exist. What changed
/// is that `port_send` and `port_close` now call *those*, under one
/// acquisition, instead of dropping the lock to call the locking form and
/// re-acquiring afterwards. That gap was the defect: a receiver could park
/// between the wake and the queue access and be reclaimed underneath.
///
/// So the invariant pinned here is the one that is load-bearing now:
/// * the locking wake entry points must not be called with the lock held, and
/// * the wake and the queue access must share one critical section, so no second
///   `lock_sched_pub` appears after the wake.
#[test]
fn a_wake_and_its_queue_access_share_one_critical_section() {
    let proc_src = include_str!("../../kernel/src/proc.rs");
    for (name, body) in [
        ("port_send", fn_body(IPC, "port_send")),
        ("port_close", fn_body(IPC, "port_close")),
    ] {
        // The locking forms re-acquire the scheduler lock; calling them with it
        // held deadlocks. Only the `_locked` forms may appear under the lock.
        assert!(
            !body.contains("crate::proc::wake_object("),
            "ipc::{name} calls the locking wake_object while it may hold the \
             scheduler lock; use wake_object_locked instead — nesting a \
             non-reentrant spinlock self-deadlocks"
        );
        assert!(
            !body.contains("proc::wake_object_port_closed("),
            "ipc::{name} calls the locking wake_object_port_closed while it may \
             hold the scheduler lock; use wake_object_port_closed_locked \
             instead — nesting a non-reentrant spinlock self-deadlocks"
        );
        // And the locked form is required, so the wake cannot simply be lost.
        assert!(
            body.contains("wake_object_locked(")
                || body.contains("wake_object_port_closed_locked("),
            "ipc::{name} must wake under the lock it already holds, so the wake \
             and the queue access are one atomic decision"
        );
        // One acquisition, not a probe/release/re-acquire sandwich: a second
        // `lock_sched_pub` after the wake reopens the window this repair closed.
        let locks = body.matches("proc::lock_sched_pub()").count();
        assert!(
            locks <= 1,
            "ipc::{name} acquires the scheduler lock {locks} times; the wake and \
             the queue access must be one critical section, or another CPU can \
             reclaim the port in between"
        );
    }
    // The locking wake entry points (`wake_object`, `wake_object_port_closed`)
    // are gone: the W-d warning batch deleted them as dead, so the negative
    // assertions above no longer have a form to catch and this guard's value is
    // the "_locked form is required, one critical section" half.
    // And `create_port_handle` must not route through `port_close` while it
    // holds that lock — the self-deadlock this batch found on the
    // `handle table full` path.
    let cph = fn_body(proc_src, "create_port_handle");
    assert!(
        !cph.contains("crate::ipc::port_close("),
        "proc::create_port_handle holds the scheduler lock and port_close takes \
         it again through wake_object_port_closed; that is an unconditional \
         deadlock on the 'handle table full' path. Call force_reclaim directly."
    );
}

/// A granted handle must be counted, and a closed one must be released.
///
/// These are the two ends of the same invariant, and both are invisible from
/// the outside: a missing `add_ref` leaks a port for ever, a missing
/// `release_ref` leaks it too (in the other direction), and neither shows up as
/// a failure — only as growth.
#[test]
fn handle_install_and_release_move_the_port_reference_count() {
    // Creation and grant each install a handle. (`kernel_port_for` was deleted as
    // dead by the W-d warning batch, so it no longer has a body to inspect.)
    let proc_src = include_str!("../../kernel/src/proc.rs");
    for fname in ["create_port_handle", "grant_port_handle"] {
        let body = fn_body(proc_src, fname);
        assert!(
            body.contains("add_ref("),
            "proc::{fname} installs a port handle without taking a reference, so \\
             the port could be reclaimed while a live handle names it"
        );
    }
    // Close releases exactly one.
    let close = fn_body(proc_src, "close_handle_for");
    assert!(
        close.contains("release_ref("),
        "close_handle_for must release the port reference it retires, or every \\
         close leaks the port"
    );
    // Process exit releases all of them, rather than dropping the table.
    let reap = fn_body(proc_src, "reap");
    assert!(
        reap.contains("release_ref("),
        "reap must release the departing process's port references; dropping the \\
         handle table alone loses the counts and strands every port it held"
    );
}

/// Reclamation must require *all three* counters to be zero, and the decision
/// must live in exactly one place.
///
/// A queue with no handles but a parked receiver is still in use: the wait key
/// and the wake path are the queue's. Reclaiming on `refs == 0` alone frees a
/// queue a thread is blocked against, and nothing will ever wake it.
///
/// The third counter is the one this batch added. `ops` is held by an operation
/// that has resolved a handle and not yet finished acting on the queue; without
/// it the port can be reclaimed, and its id reused onto a different object,
/// between the authorization and the access it authorized.
///
/// The decision moved into `ipc_lifetime::LifetimeTable` so the same file can be
/// unit tested off-target, so this guard follows it there rather than checking a
/// copy left behind in `ipc.rs`.
#[test]
fn reclamation_requires_no_handles_no_waiters_and_no_in_flight_operations() {
    let lifetime = include_str!("../../kernel/src/ipc_lifetime.rs");

    // The one definition of unreachable, in the extracted core.
    let unreachable = fn_body(lifetime, "is_unreachable");
    assert!(
        unreachable.contains("s.refs == 0 && s.waiters == 0 && s.ops == 0"),
        "is_unreachable must require refs, waiters AND ops to be zero; reclaiming \
         while any of the three is non-zero frees a queue that is still in use"
    );

    // Every release must funnel through that one decision, so no path can hold a
    // subtly different opinion about when a port dies.
    let settle = fn_body(lifetime, "settle");
    assert!(
        settle.contains("is_unreachable"),
        "settle must be driven by is_unreachable, or the reclamation rule and the \
         lifetime counters can disagree"
    );
    for fname in ["release_ref", "release_waiter", "end_op"] {
        let body = fn_body(lifetime, fname);
        assert!(
            body.contains("self.settle(port_id)"),
            "LifetimeTable::{fname} must reach reclamation through settle(); a \
             release that decides for itself can miss a counter"
        );
    }

    // `ipc::maybe_reclaim` was deleted as dead by the W-d warning batch. What
    // this guard protects is the single decision, not that wrapper: ipc.rs may
    // only destroy a port through the lifetime table's own rule.
    let ipc_force = fn_body(IPC, "force_reclaim");
    assert!(
        ipc_force.contains("self.life.force_reclaim(port_id)"),
        "ipc::IpcState::force_reclaim must ask the lifetime table rather than \
         re-deriving the rule; a second copy of the condition is a second thing \
         to get wrong"
    );
    assert!(
        !IPC.contains("s.refs == 0 && s.waiters == 0 && s.ops == 0"),
        "ipc.rs must not carry its own copy of the reclamation condition; the \
         single rule lives in ipc_lifetime::is_unreachable"
    );

    // An explicit close must refuse while an operation is in flight, rather than
    // freeing a queue a CPU is midway through using.
    let force = fn_body(lifetime, "force_reclaim");
    assert!(
        force.contains("port busy") && force.contains("s.ops != 0"),
        "LifetimeTable::force_reclaim must refuse while an operation is in flight \
         ('port busy'); otherwise port_close frees a queue another CPU is using"
    );
}

/// Every waiter reference taken must be given back.
///
/// This is the defect the batch found: `add_waiter` had exactly one call site and
/// `release_waiter` had **none**, so every parked receiver pinned its port for
/// the rest of the boot and no port that had ever been waited on could be
/// reclaimed. Nothing failed — the leak was silent, which is why the existing
/// "returns to baseline" test missed it: its cycles never park a receiver.
#[test]
fn every_waiter_reference_is_released() {
    let proc_src = include_str!("../../kernel/src/proc.rs");

    // The acquisition.
    assert!(
        proc_src.contains("port_op_becomes_waiter("),
        "sched_block_on must register its waiter through port_op_becomes_waiter; a \
         park that does not take a waiter reference is invisible to reclamation"
    );

    // The releases: one per way a thread stops being blocked on a port.
    let releases = proc_src.matches("port_release_waiter(").count();
    assert!(
        releases >= 6,
        "expected the waiter reference to be released on every un-park path — \
         wake_object_locked (both exits), wake_object_port_closed_locked, \
         exit_current, terminate, expire_recv_deadlines and cancel_recv — found \
         only {releases} call sites"
    );
    for fname in [
        "wake_object_locked",
        "wake_object_port_closed_locked",
        "exit_current",
        "terminate",
        "expire_recv_deadlines",
        "cancel_recv",
    ] {
        let body = fn_body(proc_src, fname);
        assert!(
            body.contains("port_release_waiter("),
            "proc::{fname} clears a thread's wait key without releasing the port's \
             waiter reference; the port stays pinned for the rest of the boot"
        );
    }
}

/// A selftest case that resolves a handle must give the operation reference back.
///
/// `proc::resolve_port` takes an `ops` reference and records no `held_port`
/// owner, so pairing is the caller's job. The battery's eight authorization and
/// lifetime cases resolved and used without ever calling `end_port_op` — which is
/// why the primitive had no caller at all — so every port one of them touched
/// kept an in-flight operation forever: `settle` never reclaims a slot whose
/// `ops` is nonzero, and `force_reclaim` refuses it as busy, so the port could
/// not even be closed explicitly. The repair makes the pairing structural rather
/// than reviewed: the only legal way for a case to resolve is through
/// `shell::with_resolved_port`, which owns the release. This guard is what keeps
/// a ninth case from going back to the raw call.
#[test]
fn shell_port_resolves_are_paired_with_a_release() {
    let shell_src = include_str!("../../kernel/src/shell.rs");

    // One direct call is allowed, and it is the helper's own.
    let raw = shell_src.matches("proc::resolve_port(").count();
    assert!(
        raw == 1,
        "shell.rs must resolve a port only through its pairing helper: found {raw} \
         direct `proc::resolve_port` call sites, and every one past the helper leaks \
         the operation reference that pins the port for the rest of the boot"
    );

    let helper = fn_body(shell_src, "with_resolved_port<T>");
    assert!(
        helper.contains("proc::resolve_port(") && helper.contains("proc::end_port_op("),
        "shell::with_resolved_port must take the reference and give it back; the \
         leak returns as soon as either half of the pairing leaves the helper"
    );

    // The definition's generic list keeps `with_resolved_port<` away from the
    // `with_resolved_port(` this counts, so this is call sites only.
    let paired = shell_src.matches("with_resolved_port(").count();
    assert!(
        paired >= 8,
        "expected the eight authorization and lifetime cases to resolve through the \
         pairing helper, found {paired} call sites"
    );
}

/// `reap` must release port references under the scheduler lock.
///
/// `ipc_state()` hands out a `&'static mut` whose documented precondition is that
/// the caller holds the scheduler lock. `reap` was the one caller that did not:
/// its `release_ref` loop mutated the shared registry, including the free-id
/// list, with no lock at all. On SMP that is a concurrent mutation of shared heap
/// state, so two CPUs could hand the same port id to two live ports.
#[test]
fn reap_releases_port_references_under_the_scheduler_lock() {
    let proc_src = include_str!("../../kernel/src/proc.rs");
    let reap = fn_body(proc_src, "reap");
    assert!(
        reap.contains("lock_sched()"),
        "proc::reap touches ipc_state() and therefore must hold the scheduler lock; \
         the registry is shared mutable state"
    );
    // The lock must actually enclose the releases, not merely appear somewhere in
    // the function, so require the acquisition to precede them in the source.
    let lock_at = reap.find("lock_sched()").expect("reap must take the lock");
    let release_at = reap
        .find("release_ref(")
        .expect("reap must release the departing process's references");
    assert!(
        lock_at < release_at,
        "proc::reap acquires the lock after the release loop, or not around it at \
         all; the references must be released inside the critical section"
    );
}

/// The handle encoding must keep room for a generation, and must not alias
/// `INVALID_HANDLE`.
///
/// If the slot field were widened past `MAX_HANDLES` the high bits would start
/// carrying slot information and `decode` would compute the wrong index.
#[test]
fn the_handle_encoding_reserves_enough_bits_for_the_slot_and_a_generation() {
    assert!(
        IPC.contains("const HANDLE_SLOT_BITS: u32 = 7;"),
        "the slot field must be 7 bits: 64 handles encoded as slot+1, plus the \
         never-issued 0"
    );
    assert!(
        IPC.contains("HANDLE_SLOT_BITS: u32 = 7"),
        "HANDLE_SLOT_BITS must stay 7 unless MAX_HANDLES changes with it"
    );
}

/// A shootdown that reclaims memory has to flush *before* it acknowledges.
///
/// If the target acked first, the initiator would treat the await as a promise
/// that no stale translation survives while this CPU could still write through
/// one — which is the whole defect again, one layer down.
#[test]
fn the_shootdown_handler_flushes_before_it_acks() {
    let body = fn_body(SMP, "on_reschedule_ipi");
    let flush = body.find("flush_local_tlb(").expect("handler must flush");
    let ack = body.find("ack_ipi(").expect("handler must ack");
    assert!(
        flush < ack,
        "the TLB shootdown handler acks before it flushes; the await would be a lie"
    );
}

/// The two calls in this tree that never come back; both are declared `-> !`.
const NEVER_RETURNS: [&str; 2] = ["arch::shutdown(", "arch::halt("];

fn battery_diverges(battery: &str) -> bool {
    NEVER_RETURNS.iter().any(|call| battery.contains(call))
}

/// A top-level function, from its signature to the first line that is only `}`.
///
/// `fn_body`'s brace walk cannot be used on the boot battery: its body is well
/// over a thousand lines and holds more braces inside strings than outside
/// them, so the walk ended wherever the strings left it. Measured, not assumed —
/// asked for `shell::selftest` at the revision that grew this comment it
/// returned a slice running past the function's closing brace and into the
/// `loop` that opens `read_line`'s blocking read further down the same file,
/// which is how the first draft of the guard below failed against repaired
/// source. The two anchors above are deliberately symbol-shaped rather than
/// `path:line`: adding a line anywhere in `shell.rs` moves both counts, and the
/// exact body length this comment first quoted (1,277, measured at that
/// revision) had already grown by the time the guard shipped.
fn fn_slice<'a>(source: &'a str, sig: &str) -> &'a str {
    let start = source
        .find(sig)
        .unwrap_or_else(|| panic!("{sig} not found"));
    let rest = &source[start..];
    let end = rest
        .find("\n}\n")
        .unwrap_or_else(|| panic!("{sig} has no brace at column 0 closing it"));
    &rest[..end + 2]
}

/// The region of a battery that decides whether the boot hands anything back:
/// everything from its own suite-complete marker to the end of the function.
fn after_marker(battery: &str) -> &str {
    let at = battery
        .find("[TEST:SUITE_COMPLETE]")
        .expect("a battery that prints no suite-complete marker has no hand-back region");
    &battery[at..]
}

fn region_swallows_the_boot(region: &str) -> bool {
    battery_diverges(region) || region.contains("loop {")
}

/// The boot battery must hand the machine back instead of ending the boot.
///
/// `shell::selftest` used to close with `arch::shutdown()` on a clean suite and
/// `arch::halt(); loop {}` on a failing one, so it never returned — and
/// `boot_tail` enters the console on the line after the battery call. A real
/// boot therefore had no prompt to type into, which is what
/// `docs/MASTER_PLAN.md`'s R18 row 3 measured as `boot_prompt_total=0` against
/// a stub that does run a REPL. Neither arm was load-bearing for a leg: every
/// marker leg stops on the `[TEST:SUITE_COMPLETE]` line the battery prints
/// itself, and `runner::run_until` terminates QEMU when it sees it, so the
/// guest's own exit never ended anything.
#[test]
fn boot_battery_returns_to_the_console() {
    let main_src = include_str!("../../kernel/src/main.rs");
    let shell_src = include_str!("../../kernel/src/shell.rs");

    let boot = fn_slice(main_src, "fn boot_tail(");
    let battery = boot
        .find("shell::selftest();")
        .expect("boot_tail must run the battery");
    let console = boot
        .find("shell::run(db)")
        .expect("boot_tail must enter the console");
    assert!(
        battery < console,
        "boot_tail must run the battery and then reach shell::run; a console \
         ahead of the battery would print its prompt before the markers"
    );

    let body = fn_slice(shell_src, "pub fn selftest(");
    assert!(
        !battery_diverges(body),
        "shell::selftest must return to its caller: {NEVER_RETURNS:?} both keep \
         it away from `shell::run(db)`, and a boot that reaches no console has \
         no journey to drive"
    );
    assert!(
        !region_swallows_the_boot(after_marker(body)),
        "nothing a battery prints after its own suite-complete marker may spin \
         or power off, because that region is the whole distance between the \
         battery and the console"
    );
}

/// The guards above have to be able to fail, so here is the evidence that they
/// can.
///
/// The bytes below are the tail the repair deleted, copied verbatim from
/// `kernel/src/shell.rs` at `bad2010` (2198..2204 of that revision). The
/// predicates reject them and accept the body that replaced them, so a green
/// `boot_battery_returns_to_the_console` means the tail is gone rather than
/// that the check reads nothing.
#[test]
fn boot_battery_guard_rejects_the_deleted_tail() {
    const DELETED_TAIL: &str = r#"    // Shut down the machine so the test harness can collect results.
    if failed == 0 {
        crate::arch::shutdown();
    } else {
        crate::arch::halt();
        loop {}
    }
"#;
    assert!(
        battery_diverges(DELETED_TAIL),
        "the predicate must reject the pre-repair tail; if it does not, the \
         guard prices nothing and its verdict is decoration"
    );
    assert!(
        region_swallows_the_boot(DELETED_TAIL),
        "the hand-back region must reject it too: this is the region the repair \
         changed, and a predicate blind to it cannot tell the repair landed"
    );

    let shell_src = include_str!("../../kernel/src/shell.rs");
    let current = fn_slice(shell_src, "pub fn selftest(");
    assert!(
        !battery_diverges(current),
        "the current battery body must be the one that returns"
    );
    assert!(
        !region_swallows_the_boot(after_marker(current)),
        "and the region after its marker must be the comment the repair left"
    );
    assert!(
        current.contains("[TEST:SUITE_COMPLETE]"),
        "the discrimination is only meaningful if the same body still prints \
         the marker every leg waits for"
    );
}

/// The `save` arm of the console dispatch, from its label to the arm after it.
///
/// The region is bounded by the next arm label at save's own indentation rather
/// than by braces, because the arm holds two `=> ` arms of its own inside the
/// `match`, and a quote-then-arrow search stops on those.
///
/// The label is matched at the arrow and not at a following brace: the arm is now
/// `match save_request(...)`'s expression, so it never opens a block of its own,
/// and pinning the slice to `"save" => {` would make this helper read a dispatch
/// that no longer has that shape.
fn save_arm(source: &str) -> &str {
    let run = fn_slice(source, "pub fn run(");
    let label = "\"save\" =>";
    let start = run
        .find(label)
        .expect("the console dispatch must carry a save arm");
    let after_label = start + label.len();
    let rest = &run[after_label..];
    let offset = rest
        .find("\n            \"")
        .expect("the arm that follows save, which closes save's region");
    &run[start..after_label + offset]
}

/// The signature both halves of the `save` guard read. They have to name the same
/// region: a falsifier that slices a different one certifies nothing about the
/// guard's needle. The generic parameter sits between the name and the paren, so
/// the signature stops at the name.
const SAVE_CARVE_SIG: &str = "pub(crate) fn save_request";

/// Whether a `save` arm builds the text it writes out of the tokens the capped
/// iterator was allowed to yield.
///
/// `run`'s dispatcher stops tokenising at `WORDS_MAX`, so this is the shape that
/// loses the end of a long text while still printing the byte count of what
/// survived as a completed, flushed write.
fn payload_from_capped_tokens(arm: &str) -> bool {
    arm.contains("collect::<Vec") || arm.contains("String::new()")
}

/// `save PATH TEXT...` must write the text that was typed.
///
/// Measured on a real boot at `f048064` (journey leg j2): a 48-byte payload came
/// back as `save /wdata/QODJRN.TXT: wrote 28 byte(s), flushed`, and `cat` read
/// exactly those 28 bytes. The console had echoed the whole command, so the
/// operator saw their own text, a success line, and a file that was missing its
/// tail — which is the failure mode a user journey must not be allowed to have.
#[test]
fn console_save_writes_the_text_that_was_typed() {
    let shell_src = include_str!("../../kernel/src/shell.rs");
    let arm = save_arm(shell_src);
    let request = fn_slice(shell_src, SAVE_CARVE_SIG);
    // The carve moved out of the arm so the guest battery can drive it; the arm's
    // job is now to call it and to render the refusal, so the region each half of
    // this guard reads is the one that holds that half.
    assert!(
        arm.contains("save_request(&mut words)"),
        "the save arm must dispatch through the one carve the battery also drives; \
         the arm as it now stands is {arm}"
    );
    assert!(
        request.contains("words.tail()"),
        "save must take its payload from the untouched remainder of the line; the \
         carve as it now stands is {request}"
    );
    assert!(
        request.contains("path.is_empty() || text.is_empty()"),
        "and the refusal has to be the pair being incomplete, which is the contract \
         the console states as `usage: save PATH TEXT...`"
    );
    assert!(
        arm.contains("usage: save PATH TEXT..."),
        "a refused save must print the usage line rather than write what arrived; \
         the arm as it now stands is {arm}"
    );
    assert!(
        !payload_from_capped_tokens(arm),
        "save must not rebuild its text from the token stream the dispatcher caps, \
         because that is what shortened the 48-byte payload to 28 bytes"
    );
    assert!(
        !payload_from_capped_tokens(request),
        "and the same rule holds of the carve the arm now delegates to"
    );

    // The cap the tail works around is still in force, so the guard above is
    // pricing a payload that really does bypass it rather than a line that no
    // longer has anything to lose.
    assert!(
        shell_src.contains("const WORDS_MAX: usize ="),
        "WORDS_MAX is the reason the tail is needed; if the cap is gone the guard \
         needs re-deriving rather than leaving it to assert a shape nothing hits"
    );
    let tail = &shell_src[shell_src
        .find("fn tail(&self)")
        .expect("the remainder helper save reads its payload from")..];
    assert!(
        tail.contains("is_ascii_whitespace"),
        "the remainder must trim the spaces between the path and the text, or every \
         save would begin its file with one"
    );
}

/// The guard above has to be able to fail, so here is the shape it rejects.
///
/// The bytes are the `save` arm as it stood at `f048064`, copied verbatim. The
/// predicate turns on them and off the arm that replaced them, so a green
/// `console_save_writes_the_text_that_was_typed` means the cap was routed around
/// rather than that the check reads nothing.
#[test]
fn console_save_guard_rejects_the_capped_rebuild() {
    const CAPPED_ARM: &str = r#"            "save" => {
                let path = words.next().unwrap_or("");
                let rest = words.collect::<Vec<_>>();
                let mut text = String::new();
                for w in &rest {
                    if !text.is_empty() {
                        text.push(' ');
                    }
                    text.push_str(w);
                }
                if path.is_empty() || rest.is_empty() {
                    crate::kprintln!("usage: save PATH TEXT...");
                } else {
                    match crate::filecmd::save(path, &text) {
                        Ok(n) => crate::kprintln!("save {path}: wrote {n} byte(s), flushed"),
                        Err(e) => crate::kprintln!("save {path}: {}", e.describe()),
                    }
                }
            }
"#;
    assert!(
        payload_from_capped_tokens(CAPPED_ARM),
        "the predicate must reject the pre-repair arm; if it does not, the guard \
         prices nothing and its verdict is decoration"
    );
    assert!(
        !CAPPED_ARM.contains("words.tail()"),
        "and the truncated arm must be the one that has no remainder to read"
    );

    let current = save_arm(include_str!("../../kernel/src/shell.rs"));
    assert!(
        !payload_from_capped_tokens(current),
        "the arm the guard reads now must be the one that keeps the whole line"
    );
    assert!(
        current.contains("filecmd::save(path, text)"),
        "and it must still write through the same file command, so the guard is \
         about the payload's length and not about a verb that moved elsewhere"
    );

    // The two asserts that moved with the carve have to be able to fail too. The
    // pre-repair arm never delegated anything, so the delegation assert rejects it;
    // and a carve that rebuilds from tokens is the same defect wearing a different
    // region, so the predicate has to fire on it as it does on the arm.
    assert!(
        !CAPPED_ARM.contains("save_request(&mut words)"),
        "the old arm must fail the delegation assert; if it passed, that assert would \
         accept a save that never routes through the carve the battery drives"
    );
    const CAPPED_CARVE: &str = r#"pub(crate) fn save_request<'a>(words: &mut Words<'a>) -> Option<(&'a str, &'a str)> {
    let path = words.next().unwrap_or("");
    let rest = words.collect::<Vec<_>>();
    let text = rest.join(" ");
    if path.is_empty() || text.is_empty() {
        return None;
    }
    Some((path, &text))
}
"#;
    assert!(
        payload_from_capped_tokens(CAPPED_CARVE),
        "a carve that rebuilds the payload from the capped token stream is the j2 \
         defect itself, so the predicate has to reject it wherever it is written"
    );
    assert!(
        !CAPPED_CARVE.contains("words.tail()"),
        "and it must be the shape with no remainder to read"
    );
    let shipped = fn_slice(include_str!("../../kernel/src/shell.rs"), SAVE_CARVE_SIG);
    assert!(
        !payload_from_capped_tokens(shipped) && shipped.contains("words.tail()"),
        "while the shipped carve is the one the guard accepts: {shipped}"
    );
}

/// Classify one kernel source: the literal case names it prints a *verdict*
/// for without ever printing a `[TEST:BEGIN]` window for that same name.
///
/// A verdict marker is a claim that a case ran. The runner reads
/// `[TEST:BEGIN] name` as the point the case started and rejects a
/// `PASS`/`FAIL`/`SKIP` whose name never opened a window as a fatal
/// `orphan outcome` -- the kernel reported work it cannot show it began.
/// `kbd.self_check` and `kbd.probe` were exactly that: two boot-path
/// diagnostics that printed `[TEST:PASS]` with no window, so a `fatfs_rw`
/// battery with **zero failing cases** still went red, and `two-boot` refused
/// to hand its writer image to a verifier at all.
///
/// Scope, stated rather than implied: a file that opens any window with a
/// runtime-computed name (`"{}", name`, `"{name}"`, the `case!` macro's
/// `$name`) is exempt, because a static scan cannot pair such a window with a
/// name written elsewhere -- for those files the runner's orphan check stays
/// the backstop. What this catches is the narrower and far more common
/// mistake, which is a hard-coded name printed as a verdict while the same
/// file never prints that name as a window. Every emitter in the tree except
/// the keyboard's was already in the literal-name class, so the rule has no
/// exemptions to maintain.
/// The literal `[TEST:BEGIN] <name>` sites in one source, plus whether the
/// file also opens windows with a computed name.
///
/// A computed window is reported rather than guessed at: a scanner that cannot
/// pair `"{name}"` with a name written elsewhere has to say so, because both of
/// this module's guards depend on knowing which class a file belongs to.
fn begin_sites(source: &str) -> (Vec<String>, bool) {
    const MARK: &str = "\"[TEST:";
    let mut begins: Vec<String> = Vec::new();
    let mut dynamic_window = false;
    for line in source.lines() {
        // A comment that quotes a marker is not an emission site. Every real
        // emission starts its format literal with the marker, so this scan
        // looks only for `"[TEST:` and skips commented-out code wholesale.
        if line.trim_start().starts_with("//") {
            continue;
        }
        let mut rest = line;
        while let Some(at) = rest.find(MARK) {
            let after = &rest[at + MARK.len()..];
            let kind = after
                .split(|c: char| !c.is_alphabetic())
                .next()
                .unwrap_or("")
                .to_string();
            // Past the closing bracket, the name is the leading run of
            // name characters; anything else (`{}`, `$name`, nothing at all)
            // means the name is not literal.
            let name: String = after
                .trim_start_matches(|c: char| c.is_alphabetic())
                .trim_start_matches(']')
                .trim_start()
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '.' || *c == '_')
                .collect();
            if kind == "BEGIN" {
                if name.is_empty() {
                    dynamic_window = true;
                } else if !begins.contains(&name) {
                    begins.push(name);
                }
            }
            rest = after;
        }
    }
    (begins, dynamic_window)
}

fn orphan_verdict_names(source: &str) -> Vec<String> {
    const MARK: &str = "\"[TEST:";
    let (begins, dynamic_window) = begin_sites(source);
    if dynamic_window {
        return Vec::new();
    }
    let mut verdicts: Vec<String> = Vec::new();
    for line in source.lines() {
        if line.trim_start().starts_with("//") {
            continue;
        }
        let mut rest = line;
        while let Some(at) = rest.find(MARK) {
            let after = &rest[at + MARK.len()..];
            let kind = after
                .split(|c: char| !c.is_alphabetic())
                .next()
                .unwrap_or("")
                .to_string();
            let name: String = after
                .trim_start_matches(|c: char| c.is_alphabetic())
                .trim_start_matches(']')
                .trim_start()
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '.' || *c == '_')
                .collect();
            if matches!(kind.as_str(), "PASS" | "FAIL" | "SKIP") && !name.is_empty() {
                verdicts.push(name);
            }
            rest = after;
        }
    }
    let mut orphans: Vec<String> = Vec::new();
    for name in verdicts {
        if !begins.contains(&name) && !orphans.contains(&name) {
            orphans.push(name);
        }
    }
    orphans
}

/// Every `.rs` file under `dir`, sorted, following subdirectories.
#[cfg(unix)]
fn rust_sources(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return out,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(rust_sources(&path));
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
    out.sort();
    out
}

/// The tree may not print a verdict it cannot bound with a window.
///
/// Falsifiable three ways, all of them checked below rather than argued: a
/// literal verdict with no window, a `SKIP` with no window, and the shipped
/// keyboard source as it stood before its windows existed.
#[cfg(unix)]
#[test]
fn no_kernel_source_prints_a_verdict_without_a_window() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../kernel/src");
    let files = rust_sources(&root);
    assert!(
        files.len() >= 40,
        "the marker scan walked {} files under {}; the battery's own source tree is \
         larger, so an empty or truncated walk must not read as a pass",
        files.len(),
        root.display()
    );
    let mut scanned = 0usize;
    let mut offenders = Vec::new();
    for file in &files {
        let source = std::fs::read_to_string(file).expect("kernel source is readable");
        if !source.contains("\"[TEST:") {
            continue;
        }
        scanned += 1;
        let orphans = orphan_verdict_names(&source);
        if !orphans.is_empty() {
            offenders.push(format!("{}: {}", file.display(), orphans.join(", ")));
        }
    }
    assert!(
        scanned >= 8,
        "only {scanned} kernel sources emit markers; the known emitters are shell, \
         ipctest, multicore_test, ipc_race_test, ring3_test, schedtest, irqtest, smp \
         and input, so the walk missed the tree"
    );
    assert!(
        offenders.is_empty(),
        "orphan verdict markers (a PASS/FAIL/SKIP with no [TEST:BEGIN] window for \
         the same name) -- the runner fails the whole run on these:\n{}",
        offenders.join("\n")
    );
}

/// The predicate has to be able to move, or the guard above is a tautology
/// over whatever the tree happens to contain today.
#[test]
fn the_orphan_verdict_predicate_catches_an_unwindowed_verdict() {
    // The shipped shape before `kbd` opened its windows: two verdicts, no
    // window for either name, and one line that interleaves a comment quoting
    // the marker to prove comments are not counted as emission sites.
    const PRE_FIX_KBD: &str = r#"
        // The runner wants a "[TEST:BEGIN] kbd.self_check" here; there is none.
        pub fn guest_checks() {
            match aios_ps2kbd::self_check() {
                Ok(()) => crate::kprintln!("[TEST:PASS] kbd.self_check"),
                Err(reason) => crate::kprintln!("[TEST:FAIL] kbd.self_check reason=\"{reason}\""),
            }
            crate::kprintln!("[TEST:PASS] kbd.probe mode_in={:#04x}", probe.mode_in);
        }
"#;
    assert_eq!(
        orphan_verdict_names(PRE_FIX_KBD),
        vec!["kbd.self_check".to_string(), "kbd.probe".to_string()],
        "the pre-fix keyboard source is the regression this guard exists for"
    );

    const WINDOWED: &str = r#"
        crate::kprintln!("[TEST:BEGIN] kbd.self_check");
        crate::kprintln!("[TEST:PASS] kbd.self_check");
        crate::kprintln!("[TEST:BEGIN] kbd.probe");
        crate::kprintln!("[TEST:PASS] kbd.probe mode_in={:#04x} mode_out={:#04x}", a, b);
"#;
    assert!(
        orphan_verdict_names(WINDOWED).is_empty(),
        "a paired window is not an orphan"
    );

    // A `SKIP` is a verdict too: it claims a case ran and chose not to.
    const UNWINDOWED_SKIP: &str =
        "crate::kprintln!(\"[TEST:BEGIN] a\");\ncrate::kprintln!(\"[TEST:SKIP] b reason=\\\"x\\\"\");\n";
    assert_eq!(
        orphan_verdict_names(UNWINDOWED_SKIP),
        vec!["b".to_string()],
        "a skip for a name that never opened a window is the same defect"
    );

    // Runtime-named windows are the stated exemption, not an accident.
    const DYNAMIC: &str = r#"
        crate::kprintln!("[TEST:BEGIN] {}", name);
        crate::kprintln!("[TEST:PASS] {}", name);
"#;
    assert!(
        orphan_verdict_names(DYNAMIC).is_empty(),
        "the scanner cannot pair a computed name statically, so it must not accuse it"
    );

    // And the file that shipped the defect is clean at the bytes on disk.
    assert!(
        orphan_verdict_names(include_str!("../../kernel/src/input/mod.rs")).is_empty(),
        "input/mod.rs must now open a window for every kbd verdict it prints"
    );
}

/// The module roots that `kernel/src/main.rs` runs before it calls
/// `shell::selftest`.
///
/// `boot_tail` is read as the authority on ordering: what appears above the
/// `shell::selftest();` statement runs outside the battery's own tally, so its
/// verdicts are the ones the battery has to seed for. Each call site in that
/// slice contributes the first segment of its path -- `arch::x86_64::smp::init`
/// yields `arch`, the directory that actually holds the `smp` and `apic`
/// windows -- and a segment with no matching file or directory under
/// `kernel/src` (`crate`, `core`) is not a module of this tree and is dropped.
/// Comments are dropped wholesale, so a path quoted in prose cannot add a root.
#[cfg(unix)]
fn pre_selftest_module_roots(kernel_src: &std::path::Path) -> Result<Vec<String>, String> {
    let main = kernel_src.join("main.rs");
    let source = std::fs::read_to_string(&main).map_err(|e| format!("{}: {e}", main.display()))?;
    pre_selftest_roots_in(&source, kernel_src)
}

#[cfg(unix)]
fn pre_selftest_roots_in(
    source: &str,
    kernel_src: &std::path::Path,
) -> Result<Vec<String>, String> {
    let body_at = source
        .find("fn boot_tail")
        .ok_or_else(|| "no `fn boot_tail` in main.rs".to_string())?;
    let stop_at = source[body_at..]
        .find("shell::selftest();")
        .ok_or_else(|| "`shell::selftest();` does not appear after `fn boot_tail`".to_string())?;
    let mut lines: Vec<String> = Vec::new();
    for raw in source[body_at..body_at + stop_at].lines() {
        let line = raw.trim_start();
        if line.starts_with("//") {
            continue;
        }
        lines.push(line.to_string());
    }
    let mut roots: Vec<String> = Vec::new();
    for line in &lines {
        for run in call_paths(line) {
            let Some(colon) = run.find("::") else {
                continue;
            };
            let root: String = run[..colon]
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            if root.is_empty() || root.chars().next().unwrap_or(' ').is_ascii_digit() {
                continue;
            }
            if root == "shell" || roots.contains(&root) {
                continue;
            }
            if kernel_src.join(format!("{root}.rs")).exists()
                || kernel_src.join(root.as_str()).is_dir()
            {
                roots.push(root);
            }
        }
    }
    roots.sort();
    if roots.is_empty() {
        return Err("no pre-suite call sites resolved to a module of this tree".to_string());
    }
    Ok(roots)
}

/// Every `path::to::fun` run directly followed by `(` in one line.
fn call_paths(line: &str) -> Vec<String> {
    let chars: Vec<char> = line.chars().collect();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] != '(' {
            i += 1;
            continue;
        }
        let mut end = i;
        while end > 0 && chars[end - 1].is_whitespace() {
            end -= 1;
        }
        let mut start = end;
        while start > 0
            && (chars[start - 1].is_alphanumeric() || matches!(chars[start - 1], '_' | ':'))
        {
            start -= 1;
        }
        let run: String = chars[start..end].iter().collect();
        if run.contains("::") {
            out.push(run);
        }
        i += 1;
    }
    out
}

/// The number the battery seeds `passed` with. Parsed, never retyped, so the
/// guard below compares two readings of the tree rather than two assertions.
fn battery_pass_seed(shell_source: &str) -> Result<usize, String> {
    const MARK: &str = "let mut passed: u32 = ";
    let mut seeds = Vec::new();
    for line in shell_source.lines() {
        if let Some(at) = line.find(MARK) {
            let digits: String = line[at + MARK.len()..]
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            let value: usize = digits
                .parse()
                .map_err(|_| format!("seed is not a number: {digits:?}"))?;
            seeds.push(value);
        }
    }
    match seeds.len() {
        1 => Ok(seeds[0]),
        0 => Err("`let mut passed: u32 = N` not found in shell.rs".to_string()),
        n => Err(format!(
            "{n} candidate tally seeds in shell.rs; the battery has one"
        )),
    }
}

/// The literal `[TEST:BEGIN]` names printed by the modules that run before the
/// battery, as reported by those modules' own sources.
#[cfg(unix)]
fn pre_suite_window_names(
    kernel_src: &std::path::Path,
    roots: &[String],
) -> Result<(Vec<String>, Vec<String>), String> {
    let mut names: Vec<String> = Vec::new();
    let mut blind: Vec<String> = Vec::new();
    for root in roots {
        let mut files = Vec::new();
        let as_file = kernel_src.join(format!("{root}.rs"));
        let as_dir = kernel_src.join(root.as_str());
        if as_file.exists() {
            files.push(as_file);
        }
        if as_dir.is_dir() {
            files.extend(rust_sources(&as_dir));
        }
        for file in files {
            let source =
                std::fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))?;
            let (begins, dynamic) = begin_sites(&source);
            if dynamic {
                blind.push(file.display().to_string());
            }
            for name in begins {
                if !names.contains(&name) {
                    names.push(name);
                }
            }
        }
    }
    names.sort();
    Ok((names, blind))
}

/// The battery's tally seed has to equal the number of windows the boot path
/// opens before the battery starts.
///
/// This is the static half of a defect that cost a guest boot: `smp` and `apic`
/// were accounted for by hand and the two `kbd` markers were not, so a `fatfs_rw`
/// run with no failing case folded red on `reported/observed totals mismatch`,
/// and `two-boot` refused to hand its writer image to a verifier at all. The
/// seed is now derived from the tree: the guard reads `boot_tail`'s pre-battery
/// call list, counts the literal windows in those modules, and compares against
/// the parsed seed.
///
/// Stated scope: this prices the *literal*-name class, and it refuses outright
/// if a pre-suite module opens a window with a computed name, because then the
/// static count could not be trusted. A module that runs before the battery but
/// is reached through a call path `boot_tail` does not name is out of reach of
/// this scan; the runner's runtime fold stays the backstop for that.
#[cfg(unix)]
#[test]
fn the_battery_seed_matches_the_windows_opened_before_it() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../kernel/src");
    let roots = pre_selftest_module_roots(&root).expect("boot_tail's pre-battery calls resolve");
    let (names, blind) =
        pre_suite_window_names(&root, &roots).expect("pre-suite sources are readable");
    assert!(
        blind.is_empty(),
        "a module the boot path runs before the battery opens a window with a computed \
         name, so the static count cannot price it: {}",
        blind.join(", ")
    );
    assert!(
        !names.is_empty(),
        "no literal [TEST:BEGIN] window was found in {:?} -- the boot path is expected to \
         name at least `smp` there, so an empty scan must not read as a matched seed",
        roots
    );
    let shell =
        std::fs::read_to_string(root.join("shell.rs")).expect("kernel/src/shell.rs is readable");
    let seed = battery_pass_seed(&shell).expect("the battery has one parseable tally seed");
    assert_eq!(
        names.len(),
        seed,
        "`shell::selftest` seeds its passed-tally at {seed}, but the boot path opens {} \
         window(s) before it runs: {:?}. Every one of those verdicts is observed by the \
         runner, so the reported suite total only folds even if the seed counts them.",
        names.len(),
        names
    );
}

/// The seed comparison has to be able to disagree, or the guard above only
/// ever reports that the tree matches itself.
#[test]
fn the_seed_guard_reads_a_pre_battery_marker_that_the_seed_missed() {
    // Shape taken from the defect: `kbd` joined the boot path with two windows
    // while the seed still priced only `smp` and `apic`.
    let main_src: &str = r#"
fn boot_tail(db: &crate::memory::MemoryDb) -> Status {
    arch::x86_64::smp::init(db);
    // graphics::render_diagnostic_pattern() is prose, not a root.
    input::guest_checks();
    shell::selftest();
    shell::run(db)
}
"#;
    let tmp = std::env::temp_dir().join(format!(
        "aios-seed-guard-{}-{}",
        std::process::id(),
        "pre-suite"
    ));
    let src = tmp.join("kernel/src");
    std::fs::create_dir_all(src.join("arch/x86_64")).expect("fixture tree");
    std::fs::create_dir_all(src.join("input")).expect("fixture tree");
    std::fs::write(src.join("main.rs"), main_src).expect("fixture main");
    std::fs::write(
        src.join("arch/x86_64/smp.rs"),
        "crate::kprintln!(\"[TEST:BEGIN] smp\");\ncrate::kprintln!(\"[TEST:PASS] smp cpus=2\");\n",
    )
    .expect("fixture smp");
    std::fs::write(
        src.join("input/mod.rs"),
        "crate::kprintln!(\"[TEST:BEGIN] kbd.self_check\");\ncrate::kprintln!(\"[TEST:BEGIN] kbd.probe\");\n",
    )
    .expect("fixture input");

    let roots = pre_selftest_roots_in(main_src, &src).expect("fixture roots resolve");
    assert_eq!(roots, vec!["arch".to_string(), "input".to_string()]);
    let (names, blind) = pre_suite_window_names(&src, &roots).expect("fixture sources read");
    assert_eq!(
        names,
        vec![
            "kbd.probe".to_string(),
            "kbd.self_check".to_string(),
            "smp".to_string()
        ],
        "the fixture opens exactly these three windows before the battery, in sorted order"
    );
    assert!(blind.is_empty());
    // The pre-fix seed priced two, which is precisely the mismatch that folded
    // the run red.
    let seed_two: &str = "pub fn selftest() {\n    let mut passed: u32 = 2;\n}\n";
    assert_eq!(battery_pass_seed(seed_two), Ok(2));
    assert_ne!(
        names.len(),
        battery_pass_seed(seed_two).unwrap(),
        "a seed that misses a pre-battery window has to be reported as a mismatch"
    );
    let seed_three = "pub fn selftest() {\n    let mut passed: u32 = 3;\n}\n";
    assert_eq!(
        names.len(),
        battery_pass_seed(seed_three).unwrap(),
        "and the same comparison has to clear once the seed counts the window"
    );
    // Two candidate seeds is a broken parse, not a verdict.
    assert!(battery_pass_seed("let mut passed: u32 = 2;\nlet mut passed: u32 = 4;\n").is_err());
    assert!(battery_pass_seed("nothing here").is_err());
    // A computed window in the pre-battery class is a refusal, not a silence.
    std::fs::write(
        src.join("input/mod.rs"),
        "crate::kprintln!(\"[TEST:BEGIN] {}\", name);\n",
    )
    .expect("fixture input rewritten");
    let (_, blind) = pre_suite_window_names(&src, &roots).expect("fixture sources still read");
    assert_eq!(
        blind.len(),
        1,
        "a dynamic window in a pre-suite module must surface as a blind spot"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn bus_sys_clock_ns_uses_userlib_clock_ns_and_kernel_u128_monotonic_floor() {
    let bus_sys_raw = include_str!("../../sdk/bus/src/sys.rs");
    let bus_clock_raw = fn_body(bus_sys_raw, "clock_ns");
    let bus_clock = without_rust_comments(bus_clock_raw);
    assert!(
        bus_clock.contains("userlib::clock_ns()"),
        "sdk/bus/src/sys.rs::clock_ns() must delegate to userlib::clock_ns(): {bus_clock}"
    );
    assert!(
        !bus_clock.contains("clock_ms") && !bus_clock.contains("1_000_000"),
        "sdk/bus/src/sys.rs::clock_ns() must not multiply clock_ms(): {bus_clock}"
    );

    let userlib_raw = include_str!("../../user/userlib/src/lib.rs");
    let userlib = without_rust_comments(userlib_raw);
    assert!(
        userlib.contains("pub const SYS_CLOCK_NS: u64 = 38;"),
        "userlib must define SYS_CLOCK_NS = 38"
    );
    let user_clock_raw = fn_body(userlib_raw, "clock_ns");
    let user_clock = without_rust_comments(user_clock_raw);
    assert!(
        user_clock.contains("syscall(SYS_CLOCK_NS, 0, 0, 0)"),
        "userlib::clock_ns() must invoke SYS_CLOCK_NS: {user_clock}"
    );

    let syscall_raw = include_str!("../../kernel/src/syscall.rs");
    let syscall = without_rust_comments(syscall_raw);
    assert!(
        syscall.contains("pub const SYS_CLOCK_NS: u64 = 38;"),
        "kernel/src/syscall.rs must define SYS_CLOCK_NS = 38"
    );
    assert!(
        syscall.contains("pub const SYS_CLOCK_MS: u64 = 17;"),
        "SYS_CLOCK_MS = 17 must remain intact for backwards compatibility"
    );
    assert!(
        syscall.contains("SYS_CLOCK_NS => clock_ns_now(),"),
        "syscall dispatch must route SYS_CLOCK_NS to clock_ns_now()"
    );
    // Pin the whole *live* formula, not just a multiply and a `fetch_max`: the
    // divisor and the zero-frequency branch used to be unchecked, so changing
    // either left this guard green while the separate host-test copy below still
    // passed. `assert_ordered` pins both their presence and their order.
    let kernel_clock_raw = fn_body(syscall_raw, "clock_ns_now");
    let kernel_clock = without_rust_comments(kernel_clock_raw);
    assert_ordered(
        &kernel_clock,
        &[
            "if hz == 0",
            "as u128 * 1_000_000_000u128",
            "/ (hz.max(1) as u128)",
            "CLOCK_NS_FLOOR",
            "fetch_max(raw, core::sync::atomic::Ordering::Relaxed)",
            ".max(raw)",
        ],
    );
    let zero_branch = kernel_clock
        .split("if hz == 0 {")
        .nth(1)
        .and_then(|s| s.split("} else {").next())
        .expect("clock_ns_now must keep its `if hz == 0` branch")
        .trim();
    assert_eq!(
        zero_branch, "0",
        "an uncalibrated TSC must return 0 in the live clock, not only in the host-test copy"
    );
    assert!(
        syscall.contains("static CLOCK_NS_FLOOR: core::sync::atomic::AtomicU64"),
        "the monotonic floor must be an AtomicU64 in the live kernel clock path"
    );
}

#[test]
fn tsc_to_ns_u128_scaling_and_monotonic_floor_resist_overflow_and_skew() {
    use std::sync::atomic::{AtomicU64, Ordering};

    fn tsc_to_ns(tsc: u64, tsc_hz: u64) -> u64 {
        if tsc_hz == 0 {
            0
        } else {
            ((tsc as u128 * 1_000_000_000u128) / (tsc_hz.max(1) as u128)) as u64
        }
    }

    // The kernel-side twin of this helper, `syscall::tsc_to_ns`, was deleted as
    // dead by the W-d warning batch (the clock path inlines the same formula in
    // `clock_ns_now`, whose own guard above pins the u128 scaling), so there is
    // no kernel body left to compare against. The local copy below still proves
    // the formula itself: overflow-free u128 scaling and the monotonic floor.

    // Uncalibrated TSC must return 0 rather than dividing by zero or poisoning the floor.
    assert_eq!(tsc_to_ns(0, 0), 0);
    assert_eq!(tsc_to_ns(123_456_789, 0), 0);

    // 64-bit `tsc * 1_000_000_000` overflows at tsc > 18_446_744_073 (~5.1 s at 3.6 GHz).
    // Prove the u128 path converts multi-GHz multi-day and multi-year TSC counts with zero overflow.
    for &ghz_hz in &[2_400_000_000u64, 3_600_000_000u64, 5_000_000_000u64] {
        for &days in &[1u64, 7, 30, 100, 365] {
            let secs = days * 86_400;
            let tsc = ghz_hz * secs;
            assert!(
                tsc.checked_mul(1_000_000_000).is_none(),
                "test case must exceed u64 multiplication range"
            );
            let expected_ns = secs * 1_000_000_000;
            assert_eq!(tsc_to_ns(tsc, ghz_hz), expected_ns);
        }
    }

    // Sub-millisecond and sub-microsecond resolution at 2.5 GHz (1 cycle = 0.4 ns, 2500 cycles = 1 us).
    let hz = 2_500_000_000u64;
    let base_tsc = hz * 86_400 * 14; // 14 days uptime
    let t0 = tsc_to_ns(base_tsc, hz);
    let t1 = tsc_to_ns(base_tsc + 2_500, hz); // +1 us
    let delta_ns = t1 - t0;
    assert_eq!(delta_ns, 1_000);
    assert!(delta_ns > 0 && delta_ns < 1_000_000);

    // Monotonic fetch_max floor clamps cross-CPU negative TSC skew.
    let floor = AtomicU64::new(0);
    let sample = |raw: u64| floor.fetch_max(raw, Ordering::Relaxed).max(raw);
    let raw_skewed = [
        100_000u64, 100_500, 100_480, 100_499, 100_500, 101_200, 101_150,
    ];
    let mut prev = 0u64;
    for &raw in &raw_skewed {
        let clamped = sample(raw);
        assert!(
            clamped >= prev,
            "monotonic floor stepped backwards: {clamped} < {prev}"
        );
        assert!(
            clamped >= raw,
            "monotonic floor returned less than raw reading"
        );
        prev = clamped;
    }
    assert_eq!(prev, 101_200);
}

#[test]
fn m1_rt_ctrl_is_no_std_zero_alloc_zero_ipc_with_cbf_and_telemetry() {
    let rt_ctrl_raw = include_str!("../../user/m1_rt_ctrl/src/main.rs");
    assert!(
        rt_ctrl_raw.contains("#![no_std]") && rt_ctrl_raw.contains("#![no_main]"),
        "user/m1_rt_ctrl must be a freestanding #![no_std] #![no_main] binary"
    );
    let rt_ctrl = without_rust_comments(rt_ctrl_raw);
    assert!(
        !rt_ctrl.contains("extern crate alloc"),
        "user/m1_rt_ctrl must not link alloc or allocate on the heap"
    );
    let rt_loop_raw = fn_body(rt_ctrl_raw, "run_rt_loop<F>");
    let rt_loop = without_rust_comments(rt_loop_raw);
    for forbidden in [
        "ipc_send",
        "ipc_recv",
        "ipc_call",
        "ipc_reply",
        "shm_create",
        "shm_map",
        "shm_unmap",
        "Vec::",
        "Box::",
        "String::",
    ] {
        assert!(
            !rt_loop.contains(forbidden),
            "run_rt_loop must execute with zero heap and zero IPC/mapping calls, found {forbidden}"
        );
    }
    assert!(
        rt_loop.contains("apply_cbf_supervisor(")
            && rt_loop.contains("Sample::Stale")
            && rt_loop.contains("clock_ns()")
            && rt_loop.contains("publish_telemetry("),
        "run_rt_loop must enforce the 1D CBF supervisor, Sample::Stale safe-hold, clock_ns() jitter measurement, and Kind 2 telemetry ring publishing"
    );

    let bus_test_raw = include_str!("../../kernel/src/bus_test.rs");
    let bus_test = without_rust_comments(bus_test_raw);
    assert!(
        bus_test.contains("fn spawn_m1_rt_ctrl(")
            && bus_test.contains("run(test_m1_rt_ctrl_standalone());")
            && bus_test.contains("run(test_m1_rt_ctrl_coexist_with_ai_worker());"),
        "kernel/src/bus_test.rs must define spawn_m1_rt_ctrl and run the m1_rt_ctrl standalone + coexist guest checks"
    );
}

#[test]
fn m2_2_fpu_context_isolation_and_parity_guards() {
    let proc_raw = include_str!("../../kernel/src/proc.rs");
    // `M2-1` SHOULD 4: `fpu::save` requires IF=0, but `save_syscall_frame` runs
    // after the syscall entry `sti`. Both save sites must go through the helper
    // that masks interrupts and restores the caller's flag, not call `save`
    // bare.
    for fn_name in ["irq_preempt", "save_syscall_frame"] {
        let body_raw = fn_body(proc_raw, fn_name);
    let body = without_rust_comments(body_raw);
        assert!(
            body.contains("save_fpu_masked(&mut t.fpu)"),
            "{fn_name} must save Ring-3 FPU/SIMD state into t.fpu through the IRQ-masked helper"
        );
    }
    let masked_raw = fn_body(proc_raw, "save_fpu_masked");
    let masked = without_rust_comments(masked_raw);
    assert!(
        masked.contains("flags_and_cli()")
            && masked.contains("fpu::save(area)")
            && masked.contains("restore_flags(flags)"),
        "save_fpu_masked must mask interrupts around fpu::save and restore the caller's IF"
    );

    let fpu_raw = include_str!("../../kernel/src/arch/x86_64/fpu.rs");
    let fpu = without_rust_comments(fpu_raw);
    let cfg_start = fpu_raw.find("#[cfg(any(").expect("scalar cfg guard");
    let cfg_len = fpu_raw[cfg_start..].find("))]").expect("scalar cfg close") + 3;
    let scalar_cfg = &fpu_raw[cfg_start..cfg_start + cfg_len];
    for feature in [
        "target_feature = \"sse\"",
        "target_feature = \"sse2\"",
        "target_feature = \"avx\"",
        "target_feature = \"avx2\"",
    ] {
        assert!(
            scalar_cfg.contains(feature),
            "active scalar cfg guard lost {feature}"
        );
    }
    assert!(
        fpu_raw[cfg_start + cfg_len..].contains("compile_error!(")
            && fpu_raw.contains("aios-kernel must remain scalar"),
        "scalar cfg guard must produce a compile error"
    );
    let bsp_raw = fn_body(fpu_raw, "init_bsp");
    let bsp = without_rust_comments(bsp_raw);
    let layout_downgrade = bsp.find("apply_xsave_layout_policy(");
    let fallback_xcr0 = bsp.find("write_xcr0(XCR0_X87)");
    let final_cr4 = bsp.find("write_cr4(final_cr4)");
    assert!(
        fallback_xcr0.is_some() && final_cr4.is_some() && fallback_xcr0 < final_cr4,
        "FXSAVE fallback must normalize XCR0 before clearing OSXSAVE"
    );
    assert!(
        !bsp.contains(".expect(")
            && !bsp.contains("assert!(")
            && bsp.contains("has_baseline_sse2(l1.edx)")
            && bsp.contains("crate::halt_post_exit(")
            && bsp.contains("xsave_layout_ok(policy.xcr0_mask, d2)")
            && bsp.contains("downgrading to FXSAVE")
            && layout_downgrade.is_some()
            && layout_downgrade < fallback_xcr0,
        "init_bsp must refuse missing SSE2 via halt_post_exit and downgrade invalid XSAVE layout to FXSAVE before CR4/XCR0 reconciliation"
    );
    let probe_raw = fn_body(fpu_raw, "probe_mismatch");
    let probe = without_rust_comments(probe_raw);
    for comparison in [
        "bsp.max_leaf != ap.max_leaf",
        "bsp.cpuid1_ecx != ap.cpuid1_ecx",
        "bsp.cpuid7_ebx != ap.cpuid7_ebx",
        "bsp.xsave_supported != ap.xsave_supported",
        "!bsp.layout_ok || !ap.layout_ok",
        "bsp.avx_offset != ap.avx_offset",
        "bsp.xsave_footprint != ap.xsave_footprint",
        "bsp.mxcsr_mask != ap.mxcsr_mask",
    ] {
        assert!(
            probe.contains(comparison),
            "production AP probe lost comparison: {comparison}"
        );
    }
    let footprint_body_raw = fn_body(fpu_raw, "xsave_footprint");
    let footprint_body = without_rust_comments(footprint_body_raw);
    let layout_body_raw = fn_body(fpu_raw, "xsave_layout_ok");
    let layout_body = without_rust_comments(layout_body_raw);
    assert!(
        footprint_body.contains("let mut end = 576u32")
            && footprint_body.contains("avx.ebx.saturating_add(avx.eax)")
            && layout_body.contains("avx.ebx < 576")
            && layout_body.contains("SAVE_AREA_BYTES as u32")
            && !fpu.contains("cpuid(0x0000_000D, 1)"),
        "production XSAVE footprint/layout validation must remain fail-closed"
    );
    let init_ap_raw = fn_body(fpu_raw, "init_ap");
    let init_ap = without_rust_comments(init_ap_raw);
    assert!(
        init_ap.contains("probe_mismatch(&bsp, &ap)")
            && init_ap.contains("keeping AP offline")
            && init_ap.find("probe_mismatch(&bsp, &ap)")
                < init_ap.find("write_cr4(apply_cr4_policy(read_cr4(), policy.cr4_bits))"),
        "AP CPUID/XSAVE/MXCSR compatibility must be checked before OSXSAVE is enabled"
    );
    let active_size = init_ap
        .find("active XSAVE size")
        .expect("active size check");
    let record_slot = init_ap.find("record_cpu_slot(cpu)").expect("record slot");
    assert!(
        active_size < record_slot,
        "AP active XSAVE size must be confirmed before the CPU is recorded online"
    );
    assert!(
        init_ap.contains("finish_ap_probe(cpu, false)")
            && init_ap.contains("finish_ap_probe(cpu, true)")
            && fpu.contains("pub fn ap_probe_state(cpu: usize) -> ApProbeState")
            && fpu.contains("pub fn cancel_ap_probe(cpu: usize) -> ApProbeState")
            && fpu.contains("compare_exchange("),
        "every AP probe path must publish through the terminal CAS state machine"
    );
    let run_thread_raw = fn_body(proc_raw, "run_thread");
    let run_thread = without_rust_comments(run_thread_raw);
    assert!(
        run_thread.contains("arch::x86_64::resume_user(&mut sched().ctx, cr3, &saved, fpu_state)"),
        "run_thread must pass thread FpuSaveArea into resume_user"
    );
    let reap_body_raw = fn_body(proc_raw, "reap");
    let reap_body = without_rust_comments(reap_body_raw);
    assert!(
        reap_body.contains("t.fpu.sanitize_zero()"),
        "proc::reap must wipe FpuSaveArea on thread slot reclaim"
    );

    let arch_x86_raw = include_str!("../../kernel/src/arch/x86_64/mod.rs");
    let arch_x86 = without_rust_comments(arch_x86_raw);
    assert!(
        arch_x86.contains("fpu::restore_clean()"),
        "jump_user must restore clean FPU/SIMD state before first Ring-3 entry"
    );
    assert!(
        arch_x86.contains("fpu::restore(fpu_state)"),
        "resume_user must restore FpuSaveArea before resuming Ring-3"
    );

    let smp_raw = include_str!("../../kernel/src/arch/x86_64/smp.rs");
    let smp = without_rust_comments(smp_raw);
    assert!(
        smp.contains("if !super::fpu::init_ap(cpu)")
            && smp.contains("asm!(\"cli; hlt\"")
            && smp.contains("fpu::record_cpu_slot(0)")
            && smp.contains("fpu::bsp_ap_parity_ok(total)"),
        "smp.rs must park incompatible APs and enforce BSP/AP FPU parity"
    );
    assert!(
        smp.contains("let ap_cr4 = (cr4 | CR4_PAE) & !crate::fpu_model::CR4_OSXSAVE")
            && smp.contains("ap_trampoline::set_control_state(cr0, ap_cr4,"),
        "AP trampoline must not publish OSXSAVE before fpu::init_ap validates the CPU"
    );
    let probe_wait = smp
        .find("super::fpu::ap_probe_state(cpu) != super::fpu::ApProbeState::Pending")
        .expect("AP probe wait");
    let probe_tail = &smp[probe_wait..];
    let probe_stop = probe_tail
        .find("stop_ap_bringup(cpu, total)")
        .expect("probe failure stop");
    let probe_break = probe_tail[probe_stop..]
        .find("break;")
        .expect("probe failure break");
    let probe_increment = probe_tail[probe_stop + probe_break..]
        .find("online_target += 1")
        .expect("viable prefix increment");
    assert!(
        probe_wait < probe_wait + probe_stop
            && probe_stop < probe_stop + probe_break
            && probe_break < probe_break + probe_increment,
        "BSP must wait, stop, break, and only then increment the viable prefix"
    );
    let stop_body_raw = fn_body(smp_raw, "stop_ap_bringup");
    let stop_body = without_rust_comments(stop_body_raw);
    assert!(
        stop_body.contains("for cpu in first..total"),
        "first failure must mark every higher AP offline"
    );
    assert!(
        smp.contains("super::fpu::cancel_ap_probe(cpu)")
            && smp.contains("online_barrier(online_target)")
            && smp.contains("report_per_cpu(online_target)")
            && smp.matches("park_snapshot(online_target)").count() == 2,
        "timeout cancellation and all prefix consumers must use the viable online set"
    );

    let k_sys_raw = include_str!("../../kernel/src/syscall.rs");
    let k_sys = without_rust_comments(k_sys_raw);
    let u_lib_raw = include_str!("../../user/userlib/src/lib.rs");
    let u_lib = without_rust_comments(u_lib_raw);
    assert!(
        k_sys.contains("pub const SYS_CPU_FEATURES: u64 = 39;")
            && u_lib.contains("pub const SYS_CPU_FEATURES: u64 = 39;")
            && u_lib.contains("pub fn cpu_features() -> u64"),
        "SYS_CPU_FEATURES = 39 must match between kernel/syscall.rs and user/userlib"
    );

    let shell_raw = include_str!("../../kernel/src/shell.rs");
    let shell = without_rust_comments(shell_raw);
    assert!(
        shell.contains("crate::fpu_test::run_all()"),
        "shell::selftest must invoke crate::fpu_test::run_all()"
    );
}

#[test]
fn m2_2_fpu_ap_probe_mismatch_model() {
    #[derive(Clone, Copy)]
    struct Probe {
        max_leaf: u32,
        cpuid1_ecx: u32,
        cpuid1_edx: u32,
        cpuid7_ebx: u32,
        xsave_supported: u32,
        avx_size: u32,
        avx_offset: u32,
        xsave_footprint: u32,
        layout_ok: bool,
        mxcsr_mask: u32,
    }

    // Mirrors the production geometry helpers; the source guard above pins
    // their comparisons and ordering.
    fn footprint(avx_size: u32, avx_offset: u32) -> u32 {
        576u32.max(avx_offset.saturating_add(avx_size))
    }
    fn layout_ok(avx_size: u32, avx_offset: u32) -> bool {
        avx_size == 0 || (avx_offset >= 576 && avx_offset.saturating_add(avx_size) <= 1024)
    }

    // Mirrors fpu::probe_mismatch; the source guard above pins the production
    // function to these same exact comparisons.
    fn mismatch(bsp: &Probe, ap: &Probe) -> Option<&'static str> {
        if bsp.max_leaf != ap.max_leaf {
            return Some("CPUID max leaf");
        }
        if bsp.cpuid1_ecx != ap.cpuid1_ecx || bsp.cpuid1_edx != ap.cpuid1_edx {
            return Some("CPUID feature bits");
        }
        if bsp.cpuid7_ebx != ap.cpuid7_ebx {
            return Some("CPUID AVX2 feature");
        }
        if bsp.xsave_supported != ap.xsave_supported {
            return Some("XSAVE XCR0 support");
        }
        if !bsp.layout_ok || !ap.layout_ok {
            return Some("XSAVE component layout");
        }
        if bsp.avx_size != ap.avx_size || bsp.avx_offset != ap.avx_offset {
            return Some("XSAVE component layout");
        }
        if bsp.xsave_footprint != ap.xsave_footprint || bsp.xsave_footprint > 1024 {
            return Some("XSAVE footprint");
        }
        if bsp.mxcsr_mask != ap.mxcsr_mask {
            return Some("MXCSR mask");
        }
        None
    }

    let bsp = Probe {
        max_leaf: 0x16,
        cpuid1_ecx: (1 << 9) | (1 << 19) | (1 << 26) | (1 << 28) | (1 << 29),
        cpuid1_edx: (1 << 24) | (1 << 25) | (1 << 26),
        cpuid7_ebx: 1 << 5,
        xsave_supported: 0x7,
        avx_size: 256,
        avx_offset: 576,
        xsave_footprint: footprint(256, 576),
        layout_ok: layout_ok(256, 576),
        mxcsr_mask: 0xffff,
    };
    assert_eq!(footprint(256, 576), 832);
    assert!(layout_ok(256, 576));
    assert!(!layout_ok(256, 512));
    assert_eq!(mismatch(&bsp, &bsp), None);

    let mut ap = bsp;
    ap.cpuid1_ecx &= !(1 << 19);
    assert_eq!(mismatch(&bsp, &ap), Some("CPUID feature bits"));
    ap = bsp;
    ap.xsave_supported = 0x3;
    assert_eq!(mismatch(&bsp, &ap), Some("XSAVE XCR0 support"));
    ap = bsp;
    ap.avx_offset += 64;
    assert_eq!(mismatch(&bsp, &ap), Some("XSAVE component layout"));
    ap = bsp;
    ap.avx_offset = 512;
    ap.xsave_footprint = footprint(ap.avx_size, ap.avx_offset);
    ap.layout_ok = layout_ok(ap.avx_size, ap.avx_offset);
    assert_eq!(mismatch(&bsp, &ap), Some("XSAVE component layout"));
    ap = bsp;
    ap.xsave_footprint += 64;
    assert_eq!(mismatch(&bsp, &ap), Some("XSAVE footprint"));
    ap = bsp;
    ap.mxcsr_mask = 0xffbf;
    assert_eq!(mismatch(&bsp, &ap), Some("MXCSR mask"));
}

#[test]
fn m2_2_ap_dense_prefix_model() {
    // Mirrors the BSP bring-up rule: CPU0 is always viable; each later AP is
    // counted only while every probe before it succeeded.
    fn online_prefix(results: &[bool]) -> usize {
        1 + results.iter().take_while(|&&ok| ok).count()
    }

    // Highest AP mismatches: CPUs 0 and 1 remain a dense online prefix.
    assert_eq!(online_prefix(&[true, false]), 2);
    // CPU1 mismatches: BSP-only, and CPU2 must never be launched.
    assert_eq!(online_prefix(&[false, true]), 1);
    // No mismatch: every configured CPU remains online.
    assert_eq!(online_prefix(&[true, true, true]), 4);
}

#[test]
fn m2_2_ap_probe_cancellation_model() {
    const PENDING: u8 = 0;
    const COMPATIBLE: u8 = 1;
    const INCOMPATIBLE: u8 = 2;
    const CANCELLED: u8 = 3;

    fn finish(state: u8, compatible: bool) -> u8 {
        if state != PENDING {
            state
        } else if compatible {
            COMPATIBLE
        } else {
            INCOMPATIBLE
        }
    }
    fn cancel(state: u8) -> u8 {
        if state == PENDING {
            CANCELLED
        } else {
            state
        }
    }

    // A delayed AP cannot publish success after the BSP cancels its timeout.
    let cancelled = cancel(PENDING);
    assert_eq!(finish(cancelled, true), CANCELLED);
    assert_eq!(finish(cancelled, false), CANCELLED);
    // If publication won the race before cancellation, the BSP accepts the
    // terminal winner rather than overwriting it.
    assert_eq!(cancel(COMPATIBLE), COMPATIBLE);
    assert_eq!(cancel(INCOMPATIBLE), INCOMPATIBLE);
}
#[test]
fn m2_3_file_streaming_abi_bounds_and_quota_hook_guards() {
    let k_sys = without_comments(include_str!("../../kernel/src/syscall.rs"));
    let u_lib = without_comments(include_str!("../../user/userlib/src/lib.rs"));
    for (name, number) in [("SYS_FILE_STAT", 40), ("SYS_FILE_SEEK", 41)] {
        let decl = format!("pub const {name}: u64 = {number};");
        assert!(
            k_sys.contains(&decl) && u_lib.contains(&decl),
            "{name} = {number} must match between kernel and userlib"
        );
    }
    assert!(
        k_sys.contains("crate::file_stream::capped_read_len(len)")
            && k_sys.contains("crate::file_stream::bounce_len(capped - total)")
            && k_sys.contains("[0u8; crate::file_stream::FILE_READ_BOUNCE]")
            && k_sys.contains("crate::mm::usercopy::validate_user_range("),
        "SYS_FILE_READ must cap at 64 KiB, use the bounded 4 KiB bounce loop, and authorize the destination before reading"
    );
    assert!(
        k_sys.contains("proc::try_reserve_open_file(pid)")
            && k_sys.matches("proc::try_reserve_open_file(pid)").count() >= 2
            && k_sys.contains("proc::release_open_file(pid)"),
        "file open and create must reserve the M2-1 per-process quota before fileio and roll it back on failure"
    );

    let fileio = without_comments(include_str!("../../kernel/src/fileio.rs"));
    assert!(
        fileio.contains("pub fn stat(slot: u64) -> Result<Stat, VfsError>")
            && fileio.contains("pub fn seek(slot: u64, pos: SeekFrom) -> Result<u64, VfsError>"),
        "fileio must expose stat and checked seek for the streaming syscalls"
    );

    let proc = include_str!("../../kernel/src/proc.rs");
    let proc_code = without_comments(proc);
    assert!(
        proc_code.contains("pub fn try_reserve_open_file(pid: u16) -> Result<(), &'static str>")
            && proc_code.contains("pub fn release_open_file(pid: u16)")
            && !proc_code.contains("pub fn file_quota_allows"),
        "M2-1 must own a real per-process open-file reservation, not the M2-3 stub"
    );

    let schedtask = without_comments(include_str!("../../user/schedtask/src/main.rs"));
    assert!(
        schedtask.contains("\"file_stream\" => run_file_stream(argv)")
            && schedtask.contains("file_stat(handle)")
            && schedtask.contains("file_seek(handle")
            && schedtask.contains("SYS_FILE_READ"),
        "schedtask must exercise stat, seek, >4 KiB chunk reads, checksum, and bad-buffer refusal"
    );
    let ipctest = without_comments(include_str!("../../kernel/src/ipctest.rs"));
    assert!(
        ipctest.contains("file.stream_large") && ipctest.contains("fn test_file_stream_large()"),
        "the guest battery must run the large streaming checksum case"
    );
}

#[test]
fn boot_r1_acpi_reclaim_never_enters_the_frame_pool() {
    // BOOT-R1: the kernel never calls ExitBootServices, and every ACPI parser
    // re-reads the table pages in place, so ACPI reclaim memory must be mapped
    // but never pool-eligible. `is_usable` still names reclaim (so
    // `usable_pages`, `top_address()` and the identity-extent filter keep
    // their values); the exclusion lives in the one region filter, pinned
    // here at text level (EBS C2 moved that filter into `build_regions`,
    // which `FrameAlloc::new` and the pre-exit `alloc_bitmap` both call).
    let k_mem = without_comments(include_str!("../../kernel/src/memory.rs"));
    let k_pmm = without_comments(include_str!("../../kernel/src/mm/pmm.rs"));
    assert!(
        k_mem.contains("pub fn is_acpi_reclaim(ty: MemoryType) -> bool"),
        "kernel/src/memory.rs must define is_acpi_reclaim"
    );
    assert!(
        k_mem.contains("matches!(ty, MemoryType::ACPI_RECLAIM)"),
        "is_acpi_reclaim must name MemoryType::ACPI_RECLAIM"
    );
    assert!(
        k_pmm.matches("!memory::is_acpi_reclaim(d.ty)").count() == 1,
        "the FrameAlloc::new filter is the one and only place reclaim is excluded from the pool"
    );
    assert_ordered(
        &k_pmm,
        &[
            "memory::is_usable(d.ty)",
            "!is_pool_owned(d.ty)",
            "!memory::is_acpi_reclaim(d.ty)",
        ],
    );
    assert!(
        k_pmm.contains("memory::is_usable(d.ty) || memory::is_firmware_data(d.ty)"),
        "capture_phys_ranges must keep mapping ACPI reclaim (usable || firmware_data, register 1.25)"
    );
}

#[test]
fn m2_7_end_to_end_gate_guards() {
    let m2 = without_comments(include_str!("../../kernel/src/m2_test.rs"));
    for name in [
        "m2.shm_quota_and_handle_caps_enforced",
        "m2.file_quota_reservation_enforced",
        "m2.shm_grant_charge_follows_frames",
        "m2.sse_fpu_context_isolated",
        "m2.gguf_inference_under_rt_load",
        "m2.rogue_llm_write_contained",
    ] {
        assert!(
            m2.contains(name),
            "kernel/src/m2_test.rs must define the {name} gate case"
        );
    }
    assert!(
        m2.contains("/data/M2_MICRO.GGUF")
            && m2.contains("\"disk_run\"")
            && m2.contains("SchedClass::Rt")
            && m2.contains("SchedClass::BestEffort")
            && m2.contains("SchedClass::Normal"),
        "the M2 gate must load the disk GGUF as BestEffort beside an Rt controller and Normal services"
    );
    assert!(
        m2.contains("m2: tokens={tokens} tok_s_x100=")
            && m2.contains("quota_ok={quota_ok} fpu_ok={fpu_ok}"),
        "m2_test must emit the structured gate marker inside its own test window"
    );

    let kmain = without_comments(include_str!("../../kernel/src/main.rs"));
    assert!(
        kmain.contains("mod m2_test;"),
        "kernel must compile m2_test"
    );
    let shell = without_comments(include_str!("../../kernel/src/shell.rs"));
    assert!(
        shell.contains("crate::m2_test::run_all()"),
        "kernel selftest must run the M2 gate battery"
    );

    let protocol = without_comments(include_str!("protocol.rs"));
    assert!(
        protocol.contains("pub fn parse_m2_summary(")
            && protocol.contains("pub struct M2GateMetrics")
            && protocol.contains("M2_MIN_TOKENS")
            && protocol.contains("fn check_hw_thresholds("),
        "protocol must parse and gate the M2 marker"
    );
    let runner = without_comments(include_str!("runner.rs"));
    assert!(
        runner.contains("report.m2_gate_violations = parsed.m2_gate_violations;")
            && runner.contains("!self.m2_gate_violations.is_empty()")
            && runner.contains("is_m2_gate_test("),
        "the runner must fold, validate and window the M2 gate metrics"
    );
    let main = without_comments(include_str!("main.rs"));
    assert!(
        main.contains("\"m2-check\") => cmd_m2_check(")
            && main.contains("fn cmd_m2_check(")
            && main.contains("config.virtio_fatfs = true;"),
        "xtask must dispatch m2-check and attach the read-only GGUF fixture"
    );

    let fixture = without_comments(include_str!("fatfs_fixture.rs"));
    assert!(
        fixture.contains("/M2_MICRO.GGUF")
            && fixture.contains("aios_gguf::tiny_padded_gguf")
            && fixture.contains("pub const MICRO_GGUF_LEN"),
        "the read-only disk fixture must generate the micro-GGUF, not embed weights"
    );
    let worker = without_comments(include_str!("../../user/m2_llm_worker/src/main.rs"));
    assert!(
        worker.contains("const MODEL_FILE: &[u8] = b\"/data/M2_MICRO.GGUF\"")
            && worker.contains("fn load_disk_model(")
            && worker.contains("\"disk_run\" if argc >= 8"),
        "the worker must stream the generated GGUF from the read-only disk"
    );
}

#[test]
fn m3_7_gate_is_wired_end_to_end() {
    let protocol = without_comments(include_str!("protocol.rs"));
    assert!(
        protocol.contains("pub fn parse_m3_summary(")
            && protocol.contains("pub struct M3GateMetrics")
            && protocol.contains("pub const M3_REQUIRED_TESTS")
            && protocol.contains("fn check_hw_thresholds("),
        "protocol must parse and gate the M3 marker"
    );
    let runner = without_comments(include_str!("runner.rs"));
    assert!(
        runner.contains("report.m3_gate_violations = parsed.m3_gate_violations;")
            && runner.contains("!self.m3_gate_violations.is_empty()")
            && runner.contains("is_m3_gate_test(")
            && runner.contains("pub fn evaluate_m3_gate("),
        "the runner must fold, validate, window and evaluate the M3 gate metrics"
    );
    let main = without_comments(include_str!("main.rs"));
    assert!(
        main.contains("\"m3-check\") => cmd_m3_check(")
            && main.contains("fn cmd_m3_check(")
            && main.contains("config.virtio_fatfs = true;"),
        "xtask must dispatch m3-check and attach the read-only fixture disk"
    );
    let makefile = include_str!("../../Makefile");
    assert!(
        makefile.contains("m3-check:") && makefile.contains("m3-hw-check:"),
        "make must expose the CI and hardware M3 gates"
    );
}

/// The UEFI memory-map snapshot is about 20 KiB. It used to be a `boot_main`
/// local whose address crossed `tail_jump_to_stack` into the shell. That frame
/// is the firmware stack, abandoned for the rest of the run. A host test cannot
/// execute the capture or the trampoline, so this checks the source contract:
/// one kernel static, written before it is published, then shared read-only.
#[test]
fn memory_db_lives_in_a_kernel_static_not_on_the_boot_stack() {
    let memory_raw = include_str!("../../kernel/src/memory.rs");
    let memory = without_rust_comments(memory_raw);
    let main_raw = include_str!("../../kernel/src/main.rs");

    assert!(
        memory.contains("static MEMORY_DB: MemoryDbSlot"),
        "the snapshot must be a kernel static"
    );
    assert!(
        !memory.contains("static mut MEMORY_DB"),
        "do not publish the snapshot through static mut"
    );
    // `without_comments` truncates at `//`, so a doc comment is invisible
    // there. This sentence has to be checked on the raw file.
    assert!(
        !memory_raw.contains("The snapshot lives in a fixed static array"),
        "the capacity constant must not be described as the storage"
    );

    let install_raw = fn_body(memory_raw, "install");
    let install = without_rust_comments(install_raw);
    assert_ordered(
        &install,
        &[
            "(*MEMORY_DB.0.get()).write(db)",
            "MEMORY_DB_READY.store(true, Ordering::Release)",
        ],
    );
    let installed_body_raw = fn_body(memory_raw, "installed");
    let installed_body = without_rust_comments(installed_body_raw);
    assert_ordered(
        &installed_body,
        &["load(Ordering::Acquire)", "assume_init_ref"],
    );

    let boot_raw = fn_body(main_raw, "boot_main");
    let boot = without_rust_comments(boot_raw);
    assert_ordered(
        &boot,
        &[
            "uefi::boot::exit_boot_services(",
            "memory::MemoryDb::from_final_map(&final_map)",
            "memory::install(final_db)",
            "let db = memory::installed()",
            "relocate_bsp_stack(db)",
        ],
    );
    assert_eq!(boot.matches("memory::install(").count(), 1);
    assert!(!boot.contains("relocate_bsp_stack(&final_db)"));
    assert!(
        !boot.contains("relocate_bsp_stack(&captured)"),
        "the jump must not borrow the capture local"
    );
    assert!(
        !boot.contains("relocate_bsp_stack(&db)"),
        "the jump must receive the installed static, not a stack borrow"
    );

    let tail_raw = fn_body(main_raw, "boot_tail");
    let tail = without_rust_comments(tail_raw);
    assert!(
        tail.contains("let db = memory::installed()"),
        "boot_tail must read the installed static"
    );
    assert!(
        tail.contains("shell::run(db)"),
        "the shell still borrows that snapshot"
    );
    assert!(
        !tail.contains("unsafe"),
        "boot_tail must not dereference the trampoline argument"
    );
    let get_at = tail
        .find("let db = memory::installed()")
        .expect("installed read");
    let cast_at = tail
        .find("passed.cast::<memory::MemoryDb>()")
        .expect("address compare");
    assert!(
        get_at < cast_at,
        "resolve the static before comparing the trampoline argument"
    );
}

/// EBS commit 1, still before any handoff. The snapshot must not keep a
/// silent prefix, reservations outside the pool must not index the bitmap,
/// and the LoadedImage extent has to be captured before it is reserved.
///
/// The ordered `boot_main` list below was re-cited when C4 moved the single
/// `install` from the pre-exit snapshot to the copied final map; every other
/// assertion is the commit-1 contract unchanged.
#[test]
fn ebs_c1_pre_exit_capacity_and_reservations() {
    let memory_raw = include_str!("../../kernel/src/memory.rs");
    let memory = without_rust_comments(memory_raw);
    let main_raw = include_str!("../../kernel/src/main.rs");
    let main = without_rust_comments(&main_raw);
    let pmm_raw = include_str!("../../kernel/src/mm/pmm.rs");
    let pmm = without_rust_comments(pmm_raw);
    let vmm_raw = include_str!("../../kernel/src/mm/vmm.rs");
    let vmm = without_rust_comments(vmm_raw);

    assert!(
        memory.contains("pub const MAX_DESCRIPTORS: usize = 512"),
        "the snapshot cap stays 512"
    );
    let capture_raw = fn_body(memory_raw, "capture");
    let capture = without_rust_comments(capture_raw);
    // Check the actual crate-owned map path, not an unused margin constant.
    assert_ordered(
        &capture,
        &["boot::memory_map(owner)", "for desc in map.entries()"],
    );
    assert!(
        !memory.contains(".take(MAX_DESCRIPTORS)") && !memory_raw.contains(".take(MAX_DESCRIPTORS)"),
        "a long map must not be silently truncated"
    );
    assert!(
        !memory_raw.contains("8 GB") && !memory_raw.contains("8GB"),
        "do not claim an 8 GB map exceeds 512"
    );
    assert_ordered(
        &capture,
        &["if len >= MAX_DESCRIPTORS", "CaptureError::ExceedsCapacity"],
    );
    assert!(
        !capture.contains(".take("),
        "capture walks every descriptor"
    );

    let boot_raw = fn_body(main_raw, "boot_main");
    let boot = without_rust_comments(boot_raw);
    // The cutover order C4 leaves behind (commits 1-3 did not exit and did not
    // move `mm::init`; this list is the post-C4 order, re-cited in C4).
    assert_ordered(
        &boot,
        &[
            "mm::vmm::capture_kernel_image()",
            "CaptureError::ExceedsCapacity",
            "mm::pmm::alloc_bitmap(",
            "exit_boot_services(",
            "memory::install(final_db)",
            "mm::init(db)",
            "graphics::descriptor()",
            "reserve_range(image_base, image_pages)",
        ],
    );
    assert!(!main.contains("firmware_stack_extent") && !main.contains("FIRMWARE_STACK_MARGIN"));
    assert!(!boot.contains("reserve_range(stack_base, stack_pages)"));
    assert_ordered(&boot, &[
        "mm::vmm::capture_kernel_image()",
        "entry_stack::layout().is_some_and(|s| s.inside_image(image.0, image.1))",
        "exit_boot_services(",
        "reserve_range(image_base, image_pages)",
        "proc::init()",
        "mm::vmm::init(top)",
    ]);

    let reserve_raw = fn_body(pmm_raw, "reserve_range");
    let reserve = without_rust_comments(reserve_raw);
    assert_ordered(
        &reserve,
        &[
            "self.reserved.push((s, rounded))",
            "if start_page >= bits",
            "self.mark_free(s, in_bitmap, false)",
        ],
    );
    let mark_raw = fn_body(pmm_raw, "mark_free");
    let mark = without_rust_comments(mark_raw);
    assert_ordered(&mark, &["if bit >= limit", "self.free[word]"]);
    let probe_raw = fn_body(pmm_raw, "is_free_range");
    let probe = without_rust_comments(probe_raw);
    assert_ordered(&probe, &["if bit >= limit", "self.free[word]"]);
    assert!(
        !pmm.contains("self.free[bit") && !pmm.contains("free[bit"),
        "bitmap indexing goes through a bounds-checked word"
    );

    let init_raw = fn_body(vmm_raw, "init");
    let init = without_rust_comments(init_raw);
    assert!(
        !init.contains("capture_kernel_image"),
        "vmm::init must not open LoadedImage; boot_main already did"
    );
    // C4 added the one handoff, in boot_main only (the commit-1 state was
    // "no exit anywhere"; the cutover is that one call and nothing else).
    assert_eq!(
        main.matches("exit_boot_services(").count(),
        1,
        "the handoff is called exactly once, from boot_main"
    );
    assert!(
        boot.contains("exit_boot_services("),
        "the one handoff call is in boot_main"
    );
    assert!(
        !memory.contains("exit_boot_services(")
            && !pmm.contains("exit_boot_services(")
            && !vmm.contains("exit_boot_services("),
        "no other kernel module calls the handoff"
    );
}

/// EBS commit 2: the bitmap allocation is a boot service, so it runs before
/// ExitBootServices and `FrameAlloc::new` only consumes the slice. This is
/// the C4 gate (post-exit `FrameAlloc::new` must never call
/// `allocate_pool`), and it is also what keeps C1's no-LoadedImage
/// `vmm::init` from regressing while this commit lands.
#[test]
fn ebs_c2_bitmap_allocated_before_exit_only() {
    let main_raw = include_str!("../../kernel/src/main.rs");
    let pmm_raw = include_str!("../../kernel/src/mm/pmm.rs");
    let pmm = without_rust_comments(pmm_raw);
    let vmm_raw = include_str!("../../kernel/src/mm/vmm.rs");
    let vmm = without_rust_comments(vmm_raw);

    // The pre-exit step exists, is ordered before the pool is built, and the
    // pool refuses rather than reaching for a boot service when it did not
    // run.
    let boot_raw = fn_body(main_raw, "boot_main");
    let boot = without_rust_comments(boot_raw);
    assert_ordered(
        &boot,
        &[
            "mm::vmm::capture_kernel_image()",
            "mm::pmm::alloc_bitmap(",
            "mm::pmm::install_bitmap(bitmap)",
            "mm::init(db)",
        ],
    );

    // Exactly one `allocate_pool` call site in the file, inside the pre-exit
    // allocator; the post-exit constructor is free of it.
    assert_eq!(
        pmm.matches("uefi::boot::allocate_pool(").count(),
        1,
        "the bitmap allocation is the one and only allocate_pool in pmm.rs"
    );
    let alloc_raw = fn_body(pmm_raw, "alloc_bitmap");
    let alloc = without_rust_comments(alloc_raw);
    assert!(
        alloc.contains("uefi::boot::allocate_pool("),
        "the pre-exit allocator is where the pool call lives"
    );
    let new_raw = fn_body(pmm_raw, "new");
    let new = without_rust_comments(new_raw);
    assert!(
        !new.contains("allocate_pool"),
        "FrameAlloc::new must not call a boot service (the C4 gate)"
    );
    assert!(
        new.contains("take_bitmap"),
        "FrameAlloc::new consumes the pre-exit slice"
    );
    // The slice length is the region-derived bit count on both sides.
    assert!(
        rust_body_without_comments(pmm_raw, "bitmap_words").contains("descriptor_end"),
        "the bitmap length derives from the checked region ends"
    );
    // C1's invariant survives this commit: vmm::init still does not open
    // LoadedImage.
    let init_raw = fn_body(vmm_raw, "init");
    let init = without_rust_comments(init_raw);
    assert!(
        !init.contains("capture_kernel_image"),
        "vmm::init must not open LoadedImage; boot_main already did"
    );
    assert!(
        !pmm.contains("exit_boot_services(") && !vmm.contains("exit_boot_services("),
        "commit 2 does not call the handoff"
    );
}

/// EBS commit 4: the cutover. One `exit_boot_services`, the crate's two-try
/// loop with no second retry of ours around it, one copy of the final map
/// into the kernel buffer (no prefix, no `.take`), one `install`, and the
/// boot manifest between `install` and `vmm::init` (D1). After the return the
/// configuration-table root has already been captured into kernel-owned data.
#[test]
fn ebs_c4_cutover_copies_the_final_map_and_installs_once() {
    let main_raw = include_str!("../../kernel/src/main.rs");
    let memory_raw = include_str!("../../kernel/src/memory.rs");
    let memory = without_rust_comments(memory_raw);
    let pmm_raw = include_str!("../../kernel/src/mm/pmm.rs");
    let pmm = without_rust_comments(pmm_raw);
    let vmm_raw = include_str!("../../kernel/src/mm/vmm.rs");
    let vmm = without_rust_comments(vmm_raw);
    let acpi = include_str!("../../kernel/src/acpi/mod.rs");

    let boot_raw = fn_body(main_raw, "boot_main");
    let boot = without_rust_comments(boot_raw);

    // The cutover order, item by item (plan v2.1's boot_main list).
    assert_ordered(
        &boot,
        &[
            "arch::initialize()",
            "logger::init()",
            "mm::heap::init()",
            "mm::vmm::capture_kernel_image()",
            "graphics::init_boot_graphics()",
            "MemoryDb::capture",
            "acpi::capture_root(&captured)",
            "mm::pmm::alloc_bitmap(",
            "mm::pmm::install_bitmap(bitmap)",
            "exit_boot_services(",
            "entry_stack::AIOS_EBS_COMMITTED.store(true, core::sync::atomic::Ordering::SeqCst)",
            "MemoryDb::from_final_map",
            "memory::install(final_db)",
            "memory::report(db)",
            "mm::init(db)",
            "proc::init()",
            "mm::vmm::init(top)",
        ],
    );

    // One handoff, and ours is silent across the crate's two-try loop: no
    // log, no allocate, no protocol, no pool free, and no second retry.
    assert_eq!(boot.matches("exit_boot_services(").count(), 1);
    assert!(
        !boot.contains("for _ in 0..2") && !boot.contains("loop { unsafe"),
        "no hand-rolled retry around the crate's two-try exit"
    );
    // The copy keeps every descriptor or halts: no prefix, no `.take`.
    let from_final_raw = fn_body(memory_raw, "from_final_map");
    let from_final = without_rust_comments(from_final_raw);
    assert!(
        from_final.contains("if len >= MAX_DESCRIPTORS") && from_final.contains("return None"),
        "an over-long final map is refused whole, not silently truncated"
    );
    assert!(
        !from_final.contains(".take(") && !memory.contains(".take(MAX_DESCRIPTORS)"),
        "the final map is copied, never truncated"
    );
    // One install.
    assert_eq!(boot.matches("memory::install(").count(), 1);
    // The post-exit halt is raw: preformatted string, raw serial bytes, no
    // formatted logger (its buffer died with the firmware stack).
    let halt_raw = fn_body(main_raw, "halt_post_exit");
    let halt = without_rust_comments(halt_raw);
    assert!(
        halt.contains("raw_boot_message(msg)")
            && !halt.contains("info!")
            && !halt.contains("kprintln!"),
        "the post-exit halt delegates to raw boot output without formatting"
    );
    let raw_raw = fn_body(main_raw, "raw_boot_message");
    let raw = without_rust_comments(raw_raw);
    assert!(
        raw.contains("serial::write_byte")
            && !raw.contains("info!")
            && !raw.contains("kprintln!"),
        "raw boot output writes serial bytes without the formatted logger"
    );

    // Close ConOut before the first exit attempt, not just after success.
    assert_ordered(&halt, &[
        "raw_boot_message(msg)",
        "graphics::paint_staged_fatal_refusal(msg)",
        "loop {}",
    ]);
    assert_ordered(&boot, &[
        "CONOUT_CLOSED.store(true, core::sync::atomic::Ordering::SeqCst)",
        "exit_boot_services(", "entry_stack::AIOS_EBS_COMMITTED.store(true,",
    ]);
    assert_eq!(boot.matches("CONOUT_CLOSED.store(").count(), 1);
    let live = rust_body_without_comments(main_raw, "console_services_live");
    assert_ordered(&live, &["!CONOUT_CLOSED.load(", "&& !entry_stack::AIOS_EBS_COMMITTED.load("]);
    let firmware = rust_body_without_comments(main_raw, "firmware_console_chunk");
    assert_ordered(&firmware, &[
        "if !console_services_live()", "return false", "uefi::table::system_table_raw()",
        "table.boot_services.is_null() || table.stdout.is_null()", "return false",
        "(*output).output_string",
    ]);
    assert_ordered(&raw, &[
        "boot_refusal::message(",
        "console_services_live()",
        "serial::write_byte",
        "firmware_console_chunk",
        "graphics::stage_fatal_refusal_bytes(msg)",
    ]);
    let panic = rust_body_without_comments(main_raw, "pre_exit_panic");
    assert_ordered(&panic, &["CONOUT_PANIC_SEEN.swap(true, core::sync::atomic::Ordering::AcqRel)",
                            "return;", "if console_services_live()", "boot_refusal::console_bytes(line, firmware_console_chunk)"]);
    assert_ordered(&boot, &[
        "mm::vmm::load_cr3(ksp)",
        "graphics::arm_fatal_refusal_display(ksp)",
        "relocate_bsp_stack(db)",
    ]);
    let tail = rust_body_without_comments(main_raw, "boot_tail");
    assert_ordered(&tail, &[
        "graphics::revoke_fatal_refusal_display()",
        "if boot_mode.runs_the_battery()",
        "if !desktop::session::boot()",
    ]);
    let panic_sink = rust_body_without_comments(
        include_str!("../../kernel/src/panic.rs"),
        "panic",
    );
    assert_ordered(&panic_sink, &[
        "if PANICKING.swap(true, Ordering::AcqRel)",
        "nested_panic();",
        "render(",
        "crate::logger::emit_fatal_bytes(line.as_bytes())",
        "crate::pre_exit_panic(line.as_bytes())",
        "crate::graphics::paint_fatal_refusal_bytes(line.as_bytes())",
        "loop {",
    ]);

    // D2: the post-SetMode aperture is reserved through the record-only path,
    // which is the pool's `reserve_range` with its bounded `mark_free`.
    assert_ordered(
        &pmm,
        &[
            "self.reserved.push((s, rounded))",
            "if start_page >= bits",
            "self.mark_free(s, in_bitmap, false)",
        ],
    );
    // Boot manifest between install and vmm::init (D1): `memory::report` reads
    // the installed static, and PCI stays before the paging handoff.
    assert_ordered(
        &boot,
        &[
            "memory::install(final_db)",
            "memory::report(db)",
            "hardware::pci::enumerate()",
            "mm::vmm::init(top)",
        ],
    );
    // The C1 and C4 gates survive the cutover.
    let init_raw = fn_body(vmm_raw, "init");
    let init = without_rust_comments(init_raw);
    assert!(
        !init.contains("capture_kernel_image"),
        "vmm::init must not open LoadedImage"
    );
    let new_raw = fn_body(pmm_raw, "new");
    let new = without_rust_comments(new_raw);
    assert!(
        !new.contains("allocate_pool"),
        "post-exit FrameAlloc::new must never call allocate_pool"
    );
    // ACPI's only configuration-table read is part of the pre-exit capture.
    assert!(
        rust_body_without_comments(acpi, "capture_root").contains("with_config_table"),
        "ACPI captures the configuration-table root before the cutover"
    );
    assert!(
        !memory.contains("boot::memory_map(") || memory.matches("boot::memory_map(").count() == 1,
        "the sizing GetMemoryMap is the only memory_map call"
    );
    let capture_raw = fn_body(memory_raw, "capture");
    let capture = without_rust_comments(capture_raw);
    assert!(
        capture.contains("boot::memory_map("),
        "the sizing call lives in MemoryDb::capture"
    );
    assert!(
        !pmm.contains("memory_map(") && !vmm.contains("memory_map("),
        "no module other than memory calls GetMemoryMap"
    );
}

/// Body inside the `{...}` that follows `header`, and the index just past
/// that closing brace. Strings and `//` comments do not count as braces, same
/// rule as [`fn_body`].
fn headed_block<'a>(source: &'a str, header: &str) -> (&'a str, usize) {
    let at = source
        .find(header)
        .unwrap_or_else(|| panic!("missing block: {header}"));
    let rest = &source[at..];
    let open = rest.find('{').expect("block open");
    let bytes = rest.as_bytes();
    let mut depth = 0usize;
    let mut i = open;
    while i < bytes.len() {
        match bytes[i] {
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'"' | b'\'' => {
                let quote = bytes[i];
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == quote {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'{' => {
                depth += 1;
                i += 1;
            }
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return (&rest[open + 1..i], at + i + 1);
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    panic!("unbalanced braces after {header}")
}

/// `session::boot` used to return on one 0-pixel present, before `running`
/// was set, so nothing later consumed the full damage a failed blit keeps.
/// `xtask/src/desktop_tests.rs` compiles `wm.rs` only and cannot call `boot`,
/// so this checks the boot policy in source.
#[test]
fn boot_retries_a_failed_first_present_without_sleeping() {
    let raw = include_str!("../../kernel/src/desktop/session.rs");
    let session = without_rust_comments(raw);
    // Rustdoc can wrap a sentence across several /// lines. Only consider
    // documentation attached to this constant, never an unrelated comment.
    let (before, _) = raw
        .split_once("pub const FIRST_PRESENT_ATTEMPTS:")
        .expect("first-present bound must be declared");
    let mut docs: Vec<_> = before
        .lines()
        .rev()
        .map_while(|line| line.trim_start().strip_prefix("///"))
        .collect();
    docs.reverse();
    let policy = docs.join(" ");
    let policy = policy.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        policy.contains("There is no sleep between tries"),
        "FIRST_PRESENT_ATTEMPTS must say why it does not sleep"
    );
    assert!(
        session.contains("pub const FIRST_PRESENT_ATTEMPTS: u32 = 3"),
        "the first-present bound must stay a named constant of 3"
    );
    let boot_raw = fn_body(raw, "boot");
    let boot = without_rust_comments(boot_raw);
    let (loop_body_raw, after_loop) = headed_block(boot_raw, "while attempt < FIRST_PRESENT_ATTEMPTS");
    let loop_body = without_rust_comments(loop_body_raw);
    assert_ordered(
        &loop_body,
        &[
            "presented = compositor::present()",
            "if presented != 0",
            "break;",
            "attempt += 1",
        ],
    );
    // `break;` has to be the success arm. A break between the condition text
    // and the increment, but outside this body, still exits every attempt.
    let (success_raw, after_success) = headed_block(loop_body_raw, "if presented != 0");
    let success = without_rust_comments(success_raw);
    assert!(
        success.contains("break;"),
        "a complete transfer breaks out of the retry"
    );
    assert!(
        !success.contains("attempt += 1"),
        "the success arm must not advance the attempt"
    );
    assert!(
        loop_body[after_success..].contains("attempt += 1"),
        "a zero present advances the attempt after the success arm"
    );
    let running = boot
        .find("s.running = true")
        .expect("boot must set running");
    assert!(
        after_loop <= running,
        "the retry loop ends before running is set"
    );
    // The return has to be inside this arm. A return between the arm and
    // `s.running` would refuse a boot that already presented.
    let (fail_body_raw, _) = headed_block(&boot_raw[after_loop..running], "if presented == 0");
    let fail_body = without_rust_comments(fail_body_raw);
    assert_ordered(
        &fail_body,
        &["[DESKTOP] first frame was not presented", "return false"],
    );
    let ready = boot
        .find("READY_MARKER")
        .expect("boot must print the ready marker");
    assert!(running < ready, "READY only after running is set");
    let start = boot
        .find("while attempt < FIRST_PRESENT_ATTEMPTS")
        .expect("boot must bound the first present");
    let slice = &boot[start..running];
    for banned in ["sleep", "spin_ms", "hlt", "pause"] {
        assert!(
            !slice.contains(banned),
            "the first-present retry must not wait: {banned}"
        );
    }
    assert!(
        !slice.contains("s.running"),
        "running stays unset until a complete transfer"
    );
}

/// The battery `xtask` cannot run: it needs a guest, a GOP framebuffer and a
/// desktop, so its teardown policy is checked in source here.
const GUEST_TEST: &str = include_str!("../../kernel/src/desktop/guest_test.rs");

/// The self-test battery installs a compositor on the GOP framebuffer and
/// must release what it installed on every post-install path. It did not: the
/// battery returned with its compositor installed, the session's `boot` then
/// refused to adopt the preexisting one (first MUST), and a default boot never
/// reached the desktop — a regression no host build and no CI run could see,
/// because the battery only runs in a guest.
///
/// A textual presence check ("`dispose_owned` appears") cannot prove every
/// path releases: one stray `return` between the checks and the release, or
/// a skip arm that mutates instead of skipping, reintroduces the leak while
/// every checked token stays present. So the guard pins the *shape*: the
/// installer's answer is kept, a preexisting compositor is skipped rather
/// than adopted, the release is one function that disposes the assistant
/// window before the compositor that hosts it, and nothing between the
/// checks and the release may return.
#[test]
fn the_battery_releases_its_compositor_on_every_path() {
    battery_teardown_shape(GUEST_TEST);
    // A guard that cannot fail proves nothing, so both negative cases run
    // against copies of the real file with exactly one thing broken: an
    // epilogue that is never called, and an early return that skips it. Each
    // one has to trip the same checker the real source passes.
    for (name, broken) in [
        (
            "the release epilogue is never called",
            GUEST_TEST.replace("match release() {", "match cleanup_skipped() {"),
        ),
        (
            "an early return skips the release",
            GUEST_TEST.replace(
                "    match release() {",
                "    return (passed, failed, skipped);\n    match release() {",
            ),
        ),
    ] {
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            battery_teardown_shape(&broken)
        }))
        .is_err();
        assert!(
            panicked,
            "the teardown shape check did not fail for: {name}"
        );
    }
}

/// The shape [`the_battery_releases_its_compositor_on_every_path`] pins; it
/// panics on any source that does not have it, which is what makes the
/// negative cases above meaningful.
fn battery_teardown_shape(source: &str) {
    let run = fn_body(source, "run");
    let install = run
        .find("init_from_graphics()")
        .expect("the battery installs the compositor");
    // The installer's answer is kept, not dropped: only a compositor this
    // battery installed is ever checked, so the pre-check arms (init refused,
    // or a compositor somebody else installed) answer before any check runs.
    let new = run
        .find("wm::Startup::New")
        .expect("run keeps the installer's answer");
    let checks = run.find("for (name, check) in [").expect("the check loop");
    assert!(
        install < new && new < checks,
        "only a compositor this battery installed reaches the checks"
    );
    let pre = &run[install..checks];
    assert!(
        pre.contains("leaving it to its owner"),
        "a preexisting compositor is skipped, never adopted or freed"
    );
    // One release function, in ownership order: the assistant window lives
    // inside the compositor, so it goes first.
    let release = fn_body(source, "release");
    let assistant = release
        .find("assistant_window::dispose_window")
        .expect("the release starts with the assistant window");
    let compositor = release
        .find("wm::dispose_owned")
        .expect("the release disposes the compositor it installed");
    assert!(
        assistant < compositor,
        "the assistant window is disposed before the compositor that hosts it"
    );
    assert!(
        release.contains("llm_bridge_glue::stop"),
        "the release stops the transport the battery started"
    );
    // The release is called once, after the checks and before the tally
    // return, and nothing in between returns: every check verdict goes
    // through the tally, so no path can skip the teardown.
    let call = run[checks..]
        .find("release()")
        .expect("run calls the release epilogue")
        + checks;
    assert!(
        !run[checks..call].contains("return "),
        "a return between the checks and the release skips the teardown"
    );
    let tail = &run[call..];
    // The tally is the body's final expression, not a `return`, so anything
    // that returns after the release ran left the epilogue behind.
    assert!(
        !tail.contains("return "),
        "no return between the release and the battery's tally"
    );
}

/// The desktop fallback console must never paint over a compositor this
/// session did not install, or could not release. `input::arm_shell` starts
/// the full-screen console only when the session is not running AND the
/// session's own record says the screen is free, and that record is produced
/// in three places. `.github/host/rollback.rs` host-tests the record's
/// transitions against fakes; this pins the two kernel paths that fixture
/// cannot compile — the consumer, and the predicate the boot asks.
#[test]
fn the_framebuffer_fallback_respects_compositor_ownership() {
    // Consumer: exactly one console start, gated by the session's answer.
    let input_raw = include_str!("../../kernel/src/input/mod.rs");
    let input = without_rust_comments(input_raw);
    assert_eq!(
        input.matches("fb::begin()").count(),
        1,
        "one console start: the retained-owner case is decided at that one site"
    );
    let arm_raw = fn_body(input_raw, "arm_shell");
    let arm = without_rust_comments(arm_raw);
    assert_ordered(
        &arm,
        &[
            "if !crate::desktop::session::is_running()",
            "&& crate::desktop::session::fb_takeover_allowed()",
            "fb::begin();",
        ],
    );
    // The gate is a question to the session, never an inference the input
    // layer makes itself from the window manager's readiness.
    assert!(
        !arm.contains("wm::is_ready"),
        "ownership is the session's explicit record, not an is_ready inference"
    );

    // Producer: the pre-attempt owner is recorded before anything can refuse,
    // and the install's own answer overrides a stale snapshot: an Existing
    // compositor and a refused install both keep the fallback serial, because
    // either can mean someone else owns the screen.
    let session_raw = include_str!("../../kernel/src/desktop/session.rs");
    let boot_raw = fn_body(session_raw, "boot");
    let boot = without_rust_comments(boot_raw);
    assert_ordered(&boot, &["s.fb_takeover = !wm::compositor_installed();"]);
    let recorded = boot
        .find("s.fb_takeover = !wm::compositor_installed();")
        .expect("the pre-attempt owner is recorded");
    let first_refusal = boot.find("return false").expect("boot can refuse");
    assert!(
        recorded < first_refusal,
        "the owner is recorded before any refusal can return"
    );
    assert_ordered(
        &boot,
        &["Ok(wm::Startup::Existing)", "s.fb_takeover = false;"],
    );
    // Each override sits inside its own arm's block, so one arm's assignment
    // can never stand in for the other's.
    let existing_raw = headed_block(boot_raw, "Ok(wm::Startup::Existing) =>").0;
    let existing = without_rust_comments(existing_raw);
    assert!(
        existing.contains("s.fb_takeover = false;"),
        "an adopted compositor keeps the screen serial in its own arm"
    );
    let refused_raw = headed_block(boot_raw, "Err(reason) =>").0;
    let refused = without_rust_comments(refused_raw);
    assert!(
        refused.contains("s.fb_takeover = false;"),
        "a refused install keeps the screen serial in its own arm"
    );
    assert_ordered(&boot, &["Err(reason)", "s.fb_takeover = false;"]);
    // A rollback that could not release keeps the screen; a clean one hands it
    // back. Both transitions are explicit statements, not inferred states.
    let incomplete_raw = fn_body(session_raw, "incomplete");
    let incomplete = without_rust_comments(incomplete_raw);
    assert_ordered(
        &incomplete,
        &["s.rollback_incomplete = true;", "s.fb_takeover = false;"],
    );
    let rollback_raw = fn_body(session_raw, "rollback");
    let rollback = without_rust_comments(rollback_raw);
    assert_ordered(&rollback, &["s.win.reset();", "s.fb_takeover = true;"]);
    // The query the input layer asks reads that record and nothing else.
    let query_raw = fn_body(session_raw, "fb_takeover_allowed");
    let query = without_rust_comments(query_raw);
    assert!(query.contains("session().fb_takeover"));
}

/// The shell's painting commands ask the screen's **current** owner, not the
/// boot-time record alone: the record stays true across a successful desktop
/// start and across a battery that left a compositor installed, while both own
/// the screen. The behavioral coverage lives in `.github/host/rollback.rs`
/// (`display_gate` drives the extracted gate and reconcile); this pins the
/// kernel wiring those tests execute.
#[test]
fn the_shell_display_gate_asks_current_ownership() {
    // The live query exists and consults every owner, in an order where the
    // compositor's exact answer is not skipped by a cheaper one.
    let session_raw = include_str!("../../kernel/src/desktop/session.rs");
    let available_raw = fn_body(session_raw, "display_available");
    let available = without_rust_comments(available_raw);
    assert_ordered(
        &available,
        &[
            "!session().running",
            "!wm::compositor_installed()",
            "session().fb_takeover",
        ],
    );

    // The shell's gate asks that query, and both painting commands go through
    // it: one call site each, inside a gated arm.
    let shell_raw = include_str!("../../kernel/src/shell.rs");
    let shell = without_rust_comments(shell_raw);
    let gated_raw = fn_body(shell_raw, "gated_display_command");
    let gated = without_rust_comments(gated_raw);
    assert!(gated.contains("session::display_available()"));
    for painter in ["render_diagnostic_pattern()", "render_terminal_demo()"] {
        assert_eq!(
            shell.matches(painter).count(),
            1,
            "{painter} must have exactly one call site"
        );
        let at = shell.find(painter).expect(painter);
        let line_start = shell[..at].rfind('\n').map(|start| start + 1).unwrap_or(0);
        assert!(
            shell[line_start..at].contains("gated_display_command"),
            "{painter} must run through the gate"
        );
    }
    for (command, next) in [
        ("\"diag\" =>", "\"demo\" =>"),
        ("\"demo\" =>", "\"gfx\" | \"gfxstat\" =>"),
    ] {
        let at = shell.find(command).expect("a shell command arm");
        let end = shell.find(next).expect("the next command arm");
        assert!(
            shell[at..end].contains("gated_display_command"),
            "{command} must paint through the gate"
        );
    }

    // The battery reconcile stops the console while a compositor the battery
    // left behind is installed — and only then: the snapshot taken before the
    // battery keeps a pre-existing owner (a committed desktop, whose compositor
    // the battery skips and never releases) out of the report.
    let reconcile_raw = fn_body(shell_raw, "reconcile_display_after_selftest");
    let reconcile = without_rust_comments(reconcile_raw);
    assert_ordered(
        &reconcile,
        &[
            "compositor_installed() && !installed_before",
            "crate::input::stop_console();",
            "crate::kprintln!",
        ],
    );
    // The stop is that branch's own first statement: a nested never-taken `if`
    // around it cannot satisfy this — the stop must precede any nested block.
    // `headed_block` returns the block's contents (inside the braces), so the
    // first nested `{` after the branch's own is a nested block, not the branch.
    let branch_raw = headed_block(reconcile_raw, "compositor_installed() && !installed_before").0;
    let branch = without_rust_comments(branch_raw);
    let stop_at = branch
        .find("stop_console();")
        .expect("the stop is in the branch");
    let nested_at = branch.find('{');
    assert!(
        nested_at.map_or(true, |at| stop_at < at),
        "the stop sits directly inside the branch, not in a nested block"
    );
    // The console module stays private and is stopped through one
    // crate-visible wrapper, so a shell that reached into it directly would be
    // a privacy error the kernel — and the fixture's mirrored visibility —
    // both catch.
    let input_raw = include_str!("../../kernel/src/input/mod.rs");
    let input = without_rust_comments(input_raw);
    assert!(
        !input.contains("pub mod fb"),
        "the console module stays private to input"
    );
    let wrapper_raw = fn_body(input_raw, "stop_console");
    let wrapper = without_rust_comments(wrapper_raw);
    assert!(
        wrapper.contains("fb::stop();"),
        "the wrapper stops the console"
    );
    assert!(
        !shell.contains("input::fb::stop"),
        "the shell stops the console through the wrapper, not the private module"
    );
    let fb_raw = include_str!("../../kernel/src/input/fb.rs");
    let stop_raw = fn_body(fb_raw, "stop");
    let stop = without_rust_comments(stop_raw);
    assert!(
        stop.contains("c.on = false"),
        "stop must turn the console off so later entry points no-op"
    );
    // The selftest arm snapshots ownership, runs the battery, and reconciles
    // unconditionally: a reconcile parked inside a never-taken branch, or a
    // missing snapshot, cannot pass.
    let selftest_arm_raw = headed_block(shell_raw, "\"selftest\" =>").0;
    let selftest_arm = without_rust_comments(selftest_arm_raw);
    assert_ordered(
        &selftest_arm,
        &[
            "let installed_before = crate::desktop::wm::compositor_installed();",
            "selftest();",
            "reconcile_display_after_selftest(installed_before);",
        ],
    );
    let snapshot_at = selftest_arm
        .find("installed_before =")
        .expect("the snapshot is taken");
    let reconcile_at = selftest_arm
        .find("reconcile_display_after_selftest(installed_before);")
        .expect("the reconcile runs after the battery");
    let between = &selftest_arm[snapshot_at..reconcile_at];
    assert!(
        !between.contains("if "),
        "the reconcile is an unconditional statement after the battery, not a branch"
    );
}

/// AP setup is too late to establish the BSP's no-execute invariant.
#[test]
fn bsp_nxe_is_verified_before_nx_mappings_and_cr3() {
    let main_raw = include_str!("../../kernel/src/main.rs");
    let arch_raw = include_str!("../../kernel/src/arch/x86_64/mod.rs");
    let vmm_raw = include_str!("../../kernel/src/mm/vmm.rs");
    let boot_raw = fn_body(main_raw, "boot_main");
    let boot = without_rust_comments(boot_raw);
    assert_ordered(
        &boot,
        &[
            "graphics::init_boot_graphics()",
            "exit_boot_services(",
            "memory::install(final_db)",
            "if let Err(msg) = arch::x86_64::enable_bsp_nx()",
            "halt_post_exit(msg)",
            "mm::init(db)",
            "mm::vmm::init(top)",
            "mm::vmm::load_cr3(ksp)",
        ],
    );
    let enable_raw = fn_body(arch_raw, "enable_bsp_nx");
    let enable = without_rust_comments(enable_raw);
    assert_ordered(
        &enable,
        &[
            "cpu::max_extended_leaf()",
            "cpu::cpuid(0x8000_0001, 0)",
            "\"rdmsr\"",
            "let Some(enabled) = nx_policy::efer_with_nxe(",
            "return Err(b\"[BOOT] ERROR: CPU lacks NX;",
            "\"wrmsr\"",
            "if !crate::mm::vmm::nx_enabled()",
            "return Err(b\"[BOOT] ERROR: EFER.NXE readback failed;",
            "Ok(())",
        ],
    );
    assert!(enable.contains("if max_extended_leaf >= 0x8000_0001"));
    assert!(enable.contains("in(\"eax\") enabled as u32"));
    assert!(enable.contains("in(\"edx\") (enabled >> 32) as u32"));
    let readback_raw = fn_body(vmm_raw, "nx_enabled");
    let readback = without_rust_comments(readback_raw);
    assert!(readback.contains("\"rdmsr\""));
    assert!(readback.contains("EFER_NXE: u64 = 1 << 11"));
    assert!(readback.contains("& EFER_NXE != 0"));
    assert_ordered(
        &rust_body_without_comments(vmm_raw, "init"),
        &["crate::graphics::map_framebuffer(", "crate::mm::enforce::enforce("],
    );
    assert!(!enable.contains("info!") && !enable.contains("kprintln!"));
}

#[test]
fn interrupt_stack_allocation_refuses_before_descriptor_setup() {
    let main = include_str!("../../kernel/src/main.rs");
    let boot = rust_body_without_comments(main, "boot_main");
    let normalize = |source: &str| source.split_whitespace().collect::<Vec<_>>().join(" ");
    // Pin the actual allocation's entire else arm, so a fallback, panic, or
    // logging without termination cannot satisfy an ordering-only check.
    assert!(normalize(&boot).contains(normalize(r#"
        let Some(stack_base) = crate::mm::with(|fa| fa.alloc(16)) else {
            halt_post_exit(
                b"Boot: ERROR interrupt stack allocation failed (16 contiguous pages required); halting\n",
            );
        };
        let stack_top = stack_base + 16 * mm::vmm::PAGE_SIZE;
    "#).as_str()));
    assert_eq!(boot.matches("fa.alloc(16)").count(), 1);
    assert_eq!(boot.matches("arch::init_gdt(").count(), 1);
    assert_eq!(boot.matches("arch::init_idt(").count(), 1);
    assert_ordered(&boot, &[
        "mm::vmm::init(top)",
        "let Some(stack_base) = crate::mm::with(|fa| fa.alloc(16)) else",
        "let stack_top = stack_base + 16 * mm::vmm::PAGE_SIZE;",
        "arch::init_gdt(stack_top);",
        "arch::init_idt();",
        "arch::init_syscall(syscall::syscall_address());",
        "mm::vmm::load_cr3(ksp)",
    ]);
    assert!(main.contains("fn halt_post_exit(msg: &[u8]) -> !"));
    assert_eq!(
        normalize(&rust_body_without_comments(main, "halt_post_exit")),
        "{ raw_boot_message(msg); graphics::paint_staged_fatal_refusal(msg); loop {} }",
        "the allocation refusal must log raw bytes and never return",
    );
}

/// Pure policy tests cover the decisions; this checks the hardware wiring.
#[test]
fn boot_interrupt_failures_refuse_before_timer_start() {
    let smp = include_str!("../../kernel/src/arch/x86_64/smp.rs");
    let acpi = include_str!("../../kernel/src/acpi/mod.rs");
    let apic = include_str!("../../kernel/src/arch/x86_64/apic.rs");
    let ioapic = include_str!("../../kernel/src/arch/x86_64/ioapic.rs");
    assert!(body_without_comments(ioapic, "init").contains("mask_all()"));
    assert!(body_without_comments(ioapic, "mask_all").contains("mask_all_with(ioapic_read, ioapic_write)?"));
    assert!(body_without_comments(ioapic, "redirection_entry_count")
        .contains("max_pin_from_version(ioapic_read(0x01))"));
    assert_ordered(
        &body_without_comments(ioapic, "max_pin_from_version"),
        &[
            "if version == u32::MAX",
            "return Err(",
            "let max_index = (version >> 16) & 0xFF",
            "if max_index > 119",
            "return Err(",
            "Ok(max_index)",
        ],
    );
    let boot = body_without_comments(smp, "init");
    assert_ordered(
        &boot,
        &[
            "asm!(\"cli\"",
            "let madt = match acpi::discover()",
            "Err(acpi::DiscoverError::MissingOrMalformed) => refuse_boot(super::boot_policy::Refusal::NoMadt.message())",
            "Err(acpi::DiscoverError::AllocationRefused) => refuse_boot(b\"[BOOT] ERROR: MADT topology allocation refused; halting\\n\")",
            "mask_pic();",
            "if apic_count == 0",
            "refuse_boot(b\"[BOOT] ERROR: MADT has no usable local APICs;",
            "ioapic::apply_overrides(&madt.interrupt_overrides)",
            "if let Err(message) = ioapic::init(io.io_apic_address as u64, io.interrupt_base)",
            "refuse_boot(message)",
            "let max_pin_index = match ioapic::redirection_entry_count()",
            "Err(message) => refuse_boot(message)",
            "if !super::boot_policy::ioapic_covers_fixed_gsis(io.interrupt_base, max_pin_index)",
            "refuse_boot(b\"[BOOT] ERROR: first I/O APIC cannot route GSI 1, 2 and 12;",
            "let gsi = io.interrupt_base + 1;",
            "match apic::timer_calibrate()",
            "Err(reason) => refuse_boot(reason.message())",
            "apic::timer_start(",
            "bsp_mark_online();",
            "crate::graphics::note_ap_startup_begin(bsp_id);",
            "ap_trampoline::install();",
        ],
    );
    let refuse = body_without_comments(smp, "refuse_boot");
    assert_ordered(&refuse, &[
        "asm!(\"cli\"",
        "super::serial::write_byte(byte)",
        "crate::graphics::paint_fatal_refusal_bytes(message)",
        "loop {",
        "asm!(\"hlt\"",
    ]);
    assert!(!refuse.contains("info!") && !refuse.contains("kprintln!") && !refuse.contains("format!"));
    let req = body_without_comments(apic, "require_xapic");
    assert_ordered(&req, &[
        "asm!(\"cli\"",
        "super::serial::write_byte_raw_bounded(byte)",
        "crate::graphics::paint_fatal_refusal_bytes(message)",
        "loop {",
        "asm!(\"hlt\"",
    ]);
    let idt = include_str!("../../kernel/src/arch/x86_64/idt.rs");
    let exc = rust_body_without_comments(idt, "generic_exception_handler");
    assert_ordered(&exc, &[
        "let apic_id = if",
        "if vector == 14",
        "crate::logger::emit_fatal(format_args!(",
        "crate::graphics::paint_fatal_exception(",
        "} else {",
        "crate::logger::emit_fatal(format_args!(",
        "crate::graphics::paint_fatal_exception(",
        "loop {",
    ]);
    assert_ordered(
        &body_without_comments(acpi, "parse_madt"),
        &[
            "crate::mm::identity_covers(madt_addr, len as u64)",
            "core::slice::from_raw_parts(madt_addr as *const u8, len)",
            "boot_policy::madt_bytes(mapped).ok()",
            "topology::parse_records_with_reserve(",
            "boot_policy::interrupt_override,",
            "DiscoverError::AllocationRefused",
        ],
    );
    let topology = include_str!("../../kernel/src/acpi/topology.rs");
    let records = body_without_comments(topology, "parse_records_with_reserve");
    for (reserve, push) in [
        ("processors.try_reserve(1)", "processors.push("),
        ("io_apics.try_reserve(1)", "io_apics.push("),
        ("interrupt_overrides.try_reserve(1)", "interrupt_overrides.push("),
    ] {
        assert_ordered(&records, &[reserve, push]);
    }
    assert_ordered(
        &body_without_comments(apic, "pit_wait"),
        &[
            "out8(PIT_COMMAND, 0x30)",
            "boot_policy::wait_for_pit(",
            "out8(PIT_COMMAND, 0xE2)",
            "in8(PIT_CHANNEL0)",
            "200_000",
        ],
    );
    assert_ordered(
        &body_without_comments(apic, "timer_calibrate"),
        &[
            "BUS_HZ.store(0,",
            "TSC_HZ.store(0,",
            "let ok = pit_wait(",
            "lapic_write(LAPIC_LVT_TIMER, LVT_MASKED)",
            "boot_policy::calibration_frequencies(",
            ")?;",
            "BUS_HZ.store(bus_hz,",
            "TSC_HZ.store(tsc_hz,",
            "CALIBRATED.store(true,",
            "Ok((bus_hz, tsc_hz))",
        ],
    );
}


/// Root discovery must not read UEFI-owned configuration tables after cutover.
#[test]
fn acpi_root_capture_precedes_exit_and_post_exit_lookups_use_only_snapshot() {
    let main = include_str!("../../kernel/src/main.rs");
    let acpi = include_str!("../../kernel/src/acpi/mod.rs");
    let root = include_str!("../../kernel/src/acpi/root.rs");
    let boot = body_without_comments(main, "boot_main");
    assert_ordered(&boot, &[
        "MemoryDb::capture",
        "if let Err(reason) = acpi::capture_root(&captured)",
        "raw_boot_message(b\"ACPI: ERROR root snapshot: \")",
        "raw_boot_message(reason.as_bytes())",
        "halt_post_exit(b\"; halting\\n\")",
        "mm::pmm::alloc_bitmap(",
        "exit_boot_services(",
    ]);
    assert_eq!(boot.matches("acpi::capture_root(").count(), 1);
    assert_eq!(boot.matches("exit_boot_services(").count(), 1);
    let after_exit = boot.split("exit_boot_services(MemoryType::LOADER_DATA) };")
        .nth(1).expect("one final map/exit transaction");
    assert!(!after_exit.contains("capture_root(") && !after_exit.contains("uefi::"));

    let capture = rust_body_without_comments(acpi, "capture_root");
    assert_eq!(acpi.matches("with_config_table(").count(), 1);
    assert_ordered(&capture, &[
        "uefi::system::with_config_table(",
        ".ok_or(\"RSDP: no ACPI 2.0 configuration-table entry\")?",
        "let len = root::capture_length(",
        "|len| root_span_covered(db, addr, len)",
        "|len| unsafe { core::slice::from_raw_parts(addr as *const u8, len) }",
        ")?;",
        "let bytes = unsafe { core::slice::from_raw_parts(addr as *const u8, len) }",
        "ROOT.capture(addr, bytes)",
    ]);
    assert_eq!(capture.matches("root::capture_length(").count(), 1);
    assert_eq!(capture.matches("from_raw_parts(").count(), 2);
    let staged = rust_body_without_comments(root, "capture_length");
    assert_ordered(&staged, &[
        "if !covered(RSDP_V1_BYTES)", "let prefix = read(RSDP_V1_BYTES)",
        "if prefix.len() < RSDP_V1_BYTES", "let len = if prefix[15] == 0",
        "root_length(prefix)?", "if !covered(RSDP_V2_BYTES)",
        "root_length(read(RSDP_V2_BYTES))?", "if !covered(len)", "Ok(len)",
    ]);
    for (gate, error) in [
        ("if !covered(RSDP_V1_BYTES)", "RSDP: header is outside readable firmware data RAM"),
        ("if !covered(RSDP_V2_BYTES)", "RSDP: header is outside readable firmware data RAM"),
        ("if !covered(len)", "RSDP: declared body is outside readable firmware data RAM"),
    ] {
        let (refusal, _) = headed_block(&staged, gate);
        assert!(refusal.contains(&format!("return Err({error:?});")));
    }
    let (v1, v1_end) = headed_block(&staged, "let len = if prefix[15] == 0");
    assert_eq!(v1.trim(), "root_length(prefix)?");
    let (v2, _) = headed_block(&staged[v1_end..], "else");
    assert_ordered(v2, &["if !covered(RSDP_V2_BYTES)", "root_length(read(RSDP_V2_BYTES))?"]);
    assert_eq!(staged.matches("read(").count(), 2);
    for (name, needle) in [
        ("find_rsdp", "ROOT.get().map(|root| root.rsdp)"),
        ("find_xsdt", "ROOT.get().map(|root| root.xsdt)"),
    ] {
        let body = body_without_comments(acpi, name);
        assert!(body.contains(needle));
        assert!(!body.contains("uefi::") && !body.contains("unsafe"));
    }
    for name in ["parse_madt", "parse_mcfg_region", "parse_ivrs", "parse_dmar", "check_tables"] {
        let body = body_without_comments(acpi, name);
        assert!(body.contains("find_xsdt()"), "{name} must use the saved XSDT");
        assert!(!body.contains("as *const Rsdp") && !body.contains("read_firmware_bytes(rsdp"));
        assert!(!body.contains("with_config_table("));
    }
    let publish = body_without_comments(root, "capture");
    assert_ordered(&publish, &[
        "compare_exchange(",
        "storage[..len].copy_from_slice(&bytes[..len])",
        "let xsdt = match check_rsdp(owned)",
        "self.rsdp.store(",
        "self.xsdt.store(",
        "self.state.store(2, Ordering::Release)",
    ]);
    let root_copy = body_without_comments(acpi, "rsdp_snapshot_bytes");
    assert!(root_copy.contains("ROOT.bytes().map(Vec::from)"));
    let shell = include_str!("../../kernel/src/shell.rs");
    assert!(shell.contains("crate::acpi::rsdp_snapshot_bytes()"));
    assert!(!shell.contains("read_firmware_bytes(proof.rsdp"));
    let owned_bytes = body_without_comments(root, "bytes");
    assert!(owned_bytes.contains("self.state.load(Ordering::Acquire) != 2"));
    let lookup = body_without_comments(root, "get");
    assert!(lookup.contains("self.state.load(Ordering::Acquire) != 2"));
    assert!(!lookup.contains("unsafe") && !lookup.contains("uefi::"));
}


/// The normal EFI entry switches stacks before UEFI state setup in Rust.
#[test]
fn entry_switch_precedes_rust_boot_body() {
    let main = include_str!("../../kernel/src/main.rs");
    let entry = include_str!("../../kernel/src/entry_stack.rs");
    assert!(main.contains("\".global efi_main\""));
    assert!(main.contains("\"efi_main:\",\n    \"aios_entry:\""));
    assert!(!main.contains("#[entry]"));
    assert!(main.contains("#[no_mangle]\nextern \"efiapi\" fn aios_rust_entry("));
    assert!(main.contains("const _: extern \"efiapi\" fn(uefi::Handle, *const core::ffi::c_void) -> Status = aios_rust_entry;"));
    let rust_entry = rust_body_without_comments(main, "aios_rust_entry");
    assert_ordered(&rust_entry, &[
        "uefi::boot::set_image_handle(image_handle)",
        "uefi::table::set_system_table(system_table.cast())", "boot_main()",
    ]);
    assert_eq!(main.matches("uefi::boot::set_image_handle(").count(), 1);
    assert_eq!(main.matches("uefi::table::set_system_table(").count(), 1);
    assert!(main.contains("rust_entry = sym aios_rust_entry"));
    let start = main.find("\"aios_entry:\"").expect("entry symbol");
    let end = main[start..].find("region = sym").expect("assembly operands") + start;
    let asm = &main[start..end];
    assert_ordered(asm, &[
        "mov qword ptr [rip + {region} + {saved}], rsp",
        "mov r10, {canary}",
        "lea rsp, [rip + {region} + {call_rsp}]",
        "call {rust_entry}",
        "cmp byte ptr [rip + {phase}], 0",
        "jne 2f",
        "mov rsp, qword ptr [rip + {region} + {saved}]",
        "ret", "2:", "cli", "3:", "hlt", "jmp 3b",
    ]);
    assert_eq!(asm.matches("call ").count(), 1);
    assert!(!asm.contains("rcx") && !asm.contains("rdx") && !asm.contains("and rsp"));
    assert!(main.contains("saved = const entry_stack::SAVED_RSP_OFFSET"));
    assert!(main.contains("call_rsp = const entry_stack::CALL_OFFSET"));
    assert!(entry.contains("static AIOS_EBS_COMMITTED: AtomicBool = AtomicBool::new(false)"));
    assert!(entry.contains("#[used]\n#[no_mangle]\npub static AIOS_EBS_COMMITTED"));
    let entry_code = without_rust_comments(entry);
    assert!(!entry_code.contains("link_section"));
    assert!(entry_code.contains(
        "#[used]\n#[no_mangle]\npub static mut AIOS_ENTRY_STACK_REGION: EntryStackRegion = EntryStackRegion"));
    let region = headed_block(entry,
        "pub static mut AIOS_ENTRY_STACK_REGION: EntryStackRegion = EntryStackRegion").0;
    let initializer: String = without_rust_comments(region).chars()
        .filter(|c| !c.is_whitespace()).collect();
    assert_eq!(initializer,
        "guard:[0;PAGE_BYTES],stack:[0;ENTRY_STACK_PAGES*PAGE_BYTES],");
    assert!(entry.contains("offset_of!(EntryStackRegion, stack) == PAGE_BYTES"));
    assert!(entry.contains("size_of::<EntryStackRegion>() == REGION_BYTES"));
}

#[test]
fn entry_firmware_return_is_forbidden_after_ebs() {
    let main = include_str!("../../kernel/src/main.rs");
    let boot = rust_body_without_comments(main, "boot_main");
    let after_exit = boot.split("let final_map = unsafe { uefi::boot::exit_boot_services(MemoryType::LOADER_DATA) };")
        .nth(1).expect("the single successful EBS return");
    assert!(after_exit.trim_start().starts_with(
        "entry_stack::AIOS_EBS_COMMITTED.store(true, core::sync::atomic::Ordering::SeqCst);"));
    assert_eq!(boot.matches("AIOS_EBS_COMMITTED.store(").count(), 1);
    assert!(!main.contains("AIOS_EBS_COMMITTED.store(false"));
    let return_path = main.split("\"cmp byte ptr [rip + {phase}], 0\"").nth(1).expect("phase gate");
    assert_ordered(return_path, &["jne 2f", "mov rsp, qword ptr [rip + {region} + {saved}]", "ret", "2:", "cli", "hlt", "jmp 3b"]);
    let halt = return_path.split("\"2:\"").nth(1).unwrap().split("region = sym").next().unwrap();
    assert!(!halt.contains("ret") && !halt.contains("saved") && !halt.contains("call "));
    assert!(main.contains("extern \"C\" fn boot_tail(passed: *const core::ffi::c_void) -> !"));
    assert!(main.contains("cont: extern \"C\" fn(*const core::ffi::c_void) -> !"));
    assert!(rust_body_without_comments(main, "relocate_bsp_stack").contains(
        "boot_tail as extern \"C\" fn(*const core::ffi::c_void) -> !"));
}

#[test]
fn entry_stack_nx_and_guard_are_checked_after_enforcement() {
    let main = include_str!("../../kernel/src/main.rs");
    let vmm = include_str!("../../kernel/src/mm/vmm.rs");
    let entry = include_str!("../../kernel/src/entry_stack.rs");
    let enforce = include_str!("../../kernel/src/mm/enforce.rs");
    let sections = include_str!("../../kernel/src/mm/sections.rs");
    let boot = rust_body_without_comments(main, "boot_main");
    assert_eq!(boot.matches("check_entry_canary()").count(), 5);
    assert_ordered(&boot, &[
        "mm::vmm::capture_kernel_image()", "check_entry_canary()",
        "s.inside_image(image.0, image.1)", "graphics::init_boot_graphics()",
        "mm::pmm::install_bitmap(bitmap)", "check_entry_canary()",
        "exit_boot_services(", "AIOS_EBS_COMMITTED.store(true",
        "memory::install(final_db)", "check_entry_canary()",
        "mm::init(db)", "check_entry_canary()", "mm::vmm::init(top)",
    ]);
    assert_ordered(&boot, &["logger::init()", "check_entry_canary()", "mm::heap::init()"]);
    let after_load = boot.split("mm::vmm::load_cr3(ksp)").nth(1).unwrap();
    assert!(!after_load.contains("check_entry_canary") && !after_load.contains("canary_ok"));
    assert_ordered(&boot, &["reserve_range(image_base, image_pages)", "mm::vmm::init(top)", "arch::init_idt()", "mm::vmm::load_cr3(ksp)"]);
    let init = rust_body_without_comments(vmm, "init");
    assert_ordered(&init, &["enforce::enforce(frame.start)", "if !enforcement.ok()", "sections::kernel_sections()", "entry_stack::protect_tables(", "nx_enabled()", "Ok(frame.start)"]);
    assert!(init.contains("addr_of!(crate::arch::x86_64::idt::STUBS)"));
    assert!(init.contains("addr_of!(crate::arch::x86_64::smp::IRQ_STUBS)"));
    assert!(init.contains("enforce::executable_data_ranges"));
    assert!(rust_body_without_comments(enforce, "ok").contains("self.readonly.failed == 0"));
    assert!(rust_body_without_comments(enforce, "ok").contains("self.readonly.pages > 0"));
    assert!(rust_body_without_comments(sections, "verify").contains("entry_stack::layout()"));
    let protect = rust_body_without_comments(entry, "protect_tables");
    assert_ordered(&protect, &["!nx_enabled", "whole.overlaps", "let mut before", "vmm::protect_ranges(", "flags::KERNEL_RW", "outcome.pages != ENTRY_STACK_PAGES as u64", "outcome.skipped != 0", "outcome.failed != 0", "vmm::unmap_page(pml4, stack.guard)?", "verify_tables(pml4, stack)?", "vmm::walk(pml4, addr) != Some(old)"]);
    let verify = rust_body_without_comments(entry, "verify_tables");
    for needle in ["stack.guard).is_some()", "ENTRY_STACK_PAGES", "m.virt != addr", "m.phys != addr", "m.size != PAGE_BYTES", "!attrs.present()", "!attrs.writable()", "attrs.user()", "attrs.executable()"] { assert!(verify.contains(needle), "{needle}"); }
}

#[test]
fn bsp_handoff_uses_guarded_kernel_stack() {
    let main = include_str!("../../kernel/src/main.rs");
    let stack = include_str!("../../kernel/src/mm/stack.rs");
    let relocate = rust_body_without_comments(main, "relocate_bsp_stack");
    assert_ordered(&relocate, &["KernelStack::with_size(entry_stack::ENTRY_STACK_PAGES as u64)", "entry_stack::verify_tables(mm::kernel_pml4(), layout)", "let top = stack.top()", "core::mem::forget(stack)", "tail_jump_to_stack("]);
    assert!(!relocate.contains("alloc_frame_range"));
    assert!(stack.contains("MAX_REGISTERED >= crate::percpu::MAX_CPUS + 1"));
    let create = rust_body_without_comments(stack, "with_size");
    assert_ordered(&create, &["mm::alloc_frame_range(total)", "flags::KERNEL_RW", ".map_err(|_| \"stack: map failed\")?", "for page in 0..stack_pages", "vmm::invlpg(stack_start + page * crate::mm::PAGE_SIZE)", "fa.reserve_range(base, GUARD_PAGES)", "vmm::unmap_page(ksp, base)", "register(stack_start, stack_pages)"]);
}

#[test]
fn shm_admission_map_and_frame_return_keep_the_owner_charge() {
    let proc = include_str!("../../kernel/src/proc.rs");
    let shared = include_str!("../../kernel/src/mm/shared_channel.rs");
    let usage = rust_body_without_comments(proc, "proc_usage");
    assert!(usage.contains("shm_pages: p.shm_frames.pages"));
    assert!(usage.contains("pinned_pages: p.shm_frames.pinned_pages"));
    let create = rust_body_without_comments(proc, "create_shm_handle");
    assert_ordered(&create, &[
        "shm_model::validate_create(pages, flags)?",
        "let mut sg = lock_sched()",
        "let usage = proc_usage(p)",
        ".reserve(p.quotas, usage, pages, flags, free_pmm, headroom)",
        ".map_err(|e| e.as_str())?",
        "p.shm_regions_created =",
        "crate::mm::shared_channel::ShmCharge {",
        "generation: p.generation",
        "pinned: flags & shm_model::SHM_PINNED != 0",
        "crate::mm::shared_channel::create_with_owner_and_charge(",
        "Some(charge)",
    ]);
    // Create failures leave frame-credit ownership with the backing allocator.
    assert!(!create.contains("shm_frames.release("));
    assert!(!create.contains("shm_frames ="));
    let release = rust_body_without_comments(proc, "release_shm_charge");
    assert_ordered(&release, &[
        "let mut sg = lock_sched()",
        "p.generation == charge.generation && (p.present || p.retained)",
        "if owner {",
        "p.shm_frames.release(pages, charge.pinned)",
        "if p.retained && p.shm_frames.pages == 0",
        "p.retained = false",
    ]);
    let reap = rust_body_without_comments(proc, "reap");
    assert_ordered(&reap, &[
        "let outstanding = p.shm_frames.pages",
        "p.retained = outstanding != 0",
        "if outstanding == 0 {",
        "p.shm_frames = shm_model::ShmFrameUsage::EMPTY",
    ]);
    assert!(!reap.contains("shm_frames.release("));
    let retire = rust_body_without_comments(shared, "retire_frames");
    assert_ordered(&retire, &[
        "let freed = free_frames(phys, pages)", "if freed {",
        "if let Some(charge) = charge", "crate::proc::release_shm_charge(charge, pages)",
    ]);
    let refused = rust_body_without_comments(shared, "credit_refused_create");
    assert!(refused.contains("crate::proc::release_shm_charge(charge, pages)"));
    let map = rust_body_without_comments(proc, "map_shm_handle");
    assert_ordered(&map, &[
        "parse_prot(prot_bits).ok_or(\"invalid shm prot\")?",
        "let mut sg = lock_sched()", "current_pid_locked(&mut sg)",
        "p.handles.get(handle, crate::ipc::Rights::empty())?",
        "if !crate::mm::shm_model::rights_allow_prot(entry.rights.bits(), prot)",
        "return Err(\"insufficient rights\")", "if entry.kind !=",
        "entry.object_id", "pin_aspace_locked(&mut sg, pid)",
        "map_into_cr3_with_prot(region_id, pin.pml4(), hint, prot)",
    ]);
}

/// Hardware instructions cannot run on the host. Policy tests cover the
/// decisions; these assertions check the actual BSP allocation and MMIO wiring.
#[test]
fn bsp_stack_setup_and_apic_mapping_refuse_before_use() {
    let arch = include_str!("../../kernel/src/arch/x86_64/mod.rs");
    let smp = include_str!("../../kernel/src/arch/x86_64/smp.rs");
    let main = include_str!("../../kernel/src/main.rs");
    let gdt = rust_body_without_comments(arch, "init_gdt");
    let normalize = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    for (setter, reason) in [("set_ist1", "BspIst1"), ("set_ist2", "BspIst2")] {
        let arm = format!(
            "if let Some(bottom) = crate::mm::alloc_frame_range(BSP_IST_PAGES) {{ \
             tss.{setter}(bottom.start + BSP_IST_PAGES * crate::mm::PAGE_SIZE); \
             }} else {{ crate::halt_post_exit(boot_policy::Refusal::{reason}.message()); }}"
        );
        assert!(normalize(&gdt).contains(normalize(&arm).as_str()));
    }
    assert_ordered(&gdt, &[
        "asm!(\"cli\"", "if let Some(tss) = gdt.tss()", "Refusal::BspIst1.message()",
        "Refusal::BspIst2.message()", "Refusal::BspTss.message()", "gdt.load();",
    ]);
    assert!(normalize(&rust_body_without_comments(main, "halt_post_exit"))
        .contains("{ raw_boot_message(msg); graphics::paint_staged_fatal_refusal(msg); loop {} }"));
    let mapping = rust_body_without_comments(smp, "map_mmio");
    assert!(normalize(&mapping).contains(normalize(r#"
        let Some(end) = base.checked_add(0x2000).filter(|_| base != 0) else {
            refuse_boot(super::boot_policy::Refusal::ApicMapping.message());
        };
        if mm::vmm::map_identity(
            mm::kernel_pml4(), base, end,
            mm::vmm::flags::PRESENT | mm::vmm::flags::WRITABLE,
        ).is_err() {
            refuse_boot(super::boot_policy::Refusal::ApicMapping.message());
        }
    "#).as_str()));
    let boot = rust_body_without_comments(smp, "init");
    assert_ordered(&boot, &[
        "map_mmio(madt.lapic_base as u64);", "map_mmio(io.io_apic_address as u64);",
        "apic::set_lapic_base(", "apic::enable();", "apic::enable_spurious();",
        "let ist1 = crate::arch::x86_64::bsp_ist1();",
        "let ist2 = crate::arch::x86_64::bsp_ist2();",
        "if !super::boot_policy::interrupt_stacks_ready(ist1, ist2)",
        "refuse_boot(super::boot_policy::Refusal::BspStacks.message());",
        "asm!(\"sti\"", "if !setup_cpu(0, apic_ids[0])",
        "refuse_boot(super::boot_policy::Refusal::BspCpuSetup.message());",
        "apic::timer_calibrate()", "apic::timer_start(", "bsp_mark_online();",
        "let ist1 = crate::arch::x86_64::bsp_ist1();",
        "let ist2 = crate::arch::x86_64::bsp_ist2();",
        "if !super::boot_policy::interrupt_stacks_ready(ist1, ist2)",
        "refuse_boot(super::boot_policy::Refusal::BspStacks.message());",
        "if !verify_vector_map()", "asm!(\"sti\"",
    ]);
    assert!(normalize(&boot).contains(
        "if !setup_cpu(0, apic_ids[0]) { refuse_boot(super::boot_policy::Refusal::BspCpuSetup.message()); }"
    ));
    assert_eq!(boot.matches("interrupt_stacks_ready(ist1, ist2)").count(), 2);
    let refuse = rust_body_without_comments(smp, "refuse_boot");
    assert_ordered(&refuse, &[
        "asm!(\"cli\"", "super::serial::write_byte(byte)",
        "crate::graphics::paint_fatal_refusal_bytes(message)", "loop {", "asm!(\"hlt\"",
    ]);
}

#[test]
fn smp_waits_use_wrapping_elapsed_tsc_with_existing_fallbacks() {
    let smp = include_str!("../../kernel/src/arch/x86_64/smp.rs");
    let deadline = rust_body_without_comments(smp, "deadline_ms");
    assert_ordered(&deadline, &[
        "let hz = apic::tsc_hz();", "if hz == 0", "return None;",
        "super::boot_policy::TscDeadline::from_millis(apic::rdtsc(), hz, ms)",
    ]);
    let spin = rust_body_without_comments(smp, "spin_ms");
    assert!(spin.contains("while !deadline.expired(apic::rdtsc())"));
    assert!(spin.contains("None => io_delay((ms as u32).saturating_mul(20_000).max(1))"));
    let wait = rust_body_without_comments(smp, "wait_until");
    assert_ordered(&wait, &[
        "match deadline_ms(timeout_ms)", "if cond()", "return true;",
        "if deadline.expired(apic::rdtsc())", "return false;", "relax();", "None =>",
        "let budget =", "for _ in 0..budget", "if cond()", "return true;", "relax();",
    ]);
    assert!(!deadline.contains("saturating_add"));
    assert!(!spin.contains("apic::rdtsc() <") && !wait.contains("apic::rdtsc() >="));
}

#[test]
fn storage_probe_reserves_mount_before_exfat_open_and_publishes_without_readmission() {
    let source = include_str!("../../kernel/src/storage/fsprobe.rs");
    for name in ["gate", "open_exfat_rw"] {
        let body = rust_body_without_comments(source, name);
        assert_ordered(&body, &[
            "let mut mt = MountTable::new()",
            "mt.prepare_mount(&mount_path)",
            "Err(error) => {",
            "skip: mount refused:",
            if name == "gate" { "return;" } else { "return None;" },
            "BlockPortDevice::new(port)",
            "super::boot_alloc::try_box_construct(||",
            "aios_exfat::ExFatFilesystem::open(dev)",
            "reservation.publish(fs)",
        ]);
        assert_eq!(body.matches(".prepare_mount(").count(), 1);
        assert_eq!(body.matches("reservation.publish(fs)").count(), 1);
        assert!(!body.contains("mt.mount("));
    }
}

#[test]
fn xdata_admission_precedes_both_writable_opens_and_transfer_never_readmits() {
    let fileio = include_str!("../../kernel/src/fileio.rs");
    let probe = include_str!("../../kernel/src/storage/fsprobe.rs");
    let vfs = include_str!("../../storage/vfs/src/lib.rs");
    let wrapper = rust_body_without_comments(probe, "exfat_rw_gate");
    assert_ordered(&wrapper, &[
        r#"crate::fileio::add_mount_with("/xdata", ||"#,
        "exfat_rw_candidate(index, pci, port).ok_or(())",
        "writable exFAT mounted at /xdata",
        "exFAT RW gate PASSED",
    ]);
    let candidate = rust_body_without_comments(probe, "exfat_rw_candidate");
    assert_ordered(&candidate, &[
        r#"let transfer_point = path_or_skip!(index, "/data", None)"#,
        "open_exfat_rw(index, port)", "drop(mt)", "BlockPort::attach_on(pci)",
        "open_exfat_rw(index, port)", "mt.take(&transfer_point)",
    ]);
    assert_eq!(candidate.matches("open_exfat_rw(index, port)").count(), 2);
    assert!(!candidate.contains("crate::fileio::"));
    let admission = rust_body_without_comments(fileio, "add_mount_with_admission");
    assert_ordered(&admission, &[
        "PersistentMountLease::take()", "parse(point)",
        "prepare(lease.table(), &point)", "let fs = build()", "reservation.publish(fs)",
    ]);
    assert!(!admission.contains("FS.lock()"));
    let take = rust_body_without_comments(vfs, "take");
    assert!(take.contains("let key = point.as_display();"));
    assert!(!take.contains("to_string"));
    assert!(!take.contains("try_reserve"));
}


#[test]
fn ap_targets_pin_the_bsp_before_the_firmware_order_and_capacity_limit() {
    let smp = include_str!("../../kernel/src/arch/x86_64/smp.rs");
    let policy = include_str!("../../kernel/src/arch/x86_64/boot_policy.rs");
    let boot = rust_body_without_comments(smp, "init");
    assert_ordered(&boot, &[
        "let bsp_id = bsp_apic_id()", "super::boot_policy::apic_topology::<{ percpu::MAX_CPUS }>",
        "madt.lapics.iter().map(|entry| u32::from(entry.apic_id))",
        "if apic_count == 0", "percpu::set_apic_ids(&apic_ids[..apic_count])",
        "setup_cpu(0, apic_ids[0])", "for cpu in 1..total", "setup_cpu(cpu, apic_ids[cpu])",
    ]);
    let topology = rust_body_without_comments(policy, "apic_topology");
    assert_ordered(&topology, &[
        "if N == 0 || bsp >= 255", "return (ids, 0, 0)", "ids[0] = bsp",
        "for id in enabled", "if id >= 255 || ids[..count].contains(&id) || count == N",
        "continue;", "ids[count] = id",
    ]);
}

#[test]
fn unavailable_ap_trampoline_pages_allow_bsp_boot_without_low_memory_access() {
    let smp = include_str!("../../kernel/src/arch/x86_64/smp.rs");
    let trampoline = include_str!("../../kernel/src/arch/x86_64/ap_trampoline.rs");
    let normalize = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let admission = rust_body_without_comments(smp, "trampoline_pages_available");
    for required in ["ap_trampoline::PATCH_ADDR", "ap_trampoline::TRAMPOLINE_ADDR",
        "mm::identity_covers(page, 4096)", "super::boot_policy::low_page_available(",
        "db.entries().iter()", "desc.ty == uefi::boot::MemoryType::CONVENTIONAL"] {
        assert!(admission.contains(required), "missing actual page admission: {required}");
    }
    let boot = rust_body_without_comments(smp, "init");
    let boot = normalize(&boot);
    let begin = boot.find("if trampoline_available {").expect("admitted branch");
    let end = begin + boot[begin..].find("} else {").expect("unavailable branch");
    let admitted = &boot[begin..end];
    for call in ["ap_trampoline::set_control_state(", "ap_trampoline::install();"] {
        assert_eq!(boot.matches(call).count(), 1);
        assert!(admitted.contains(call), "low write must be inside admitted branch");
    }
    assert!(boot.contains("for cpu in 1..total { if !trampoline_available { stop_ap_bringup(cpu, total); break; } if !setup_cpu(cpu, apic_ids[cpu])"));
    assert_ordered(&boot, &["trampoline_pages_available(db)", "if trampoline_available {",
        "ap_trampoline::set_control_state(", "ap_trampoline::install();",
        "online_barrier(online_target)", "report_per_cpu(online_target)"]);
    let readback = rust_body_without_comments(trampoline, "control_state");
    assert_ordered(&readback, &["if !INSTALLED.load(", "return None;", "core::ptr::read_volatile("]);
    assert_ordered(&rust_body_without_comments(trampoline, "install"), &[
        "core::ptr::copy_nonoverlapping(", "core::ptr::write_volatile(", "INSTALLED.store(true,"]);
    assert!(normalize(&rust_body_without_comments(smp, "report_per_cpu"))
        .contains("if let Some((pcr0, pcr4, pefer)) = ap_trampoline::control_state() {"));
}

#[test]
fn a_failed_ap_launch_stops_patch_reuse_and_keeps_all_ap_storage_alive() {
    let smp = include_str!("../../kernel/src/arch/x86_64/smp.rs");
    let normalize = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let boot = normalize(&rust_body_without_comments(smp, "init"));
    assert!(boot.contains("if !launch_ap(cpu) { stop_ap_bringup(cpu, total); break; }"));
    assert_ordered(&boot, &["if !launch_ap(cpu)", "online_barrier(online_target)",
        "report_per_cpu(online_target)"]);
    let stop = normalize(&rust_body_without_comments(smp, "stop_ap_bringup"));
    assert_eq!(stop, "{ for cpu in first..total { percpu::cpu_slot(cpu).mark_launch_failed(); super::fpu::cancel_ap_probe(cpu); } }");
    let setup = rust_body_without_comments(smp, "setup_cpu");
    assert!(setup.contains("core::mem::forget(k)"));
    assert!(!boot.contains("release(") && !stop.contains("free("));
}


#[test]
fn bsp_acceptance_requires_patch_progress_and_a_successful_fpu_probe() {
    let smp = include_str!("../../kernel/src/arch/x86_64/smp.rs");
    let normalize = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let boot = normalize(&rust_body_without_comments(smp, "init"));
    assert!(boot.contains("if !launch_ap(cpu) { stop_ap_bringup(cpu, total); break; }"));
    assert!(boot.contains("if !probe_ok { stop_ap_bringup(cpu, total); break; }"));
    assert_eq!(boot.matches("accept_launch()").count(), 1);
    assert_ordered(&boot, &["if !launch_ap(cpu)", "super::fpu::ap_probe_state(cpu)",
        "if !probe_ok", "if !percpu::cpu_slot(cpu).accept_launch()",
        "online_target += 1", "online_barrier(online_target)"]);
    assert!(boot.contains("if !percpu::cpu_slot(cpu).accept_launch() { stop_ap_bringup(cpu, total); break; }"));
    let stop = normalize(&rust_body_without_comments(smp, "stop_ap_bringup"));
    assert_ordered(&stop, &["mark_launch_failed()", "super::fpu::cancel_ap_probe(cpu)"]);
    let setup = normalize(&rust_body_without_comments(smp, "setup_cpu"));
    assert_ordered(&setup, &["state() != percpu::CpuState::Offline", "return false",
        "mm::stack::KernelStack::with_size", "core::mem::forget(k)", "cl.mark_starting()"]);
    let bsp = normalize(&rust_body_without_comments(smp, "bsp_mark_online"));
    assert_ordered(&bsp, &["cl.accept_launch() && cl.claim_online()", "if !claimed",
        "refuse_boot(", "ONLINE.fetch_add("]);
}

#[test]
fn ap_counters_and_parking_cannot_bypass_the_bsp_launch_decision() {
    let smp = include_str!("../../kernel/src/arch/x86_64/smp.rs");
    let percpu = include_str!("../../kernel/src/percpu/mod.rs");
    let bringup = include_str!("../../kernel/src/percpu/bringup.rs");
    let normalize = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let ap = normalize(&rust_body_without_comments(smp, "ap_main"));
    assert_ordered(&ap, &["if !super::fpu::init_ap(cpu)", "let _ = wait_until(",
        "state() != percpu::CpuState::Starting", "AP_BARRIER_WAIT_MS",
        "if !percpu::cpu_slot(cpu).finish_launch_wait()",
        "let cl = percpu::cpu_slot_mut(cpu)", "let claimed = cl.claim_online()",
        "if !claimed", "ONLINE.fetch_add(", "BARRIER_ARRIVED.fetch_add(", "if !cl.mark_parked()"]);
    assert!(!ap.contains("accept_launch()"), "an AP cannot accept its own launch");
    assert!(!ap.contains("mark_launch_failed()"), "no stale wait sample may revoke acceptance");
    assert!(ap.contains("if !percpu::cpu_slot(cpu).finish_launch_wait() { emit_ap_halt_reason(cpu, super::boot_policy::ApHaltReason::LaunchWait); loop { unsafe { asm!(\"cli; hlt\", options(nomem, nostack)) }; } }"));
    assert!(ap.contains("if !claimed { emit_ap_halt_reason(cpu, super::boot_policy::ApHaltReason::ClaimOnline); loop { unsafe { asm!(\"cli; hlt\", options(nomem, nostack)) }; } }"));
    let decision = normalize(&rust_body_without_comments(bringup, "finish_launch_wait"));
    assert_ordered(&decision, &["compare_exchange(", "CpuState::Starting as u8", "CpuState::Failed as u8",
        "Ok(_) => false", "Err(winner) => CpuState::from_u8(winner) == CpuState::Accepted"]);
    assert!(normalize(&rust_body_without_comments(percpu, "is_online")).contains("self.state.is_online()"));
    for method in ["mark_starting", "accept_launch", "finish_launch_wait", "claim_online", "mark_parked", "claim_scheduling", "mark_launch_failed"] {
        assert!(rust_body_without_comments(percpu, method).contains(&format!("self.state.{method}()")));
    }
}


/// A desktop start can reap the short-lived projector after the prompt is
/// visible. Only a *recorded* success may skip the framebuffer copy. Check
/// the actual kernel wiring, including where each logging path delivers.
#[test]
fn routine_reclaim_keeps_serial_evidence_without_overwriting_the_desktop_prompt() {
    let rt = include_str!("../../kernel/src/mm/shootdown_rt.rs");
    let logger = include_str!("../../kernel/src/logger.rs");
    let wm = include_str!("../../kernel/src/desktop/wm.rs");
    let body = |source: &str, name: &str| {
        rust_body_without_comments(source, name).split_whitespace().collect::<Vec<_>>().join(" ")
    };
    let caller = body(rt, "unmap_reclaim");
    let finish = "finish_reclaim(pid, range, phys, pages)";
    assert_ordered(&caller, &[
        "RecAction::FinishOnly =>", finish, "RecAction::UnmapThenFinish",
        "unmap_original_leaves(", "if already_freed {", "return Ok(());", finish,
    ]);
    let reclaim = body(rt, "finish_reclaim");
    let route = r#"if recorded && crate::desktop::wm::compositor_installed() { log::info!("{line}"); } else { crate::kprintln!("{line}"); }"#;
    assert_ordered(&reclaim, &[
        "let freed = crate::mm::with(|fa| fa.free(phys, pages));",
        "if !freed {", "crate::kprintln!(", "unmap-reclaim RETAINED", "return Err(",
        "let recorded = with_recs(|| release_busy_to(pid, range.start, pages, phys, 2));",
        "let report = |line:", route, "report(format_args!(", "unmap-reclaim FREED",
        r#"if recorded { "freed" } else { "missing" }"#, "Ok(())",
        "Outcome::Incomplete", "crate::kprintln!(", "unmap-reclaim RETAINED",
    ]);
    assert_eq!(reclaim.matches("unmap-reclaim FREED").count(), 1);
    assert_eq!(reclaim.matches("log::info!").count(), 1);
    assert!(body(wm, "compositor_installed").contains("INSTALLED.load(Ordering::Acquire)"));

    let info = body(logger, "log");
    let serial = body(logger, "emit_bytes");
    assert!(info.contains("emit_bytes(&raw[..n]);"));
    assert!(serial.contains("serial::pump(bytes);"));
    assert!(!info.contains("mirror::") && !serial.contains("mirror::"));
    assert!(body(logger, "_print").contains("print_with_admission(args, terminal::Admission::Ordinary)"));
    assert_ordered(&body(logger, "print_with_admission"), &[
        "serial::pump(&raw[..n]);", "mirror::write_bytes(&raw[..n]);",
    ]);
}

#[test]
fn kernel_fatal_exceptions_use_terminal_console_admission_before_the_optional_raster() {
    let idt = include_str!("../../kernel/src/arch/x86_64/idt.rs");
    let logger = include_str!("../../kernel/src/logger.rs");
    let terminal = include_str!("../../kernel/src/logger_terminal.rs");
    let panic = include_str!("../../kernel/src/panic.rs");
    let body = rust_body_without_comments(idt, "generic_exception_handler");
    let (recoverable, fatal) = body.split_once("let apic_id = if").expect("fatal branch");
    assert!(!recoverable.contains("emit_fatal("));
    assert_eq!(fatal.matches("crate::logger::emit_fatal(format_args!(").count(), 2);
    assert!(!fatal.contains("kprintln!"));
    assert_ordered(fatal, &["emit_fatal(format_args!(", "paint_fatal_exception(",
        "} else {", "emit_fatal(format_args!(", "paint_fatal_exception(", "loop {"]);
    assert!(!logger.contains("PANICKING") && !logger.contains("mark_panicking"),
        "takeover permission cannot escape this print invocation");
    assert!(rust_body_without_comments(logger, "emit_fatal")
        .contains("print_with_admission(args, terminal::Admission::Fatal)"));
    assert!(rust_body_without_comments(logger, "_print")
        .contains("print_with_admission(args, terminal::Admission::Ordinary)"));
    assert!(rust_body_without_comments(logger, "emit_bytes")
        .contains("lock_console(terminal::Admission::Ordinary)"));
    let print = rust_body_without_comments(logger, "print_with_admission");
    assert_ordered(&print, &["format_line(", "lock_console(admission)",
        "if !guard.silent", "serial::pump(", "mirror::write_bytes("]);
    let lock = rust_body_without_comments(logger, "lock_console");
    assert_ordered(&lock, &["spins >= CONSOLE_LOCK_SPINS",
        "terminal::claim_after_timeout(admission, &CONSOLE_OWNER, token)",
        "restore_flags(flags)", "CONSOLE_DROPS.fetch_add("]);
    assert_ordered(&rust_body_without_comments(terminal, "claim_after_timeout"),
        &["if !matches!(admission, Admission::Fatal)", "return false", "owner.swap(token, Ordering::AcqRel)"]);
    assert_ordered(&rust_body_without_comments(panic, "panic"),
        &["logger::emit_fatal_bytes(", "pre_exit_panic(", "paint_fatal_refusal_bytes(", "loop {"]);
    assert!(rust_body_without_comments(logger, "emit_fatal_bytes")
        .contains("lock_console(terminal::Admission::Fatal)"));
}

#[test]
fn ap_fpu_init_failure_emits_distinct_reason_before_halt() {
    let smp = include_str!("../../kernel/src/arch/x86_64/smp.rs");
    let normalize = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let ap = normalize(&rust_body_without_comments(smp, "ap_main"));
    let branch = "if !super::fpu::init_ap(cpu) { \
        emit_ap_halt_reason(cpu, super::boot_policy::ApHaltReason::FpuInit); \
        loop { unsafe { asm!(\"cli; hlt\", options(nomem, nostack)) }; } }";
    assert!(
        ap.contains(branch),
        "fpu::init_ap failure must emit ApHaltReason::FpuInit immediately before halting"
    );
}

#[test]
fn ap_launch_wait_rejection_emits_distinct_reason_before_halt() {
    let smp = include_str!("../../kernel/src/arch/x86_64/smp.rs");
    let normalize = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let ap = normalize(&rust_body_without_comments(smp, "ap_main"));
    let branch = "if !percpu::cpu_slot(cpu).finish_launch_wait() { \
        emit_ap_halt_reason(cpu, super::boot_policy::ApHaltReason::LaunchWait); \
        loop { unsafe { asm!(\"cli; hlt\", options(nomem, nostack)) }; } }";
    assert!(
        ap.contains(branch),
        "finish_launch_wait rejection must emit ApHaltReason::LaunchWait immediately before halting"
    );
}

#[test]
fn ap_claim_online_failure_emits_distinct_reason_before_halt() {
    let smp = include_str!("../../kernel/src/arch/x86_64/smp.rs");
    let normalize = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let ap = normalize(&rust_body_without_comments(smp, "ap_main"));
    let branch = "if !claimed { \
        emit_ap_halt_reason(cpu, super::boot_policy::ApHaltReason::ClaimOnline); \
        loop { unsafe { asm!(\"cli; hlt\", options(nomem, nostack)) }; } }";
    assert!(
        ap.contains(branch),
        "claim_online failure must emit ApHaltReason::ClaimOnline immediately before halting"
    );
}

#[test]
fn ap_mark_parked_failure_emits_distinct_reason_before_halt() {
    let smp = include_str!("../../kernel/src/arch/x86_64/smp.rs");
    let normalize = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let ap = normalize(&rust_body_without_comments(smp, "ap_main"));
    let branch = "if !cl.mark_parked() { \
        emit_ap_halt_reason(cpu, super::boot_policy::ApHaltReason::MarkParked); \
        loop { unsafe { asm!(\"cli; hlt\", options(nomem, nostack)) }; } }";
    assert!(
        ap.contains(branch),
        "mark_parked failure must emit ApHaltReason::MarkParked immediately before halting"
    );
}

#[test]
fn ap_halt_reason_uses_per_cpu_latch_and_non_waiting_console_try_lock() {
    let smp = include_str!("../../kernel/src/arch/x86_64/smp.rs");
    let logger = include_str!("../../kernel/src/logger.rs");
    let policy = include_str!("../../kernel/src/arch/x86_64/boot_policy.rs");
    let percpu = include_str!("../../kernel/src/percpu/mod.rs");
    let normalize = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");

    let ap = normalize(&rust_body_without_comments(smp, "ap_main"));
    let variants = [
        "super::boot_policy::ApHaltReason::FpuInit",
        "super::boot_policy::ApHaltReason::LaunchWait",
        "super::boot_policy::ApHaltReason::ClaimOnline",
        "super::boot_policy::ApHaltReason::MarkParked",
    ];
    assert_ordered(&ap, &variants);
    for variant in variants {
        assert_eq!(
            ap.matches(variant).count(),
            1,
            "each AP halt reason must belong to one site: {variant}"
        );
    }

    let emitter = normalize(&rust_body_without_comments(smp, "emit_ap_halt_reason"));
    assert_ordered(&emitter, &[
        "AP_HALT_LATCHES.get(cpu)",
        "latch.record(reason)",
        "if !latch.has_pending()",
        "crate::logger::try_emit_locked_with::<{ super::boot_policy::AP_HALT_REASON_CAP }>(",
        "percpu::slot_token(cpu)",
        "latch.claim_and_format(buf, cpu)",
    ]);
    for forbidden in [
        "write_byte_raw_bounded", "serial::write_byte", "serial::write_str", "serial::pump",
        "kprintln!", "info!", "warn!", "error!", "format!",
        "alloc", "Vec", "String", "Box", "graphics::",
        "panic!", "unwrap", "expect", "unsafe",
    ] {
        assert!(!emitter.contains(forbidden), "emit_ap_halt_reason must not use {forbidden}");
    }

    let try_lock = normalize(&rust_body_without_comments(logger, "try_emit_locked_with"));
    assert_ordered(&try_lock, &[
        "if owner == 0 { return false; }",
        "flags_and_cli()",
        "CONSOLE_OWNER .compare_exchange(0, owner, Ordering::AcqRel, Ordering::Acquire)",
        "restore_flags(flags);",
        "return false;",
        "let guard = ConsoleGuard { release: Some(owner), flags, silent: false, };",
        "let len = build(&mut buf).min(N);",
        "crate::arch::x86_64::serial::pump(&buf[..len]);",
        "drop(guard);",
    ]);
    for forbidden in [
        "loop", "while", "spin_loop", "claim_after_timeout",
        "console_held_here", "write_byte_raw_bounded", "lock_console",
        "alloc", "Vec", "String", "Box", "panic!", "unwrap", "expect", "unsafe",
    ] {
        assert!(!try_lock.contains(forbidden), "try_emit_locked_with must not use {forbidden}");
    }

    let formatter = normalize(&rust_body_without_comments(policy, "format_ap_halt_reason"));
    let claim = normalize(&rust_body_without_comments(policy, "claim_for_print"));
    let token = normalize(&rust_body_without_comments(percpu, "slot_token"));
    assert_ordered(&claim, &["Self::PRINTED_BIT", "compare_exchange(", "current | Self::PRINTED_BIT"]);
    assert!(token.contains("CPUS[slot_index(cpu_id)].0.get() as u64"));
    for (name, body) in [
        ("boot_policy::format_ap_halt_reason", formatter.as_str()),
        ("boot_policy::claim_for_print", claim.as_str()),
        ("percpu::slot_token", token.as_str()),
    ] {
        for forbidden in ["alloc", "Vec", "String", "Box", "format!", "panic!", "unwrap", "expect", "unsafe"] {
            assert!(!body.contains(forbidden), "{name} must not use {forbidden}");
        }
    }
}

#[test]
fn bsp_drains_latched_ap_halt_reasons_under_console_lock_at_summary_and_pre_desktop() {
    let smp = include_str!("../../kernel/src/arch/x86_64/smp.rs");
    let main_src = include_str!("../../kernel/src/main.rs");
    let logger = include_str!("../../kernel/src/logger.rs");
    let input = include_str!("../../kernel/src/input/mod.rs");
    let shell = include_str!("../../kernel/src/shell.rs");
    let policy = include_str!("../../kernel/src/arch/x86_64/boot_policy.rs");
    let normalize = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");

    let report = normalize(&rust_body_without_comments(smp, "report_latched_ap_halts"));
    assert_ordered(&report, &[
        "super::boot_policy::drain_ap_halt_latches(&AP_HALT_LATCHES, |claim|",
        "crate::logger::emit_locked_with::<{ super::boot_policy::AP_HALT_REASON_CAP }>(|buf|",
        "claim.claim_and_format(buf)",
    ]);
    assert!(
        !report.contains("emit_bytes") && !report.contains("write_byte_raw_bounded"),
        "BSP drain must claim inside emit_locked_with, never before acquiring the lock or via raw UART"
    );

    let locked = normalize(&rust_body_without_comments(logger, "emit_locked_with"));
    assert_ordered(&locked, &[
        "let guard = lock_console(terminal::Admission::Ordinary);",
        "if guard.silent { return false; }",
        "let len = build(&mut buf).min(N);",
        "crate::arch::x86_64::serial::pump(&buf[..len]);",
        "drop(guard);",
    ]);
    for forbidden in ["write_byte_raw_bounded", "claim_after_timeout", "alloc", "panic!", "unsafe"] {
        assert!(!locked.contains(forbidden), "emit_locked_with must not use {forbidden}");
    }

    let drain = normalize(&rust_body_without_comments(policy, "drain_ap_halt_latches"));
    assert_ordered(&drain, &[
        "latches.iter().enumerate().skip(1)",
        "if !latch.has_pending()",
        "if !emit_locked(ApHaltClaim { latch, cpu })",
        "break;",
    ]);
    assert!(
        !drain.contains("claim_for_print") && !drain.contains("claim_and_format"),
        "drain_ap_halt_latches must not mark a latch printed before emit_locked acquires the console"
    );

    let init = normalize(&rust_body_without_comments(smp, "init"));
    assert_ordered(&init, &[
        "report_per_cpu(online_target)",
        "[SMP] stage3: per-CPU state, AP parking and exactly-once init",
        "report_latched_ap_halts();",
        "let arm = apic::timer_arm_snapshot();",
        "[TEST:PASS] smp cpus=",
    ]);

    let tail = normalize(&rust_body_without_comments(main_src, "boot_tail"));
    assert_ordered(&tail, &[
        "arch::x86_64::smp::init(db);",
        "arch::x86_64::smp::report_latched_ap_halts();",
        "if !desktop::session::boot()",
    ]);

    // Post-desktop periodic BSP drain for late APs whose try-lock was refused.
    let fb_service = normalize(&rust_body_without_comments(input, "fb_service"));
    assert!(
        fb_service.contains("crate::arch::x86_64::smp::report_latched_ap_halts();"),
        "input::fb_service must drain late AP halt latches on the periodic BSP loop"
    );
    let read_line = normalize(&rust_body_without_comments(shell, "read_line"));
    assert!(
        read_line.contains("crate::input::fb_service();"),
        "shell::read_line must keep invoking input::fb_service"
    );
}

/// A25-498: `#DF` must have a dedicated IST3 stack allocated before the boot
/// IDT installs vector 8, so a stack overflow or `#DF` between `arch::init_idt`
/// and `smp::setup_shared_idt` reaches the fatal handler instead of silently
/// triple-faulting, while leaving post-`setup_shared_idt` and other stacks
/// unchanged.
#[test]
fn boot_early_df_ist_allocates_before_gate_and_routes_to_fatal_path() {
    let idt = include_str!("../../kernel/src/arch/x86_64/idt.rs");
    let arch = include_str!("../../kernel/src/arch/x86_64/mod.rs");
    let smp = include_str!("../../kernel/src/arch/x86_64/smp.rs");
    let main_src = include_str!("../../kernel/src/main.rs");
    let normalize = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");

    assert!(
        idt.contains("pub const DOUBLE_FAULT_VECTOR: u8 = 8;"),
        "idt.rs must name #DF vector 8"
    );
    assert!(
        idt.contains("pub const DOUBLE_FAULT_IST: u8 = 3;"),
        "idt.rs must reserve dedicated IST3 for early #DF"
    );
    assert_eq!(
        normalize(&rust_body_without_comments(idt, "set_boot_exception")),
        normalize(r#"{
            if vector == DOUBLE_FAULT_VECTOR {
                self.set_interrupt_ist(vector as usize, handler, selector, DOUBLE_FAULT_IST);
            } else {
                self.set_trap(vector as usize, handler, selector);
            }
        }"#),
        "early boot IDT must route only #DF onto DOUBLE_FAULT_IST (interrupt gate) and keep other vectors as trap gates"
    );
    assert!(
        normalize(&rust_body_without_comments(idt, "set_interrupt_ist"))
            .contains("IdtEntry::interrupt_gate(selector, handler, ist)"),
        "set_interrupt_ist must build an interrupt gate with the requested IST"
    );
    assert!(
        normalize(&rust_body_without_comments(idt, "interrupt_gate"))
            .contains("ist, type_attr: 0x8E,"),
        "interrupt_gate must encode type_attr 0x8E (IF cleared) and preserve IST"
    );
    assert!(
        normalize(&rust_body_without_comments(idt, "set_trap"))
            .contains("IdtEntry::trap_gate(selector, handler, 0)"),
        "set_trap must keep non-#DF early gates on IST=0"
    );
    assert!(
        normalize(&rust_body_without_comments(idt, "exception_has_error_code"))
            .contains("matches!(vector, 8 |"),
        "#DF (vector 8) pushes a hardware error code and must not push a synthetic one"
    );
    assert!(
        normalize(&rust_body_without_comments(arch, "bsp_ist3")).contains(".map(|t| t.ist3)"),
        "bsp_ist3 must read the boot TSS ist3 slot"
    );

    assert!(
        arch.contains("const BSP_DF_IST_PAGES: u64 = 4;"),
        "early #DF IST3 stack must be sized to 4 pages (16 KiB)"
    );
    let gdt = rust_body_without_comments(arch, "init_gdt");
    assert!(
        gdt.contains("const BSP_IST_PAGES: u64 = 2;"),
        "existing BSP IST1/IST2 stack size must remain unchanged in this patch"
    );
    assert!(
        normalize(&gdt).contains(normalize(r#"
            if let Some(top) = crate::mm::alloc_frame_range(BSP_DF_IST_PAGES)
                .and_then(|bottom| {
                    bottom.start.checked_add(BSP_DF_IST_PAGES * crate::mm::PAGE_SIZE)
                })
                .filter(|&top| top != 0)
            {
                tss.ist3 = top;
            } else {
                crate::halt_post_exit(BSP_DF_IST_REFUSAL);
            }
        "#).as_str()),
        "init_gdt must allocate IST3 through mm::alloc_frame_range with overflow/zero refusal before use"
    );
    assert_ordered(
        &gdt,
        &[
            "asm!(\"cli\"",
            "tss.set_ist1(",
            "tss.set_ist2(",
            "crate::mm::alloc_frame_range(BSP_DF_IST_PAGES)",
            "tss.ist3 = top;",
            "crate::halt_post_exit(BSP_DF_IST_REFUSAL);",
            "gdt.load();",
        ],
    );

    let init_idt = rust_body_without_comments(arch, "init_idt");
    assert!(
        !init_idt.contains(".set_trap("),
        "init_idt must not hardcode set_trap (IST=0) for all 32 vectors"
    );
    assert_ordered(
        &init_idt,
        &[
            "asm!(\"cli\"",
            "if bsp_ist3() == 0 {",
            "crate::halt_post_exit(BSP_DF_IST_REFUSAL);",
            "for vector in 0..32u8",
            "set_boot_exception(",
            "Self::load_idt(base, limit);",
        ],
    );

    let boot = rust_body_without_comments(main_src, "boot_main");
    assert_ordered(
        &boot,
        &[
            "arch::init_gdt(stack_top);",
            "arch::init_idt();",
            "mm::vmm::load_cr3(ksp)",
            "relocate_bsp_stack(db)",
        ],
    );

    let handler = rust_body_without_comments(idt, "generic_exception_handler");
    assert_ordered(
        &handler,
        &[
            "let apic_id = if crate::arch::x86_64::apic::is_initialized()",
            "if vector == 14",
            "} else {",
            "crate::logger::emit_fatal(format_args!(",
            "crate::graphics::paint_fatal_exception(",
            "loop {",
        ],
    );

    let shared_idt = rust_body_without_comments(smp, "setup_shared_idt");
    assert!(
        normalize(&shared_idt).contains(
            "set_interrupt_ist( vector as usize, stub_addr, gdt::KERNEL_CS, 2, )"
        ),
        "post-setup_shared_idt exception IST2 routing must remain unchanged"
    );
    assert!(
        !smp.contains("DOUBLE_FAULT_IST") && !smp.contains("ist3"),
        "smp.rs must stay untouched by the early boot #DF IST3 change"
    );
}

#[test]
fn bar_unmap_validates_with_identity_covers_and_serializes_walks() {
    let pci = include_str!("../../kernel/src/hardware/pci.rs");
    let body = rust_body_without_comments(pci, "unmap_bar");
    assert_ordered(
        &body,
        &[
            "let map_guard = BAR_MAP_LOCK.lock();",
            "for i in 0..pages {",
            "let va = vbase + i * crate::mm::PAGE_SIZE;",
            "if !bar_walk_is_trustworthy(cr3, va) {",
            "all_unmapped = false;",
            "break;",
            "let _ = crate::mm::vmm::unmap_page(cr3, va);",
            "if !bar_walk_is_trustworthy(cr3, va) {",
            "all_unmapped = false;",
            "break;",
            "if crate::mm::vmm::walk(cr3, va).is_some() {",
            "all_unmapped = false;",
            "drop(map_guard);",
        ],
    );
    assert_eq!(body.matches("unmap_page(").count(), 1);
    assert_eq!(body.matches("break;").count(), 2);
    assert!(!body.contains(".is_err()"));

    let remap = rust_body_without_comments(pci, "remap_bar");
    assert_ordered(
        &remap,
        &[
            "let _map_guard = BAR_MAP_LOCK.lock();",
            "crate::mm::vmm::map_page(",
        ],
    );

    let trust = rust_body_without_comments(pci, "bar_walk_is_trustworthy");
    assert_ordered(
        &trust,
        &[
            "walk_is_trustworthy(",
            "[pml4_index(va), pdpt_index(va), pd_index(va), pt_index(va)]",
            "crate::mm::mem_top()",
            "crate::mm::identity_covers",
            "read_entry",
        ],
    );
    assert!(!trust.contains("unsafe"));
}

#[test]
fn bar_unmap_quarantines_the_whole_range_before_free_list_reuse() {
    let pci = include_str!("../../kernel/src/hardware/pci.rs");
    let body = rust_body_without_comments(pci, "unmap_bar");
    let tail = body.split_once("if !all_unmapped {").unwrap().1;
    let wrapped = format!("fn quarantine() {{{tail}");
    let quarantine = rust_body_without_comments(&wrapped, "quarantine");
    assert!(quarantine.contains("return;"));
    assert!(!quarantine.contains("release_mmio_va"));
    assert!(!quarantine.contains("MMIO_FREE"));
    assert_eq!(body.matches("release_mmio_va(").count(), 1);
    assert_ordered(
        &body,
        &[
            "drop(map_guard);",
            "if !all_unmapped {",
            "return;",
            "release_mmio_va(vbase, map_size);",
        ],
    );
}

#[test]
fn bar_unmap_quarantine_refusal_is_named_and_reported_once() {
    let pci = include_str!("../../kernel/src/hardware/pci.rs");
    assert!(pci.contains(concat!(
        "static BAR_UNMAP_REFUSAL_REPORTED: core::sync::atomic::AtomicBool =\n",
        "    core::sync::atomic::AtomicBool::new(false);",
    )));
    let body = rust_body_without_comments(pci, "unmap_bar");
    assert_ordered(
        &body,
        &[
            "drop(map_guard);",
            "if !all_unmapped {",
            "if !BAR_UNMAP_REFUSAL_REPORTED.swap(true, core::sync::atomic::Ordering::Relaxed) {",
            "crate::kprintln!(",
            "[PCI] BAR-UNMAP-REFUSED: VA range quarantined",
            "return;",
        ],
    );
    assert_eq!(body.matches("BAR_UNMAP_REFUSAL_REPORTED.swap(").count(), 1);
    assert_eq!(body.matches("BAR-UNMAP-REFUSED").count(), 1);
    assert_eq!(body.matches("unsafe").count(), 1, "only the existing CR3 read");
}
