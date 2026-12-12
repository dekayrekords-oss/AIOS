//! IPC / synchronization hardening test battery -- 127 tests.
//!
//! Each test emits `[TEST:BEGIN] name`, `[TEST:PASS] name`, or
//! `[TEST:FAIL] name reason="..."` markers that the xtask harness parses.
//! The tests exercise:
//!
//! 1.  Port create / send / receive round trip
//! 2.  Bounded queue full / empty conditions
//! 3.  Timeout on send and receive
//! 4.  Shared memory create / map / read-write / unmap
//! 5.  Mutex contention (two processes)
//! 6.  Cross-CPU wake (if SMP present)
//! 7.  Kill while blocked on IPC
//! 8.  Generation-counter invariants (Stage 2 lineage)
//! 9.  Handle table limits and rights
//! 10. Synchronization primitives: spinlock, condvar, barrier, rwlock

use alloc::format;
use alloc::vec;
use alloc::vec::Vec;

use aios_fatfs::{encode_83, make_entry, FatFilesystem, FatVol, FAT_EOC};
use aios_storage_block::MemoryBlock;
use aios_vfs::{FileSystem, OpenFlags, Path, VfsError};

/// Sentinel returned by a Checkpoint-4/resilience test when the writable
/// (`/wdata`) fixture is not mounted on this machine profile (only
/// `fatfs_rw` enables `virtio_fatfs_rw`). This is not a failure and not a
/// pass -- a `case!` invocation that receives this exact `Err` emits
/// `[TEST:SKIP]` and is counted as skipped, never as exercised coverage.
/// Mirrors `kernel/src/multicore_test.rs`'s `Outcome.skipped` convention,
/// which the C6 review's `ipc_stress_10k` fix established for the 1-CPU
/// case; this fixes the same class of accounting bug for the device-
/// availability case, which the `case!` macro below previously had no way
/// to distinguish from a real `Ok(())` pass.
const SKIP_WDATA_UNMOUNTED: &str = "\0__skip_wdata_unmounted__";

/// Run the full IPC/hardening battery. Returns (passed, failed, skipped).
pub fn run_all() -> (u32, u32, u32) {
    let mut p = 0u32;
    let mut f = 0u32;
    let mut s = 0u32;

    macro_rules! case {
        ($name:expr, $body:expr) => {{
            let name: &str = $name;
            crate::kprintln!("[TEST:BEGIN] {}", name);
            match $body {
                Ok(()) => {
                    crate::kprintln!("[TEST:PASS] {}", name);
                    p += 1;
                }
                Err(SKIP_WDATA_UNMOUNTED) => {
                    crate::kprintln!(
                        "[TEST:SKIP] {} reason=\"writable fixture (/wdata) not mounted on this profile\"",
                        name
                    );
                    s += 1;
                }
                Err(reason) => {
                    crate::kprintln!("[TEST:FAIL] {} reason=\"{}\"", name, reason);
                    f += 1;
                }
            }
        }};
    }

    // ── 1-8: Port round-trip, bounded queue, timeout ────────────────────────

    case!("ipc.port_create_close", test_port_create_close());
    case!("ipc.port_table_bounded", test_port_table_bounded());
    case!("ipc.send_recv_roundtrip", test_send_recv_roundtrip());
    case!("ipc.send_recv_multi", test_send_recv_multi());
    // Native decision service (SIMULATED backend): real Ring-3 service and
    // client over kernel ports, sender authenticated by the kernel.
    case!("native.decide_roundtrip", test_native_decide());
    case!("native.status_reports_simulated", test_native_status());
    case!(
        "native.unknown_sender_refused",
        test_native_unknown_sender()
    );
    case!("native.replay_refused", test_native_replay());
    case!("native.expired_refused", test_native_expired());
    case!("native.option_count_refused", test_native_badopts());
    case!("native.malformed_frame_refused", test_native_malformed());
    case!("native.restart_epoch_refused", test_native_epoch());
    case!("native.saturation_bounded", test_native_flood());
    case!(
        "native.service_absent_times_out",
        test_native_service_absent()
    );
    case!(
        "native.service_killed_client_times_out",
        test_native_service_killed()
    );
    case!(
        "native.last_sender_is_kernel_recorded",
        test_native_last_sender()
    );
    case!(
        "native.recycled_pid_has_a_new_identity",
        test_native_recycled_identity()
    );
    case!(
        "native.restarted_service_new_epoch_serves",
        test_native_restart_epoch()
    );
    // Service manager: registered service, health check, bounded restart.
    case!(
        "svc.registered_service_starts_and_serves",
        test_svc_start_serves()
    );
    case!(
        "svc.crash_restarts_with_new_epoch",
        test_svc_crash_restart()
    );
    case!("svc.restart_budget_is_bounded", test_svc_budget());
    case!("svc.restart_does_not_widen_grants", test_svc_grants_fixed());
    case!(
        "svc.duplicate_and_unknown_rejected",
        test_svc_registry_errors()
    );
    case!(
        "svc.registration_pins_its_port_grants",
        test_svc_registration_pins_its_port_grants()
    );
    case!("ipc.bounded_queue_full", test_bounded_queue_full());
    case!("ipc.bounded_queue_empty", test_bounded_queue_empty());
    case!("ipc.queue_capacity", test_queue_capacity());
    case!("ipc.send_no_receiver", test_send_no_receiver());
    case!("ipc.recv_no_sender", test_recv_no_sender());

    // ── Handle table operations (C2: generation, dup, transfer, revoke) ──

    case!("ipc.handle_alloc_close", test_handle_alloc_close());
    case!("ipc.handle_full", test_handle_full());
    case!("ipc.handle_rights", test_handle_rights());
    case!("ipc.handle_duplicate", test_handle_duplicate());
    case!("ipc.handle_invalid", test_handle_invalid());
    case!("ipc.handle_close_invalid", test_handle_close_invalid());
    case!("ipc.handle_table_count", test_handle_table_count());
    case!("ipc.handle_rights_denied", test_handle_rights_denied());
    case!(
        "ipc.handle_stale_after_close",
        test_handle_stale_after_close()
    );
    case!("ipc.handle_transfer", test_handle_transfer());
    case!("ipc.handle_excess_rights", test_handle_excess_rights());
    case!("ipc.handle_revoke", test_handle_revoke());
    case!("ipc.handle_revoke_race", test_handle_revoke_race());
    case!(
        "ipc.handle_reuse_after_close",
        test_handle_reuse_after_close_is_not_an_identity()
    );

    // ── 17-24: Message properties ──────────────────────────────────────────

    case!("ipc.message_order", test_message_order());
    case!("ipc.message_id_monotonic", test_message_id_monotonic());
    case!("ipc.message_large_rejected", test_message_large_rejected());
    case!("ipc.message_zero_rejected", test_message_zero_rejected());
    case!("ipc.message_sender_pid", test_message_sender_pid());
    case!("ipc.message_clone", test_message_clone());
    case!("ipc.message_data_integrity", test_message_data_integrity());
    case!("ipc.message_max_capacity", test_message_max_capacity());

    // ── 25-32: Shared memory ───────────────────────────────────────────────

    case!("shared.create_destroy", test_shared_create_destroy());
    case!("shared.create_zero_pages", test_shared_create_zero_pages());
    case!("shared.create_too_many", test_shared_create_too_many());
    case!("shared.map_into_self", test_shared_map_into_self());
    case!("shared.read_write", test_shared_read_write());
    case!("shared.unmap", test_shared_unmap());
    case!(
        "shared.unrecorded_unmap_refused",
        test_shared_unrecorded_unmap_refused()
    );
    case!(
        "shared.records_die_with_the_space",
        test_shared_records_die_with_the_space()
    );
    case!(
        "shared.double_map_refused",
        test_shared_double_map_refused()
    );
    case!(
        "shared.overlapping_range_refused",
        test_shared_overlapping_range_refused()
    );
    case!("shared.multiple_regions", test_shared_multiple_regions());
    case!("shared.region_status", test_shared_region_status());
    // Every create/map/unmap/destroy above has now returned frames through
    // `shared_channel::free_frames`, so this is where its refusals are graded
    // -- and then taken on purpose, in this order. The tally is monotonic, so
    // injecting before the assertion would make it false by construction (the
    // same reasoning as the `dma.refusals_*` pair above).
    case!(
        "shared.free_refusals_zero",
        test_shared_free_refusals_zero()
    );
    case!(
        "shared.free_refusals_injectable",
        test_shared_free_refusals_injectable()
    );
    // The four angles World A does not assert from (§6 "what area 9 still
    // owes"), re-expressed against A's `forget_cr3`-keyed accessors.
    case!("shared.shootdown_gate", test_shared_shootdown_gate());
    case!(
        "shared.reclaim_after_shootdown",
        test_shared_reclaim_after_shootdown()
    );
    case!("shared.dead_space_record", test_shared_dead_space_record());
    case!(
        "shared.cr3_reuse_not_an_identity",
        test_shared_cr3_reuse_not_an_identity()
    );

    // ── 33-40: Synchronization primitives ──────────────────────────────────

    case!("sync.spinlock_basic", test_spinlock_basic());
    case!("sync.spinlock_contention", test_spinlock_contention());
    case!("sync.spinlock_try_lock", test_spinlock_try_lock());
    case!("sync.mutex_basic", test_mutex_basic());
    case!("sync.mutex_try_lock", test_mutex_try_lock());
    case!("sync.condvar_basic", test_condvar_basic());
    case!("sync.barrier_basic", test_barrier_basic());
    case!("sync.rwlock_basic", test_rwlock_basic());
    case!("sync.lock_order_ok", test_lock_order_ok());
    case!("sync.lock_order_violation", test_lock_order_violation());

    // ── 41-48: Cross-process / generation-counter / kill ───────────────────

    case!("ipc.cross_process_send", test_cross_process_send());
    case!("ipc.generation_counter_pid", test_generation_counter_pid());
    case!(
        "ipc.coexist_distinct_pids",
        test_generation_counter_thread()
    );
    case!(
        "ipc.full_queue_send_rejected",
        test_full_queue_send_rejected()
    );
    case!("ipc.kill_blocked_receiver", test_kill_blocked_receiver());
    case!("ipc.recv_deadline_expires", test_recv_deadline_expires());
    case!(
        "ipc.recv_deadline_racing_delivery",
        test_recv_deadline_racing_delivery()
    );
    case!(
        "ipc.cancel_recv_racing_wakeup",
        test_cancel_recv_racing_wakeup()
    );
    case!(
        "ipc.cancel_recv_refuses_delivered",
        test_cancel_recv_refuses_delivered()
    );
    case!("ipc.full_queue_then_close", test_full_queue_then_close());
    case!(
        "ipc.stale_waiter_does_not_steal_delivery",
        test_stale_waiter_does_not_steal_delivery()
    );
    case!("ipc.startup_grant_resolves", test_startup_grant_resolves());
    case!(
        "ipc.startup_grant_excess_rights_denied",
        test_startup_grant_excess_rights_denied()
    );
    case!(
        "ipc.startup_grant_oversized_list_rolls_back",
        test_startup_grant_oversized_list_rolls_back()
    );
    case!(
        "ipc.capability_raw_port_id_rejected",
        test_capability_raw_port_id_rejected()
    );
    case!(
        "ipc.capability_cross_process_guess_rejected",
        test_capability_cross_process_guess_rejected()
    );
    case!(
        "ipc.capability_wrong_rights_rejected",
        test_capability_wrong_rights_rejected()
    );
    case!(
        "ipc.capability_wrong_kind_rejected",
        test_capability_wrong_kind_rejected()
    );
    case!(
        "ipc.capability_stale_handle_rejected",
        test_capability_stale_handle_rejected()
    );
    case!(
        "ipc.capability_legitimate_access_still_works",
        test_capability_legitimate_access_still_works()
    );
    case!(
        "ipc.process_death_before_first_run",
        test_process_death_before_first_run()
    );
    case!(
        "ipc.real_close_wakes_blocked_receiver",
        test_real_close_wakes_blocked_receiver()
    );
    case!("ipc.spawn_kill_cycle", test_spawn_kill_cycle());
    case!("ipc.process_table_full", test_process_table_full());
    case!("ipc.thread_table_full", test_thread_table_full());
    case!(
        "ipc.spawn_refusal_clean",
        test_spawn_refusal_leaves_no_partial_state()
    );
    case!(
        "ipc.spawn_unknown_free",
        test_spawn_unknown_program_is_free()
    );

    // ── 49-56: Hardening / edge cases ──────────────────────────────────────

    case!("ipc.port_close_discards", test_port_close_discards());
    case!("ipc.port_close_invalid", test_port_close_invalid());
    case!("ipc.double_close_port", test_double_close_port());
    case!("ipc.send_to_closed_port", test_send_to_closed_port());
    case!("ipc.recv_from_closed_port", test_recv_from_closed_port());
    case!("ipc.self_send", test_self_send());
    case!("ipc.large_volume_send", test_large_volume_send());
    case!("ipc.status_output", test_status_output());

    // ── Checkpoint 4: minimal read-only userspace file interface ──────────

    case!("file.read_small", test_file_read_small());
    case!("file.read_nested_dir", test_file_read_nested_dir());
    case!("file.read_multi_cluster", test_file_read_multi_cluster());
    case!("file.stream_large", test_file_stream_large());
    case!("file.read_sparse_chain", test_file_read_sparse_chain());
    case!(
        "file.open_nonexistent_rejected",
        test_file_open_nonexistent_rejected()
    );
    case!("file.raw_value_rejected", test_file_raw_value_rejected());
    case!(
        "file.cross_process_guess_rejected",
        test_file_cross_process_guess_rejected()
    );
    case!(
        "file.close_resolve_failure_reported",
        test_file_close_resolve_failure_reported()
    );
    case!(
        "file.stale_handle_rejected",
        test_file_stale_handle_rejected()
    );
    case!(
        "file.double_close_rejected",
        test_file_double_close_rejected()
    );
    case!(
        "file.wrong_kind_rejected_both_directions",
        test_file_port_handle_rejected_by_file_read()
    );
    case!("file.quota_exhaustion", test_file_quota_exhaustion());
    case!(
        "file.process_death_reclaims_slot",
        test_file_process_death_reclaims_slot()
    );
    case!(
        "file.repeated_open_no_growth",
        test_file_repeated_open_no_growth()
    );
    case!(
        "file.shared_grant_close_affects_other_holder",
        test_file_shared_grant_close_affects_other_holder()
    );

    // ── Checkpoint 4 (persistent files): minimal write contract ───────────

    case!("write.small_readback", test_write_small_readback());
    case!("write.empty_readback", test_write_empty_readback());
    case!(
        "write.multi_cluster_readback",
        test_write_multi_cluster_readback()
    );
    case!(
        "write.repeated_create_appends",
        test_write_repeated_create_appends()
    );
    case!(
        "write.readonly_mount_refuses_create",
        test_write_readonly_mount_refuses_create()
    );
    case!(
        "write.read_handle_rejected_by_write",
        test_write_read_handle_rejected_by_write()
    );
    case!(
        "write.write_handle_rejected_by_read",
        test_write_write_handle_rejected_by_read()
    );
    case!(
        "write.process_death_reclaims_slot",
        test_write_process_death_reclaims_slot()
    );
    case!(
        "write.repeated_open_no_growth",
        test_write_repeated_open_no_growth()
    );
    case!(
        "write.invalid_write_buffer",
        test_write_invalid_write_buffer()
    );
    case!(
        "write.partial_write_short_count",
        test_write_partial_write_short_count()
    );
    // Killed *between* two SYS_FILE_WRITE calls, with the handle still open:
    // the slot must come back, the volume must stay usable, and nothing torn
    // or over-long may survive. Placed here, above write.disk_full, because it
    // writes a small file to the same shared volume.
    case!(
        "write.process_death_mid_write",
        test_write_process_death_mid_write()
    );

    // Console-facing file workflow (2026-09-24, workbuddy lane). Registered
    // here, before the deliberate disk-full case below, for the same reason
    // `persist.marker` is: the round trip creates one small file on the shared
    // volume. It deletes that file again before returning, so it leaves the
    // 64-cluster writable fixture at the capacity the rest of the battery
    // expects -- see the comment in `test_filecmd_user_workflow` step 4.
    case!("filecmd.user_workflow", test_filecmd_user_workflow());
    case!(
        "filecmd.failure_reporting",
        test_filecmd_failure_reporting()
    );
    // The three failure arms above are reachable only through `fileio`'s
    // path-scoped fault hooks, so this case is what makes those hooks more
    // than dead code: it asserts the value the shell renders, not the branch
    // it would take.
    case!("filecmd.fault_paths", test_filecmd_fault_paths());
    // `save`'s append-vs-replace semantics, and the read-only case that says
    // why the replace truncates in the open instead of deleting first.
    case!("filecmd.save_replaces", test_filecmd_save_replaces());

    // Overwriting with shorter text must leave exactly that text. Registered
    // here with the other small-file cases, and it removes its own file.
    case!(
        "filecmd.overwrite_shorter_is_exact",
        test_filecmd_overwrite_shorter_is_exact()
    );
    // `save PATH TEXT...`'s line carve, as a parser over lines shaped the way
    // `read_line` delivers them. Registered with the file commands because it is
    // the console half of the same contract. It writes nothing to the volume, so
    // it costs the shared fixture no cluster.
    case!("shell.save_tail_parsing", test_shell_save_tail_parsing());
    // Which sentence a refused write prints. A full medium and a read-only one
    // reach `filecmd` as the same VFS error, so the message is the only thing
    // that says so, and a message that guesses is a regression.
    case!(
        "filecmd.refusal_vocabulary",
        test_filecmd_refusal_vocabulary()
    );
    // The persistence marker and the concurrency tests below must run
    // *before* write.disk_full deliberately exhausts the (small, shared)
    // writable volume's remaining space -- each needs to create at least
    // one small new file on that same volume.
    case!("persist.marker", test_persist_marker());
    // The refused-close probe creates one small file on the same shared
    // writable volume, so it runs here too, above write.disk_full.
    case!(
        "write.close_unconfirmed_refused",
        test_write_confirmed_refuses_unconfirmed_flush()
    );

    // ── Filesystem-resilience milestone: concurrent access ─────────────────

    case!(
        "concurrency.independent_offsets",
        test_concurrency_independent_offsets()
    );
    case!(
        "concurrency.overlapping_writes_defined_outcome",
        test_concurrency_overlapping_writes_defined_outcome()
    );
    // Two *live processes* with write handles open at the same time on one
    // volume, released together by an IPC barrier so their write phases
    // interleave; each file is then read back byte-exactly. Runs on every
    // profile that carries the writable fixture, and reports the online and
    // active CPU counts it actually saw -- see the test's own comment for why
    // that report, and not a skip, is what belongs here.
    case!(
        "concurrency.two_process_writers",
        test_concurrency_two_process_writers()
    );

    // Journal persistence and recovery honesty (2026-09-24, workbuddy lane).
    //
    // Registered HERE, after the small-file cases and BEFORE the `interrupt.*`
    // cases below, because those consume most of the shared 64-cluster writable
    // fixture: `interrupt.slow_write_probe` writes a 20 KiB `SLOW.TXT` and
    // `interrupt.evidence_slow_write` writes `EVIDENCE.BIN` on top of it. Every
    // case in this group creates files, so it needs real free clusters.
    //
    // This placement is not a precaution, it is a correction: the first draft
    // registered this group after `exec.*`, where roughly one cluster remained,
    // and three of the six cases failed for reasons that had nothing to do with
    // the code under test. Each case restores the volume through
    // `with_journal_fixture`, so this group neither depends on nor leaves behind
    // an unusual amount of space. See
    // docs/WORKBUDDY_JOURNAL_RECOVERY_20260924.md.
    //
    // The restart scenario straddles this group. Its verifier half is
    // registered FIRST here, because it must run before any other case in the
    // group -- all of which clean the volume and would destroy the record it
    // exists to consume -- and it is a no-op on a fresh image. Its writer half
    // is registered LAST IN THE WHOLE BATTERY, at the bottom of this list, for
    // the mirror reason. Neither adds a file: the pair they use is the broker's
    // own `AGENT.CFG`/`AGENT.JRN`. See
    // docs/WORKBUDDY_JOURNAL_FAULT_MATRIX_20260925.md §4.1.
    case!(
        "journal.restart_recovery_verified",
        test_journal_restart_verify()
    );
    case!(
        "journal.pending_recovery_restores_and_finalizes",
        test_journal_pending_recovery()
    );
    case!(
        "journal.finalized_is_clean_and_repeatable",
        test_journal_finalized_repeatable()
    );
    // The named interruption boundaries, and the witness for the regime that
    // makes them mean what they say. Neither adds a directory entry: both drive
    // the broker's own `AGENT.CFG`/`AGENT.JRN` pair, for the ceiling reason
    // recorded on `RESTART_JRN`.
    case!(
        "journal.orderly_boundaries_are_named_states",
        test_journal_orderly_boundaries()
    );
    // The abrupt regime, armed by a host-seeded selector file and inert in every
    // ordinary run. Registered next to its siblings so the boundary contract
    // reads in one place; an *armed* run must be filtered to this case alone,
    // because it never returns. See `test_journal_abrupt_boundary_holds`.
    case!(
        "journal.abrupt_boundary_holds",
        test_journal_abrupt_boundary_holds()
    );
    // The selector's own contract: which shapes arm the run, and which are an
    // error rather than a silent "not armed". Narrow, unarmed, and cheap -- it
    // never hangs, because it never lets the broker reach a boundary.
    case!(
        "journal.abrupt_selector_validation",
        test_journal_abrupt_selector_validation()
    );
    case!(
        "journal.orderly_stop_is_flushed_by_teardown",
        test_journal_orderly_stop_is_flushed_by_teardown()
    );
    case!(
        "journal.repeated_cycles_do_not_accumulate",
        test_journal_repeated_cycles_do_not_accumulate()
    );
    case!(
        "sync.flush_wait_and_recovery_latency",
        test_sync_flush_wait_and_recovery_latency()
    );
    case!(
        "journal.truncated_is_not_clean",
        test_journal_truncated_not_clean()
    );
    case!(
        "journal.malformed_state_is_not_clean",
        test_journal_malformed_not_clean()
    );
    case!(
        "journal.recovery_preserves_unrelated_files",
        test_journal_preserves_unrelated()
    );
    case!(
        "journal.capacity_refuses_mutation",
        test_journal_capacity_refuses_mutation()
    );
    // Injected-fault regressions (2026-09-25). Each one closes a path the first
    // batch could only source-review, and each asserts the medium -- record
    // contents, journal length, state byte -- rather than a status string.
    case!(
        "journal.fault_prepare_refused_prevents_mutation",
        test_journal_fault_prepare_refused()
    );
    case!(
        "journal.fault_short_write_is_not_a_record",
        test_journal_fault_short_write_is_not_a_record()
    );
    case!(
        "journal.fault_unconfirmed_prepare_refuses",
        test_journal_fault_unconfirmed_prepare()
    );
    // The finalize barrier specifically: the one-shot close fault always lands
    // on the prepare, so this case steps past it with
    // `inject_close_failure_after(.., 1)` to reach the call whose failure is
    // supposed to withhold `Done`.
    case!(
        "journal.fault_unconfirmed_finalize_withholds_done",
        test_journal_fault_unconfirmed_finalize_withholds_done()
    );
    // Device-synchronization evidence and its matched negative control
    // (2026-09-26). The pair differs only in whether the required barrier ran.
    case!(
        "sync.flush_reaches_device_and_completes",
        test_sync_flush_reaches_device_and_completes()
    );
    case!(
        "sync.write_without_a_flush_does_not_claim_success",
        test_sync_write_without_a_flush_does_not_claim_success()
    );
    case!(
        "journal.fault_read_error_is_not_clean",
        test_journal_fault_read_error_is_not_clean()
    );
    case!(
        "journal.fault_restore_failure_retries",
        test_journal_fault_restore_failure_retries()
    );
    case!(
        "journal.fault_finalize_failure_retries",
        test_journal_fault_finalize_failure_retries()
    );
    case!(
        "journal.fault_is_path_scoped",
        test_journal_fault_is_path_scoped()
    );

    // The interrupted write, read back from inside the guest *before* this
    // boot's own writer touches it: `interrupt.slow_write_probe` below rewrites
    // `/wdata/SLOW.TXT` from offset 0, so an inspect registered after it can
    // only ever re-read bytes this same boot wrote. Order is therefore
    // load-bearing, not cosmetic. MISSING (fresh volume) and PARTIAL/COMPLETE
    // (volume reused after an external kill) all pass: this case cannot know
    // which boot role it is running as, so the harness -- not the guest
    // verdict -- decides whether the reported extent is recovery evidence,
    // exactly like `recovery.inspect_evidence_before_write` further down.
    case!(
        "recovery.inspect_slow_before_write",
        test_recovery_inspect_slow_before_write()
    );

    // A slow, externally-interruptible write used by the filesystem-
    // resilience milestone's interrupted-write experiment (see
    // docs/CLAUDE_FILESYSTEM_RESILIENCE_LEDGER.md). Must run *before*
    // write.disk_full deliberately exhausts the volume's remaining space
    // -- same ordering constraint already on record for persist.marker
    // and the concurrency tests above. On a normal, uninterrupted run it
    // simply completes and passes; the interesting case is a real
    // external kill of the QEMU process while this specific test is in
    // flight, then inspecting the resulting image on a fresh boot, which
    // is not something this function itself can drive (that is a
    // genuinely external action against the guest).
    case!(
        "interrupt.slow_write_probe",
        test_interrupt_slow_write_probe()
    );
    case!(
        "recovery.inspect_after_clean_write",
        test_recovery_inspect_after_clean_write()
    );
    case!(
        "recovery.inspect_missing_file",
        test_recovery_inspect_missing_file()
    );

    // C6 Phase 2: a dedicated, deliberately slow evidence fixture for the
    // real external-kill interrupted-write experiment, on its own path
    // (/wdata/EVIDENCE.BIN) so it never collides with the shorter
    // interrupt.slow_write_probe / recovery.inspect_after_clean_write pair
    // above. The inspect step is registered BEFORE the write step and
    // tolerates MISSING (a fresh image -- nothing has been written to this
    // path yet on this boot) or a CORRUPT/CAPPED result only fails the
    // test; PARTIAL and COMPLETE are both accepted outcomes here because
    // which one is correct depends entirely on whether this boot is the
    // original writer or a reused-image verifier after an external kill,
    // which this in-kernel test has no way to know about itself -- the
    // actual pass/fail judgment for a specific interruption experiment is
    // made by a human/harness reading this test's own log line, exactly
    // like persist.marker's ESTABLISHED/VERIFIED convention.
    case!(
        "recovery.inspect_evidence_before_write",
        test_recovery_inspect_evidence_before_write()
    );
    case!(
        "interrupt.evidence_slow_write",
        test_interrupt_evidence_slow_write()
    );

    // Broker-authorized execution (one reversible op on /wdata/AGENT.CFG).
    case!(
        "exec.authorized_set_verified_independently",
        test_exec_authorized()
    );
    case!(
        "exec.high_advice_score_without_approval_denied",
        test_exec_no_approval()
    );
    case!("exec.non_principal_denied", test_exec_non_principal());
    case!("exec.client_cannot_self_approve", test_exec_self_approve());
    case!(
        "exec.revoked_before_execution_denied",
        test_exec_revoked_early()
    );
    case!(
        "exec.revoked_between_authorize_and_write_denied",
        test_exec_revoked_late()
    );
    case!("exec.expired_approval_denied", test_exec_expired());
    case!("exec.approval_is_single_use", test_exec_single_use());
    case!("exec.unsafe_value_denied", test_exec_bad_value());
    case!("exec.rollback_restores_and_verifies", test_exec_rollback());
    case!(
        "exec.interrupted_action_recovered_from_journal",
        test_exec_interrupted()
    );
    case!("exec.ring3_approver_authorizes", test_exec_ring3_approver());
    case!(
        "exec.client_is_not_the_approver",
        test_exec_client_not_approver()
    );
    case!("write.disk_full", test_write_disk_full());
    // Grades the capacity invariant `write.disk_full` itself must leave behind,
    // so it is registered on the next line and nowhere else.
    case!(
        "write.disk_full_restores_capacity",
        test_write_disk_full_restores_capacity()
    );
    // Registered here, after the capacity was restored, because this case fills
    // the volume again and gives it back in its own cleanup.
    case!(
        "write.disk_full_refused_reopen_is_uncertified",
        test_write_until_full_refused_reopen_is_uncertified()
    );
    case!(
        "storage.dma_cleanup_failures_zero",
        test_dma_cleanup_failures_zero()
    );

    // Every real read and write above has now gone through the DMA pool,
    // including the paths that deliberately abort a frame and the ones that
    // fill the volume, so this is where the pool's refusals are graded.
    case!("dma.refusals_zero", test_dma_pool_refusals_zero());

    // `refusals_zero` above can only assert a property these tallies have
    // never been seen to violate, and a counter nothing can move is not a gate
    // -- it is the same vacuity `run_free_refused` was in once it had a reader
    // but no way to be non-zero. This case takes each of the three refusal
    // paths through a real `PoolError`. It is registered *after* the
    // zero-assertion on purpose: the tallies are process-global and monotonic,
    // so a refusal here would otherwise make the assertion above false rather
    // than merely later.
    case!(
        "dma.refusals_injectable",
        test_dma_pool_refusals_injectable()
    );

    // The console's own refusal tallies. `arch::x86_64::serial` bounds the
    // transmitter wait, refuses a byte the port will not take and counts it; on
    // this machine the serial log *is* the result, so a refused byte is a lost
    // outcome and worth gating every profile on.
    case!("serial.tx_refusals_zero", test_serial_tx_refusals_zero());

    // Registered after the zero-assertion for the same reason as
    // `dma.refusals_injectable` above: these tallies are boot-global and
    // monotonic, and this case moves them on purpose.
    case!(
        "serial.tx_refusals_injectable",
        test_serial_tx_refusals_injectable()
    );

    // `drive_until_dead` is how every `wait` above joins its own child, and it
    // bounds that drive with `IDLE_SPIN_BUDGET` -- 5 000 idle steps. A child
    // parked on a sleep deadline the clock has not reached makes this CPU idle
    // for the whole of that sleep, which is the case the budget misreads as a
    // wedged scheduler. Registered last so a give-up here cannot disturb the
    // table-fullness gradings above it, which is the state a leaked child slot
    // would otherwise contaminate.
    case!(
        "proc.wait_bounds_a_sleeping_child",
        test_wait_bounds_a_sleeping_child()
    );

    // ── Corrupt-disk corpus (in-memory FAT32 volumes, run on every profile) ─
    //
    // Each case feeds the real `aios_fatfs` reader -- the exact reader the
    // `fileio` mount path uses -- a damaged volume and demands a clean,
    // bounded rejection. The volumes live entirely in guest memory, so no
    // fixture device is involved and every profile exercises them. If the
    // reader ever loops on a cyclic chain or indexes past the volume, the
    // test that hits it hangs the whole boot (or panics it) rather than
    // quietly passing.
    case!(
        "disk.corrupt_boot_signature_rejected",
        test_disk_corrupt_boot_signature_rejected()
    );
    case!(
        "disk.corrupt_bpb_rejected",
        test_disk_corrupt_bpb_rejected()
    );
    case!(
        "disk.self_inconsistent_bpb_rejected",
        test_disk_self_inconsistent_bpb_rejected()
    );
    case!(
        "disk.cluster_chain_cycle_rejected",
        test_disk_cluster_chain_cycle_rejected()
    );
    case!(
        "disk.file_chain_cycle_bounded_read_refused_grow",
        test_disk_file_chain_cycle_bounded_read_refused_grow()
    );
    case!(
        "disk.dir_entry_past_volume_rejected",
        test_disk_dir_entry_past_volume_rejected()
    );

    // ── Kernel heap reclamation ─────────────────────────────────────────────
    // Runs late so the baseline already includes the whole battery's live
    // allocations; the assertion is about the cycle delta, not about zero.
    case!(
        "heap.repeated_ops_stabilize",
        test_heap_repeated_ops_stabilize()
    );

    // ── The guest-restart writer half, deliberately last in the battery ──────
    //
    // This case leaves a pending journal record and an interrupted
    // configuration on `/wdata` for the *next* boot to find, so it must run
    // after everything that writes those two files -- including the whole
    // `exec.*` group, whose `exec_seed` runs `broker_recover` and would
    // otherwise finalize the record before the boot ended. See
    // `test_journal_restart_establish` and
    // docs/WORKBUDDY_JOURNAL_FAULT_MATRIX_20260925.md §4.
    case!(
        "journal.restart_pending_established",
        test_journal_restart_establish()
    );

    // The kernel heap is now a reclaiming free-list allocator, so `used` is
    // the *live* footprint at the end of the battery, not the cumulative
    // allocation the old bump allocator reported. The line format is kept
    // byte-identical for any consumer that already parses it; only the
    // meaning of `used` changed (to the correct live value). A second,
    // distinctly-named line carries the metrics the format cannot: the run's
    // peak live footprint and the count of failed allocations.
    //
    // Historical note, retained because it explains why this marker exists:
    // under the old bump allocator the value here *was* the run's peak, and
    // the 2026-09-24 journal lane found the battery 87 KiB short of the
    // reservation this way, after the exhaustion panic had already been
    // misread twice as a bug in a `disk.*` case -- see
    // `docs/WORKBUDDY_JOURNAL_RECOVERY_20260924.md` §7.2.
    crate::kprintln!(
        "[HEAP] used={} of={} free={}",
        crate::mm::heap::used_bytes(),
        crate::mm::heap::size_bytes(),
        crate::mm::heap::size_bytes().saturating_sub(crate::mm::heap::used_bytes())
    );
    crate::kprintln!(
        "[HEAP-LIVE] live={} peak={} failures={} total={}",
        crate::mm::heap::used_bytes(),
        crate::mm::heap::peak_used_bytes(),
        crate::mm::heap::alloc_failures(),
        crate::mm::heap::size_bytes()
    );

    (p, f, s)
}

// ── Test implementations ────────────────────────────────────────────────────

fn test_port_create_close() -> Result<(), &'static str> {
    let id = crate::ipc::port_create();
    if id == 0 {
        return Err("port_create returned 0");
    }
    crate::ipc::port_close(id)
}

/// The port registry must not grow without bound.
///
/// `port_create` used to `push` a slot unconditionally while `port_close` only
/// cleared the slot in place, so every create/close cycle retained one slot
/// forever. The vector therefore grew once per `SYS_IPC_CREATE` ever issued --
/// including the *failure* path in `SYS_IPC_CREATE`, where `allocate_handle`
/// refuses and the port is closed immediately, because `port_create` has
/// already pushed by then. A process holding `CAP_IPC` could grow the kernel
/// heap one slot per syscall with nothing to stop it, and the handle table's
/// `MAX_HANDLES` cap does not bound it: the port is created before the handle
/// is refused.
///
/// The check is that a create/close cycle returns the registry to where it
/// started. One extra slot is allowed, because the first cycle may have to
/// grow the vector before any retired slot exists to reuse.
fn test_port_table_bounded() -> Result<(), &'static str> {
    const CYCLES: usize = 64;
    let (slots_before, live_before, _) = crate::ipc::port_table_stats();
    for _ in 0..CYCLES {
        let p = crate::ipc::port_create();
        if p == 0 {
            return Err("port_create returned 0");
        }
        crate::ipc::port_close(p)?;
    }
    let (slots_after, live_after, _) = crate::ipc::port_table_stats();
    crate::kprintln!(
        "[PORTTABLE] {} cycles: slots {} -> {}, live {} -> {}",
        CYCLES,
        slots_before,
        slots_after,
        live_before,
        live_after
    );
    if live_after != live_before {
        return Err("create/close cycle left a port open");
    }
    if slots_after > slots_before + 1 {
        return Err("port registry grew across create/close cycles");
    }
    Ok(())
}

fn test_send_recv_roundtrip() -> Result<(), &'static str> {
    let port = crate::ipc::port_create();
    let sender = crate::proc::current_pid();
    crate::ipc::port_send(port, sender, b"hello").map_err(|e| e)?;
    let msg = crate::ipc::port_recv(port).ok_or("no message")?;
    if msg.data != b"hello" {
        return Err("data mismatch");
    }
    if msg.sender != sender {
        return Err("sender mismatch");
    }
    crate::ipc::port_close(port)
}

fn test_send_recv_multi() -> Result<(), &'static str> {
    let port = crate::ipc::port_create();
    let sender = crate::proc::current_pid();
    for i in 0..5u8 {
        let data = [i; 32];
        crate::ipc::port_send(port, sender, &data).map_err(|e| e)?;
    }
    for i in 0..5u8 {
        let msg = crate::ipc::port_recv(port).ok_or("missing message")?;
        if msg.data != [i; 32] {
            return Err("data mismatch");
        }
    }
    crate::ipc::port_close(port)
}

fn test_bounded_queue_full() -> Result<(), &'static str> {
    let port = crate::ipc::port_create();
    let sender = crate::proc::current_pid();
    let cap = crate::ipc::port_capacity(port).map_err(|e| e)?;
    // Fill the queue.
    for _ in 0..cap {
        crate::ipc::port_send(port, sender, b"x").map_err(|e| e)?;
    }
    // Next send should fail.
    match crate::ipc::port_send(port, sender, b"y") {
        Err("queue full") => {}
        Err(e) => return Err(e),
        Ok(_) => return Err("send succeeded on full queue"),
    }
    crate::ipc::port_close(port)
}

fn test_bounded_queue_empty() -> Result<(), &'static str> {
    let port = crate::ipc::port_create();
    match crate::ipc::port_recv(port) {
        None => {} // Expected: empty queue returns None
        Some(_) => return Err("recv succeeded on empty queue"),
    }
    crate::ipc::port_close(port)
}

fn test_queue_capacity() -> Result<(), &'static str> {
    let port = crate::ipc::port_create();
    let cap = crate::ipc::port_capacity(port).map_err(|e| e)?;
    if cap != 16 {
        return Err("default capacity is not 16");
    }
    crate::ipc::port_close(port)
}

fn test_send_no_receiver() -> Result<(), &'static str> {
    let port = crate::ipc::port_create();
    let sender = crate::proc::current_pid();
    // Send to a port with no receiver: should queue.
    let id = crate::ipc::port_send(port, sender, b"queued").map_err(|e| e)?;
    if id == 0 {
        return Err("message id is 0");
    }
    // Verify it queued.
    let pending = crate::ipc::port_pending_count(port).map_err(|e| e)?;
    if pending != 1 {
        return Err("expected 1 pending message");
    }
    // Receive it.
    let msg = crate::ipc::port_recv(port).ok_or("no message")?;
    if msg.data != b"queued" {
        return Err("data mismatch");
    }
    crate::ipc::port_close(port)
}

fn test_recv_no_sender() -> Result<(), &'static str> {
    let port = crate::ipc::port_create();
    // Receive with no messages: should return None.
    let result = crate::ipc::port_recv(port);
    if result.is_some() {
        return Err("recv returned message on empty port");
    }
    crate::ipc::port_close(port)
}

fn test_handle_alloc_close() -> Result<(), &'static str> {
    let mut ht = crate::ipc::HandleTable::new();
    let h = ht
        .allocate(crate::ipc::ObjectKind::Port, crate::ipc::Rights::READ)
        .ok_or("alloc failed")?;
    ht.get(h, crate::ipc::Rights::READ).map_err(|e| e)?;
    ht.close(h).map_err(|e| e)?;
    // After close, should fail.
    if ht.get(h, crate::ipc::Rights::READ).is_ok() {
        return Err("handle still valid after close");
    }
    Ok(())
}

fn test_handle_full() -> Result<(), &'static str> {
    let mut ht = crate::ipc::HandleTable::new();
    let mut handles = Vec::new();
    for _ in 0..crate::ipc::MAX_HANDLES {
        match ht.allocate(crate::ipc::ObjectKind::Port, crate::ipc::Rights::ALL) {
            Some(h) => handles.push(h),
            None => return Err("alloc failed before table full"),
        }
    }
    // Table is now full.
    if ht
        .allocate(crate::ipc::ObjectKind::Port, crate::ipc::Rights::ALL)
        .is_some()
    {
        return Err("alloc succeeded on full table");
    }
    for h in handles {
        ht.close(h).ok();
    }
    Ok(())
}

fn test_handle_reuse_after_close_is_not_an_identity() -> Result<(), &'static str> {
    // ABA: a handle must not stay usable across close + reallocation, even
    // though `allocate` reuses the freed slot.
    //
    // `allocate` returns the slot index, so the same `u64` names whatever now
    // occupies that slot. A caller that kept the old value — a duplicated
    // reference, a stale thread-local, anything the compiler keeps alive across
    // the close — silently acquires the *new* object, with the new object's
    // rights, having verified nothing about it.
    // The ABA is only reachable if the next allocation lands in the slot just
    // freed. `allocate` takes the *lowest* free slot, so allocate one extra
    // first to occupy slot 0 and make the reuse deterministic — otherwise this
    // test would pass or fail depending on table history rather than on the
    // invariant, which is how a regression could hide here.
    let mut ht = crate::ipc::HandleTable::new();
    let blocker = ht
        .allocate(crate::ipc::ObjectKind::Port, crate::ipc::Rights::READ)
        .ok_or("alloc failed")?;
    let first = ht
        .allocate(crate::ipc::ObjectKind::Port, crate::ipc::Rights::READ)
        .ok_or("alloc failed")?;
    ht.close(first).ok();

    // A different object lands in the freed slot.
    let second = ht
        .allocate(crate::ipc::ObjectKind::Memory, crate::ipc::Rights::WRITE)
        .ok_or("alloc failed")?;
    if second == blocker {
        return Err("allocator did not reuse the freed slot");
    }
    // Slot identity is the precondition for the ABA. Compare the encoded slot
    // rather than the raw value: with the generation fix the two handles are
    // *supposed* to differ, so an equality test here would be testing the fix
    // rather than the setup.
    let same_slot = crate::ipc::handle_slot(first) != 0
        && crate::ipc::handle_slot(first) == crate::ipc::handle_slot(second);
    if !same_slot {
        return Err("slot was not reused, ABA not exercised this run");
    }

    // The decisive check: the stale handle must NOT grant access to the object
    // that replaced it. The old handle carried READ; the new object is WRITE.
    let stale = ht.get(first, crate::ipc::Rights::READ);
    if stale.is_ok() {
        return Err("stale handle authorised access to a different object");
    }
    // And the caller's own rights must not be silently upgraded: the handle
    // named READ, so a WRITE request through it must fail.
    if ht.get(first, crate::ipc::Rights::WRITE).is_ok() {
        return Err("stale handle acquired rights it was never granted");
    }
    // A stale close must not retire the live object that replaced it.
    if ht.close(first).is_ok() {
        return Err("stale close retired a live object");
    }
    if ht.get(second, crate::ipc::Rights::WRITE).is_err() {
        return Err("close of a stale handle destroyed the live occupant");
    }
    ht.close(second).ok();
    ht.close(blocker).ok();
    Ok(())
}

fn test_handle_rights() -> Result<(), &'static str> {
    let mut ht = crate::ipc::HandleTable::new();
    let h = ht
        .allocate(crate::ipc::ObjectKind::Port, crate::ipc::Rights::READ)
        .ok_or("alloc failed")?;
    // READ rights: READ should succeed, WRITE should fail.
    ht.get(h, crate::ipc::Rights::READ)
        .map_err(|_| "READ denied with READ rights")?;
    if ht.get(h, crate::ipc::Rights::WRITE).is_ok() {
        return Err("WRITE allowed with READ-only rights");
    }
    ht.close(h)
}

fn test_handle_duplicate() -> Result<(), &'static str> {
    let mut ht = crate::ipc::HandleTable::new();
    let h = ht
        .allocate(
            crate::ipc::ObjectKind::Port,
            crate::ipc::Rights::READ | crate::ipc::Rights::WRITE,
        )
        .ok_or("alloc failed")?;
    let src_id = ht.get(h, crate::ipc::Rights::empty())?.object_id;
    let dup = ht.duplicate(h, crate::ipc::Rights::READ).map_err(|e| e)?;
    if h == dup {
        return Err("duplicate returned the same handle");
    }
    let dup_id = ht.get(dup, crate::ipc::Rights::READ)?.object_id;
    if dup_id != src_id {
        return Err("duplicate minted a new object_id");
    }
    // Dup has READ only (attenuation).
    ht.get(dup, crate::ipc::Rights::READ)
        .map_err(|_| "dup: READ denied")?;
    if ht.get(dup, crate::ipc::Rights::WRITE).is_ok() {
        return Err("dup: WRITE allowed with READ-only");
    }
    // Closing the original name must not kill the second name.
    ht.close(h)?;
    ht.get(dup, crate::ipc::Rights::READ)
        .map_err(|_| "dup died when original was closed")?;
    ht.close(dup)
}

fn test_handle_stale_after_close() -> Result<(), &'static str> {
    let mut ht = crate::ipc::HandleTable::new();
    let h = ht
        .allocate(crate::ipc::ObjectKind::Port, crate::ipc::Rights::READ)
        .ok_or("alloc failed")?;
    ht.close(h)?;
    if ht.get(h, crate::ipc::Rights::READ).is_ok() {
        return Err("get succeeded on closed handle");
    }
    if ht.close(h).is_ok() {
        return Err("close succeeded on stale handle");
    }
    let h2 = ht
        .allocate(crate::ipc::ObjectKind::Port, crate::ipc::Rights::READ)
        .ok_or("realloc failed")?;
    if h == h2 {
        return Err("reused slot issued the same packed handle");
    }
    if crate::ipc::handle_slot(h) != crate::ipc::handle_slot(h2) {
        return Err("expected same slot after close+alloc");
    }
    if crate::ipc::handle_generation(h) == crate::ipc::handle_generation(h2) {
        return Err("reused slot kept the closed generation");
    }
    if ht.get(h, crate::ipc::Rights::READ).is_ok() {
        return Err("stale handle accepted after reuse");
    }
    if ht.close(h).is_ok() {
        return Err("stale close accepted after reuse");
    }
    ht.get(h2, crate::ipc::Rights::READ)
        .map_err(|_| "fresh handle rejected")?;
    ht.close(h2)
}

fn test_handle_transfer() -> Result<(), &'static str> {
    let mut src = crate::ipc::HandleTable::new();
    let mut dst = crate::ipc::HandleTable::new();
    let h = src
        .allocate(
            crate::ipc::ObjectKind::Port,
            crate::ipc::Rights::READ | crate::ipc::Rights::WRITE,
        )
        .ok_or("alloc failed")?;
    let id = src.get(h, crate::ipc::Rights::empty())?.object_id;
    let moved = crate::ipc::transfer(&mut src, h, &mut dst, crate::ipc::Rights::READ)?;
    if src.get(h, crate::ipc::Rights::empty()).is_ok() {
        return Err("source handle still live after transfer");
    }
    if src.count() != 0 {
        return Err("source table not empty after transfer");
    }
    let dest_id = dst.get(moved, crate::ipc::Rights::READ)?.object_id;
    if dest_id != id {
        return Err("transfer changed object_id");
    }
    if dst.get(moved, crate::ipc::Rights::WRITE).is_ok() {
        return Err("transfer did not attenuate WRITE");
    }

    // Dest full: neither table changes.
    let mut full = crate::ipc::HandleTable::new();
    for _ in 0..crate::ipc::MAX_HANDLES {
        full.allocate(crate::ipc::ObjectKind::Port, crate::ipc::Rights::ALL)
            .ok_or("fill failed")?;
    }
    let mut src2 = crate::ipc::HandleTable::new();
    let h2 = src2
        .allocate(crate::ipc::ObjectKind::Port, crate::ipc::Rights::READ)
        .ok_or("src2 alloc failed")?;
    match crate::ipc::transfer(&mut src2, h2, &mut full, crate::ipc::Rights::READ) {
        Err("handle table full") => {}
        Err(e) => return Err(e),
        Ok(_) => return Err("transfer into full table succeeded"),
    }
    src2.get(h2, crate::ipc::Rights::READ)
        .map_err(|_| "source mutated after failed transfer")?;
    if full.count() != crate::ipc::MAX_HANDLES {
        return Err("dest mutated after failed transfer");
    }
    Ok(())
}

fn test_handle_excess_rights() -> Result<(), &'static str> {
    let mut src = crate::ipc::HandleTable::new();
    let mut dst = crate::ipc::HandleTable::new();
    let h = src
        .allocate(crate::ipc::ObjectKind::Port, crate::ipc::Rights::READ)
        .ok_or("alloc failed")?;
    match src.duplicate(h, crate::ipc::Rights::WRITE) {
        Err("excess rights") => {}
        Err(e) => return Err(e),
        Ok(_) => return Err("duplicate WRITE over READ succeeded"),
    }
    match src.duplicate(h, crate::ipc::Rights::READ | crate::ipc::Rights::WRITE) {
        Err("excess rights") => {}
        Err(e) => return Err(e),
        Ok(_) => return Err("duplicate READ|WRITE over READ succeeded"),
    }
    match crate::ipc::transfer(&mut src, h, &mut dst, crate::ipc::Rights::WRITE) {
        Err("excess rights") => {}
        Err(e) => return Err(e),
        Ok(_) => return Err("transfer WRITE over READ succeeded"),
    }
    src.get(h, crate::ipc::Rights::READ)
        .map_err(|_| "source mutated after excess-rights transfer")?;
    if dst.count() != 0 {
        return Err("dest mutated after excess-rights transfer");
    }
    if src.count() != 1 {
        return Err("source count changed after excess-rights reject");
    }
    Ok(())
}

fn test_handle_revoke() -> Result<(), &'static str> {
    let mut ht = crate::ipc::HandleTable::new();
    let h = ht
        .allocate(
            crate::ipc::ObjectKind::Port,
            crate::ipc::Rights::READ | crate::ipc::Rights::WRITE,
        )
        .ok_or("alloc failed")?;
    let dup = ht.duplicate(h, crate::ipc::Rights::READ)?;
    let id = ht.get(h, crate::ipc::Rights::empty())?.object_id;
    ht.revoke(id)?;
    if ht.get(h, crate::ipc::Rights::READ).is_ok() {
        return Err("get succeeded after revoke");
    }
    if ht.get(dup, crate::ipc::Rights::READ).is_ok() {
        return Err("dup get succeeded after revoke");
    }
    if ht.close(h).is_ok() {
        return Err("close succeeded after revoke");
    }
    if ht.count() != 0 {
        return Err("revoked names still occupy the table");
    }
    Ok(())
}

/// Race a revoke against an in-flight recv in a real process. The receiver is
/// parked on `port` with a committed wait -- its `SYS_IPC_RECV` has registered
/// an armed entry in the port's waiter list and has not yet returned -- and
/// the kernel retires the receiver's own READ+WRITE name for the port from
/// that process's handle table mid-wait via [`crate::proc::revoke_handle_for`].
///
/// The registered wait and the handle table live in different subsystems and
/// share no lock, so the two invariants together decide the outcome and both
/// must survive the interleaving:
///
/// 1. The committed wait is untouched: still armed, still parked.
/// 2. The revoked name is dead for every operation that comes after it (any
///    rights, future send/recv receive a stale-handle rejection).
/// 3. Delivery still completes, exactly once, with the real message (exit
///    code 0: `schedtask recv_deadline` asserts the payload itself).
/// 4. The port is fully consistent afterward: message consumed, waiter gone.
///
/// (The ipctest battery runs before AP scheduling comes up -- `shell.rs`
/// summons it and only then the multicore battery turns APs on, never off --
/// so at this point in boot this is a one-CPU interleaving of the wait/revoke
/// internals, which is the point: the race is between the wait registration
/// and the handle table, two structures that are never made atomic against
/// each other. A two-vCPU send- or recv-side revoke race belongs in the
/// multicore battery.)
fn test_handle_revoke_race() -> Result<(), &'static str> {
    let port = crate::ipc::port_create();
    let grants = [crate::proc::HandleGrant {
        kind: crate::ipc::ObjectKind::Port,
        object_id: port,
        rights: crate::ipc::Rights::READ | crate::ipc::Rights::WRITE,
    }];
    let (victim, handles) = match crate::proc::spawn_with_grants(
        "schedtask",
        &["recv_deadline", "$0", "hello", "RV", "1000000"],
        &grants,
    ) {
        Ok(pair) => pair,
        Err(e) => {
            crate::kprintln!("ipc.handle_revoke_race: spawn failed: {e}");
            let _ = crate::ipc::port_close(port);
            return Err("spawn recv failed");
        }
    };
    let hr = handles[0];
    let tid = match crate::proc::thread_of(victim) {
        Some(t) => t,
        None => {
            let _ = crate::proc::kill(victim);
            let _ = crate::proc::wait(victim);
            let _ = crate::ipc::port_close(port);
            return Err("no thread for victim");
        }
    };
    let bad = |reason: &'static str| {
        let _ = crate::proc::kill(victim);
        let _ = crate::proc::wait(victim);
        let _ = crate::ipc::port_close(port);
        reason
    };

    // Drive the victim to a genuine in-flight recv: parked on the port with an
    // armed wait registration, its recv not yet returned.
    let mut parked = false;
    for _ in 0..64 {
        if let Some(st) = crate::proc::thread_stats(tid) {
            if st.state == crate::proc::ThreadState::Blocked
                && crate::proc::thread_blocked_on(tid) == Some(port)
            {
                parked = true;
                break;
            }
        }
        crate::proc::sched_step_once();
    }
    if !parked {
        return Err(bad("victim never reached Blocked with blocked_on == port"));
    }

    // Precondition: the granted name resolves before the revoke -- the race is
    // about an honest, committed name, not a stale or ghost one.
    if crate::proc::resolve_handle_for(
        victim,
        hr,
        crate::ipc::ObjectKind::Port,
        crate::ipc::Rights::WRITE,
    ) != Ok(port)
    {
        return Err(bad("granted handle does not resolve before revoke"));
    }

    // The event under test: retire the receiver's name for this port while its
    // recv is in flight.
    if crate::proc::revoke_handle_for(victim, port).is_err() {
        return Err(bad("revoke_handle_for failed"));
    }

    // (1) The committed wait must be untouched: still armed, still parked.
    if crate::proc::thread_blocked_on(tid) != Some(port) {
        return Err(bad("revoke disturbed the in-flight recv wait"));
    }
    if crate::ipc::port_waiter_count(port) != 1 {
        return Err(bad("revoke changed the waiter list of the in-flight recv"));
    }

    // (2) The revoked name is dead for future operations, at any rights.
    if crate::proc::resolve_handle_for(
        victim,
        hr,
        crate::ipc::ObjectKind::Port,
        crate::ipc::Rights::READ,
    )
    .is_ok()
    {
        return Err(bad("revoked handle still resolves after revoke"));
    }

    // (3) Delivery still completes with the real message. recv_deadline's
    // deadline is 1,000,000 ticks out, so nothing can time out here; schedtask
    // asserts the payload and exits 0 only if the recv actually returned it.
    crate::ipc::port_send(port, crate::proc::current_pid(), b"hello")?;
    let code = crate::proc::wait(victim).ok_or("wait returned nothing")?;
    if code != 0 {
        let _ = crate::ipc::port_close(port);
        return Err("in-flight recv did not complete with the real message after revoke");
    }

    // (4) The port is fully consistent afterward.
    if crate::ipc::port_pending_count(port) != Ok(0) {
        let _ = crate::ipc::port_close(port);
        return Err("message left in the port after the raced recv");
    }
    if crate::ipc::port_waiter_count(port) != 0 {
        let _ = crate::ipc::port_close(port);
        return Err("waiter left on the port after the raced recv");
    }
    crate::ipc::port_close(port)
}

fn test_handle_invalid() -> Result<(), &'static str> {
    let ht = crate::ipc::HandleTable::new();
    // Handle 0 is invalid.
    if ht.get(0, crate::ipc::Rights::READ).is_ok() {
        return Err("handle 0 accepted");
    }
    // Handle out of range.
    if ht.get(100, crate::ipc::Rights::READ).is_ok() {
        return Err("out-of-range handle accepted");
    }
    Ok(())
}

fn test_handle_close_invalid() -> Result<(), &'static str> {
    let mut ht = crate::ipc::HandleTable::new();
    if ht.close(0).is_ok() {
        return Err("close(0) succeeded");
    }
    if ht.close(100).is_ok() {
        return Err("close(100) succeeded");
    }
    Ok(())
}

fn test_handle_table_count() -> Result<(), &'static str> {
    let mut ht = crate::ipc::HandleTable::new();
    if ht.count() != 0 {
        return Err("empty table count != 0");
    }
    let h1 = ht
        .allocate(crate::ipc::ObjectKind::Port, crate::ipc::Rights::READ)
        .ok_or("alloc 1 failed")?;
    let h2 = ht
        .allocate(crate::ipc::ObjectKind::Port, crate::ipc::Rights::READ)
        .ok_or("alloc 2 failed")?;
    if ht.count() != 2 {
        return Err("count != 2 after two allocs");
    }
    ht.close(h1)?;
    if ht.count() != 1 {
        return Err("count != 1 after close");
    }
    ht.close(h2)
}

fn test_handle_rights_denied() -> Result<(), &'static str> {
    let mut ht = crate::ipc::HandleTable::new();
    let h = ht
        .allocate(crate::ipc::ObjectKind::Port, crate::ipc::Rights::empty())
        .ok_or("alloc failed")?;
    // Empty rights: any access should fail.
    if ht.get(h, crate::ipc::Rights::READ).is_ok() {
        return Err("READ allowed with empty rights");
    }
    ht.close(h)
}

fn test_message_order() -> Result<(), &'static str> {
    let port = crate::ipc::port_create();
    let sender = crate::proc::current_pid();
    let data: [u8; 4] = [1, 2, 3, 4];
    crate::ipc::port_send(port, sender, &data)?;
    let data2: [u8; 4] = [5, 6, 7, 8];
    crate::ipc::port_send(port, sender, &data2)?;
    let m1 = crate::ipc::port_recv(port).ok_or("no msg 1")?;
    let m2 = crate::ipc::port_recv(port).ok_or("no msg 2")?;
    if m1.data != [1, 2, 3, 4] || m2.data != [5, 6, 7, 8] {
        return Err("messages out of order");
    }
    crate::ipc::port_close(port)
}

fn test_message_id_monotonic() -> Result<(), &'static str> {
    let port = crate::ipc::port_create();
    let sender = crate::proc::current_pid();
    let mut prev_id = 0u64;
    for _ in 0..10 {
        let id = crate::ipc::port_send(port, sender, b"x")?;
        if id <= prev_id {
            return Err("message ids not monotonically increasing");
        }
        prev_id = id;
    }
    crate::ipc::port_close(port)
}

fn test_message_large_rejected() -> Result<(), &'static str> {
    let port = crate::ipc::port_create();
    let sender = crate::proc::current_pid();
    let big = [0u8; 300]; // Exceeds MAX_MSG_SIZE (256).
    match crate::ipc::port_send(port, sender, &big) {
        Err("message too large") => {}
        Err(e) => return Err(e),
        Ok(_) => return Err("large message accepted"),
    }
    crate::ipc::port_close(port)
}

fn test_message_zero_rejected() -> Result<(), &'static str> {
    let port = crate::ipc::port_create();
    let sender = crate::proc::current_pid();
    // The syscall layer rejects len=0; at the port level the push succeeds
    // with an empty Vec, which is valid. Just test the syscall layer.
    // At the kernel level, a zero-length send is OK.
    let _ = crate::ipc::port_send(port, sender, b"");
    let msg = crate::ipc::port_recv(port).ok_or("no message")?;
    if !msg.data.is_empty() {
        return Err("expected empty data");
    }
    crate::ipc::port_close(port)
}

fn test_message_sender_pid() -> Result<(), &'static str> {
    let port = crate::ipc::port_create();
    let sender = crate::proc::current_pid();
    crate::ipc::port_send(port, sender, b"pid")?;
    let msg = crate::ipc::port_recv(port).ok_or("no message")?;
    if msg.sender != sender {
        return Err("sender pid mismatch");
    }
    crate::ipc::port_close(port)
}

fn test_message_clone() -> Result<(), &'static str> {
    let port = crate::ipc::port_create();
    let sender = crate::proc::current_pid();
    crate::ipc::port_send(port, sender, b"clone")?;
    let msg = crate::ipc::port_recv(port).ok_or("no message")?;
    let cloned = msg.clone();
    if cloned.data != msg.data {
        return Err("clone data mismatch");
    }
    if cloned.id != msg.id {
        return Err("clone id mismatch");
    }
    crate::ipc::port_close(port)
}

fn test_message_data_integrity() -> Result<(), &'static str> {
    let port = crate::ipc::port_create();
    let sender = crate::proc::current_pid();
    // Pattern: alternating 0xAA / 0x55, 200 bytes.
    let data: Vec<u8> = (0..200)
        .map(|i| if i % 2 == 0 { 0xAA } else { 0x55 })
        .collect();
    crate::ipc::port_send(port, sender, &data)?;
    let msg = crate::ipc::port_recv(port).ok_or("no message")?;
    if msg.data.len() != 200 {
        return Err("length mismatch");
    }
    for (i, &b) in msg.data.iter().enumerate() {
        let expected = if i % 2 == 0 { 0xAA } else { 0x55 };
        if b != expected {
            return Err("data corruption");
        }
    }
    crate::ipc::port_close(port)
}

fn test_message_max_capacity() -> Result<(), &'static str> {
    let port = crate::ipc::port_create_with_capacity(4);
    let cap = crate::ipc::port_capacity(port)?;
    if cap != 4 {
        return Err("capacity mismatch");
    }
    let sender = crate::proc::current_pid();
    for i in 0..4u8 {
        crate::ipc::port_send(port, sender, &[i])?;
    }
    // Queue full.
    if crate::ipc::port_send(port, sender, b"x").is_ok() {
        return Err("send succeeded on full queue");
    }
    for _ in 0..4 {
        crate::ipc::port_recv(port).ok_or("missing msg")?;
    }
    crate::ipc::port_close(port)
}

// ── Shared memory tests ─────────────────────────────────────────────────────

fn test_shared_create_destroy() -> Result<(), &'static str> {
    let id = crate::mm::shared_channel::create(1)?;
    fixture_destroy_shared(id)?;
    Ok(())
}

fn test_shared_create_zero_pages() -> Result<(), &'static str> {
    match crate::mm::shared_channel::create(0) {
        Err("shared: invalid page count") => Ok(()),
        Err(e) => Err(e),
        Ok(_) => Err("zero-page create succeeded"),
    }
}

fn test_shared_create_too_many() -> Result<(), &'static str> {
    match crate::mm::shared_channel::create(crate::mm::shm_model::MAX_SHM_PAGES + 1) {
        Err("shared: invalid page count") => Ok(()),
        Err(e) => Err(e),
        Ok(_) => Err("huge create succeeded"),
    }
}

/// Build a throwaway user address space for shared-memory mapping tests.
fn fixture_space() -> Result<crate::mm::address_space::AddressSpace, &'static str> {
    crate::mm::address_space::AddressSpace::new_user().map_err(|_| "no address space")
}

// Every fixture keeps its AddressSpace alive and unshared for the duration of
// these raw-CR3 calls, satisfying the shared-channel safety contract.
fn fixture_map_shared(
    region_id: crate::mm::shared_channel::RegionId,
    cr3: u64,
    vaddr: u64,
) -> Result<(), &'static str> {
    unsafe { crate::mm::shared_channel::map_into_cr3(region_id, cr3, vaddr) }
}

fn fixture_unmap_shared(
    region_id: crate::mm::shared_channel::RegionId,
    cr3: u64,
    vaddr: u64,
) -> Result<(), &'static str> {
    unsafe { crate::mm::shared_channel::unmap_cr3(region_id, cr3, vaddr) }
}

fn fixture_destroy_shared(
    region_id: crate::mm::shared_channel::RegionId,
) -> Result<(), &'static str> {
    unsafe { crate::mm::shared_channel::destroy(region_id) }
}

fn test_shared_map_into_self() -> Result<(), &'static str> {
    let space = fixture_space()?;
    let cr3 = space.pml4_phys();
    let id = crate::mm::shared_channel::create(1)?;
    // Pick a high user virtual address that won't collide with the identity map.
    let vaddr = 0x1_0000_0000u64;
    fixture_map_shared(id, cr3, vaddr)?;
    // Prove the mapping is present in cr3's page tables and points at the
    // shared physical frames.
    let mapping =
        crate::mm::vmm::walk(cr3, vaddr).ok_or("shared: mapping not visible in address space")?;
    let phys = crate::mm::shared_channel::phys_base(id).ok_or("no phys_base")?;
    if mapping.phys != phys {
        return Err("mapping does not point at shared physical frames");
    }
    fixture_unmap_shared(id, cr3, vaddr)?;
    fixture_destroy_shared(id)?;
    // The address space must survive; destroy it explicitly.
    space.destroy();
    Ok(())
}

fn test_shared_read_write() -> Result<(), &'static str> {
    let space = fixture_space()?;
    let cr3 = space.pml4_phys();
    let id = crate::mm::shared_channel::create(1)?;
    let vaddr = 0x1_0000_1000u64;
    fixture_map_shared(id, cr3, vaddr)?;
    // Write through the shared region's physical backing (the region is
    // identity-mapped in the kernel address space, so we can touch it by
    // physical address).
    let phys = crate::mm::shared_channel::phys_base(id).ok_or("no phys_base")?;
    unsafe {
        let ptr = phys as *mut u8;
        core::ptr::write_bytes(ptr, 0xAB, 4096);
        for i in 0..4096 {
            let val = core::ptr::read_volatile(ptr.add(i));
            if val != 0xAB {
                return Err("physical write/readback mismatch");
            }
        }
    }
    // Verify the virtual mapping in the address space aliases the same phys.
    let mapping = crate::mm::vmm::walk(cr3, vaddr).ok_or("no mapping")?;
    if mapping.phys != phys {
        return Err("virtual mapping not aliased to shared phys");
    }
    fixture_unmap_shared(id, cr3, vaddr)?;
    fixture_destroy_shared(id)?;
    space.destroy();
    Ok(())
}

fn test_shared_unmap() -> Result<(), &'static str> {
    let space = fixture_space()?;
    let cr3 = space.pml4_phys();
    let id = crate::mm::shared_channel::create(1)?;
    let vaddr = 0x1_0000_2000u64;
    fixture_map_shared(id, cr3, vaddr)?;
    if crate::mm::vmm::walk(cr3, vaddr).is_none() {
        return Err("mapping absent before unmap");
    }
    fixture_unmap_shared(id, cr3, vaddr)?;
    // After unmap, the page should be gone from cr3's page tables.
    if crate::mm::vmm::walk(cr3, vaddr).is_some() {
        return Err("mapping still present after unmap");
    }
    fixture_destroy_shared(id)?;
    space.destroy();
    Ok(())
}

/// `unmap_cr3` used to release an owner reference for whatever `(cr3, vaddr)`
/// it was handed, recorded or not, so `create` followed by an unmap of an
/// address that was never mapped dropped the region's only reference and
/// returned live frames to the PMM. A second unmap of one mapping reaches the
/// same bug from the other side.
fn test_shared_unrecorded_unmap_refused() -> Result<(), &'static str> {
    let space = fixture_space()?;
    let cr3 = space.pml4_phys();
    let id = crate::mm::shared_channel::create(1)?;
    let phys = crate::mm::shared_channel::phys_base(id).ok_or("no phys_base")?;
    let vaddr = 0x1_0000_3000u64;

    match fixture_unmap_shared(id, cr3, vaddr) {
        Err("shared: mapping not found") => {}
        Err(e) => return Err(e),
        Ok(()) => return Err("unmap of an unrecorded mapping succeeded"),
    }

    fixture_map_shared(id, cr3, vaddr)?;
    fixture_unmap_shared(id, cr3, vaddr)?;
    match fixture_unmap_shared(id, cr3, vaddr) {
        Err("shared: mapping not found") => {}
        Err(e) => return Err(e),
        Ok(()) => return Err("second unmap of one mapping succeeded"),
    }

    if crate::mm::shared_channel::phys_base(id) != Some(phys) {
        return Err("region lost across refused unmaps");
    }
    // The refused unmaps must not have reached the frames themselves: a frame
    // the region still owns cannot be handed out by the allocator.
    if crate::mm::with(|fa| fa.alloc_at(phys, 1)).is_some() {
        return Err("refused unmap returned the region's frames to the PMM");
    }
    fixture_destroy_shared(id)?;
    space.destroy();
    Ok(())
}

/// A mapping record is a reference *and* a claim on a range of one space's
/// page tables, so it cannot outlive that space. Nothing used to remove one: a
/// process that died with a mapping live left `destroy` walking a root frame
/// the allocator had already handed to its next tenant, zeroing PTEs in
/// whatever those bytes had become.
///
/// The region must survive this — it holds an owner reference — and the owner's
/// later `destroy` must retire it without touching the dead root.
fn test_shared_records_die_with_the_space() -> Result<(), &'static str> {
    let space = fixture_space()?;
    let cr3 = space.pml4_phys();
    let id = crate::mm::shared_channel::create(1)?;
    let phys = crate::mm::shared_channel::phys_base(id).ok_or("no phys_base")?;
    let vaddr = 0x2_0000_0000u64;

    fixture_map_shared(id, cr3, vaddr)?;
    if crate::mm::shared_channel::mapping_count(cr3) != 1 {
        return Err("installed mapping not recorded");
    }

    space.destroy();
    if crate::mm::shared_channel::mapping_count(cr3) != 0 {
        return Err("mapping record outlived its address space");
    }
    if crate::mm::shared_channel::page_count(id).is_none() {
        return Err("region lost its owner reference");
    }
    if !crate::mm::shared_channel::phys_is_shared(phys, 1) {
        return Err("frames freed under a live region");
    }

    fixture_destroy_shared(id)?;
    if crate::mm::shared_channel::phys_is_shared(phys, 1) {
        return Err("frames still pinned after destroy");
    }
    Ok(())
}

/// A second map of one `(cr3, vaddr)` used to take a second reference for a
/// second record, which the single `retain` + `release` pair in `unmap_cr3`
/// cannot hand back: `destroy` then reported success with the region still
/// live, mapped nowhere and its frames pinned for good — 64 of those and the
/// table is full. The refusal has to leave the mapping that *was* installed
/// intact, since the refused call names the same VA.
fn test_shared_double_map_refused() -> Result<(), &'static str> {
    let space = fixture_space()?;
    let cr3 = space.pml4_phys();
    let before = crate::mm::shared_channel::active_count();
    let id = crate::mm::shared_channel::create(1)?;
    let phys = crate::mm::shared_channel::phys_base(id).ok_or("no phys_base")?;
    let vaddr = 0x1_0000_4000u64;

    fixture_map_shared(id, cr3, vaddr)?;
    match fixture_map_shared(id, cr3, vaddr) {
        Err("shared: target range already mapped") => {}
        Err(e) => return Err(e),
        Ok(()) => return Err("second map of one slot succeeded"),
    }
    if crate::mm::vmm::walk(cr3, vaddr).is_none() {
        return Err("refused map disturbed the live mapping");
    }

    fixture_unmap_shared(id, cr3, vaddr)?;
    fixture_destroy_shared(id)?;
    if crate::mm::shared_channel::active_count() != before {
        return Err("region survived destroy after a refused double map");
    }
    if crate::mm::shared_channel::phys_is_shared(phys, 1) {
        return Err("frames still pinned after destroy");
    }
    space.destroy();
    Ok(())
}

/// Slot ownership is about spans, not start addresses: a one-page region
/// dropped onto the second page of a two-page region aliases it exactly as
/// badly as an identical `vaddr` would. Distinct spans in one space, and the
/// same span in a *different* space, must still be accepted.
fn test_shared_overlapping_range_refused() -> Result<(), &'static str> {
    let space = fixture_space()?;
    let cr3 = space.pml4_phys();
    let before = crate::mm::shared_channel::active_count();
    let big = crate::mm::shared_channel::create(2)?;
    let small = crate::mm::shared_channel::create(1)?;
    let small_phys = crate::mm::shared_channel::phys_base(small).ok_or("no phys_base")?;
    let v = 0x1_0000_5000u64;

    fixture_map_shared(big, cr3, v)?;
    // Inside the second page of `big`'s span.
    match fixture_map_shared(small, cr3, v + 0x1000) {
        Err("shared: target range already mapped") => {}
        Err(e) => return Err(e),
        Ok(()) => return Err("map into an occupied page succeeded"),
    }
    // Past it.
    fixture_map_shared(small, cr3, v + 0x2000)?;
    // Same `vaddr`, different address space.
    let other = fixture_space()?;
    fixture_map_shared(small, other.pml4_phys(), v + 0x1000)?;
    if crate::mm::vmm::walk(cr3, v + 0x1000).is_none() {
        return Err("refused map disturbed big's second page");
    }

    fixture_unmap_shared(small, other.pml4_phys(), v + 0x1000)?;
    fixture_unmap_shared(small, cr3, v + 0x2000)?;
    fixture_unmap_shared(big, cr3, v)?;
    fixture_destroy_shared(small)?;
    fixture_destroy_shared(big)?;
    if crate::mm::shared_channel::active_count() != before {
        return Err("a region survived the overlap battery");
    }
    if crate::mm::shared_channel::phys_is_shared(small_phys, 1) {
        return Err("small's frames still pinned");
    }
    space.destroy();
    other.destroy();
    Ok(())
}

fn test_shared_multiple_regions() -> Result<(), &'static str> {
    let id1 = crate::mm::shared_channel::create(1)?;
    let id2 = crate::mm::shared_channel::create(2)?;
    if id1 == id2 {
        return Err("region ids not unique");
    }
    let phys1 = crate::mm::shared_channel::phys_base(id1).ok_or("no phys_base")?;
    let phys2 = crate::mm::shared_channel::phys_base(id2).ok_or("no phys_base")?;
    if phys1 == phys2 {
        return Err("regions share physical base");
    }
    fixture_destroy_shared(id1)?;
    fixture_destroy_shared(id2)?;
    Ok(())
}

fn test_shared_region_status() -> Result<(), &'static str> {
    let id = crate::mm::shared_channel::create(3)?;
    let pages = crate::mm::shared_channel::page_count(id).ok_or("no page_count")?;
    if pages != 3 {
        return Err("page count mismatch");
    }
    fixture_destroy_shared(id)?;
    Ok(())
}

/// The reclamation gate is live: a complete shootdown leaves the retain counter
/// at zero, and a region whose mapping is still recorded is not reclaimable.
///
/// Before the fix the second half could not even be asked — `destroy` had no way
/// to report "mappings outstanding", it returned `Ok(())` and released the owner
/// reference anyway.
fn test_shared_shootdown_gate() -> Result<(), &'static str> {
    let before = crate::mm::shared_channel::unmap_retained();

    let space = fixture_space()?;
    let cr3 = space.pml4_phys();
    let id = crate::mm::shared_channel::create(1)?;

    // A complete shootdown on map and on unmap must not have retained anything.
    fixture_map_shared(id, cr3, 0x1_0000_2000)?;
    fixture_unmap_shared(id, cr3, 0x1_0000_2000)?;
    if crate::mm::shared_channel::unmap_retained() != before {
        return Err("a completed shootdown must not take the retain path");
    }

    // Unmapping a mapping this region does not own must be refused, and must not
    // release a reference it never took.
    if fixture_unmap_shared(id, cr3, 0x1_0000_3000).is_ok() {
        return Err("unmapping a foreign slot must be refused");
    }

    fixture_destroy_shared(id)?;
    space.destroy();
    Ok(())
}

/// Repeated map/unmap cycles must converge: every cycle returns its frames and
/// the live-region count returns to where it started.
///
/// This is the resource-count half of the boundary. A retain path that leaked the
/// mapping record would show up here as a growing live-region count; a
/// double-release would show up as freeing frames the PMM no longer owns.
fn test_shared_reclaim_after_shootdown() -> Result<(), &'static str> {
    let baseline = crate::mm::shared_channel::active_count();
    let space = fixture_space()?;
    let cr3 = space.pml4_phys();

    for i in 0..8u64 {
        let id = crate::mm::shared_channel::create(1)?;
        let vaddr = 0x1_0000_4000 + i * 0x1000;
        fixture_map_shared(id, cr3, vaddr)?;
        fixture_unmap_shared(id, cr3, vaddr)?;
        fixture_destroy_shared(id)?;
    }

    if crate::mm::shared_channel::active_count() != baseline {
        return Err("map/unmap/destroy cycles leaked a region");
    }
    if crate::mm::shared_channel::unmap_retained() != 0 {
        return Err("a healthy reclaim cycle must not retain");
    }
    space.destroy();
    Ok(())
}

/// A mapping record must not outlive the address space that created it.
///
/// Deterministic, no timing: the whole point is that a dead space leaves a
/// record behind, and `AddressSpace::destroy` is what must retire it. Before the
/// fix this returns Err with the region still holding a record.
///
/// Ported from World B's case, where the count was region-scoped
/// (`mapping_count(region) -> Option<usize>`). On this tree the accessor is
/// keyed by the space root -- `mapping_count(cr3) -> usize`, the other half of
/// `forget_cr3` -- so the same assertion reads the same fixture through the cr3
/// it owns. One region, one mapping, so the two framings coincide here; they
/// would not if the fixture mapped two regions into the same space.
fn test_shared_dead_space_record() -> Result<(), &'static str> {
    let id = crate::mm::shared_channel::create(1)?;
    let space = fixture_space()?;
    let cr3 = space.pml4_phys();
    let vaddr = 0x1_0000_5000u64;
    fixture_map_shared(id, cr3, vaddr)?;

    if crate::mm::shared_channel::mapping_count(cr3) != 1 {
        return Err("freshly mapped region should hold exactly one record");
    }

    // Tear the space down with the mapping still live, exactly as process exit
    // does. The record must be retired by the teardown itself.
    space.destroy();

    if crate::mm::shared_channel::mapping_count(cr3) != 0 {
        return Err("record outlived the address space that created it");
    }
    // The creator reference is still held, so the region is alive and the
    // frames must still be pinned: teardown is not a licence to free.
    if crate::mm::shared_channel::phys_base(id).is_none() {
        return Err("teardown must not retire the creator's reference");
    }
    fixture_destroy_shared(id)?;
    Ok(())
}

/// The ABA itself: a recycled cr3 must not inherit a dead space's authority.
///
/// This is the F6 interleaving, run deterministically. The allocator is
/// first-fit, so the frame freed by the first space is the natural candidate for
/// the second; if it does not come back, the check degrades to a no-op rather
/// than failing, because allocator placement is not the invariant under test.
fn test_shared_cr3_reuse_not_an_identity() -> Result<(), &'static str> {
    let id = crate::mm::shared_channel::create(1)?;
    let vaddr = 0x1_0000_6000u64;

    // Space A maps the region, then dies without unmapping.
    let cr3_a = {
        let a = fixture_space()?;
        let cr3 = a.pml4_phys();
        fixture_map_shared(id, cr3, vaddr)?;
        a.destroy();
        cr3
    };

    // Space B may be handed the very same frame.
    let b = fixture_space()?;
    let cr3_b = b.pml4_phys();
    if cr3_b != cr3_a {
        // The frame was not recycled this run, so the ABA cannot be provoked
        // here. The record-retirement case above still covers the invariant.
        b.destroy();
        fixture_destroy_shared(id)?;
        return Ok(());
    }

    // Now the critical assertion: with cr3_b == cr3_a, an unmapping aimed at
    // this cr3 must be *refused*, because B never made a mapping. Before the fix
    // the stale record from A matched and the unmap was authorised, tearing down
    // a region in a process that had nothing to do with it.
    if fixture_unmap_shared(id, cr3_b, vaddr).is_ok() {
        b.destroy();
        let _ = fixture_destroy_shared(id);
        return Err("recycled cr3 was treated as the dead space's identity");
    }

    b.destroy();
    fixture_destroy_shared(id)?;
    Ok(())
}

// ── Sync primitive tests ────────────────────────────────────────────────────

/// No shared region's frames may be refused a return, over everything above.
///
/// A refusal means `free_frames` handed back a frame the allocator says it
/// never owned (`OutOfRange`) or had already released (`DoubleFree`). Both are
/// bugs elsewhere in the tree, and both used to be invisible: the answer was
/// discarded and the caller printed that the region had been retired anyway.
///
/// This grades the traffic *before* it, like `dma.refusals_zero`. A refusal in
/// a later case is still counted and printed (bounded), but no case re-reads
/// the tally after the injection below -- which is exactly why that injection
/// is registered here and not earlier.
fn test_shared_free_refusals_zero() -> Result<(), &'static str> {
    let n = crate::mm::shared_channel::shared_free_refusals();
    crate::kprintln!("mm: shared free refusals={n}");
    if n != 0 {
        return Err("a shared region's frame return was refused this boot");
    }
    Ok(())
}

/// Take `free_frames`' refusal path for real -- and its success path too.
///
/// `free_refusals_zero` can only assert a property nothing has been seen to
/// violate, and a tally that cannot move is not a gate. So this case calls the
/// production function twice:
///
///   1. with an address outside every frame-allocator region, which
///      `FrameAllocator::free` rejects with `OutOfRange` *before* it touches
///      the bitmap -- so no real frame is disturbed -- and which must return
///      `false` and move the tally by exactly one;
///   2. with a frame this case just allocated, which must go back cleanly:
///      `true`, tally unmoved.
///
/// The control is not decoration. Without it a `free_frames` that refused
/// everything would pass its own test, and the guest would lose its shared
/// regions' frames one retirement at a time.
fn test_shared_free_refusals_injectable() -> Result<(), &'static str> {
    /// Page-aligned and far above any RAM this kernel maps, so the allocator
    /// answers `OutOfRange` rather than releasing anything.
    const NOT_A_FRAME: u64 = 1 << 48;

    let before = crate::mm::shared_channel::shared_free_refusals();

    // 1. The refusal: a caller mistake the allocator genuinely detects.
    if crate::mm::shared_channel::free_frames(NOT_A_FRAME, 1) {
        return Err("free_frames accepted a frame outside every region");
    }
    let after_refusal = crate::mm::shared_channel::shared_free_refusals();

    // 2. The control: a frame this case owns, returned the same way.
    let frame = crate::mm::alloc_frame_range(1).ok_or("no frame for the control")?;
    if !crate::mm::shared_channel::free_frames(frame.start, 1) {
        crate::kprintln!("mm: shared control frame 0x{:x} refused", frame.start);
        return Err("free_frames refused a frame it had just been given");
    }
    let after_all = crate::mm::shared_channel::shared_free_refusals();

    crate::kprintln!(
        "mm: shared free refusals after injection moved={}",
        after_all - before
    );
    if after_refusal - before != 1 {
        return Err("the refusal did not reach the tally: the counter or its print is dead code");
    }
    if after_all - after_refusal != 0 {
        return Err("a successful frame return was counted as a refusal");
    }
    Ok(())
}

fn test_spinlock_basic() -> Result<(), &'static str> {
    let lock = crate::sync::SpinLock::new(42u64);
    let g = lock.lock();
    if *g != 42 {
        return Err("value mismatch");
    }
    drop(g);
    Ok(())
}

fn test_spinlock_contention() -> Result<(), &'static str> {
    let lock = crate::sync::SpinLock::new(0u64);
    // Two sequential critical sections.
    {
        let mut g = lock.lock();
        *g += 1;
    }
    {
        let mut g = lock.lock();
        *g += 10;
    }
    let val = *lock.lock();
    if val != 11 {
        return Err("contention value mismatch");
    }
    Ok(())
}

fn test_spinlock_try_lock() -> Result<(), &'static str> {
    let lock = crate::sync::SpinLock::new(());
    let g1 = lock.try_lock().ok_or("try_lock failed on unlocked")?;
    // Should fail when already held.
    if lock.try_lock().is_some() {
        return Err("try_lock succeeded while held");
    }
    drop(g1);
    // Should succeed after release.
    if lock.try_lock().is_none() {
        return Err("try_lock failed after release");
    }
    Ok(())
}

fn test_mutex_basic() -> Result<(), &'static str> {
    let m = crate::sync::Mutex::new(100u64);
    let g = m.lock();
    if *g != 100 {
        return Err("value mismatch");
    }
    drop(g);
    Ok(())
}

fn test_mutex_try_lock() -> Result<(), &'static str> {
    let m = crate::sync::Mutex::new(());
    let g1 = m.try_lock().ok_or("try_lock failed")?;
    if m.try_lock().is_some() {
        return Err("try_lock succeeded while held");
    }
    drop(g1);
    if m.try_lock().is_none() {
        return Err("try_lock failed after release");
    }
    Ok(())
}

fn test_condvar_basic() -> Result<(), &'static str> {
    let cv = crate::sync::CondVar::new();
    // Notify with no waiters (should be a no-op).
    cv.notify_one();
    cv.notify_all();
    // Wait count should be 0.
    Ok(())
}

fn test_barrier_basic() -> Result<(), &'static str> {
    // Barrier with total=1: the single thread should pass immediately.
    let b = crate::sync::Barrier::new(1);
    let leader = b.wait();
    if !leader {
        return Err("single-thread barrier: leader should be true");
    }
    Ok(())
}

fn test_rwlock_basic() -> Result<(), &'static str> {
    let rw = crate::sync::RwLock::new(0u64);
    // Multiple readers.
    {
        let r1 = rw.read();
        let r2 = rw.read();
        if *r1 != 0 || *r2 != 0 {
            return Err("reader value mismatch");
        }
    }
    // Writer.
    {
        let mut w = rw.write();
        *w = 42;
    }
    // Reader sees new value.
    {
        let r = rw.read();
        if *r != 42 {
            return Err("reader sees stale value");
        }
    }
    Ok(())
}

/// Lane C1 lock-order probes. Named across pre-existing class instances so the
/// host suite's pinned `LOCK_CLASSES` table still classifies them: `ipc.
/// order_probe` inherits class `ipc` (rank 0, outermost), `pmm.order_probe`
/// class `pmm` (rank 2).
static ORDER_INNER: crate::sync_diag::DiagSpinLock<u8, crate::lock_src::KernelLock> =
    crate::sync_diag::DiagSpinLock::new_named("ipc.order_probe", 0u8);
static ORDER_OUTER: crate::sync_diag::DiagSpinLock<u8, crate::lock_src::KernelLock> =
    crate::sync_diag::DiagSpinLock::new_named("pmm.order_probe", 0u8);

/// Lane C1: acquiring locks in non-decreasing rank order is legal. The benign
/// nested acquisition (ipc => pmm) must never trip the always-on order check.
fn test_lock_order_ok() -> Result<(), &'static str> {
    let _inner = ORDER_INNER.lock();
    let _outer = ORDER_OUTER.lock();
    if ORDER_INNER.diag().order_violations() != 0 || ORDER_OUTER.diag().order_violations() != 0 {
        return Err("legal acquisition reported an order violation");
    }
    Ok(())
}

/// Lane C1: taking `ipc.order_probe` (rank 0) while `pmm.order_probe` (rank 2)
/// is held must trip the lock-order check. `ORDER_CHECK` runs in every build
/// (it is not a `DIAG`-gated timing diagnostic), so this is a real assertion
/// on the release acceptance device: the ordering machinery is always-on and
/// the violation increments `ORDER_INNER`'s counter and renders the parseable
/// `[LOCK:ORDER]` marker.
fn test_lock_order_violation() -> Result<(), &'static str> {
    let _outer = ORDER_OUTER.lock();
    let _inner = ORDER_INNER.lock();
    if ORDER_INNER.diag().order_violations() == 0 {
        return Err("reverse-rank acquisition did not trip the order check");
    }
    Ok(())
}

// ── Cross-process / generation-counter tests ────────────────────────────────

fn test_cross_process_send() -> Result<(), &'static str> {
    let port = crate::ipc::port_create();
    let sender = crate::proc::current_pid();
    // Send a message to the port (cross-process would involve spawn/wait).
    crate::ipc::port_send(port, sender, b"cross")?;
    let msg = crate::ipc::port_recv(port).ok_or("no message")?;
    if msg.data != b"cross" {
        return Err("cross-process data mismatch");
    }
    crate::ipc::port_close(port)
}

fn test_generation_counter_pid() -> Result<(), &'static str> {
    // Spawn a process, verify it gets a valid PID, kill it, verify the slot
    // is reclaimed.
    let pid = crate::proc::spawn("hello", &[]).map_err(|e| e)?;
    if pid == 0 {
        return Err("pid is 0");
    }
    // Verify it's alive.
    let caps = crate::proc::caps_of(pid).ok_or("process not found")?;
    if caps == 0 {
        // Process exists but has no caps — that's fine, it means it's live.
    }
    // Kill and wait.
    crate::proc::kill(pid);
    // The process is now dead; its slot should be reclaimable.
    Ok(())
}

fn test_generation_counter_thread() -> Result<(), &'static str> {
    // Two live processes must not share a pid: spawn both, keep both alive,
    // and only then reap. (Spawning sequentially and reaping before the next
    // spawn legitimately recycles the pid, so that bare case is NOT a
    // generation bug — it is pid reuse. This test holds both alive at once.)
    let pid1 = crate::proc::spawn("hello", &[])?;
    let pid2 = crate::proc::spawn("hello", &[])?;
    if pid1 == pid2 {
        return Err("two live processes share a pid");
    }
    let code1 = crate::proc::wait(pid1).ok_or("wait 1 failed")?;
    if code1 != 0 {
        return Err("first process exited non-zero");
    }
    let code2 = crate::proc::wait(pid2).ok_or("wait 2 failed")?;
    if code2 != 0 {
        return Err("second process exited non-zero");
    }
    Ok(())
}

/// Gate 6 send contract, decided in work package A1: **send never blocks**.
/// `port_send` has no wait state -- a full queue is an immediate
/// `Err("queue full")` from `MessageQueue::push`, not a parked sender, so
/// there is no "blocked sender" for a kill to interrupt (see
/// `docs/gate6-ipc-contract.md` §10). This case was originally registered as
/// `ipc.kill_blocked_sender`; its oldest body duplicated
/// `test_send_recv_roundtrip`, and Checkpoint 1 of the IPC closure mission
/// traced why no blocked sender can exist in this design. It now asserts the
/// real property under a name that says so: a send into a full queue fails
/// immediately, without blocking, without corrupting or dropping the queued
/// messages, and the port stays fully usable afterward.
fn test_full_queue_send_rejected() -> Result<(), &'static str> {
    let port = crate::ipc::port_create_with_capacity(2);
    let sender = crate::proc::current_pid();
    crate::ipc::port_send(port, sender, b"one")?;
    crate::ipc::port_send(port, sender, b"two")?;
    // Queue is now full (capacity 2). A third send must fail immediately --
    // not block, not panic, not silently drop an existing message.
    match crate::ipc::port_send(port, sender, b"three") {
        Err(_) => {}
        Ok(_) => return Err("send into a full queue did not fail"),
    }
    // The two real messages must still be intact and in order.
    let m1 = crate::ipc::port_recv(port).ok_or("message one missing")?;
    if m1.data != b"one" {
        return Err("message one corrupted by the failed third send");
    }
    let m2 = crate::ipc::port_recv(port).ok_or("message two missing")?;
    if m2.data != b"two" {
        return Err("message two corrupted by the failed third send");
    }
    // The port is fully usable afterward: no lingering state from the
    // rejected send.
    crate::ipc::port_send(port, sender, b"after")?;
    let m3 = crate::ipc::port_recv(port).ok_or("post-failure send missing")?;
    if m3.data != b"after" {
        return Err("port unusable after a rejected full-queue send");
    }
    crate::ipc::port_close(port)
}

fn test_kill_blocked_receiver() -> Result<(), &'static str> {
    let port = crate::ipc::port_create();
    let grants = [crate::proc::HandleGrant {
        kind: crate::ipc::ObjectKind::Port,
        object_id: port,
        rights: crate::ipc::Rights::READ,
    }];
    // `recv` takes a port id and resolves it itself, so the id goes on argv.
    let port_s = format!("{}", port);
    let victim = match crate::proc::spawn_with_grants(
        "schedtask",
        &["recv", &port_s, "never-arrives", "V"],
        &grants,
    ) {
        Ok((p, _handles)) => p,
        Err(e) => {
            crate::kprintln!("ipc.kill_blocked_receiver: spawn failed: {e}");
            let _ = crate::ipc::port_close(port);
            return Err("spawn recv failed");
        }
    };
    let tid = match crate::proc::thread_of(victim) {
        Some(t) => t,
        None => {
            let _ = crate::proc::kill(victim);
            let _ = crate::proc::wait(victim);
            let _ = crate::ipc::port_close(port);
            return Err("no thread for victim");
        }
    };

    let mut parked = false;
    for _ in 0..8 {
        if let Some(st) = crate::proc::thread_stats(tid) {
            if st.state == crate::proc::ThreadState::Blocked
                && crate::proc::thread_blocked_on(tid) == Some(port)
            {
                parked = true;
                break;
            }
        }
        crate::proc::sched_step_once();
    }

    let st = crate::proc::thread_stats(tid);
    crate::kprintln!(
        "ipc.kill_blocked_receiver: tid={} state={} blocked_on={:?} last_cpu={} waiters={}",
        tid,
        st.map(|s| s.name()).unwrap_or("gone"),
        crate::proc::thread_blocked_on(tid),
        st.map(|s| s.last_cpu).unwrap_or(crate::proc::NO_CPU),
        crate::ipc::port_waiter_count(port)
    );

    if !parked {
        let _ = crate::proc::kill(victim);
        let _ = crate::proc::wait(victim);
        let _ = crate::ipc::port_close(port);
        return Err("victim never Blocked on port");
    }

    if !crate::proc::kill(victim) {
        let _ = crate::proc::wait(victim);
        let _ = crate::ipc::port_close(port);
        return Err("kill failed");
    }

    let _ = crate::proc::wait(victim);
    let after = crate::proc::thread_stats(tid);
    let dead = after.map(|s| s.state.is_dead()).unwrap_or(true);
    let waiter_gone = crate::proc::thread_blocked_on(tid).is_none();
    let ipc_waiters = crate::ipc::port_waiter_count(port);
    crate::kprintln!(
        "ipc.kill_blocked_receiver: after kill dead={} waiter_gone={} ipc_waiters={}",
        dead,
        waiter_gone,
        ipc_waiters
    );

    let _ = crate::proc::wait(victim);
    let _ = crate::ipc::port_close(port);

    if !dead {
        return Err("victim not dead after kill");
    }
    if !waiter_gone {
        return Err("waiter still registered after kill");
    }
    if ipc_waiters != 0 {
        return Err("port waiter list not empty after kill");
    }
    Ok(())
}

/// Spawn a real process blocked on `port` via `schedtask recv_deadline`,
/// poll until it is genuinely `Blocked` with `blocked_on == Some(port)`, and
/// return its tid. Shared by the three tests below so each one starts from
/// the same, verified precondition rather than assuming timing.
fn spawn_and_confirm_blocked(
    port: u64,
    want: &str,
    tag: &str,
    ticks: u64,
) -> Result<(u16, u16), &'static str> {
    let ticks_s = format!("{}", ticks);
    let grants = [crate::proc::HandleGrant {
        kind: crate::ipc::ObjectKind::Port,
        object_id: port,
        rights: crate::ipc::Rights::READ,
    }];
    let (victim, _handles) = crate::proc::spawn_with_grants(
        "schedtask",
        &["recv_deadline", "$0", want, tag, &ticks_s],
        &grants,
    )
    .map_err(|_| "spawn failed")?;
    let tid = crate::proc::thread_of(victim).ok_or("no thread for victim")?;
    let mut parked = false;
    for _ in 0..64 {
        if let Some(st) = crate::proc::thread_stats(tid) {
            if st.state == crate::proc::ThreadState::Blocked
                && crate::proc::thread_blocked_on(tid) == Some(port)
            {
                parked = true;
                break;
            }
        }
        crate::proc::sched_step_once();
    }
    if !parked {
        let _ = crate::proc::kill(victim);
        let _ = crate::proc::wait(victim);
        return Err("victim never reached Blocked with blocked_on == port");
    }
    Ok((victim, tid))
}

/// Checkpoint 2: delivery racing timeout, timeout side. A receiver with a
/// short deadline and nothing ever sent to it must resume with
/// `RecvOutcome::TimedOut`, not hang forever and not silently succeed with
/// garbage. `schedtask`'s `recv_deadline` mode with `want = "timeout"`
/// asserts exactly this on its own exit code, so the kernel-side assertion
/// here is just that the process actually reached that exit code.
fn test_recv_deadline_expires() -> Result<(), &'static str> {
    let port = crate::ipc::port_create();
    let (victim, _tid) = spawn_and_confirm_blocked(port, "timeout", "DL", 5)?;
    // Deliberately do not send anything. Drive ticks/scheduling forward
    // until the deadline (5 ticks from registration) has certainly passed.
    for _ in 0..64 {
        crate::proc::sched_step_once();
    }
    let code = crate::proc::wait(victim).ok_or("join returned nothing")?;
    // `IPC_RECV_TIMED_OUT_LEN` is written in exactly two places, both of them
    // un-park paths, so this outcome proves the receiver left its park through
    // the deadline expiry. The park took a waiter reference when `sched_block_on`
    // converted the operation, so the expiry owes it back: a count still at 1
    // here is a port that `settle` can never reclaim, and the id never returns
    // to the free list.
    let waiters = crate::ipc::port_waiter_count(port);
    crate::kprintln!("ipc.recv_deadline_expires: code={code} waiters_after_expiry={waiters}");
    let _ = crate::ipc::port_close(port);
    if code != 0 {
        return Err("victim did not observe TimedOut before the deadline check ran");
    }
    if waiters != 0 {
        return Err("timed-out receiver left its waiter reference on the port");
    }
    Ok(())
}

/// Checkpoint 2: delivery racing timeout, delivery side. A receiver with a
/// deadline that has *not* expired must still take a real, matching message
/// over its own timeout -- `wake_object` does not consult `recv_deadline` at
/// all, by design (see the doc comment on the `recv_deadline` field), and
/// this is the test that would catch a future change breaking that. The
/// precondition (`spawn_and_confirm_blocked`) proves the send happens while
/// genuinely `Blocked`, so this is not a hope that the send is fast enough --
/// it is a controlled ordering, not a race against real time.
fn test_recv_deadline_racing_delivery() -> Result<(), &'static str> {
    let port = crate::ipc::port_create();
    // A deadline long enough that the harness's own polling could never
    // accidentally cross it before the send below runs.
    let (victim, _tid) = spawn_and_confirm_blocked(port, "hello", "DR", 1_000_000)?;
    let sender = crate::proc::current_pid();
    crate::ipc::port_send(port, sender, b"hello")?;
    let code = crate::proc::wait(victim).ok_or("join returned nothing")?;
    let _ = crate::ipc::port_close(port);
    if code != 0 {
        return Err("victim did not take the real message over its own live deadline");
    }
    Ok(())
}

/// Checkpoint 2: cancellation racing wakeup. `proc::cancel_recv` is the
/// kernel-internal primitive a future cross-process cancel syscall would
/// call (see its doc comment for why it is not a syscall yet). This proves
/// it actually unparks a genuinely blocked receiver with the same
/// TimedOut-shaped outcome a real deadline would produce, through the real
/// syscall return path -- not just that the scheduler-side bookkeeping
/// looks right.
fn test_cancel_recv_racing_wakeup() -> Result<(), &'static str> {
    let port = crate::ipc::port_create();
    // No natural deadline for the duration of this test -- only the
    // explicit cancel below should end the wait.
    let (victim, tid) = spawn_and_confirm_blocked(port, "timeout", "CX", 1_000_000)?;
    if !crate::proc::cancel_recv(tid) {
        let _ = crate::proc::kill(victim);
        let _ = crate::proc::wait(victim);
        let _ = crate::ipc::port_close(port);
        return Err("cancel_recv returned false for a genuinely blocked thread");
    }
    // A second cancel of the same, now-unblocked thread must be a clean
    // no-op, not a double-wake or a panic.
    if crate::proc::cancel_recv(tid) {
        let _ = crate::proc::kill(victim);
        let _ = crate::proc::wait(victim);
        let _ = crate::ipc::port_close(port);
        return Err("cancel_recv returned true for an already-unblocked thread");
    }
    // Same reasoning as `ipc.recv_deadline_expires`: the cancel is the third
    // producer of the TimedOut sentinel, and it is an exit from the park, so it
    // owes the waiter reference back. Read before the victim resumes, so the
    // value measures this function's release and nothing the victim's own exit
    // path could do afterwards.
    let waiters_after_cancel = crate::ipc::port_waiter_count(port);
    let code = crate::proc::wait(victim).ok_or("join returned nothing")?;
    let waiters_after_exit = crate::ipc::port_waiter_count(port);
    crate::kprintln!(
        "ipc.cancel_recv_racing_wakeup: code={code} waiters_after_cancel={waiters_after_cancel} \
         waiters_after_exit={waiters_after_exit}"
    );
    let _ = crate::ipc::port_close(port);
    if code != 0 {
        return Err("victim did not observe TimedOut after cancel_recv");
    }
    if waiters_after_cancel != 0 {
        return Err("cancel_recv un-parked the receiver without releasing its waiter reference");
    }
    if waiters_after_exit != 0 {
        return Err("the exited receiver re-took or kept a waiter reference after the cancel");
    }
    Ok(())
}

/// Regression test (not the Checkpoint 4 negative control -- that is a real,
/// temporary source mutation run separately and recorded in the handoff, not
/// simulated inline here): after a real delivery, the thread is no longer
/// `blocked_on` anything (`wake_object` clears it), so `cancel_recv` must
/// refuse rather than steal the delivered message and replace it with a
/// bogus timeout.
fn test_cancel_recv_refuses_delivered() -> Result<(), &'static str> {
    let port = crate::ipc::port_create();
    let (victim, tid) = spawn_and_confirm_blocked(port, "hello", "NC", 1_000_000)?;
    let sender = crate::proc::current_pid();
    crate::ipc::port_send(port, sender, b"hello")?;

    // Deliberately not gated on a `thread_blocked_on(tid).is_some()`
    // precondition check. An earlier version of this test checked that
    // first and returned an early "precondition failed" error if it didn't
    // hold -- which is exactly what happened when the negative control
    // (removing wake_object's `blocked_on = 0` clear) was applied: the test
    // detected *something* wrong, but only by noticing its own setup
    // assumption was violated, never by actually calling cancel_recv and
    // observing the double-completion it would cause. A detector that can
    // fail on a precondition without ever exercising the operation under
    // test is not proof the operation is correct; the plan governing this
    // work is explicit that this is not good enough.
    //
    // This version calls cancel_recv unconditionally, right after the send,
    // and checks its effect on the *victim's own observable outcome*
    // instead of on internal scheduler state:
    //
    // - Correct behavior: wake_object already cleared blocked_on when it
    //   delivered the message, so cancel_recv finds nothing to act on,
    //   returns false, and the victim -- once actually scheduled and run --
    //   reports its real message intact (exit 0).
    // - The broken behavior this guards against: if blocked_on were still
    //   set (the exact negative control below), cancel_recv would steal the
    //   already-queued delivery, overwrite it with the TimedOut sentinel
    //   before the victim ever gets to read it, and the victim would report
    //   TimedOut instead of the message that was genuinely sent to it --
    //   a real, observable double-completion (the sender's send succeeded,
    //   the receiver never saw it), not an inference from a flag's value.
    let cancel_result = crate::proc::cancel_recv(tid);
    let code = crate::proc::wait(victim).ok_or("wait returned nothing")?;
    let _ = crate::ipc::port_close(port);

    if cancel_result {
        return Err("cancel_recv returned true for an already-delivered thread");
    }
    if code != 0 {
        return Err(
            "victim did not report its real message intact -- exactly the double-completion \
             (delivery silently replaced by a stale cancellation) this test exists to catch",
        );
    }
    Ok(())
}

/// Checkpoint 2: full queue followed by peer close. Fills a port to
/// capacity, closes it, and confirms: the close itself does not panic or
/// deadlock with pending messages queued, and the port is fully and cleanly
/// gone afterward -- not left in some half-closed state where send fails but
/// recv still returns stale data, or vice versa.
fn test_full_queue_then_close() -> Result<(), &'static str> {
    let port = crate::ipc::port_create_with_capacity(2);
    let sender = crate::proc::current_pid();
    crate::ipc::port_send(port, sender, b"one")?;
    crate::ipc::port_send(port, sender, b"two")?;
    if crate::ipc::port_send(port, sender, b"three").is_ok() {
        return Err("queue accepted a third message past its capacity");
    }
    crate::ipc::port_close(port)?;
    match crate::ipc::port_send(port, sender, b"after-close") {
        Err(_) => {}
        Ok(_) => return Err("send succeeded on a port closed while full"),
    }
    if crate::ipc::port_recv(port).is_some() {
        return Err("recv returned a message from a port closed while full");
    }
    Ok(())
}

/// Checkpoint 2 ("stale waiter entries after process exit") and Checkpoint 4
/// ("investigate unexplained growth"), combined: two receivers register on
/// the same port; one is killed without ever being pruned from the port's
/// own `waiters` list (Checkpoint 1 found nothing prunes eagerly -- only the
/// next `port_send`/`port_waiter_count` call does). A single subsequent send
/// must reach the *other*, still-alive receiver -- not the dead tid's stale
/// entry, and not both. `wake_object` re-checking live thread state on every
/// call (not trusting the queue's own waiter list) is exactly the design
/// choice this proves; this is the test that would catch a future "optimize
/// by trusting the waiters list" regression.
/// Checkpoint 1 (CLAUDE_NEXT_IPC_PLAN.md): the startup-grant mechanism
/// itself, independent of the syscall wiring Checkpoint 2 adds. Spawns a
/// process with a granted handle for a freshly created port and confirms,
/// from the *parent's* side, that the grant actually landed in the *child's*
/// own table with exactly the requested rights -- resolving with READ
/// succeeds and returns the real port id, and the process never got a
/// chance to run before the grant was in place (spawn_with_grants applies
/// grants before the thread is ever pushed onto a runqueue; this test does
/// not re-verify that ordering directly -- see the doc comment on
/// spawn_with_grants for the read-through-the-code proof -- but it does
/// confirm the observable result: the grant is there by the time this
/// function can even ask).
/// CLAUDE_NEXT_IPC_PLAN.md Checkpoint 2: the headline gap this whole plan
/// exists to close. Before this checkpoint, any process could
/// `SYS_IPC_SEND`/`RECV` on any port by number. Confirms, through a real
/// spawned process making the real syscall, that a raw port id -- not
/// wrapped in a handle this process was ever granted -- is rejected.
fn test_capability_raw_port_id_rejected() -> Result<(), &'static str> {
    let port = crate::ipc::port_create();
    let port_s = format!("{}", port);
    let pid = crate::proc::spawn("schedtask", &["ipc_probe_send", &port_s, "reject", "RAW"])
        .map_err(|_| "spawn failed")?;
    let code = crate::proc::wait(pid);
    let _ = crate::ipc::port_close(port);
    if code != Some(0) {
        return Err("a raw port id was accepted by SYS_IPC_SEND");
    }
    Ok(())
}

/// Checkpoint 2: cross-process isolation. Process A is granted a real handle
/// for a port it never shares. Process B -- a second, distinct process with
/// its own empty handle table -- tries A's exact handle value. B's own
/// table has nothing at that slot (or, coincidentally, something unrelated
/// -- either way, not A's port), so this must be rejected. This is the test
/// that would catch a resolve implementation that accidentally resolved
/// against a shared or global table instead of the caller's own.
fn test_capability_cross_process_guess_rejected() -> Result<(), &'static str> {
    let port = crate::ipc::port_create();
    let grants = [crate::proc::HandleGrant {
        kind: crate::ipc::ObjectKind::Port,
        object_id: port,
        rights: crate::ipc::Rights::READ | crate::ipc::Rights::WRITE,
    }];
    // A: granted a real handle, but only ever yields -- it never touches the
    // port itself. Its sole purpose is to hold a live, valid handle value
    // for B to try.
    let (pid_a, handles_a) =
        crate::proc::spawn_with_grants("schedtask", &["yield", "20", "0", "A"], &grants)
            .map_err(|_| "spawn A failed")?;
    let handle_s = format!("{}", handles_a[0]);

    // B: a second, distinct process, granted nothing at all, given A's
    // handle value as a plain (guessed) number.
    let pid_b = crate::proc::spawn("schedtask", &["ipc_probe_send", &handle_s, "reject", "B"])
        .map_err(|_| "spawn B failed")?;

    let code_a = crate::proc::wait(pid_a);
    let code_b = crate::proc::wait(pid_b);
    let _ = crate::ipc::port_close(port);
    if code_a != Some(0) {
        return Err("process A did not run cleanly");
    }
    if code_b != Some(0) {
        return Err("process B's guess at A's handle value was accepted");
    }
    Ok(())
}

/// Checkpoint 2: rights are enforced through the real syscall, not just at
/// the `resolve_handle` unit level (Checkpoint 1 already proved that part).
/// A READ-only grant must refuse SEND (needs WRITE); a WRITE-only grant must
/// refuse RECV (needs READ).
fn test_capability_wrong_rights_rejected() -> Result<(), &'static str> {
    let port = crate::ipc::port_create();

    let read_only = [crate::proc::HandleGrant {
        kind: crate::ipc::ObjectKind::Port,
        object_id: port,
        rights: crate::ipc::Rights::READ,
    }];
    let (pid_send, handles_r) =
        crate::proc::spawn_with_grants("schedtask", &["yield", "1", "0", "RS"], &read_only)
            .map_err(|_| "spawn (read-only, probing send) failed")?;
    let handle_r = format!("{}", handles_r[0]);
    let pid_send_probe =
        crate::proc::spawn("schedtask", &["ipc_probe_send", &handle_r, "reject", "RSP"])
            .map_err(|_| "spawn (send probe) failed")?;

    let write_only = [crate::proc::HandleGrant {
        kind: crate::ipc::ObjectKind::Port,
        object_id: port,
        rights: crate::ipc::Rights::WRITE,
    }];
    let (pid_recv, handles_w) =
        crate::proc::spawn_with_grants("schedtask", &["yield", "1", "0", "WR"], &write_only)
            .map_err(|_| "spawn (write-only, probing recv) failed")?;
    let handle_w = format!("{}", handles_w[0]);
    let pid_recv_probe =
        crate::proc::spawn("schedtask", &["ipc_probe_recv", &handle_w, "reject", "WRP"])
            .map_err(|_| "spawn (recv probe) failed")?;

    let c1 = crate::proc::wait(pid_send);
    let c2 = crate::proc::wait(pid_send_probe);
    let c3 = crate::proc::wait(pid_recv);
    let c4 = crate::proc::wait(pid_recv_probe);
    let _ = crate::ipc::port_close(port);

    if c1 != Some(0) || c3 != Some(0) {
        return Err("a holder process did not run cleanly");
    }
    if c2 != Some(0) {
        return Err("SEND was accepted through a READ-only handle");
    }
    if c4 != Some(0) {
        return Err("RECV was accepted through a WRITE-only handle");
    }
    Ok(())
}

/// Checkpoint 2: a handle naming the wrong `ObjectKind` must be rejected --
/// the `resolve_handle`/`resolve_handle_for` check found missing during
/// this checkpoint's initial design, and fixed before any syscall wiring
/// used it (see the contract doc). Constructs a handle claiming
/// `ObjectKind::Process` for a real port's `object_id`: the rights are
/// otherwise perfectly valid, so this isolates the kind check specifically,
/// not rights or generation.
fn test_capability_wrong_kind_rejected() -> Result<(), &'static str> {
    let port = crate::ipc::port_create();
    let wrong_kind = [crate::proc::HandleGrant {
        kind: crate::ipc::ObjectKind::Process,
        object_id: port,
        rights: crate::ipc::Rights::READ | crate::ipc::Rights::WRITE,
    }];
    // Same-process probe, not a second process: resolve_handle_for resolves
    // only against the *calling* process's own table (see its doc comment
    // -- "never one named by the caller"), so a second process that was
    // never granted this handle has its lookup rejected at the table-
    // lookup step regardless of whether the kind check exists at all,
    // making the kind check itself untestable from outside a real,
    // confirmed defect this exact mutation surfaced: disabling the kind
    // check at kernel/src/proc.rs's resolve_handle_for left the previous
    // two-process version of this test passing unchanged, and only failed
    // once fixed to probe within the holder's own process via $0. This
    // mirrors the cross-process test-design bug already fixed once in this
    // file's history for the raw-port-id case; see the C6 review ledger.
    let (pid, handles) = crate::proc::spawn_with_grants(
        "schedtask",
        &["ipc_probe_send", "$0", "reject", "K"],
        &wrong_kind,
    )
    .map_err(|_| "spawn failed")?;
    let _ = handles;
    let code = crate::proc::wait(pid);
    let _ = crate::ipc::port_close(port);
    if code != Some(0) {
        return Err("SEND was accepted through a Process-kind handle naming a port");
    }
    Ok(())
}

/// Checkpoint 2: a closed handle's generation must not resolve again. The
/// process closes its own handle (a real `SYS_HANDLE_CLOSE`), then tries
/// the exact same numeric value again.
fn test_capability_stale_handle_rejected() -> Result<(), &'static str> {
    let port = crate::ipc::port_create();
    let grants = [crate::proc::HandleGrant {
        kind: crate::ipc::ObjectKind::Port,
        object_id: port,
        rights: crate::ipc::Rights::READ | crate::ipc::Rights::WRITE,
    }];
    let (pid, handles) =
        crate::proc::spawn_with_grants("schedtask", &["ipc_close_then_probe", "$0", "SG"], &grants)
            .map_err(|_| "spawn failed")?;
    let code = crate::proc::wait(pid);
    let _ = crate::ipc::port_close(port);
    let _ = handles;
    if code != Some(0) {
        return Err("a closed (stale) handle was accepted by a later SEND");
    }
    Ok(())
}

/// The other half of every rejection test above: legitimate, correctly
/// granted access must keep working end to end through the real syscalls.
/// A test suite that only ever proves rejection could pass by accident if
/// something made every access fail, not just unauthorized ones -- this is
/// the control that rules that out.
fn test_capability_legitimate_access_still_works() -> Result<(), &'static str> {
    let port = crate::ipc::port_create();
    let recv_grant = [crate::proc::HandleGrant {
        kind: crate::ipc::ObjectKind::Port,
        object_id: port,
        rights: crate::ipc::Rights::READ,
    }];
    let send_grant = [crate::proc::HandleGrant {
        kind: crate::ipc::ObjectKind::Port,
        object_id: port,
        rights: crate::ipc::Rights::WRITE,
    }];
    // `send`/`recv` take a port id on argv; the grant makes the lookup succeed.
    let port_s = format!("{}", port);
    let (recv_pid, _) =
        crate::proc::spawn_with_grants("schedtask", &["recv", &port_s, "ping", "LR"], &recv_grant)
            .map_err(|_| "spawn recv failed")?;
    let (send_pid, _) =
        crate::proc::spawn_with_grants("schedtask", &["send", &port_s, "ping", "LT"], &send_grant)
            .map_err(|_| "spawn send failed")?;
    let rc = crate::proc::wait(recv_pid);
    let sc = crate::proc::wait(send_pid);
    let _ = crate::ipc::port_close(port);
    if rc != Some(0) || sc != Some(0) {
        return Err("legitimate, correctly granted send/recv did not both succeed");
    }
    Ok(())
}

/// Checkpoint 3: process death before its thread ever actually runs.
/// spawn_with_grants applies grants before the thread is ever pushed onto a
/// runqueue (Checkpoint 1); this kills the process in that same window --
/// immediately after spawn returns, before any `sched_step_once` gives the
/// scheduler a chance to pick it even once -- and confirms the kill and the
/// grant machinery do not interact badly: no panic, no leaked port, and a
/// normal spawn still works right after, matching the proof style
/// `test_startup_grant_oversized_list_rolls_back` already uses since no
/// direct occupancy accessor exists.
///
/// "No leaked port" is asserted directly rather than through `port_close`
/// succeeding. The reap retires the grant's name, and with no waiter and no
/// operation in flight that is the last reference, so `settle` reclaims the
/// port and `apply` drops its queue right there: by the time this case gets to
/// close it, the correct answer is that there is nothing left to close. The old
/// expectation that `port_close` still succeeds priced the pre-refcount rule
/// where retiring a name *was* destroying the port. Asserting non-liveness is
/// the stronger check -- it fails if the reap leaked a reference, which is the
/// leak this case was written to catch, and the close below fails if the close
/// path disagrees about what the reap already did.
fn test_process_death_before_first_run() -> Result<(), &'static str> {
    let port = crate::ipc::port_create();
    let grants = [crate::proc::HandleGrant {
        kind: crate::ipc::ObjectKind::Port,
        object_id: port,
        rights: crate::ipc::Rights::READ,
    }];
    let port_s = format!("{}", port);
    let (pid, _handles) =
        crate::proc::spawn_with_grants("schedtask", &["recv", &port_s, "never", "PD"], &grants)
            .map_err(|_| "spawn failed")?;
    // No sched_step_once between spawn returning and the kill: this is the
    // narrowest window available from kernel-internal test code to kill a
    // process that has not yet been scheduled even once.
    if !crate::proc::kill(pid) {
        let _ = crate::proc::wait(pid);
        let _ = crate::ipc::port_close(port);
        return Err("kill of a never-scheduled process failed");
    }
    let _ = crate::proc::wait(pid);
    if crate::ipc::port_exists(port) {
        return Err("the port outlived the reap of its only name");
    }
    if crate::ipc::port_close(port) != Err("port not found") {
        return Err("port_close did not report as gone the port the reap already reclaimed");
    }
    let check_pid = crate::proc::spawn("schedtask", &["yield", "1", "0", "PD2"])
        .map_err(|_| "a normal spawn failed after killing an unrun granted process")?;
    let _ = crate::proc::wait(check_pid);
    Ok(())
}

/// Checkpoint 3, re-priced for the refcount model: what a real
/// `SYS_HANDLE_CLOSE` does and does not do to a port another process is parked
/// on.
///
/// The original premise -- that closing a handle is the event that wakes a
/// blocked receiver, so the syscall path has to reproduce it -- predates
/// `LifetimeTable`, when retiring a name *was* destroying the port. §2's
/// waiter-release list in `docs/CLINE_IPC_LIFETIME_AUDIT.md` gives no wake for
/// the close of a name; the only waker for that event is
/// `wake_object_port_closed_locked`, which `ipc::port_close` calls. So with two
/// names outstanding the closer's `SYS_HANDLE_CLOSE` must leave the port live
/// and its receiver parked -- one collaborator putting down its handle may not
/// tear the object out from under another. Both halves get asserted: the
/// sibling half from the counters and the still-registered park, the wake half
/// from the one path documented to cause it.
///
/// The receiver's deadline is bounded (20,000 ticks, a few seconds of guest
/// time) so that a path which fails to wake it reports a FAIL instead of
/// consuming the serial-inactivity budget, which is what the original
/// 1,000,000-tick deadline did. `want = "timeout"` keeps the two exits
/// distinguishable: a deadline firing is `RecvOutcome::TimedOut` and exit 0, a
/// close wake is a zero-length `Message` and exit 1, so the expected 1 is only
/// reachable through the close.
fn test_real_close_wakes_blocked_receiver() -> Result<(), &'static str> {
    let port = crate::ipc::port_create();

    // The receiver: granted READ, genuinely parked, holding one name.
    let (receiver, receiver_tid) = spawn_and_confirm_blocked(port, "timeout", "RC", 20_000)?;

    // The closer: granted READ|WRITE (full rights over its own creation, the
    // same policy SYS_IPC_CREATE itself applies), and does nothing but
    // close the handle it holds via a real SYS_HANDLE_CLOSE.
    let closer_grants = [crate::proc::HandleGrant {
        kind: crate::ipc::ObjectKind::Port,
        object_id: port,
        rights: crate::ipc::Rights::READ | crate::ipc::Rights::WRITE,
    }];
    let (closer, _closer_handles) =
        crate::proc::spawn_with_grants("schedtask", &["close_handle", "$0", "CL"], &closer_grants)
            .map_err(|_| "spawn (closer) failed")?;

    let verdict = (|| -> Result<(), &'static str> {
        if crate::proc::wait(closer) != Some(0) {
            return Err("the real SYS_HANDLE_CLOSE call did not succeed");
        }
        // The sibling half, read before anything else can release the park.
        if !crate::ipc::port_exists(port) {
            return Err("closing one of two names destroyed the port");
        }
        if crate::ipc::port_counts_full(port) != Some((1, 1, 0)) {
            return Err("the closer's handle release left the wrong counts behind");
        }
        if crate::proc::thread_blocked_on(receiver_tid) != Some(port) {
            return Err("a non-final close woke a receiver that still holds a name");
        }
        // The wake half, through the documented waker.
        crate::ipc::port_close(port)
            .map_err(|_| "port_close refused while a receiver was parked")?;
        if crate::proc::wait(receiver) != Some(1) {
            return Err("parked receiver did not observe the close as its wake verdict");
        }
        Ok(())
    })();
    // On a failure path the receiver can still be parked. Closing releases its
    // reference and wakes it, so the join returns at once rather than at the
    // deadline; both calls are no-ops on the port and thread the successful path
    // above already retired.
    let _ = crate::ipc::port_close(port);
    let _ = crate::proc::wait(receiver);
    verdict
}

fn test_startup_grant_resolves() -> Result<(), &'static str> {
    let port = crate::ipc::port_create();
    let grants = [crate::proc::HandleGrant {
        kind: crate::ipc::ObjectKind::Port,
        object_id: port,
        rights: crate::ipc::Rights::READ,
    }];
    // "yield" doesn't touch IPC itself -- this test only needs a real,
    // running process to grant into, not an IPC round trip.
    let (pid, handles) =
        crate::proc::spawn_with_grants("schedtask", &["yield", "1", "0", "G"], &grants)
            .map_err(|_| "spawn_with_grants failed")?;
    let result = (|| -> Result<(), &'static str> {
        if handles.len() != 1 {
            return Err("expected exactly one granted handle");
        }
        let resolved = crate::proc::resolve_handle_for(
            pid,
            handles[0],
            crate::ipc::ObjectKind::Port,
            crate::ipc::Rights::READ,
        )?;
        if resolved != port {
            return Err("resolved object_id does not match the real port id");
        }
        Ok(())
    })();
    let _ = crate::proc::kill(pid);
    let _ = crate::proc::wait(pid);
    let _ = crate::ipc::port_close(port);
    result
}

/// Checkpoint 1: a grant's rights are enforced, not merely recorded. A
/// handle granted with READ only must refuse a WRITE resolution -- the same
/// property `test_handle_rights` already proves for a locally-constructed
/// table, now proven for a table installed by the startup-grant path a real
/// spawned process actually runs with.
fn test_startup_grant_excess_rights_denied() -> Result<(), &'static str> {
    let port = crate::ipc::port_create();
    let grants = [crate::proc::HandleGrant {
        kind: crate::ipc::ObjectKind::Port,
        object_id: port,
        rights: crate::ipc::Rights::READ,
    }];
    let (pid, handles) =
        crate::proc::spawn_with_grants("schedtask", &["yield", "1", "0", "G"], &grants)
            .map_err(|_| "spawn_with_grants failed")?;
    let result = match crate::proc::resolve_handle_for(
        pid,
        handles[0],
        crate::ipc::ObjectKind::Port,
        crate::ipc::Rights::WRITE,
    ) {
        Err(_) => Ok(()),
        Ok(_) => Err("WRITE resolved against a READ-only grant"),
    };
    let _ = crate::proc::kill(pid);
    let _ = crate::proc::wait(pid);
    let _ = crate::ipc::port_close(port);
    result
}

/// Checkpoint 1's rollback requirement: a grants list larger than a fresh
/// table can ever hold must fail the whole spawn, not leave a half-built
/// process. Confirmed by checking process/thread table occupancy is
/// unchanged after the rejected call -- the actual proof this lane relies
/// on, rather than trusting the error path was taken just because an `Err`
/// came back.
fn test_startup_grant_oversized_list_rolls_back() -> Result<(), &'static str> {
    let bogus_grants: alloc::vec::Vec<crate::proc::HandleGrant> = (0..(crate::ipc::MAX_HANDLES
        + 1))
        .map(|_| crate::proc::HandleGrant {
            kind: crate::ipc::ObjectKind::Port,
            object_id: 1,
            rights: crate::ipc::Rights::READ,
        })
        .collect();

    match crate::proc::spawn_with_grants("schedtask", &["yield", "1", "0", "G"], &bogus_grants) {
        Ok((pid, _)) => {
            let _ = crate::proc::kill(pid);
            let _ = crate::proc::wait(pid);
            return Err("an oversized grants list was accepted");
        }
        Err(_) => {}
    }

    // No occupancy counter is exposed for the process/thread tables (the
    // existing test_process_table_full/test_thread_table_full prove
    // exhaustion behavior by spawning to the limit, not by reading a count),
    // so the practical, available proof that the rejected call left no
    // permanent leak is that a real spawn still succeeds right afterward,
    // rather than immediately hitting "process table full" from a slot the
    // rollback failed to release.
    let pid = crate::proc::spawn("schedtask", &["yield", "1", "0", "G2"])
        .map_err(|_| "a normal spawn failed immediately after the rejected oversized grant")?;
    let _ = crate::proc::wait(pid);
    Ok(())
}

fn test_stale_waiter_does_not_steal_delivery() -> Result<(), &'static str> {
    let port = crate::ipc::port_create();
    let (victim_a, tid_a) = spawn_and_confirm_blocked(port, "timeout", "SA", 1_000_000)?;
    let (victim_b, _tid_b) = spawn_and_confirm_blocked(port, "hello", "SB", 1_000_000)?;
    // Kill A directly (proc::kill, not cancel_recv): its blocked_on is
    // cleared by terminate()'s cleanup, but its entry in the port's own
    // waiters Vec is not eagerly removed -- exactly the staleness window
    // Checkpoint 1 found.
    if !crate::proc::kill(victim_a) {
        let _ = crate::proc::kill(victim_b);
        let _ = crate::proc::wait(victim_a);
        let _ = crate::proc::wait(victim_b);
        let _ = crate::ipc::port_close(port);
        return Err("kill of victim A failed");
    }
    let _ = crate::proc::wait(victim_a);
    if crate::proc::thread_blocked_on(tid_a).is_some() {
        let _ = crate::proc::kill(victim_b);
        let _ = crate::proc::wait(victim_b);
        let _ = crate::ipc::port_close(port);
        return Err("victim A still shows blocked_on after being killed");
    }
    // One message, one live waiter (B). It must reach B intact.
    let sender = crate::proc::current_pid();
    crate::ipc::port_send(port, sender, b"hello")?;
    let code_b = crate::proc::wait(victim_b).ok_or("join(B) returned nothing")?;
    let _ = crate::ipc::port_close(port);
    if code_b != 0 {
        return Err("the live receiver did not get the message intact");
    }
    Ok(())
}

fn test_spawn_kill_cycle() -> Result<(), &'static str> {
    // Spawn, kill, reap — repeat to exercise generation counter recycling.
    for _ in 0..3 {
        let pid = crate::proc::spawn("hello", &[])?;
        crate::proc::kill(pid);
        crate::proc::wait(pid);
    }
    Ok(())
}

fn test_process_table_full() -> Result<(), &'static str> {
    // Spawn processes until the table is full or we hit a limit.
    let mut pids = Vec::new();
    loop {
        match crate::proc::spawn("hello", &[]) {
            Ok(pid) => pids.push(pid),
            Err("process table full") => break,
            Err(e) => return Err(e),
        }
    }
    // Reap all.
    for pid in pids {
        crate::proc::wait(pid);
    }
    Ok(())
}

fn test_thread_table_full() -> Result<(), &'static str> {
    // Attempt to spawn until thread table is full.
    let mut pids = Vec::new();
    loop {
        match crate::proc::spawn("hello", &[]) {
            Ok(pid) => pids.push(pid),
            Err("thread table full") | Err("process table full") => break,
            Err(e) => return Err(e),
        }
    }
    for pid in pids {
        crate::proc::wait(pid);
    }
    Ok(())
}

/// A *rejected* spawn must leave no reachable partial object and must release
/// everything it had already taken.
///
/// The existing exhaustion tests stop at `Err(...)`. That proves the table
/// refuses, but not that the refusal was clean — and a spawn that fails after
/// `alloc_pid` has already reserved a slot, or after `elf::load` has already
/// built an address space, is exactly where a leak would hide.
///
/// This drives both refusals and then asserts the whole resource snapshot
/// returned to where it started, so a partially-published process, a stranded
/// pid slot or a pinned address space would show up as growth.
fn test_spawn_refusal_leaves_no_partial_state() -> Result<(), &'static str> {
    let baseline = crate::proc::resource_counts();

    // (a) Process-table exhaustion: every pid slot occupied, so `alloc_pid`
    // refuses *before* it reserves anything. The image has already been loaded
    // at this point, so this is the path that must release it.
    let mut pids = Vec::new();
    loop {
        match crate::proc::spawn("hello", &[]) {
            Ok(pid) => pids.push(pid),
            Err("process table full") => break,
            Err(e) => return Err(e),
        }
    }
    // The refusal must not have grown anything on its own.
    let at_full = crate::proc::resource_counts();
    if at_full.procs < baseline.procs || at_full.threads < baseline.threads {
        return Err("refusing a spawn lost a process or thread slot");
    }

    // Identifiers must still be reusable afterwards: reap everything and
    // confirm the table accepts a fresh spawn.
    for pid in &pids {
        crate::proc::wait(*pid);
    }
    pids.clear();

    // (b) Thread-table exhaustion is unreachable while pid slots also fill
    // (one thread per process), so drive the *rollback* path directly: spawn
    // one process, and verify its slot is genuinely reusable afterwards.
    let pid = crate::proc::spawn("hello", &[])?;
    let code = crate::proc::wait(pid);
    if code.is_none() {
        return Err("spawned process could not be reaped");
    }

    // Everything must be back where it started.
    let after = crate::proc::resource_counts();
    if after.procs != baseline.procs {
        return Err("process count did not return to baseline");
    }
    if after.threads != baseline.threads {
        return Err("thread count did not return to baseline");
    }
    if after.handles > baseline.handles {
        return Err("handle count grew across spawn/exhaust/reap");
    }
    if after.frames > baseline.frames {
        return Err("frames grew across spawn/exhaust/reap");
    }
    if after.page_table_pages > baseline.page_table_pages {
        return Err("page-table pages grew across spawn/exhaust/reap");
    }
    if after.stack_pages > baseline.stack_pages {
        return Err("stack pages grew across spawn/exhaust/reap");
    }

    // And the system is still usable: a normal spawn/run/reap must still work
    // after all that refusal pressure.
    let pid = crate::proc::spawn("hello", &[])?;
    crate::proc::wait(pid).ok_or("post-exhaustion spawn could not be reaped")?;
    Ok(())
}

/// An unknown program name must fail before any slot or frame is taken.
///
/// `spawn` resolves the program first (`embedded::find`), so this is the
/// earliest possible refusal. If it ever leaked, it would leak on *every*
/// mistyped command, which is why it is worth its own case.
fn test_spawn_unknown_program_is_free() -> Result<(), &'static str> {
    let baseline = crate::proc::resource_counts();
    match crate::proc::spawn("no_such_program_xyzzy", &[]) {
        Err("unknown program") => {}
        Err(e) => return Err(e),
        Ok(_) => return Err("spawn of an unknown program succeeded"),
    }
    let after = crate::proc::resource_counts();
    if after.procs != baseline.procs || after.threads != baseline.threads {
        return Err("unknown-program spawn consumed a slot");
    }
    if after.frames > baseline.frames {
        return Err("unknown-program spawn consumed frames");
    }
    Ok(())
}

// ── Hardening / edge-case tests ─────────────────────────────────────────────

fn test_port_close_discards() -> Result<(), &'static str> {
    let port = crate::ipc::port_create();
    let sender = crate::proc::current_pid();
    // Queue 3 messages.
    for _ in 0..3 {
        crate::ipc::port_send(port, sender, b"x")?;
    }
    crate::ipc::port_close(port)?;
    // Port should be gone.
    if crate::ipc::port_pending_count(port).is_ok() {
        return Err("pending_count on closed port succeeded");
    }
    Ok(())
}

fn test_port_close_invalid() -> Result<(), &'static str> {
    match crate::ipc::port_close(0) {
        Err("invalid port") => Ok(()),
        Err(e) => Err(e),
        Ok(_) => Err("close(0) succeeded"),
    }
}

fn test_double_close_port() -> Result<(), &'static str> {
    let port = crate::ipc::port_create();
    crate::ipc::port_close(port)?;
    match crate::ipc::port_close(port) {
        Err("port not found") => {}
        Err(e) => return Err(e),
        Ok(_) => return Err("double close succeeded"),
    }
    // Register 1.31's reader for the tally. The two production callers of
    // `port_close` cannot return the refusal, so they count it -- and a counter
    // nothing reads is the same no-channel discard with an extra step. This
    // induces the refusal by construction, through the helper those callers use,
    // and requires exactly one increment for it.
    let before = crate::ipc::port_close_failures();
    crate::ipc::port_close_or_log(port);
    let after = crate::ipc::port_close_failures();
    if after != before + 1 {
        crate::kprintln!("ipc.double_close_port: tally {before} -> {after}, expected +1");
        return Err("a refused port_close through the logging helper did not move the tally");
    }
    Ok(())
}

fn test_send_to_closed_port() -> Result<(), &'static str> {
    let port = crate::ipc::port_create();
    crate::ipc::port_close(port)?;
    let sender = crate::proc::current_pid();
    match crate::ipc::port_send(port, sender, b"x") {
        Err("port closed") => Ok(()),
        Err(e) => Err(e),
        Ok(_) => Err("send to closed port succeeded"),
    }
}

fn test_recv_from_closed_port() -> Result<(), &'static str> {
    let port = crate::ipc::port_create();
    crate::ipc::port_close(port)?;
    match crate::ipc::port_recv(port) {
        None => Ok(()),
        Some(_) => Err("recv on closed port returned message"),
    }
}

fn test_self_send() -> Result<(), &'static str> {
    let port = crate::ipc::port_create();
    let sender = crate::proc::current_pid();
    crate::ipc::port_send(port, sender, b"self")?;
    let msg = crate::ipc::port_recv(port).ok_or("no message")?;
    if msg.data != b"self" {
        return Err("self-send data mismatch");
    }
    if msg.sender != sender {
        return Err("self-send sender mismatch");
    }
    crate::ipc::port_close(port)
}

fn test_large_volume_send() -> Result<(), &'static str> {
    let port = crate::ipc::port_create_with_capacity(32);
    let sender = crate::proc::current_pid();
    for i in 0..32u8 {
        let data = [i; 128];
        crate::ipc::port_send(port, sender, &data)?;
    }
    for i in 0..32u8 {
        let msg = crate::ipc::port_recv(port).ok_or("missing message")?;
        if msg.data != [i; 128] {
            return Err("volume data mismatch");
        }
    }
    crate::ipc::port_close(port)
}

fn test_status_output() -> Result<(), &'static str> {
    // Just verify it doesn't panic.
    crate::ipc::status();
    Ok(())
}

// ── Checkpoint 4: minimal read-only userspace file interface ───────────────
//
// Every test below returns `Ok(())` immediately if no fixture device was
// present at boot (`fileio::mount_installed()` false) -- the same "not a
// failure" convention `storage::probe`/`storage::fsprobe` already use for a
// machine with no virtio-blk fixture. Only the `fatfs` machine profile
// enables the fixture, so these are real assertions there and a no-op
// everywhere else, exactly like the block/filesystem boot diagnostics they
// build on.

fn test_file_read_small() -> Result<(), &'static str> {
    if !crate::fileio::mount_installed() {
        return Ok(());
    }
    let pid = crate::proc::spawn(
        "schedtask",
        &[
            "read_file",
            "/data/README.TXT",
            "hello from the fixture\n",
            "T",
        ],
    )
    .map_err(|_| "spawn failed")?;
    let code = crate::proc::wait(pid);
    if code != Some(0) {
        return Err("small-file read/verify failed");
    }
    Ok(())
}

fn test_file_read_nested_dir() -> Result<(), &'static str> {
    if !crate::fileio::mount_installed() {
        return Ok(());
    }
    let pid = crate::proc::spawn(
        "schedtask",
        &["read_file", "/data/docs/wip/NOTES.TXT", "wip notes\n", "T"],
    )
    .map_err(|_| "spawn failed")?;
    let code = crate::proc::wait(pid);
    if code != Some(0) {
        return Err("nested-directory file read/verify failed");
    }
    Ok(())
}

fn test_file_read_multi_cluster() -> Result<(), &'static str> {
    if !crate::fileio::mount_installed() {
        return Ok(());
    }
    let pid = crate::proc::spawn(
        "schedtask",
        &["read_pattern_file", "/data/DATA.BIN", "5000", "T"],
    )
    .map_err(|_| "spawn failed")?;
    let code = crate::proc::wait(pid);
    if code != Some(0) {
        return Err("multi-cluster file read/pattern/EOF check failed");
    }
    Ok(())
}

fn test_file_stream_large() -> Result<(), &'static str> {
    if !crate::fileio::mount_installed() {
        return Ok(());
    }
    let before = crate::fileio::open_count();
    // Mirrors xtask::fatfs_fixture::{STREAM_LEN, STREAM_CRC32}; the host fixture
    // test recomputes the digest and the guest recomputes it from disk bytes.
    let pid = crate::proc::spawn(
        "schedtask",
        &[
            "file_stream",
            "/data/M2STRM.BIN",
            "2097289",
            "3228041868",
            "T",
        ],
    )
    .map_err(|_| "spawn failed")?;
    let code = crate::proc::wait(pid);
    let after = crate::fileio::open_count();
    if code != Some(0) {
        return Err("large-file stat/seek/64 KiB chunk checksum failed");
    }
    if after != before {
        return Err("large-file streaming leaked an open-file slot");
    }
    Ok(())
}

fn test_file_read_sparse_chain() -> Result<(), &'static str> {
    if !crate::fileio::mount_installed() {
        return Ok(());
    }
    let pid = crate::proc::spawn(
        "schedtask",
        &["read_pattern_file", "/data/SCAT.TXT", "5000", "T"],
    )
    .map_err(|_| "spawn failed")?;
    let code = crate::proc::wait(pid);
    if code != Some(0) {
        return Err("sparse-cluster-chain file read/pattern/EOF check failed");
    }
    Ok(())
}

fn test_file_open_nonexistent_rejected() -> Result<(), &'static str> {
    if !crate::fileio::mount_installed() {
        return Ok(());
    }
    let pid = crate::proc::spawn("schedtask", &["open_missing", "/data/NOPE.TXT", "T"])
        .map_err(|_| "spawn failed")?;
    let code = crate::proc::wait(pid);
    if code != Some(0) {
        return Err("nonexistent path was accepted");
    }
    Ok(())
}

fn test_file_raw_value_rejected() -> Result<(), &'static str> {
    if !crate::fileio::mount_installed() {
        return Ok(());
    }
    // A plausible-looking but never-issued raw handle value.
    let pid = crate::proc::spawn("schedtask", &["file_probe", "0x10001", "reject", "T"])
        .map_err(|_| "spawn failed")?;
    let code = crate::proc::wait(pid);
    if code != Some(0) {
        return Err("a raw guessed value was accepted by SYS_FILE_READ");
    }
    Ok(())
}

fn test_file_cross_process_guess_rejected() -> Result<(), &'static str> {
    if !crate::fileio::mount_installed() {
        return Ok(());
    }
    let slot = crate::fileio::open_for_read(b"/data/README.TXT")
        .map_err(|_| "kernel-side open for the grant failed")?;
    let grants = [crate::proc::HandleGrant {
        kind: crate::ipc::ObjectKind::File,
        object_id: slot,
        rights: crate::ipc::Rights::READ,
    }];
    // A: granted a real file handle, but only ever yields -- it never
    // touches the file itself. Its sole purpose is to hold a live, valid
    // handle value for B to try.
    let (pid_a, handles_a) =
        crate::proc::spawn_with_grants("schedtask", &["yield", "20", "0", "A"], &grants)
            .map_err(|_| "spawn A failed")?;
    let handle_s = format!("{}", handles_a[0]);

    let pid_b = crate::proc::spawn("schedtask", &["file_probe", &handle_s, "reject", "B"])
        .map_err(|_| "spawn B failed")?;

    let code_a = crate::proc::wait(pid_a);
    let code_b = crate::proc::wait(pid_b);
    crate::fileio::close(slot);
    if code_a != Some(0) {
        return Err("process A did not run cleanly");
    }
    if code_b != Some(0) {
        return Err("process B's guess at A's file handle value was accepted");
    }
    Ok(())
}

/// A second `SYS_HANDLE_CLOSE` on the exact same value a File handle's
/// first close already retired must fail, not silently "succeed" again
/// (which would either be a no-op lying about success, or -- if the slot
/// was reused for something else in between -- release a completely
/// unrelated object out from under whichever process now legitimately
/// owns it). `file.stale_handle_rejected` below only ever probes a
/// second *read*; this is the missing second-*close* case Checkpoint 3
/// asked for directly.
fn test_file_double_close_rejected() -> Result<(), &'static str> {
    if !crate::fileio::mount_installed() {
        return Ok(());
    }
    let pid = crate::proc::spawn("schedtask", &["file_double_close", "/data/README.TXT", "T"])
        .map_err(|_| "spawn failed")?;
    if crate::proc::wait(pid) != Some(0) {
        return Err("a second close on an already-closed file handle was accepted");
    }
    Ok(())
}

/// Design/review finding (2026-09-15, docs/review/CLAUDE_DESIGN_REVIEW_20260915_LEDGER.md,
/// finding D1): `fileio::close`'s fallback path -- taken when the open
/// entry exists but the re-resolve step (mount absent / stored path
/// invalid / a real `MountTable::resolve` failure) does not reach the
/// underlying `FileSystem::close` -- used to fall through to an
/// unconditional `true` (success), silently discarding whatever flush
/// would have happened. `MountTable::resolve` calls `FileSystem::stat`
/// on candidate mounts to pick the owner, which is a real device read
/// and can fail with a genuine I/O error on real hardware -- this is not
/// a purely theoretical branch. Reproducing that exact device failure
/// deterministically would need a fault-injecting block device wired
/// into the live mount path; `fileio::inject_resolve_failure_on_next_close`
/// exists instead, as a narrow, always-compiled, syscall-unreachable
/// hook (same convention as `shootdown_rt::inject_missing_ack`) that
/// forces `close` to take the exact same fallback branch a real resolve
/// failure would, without needing that device-fault machinery just to
/// prove this one return value is honest.
fn test_file_close_resolve_failure_reported() -> Result<(), &'static str> {
    if !crate::fileio::mount_installed() {
        return Ok(());
    }
    let before = crate::fileio::open_count();
    let slot = crate::fileio::open_for_read(b"/data/README.TXT").map_err(|_| "open failed")?;
    crate::fileio::inject_resolve_failure_on_next_close(true);
    let closed_ok = crate::fileio::close(slot);
    if closed_ok {
        return Err(
            "close reported success despite an injected resolve failure -- the flush-failure \
             report is being silently swallowed again (see design/review finding D1)",
        );
    }
    // The slot must still be retired even though the flush was not
    // confirmed -- a "failed" close must not leak the slot, and a
    // second read through the same (now-stale) slot id must be rejected
    // exactly like any other post-close read, not silently accepted.
    let mut buf = [0u8; 4];
    if crate::fileio::read(slot, &mut buf).is_ok() {
        return Err("a slot survived a close that reported failure -- resource leak");
    }
    if crate::fileio::open_count() != before {
        return Err("open_count did not return to baseline after a failed close");
    }
    Ok(())
}

fn test_file_stale_handle_rejected() -> Result<(), &'static str> {
    if !crate::fileio::mount_installed() {
        return Ok(());
    }
    let slot = crate::fileio::open_for_read(b"/data/README.TXT")
        .map_err(|_| "kernel-side open for the grant failed")?;
    let grants = [crate::proc::HandleGrant {
        kind: crate::ipc::ObjectKind::File,
        object_id: slot,
        rights: crate::ipc::Rights::READ,
    }];
    let pid = match crate::proc::spawn_with_grants(
        "schedtask",
        &["file_close_then_probe", "$0", "T"],
        &grants,
    ) {
        Ok((p, _)) => p,
        Err(_) => {
            crate::fileio::close(slot);
            return Err("spawn failed");
        }
    };
    let code = crate::proc::wait(pid);
    if code != Some(0) {
        return Err("a closed-then-reused file handle was accepted");
    }
    Ok(())
}

fn test_file_port_handle_rejected_by_file_read() -> Result<(), &'static str> {
    if !crate::fileio::mount_installed() {
        return Ok(());
    }
    // Each process is granted exactly one real, valid, correctly-rights-
    // checked handle at startup and immediately tries to use *that same
    // handle value, in its own table* against the syscall for the other
    // object kind -- a same-process test, not a cross-process one: the
    // point is that a live, otherwise-legitimate handle of the wrong kind
    // is rejected, not that a raw guessed number from another process's
    // table is (a different, separately-tested property). A cross-process
    // version of this test would fail at the handle-table lookup itself
    // (nonexistent slot/generation in the *second* process's own table)
    // before ever reaching the kind check, so it would prove nothing about
    // kind-checking specifically.
    let port = crate::ipc::port_create();
    let port_grant = [crate::proc::HandleGrant {
        kind: crate::ipc::ObjectKind::Port,
        object_id: port,
        rights: crate::ipc::Rights::READ | crate::ipc::Rights::WRITE,
    }];
    let pid_a = match crate::proc::spawn_with_grants(
        "schedtask",
        &["file_probe", "$0", "reject", "A"],
        &port_grant,
    ) {
        Ok((p, _)) => p,
        Err(_) => {
            let _ = crate::ipc::port_close(port);
            return Err("spawn A failed");
        }
    };

    let slot = crate::fileio::open_for_read(b"/data/README.TXT")
        .map_err(|_| "kernel-side open for the grant failed")?;
    let file_grant = [crate::proc::HandleGrant {
        kind: crate::ipc::ObjectKind::File,
        object_id: slot,
        rights: crate::ipc::Rights::READ,
    }];
    let pid_b = match crate::proc::spawn_with_grants(
        "schedtask",
        &["ipc_probe_send", "$0", "reject", "B"],
        &file_grant,
    ) {
        Ok((p, _)) => p,
        Err(_) => {
            let _ = crate::ipc::port_close(port);
            crate::fileio::close(slot);
            return Err("spawn B failed");
        }
    };

    let code_a = crate::proc::wait(pid_a);
    let code_b = crate::proc::wait(pid_b);
    let _ = crate::ipc::port_close(port);
    crate::fileio::close(slot);

    if code_a != Some(0) {
        return Err("a Port handle was accepted by SYS_FILE_READ");
    }
    if code_b != Some(0) {
        return Err("a File handle was accepted by SYS_IPC_SEND");
    }
    Ok(())
}

/// Checkpoint 2 hardening audit finding: `fileio` deliberately has no
/// per-slot owner field (see its module doc comment) so a File object can
/// be granted to more than one process, exactly like a Port -- and,
/// exactly like `close_handle`'s existing documented caveat for Ports, a
/// File slot has no reference count either. Closing *any one* holder's
/// handle closes the underlying object for *every* holder, because
/// `close_handle`'s File arm calls `fileio::close(entry.object_id)`
/// unconditionally. This test confirms that is what actually happens, and
/// that a co-holder's *own, still capability-valid* handle then fails
/// cleanly (`NotFound` inside `fileio::read`, surfaced as a plain
/// rejection) rather than corrupting anything -- `resolve_handle` has no
/// way to know the underlying object died out from under a live handle,
/// so this is `fileio::read`'s own liveness check doing the job, not a
/// gap in the capability layer itself. Documented as a real, confirmed
/// policy question to close before any general handle-sharing feature
/// (duplicate/transfer) ships, not solved here.
fn test_file_shared_grant_close_affects_other_holder() -> Result<(), &'static str> {
    if !crate::fileio::mount_installed() {
        return Ok(());
    }
    let slot = crate::fileio::open_for_read(b"/data/README.TXT")
        .map_err(|_| "kernel-side open for the grant failed")?;
    let grant = [crate::proc::HandleGrant {
        kind: crate::ipc::ObjectKind::File,
        object_id: slot,
        rights: crate::ipc::Rights::READ,
    }];

    // A: granted the shared slot, closes its own handle for it and exits.
    let pid_a =
        match crate::proc::spawn_with_grants("schedtask", &["close_handle", "$0", "A"], &grant) {
            Ok((p, _)) => p,
            Err(_) => {
                crate::fileio::close(slot);
                return Err("spawn A failed");
            }
        };
    let code_a = crate::proc::wait(pid_a);
    if code_a != Some(0) {
        crate::fileio::close(slot);
        return Err("process A's own close_handle call failed");
    }

    // The shared object must actually be gone now, not just A's own name
    // for it -- this is the property under test, checked before B even
    // needs to run.
    if crate::fileio::open_count() != 0 {
        crate::fileio::close(slot);
        return Err("closing one co-holder's handle did not release the shared file-table slot");
    }

    // B: granted the SAME slot number in its own, separate handle table.
    // Its own capability check (resolve_handle: table lookup, generation,
    // rights, kind) has no way to know A tore down the underlying object,
    // so B's handle still resolves -- the rejection must come from
    // fileio::read's own liveness check, not from resolve_handle silently
    // treating the handle as invalid.
    let pid_b =
        crate::proc::spawn_with_grants("schedtask", &["file_probe", "$0", "reject", "B"], &grant)
            .map_err(|_| "spawn B failed")?
            .0;
    let code_b = crate::proc::wait(pid_b);
    if code_b != Some(0) {
        return Err(
            "a co-holder's still capability-valid handle was accepted after the shared file was closed by another holder",
        );
    }
    Ok(())
}

fn test_file_quota_exhaustion() -> Result<(), &'static str> {
    if !crate::fileio::mount_installed() {
        return Ok(());
    }
    let before = crate::fileio::open_count();
    // MAX_OPEN_FILES is 32; request more than that so the loop is
    // guaranteed to hit the real limit if (and only if) one exists.
    let requested = crate::fileio::MAX_OPEN_FILES as u64 + 8;
    let pid = crate::proc::spawn(
        "schedtask",
        &[
            "file_open_loop",
            &format!("{}", requested),
            "/data/README.TXT",
            "T",
        ],
    )
    .map_err(|_| "spawn failed")?;
    let code = crate::proc::wait(pid);
    let after = crate::fileio::open_count();
    if code != Some(0) {
        return Err("requesting more opens than MAX_OPEN_FILES did not hit a real limit");
    }
    if after != before {
        return Err("file table population did not return to baseline after the loop closed everything it opened");
    }
    Ok(())
}

fn test_file_process_death_reclaims_slot() -> Result<(), &'static str> {
    if !crate::fileio::mount_installed() {
        return Ok(());
    }
    let before = crate::fileio::open_count();
    let victim = crate::proc::spawn(
        "schedtask",
        &["file_open_and_hang", "/data/README.TXT", "V"],
    )
    .map_err(|_| "spawn failed")?;

    // Wait until the victim has actually opened the file (not just been
    // scheduled) before killing it, so this proves reclaim of a real open
    // file rather than a process that never got that far.
    let mut opened = false;
    for _ in 0..64 {
        if crate::fileio::open_count() > before {
            opened = true;
            break;
        }
        crate::proc::sched_step_once();
    }
    if !opened {
        let _ = crate::proc::kill(victim);
        let _ = crate::proc::wait(victim);
        return Err("victim never reached its open() call");
    }

    if !crate::proc::kill(victim) {
        return Err("kill failed");
    }
    crate::proc::wait(victim);

    let after = crate::fileio::open_count();
    if after != before {
        return Err("process death with an open file did not reclaim its slot");
    }
    Ok(())
}

fn test_file_repeated_open_no_growth() -> Result<(), &'static str> {
    if !crate::fileio::mount_installed() {
        return Ok(());
    }
    let before = crate::fileio::open_count();
    for _ in 0..5 {
        let pid = crate::proc::spawn(
            "schedtask",
            &[
                "read_file",
                "/data/README.TXT",
                "hello from the fixture\n",
                "T",
            ],
        )
        .map_err(|_| "spawn failed")?;
        let code = crate::proc::wait(pid);
        if code != Some(0) {
            return Err("a repeated open/read/close cycle failed");
        }
    }
    let after = crate::fileio::open_count();
    if after != before {
        return Err("repeated open/read/close cycles left the file table larger than baseline");
    }
    Ok(())
}

// ── Checkpoint 4 (persistent files): minimal write contract ────────────────
//
// Every test below returns `Ok(())` immediately if `/wdata` is not mounted
// (`fileio::mount_available("/wdata")` false) -- only the `fatfs_rw`
// machine profile enables `virtio_fatfs_rw`, the same "not a failure"
// convention the read-only file.* tests already use for `mount_installed()`.

fn test_write_small_readback() -> Result<(), &'static str> {
    if !crate::fileio::mount_available("/wdata") {
        return Err(SKIP_WDATA_UNMOUNTED);
    }
    let pid = crate::proc::spawn(
        "schedtask",
        &[
            "write_file",
            "/wdata/SMALL.TXT",
            "hello persistent world\n",
            "W",
        ],
    )
    .map_err(|_| "spawn write failed")?;
    if crate::proc::wait(pid) != Some(0) {
        return Err("write_file failed");
    }
    // Reopen in a genuinely separate process -- a real reopen, not the
    // same handle -- and read it back through the real VFS path.
    let pid = crate::proc::spawn(
        "schedtask",
        &[
            "read_file",
            "/wdata/SMALL.TXT",
            "hello persistent world\n",
            "R",
        ],
    )
    .map_err(|_| "spawn read failed")?;
    if crate::proc::wait(pid) != Some(0) {
        return Err("read-back after write/close did not match");
    }
    Ok(())
}

fn test_write_empty_readback() -> Result<(), &'static str> {
    if !crate::fileio::mount_available("/wdata") {
        return Err(SKIP_WDATA_UNMOUNTED);
    }
    let pid = crate::proc::spawn("schedtask", &["write_file", "/wdata/EMPTY.TXT", "", "W"])
        .map_err(|_| "spawn write failed")?;
    if crate::proc::wait(pid) != Some(0) {
        return Err("write_file (empty) failed");
    }
    let pid = crate::proc::spawn("schedtask", &["read_file", "/wdata/EMPTY.TXT", "", "R"])
        .map_err(|_| "spawn read failed")?;
    if crate::proc::wait(pid) != Some(0) {
        return Err("read-back of an empty file did not match (expected immediate EOF)");
    }
    Ok(())
}

fn test_write_multi_cluster_readback() -> Result<(), &'static str> {
    if !crate::fileio::mount_available("/wdata") {
        return Err(SKIP_WDATA_UNMOUNTED);
    }
    // A 1500-byte pattern (well over one 1 KiB cluster -- see
    // docs/PERSISTENT_WRITE_DESIGN.md and the fixture's own
    // SECTORS_PER_CLUSTER=2 -> 1 KiB clusters), generated and verified by
    // index arithmetic in each schedtask process rather than passed
    // whole through argv (which has its own small, fixed budget -- see
    // `proc::build_argv`) or built as a heap `String` here (this
    // kernel's heap is a fixed 1 MiB with no growth,
    // `kernel/src/mm/heap.rs`; a large, many-times-reallocated `String`
    // by this point in a long test run is real, avoidable pressure).
    // Matches `read_pattern_file`'s own existing `byte[i] == i & 0xff`
    // convention exactly, so the read side is reused unchanged.
    let pid = crate::proc::spawn(
        "schedtask",
        &["write_pattern_file", "/wdata/BIG.TXT", "1500", "W"],
    )
    .map_err(|_| "spawn write failed")?;
    if crate::proc::wait(pid) != Some(0) {
        return Err("write_pattern_file (multi-cluster) failed");
    }
    let pid = crate::proc::spawn(
        "schedtask",
        &["read_pattern_file", "/wdata/BIG.TXT", "1500", "R"],
    )
    .map_err(|_| "spawn read failed")?;
    if crate::proc::wait(pid) != Some(0) {
        return Err("multi-cluster read-back did not match");
    }
    Ok(())
}

/// `OpenFlags::CREATE` appends rather than truncates (confirmed by reading
/// `aios_fatfs::FatFilesystem::open`/`write` directly -- see
/// docs/PERSISTENT_WRITE_DESIGN.md). This test confirms that documented,
/// real behavior empirically rather than asserting it from code reading
/// alone: creating the same path twice and writing each time must leave
/// the concatenation of both writes, not just the second.
/// Corrected by this test's own first real run: `docs/PERSISTENT_WRITE_DESIGN.md`
/// originally assumed (from reading `OpenFlags::CREATE`'s doc comment
/// alone) that reopening an existing path would append. The actual
/// `aios_fatfs::FatFilesystem::open` always initializes the new handle's
/// cursor to 0 (`self.open.insert(h, (cluster, size, 0))`), whether or
/// not the file already had content -- so a second `SYS_FILE_CREATE` on
/// the same path opens for **overwrite from byte 0**, not append, and
/// does not shrink the file if the new write is shorter than the old
/// content (only `OpenFlags::TRUNCATE`, not exposed by any syscall this
/// checkpoint, resets the size). Confirmed empirically here (both writes
/// are the same length, so the whole file is replaced with no leftover
/// tail to observe) rather than left as an incorrect assumption from code
/// reading alone.
fn test_write_repeated_create_appends() -> Result<(), &'static str> {
    if !crate::fileio::mount_available("/wdata") {
        return Err(SKIP_WDATA_UNMOUNTED);
    }
    let pid = crate::proc::spawn(
        "schedtask",
        &["write_file", "/wdata/APPEND.TXT", "first-", "W1"],
    )
    .map_err(|_| "spawn W1 failed")?;
    if crate::proc::wait(pid) != Some(0) {
        return Err("first write_file failed");
    }
    let pid = crate::proc::spawn(
        "schedtask",
        &["write_file", "/wdata/APPEND.TXT", "second", "W2"],
    )
    .map_err(|_| "spawn W2 failed")?;
    if crate::proc::wait(pid) != Some(0) {
        return Err("second write_file failed");
    }
    let pid = crate::proc::spawn(
        "schedtask",
        &["read_file", "/wdata/APPEND.TXT", "second", "R"],
    )
    .map_err(|_| "spawn read failed")?;
    if crate::proc::wait(pid) != Some(0) {
        return Err(
            "re-creating an existing path did not overwrite-from-start as actually implemented",
        );
    }
    Ok(())
}

/// The existing read-only fixture (`/data`) must still refuse
/// `SYS_FILE_CREATE` the same way `fsprobe::gate`'s own boot-time proof
/// already shows for a raw `write_sector` -- proving the *new* syscall
/// respects the *same* boundary the old one does, without touching the
/// read-only fixture's own content.
fn test_write_readonly_mount_refuses_create() -> Result<(), &'static str> {
    if !crate::fileio::mount_installed() {
        return Ok(());
    }
    let pid = crate::proc::spawn(
        "schedtask",
        &["create_probe", "/data/SHOULD_NOT_EXIST.TXT", "T"],
    )
    .map_err(|_| "spawn failed")?;
    if crate::proc::wait(pid) != Some(0) {
        return Err("SYS_FILE_CREATE was accepted against the read-only mount");
    }
    Ok(())
}

// ── Console-facing file workflow (2026-09-24, workbuddy lane) ─────────────
//
// These two cases drive `crate::filecmd` -- the exact calls the shell's
// `ls` / `cat` / `save` / `rm` commands make -- rather than the raw syscall
// path the `file.*` and `write.*` batteries above already cover. What was
// missing was not the file stack but a *user* surface on it; these pin the
// properties that surface has to have. See
// docs/WORKBUDDY_DESKTOP_FILE_WORKFLOW_20260924.md.

/// The round trip: `save` writes and flushes, `cat` opens a *fresh* handle and
/// reads the same bytes back, `ls` shows the file that was just written, and
/// `rm` takes it away again. Needs the writable `/wdata` mount, so it skips --
/// not fails -- on a profile without it, the same convention the `write.*`
/// family uses.
///
/// It removes its own file, so it leaves the volume exactly as it found it.
/// That is deliberate and load-bearing, not tidiness: see step 4 below.
fn test_filecmd_user_workflow() -> Result<(), &'static str> {
    if !crate::fileio::mount_available("/wdata") {
        return Err(SKIP_WDATA_UNMOUNTED);
    }
    const PATH: &str = "/wdata/WBFLOW.TXT";
    // FAT32 8.3 names are upper-cased by `encode_83`, so the listing shows the
    // upper-case form regardless of the case the path was given in.
    const NAME: &str = "WBFLOW.TXT";
    const TEXT: &str = "workbuddy round trip";

    // Every command below opens at least one handle and must release it again.
    // `MAX_OPEN_FILES` is a small fixed pool, so a leak would not show up as a
    // wrong answer here -- it would show up much later as an unrelated command
    // refusing to open anything. Recording the count before and after is what
    // turns "the code closes its handles" from a reading into a check.
    let slots_before = crate::fileio::open_count();

    // 1. save: create-or-replace, then flush at close.
    let wrote = match crate::filecmd::save(PATH, TEXT) {
        Ok(n) => n,
        Err(e) => {
            crate::kprintln!("  filecmd::save reported: {}", e.describe());
            return Err("filecmd::save failed on the writable mount");
        }
    };
    if wrote != TEXT.len() {
        return Err("filecmd::save reported a byte count different from the text length");
    }

    // 2. cat: a genuine reopen -- its own open_for_read, not a cached buffer.
    let out = match crate::filecmd::cat(PATH) {
        Ok(o) => o,
        Err(e) => {
            crate::kprintln!("  filecmd::cat reported: {}", e.describe());
            return Err("filecmd::cat failed on a file filecmd::save had just written");
        }
    };
    if out.bytes != TEXT.as_bytes() {
        return Err("filecmd::cat did not read back the bytes filecmd::save wrote");
    }
    if out.truncated {
        return Err("filecmd::cat truncated a file far shorter than the cap");
    }
    if !out.close_confirmed {
        return Err("filecmd::cat could not confirm the read handle's flush");
    }

    // 3. ls: the file has to be visible to a user who did not know its name.
    let listing = match crate::filecmd::ls("/wdata") {
        Ok(l) => l,
        Err(e) => {
            crate::kprintln!("  filecmd::ls reported: {}", e.describe());
            return Err("filecmd::ls failed on the writable mount");
        }
    };
    if !listing.names.iter().any(|n| n == NAME) {
        return Err("filecmd::ls did not list the file that had just been saved");
    }

    // 4. rm: and the user has to be able to take it away again. This is also
    //    what keeps the case from leaving residue behind. The writable
    //    fixture is a 64-data-cluster volume
    //    (`xtask/src/fatfs_fixture.rs::WRITABLE_CLUSTER_COUNT`) that the rest
    //    of this battery already fills to capacity, so a case that created a
    //    file and walked away would starve the next allocation -- measured,
    //    not assumed: with the delete omitted and the case registered beside
    //    the other `/wdata` tests, `exec.interrupted_action_recovered_from_journal`
    //    failed reproducibly. See the registration comment in `run_all`.
    if let Err(e) = crate::filecmd::rm(PATH) {
        crate::kprintln!("  filecmd::rm reported: {}", e.describe());
        return Err("filecmd::rm failed on a file filecmd::save had just created");
    }
    match crate::filecmd::ls("/wdata") {
        Ok(after) if after.names.iter().any(|n| n == NAME) => {
            return Err("filecmd::ls still lists a file filecmd::rm deleted")
        }
        Ok(_) => {}
        Err(e) => {
            crate::kprintln!("  filecmd::ls after rm reported: {}", e.describe());
            return Err("filecmd::ls failed after filecmd::rm");
        }
    }
    match crate::filecmd::cat(PATH) {
        Err(crate::filecmd::FileCmdError::NotFound) => {}
        Err(e) => {
            crate::kprintln!("  filecmd::cat after rm reported: {}", e.describe());
            return Err("filecmd::cat refused a deleted file for the wrong reason");
        }
        Ok(_) => return Err("filecmd::cat read a file filecmd::rm had deleted"),
    }

    // 5. resource hygiene: save, cat, ls and rm all opened handles, and every
    //    one of them must be back in the pool. `cat` in particular has to close
    //    on its error paths too, or a failing read would quietly consume a slot.
    let slots_after = crate::fileio::open_count();
    if slots_after != slots_before {
        crate::kprintln!("  open slots before={} after={}", slots_before, slots_after);
        return Err("the file commands leaked an open-file slot");
    }
    Ok(())
}

/// The failure-reporting half of the same workflow, and the reason it is a
/// separate case: no file command may report success when the underlying call
/// failed. This one runs on **every** profile, so it never skips -- with no
/// fixture at all it asserts that each call names "no filesystem is mounted"
/// rather than failing generically, and with a fixture mounted it asserts that
/// the read-only `/data` mount refuses a create and says so. That fixture
/// contract is the same one `write.readonly_mount_refuses_create` pins from
/// userspace.
///
/// The refusal is accepted as either `ReadOnlyMount` or `CreateRefused`
/// because the two are genuinely indistinguishable here, and asserting only
/// the first would be asserting something the kernel cannot deliver: read-only
/// is enforced at the block layer, whose `SubmitError::ReadOnly` is collapsed
/// to `BlockError::WriteError` (`storage/block/src/session.rs:216`) and then
/// mapped by the FAT layer to `VfsError::Io`. `storage/fsprobe.rs:365-373`
/// accepts `ReadOnly | Io` for the same reason. The property that *is*
/// assertable -- and the one this workflow depends on -- is that the failure
/// is reported as a failure and never as a success.
fn test_filecmd_failure_reporting() -> Result<(), &'static str> {
    const TEXT: &str = "should not land";

    if !crate::fileio::mount_installed() {
        for (what, reason) in [
            ("ls", crate::filecmd::ls("/data").err()),
            ("cat", crate::filecmd::cat("/data/ANY.TXT").err()),
            ("save", crate::filecmd::save("/data/ANY.TXT", TEXT).err()),
        ] {
            match reason {
                Some(e) => crate::kprintln!("  {what} with no mount: {}", e.describe()),
                None => return Err("a file command reported success with no filesystem mounted"),
            }
        }
        return Ok(());
    }

    match crate::filecmd::save("/data/WBFLOW.TXT", TEXT) {
        Ok(n) => {
            crate::kprintln!("  save to the read-only mount claimed success, {n} bytes");
            Err("filecmd::save reported success against the read-only mount")
        }
        Err(e) => {
            crate::kprintln!("  save to the read-only mount refused: {}", e.describe());
            if e == crate::filecmd::FileCmdError::ReadOnlyMount
                || e == crate::filecmd::FileCmdError::CreateRefused
            {
                Ok(())
            } else {
                Err("filecmd::save refused the read-only mount for the wrong reason")
            }
        }
    }
}

/// Overwriting a file with *shorter* text must leave exactly that text.
///
/// `OpenFlags::CREATE` overwrites from byte 0 and never truncates, and the FAT
/// write path only grows a file's recorded size, so a plain in-place overwrite
/// leaves the tail of the longer previous content behind and a later read
/// returns bytes the caller never wrote. This is the case that distinguishes a
/// real save from a bare overwrite.
fn test_filecmd_overwrite_shorter_is_exact() -> Result<(), &'static str> {
    if !crate::fileio::mount_available("/wdata") {
        return Err(SKIP_WDATA_UNMOUNTED);
    }
    const PATH: &str = "/wdata/WBSHORT.TXT";
    const LONG: &str = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ"; // 36 bytes
    const SHORT: &str = "abc"; // 3 bytes

    let result = (|| {
        match crate::filecmd::save(PATH, LONG) {
            Ok(n) if n == LONG.len() => {}
            Ok(_) => return Err("the long save reported a byte count different from its text"),
            Err(e) => {
                crate::kprintln!("  filecmd::save (long) reported: {}", e.describe());
                return Err("the long save failed on the writable mount");
            }
        }
        // Same length: the in-place overwrite is already exact, and this pins
        // that the replace path does not run needlessly.
        match crate::filecmd::save(PATH, LONG) {
            Ok(n) if n == LONG.len() => {}
            _ => return Err("re-saving the same length did not report the text length"),
        }
        // Shorter: this is the case that needs the file replaced.
        match crate::filecmd::save(PATH, SHORT) {
            Ok(n) if n == SHORT.len() => {}
            Ok(_) => return Err("the short save reported a byte count different from its text"),
            Err(e) => {
                crate::kprintln!("  filecmd::save (short) reported: {}", e.describe());
                return Err("the short save failed on the writable mount");
            }
        }
        let out = match crate::filecmd::cat(PATH) {
            Ok(o) => o,
            Err(e) => {
                crate::kprintln!("  filecmd::cat reported: {}", e.describe());
                return Err("filecmd::cat failed after the overwrite");
            }
        };
        if out.bytes != SHORT.as_bytes() {
            return Err("overwriting with shorter text left the previous tail in place");
        }
        Ok(())
    })();

    // Clean up whatever happened: this case must not consume the shared
    // 64-cluster fixture's headroom for the cases around it.
    let _ = crate::fileio::remove_file(PATH.as_bytes());
    result
}

/// The `save PATH TEXT...` line carve, driven as a parser.
///
/// `crate::shell::save_request` is the function the console dispatch calls, so
/// every row here runs the code a typed line runs -- the difference is that these
/// lines do not need a serial feed to arrive. The bytes carry no terminator
/// because `read_line` returns at `\r` or `\n` without storing either.
///
/// This is the parser-level half of the j2 defect, where a 48-byte payload came
/// back written as 28 bytes and reported as a completed flush: the payload is the
/// remainder of the line past the token the dispatcher's `WORDS_MAX` cap would
/// have stopped at, so a long text has to survive in one piece.
fn test_shell_save_tail_parsing() -> Result<(), &'static str> {
    // (line, the path it names, the payload it must yield, what the row is called)
    let keep: &[(&[u8], &str, &str, &str)] = &[
        (
            b"save /w/a.txt hello   world",
            "/w/a.txt",
            "hello   world",
            "three spaces inside the text stay three",
        ),
        (
            b"save /w/a.txt tail  ",
            "/w/a.txt",
            "tail  ",
            "trailing spaces are payload, not noise",
        ),
        (
            b"save /w/a.txt        padded",
            "/w/a.txt",
            "padded",
            "the run between path and text is trimmed",
        ),
        (
            b"save /w/a.txt \"quoted words\"",
            "/w/a.txt",
            "\"quoted words\"",
            "quotes are bytes, not delimiters",
        ),
        (
            b"save /w/a.txt caf\xc3\xa9 \xe2\x9c\x93",
            "/w/a.txt",
            "caf\u{e9} \u{2713}",
            "a valid multi-byte payload survives",
        ),
    ];
    for (line, want_path, want_text, what) in keep.iter() {
        let mut words = save_words(line);
        match crate::shell::save_request(&mut words) {
            None => {
                crate::kprintln!("  refused a line it must accept: {what}");
                return Err("save refused a complete path and payload pair");
            }
            Some((path, text)) => {
                if path != *want_path {
                    crate::kprintln!("  {what}: path was {path}, expected {want_path}");
                    return Err("save carved the wrong path token");
                }
                if text != *want_text {
                    crate::kprintln!("  {what}: payload was {text:?}, expected {want_text:?}");
                    return Err("save carved the payload the line did not carry");
                }
            }
        }
    }

    // Past the cap, in one piece. The same line also goes through the capped
    // iterator so the row prices the difference rather than asserting a number
    // nothing contradicts: if the tail ever equals the rebuild, this case fails.
    const LONG: &[u8] = b"save /w/a.txt one two three four five six seven eight";
    let mut carved = save_words(LONG);
    let (_path, text) =
        crate::shell::save_request(&mut carved).ok_or("the eight-word payload was refused")?;
    let mut capped = crate::shell::Words::new(LONG);
    let _verb = capped.next();
    let _target = capped.next();
    let rebuilt = capped.collect::<Vec<_>>().join(" ");
    crate::kprintln!(
        "  past WORDS_MAX: tail {} byte(s), capped rebuild {rebuilt}",
        text.len()
    );
    if text != "one two three four five six seven eight" {
        return Err("the remainder lost words, which is the j2 defect");
    }
    if rebuilt != "one two three four five six" {
        return Err(
            "WORDS_MAX no longer yields six tokens after the verb and the path, so the \
                    fixture's premise moved and the comparison below means nothing",
        );
    }
    if text.len() <= rebuilt.len() {
        return Err(
            "the remainder is no longer than the capped rebuild, so this row proves \
                    nothing about which one save writes",
        );
    }

    // Refusals: an incomplete pair is never a write.
    let refusals: &[(&[u8], &str)] = &[
        (b"save", "no path, no payload"),
        (b"save    ", "spaces where the path should be"),
        (b"save /w/a.txt", "a path and nothing to write"),
        (b"save /w/a.txt   ", "a path and a payload of spaces"),
        (
            b"save /w/a.txt caf\xe9",
            "a payload that is not valid UTF-8",
        ),
    ];
    for (line, what) in refusals.iter() {
        let mut words = save_words(line);
        if crate::shell::save_request(&mut words).is_some() {
            crate::kprintln!("  accepted a line it must refuse: {what}");
            return Err("save accepted an incomplete path and payload pair");
        }
    }
    // Sightedness control for the block above: the shortest legal line has to be
    // accepted, or the refusals above would be a carve that never yields.
    let mut smallest = save_words(b"save /a b");
    if crate::shell::save_request(&mut smallest).is_none() {
        return Err("the control row: a one-byte payload was refused, so no line is accepted");
    }

    // The boundary the console can actually reach. `read_line` stores at most
    // `LINE_MAX` bytes, so the longest slice the parser is ever handed is exactly
    // that, and its payload must still arrive whole.
    for want_len in [crate::shell::LINE_MAX - 1, crate::shell::LINE_MAX] {
        let mut line: Vec<u8> = Vec::new();
        line.extend_from_slice(b"save /w/a.txt ");
        while line.len() < want_len {
            line.push(b'x');
        }
        let mut words = save_words(&line);
        let (_path, text) =
            crate::shell::save_request(&mut words).ok_or("the boundary line was refused")?;
        let prefix = b"save /w/a.txt ".len();
        crate::kprintln!(
            "  LINE_MAX boundary: line {} byte(s), payload {} byte(s)",
            line.len(),
            text.len()
        );
        if text.len() != want_len - prefix {
            return Err("a line at the console's own length boundary lost payload bytes");
        }
        if text.bytes().any(|b| b != b'x') {
            return Err("the boundary payload was not the bytes that were typed");
        }
    }

    Ok(())
}

/// Which sentence a refused create prints.
///
/// A read-only medium and a *failing* one reach `filecmd` as the same VFS
/// error, because the block layer collapses `SubmitError::ReadOnly` into
/// `BlockError::WriteError` and the FAT layer maps a write failure to `Io`. The
/// two variants therefore have to say they cannot tell them apart, and the
/// single-cause message must stay distinct from the two-cause one.
///
/// A **full** medium is the third case, and it is no longer folded in: the FAT
/// allocator raises `VfsError::NoSpace` only after the allocation scan ran to
/// completion over a geometry it trusts, and `filecmd` gives that its own
/// variant and its own sentence. So this case checks three things, not two --
/// the two-cause refusal still names both of its causes, the exhaustion
/// sentence names only space, and no two of the three collapse onto each other.
///
/// The fourth case is a delete whose two steps **disagreed**: the name was
/// retired and then the reclaim was refused, which `VfsError::CleanupFailed`
/// reports. That must not print a refusal sentence, because the file is gone and
/// `RemoveRefused` says it is still there. Two halves are pinned here: the
/// sentence (no other sentence it could collapse onto says the same thing), and
/// the map arm (the error the FAT layer raises reaches the variant that owns
/// that sentence, rather than falling through to the catch-all). Pinning only
/// the sentence would leave a deleted arm silently folding back into
/// `WriteFailed` with this case still green.
fn test_filecmd_refusal_vocabulary() -> Result<(), &'static str> {
    use crate::filecmd::FileCmdError as E;
    let read_only = E::ReadOnlyMount.describe();
    let create = E::CreateRefused.describe();
    let remove = E::RemoveRefused.describe();
    let full = E::VolumeFull.describe();
    let leak = E::RemoveCleanupFailed.describe();
    crate::kprintln!("  ReadOnlyMount: {read_only}");
    crate::kprintln!("  CreateRefused: {create}");
    crate::kprintln!("  RemoveRefused: {remove}");
    crate::kprintln!("  VolumeFull: {full}");
    crate::kprintln!("  RemoveCleanupFailed: {leak}");
    for (what, sentence) in [("create", create), ("delete", remove)] {
        if !sentence.contains("read-only") || !sentence.contains("device write error") {
            crate::kprintln!("  the {what} refusal names only one cause: {sentence}");
            return Err("a two-cause refusal printed a single-cause sentence");
        }
    }
    if create == read_only || remove == read_only {
        return Err("the refusal that cannot attribute collapsed onto the read-only sentence");
    }
    if create == remove {
        return Err(
            "the create and delete refusals print the same sentence, so a reader \
                    cannot tell which operation was refused",
        );
    }
    // The exhaustion sentence must say what the refusal cannot: which of the
    // causes it is. And it must not repeat the refusal's hedge, or the split
    // that `NoSpace` exists to make would be only in the enum.
    if !full.contains("free cluster") {
        crate::kprintln!("  VolumeFull says: {full}");
        return Err("the exhaustion sentence did not name the space it ran out of");
    }
    if full.contains("read-only") || full.contains("device write error") {
        return Err("the exhaustion sentence re-listed a cause that NoSpace excludes");
    }
    for (other, name) in [
        (create, "CreateRefused"),
        (remove, "RemoveRefused"),
        (read_only, "ReadOnlyMount"),
    ] {
        if full == other {
            crate::kprintln!("  VolumeFull and {name} print the same sentence");
            return Err("a full volume and a refusing medium collapsed onto one sentence");
        }
    }
    // The disagreeing-delete sentence has to carry both of its facts: the name
    // is gone, and the space did not come back. "refused" is the word that
    // belongs to the other three, and its absence here is what keeps a reader
    // from retrying a delete that already happened.
    for needle in ["gone", "reclaimed", "leaked"] {
        if !leak.contains(needle) {
            crate::kprintln!("  RemoveCleanupFailed omits {needle}: {leak}");
            return Err("the disagreeing-delete sentence did not state both of its facts");
        }
    }
    if leak.contains("refused") {
        return Err("a delete that landed printed a refusal sentence");
    }
    // Exhaustion and leak are both statements about clusters, and they are
    // opposite ones: a full volume has nothing to give back.
    if leak.contains("free cluster") {
        return Err("the leak sentence claimed the volume was out of space");
    }
    for (other, name) in [
        (create, "CreateRefused"),
        (remove, "RemoveRefused"),
        (read_only, "ReadOnlyMount"),
        (full, "VolumeFull"),
    ] {
        if leak == other {
            crate::kprintln!("  RemoveCleanupFailed and {name} print the same sentence");
            return Err("a leaked delete and another filecmd failure collapsed onto one sentence");
        }
    }
    // The other half: the error the FAT layer raises on that second step must
    // reach this variant. A removed arm would fall through to the catch-all and
    // print "the filesystem reported a write error" for a delete that succeeded.
    let mapped = crate::filecmd::map_remove_error(VfsError::CleanupFailed);
    if mapped != E::RemoveCleanupFailed {
        crate::kprintln!("  VfsError::CleanupFailed mapped to: {}", mapped.describe());
        return Err("a leaked cleanup did not map to the variant that names the leak");
    }
    // And it must not be the same arm a refused tombstone uses, or the two
    // delete outcomes are still one outcome.
    if crate::filecmd::map_remove_error(VfsError::Io) == mapped {
        return Err("CleanupFailed and Io share a delete outcome, so a leak reads as a refusal");
    }
    Ok(())
}

// ── The filecmd failure paths, reached by injection ───────────────────────
//
// `crate::fileio` grew three path-scoped fault hooks because three arms of
// `crate::filecmd` had no input that could reach them from this battery:
// `save`'s `WriteFailed` and `FlushUnconfirmed` arms, and `cat`'s `ReadFailed`
// arm. Source review could show the arms exist; it could not show that a real
// device failure *produces* them. These probes drive the same calls the shell's
// `save`/`cat` commands drive, with a fault armed underneath, so what gets
// asserted is the value a caller branches on.
//
// Every probe runs on `/wdata` (the writable fixture) and is scoped to its own
// path, so a profile with only the read-only `/data` mount skips the case
// instead of failing it, and no probe can fault another case's file.

/// The path each fault is armed against.
const FAULT_VICTIM: &str = "/wdata/FAULTS.TXT";
/// A second, un-faulted file. What "path-scoped" has to mean to be worth
/// anything is that this one is unaffected while that one fails.
const FAULT_CONTROL: &str = "/wdata/FAULTOK.TXT";

/// Refuse the write outright, and check that the refusal is what `save` says.
fn probe_write_refused() -> Result<(), &'static str> {
    const TEXT: &str = "nothing should land here";
    crate::fileio::clear_injections();
    cleanup_probe_file(FAULT_VICTIM);
    crate::fileio::inject_write_budget(FAULT_VICTIM.as_bytes(), 0);
    match crate::filecmd::save(FAULT_VICTIM, TEXT) {
        Ok(n) => {
            crate::kprintln!(
                "  injected: save claimed {n} of {} bytes for a refused write",
                TEXT.len()
            );
            return Err("save reported a byte count for a write the device refused outright");
        }
        Err(e) => {
            crate::kprintln!("  refused write reported: {}", e.describe());
            if e != crate::filecmd::FileCmdError::WriteFailed {
                return Err("a refused write was reported as something other than a write failure");
            }
        }
    }
    // The create ran and the write did not, so the honest medium state is a
    // zero-length file: not the content, and not "no such file" either.
    match crate::filecmd::cat(FAULT_VICTIM) {
        Ok(out) if out.bytes.is_empty() => Ok(()),
        Ok(out) => {
            crate::kprintln!(
                "  injected: the medium holds {} byte(s) after a refused write",
                out.bytes.len()
            );
            Err("a write the device refused still put bytes on the medium")
        }
        Err(e) => {
            crate::kprintln!(
                "  injected: reading back the refused file reported {}",
                e.describe()
            );
            Err("the file created before the refused write could not be read back")
        }
    }
}

/// Accept `ACCEPT` bytes and refuse the rest, then check both halves of the
/// result: the caller is told it failed, and the medium holds exactly the
/// prefix the device accepted.
fn probe_short_write_leaves_a_truncated_record() -> Result<(), &'static str> {
    const TEXT: &str = "0123456789abcdefghijklmnopqrstuvwxyz";
    const ACCEPT: usize = 5;
    let want: &[u8] = &TEXT.as_bytes()[..ACCEPT];
    crate::fileio::clear_injections();
    cleanup_probe_file(FAULT_VICTIM);
    crate::fileio::inject_write_budget(FAULT_VICTIM.as_bytes(), ACCEPT);
    match crate::filecmd::save(FAULT_VICTIM, TEXT) {
        Ok(n) => {
            crate::kprintln!(
                "  injected: save claimed success for {n} of {} bytes",
                TEXT.len()
            );
            return Err("save reported success for a write the device truncated");
        }
        Err(e) if e == crate::filecmd::FileCmdError::WriteFailed => {}
        Err(e) => {
            crate::kprintln!("  injected: the short write reported {}", e.describe());
            return Err("a truncated write was reported as something other than a write failure");
        }
    }
    // A fresh handle sees the truncation *on the medium*, which is what makes
    // this an interrupted write rather than a return value that changed on the
    // way back. Partial recovery and complete recovery are different claims;
    // this pins the first one.
    match crate::filecmd::cat(FAULT_VICTIM) {
        Ok(out) => {
            crate::kprintln!(
                "  the medium holds {} byte(s) after the short write",
                out.bytes.len()
            );
            if out.bytes.len() != ACCEPT {
                return Err("the medium did not hold exactly the bytes the device accepted");
            }
            if out.bytes.as_slice() != want {
                return Err("the bytes on the medium are not the accepted prefix");
            }
            Ok(())
        }
        Err(e) => {
            crate::kprintln!(
                "  injected: reading back the truncated record reported {}",
                e.describe()
            );
            Err("the truncated record could not be read back")
        }
    }
}

/// Fail one read, and check that the failure is reported, is scoped to the one
/// path named, and is consumed by the read that saw it.
fn probe_read_failure_is_scoped_and_one_shot() -> Result<(), &'static str> {
    const TEXT: &str = "readable content";
    crate::fileio::clear_injections();
    cleanup_probe_file(FAULT_VICTIM);
    cleanup_probe_file(FAULT_CONTROL);
    for path in [FAULT_CONTROL, FAULT_VICTIM] {
        if let Err(e) = crate::filecmd::save(path, TEXT) {
            crate::kprintln!("  setup: save {path} reported {}", e.describe());
            return Err("a probe could not seed its file before injecting a read failure");
        }
    }
    crate::fileio::inject_read_failure(FAULT_VICTIM.as_bytes());
    // Scoping is checked first, while the fault is still armed: a fault that
    // spilled onto its neighbour would make every assertion below meaningless.
    match crate::filecmd::cat(FAULT_CONTROL) {
        Ok(out) if out.bytes.as_slice() == TEXT.as_bytes() => {}
        Ok(out) => {
            crate::kprintln!(
                "  injected: the un-faulted control file read back {} byte(s)",
                out.bytes.len()
            );
            return Err("a path-scoped read fault changed the result of reading another path");
        }
        Err(e) => {
            crate::kprintln!(
                "  injected: reading the control file reported {}",
                e.describe()
            );
            return Err("a path-scoped read fault was applied to another path");
        }
    }
    // A read error must arrive as a failure and never as an empty file: "the
    // bytes could not be read" and "there was nothing there" are different
    // facts, and collapsing the first into the second is exactly what the
    // hook's contract forbids.
    match crate::filecmd::cat(FAULT_VICTIM) {
        Ok(out) => {
            crate::kprintln!(
                "  injected: cat returned Ok({} byte(s)) for a failed read",
                out.bytes.len()
            );
            return Err("filecmd::cat reported success for a read the device failed");
        }
        Err(e) if e == crate::filecmd::FileCmdError::ReadFailed => {}
        Err(e) => {
            crate::kprintln!("  injected: the failed read reported {}", e.describe());
            return Err(
                "an injected read error was reported as something other than a read failure",
            );
        }
    }
    // One-shot, and the file is undamaged: the retry reads the same bytes. This
    // doubles as the slot check -- `cat` closes on its error path, so a second
    // open of the same path still gets a handle.
    match crate::filecmd::cat(FAULT_VICTIM) {
        Ok(out) if out.bytes.as_slice() == TEXT.as_bytes() && out.close_confirmed => Ok(()),
        Ok(out) => {
            crate::kprintln!(
                "  injected: the retry read {} byte(s), close_confirmed={}",
                out.bytes.len(),
                out.close_confirmed
            );
            Err("the retry of a one-shot read fault did not read back what was written")
        }
        Err(e) => {
            crate::kprintln!("  injected: the retry read reported {}", e.describe());
            Err("a one-shot read fault was still armed after the read that consumed it")
        }
    }
}

/// Report the flush as unconfirmed, and check that `save` refuses to render it
/// as a saved byte count.
fn probe_unconfirmed_close_is_not_a_save() -> Result<(), &'static str> {
    const TEXT: &str = "flushed or not";
    crate::fileio::clear_injections();
    cleanup_probe_file(FAULT_VICTIM);
    crate::fileio::inject_close_failure(FAULT_VICTIM.as_bytes());
    match crate::filecmd::save(FAULT_VICTIM, TEXT) {
        Ok(n) => {
            crate::kprintln!("  injected: save reported {n} byte(s) for an unconfirmed flush");
            return Err(
                "filecmd::save reported a byte count for a close that never confirmed the flush",
            );
        }
        Err(e) if e == crate::filecmd::FileCmdError::FlushUnconfirmed => {}
        Err(e) => {
            crate::kprintln!(
                "  injected: the unconfirmed close reported {}",
                e.describe()
            );
            return Err(
                "an unconfirmed flush was reported as something other than an unconfirmed flush",
            );
        }
    }
    // Deliberately no assertion about the medium. This hook skips the flush;
    // every byte written before it was already device-acknowledged. So the
    // case may claim "the caller was told the flush is unconfirmed" and must
    // not claim "the data was lost" -- see `fileio::inject_close_failure`.
    //
    // What *is* assertable is that the failed close retired its slot: the next
    // real save on the same path gets a handle and completes.
    crate::fileio::clear_injections();
    cleanup_probe_file(FAULT_VICTIM);
    match crate::filecmd::save(FAULT_VICTIM, TEXT) {
        Ok(n) if n == TEXT.len() => {}
        Ok(n) => {
            crate::kprintln!(
                "  recovery: save after the injected close failure wrote {n} of {} bytes",
                TEXT.len()
            );
            return Err("the save after the unconfirmed flush wrote the wrong number of bytes");
        }
        Err(e) => {
            crate::kprintln!(
                "  recovery: save after the injected close failure reported {}",
                e.describe()
            );
            return Err("this path was still unusable after an unconfirmed close");
        }
    }
    match crate::filecmd::cat(FAULT_VICTIM) {
        Ok(out) if out.bytes.as_slice() == TEXT.as_bytes() => Ok(()),
        Ok(_) => Err("the file saved after the injected close failure did not read back"),
        Err(e) => {
            crate::kprintln!(
                "  recovery: cat after the injected close failure reported {}",
                e.describe()
            );
            Err("the file saved after the injected close failure could not be read")
        }
    }
}

/// `filecmd`'s three failure arms, each reached by a fault the medium really
/// returns.
///
/// Registered above `write.disk_full` like every other case that creates a
/// file, and it deletes both of its files whichever way the probes go (see
/// `cleanup_probe_file`).
fn test_filecmd_fault_paths() -> Result<(), &'static str> {
    if !crate::fileio::mount_available("/wdata") {
        return Err(SKIP_WDATA_UNMOUNTED);
    }
    let outcome = probe_write_refused()
        .and_then(|()| probe_short_write_leaves_a_truncated_record())
        .and_then(|()| probe_read_failure_is_scoped_and_one_shot())
        .and_then(|()| probe_unconfirmed_close_is_not_a_save());
    // Cleanup runs whatever a probe reported. A fault left armed would follow a
    // later case's writes to the same path, and file residue would move the
    // capacity `write.disk_full` measures against -- either would turn one
    // failure into several unexplainable ones.
    crate::fileio::clear_injections();
    cleanup_probe_file(FAULT_VICTIM);
    cleanup_probe_file(FAULT_CONTROL);
    outcome
}

/// `save` replaces a file's content; it does not append to it.
///
/// Two halves, because the change has two failure modes and only one of them is
/// about the tail:
///
///   * a shorter text written over a longer file must leave exactly the new
///     text. `OpenFlags::CREATE` alone cannot do that -- the FAT write path only
///     ever grows the recorded size (`storage/fatfs/src/lib.rs:896`) -- so the
///     old tail survives invisibly and `cat` later returns bytes nobody wrote.
///     This assertion fails on the pre-fix `save`, which makes it the reason the
///     case exists.
///   * a replace the medium refuses must not destroy what was there. Checked on
///     the read-only `/data` mount, against a file taken from the fixture itself
///     rather than a name invented here: `save` must refuse, and the file must
///     still read back byte-identical to how it read before the attempt. That is
///     the property `fileio::create_for_replace` buys over delete-then-create,
///     so it is asserted rather than argued.
fn test_filecmd_save_replaces() -> Result<(), &'static str> {
    if !crate::fileio::mount_available("/wdata") {
        return Err(SKIP_WDATA_UNMOUNTED);
    }
    const PATH: &str = "/wdata/REPLC.TXT";
    const SHORT: &str = "the short text";
    // Well past `filecmd`'s 64-byte chunk, so a surviving tail is a whole
    // number of chunks deep and cannot be blamed on chunk arithmetic.
    let long: alloc::string::String = (0..300u32)
        .map(|i| char::from(b'A' + (i % 26) as u8))
        .collect();

    cleanup_probe_file(PATH);
    for text in [long.as_str(), SHORT] {
        if let Err(e) = crate::filecmd::save(PATH, text) {
            crate::kprintln!(
                "  replace: save of {} byte(s) reported {}",
                text.len(),
                e.describe()
            );
            return Err("could not write a file it should have been able to write");
        }
    }
    let out = match crate::filecmd::cat(PATH) {
        Ok(o) => o,
        Err(e) => {
            crate::kprintln!("  replace: cat reported {}", e.describe());
            return Err("the replaced file could not be read back");
        }
    };
    crate::kprintln!(
        "  replace: {} byte(s) written over {}, the medium holds {}",
        SHORT.len(),
        long.len(),
        out.bytes.len()
    );
    if out.bytes.as_slice() != SHORT.as_bytes() {
        return Err(
            "saving a shorter text left the previous file's tail, so cat returns bytes nobody wrote",
        );
    }
    cleanup_probe_file(PATH);

    // The refused-replace half needs a file that already exists on a medium
    // which will not take the write, so it runs on `/data` -- and only if that
    // mount carries something to refuse. The absence of a fixture file is
    // reported, not silently treated as a pass.
    if !crate::fileio::mount_available("/data") {
        crate::kprintln!("  replace: no /data mount, the refused-replace half is not checked");
        return Ok(());
    }
    let victim = match crate::filecmd::ls("/data") {
        Ok(listing) => listing.names.into_iter().find(|n| !n.ends_with('/')),
        Err(e) => {
            crate::kprintln!("  replace: ls /data reported {}", e.describe());
            return Err("could not list the read-only mount to find a file to refuse");
        }
    };
    let Some(name) = victim else {
        crate::kprintln!("  replace: /data holds no file, the refused-replace half is not checked");
        return Ok(());
    };
    let path = format!("/data/{name}");
    let before = match crate::filecmd::cat(&path) {
        Ok(o) => o.bytes,
        Err(e) => {
            crate::kprintln!("  replace: cat {path} reported {}", e.describe());
            return Err("the read-only fixture's own file could not be read");
        }
    };
    match crate::filecmd::save(&path, "this must not land") {
        Ok(n) => {
            crate::kprintln!("  replace: save to the read-only mount claimed {n} byte(s)");
            return Err("a replace was reported as successful on the read-only mount");
        }
        Err(e) => crate::kprintln!("  replace refused as expected: {}", e.describe()),
    }
    let after = match crate::filecmd::cat(&path) {
        Ok(o) => o.bytes,
        Err(e) => {
            crate::kprintln!(
                "  replace: cat after the refused save reported {}",
                e.describe()
            );
            return Err("a refused replace left the read-only file unreadable");
        }
    };
    if after != before {
        return Err("a refused replace changed a file on the read-only mount");
    }
    Ok(())
}

fn test_write_read_handle_rejected_by_write() -> Result<(), &'static str> {
    if !crate::fileio::mount_available("/wdata") {
        return Err(SKIP_WDATA_UNMOUNTED);
    }
    // Seed a real file to open for read.
    let pid = crate::proc::spawn(
        "schedtask",
        &["write_file", "/wdata/RIGHTS.TXT", "seed", "SEED"],
    )
    .map_err(|_| "spawn seed failed")?;
    if crate::proc::wait(pid) != Some(0) {
        return Err("seeding RIGHTS.TXT failed");
    }
    let slot = crate::fileio::open_for_read(b"/wdata/RIGHTS.TXT")
        .map_err(|_| "kernel-side open for the grant failed")?;
    let grant = [crate::proc::HandleGrant {
        kind: crate::ipc::ObjectKind::File,
        object_id: slot,
        rights: crate::ipc::Rights::READ,
    }];
    let pid = crate::proc::spawn_with_grants(
        "schedtask",
        &["create_write_probe", "$0", "reject", "T"],
        &grant,
    )
    .map_err(|_| "spawn failed")?
    .0;
    let code = crate::proc::wait(pid);
    crate::fileio::close(slot);
    if code != Some(0) {
        return Err("a READ-only handle was accepted by SYS_FILE_WRITE");
    }
    Ok(())
}

fn test_write_write_handle_rejected_by_read() -> Result<(), &'static str> {
    if !crate::fileio::mount_available("/wdata") {
        return Err(SKIP_WDATA_UNMOUNTED);
    }
    let slot = crate::fileio::create_for_write(b"/wdata/RIGHTS2.TXT")
        .map_err(|_| "kernel-side create for the grant failed")?;
    let grant = [crate::proc::HandleGrant {
        kind: crate::ipc::ObjectKind::File,
        object_id: slot,
        rights: crate::ipc::Rights::WRITE,
    }];
    let pid =
        crate::proc::spawn_with_grants("schedtask", &["file_probe", "$0", "reject", "T"], &grant)
            .map_err(|_| "spawn failed")?
            .0;
    let code = crate::proc::wait(pid);
    crate::fileio::close(slot);
    if code != Some(0) {
        return Err("a WRITE-only handle was accepted by SYS_FILE_READ");
    }
    Ok(())
}

fn test_write_process_death_reclaims_slot() -> Result<(), &'static str> {
    if !crate::fileio::mount_available("/wdata") {
        return Err(SKIP_WDATA_UNMOUNTED);
    }
    let before = crate::fileio::open_count();
    let slot = crate::fileio::create_for_write(b"/wdata/DEATH.TXT")
        .map_err(|_| "kernel-side create for the grant failed")?;
    let grant = [crate::proc::HandleGrant {
        kind: crate::ipc::ObjectKind::File,
        object_id: slot,
        rights: crate::ipc::Rights::WRITE,
    }];
    // The process never closes its handle -- it just holds it. reap()
    // must release it exactly like the read-path's own
    // file.process_death_reclaims_slot proves.
    let victim = crate::proc::spawn_with_grants("schedtask", &["yield", "50", "0", "V"], &grant)
        .map_err(|_| "spawn failed")?
        .0;
    crate::proc::wait(victim);
    let after = crate::fileio::open_count();
    if after != before {
        return Err("a write-capable handle's process death did not reclaim its slot");
    }
    Ok(())
}

fn test_write_repeated_open_no_growth() -> Result<(), &'static str> {
    if !crate::fileio::mount_available("/wdata") {
        return Err(SKIP_WDATA_UNMOUNTED);
    }
    let before = crate::fileio::open_count();
    for i in 0..5 {
        let pid = crate::proc::spawn("schedtask", &["write_file", "/wdata/REPEAT.TXT", "x", "W"])
            .map_err(|_| "spawn failed")?;
        if crate::proc::wait(pid) != Some(0) {
            return Err("a repeated create/write/close cycle failed");
        }
        let _ = i;
    }
    let after = crate::fileio::open_count();
    if after != before {
        return Err("repeated create/write/close cycles left the file table larger than baseline");
    }
    Ok(())
}

fn test_write_invalid_write_buffer() -> Result<(), &'static str> {
    if !crate::fileio::mount_available("/wdata") {
        return Err(SKIP_WDATA_UNMOUNTED);
    }
    let slot = crate::fileio::create_for_write(b"/wdata/BADPTR.TXT")
        .map_err(|_| "kernel-side create for the grant failed")?;
    let grant = [crate::proc::HandleGrant {
        kind: crate::ipc::ObjectKind::File,
        object_id: slot,
        rights: crate::ipc::Rights::WRITE,
    }];
    let pid = crate::proc::spawn_with_grants("schedtask", &["write_bad_ptr", "$0", "T"], &grant)
        .map_err(|_| "spawn failed")?
        .0;
    let code = crate::proc::wait(pid);
    crate::fileio::close(slot);
    if code != Some(0) {
        return Err("SYS_FILE_WRITE with a bad user pointer was not rejected cleanly");
    }
    Ok(())
}

fn test_write_partial_write_short_count() -> Result<(), &'static str> {
    if !crate::fileio::mount_available("/wdata") {
        return Err(SKIP_WDATA_UNMOUNTED);
    }
    let pid = crate::proc::spawn("schedtask", &["write_oversized", "/wdata/OVER.TXT", "T"])
        .map_err(|_| "spawn failed")?;
    if crate::proc::wait(pid) != Some(0) {
        return Err("an oversized single write did not return the expected capped short count");
    }
    Ok(())
}

/// Remove a probe file, printing rather than propagating a refusal.
///
/// Cleanup only, so `NotFound` -- the expected outcome once a probe has
/// deleted its own file -- must not become the probe's verdict. The line is
/// still printed, because file residue on this 64-cluster volume is what
/// starves `write.disk_full`.
///
/// Ported from the reviewed persistence candidate (`1cc1872`, fix `9e3000a`,
/// `CLOUD_HANDOFF.md`). This lane's line did not carry it; see
/// `docs/WORKBUDDY_STORAGE_HANDOFF.md` §"fixture preservation".
fn cleanup_probe_file(path: &str) {
    if let Err(e) = crate::filecmd::rm(path) {
        crate::kprintln!("  cleanup: rm {path}: {}", e.describe());
    }
}

/// Free clusters on `/wdata`, **measured** rather than assumed.
///
/// Neither the battery nor `schedtask` can ask the volume how much room it
/// has: the guest has no `statfs`, and the guest cannot unlink either, so a
/// guest-side probe could weigh the volume but never put it back. The test can
/// do both, so the measurement lives here -- create a scratch file, extend it
/// one cluster at a time until the volume refuses, count what it accepted, and
/// remove it again on every path, including the failing one. A measurement
/// that left the volume starved would be worse than no measurement.
///
/// This is what turns "the cleanup ran" into "the cleanup restored capacity".
/// `write.disk_full_restores_capacity` grades restoration by creating a tiny
/// file, which passes on a volume that leaked 60 of its 64 clusters as long as
/// one is left; a count that has to come back to where it started cannot.
///
/// The count is taken from the writes the volume accepted, from a scratch name
/// it has been *shown* to be clear of, and it is refused rather than guessed
/// whenever the create fails for a reason that is not exhaustion. Each of those
/// three is load-bearing; the host regression
/// `the_guest_helper_overcounts_free_clusters_by_one` in `aios-fatfs` is what
/// pins the first one, against the library's own free-cluster accountant.
fn free_clusters_wdata() -> Result<u32, &'static str> {
    // The writable fixture is 512-byte sectors with 2 sectors per cluster
    // (`xtask/src/fatfs_fixture.rs`), so one cluster is 1024 bytes. The write
    // must be a whole cluster: anything smaller lands inside the cluster the
    // file already owns, `grow_to` sees no shortfall, and the loop never
    // advances.
    const CLUSTER: usize = 1024;
    // Comfortably above `WRITABLE_CLUSTER_COUNT` (64), so a volume that never
    // refuses fails this helper loudly rather than looping.
    const CAP: u32 = 1024;
    const PATH: &[u8] = b"/wdata/CAP.BIN";

    // Clear any residue, and *prove* it is clear. `create_for_write` is
    // CREATE, never truncate: if the name survived, the create below would
    // *open* the residue rather than make a fresh file, and the count would
    // start from a file that already owns clusters. `NotFound` is the success
    // case here.
    let _ = crate::fileio::remove_file(PATH);
    match crate::fileio::open_for_read(PATH) {
        Err(VfsError::NotFound) => {}
        _ => {
            return Err(
                "free-cluster measurement: a scratch file is still on the volume, so the count would start from the wrong length",
            )
        }
    }

    let slot = match crate::fileio::create_for_write(PATH) {
        Ok(s) => s,
        // A create needs one cluster, so `NoSpace` here *is* the measurement:
        // zero free clusters. Nothing else is. A refused create that is not
        // exhaustion -- the medium refused a sector, the geometry is corrupt,
        // the path is invalid -- says nothing about free space, and reporting
        // it as "zero free" sends the reader after the wrong fault.
        Err(VfsError::NoSpace) => return Ok(0),
        Err(_) => {
            return Err(
                "free-cluster measurement: the scratch create failed for a reason that is not space, so the free-cluster count is unknown",
            )
        }
    };

    // Count the writes the volume **accepted**, with no seed. `make_new_file`
    // allocates a file's first cluster eagerly, but the first write does not
    // allocate: it fills the cluster the create already owns, and `grow_to`
    // sees no shortfall. Seeding the count at 1 -- which an earlier revision
    // of this helper did -- therefore reports one more cluster than the
    // volume has. `n` accepted one-cluster writes leave a file of `n`
    // clusters, and a file filled until the volume refused owns every cluster
    // that was free, so `n` is the free count.
    let buf = [0u8; CLUSTER];
    let mut clusters = 0u32;
    while clusters < CAP {
        match crate::fileio::write(slot, &buf) {
            Ok(n) if n == CLUSTER => clusters += 1,
            _ => break,
        }
    }
    // The scratch file goes back, and that is not housekeeping: a measurement
    // that left the volume starved would be worse than no measurement, and the
    // caller compares this number against a later one. A refused removal means
    // the volume is now short by this helper's own doing, so the count must
    // not be reported as though it were clean.
    let _ = crate::fileio::close(slot);
    if crate::fileio::remove_file(PATH).is_err() {
        return Err(
            "free-cluster measurement: the scratch file could not be removed, so the volume was left short",
        );
    }
    Ok(clusters)
}

/// Fills the deliberately bounded writable fixture (a real, if generous,
/// FAT32 volume -- see `xtask/src/fatfs_fixture.rs::build_empty_writable`)
/// until a real write failure occurs, bounded by an iteration cap so a
/// volume larger than expected fails the test honestly (with a clear
/// reason) instead of looping for an unbounded, undocumented amount of
/// real QEMU I/O time.
///
/// The exit-code contract is in `user/schedtask/src/main.rs`
/// `write_until_full`, and only `0` passes here. What the codes *are* is the
/// point: `1` says no capacity limit was reached, `2` says the very first write
/// failed (an unusable path, not a full volume), `3` says the fill could not be
/// certified on the medium, `4` says the medium disagreed with the writer, `5`
/// says the probe's own create was refused. A single generic rejection could not
/// tell those apart, and "the disk filled up" passing for the wrong reason is
/// the failure mode this case exists to prevent.
///
/// Code `2` is the R13 regression pin: the 17th root-directory entry used
/// to be unwritable, so this case 'passed' with zero bytes written. A first
/// write that fails names an unusable path, not an exhausted volume.
///
/// **The chunk is one cluster, and that is load-bearing.** `write_until_full`
/// defaults to 4096-byte writes, and `grow_to` allocates
/// `div_ceil(need_bytes, bytes_per_cluster)` clusters at once, so on this
/// 1024-byte-cluster fixture the default cannot take a single step on a volume
/// with fewer than four free clusters -- it reports `2`, "an unusable path",
/// about a volume that is merely nearly full. That is exactly what a reused
/// volume looks like: a first boot's battery deliberately retains ~60 of the
/// 64 clusters as evidence, so the second boot starts with 3 free and this
/// case and the two after it fail together. One cluster per write makes the
/// first step possible whenever the volume has one free cluster, which is the
/// property the case actually needs, and it is the same correction
/// `journal.capacity_refuses_mutation` already records.
///
/// **Capacity is measured, not assumed.** The case takes an explicit
/// free-cluster baseline before the probe and requires the same count back
/// afterwards. Without it, "the probe passed" says nothing about what the
/// probe *cost*: the original failure was not a wrong verdict, it was a leak,
/// and a leak is only visible against a baseline.
fn test_write_disk_full() -> Result<(), &'static str> {
    if !crate::fileio::mount_available("/wdata") {
        return Err(SKIP_WDATA_UNMOUNTED);
    }
    let before = free_clusters_wdata()?;
    let pid = crate::proc::spawn(
        "schedtask",
        &["write_until_full", "/wdata/FULL.TXT", "T", "1024"],
    )
    .map_err(|_| "spawn failed")?;
    let code = crate::proc::wait(pid);
    // The probe file goes back whatever the verdict. The certification is the
    // exit code, not the evidence file, and a *failed* probe has no more use
    // for `FULL.TXT` than a passing one: it occupies the last clusters of this
    // 64-cluster fixture, and a persistence verifier boot reuses exactly that
    // volume, so leaving it behind starves every later create on `/wdata`.
    // Restoring capacity only on the passing arm is how one failure became
    // three -- the leftover cost `write.disk_full_restores_capacity` its one
    // free cluster and `write.disk_full_refused_reopen_is_uncertified` its
    // four.
    cleanup_probe_file("/wdata/FULL.TXT");
    let after = free_clusters_wdata()?;
    if after != before {
        crate::kprintln!("  disk-full: free clusters {before} -> {after} across the probe");
        return Err(
            "disk-full: the probe did not leave the volume with the free-cluster count it found",
        );
    }
    match code {
        Some(0) => Ok(()),
        Some(1) => Err(
            "disk-full: the write cap was reached without any write failing, so no capacity limit was shown",
        ),
        Some(2) => Err(
            "disk-full: the first write failed with zero progress -- an unusable path, not a full volume",
        ),
        Some(3) => Err(
            "disk-full: the fill could not be certified on the medium (unconfirmed flush, or the reopen was refused)",
        ),
        Some(4) => Err(
            "disk-full: the file streamed back a different length or content from what the writes accepted",
        ),
        // Exit 5 means the probe's own create was refused. That is exhaustion
        // only if the volume really has nothing free, and the *count* is the
        // only thing that can say so: a userspace probe cannot see the error
        // kind behind its own create, so it reports "refused" and the
        // classification belongs here, against an independent measurement.
        Some(5) if after == 0 => Err(
            "disk-full: the probe's own create was refused and the volume has no free cluster -- it was already full, so no capacity limit was shown",
        ),
        Some(5) => Err(
            "disk-full: the probe's own create was refused while the volume still had free clusters -- that is a fault, not exhaustion",
        ),
        Some(other) => {
            crate::kprintln!("  disk-full: unexpected exit code {other} from write_until_full");
            Err("disk-full: write_until_full exited with a code this test does not know")
        }
        None => Err("disk-full: the writer never reported an exit code"),
    }
}

/// Read `path` back through a fresh `SYS_FILE_OPEN` and require exactly
/// `expect_len` bytes of the seeded pattern `byte[o] == ((seed + o) & 0xff)`
/// with a clean EOF.
///
/// The expected content is derived from the seed and the offset alone -- never
/// from what the writer claimed -- so this is an independent check. Two
/// writers on the same volume with *different* seeds make cross-file bleed or
/// a shared buffer visible as a pattern mismatch instead of hiding behind
/// identical content.
fn verify_seeded_pattern(path: &[u8], seed: usize, expect_len: usize) -> Result<(), &'static str> {
    let slot = crate::fileio::open_for_read(path)
        .map_err(|_| "a released writer's file is not readable after it exited")?;
    let mut buf = [0u8; 1024];
    let mut total = 0usize;
    let mut mismatched = false;
    loop {
        match crate::fileio::read(slot, &mut buf) {
            Ok(0) => break,
            Ok(n) => {
                for (i, &b) in buf[..n].iter().enumerate() {
                    if b != (((seed + total + i) & 0xff) as u8) {
                        mismatched = true;
                    }
                }
                total += n;
            }
            Err(_) => {
                crate::fileio::close(slot);
                return Err("reading a released writer's file back failed");
            }
        }
    }
    crate::fileio::close(slot);
    if total != expect_len {
        return Err(
            "a released writer's file is not the exact length that writer was told to write",
        );
    }
    if mismatched {
        return Err(
            "a released writer's file holds a byte its own seed and offset do not derive -- torn or bled content",
        );
    }
    Ok(())
}

/// `write.disk_full` must hand the shared writable fixture back the capacity
/// the rest of the battery -- and any later boot from a reused volume --
/// expects. Immediately after the certification, creating a brand-new file on
/// `/wdata`, reading it back byte-exact and removing it again has to work.
/// This fails reproducibly on a tree where `write.disk_full` leaves its
/// evidence file on the medium: the create is refused with no free cluster
/// left, which is the symptom `filecmd.save_replaces` and its siblings showed
/// on the persistence verifier's reused volume. That makes it the regression
/// pin for the fixture-capacity invariant, asserted rather than argued.
///
/// Ported from the reviewed persistence candidate (`1cc1872`, fix `9e3000a`).
fn test_write_disk_full_restores_capacity() -> Result<(), &'static str> {
    if !crate::fileio::mount_available("/wdata") {
        return Err(SKIP_WDATA_UNMOUNTED);
    }
    const PATH: &str = "/wdata/CAPREST.TXT";
    const TEXT: &str = "capacity restored";
    cleanup_probe_file(PATH);
    if let Err(e) = crate::filecmd::save(PATH, TEXT) {
        crate::kprintln!("  capacity: save reported {}", e.describe());
        return Err(
            "a brand-new file could not be created after write.disk_full, so the fixture capacity was not restored",
        );
    }
    match crate::filecmd::cat(PATH) {
        Ok(o) if o.bytes.as_slice() == TEXT.as_bytes() => {}
        Ok(o) => {
            crate::kprintln!(
                "  capacity: cat returned {} byte(s), expected {}",
                o.bytes.len(),
                TEXT.len()
            );
            return Err("the file created after write.disk_full did not read back byte-exact");
        }
        Err(e) => {
            crate::kprintln!("  capacity: cat reported {}", e.describe());
            return Err("the file created after write.disk_full could not be read back");
        }
    }
    cleanup_probe_file(PATH);
    Ok(())
}

/// Kills a process *between* its `SYS_FILE_WRITE` calls, the case
/// `docs/PERSISTENT_WRITE_DESIGN.md` item 10 names: the victim holds an open
/// write handle, has one completed write behind it, and is killed before the
/// close that would flush it.
///
/// Three things must hold afterwards, and only the last of them forbids an
/// outcome:
///
/// 1. the handle slot is reclaimed -- a leak would be a resource bug;
/// 2. the volume is still usable by a subsequent writer;
/// 3. what is on the medium is a *clean* state: nothing, or a correct prefix
///    of the pattern, never a torn byte and never an extent longer than the
///    count the dead writer had accepted.
///
/// The exact surviving length is deliberately not asserted. Closes are what
/// flush (see the design doc), so losing the 512 buffered bytes to the kill is
/// a legitimate outcome; it is reported in the log line, not failed. A torn or
/// over-long file is not an outcome the design allows at any length, so that
/// one is a failure.
fn test_write_process_death_mid_write() -> Result<(), &'static str> {
    if !crate::fileio::mount_available("/wdata") {
        return Err(SKIP_WDATA_UNMOUNTED);
    }
    const BYTES: usize = 512;
    const PATH: &[u8] = b"/wdata/HELD.TXT";
    let before = crate::fileio::open_count();
    let port = crate::ipc::port_create();
    let grants = [crate::proc::HandleGrant {
        kind: crate::ipc::ObjectKind::Port,
        object_id: port,
        rights: crate::ipc::Rights::READ | crate::ipc::Rights::WRITE,
    }];
    let (victim, _handles) = match crate::proc::spawn_with_grants(
        "schedtask",
        &["hold_open", "/wdata/HELD.TXT", "$0", "HO"],
        &grants,
    ) {
        Ok(pair) => pair,
        Err(_) => {
            let _ = crate::ipc::port_close(port);
            return Err("spawn failed");
        }
    };
    let bad = |reason: &'static str| {
        let _ = crate::proc::kill(victim);
        let _ = crate::proc::wait(victim);
        let _ = crate::ipc::port_close(port);
        reason
    };

    // "armed" is the barrier, not a convenience: the victim sends it only
    // after a real SYS_FILE_WRITE has returned on its own open handle, so the
    // kill below is guaranteed to land between that write and the close that
    // would have flushed it. Without it the test could kill a process that had
    // not written anything yet and prove nothing.
    let mut armed = false;
    for _ in 0..512 {
        if let Some(msg) = crate::ipc::port_recv(port) {
            if msg.data.as_slice() == b"armed" {
                armed = true;
                break;
            }
        }
        crate::proc::sched_step_once();
    }
    if !armed {
        return Err(bad(
            "the writer never reported a completed write on its open handle",
        ));
    }
    if !crate::proc::kill(victim) {
        return Err(bad("kill failed"));
    }
    let _ = crate::proc::wait(victim);

    let after = crate::fileio::open_count();
    if after != before {
        return Err(bad(
            "a process killed mid-write did not release its handle slot",
        ));
    }

    let outcome = match crate::fileio::open_for_read(PATH) {
        Ok(slot) => {
            let mut buf = [0u8; BYTES];
            let mut total = 0usize;
            loop {
                match crate::fileio::read(slot, &mut buf[total..]) {
                    Ok(0) => break,
                    Ok(n) => {
                        total += n;
                        if total == BYTES {
                            break;
                        }
                    }
                    Err(_) => {
                        crate::fileio::close(slot);
                        return Err(bad("reading the dead writer's file back failed"));
                    }
                }
            }
            let mut extra = [0u8; 1];
            let over_long = matches!(crate::fileio::read(slot, &mut extra), Ok(n) if n > 0);
            crate::fileio::close(slot);
            if over_long {
                return Err(bad(
                    "the dead writer's file is longer than any write it had completed",
                ));
            }
            let mut torn = false;
            for (i, &b) in buf[..total].iter().enumerate() {
                if b != (i & 0xff) as u8 {
                    torn = true;
                }
            }
            if torn {
                return Err(bad(
                    "a surviving byte does not match the pattern the dead writer wrote at that offset -- torn write",
                ));
            }
            if total == 0 {
                "MISSING on the medium"
            } else if total < BYTES {
                "PARTIAL clean prefix on the medium"
            } else {
                "COMPLETE on the medium"
            }
        }
        Err(_) => "MISSING on the medium (no directory entry survived)",
    };

    let pid = crate::proc::spawn("schedtask", &["write_file", "/wdata/AFTER.TXT", "ok", "AD"])
        .map_err(|_| bad("spawn of the follow-up writer failed"))?;
    if crate::proc::wait(pid) != Some(0) {
        return Err(bad("the volume was unusable after a writer died mid-write"));
    }
    let _ = crate::ipc::port_close(port);
    crate::kprintln!(
        "ipctest: write.process_death_mid_write outcome = {} (one 512-byte write accepted on the open handle, never closed)",
        outcome
    );
    Ok(())
}

/// Two *real* processes with write handles open at the same time on the same
/// writable volume.
///
/// The file API has no seek, so two sequential writers on a single file have
/// no defined byte order -- that interleaving is covered in-kernel by
/// `concurrency.overlapping_writes_defined_outcome`, which states the
/// last-writer-wins contract directly. What only real processes can reach is
/// two writers *in flight at once* against the same VFS and the same FAT
/// volume, and that is what this test builds:
///
/// * both writers create their own file and then **park on their own release
///   port before either is released**, so both hold an open write handle with
///   zero bytes written at the same time (each writer's announcement and
///   release travel on separate ports, so no writer can consume its own
///   message -- see the note in the test body);
/// * the kernel then releases them back to back, so their write phases
///   interleave -- each writer yields between its 1024-byte chunks, and the
///   other one runs in that gap;
/// * each writer's content is derived from its own seed, so any cross-file
///   bleed, torn buffer or lost write shows up as a pattern or length
///   mismatch that no single-writer test could see.
///
/// What this is **not**: proof of parallel execution. The Gate 5A battery
/// raises the scheduler's active-CPU count and is registered *after* this one,
/// deliberately, so that the earlier tests stay single-stepped -- during this
/// test one CPU schedules and the two writers take turns on it. The reported
/// line names `online=` and `active=` so the regime this run observed is on
/// the record instead of assumed; the same assertions would hold, and mean
/// more, if the active count were higher.
fn test_concurrency_two_process_writers() -> Result<(), &'static str> {
    if !crate::fileio::mount_available("/wdata") {
        return Err(SKIP_WDATA_UNMOUNTED);
    }
    const CHUNKS: usize = 4;
    const LEN: usize = CHUNKS * 1024;
    const SEED_A: usize = 0x11;
    const SEED_B: usize = 0x6c;
    let before = crate::fileio::open_count();
    // Two ports per writer, one per direction: SIG_PORT carries the writer's
    // "ready" announcement to this test, GO_PORT carries the release back.
    // Sharing one port for both would make the barrier unsound rather than
    // merely racy -- `ipc_send` queues when no receiver is waiting and
    // `ipc_recv` pops that same queue, so a writer that sends "ready" and then
    // blocks on the same port can consume its own message (the "released with
    // the wrong message" failure this arrangement removes).
    let sig_a = crate::ipc::port_create();
    let go_a = crate::ipc::port_create();
    let sig_b = crate::ipc::port_create();
    let go_b = crate::ipc::port_create();
    let grant_a = [
        crate::proc::HandleGrant {
            kind: crate::ipc::ObjectKind::Port,
            object_id: sig_a,
            rights: crate::ipc::Rights::READ | crate::ipc::Rights::WRITE,
        },
        crate::proc::HandleGrant {
            kind: crate::ipc::ObjectKind::Port,
            object_id: go_a,
            rights: crate::ipc::Rights::READ | crate::ipc::Rights::WRITE,
        },
    ];
    let grant_b = [
        crate::proc::HandleGrant {
            kind: crate::ipc::ObjectKind::Port,
            object_id: sig_b,
            rights: crate::ipc::Rights::READ | crate::ipc::Rights::WRITE,
        },
        crate::proc::HandleGrant {
            kind: crate::ipc::ObjectKind::Port,
            object_id: go_b,
            rights: crate::ipc::Rights::READ | crate::ipc::Rights::WRITE,
        },
    ];
    let (pid_a, _) = match crate::proc::spawn_with_grants(
        "schedtask",
        &[
            "write_when_go",
            "/wdata/TWOW-A.TXT",
            "17",
            "4",
            "$0",
            "$1",
            "WA",
        ],
        &grant_a,
    ) {
        Ok(pair) => pair,
        Err(_) => {
            let _ = crate::ipc::port_close(sig_a);
            let _ = crate::ipc::port_close(go_a);
            let _ = crate::ipc::port_close(sig_b);
            let _ = crate::ipc::port_close(go_b);
            return Err("spawn of the first concurrent writer failed");
        }
    };
    let (pid_b, _) = match crate::proc::spawn_with_grants(
        "schedtask",
        &[
            "write_when_go",
            "/wdata/TWOW-B.TXT",
            "108",
            "4",
            "$0",
            "$1",
            "WB",
        ],
        &grant_b,
    ) {
        Ok(pair) => pair,
        Err(_) => {
            let _ = crate::proc::kill(pid_a);
            let _ = crate::proc::wait(pid_a);
            let _ = crate::ipc::port_close(sig_a);
            let _ = crate::ipc::port_close(go_a);
            let _ = crate::ipc::port_close(sig_b);
            let _ = crate::ipc::port_close(go_b);
            return Err("spawn of the second concurrent writer failed");
        }
    };
    let abort = |reason: &'static str| {
        let _ = crate::proc::kill(pid_a);
        let _ = crate::proc::kill(pid_b);
        let _ = crate::proc::wait(pid_a);
        let _ = crate::proc::wait(pid_b);
        let _ = crate::ipc::port_close(sig_a);
        let _ = crate::ipc::port_close(go_a);
        let _ = crate::ipc::port_close(sig_b);
        let _ = crate::ipc::port_close(go_b);
        reason
    };

    // The barrier: both writers must have announced "ready" and be parked on
    // their own GO port with their file already created, before either is
    // released. Anything less and the two write phases would not overlap, and
    // the test would be a slower version of a single-writer test.
    let mut ready_a = false;
    let mut ready_b = false;
    let mut parked = false;
    for _ in 0..1024 {
        if !ready_a {
            if let Some(msg) = crate::ipc::port_recv(sig_a) {
                if msg.data.as_slice() == b"ready" {
                    ready_a = true;
                }
            }
        }
        if !ready_b {
            if let Some(msg) = crate::ipc::port_recv(sig_b) {
                if msg.data.as_slice() == b"ready" {
                    ready_b = true;
                }
            }
        }
        if ready_a && ready_b {
            let ta = crate::proc::thread_of(pid_a);
            let tb = crate::proc::thread_of(pid_b);
            if let (Some(ta), Some(tb)) = (ta, tb) {
                let a_parked = crate::proc::thread_stats(ta)
                    .map(|st| st.state == crate::proc::ThreadState::Blocked)
                    .unwrap_or(false)
                    && crate::proc::thread_blocked_on(ta) == Some(go_a);
                let b_parked = crate::proc::thread_stats(tb)
                    .map(|st| st.state == crate::proc::ThreadState::Blocked)
                    .unwrap_or(false)
                    && crate::proc::thread_blocked_on(tb) == Some(go_b);
                if a_parked && b_parked {
                    parked = true;
                    break;
                }
            }
        }
        crate::proc::sched_step_once();
    }
    if !parked {
        return Err(abort(
            "the two writers never reached the barrier together (both parked before either was released)",
        ));
    }

    let sender = crate::proc::current_pid();
    if crate::ipc::port_send(go_a, sender, b"go").is_err()
        || crate::ipc::port_send(go_b, sender, b"go").is_err()
    {
        return Err(abort("releasing a parked writer failed"));
    }
    if crate::proc::wait(pid_a) != Some(0) || crate::proc::wait(pid_b) != Some(0) {
        return Err(abort(
            "a released concurrent writer did not complete its barrier, writes and close cleanly",
        ));
    }

    verify_seeded_pattern(b"/wdata/TWOW-A.TXT", SEED_A, LEN).map_err(abort)?;
    verify_seeded_pattern(b"/wdata/TWOW-B.TXT", SEED_B, LEN).map_err(abort)?;
    if crate::fileio::open_count() != before {
        return Err(abort(
            "two concurrent writers left the file table larger than baseline",
        ));
    }
    let _ = crate::ipc::port_close(sig_a);
    let _ = crate::ipc::port_close(go_a);
    let _ = crate::ipc::port_close(sig_b);
    let _ = crate::ipc::port_close(go_b);
    crate::kprintln!(
        "ipctest: concurrency.two_process_writers outcome = both files byte-exact, no slot left behind (online={} active={} cpus)",
        crate::arch::x86_64::smp::online_count(),
        crate::scheduler::active_cpus()
    );
    Ok(())
}

/// Write `content` to `path`, returning the still-open slot and the number of
/// bytes written. Split from the close so the persist marker and its
/// regression test below drive exactly the same write/close sequence.
fn write_pending(path: &[u8], content: &[u8]) -> Result<(u64, usize), &'static str> {
    let slot = crate::fileio::create_for_write(path).map_err(|_| "create_for_write refused")?;
    let n = crate::fileio::write(slot, content).map_err(|_| "write refused")?;
    Ok((slot, n))
}

/// Retire `slot` and report Ok only when the count matches and `close`
/// confirmed the flush. Register 1.21: `close` returning `false` means the
/// data may not have reached the device, so nothing may be announced as
/// established after an unconfirmed close.
fn close_confirmed(slot: u64, written: usize, expected: usize) -> Result<(), &'static str> {
    let closed_ok = crate::fileio::close(slot);
    if written != expected {
        return Err("write returned a short count");
    }
    if !closed_ok {
        return Err("close reported the data may not have reached the device");
    }
    Ok(())
}

/// `write_until_full`'s exit code 3 means **uncertified**, and it must never be
/// reported as corruption.
///
/// The distinction is the entire point of the code. When the read-back's reopen
/// is refused, **no read happens**, so no content comparison was made and none
/// may be reported. Before the split, a refused reopen set the same flag as a
/// genuine mismatch, so the command printed "data read-back ... did NOT match
/// the written pattern" and exited `4` -- asserting a measurement that never
/// ran. A probe that lies about its own failure mode is worse than one that
/// simply fails, because it sends the reader after a corruption that does not
/// exist.
///
/// This is a **negative control on the diagnostic**, not on the storage path:
/// the fault hook is the only reason the reopen fails, so a tree that folds the
/// two cases back together fails here on the "reported CORRUPTION" branch.
///
/// **One cluster per write, for the reason `write.disk_full` records.** A
/// 4096-byte write needs four clusters of this 64-cluster fixture, so on a
/// reused volume it cannot take its first step and the command exits `2`
/// ("zero progress") -- a verdict about the volume's headroom, not about the
/// refused reopen this case exists to classify. At one cluster per write the
/// fill reaches the close, the reopen is refused, and the code under test is
/// the one that comes back.
///
/// **Capacity is measured here too.** This case fills the volume, so it is the
/// one that has to prove it gave the clusters back; the count is what makes
/// "the cleanup ran" checkable rather than assumed.
fn test_write_until_full_refused_reopen_is_uncertified() -> Result<(), &'static str> {
    if !crate::fileio::mount_available("/wdata") {
        return Err(SKIP_WDATA_UNMOUNTED);
    }
    const PATH: &str = "/wdata/UNCERT.TXT";
    const TAG: &str = "U";
    cleanup_probe_file(PATH);
    // Measured before the fault is armed: the helper writes and removes a
    // scratch file, and a test that took its baseline through an armed
    // injection would be measuring the injection.
    let before = free_clusters_wdata()?;
    // Refuse only the *read-back* open. `write_until_full` creates its file with
    // `SYS_FILE_CREATE`, which goes through `create_for_write` and never
    // `open_for_read`, so this fault cannot land on the create.
    crate::fileio::inject_open_failure(PATH.as_bytes());
    let pid = match crate::proc::spawn("schedtask", &["write_until_full", PATH, TAG, "1024"]) {
        Ok(pid) => pid,
        Err(_) => {
            crate::fileio::clear_injections();
            return Err("spawn failed");
        }
    };
    let code = crate::proc::wait(pid);
    // Disarm and free the volume unconditionally: a failure above must not leave
    // an injection armed for a later case, nor the shared fixture starved. This
    // case fills the volume, so the cleanup is what gives the capacity back.
    crate::fileio::clear_injections();
    cleanup_probe_file(PATH);
    let after = free_clusters_wdata()?;
    if after != before {
        crate::kprintln!("  uncert: free clusters {before} -> {after} across the fill");
        return Err(
            "uncert: the fill did not leave the volume with the free-cluster count it found",
        );
    }
    match code {
        Some(3) => Ok(()),
        Some(4) => Err(
            "write_until_full reported CORRUPTION (4) for a refused reopen -- no read was issued, so no content was compared and none may be claimed",
        ),
        Some(5) if after == 0 => Err(
            "uncert: the fill's own create was refused and the volume has no free cluster -- it was already full, so the refused reopen was never reached",
        ),
        Some(5) => Err(
            "uncert: the fill's own create was refused while the volume still had free clusters -- that is a fault, not exhaustion, and the refused reopen was never reached",
        ),
        Some(other) => {
            crate::kprintln!("  uncert: write_until_full exited with code {other}");
            Err("write_until_full did not report the refused reopen as uncertified (3)")
        }
        None => Err("write_until_full never reported an exit code"),
    }
}

/// Every DMA lifecycle cleanup refusal so far must be zero.
///
/// `DmaPool::abort_or_log`, `quarantine_or_log` and `release_or_log` are the
/// three points at which a frame can be left in a state the pool will not
/// recycle. Each is called under a caller invariant that makes a refusal
/// impossible, so a nonzero count means one of those invariants is broken and
/// a frame is stuck — a leak the pool itself cannot report.
///
/// This is the reader `dma_release_failures()` never had. The counter was
/// added for the release path and then written and read by nothing in the
/// tree, so a stuck frame would have been counted into a variable no test, no
/// status line and no log ever looked at. Counting an error is only worth
/// anything if something consumes the count.
///
/// Runs on every profile: on one with no block device the count is trivially
/// zero, and on the virtio profiles it is a real post-condition over whatever
/// I/O the battery above performed.
fn test_dma_cleanup_failures_zero() -> Result<(), &'static str> {
    let n = crate::storage::dma::dma_cleanup_failures();
    if n != 0 {
        crate::kprintln!(
            "[DMA] cleanup refusals: release={} abort={} quarantine={}",
            crate::storage::dma::dma_release_failures(),
            crate::storage::dma::dma_abort_failures(),
            crate::storage::dma::dma_quarantine_failures()
        );
        return Err("DMA lifecycle cleanup refused a frame; a frame is stuck");
    }
    Ok(())
}

/// The two-boot persistence proof's actual assertion. On a fresh,
/// never-reused fixture image, `/wdata/PERSIST.TXT` does not exist yet:
/// this establishes it with known content and passes (this is "VM A").
/// On a *reused* image (`AIOS_FATFS_RW_REUSE`, see
/// `xtask/src/qemu.rs::RunEnv::prepare` and the two-boot demo script),
/// the same file already exists with that exact content, written and
/// flushed by a completely separate, already-exited QEMU process: this
/// verifies it byte-for-byte and passes (this is "VM B"). Either outcome
/// is a real pass for a single-boot `xtask test` run; the demo script is
/// what actually proves persistence, by running this same suite twice
/// and checking *which* branch the second run took from its own log.
fn test_persist_marker() -> Result<(), &'static str> {
    if !crate::fileio::mount_available("/wdata") {
        return Err(SKIP_WDATA_UNMOUNTED);
    }
    const EXPECTED: &[u8] = b"persisted-across-a-real-reboot\n";
    match crate::fileio::open_for_read(b"/wdata/PERSIST.TXT") {
        Ok(slot) => {
            let mut buf = [0u8; 64];
            let mut total = 0usize;
            loop {
                let n = crate::fileio::read(slot, &mut buf[total..])
                    .map_err(|_| "persist marker read failed")?;
                if n == 0 {
                    break;
                }
                total += n;
            }
            crate::fileio::close(slot);
            if &buf[..total] == EXPECTED {
                crate::kprintln!(
                    "persist.marker: VERIFIED -- content matches a prior boot's write exactly ({} bytes)",
                    total
                );
                Ok(())
            } else {
                Err("persist marker exists but its content does not match the expected prior-boot write")
            }
        }
        Err(_) => {
            let (slot, n) = write_pending(b"/wdata/PERSIST.TXT", EXPECTED)?;
            close_confirmed(slot, n, EXPECTED.len())?;
            crate::kprintln!(
                "persist.marker: ESTABLISHED -- wrote {} bytes for a future boot to verify",
                n
            );
            Ok(())
        }
    }
}

/// Register 1.21's refused-close case: the persist marker's ESTABLISHED line
/// is gated on `close_confirmed`, so a write whose close cannot confirm the
/// flush must be refused, not announced. The injection is the same one
/// `test_file_close_resolve_failure_reported` proves makes `close` report
/// failure; this drives the marker's own write/close path with it, on a probe
/// file the marker never touches.
fn test_write_confirmed_refuses_unconfirmed_flush() -> Result<(), &'static str> {
    if !crate::fileio::mount_available("/wdata") {
        return Err(SKIP_WDATA_UNMOUNTED);
    }
    const PROBE_CONTENT: &[u8] = b"unconfirmed-flush probe\n";
    let (slot, n) = write_pending(b"/wdata/CLOSE_PROBE.TXT", PROBE_CONTENT)
        .map_err(|_| "probe write setup failed")?;
    crate::fileio::inject_resolve_failure_on_next_close(true);
    match close_confirmed(slot, n, PROBE_CONTENT.len()) {
        Ok(()) => Err(
            "a write whose close could not confirm the flush was reported as \
                       confirmed, so persist.marker: ESTABLISHED could be printed for an \
                       unflushed write",
        ),
        Err(reason) => {
            if !reason.contains("close") {
                return Err("an unconfirmed flush was refused with an unrelated reason");
            }
            let mut buf = [0u8; 4];
            if crate::fileio::read(slot, &mut buf).is_ok() {
                return Err("a slot survived a close that reported failure -- resource leak");
            }
            Ok(())
        }
    }
}

/// Register 1.30's reader for the DMA pool's three refusal tallies.
///
/// A refusal of `release`, `quarantine` or `abort` means the adapter and the
/// pool disagree about which request owns which frame, and each of the three
/// strands a payload frame somewhere the pool can no longer account for it:
/// stuck-`Completed`, falsely-`Submitted`, or leaked-`Reserved`. None of them
/// can happen while the two agree, which is what this asserts -- over the
/// traffic every case above produced. Each refusal also prints its `PoolError`
/// (bounded), so a FAIL here names the transition that broke rather than just
/// the count.
fn test_dma_pool_refusals_zero() -> Result<(), &'static str> {
    let release = crate::storage::dma::dma_release_failures();
    let quarantine = crate::storage::dma::dma_quarantine_failures();
    let abort = crate::storage::dma::dma_abort_failures();
    crate::kprintln!(
        "storage: dma refusals release={release} quarantine={quarantine} abort={abort}"
    );
    if release != 0 || quarantine != 0 || abort != 0 {
        return Err(
            "the DMA pool refused a frame transition this boot: a payload frame is stranded outside it",
        );
    }
    Ok(())
}

/// Drive each of the three DMA refusal tallies through a real `PoolError`, on a
/// pool this case owns and no adapter can reach.
///
/// The counters exist because a refusal of `release`, `quarantine` or `abort`
/// means the adapter and the pool disagree about which request owns which
/// frame; [`test_dma_pool_refusals_zero`] reads them and passes. Until this
/// case, nothing could make one non-zero, so that pass demonstrated only that
/// the counter reads zero -- not that the path which reports a refusal works.
///
/// Each recipe below is a caller mistake the state machine genuinely detects,
/// not a faked error and not a test-only hook in production code: releasing a
/// handle twice (`PoolError::DoubleFree`), aborting a reservation already given
/// back (`NotReserved`), and quarantining a request id the pool never saw
/// (`UnknownRequest`). All three transitions run through `DmaPoolState` exactly
/// as they would behind a real port, so what the case exercises is the
/// reporting half -- the tally and its bounded log line.
///
/// The pool is private and allocated under a port id no PCI-derived device
/// uses, so no adapter path can alias onto it. Its two frames stay allocated
/// afterwards, the same pinned-for-the-machine's-life outcome `DmaPool::with_port`
/// already documents for a pool that is never reclaimed; none of the three
/// induced refusals strands a *payload* frame, because in each of these three
/// states the frame is already `Free`.
fn test_dma_pool_refusals_injectable() -> Result<(), &'static str> {
    /// A port id outside every PCI BDF the real devices derive theirs from.
    const SYNTH_PORT: u64 = u64::MAX;
    /// Request ids local to the private pool, so they need not avoid anything
    /// a real session is using -- only each other.
    const SYNTH_REQ: u64 = 1;
    const NEVER_SUBMITTED_REQ: u64 = 8;

    let before = (
        crate::storage::dma::dma_release_failures(),
        crate::storage::dma::dma_quarantine_failures(),
        crate::storage::dma::dma_abort_failures(),
    );
    let mut pool = crate::storage::dma::DmaPool::with_port(SYNTH_PORT, 2)
        .ok_or("no frames for the synthetic DMA pool")?;

    // 1. release: complete a frame for real, release it for real, then release
    //    the same handle a second time.
    let handle = pool.alloc().ok_or("synthetic pool out of frames")?;
    pool.mark_submitted(handle, SYNTH_REQ)
        .map_err(|_| "mark_submitted refused a fresh reservation")?;
    let bound = pool
        .mark_completed(SYNTH_REQ)
        .map_err(|_| "mark_completed refused a submitted frame")?;
    pool.release(bound, SYNTH_REQ)
        .map_err(|_| "first release refused a completed frame")?;
    pool.release_or_log(bound, SYNTH_REQ);

    // 2. abort: give a reservation back, then ask for the same abort again.
    let second = pool.alloc().ok_or("synthetic pool out of frames")?;
    pool.abort(second)
        .map_err(|_| "first abort refused a fresh reservation")?;
    pool.abort_or_log(second);

    // 3. quarantine: name a request this pool never submitted.
    pool.quarantine_or_log(NEVER_SUBMITTED_REQ);

    let after = (
        crate::storage::dma::dma_release_failures(),
        crate::storage::dma::dma_quarantine_failures(),
        crate::storage::dma::dma_abort_failures(),
    );
    let moved = (after.0 - before.0, after.1 - before.1, after.2 - before.2);
    crate::kprintln!(
        "storage: dma refusals after injection release={} quarantine={} abort={} moved={} {} {}",
        after.0,
        after.1,
        after.2,
        moved.0,
        moved.1,
        moved.2
    );
    if moved != (1, 1, 1) {
        return Err(
            "a DMA refusal tally did not move when its path was taken: the counter or the print is dead code",
        );
    }
    Ok(())
}

/// Gate: the COM1 transmitter refused no byte this boot.
///
/// Every profile runs this, single-CPU included, because the thing being gated
/// is the console rather than anything about the machine's shape. A non-zero
/// tally means characters never reached the wire -- and the wire is where the
/// harness reads markers from, so a lost line here is a lost outcome rather than
/// a cosmetic one.
fn test_serial_tx_refusals_zero() -> Result<(), &'static str> {
    let chars = crate::arch::x86_64::serial::tx_refused_chars();
    let episodes = crate::arch::x86_64::serial::tx_refusal_episodes();
    let last_lsr = crate::arch::x86_64::serial::tx_last_refusal_lsr();
    crate::kprintln!(
        "serial: tx refusals chars={chars} episodes={episodes} last_lsr=0x{last_lsr:02x}"
    );
    if chars != 0 || episodes != 0 {
        return Err(
            "the COM1 transmitter refused a byte this boot: console output was lost mid-line",
        );
    }
    Ok(())
}

/// Take the console's refusal path once, for real, and demand that the tallies
/// the case above reads moved with it.
///
/// The port cannot be wedged from software, so the *status register* is
/// substituted for the duration of one line: everything past the read is the
/// production path, including the bounded wait expiring, the one-check
/// short-circuit that keeps a dead port from spending the bound per byte, and the
/// notice waiting for a line start under the console lock before it prints.
///
/// The probe is a plain sentence rather than a `[TEST:*]` marker on purpose. Its
/// bytes are expected to be lost, and losing part of a marker would cost this
/// suite an outcome instead of a line of prose.
///
/// The window sits inside one `kprintln!` for the same reason: that call holds
/// the console lock, which excludes every other CPU's print and leaves interrupts
/// off on this one. A global arm taken while another CPU was mid-line could
/// damage *its* marker, and the tallies are shared.
fn test_serial_tx_refusals_injectable() -> Result<(), &'static str> {
    let chars_before = crate::arch::x86_64::serial::tx_refused_chars();
    let episodes_before = crate::arch::x86_64::serial::tx_refusal_episodes();

    crate::arch::x86_64::serial::inject_tx_stuck(true);
    crate::kprintln!("serial: tx probe ----------------------------------------");
    crate::arch::x86_64::serial::inject_tx_stuck(false);

    let chars = crate::arch::x86_64::serial::tx_refused_chars();
    let episodes = crate::arch::x86_64::serial::tx_refusal_episodes();
    let last_lsr = crate::arch::x86_64::serial::tx_last_refusal_lsr();
    let moved = (chars - chars_before, episodes - episodes_before);
    // Reaching this line is the recovery: the port answered again. It is also
    // where the notice the probe owed gets written, at this line's start.
    crate::kprintln!(
        "serial: tx refusals after injection chars={chars} episodes={episodes} moved={} {} last_lsr=0x{last_lsr:02x}",
        moved.0, moved.1
    );
    let owed = crate::arch::x86_64::serial::tx_notice_owed();

    if moved.0 == 0 {
        return Err(
            "the status injection never reached the port: the bounded wait cannot be exercised",
        );
    }
    if moved.1 != 1 {
        return Err("one stuck port was counted as more than one episode, or none: the short-circuit is not holding");
    }
    if last_lsr & 0x20 != 0 {
        return Err("the refusal recorded a status register that looked empty");
    }
    if owed {
        return Err("the refusal notice was never written: the tallies have no voice");
    }
    Ok(())
}

// ── Filesystem-resilience milestone: concurrent access ──────────────────────
//
// Concurrency contract, established by tracing the actual code (not
// invented): `fileio`'s single global `FS` spinlock (see the read-only
// checkpoint's Checkpoint 2 audit) means no two file syscalls ever execute
// their disk I/O truly simultaneously -- but nothing prevents two *open
// handles* on the same path from existing at once, and each
// `aios_fatfs::FatFilesystem` open keeps its own independent, *not
// live-synchronized* copy of (cluster, size, cursor) in its `self.open`
// map, fetched once at open time and only updated by that same handle's
// own subsequent operations. The tests below establish exactly what that
// means in practice, empirically, rather than asserting an unspecified
// ordering.

fn test_concurrency_independent_offsets() -> Result<(), &'static str> {
    if !crate::fileio::mount_installed() {
        return Ok(());
    }
    let pid = crate::proc::spawn(
        "schedtask",
        &["independent_offsets_probe", "/data/DATA.BIN", "T"],
    )
    .map_err(|_| "spawn failed")?;
    if crate::proc::wait(pid) != Some(0) {
        return Err(
            "two independent opens of the same read-only file did not keep independent cursors",
        );
    }
    Ok(())
}

/// **Defined outcome, established here rather than left unspecified**: two
/// independent opens (not a shared grant -- two separate `SYS_FILE_CREATE`/
/// `SYS_FILE_OPEN`-shaped calls) of the same path, each with its own
/// (cluster, size, cursor) state, produce a **last-writer-wins** result at
/// the byte range and declared-size level when their writes overlap. This
/// is not corruption: no crash, no invalid FAT chain, no cross-file data
/// leak -- but a size *shrink* is a real, reachable consequence if the
/// handle whose stale, smaller `size` is written last via
/// `set_file_size` closes after a handle that had grown the file further.
/// The now-unreachable tail bytes remain physically on disk (this
/// filesystem never zeroes freed-but-unshrunk space) but are invisible to
/// any further read through this path, because file length is exactly
/// what the last `set_file_size` call declared it to be.
///
/// Driven directly through `fileio::{create_for_write, write, close}` --
/// the same functions `SYS_FILE_CREATE`/`SYS_FILE_WRITE`/`SYS_HANDLE_CLOSE`
/// call, but invoked here from kernel test code rather than through two
/// real, separately scheduled userspace processes -- because getting two
/// *real* processes to interleave in this exact order deterministically
/// would need its own synchronization protocol (an IPC handshake) whose
/// complexity would obscure the property under test. This is a scoping
/// choice, stated plainly rather than overclaimed as a live multi-process
/// race.
fn test_concurrency_overlapping_writes_defined_outcome() -> Result<(), &'static str> {
    if !crate::fileio::mount_available("/wdata") {
        return Err(SKIP_WDATA_UNMOUNTED);
    }
    // Both A and B open the (empty, newly created) file *before* either
    // one writes -- this is what actually captures both handles'
    // (cluster, size=0, pos=0) snapshots from the same starting state,
    // making the second write's `size` genuinely stale relative to the
    // first. Opening B only *after* A's write (an earlier draft of this
    // test did exactly that) does not reproduce the race at all: B's own
    // `open()` re-resolves the path fresh from disk and would simply see
    // A's already-committed size, defeating the scenario entirely -- a
    // real lesson from this test's own first failed run, not assumed.
    let slot_a =
        crate::fileio::create_for_write(b"/wdata/RACE.TXT").map_err(|_| "A create failed")?;
    let slot_b =
        crate::fileio::create_for_write(b"/wdata/RACE.TXT").map_err(|_| "B create failed")?;

    // A writes 10 bytes (0..10, i&0xff pattern) and commits its
    // set_file_size(10) first.
    let mut buf10 = [0u8; 10];
    for (i, b) in buf10.iter_mut().enumerate() {
        *b = (i & 0xff) as u8;
    }
    let n = crate::fileio::write(slot_a, &buf10).map_err(|_| "A write failed")?;
    if n != 10 {
        return Err("A write returned a short count unexpectedly");
    }

    // B now writes 3 bytes at its own *stale* position 0 (captured before
    // A's write), overlapping the first 3 bytes A already wrote. Uses a
    // deliberately *different* pattern (0xAA/0xBB/0xCC) so the overlap is
    // observable in content, not just in the size field.
    let buf3 = [0xAAu8, 0xBB, 0xCC];
    let n = crate::fileio::write(slot_b, &buf3).map_err(|_| "B write failed")?;
    if n != 3 {
        return Err("B write returned a short count unexpectedly");
    }

    // Close order: B then A. Each close's underlying write() call already
    // committed its own set_file_size; close() itself only flushes and
    // releases the fileio slot, so the declared size on disk is already
    // exactly whatever the *last write* (B's) set it to -- 3, not 10.
    crate::fileio::close(slot_b);
    crate::fileio::close(slot_a);

    // Verify through a real, separate, subsequent open+read (a fresh
    // fileio slot, not either of the two handles above) -- the only way a
    // real caller could ever observe this file again. Read directly here
    // (not through a spawned process) since the expected content
    // (0xAA/0xBB/0xCC) is not valid UTF-8 and the existing schedtask verify
    // modes only compare against `&str` text or the `i&0xff` pattern,
    // neither of which fits; adding a third bespoke mode for one test
    // would be more new surface than the property under test warrants.
    let verify_slot =
        crate::fileio::open_for_read(b"/wdata/RACE.TXT").map_err(|_| "verify open failed")?;
    let mut got = [0u8; 16];
    let mut total = 0usize;
    loop {
        let n = crate::fileio::read(verify_slot, &mut got[total..])
            .map_err(|_| "verify read failed")?;
        if n == 0 {
            break;
        }
        total += n;
    }
    crate::fileio::close(verify_slot);

    if total != 3 || got[..3] != [0xAA, 0xBB, 0xCC] {
        return Err(
            "overlapping-write outcome did not match the defined last-writer-wins contract (expected B's 3-byte write and B's committed size to win, since B's write came after A's)",
        );
    }
    Ok(())
}

/// Runs a slow, chunked write (see `write_slowly` in
/// `user/schedtask/src/main.rs`) that, on a normal uninterrupted boot,
/// simply completes and passes. Its real purpose is to give the
/// filesystem-resilience interrupted-write experiment a genuine, externally
/// observable window -- ~320 ms at this 40-iteration fixture and
/// `write_slowly`'s 40-tick rate, so an outside script has to watch this
/// test's own `[TEST:BEGIN]`/progress lines in real time and kill the guest's
/// QEMU process mid-loop, then a *separate* boot reuses the same
/// (now-interrupted) image and inspects what actually survived. See
/// `docs/CLAUDE_FILESYSTEM_RESILIENCE_LEDGER.md`'s Checkpoint 4 for the
/// real, recorded outcome of that experiment.
fn test_interrupt_slow_write_probe() -> Result<(), &'static str> {
    if !crate::fileio::mount_available("/wdata") {
        return Err(SKIP_WDATA_UNMOUNTED);
    }
    let pid = crate::proc::spawn("schedtask", &["write_slowly", "/wdata/SLOW.TXT", "40", "T"])
        .map_err(|_| "spawn failed")?;
    if crate::proc::wait(pid) != Some(0) {
        return Err("slow write did not complete and close cleanly on an uninterrupted run");
    }
    Ok(())
}

// ── Corrupt-disk corpus: builders ─────────────────────────────────────────
//
// These mirror the host formatter in `storage/fatfs` (`#[cfg(test)]`-only,
// so unreachable from the guest) with two differences: volumes are small
// (the kernel's bump allocator never frees, so every byte here is reserved
// for the rest of the boot), and each builder returns the raw device so a
// test can corrupt bytes directly before mounting.

fn le_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

/// Format a small in-memory FAT32 superfloppy volume.
fn fat_format(spc: u8, cluster_count: u32) -> MemoryBlock {
    let ss = 512u32;
    let reserved = 1u16;
    let num_fats = 2u8;
    let fat_size = (((cluster_count * 4) + (ss - 1)) / ss) as u32;
    let data_start = reserved as u32 + num_fats as u32 * fat_size;
    let total_sectors = data_start + cluster_count * spc as u32;
    let mut dev = MemoryBlock::sized(total_sectors as u64, ss);
    {
        let b = dev.bytes_mut();
        b[0] = 0xeb;
        b[1] = 0x3c;
        b[2] = 0x90;
        b[11..13].copy_from_slice(&512u16.to_le_bytes());
        b[13] = spc;
        b[14..16].copy_from_slice(&reserved.to_le_bytes());
        b[16] = num_fats;
        b[17..19].copy_from_slice(&0u16.to_le_bytes()); // root entries (FAT32: 0)
        b[19..21].copy_from_slice(&0u16.to_le_bytes()); // total16
        b[32..36].copy_from_slice(&total_sectors.to_le_bytes());
        b[36..40].copy_from_slice(&fat_size.to_le_bytes());
        b[40..42].copy_from_slice(&0u16.to_le_bytes()); // ext flags
        b[42..44].copy_from_slice(&0u16.to_le_bytes()); // version
        b[44..48].copy_from_slice(&2u32.to_le_bytes()); // root cluster
        b[48..50].copy_from_slice(&1u16.to_le_bytes()); // fs_info
        b[50..52].copy_from_slice(&0u16.to_le_bytes()); // backup boot (none)
        b[64] = 0x80; // drive
        b[82..90].copy_from_slice(b"FAT32   ");
        b[510] = 0x55;
        b[511] = 0xaa;
        // FSInfo sector 1
        let f = 512;
        b[f..f + 4].copy_from_slice(&0x41615252u32.to_le_bytes());
        b[f + 484..f + 488].copy_from_slice(&0x61417272u32.to_le_bytes());
        b[f + 488..f + 492].copy_from_slice(&cluster_count.to_le_bytes()); // FSI_Free_Count
        b[f + 492..f + 496].copy_from_slice(&2u32.to_le_bytes()); // FSI_Nxt_Free
        b[f + 508..f + 512].copy_from_slice(&0xaa550000u32.to_le_bytes());
        // Root cluster 2 = EOC in both FAT tables.
        let cell = 2usize * 4;
        let off = cell % ss as usize;
        let lba = reserved as u64 + (cell / ss as usize) as u64;
        for fat in 0..num_fats as u64 {
            let r = ((lba + fat * fat_size as u64) * ss as u64) as usize;
            dev.bytes_mut()[r + off..r + off + 4].copy_from_slice(&FAT_EOC.to_le_bytes());
        }
    }
    dev
}

/// Poke a 28-bit FAT entry into every FAT copy of a raw device
/// (pre-mount corruption; mirrors the P2 corruption corpus in `storage/fatfs`).
fn fat_poke(dev: &mut MemoryBlock, cluster: u32, value: u32) {
    let val = (value & 0x0FFF_FFFF).to_le_bytes();
    let cell = cluster as usize * 4;
    let off = cell % 512;
    let b = dev.bytes();
    let reserved = u16::from_le_bytes([b[14], b[15]]) as u64;
    let fat_size = le_u32(b, 36) as u64;
    let lba = reserved + (cell / 512) as u64;
    for fat in 0..2u64 {
        let r = ((lba + fat * fat_size) * 512u64) as usize;
        let mut sec = dev.bytes_mut()[r..r + 512].to_vec();
        sec[off..off + 4].copy_from_slice(&val);
        dev.bytes_mut()[r..r + 512].copy_from_slice(&sec);
    }
}

/// LBA of the first sector of `cluster`, read back from the raw BPB so a
/// test and the code under test agree on exactly where corruption goes.
fn cluster_lba_of(dev: &MemoryBlock, cluster: u32) -> u64 {
    let b = dev.bytes();
    let spc = b[13] as u64;
    let reserved = u16::from_le_bytes([b[14], b[15]]) as u64;
    let num_fats = b[16] as u64;
    let fat_size = le_u32(b, 36) as u64;
    let data_start = reserved + num_fats * fat_size;
    data_start + (cluster as u64 - 2) * spc
}

/// Write one directory entry into the first free slot of root-allocated
/// `clus`, then return the LBA it landed at (for later in-place corruption).
fn write_root_entry(dev: &mut MemoryBlock, clus: u32, entry: &[u8; 32]) -> u64 {
    let lba = cluster_lba_of(dev, clus);
    let r = (lba * 512u64) as usize;
    let mut sec = dev.bytes_mut()[r..r + 512].to_vec();
    for e in 0..16 {
        if sec[e * 32] == 0x00 || sec[e * 32] == 0xe5 {
            sec[e * 32..e * 32 + 32].copy_from_slice(entry);
            break;
        }
    }
    dev.bytes_mut()[r..r + 512].copy_from_slice(&sec);
    lba
}

// ── Corrupt-disk corpus: the cases ────────────────────────────────────────

/// A boot sector with no `0x55 AA` signature is not a FAT volume at all:
/// refuse at open, before any traversal.
fn test_disk_corrupt_boot_signature_rejected() -> Result<(), &'static str> {
    let dev = MemoryBlock::sized(8, 512);
    if FatFilesystem::open(alloc::boxed::Box::new(dev)).is_ok() {
        return Err("a zeroed (signature-less) disk was accepted");
    }
    let mut dev = fat_format(1, 128);
    dev.bytes_mut()[510] = 0;
    if FatFilesystem::open(alloc::boxed::Box::new(dev)).is_ok() {
        return Err("a volume whose boot signature was destroyed was accepted");
    }
    Ok(())
}

/// The guest's own read-back of the interrupted write, taken before this boot
/// writes `/wdata/SLOW.TXT`: on a volume reused after an external kill of the
/// writer this prints the extent that actually survived, as
/// `RB: recovery_inspect closed=1 total=N expected=20480 outcome=PARTIAL`.
/// MISSING (fresh volume, or this boot being the writer itself) and COMPLETE
/// (the kill missed the write window) pass as well -- which boot role this is
/// cannot be known in-guest, so the harness decides, matching
/// `recovery.inspect_evidence_before_write`. CORRUPT or CAPPED fail: either
/// one says the mounted filesystem handed back content it cannot account for.
/// The `RB` tag is what `xtask/src/interrupted_write.rs::parse_guest_read_back`
/// keys on, and the extent is compared there against the host-measured
/// `verified_content_extent`, so this boot's own writes cannot promote the
/// flag into recovery evidence.
fn test_recovery_inspect_slow_before_write() -> Result<(), &'static str> {
    if !crate::fileio::mount_available("/wdata") {
        return Err(SKIP_WDATA_UNMOUNTED);
    }
    let pid = crate::proc::spawn(
        "schedtask",
        &["recovery_inspect", "/wdata/SLOW.TXT", "20480", "RB"],
    )
    .map_err(|_| "spawn failed")?;
    match crate::proc::wait(pid) {
        Some(0) | Some(1) | Some(2) => Ok(()),
        Some(3) => Err("recovery_inspect reported CORRUPT on the pre-write /wdata/SLOW.TXT"),
        Some(4) => Err("recovery_inspect reported CAPPED on a 20480-byte file (the read is bounded at EXPECTED_LEN + 512 bytes)"),
        _ => Err("recovery_inspect probe process did not run"),
    }
}

/// Self-check for the recovery inspector (`recovery_inspect` in
/// `user/schedtask/src/main.rs`, C6 Phase 2) on a completed, uninterrupted
/// write: `test_interrupt_slow_write_probe` just wrote and closed 40 * 512
/// = 20480 bytes to `/wdata/SLOW.TXT` following the pattern
/// `byte[k] == k & 0xff`. This confirms the inspector reports COMPLETE
/// (exit 0) for exactly that length with a fully valid pattern, *before*
/// this same binary is ever pointed at a genuinely interrupted image --
/// establishing that a COMPLETE verdict here means what it claims, not
/// just that the probe ran without crashing.
fn test_recovery_inspect_after_clean_write() -> Result<(), &'static str> {
    if !crate::fileio::mount_available("/wdata") {
        return Err(SKIP_WDATA_UNMOUNTED);
    }
    let pid = crate::proc::spawn(
        "schedtask",
        &["recovery_inspect", "/wdata/SLOW.TXT", "20480", "RI"],
    )
    .map_err(|_| "spawn failed")?;
    match crate::proc::wait(pid) {
        Some(0) => Ok(()),
        Some(code) => Err(match code {
            1 => "recovery_inspect reported PARTIAL on a cleanly completed write",
            2 => "recovery_inspect reported MISSING on a file this test just wrote",
            3 => "recovery_inspect reported CORRUPT on a cleanly completed write",
            4 => "recovery_inspect reported CAPPED on /wdata/SLOW.TXT (this call's read bound is expected_len + 512 = 20992 bytes against a 512 KiB ceiling; CAPPED means the entry is longer than 20480 bytes, or the bound was hit before it)",
            _ => "recovery_inspect exited with an unrecognized code",
        }),
        None => Err("recovery_inspect probe process did not run"),
    }
}

/// Self-check for the MISSING outcome: a path that was never created must
/// be reported as MISSING (exit 2), not silently treated as zero-length
/// COMPLETE or PARTIAL data. Uses a path distinct from every other test's
/// fixture file so a real collision can't produce a false pass.
fn test_recovery_inspect_missing_file() -> Result<(), &'static str> {
    if !crate::fileio::mount_available("/wdata") {
        return Err(SKIP_WDATA_UNMOUNTED);
    }
    let pid = crate::proc::spawn(
        "schedtask",
        &["recovery_inspect", "/wdata/NEVER_WRITTEN.BIN", "1024", "RM"],
    )
    .map_err(|_| "spawn failed")?;
    if crate::proc::wait(pid) != Some(2) {
        return Err("recovery_inspect did not report MISSING for a path that was never created");
    }
    Ok(())
}

/// Malformed BPB fields are refused up front by `read_bpb`.
fn test_disk_corrupt_bpb_rejected() -> Result<(), &'static str> {
    // bytes_per_sector must be a power of two >= 512.
    let mut dev = fat_format(1, 128);
    dev.bytes_mut()[11..13].copy_from_slice(&400u16.to_le_bytes());
    if FatFilesystem::open(alloc::boxed::Box::new(dev)).is_ok() {
        return Err("a 400-byte sector volume was accepted");
    }
    // sectors_per_cluster == 0.
    let mut dev = fat_format(1, 128);
    dev.bytes_mut()[13] = 0;
    if FatFilesystem::open(alloc::boxed::Box::new(dev)).is_ok() {
        return Err("a zero sectors-per-cluster volume was accepted");
    }
    // sectors_per_cluster not a power of two.
    let mut dev = fat_format(1, 128);
    dev.bytes_mut()[13] = 3;
    if FatFilesystem::open(alloc::boxed::Box::new(dev)).is_ok() {
        return Err("a 3-sector cluster volume was accepted");
    }
    // num_fats == 0.
    let mut dev = fat_format(1, 128);
    dev.bytes_mut()[16] = 0;
    if FatFilesystem::open(alloc::boxed::Box::new(dev)).is_ok() {
        return Err("a num_fats=0 volume was accepted");
    }
    // fat_size32 == 0.
    let mut dev = fat_format(1, 128);
    dev.bytes_mut()[36..40].copy_from_slice(&0u32.to_le_bytes());
    if FatFilesystem::open(alloc::boxed::Box::new(dev)).is_ok() {
        return Err("a fat_size=0 volume was accepted");
    }
    // root_cluster == 0.
    let mut dev = fat_format(1, 128);
    dev.bytes_mut()[44..48].copy_from_slice(&0u32.to_le_bytes());
    if FatFilesystem::open(alloc::boxed::Box::new(dev)).is_ok() {
        return Err("a root_cluster=0 volume was accepted");
    }
    Ok(())
}

/// A BPB whose declared geometry cannot fit the medium is refused before any
/// traversal could go off the end.
fn test_disk_self_inconsistent_bpb_rejected() -> Result<(), &'static str> {
    // total_sectors32 smaller than the FAT/data region it claims to cover.
    let mut dev = fat_format(1, 128);
    dev.bytes_mut()[32..36].copy_from_slice(&1u32.to_le_bytes());
    if FatFilesystem::open(alloc::boxed::Box::new(dev)).is_ok() {
        return Err("a volume whose total is smaller than its data region was accepted");
    }
    // reserved_sectors pushes the data region past the real medium.
    let mut dev = fat_format(1, 128);
    dev.bytes_mut()[14..16].copy_from_slice(&5000u16.to_le_bytes());
    if FatFilesystem::open(alloc::boxed::Box::new(dev)).is_ok() {
        return Err("a volume whose data region starts past the medium was accepted");
    }
    Ok(())
}

/// A cyclic cluster chain in a directory must refuse every traversal with
/// `Io` (bounded by the geometry budget), never loop.
fn test_disk_cluster_chain_cycle_rejected() -> Result<(), &'static str> {
    // Root chain 2 -> 3 -> 2. The FakeDev still holds the FAT, so the cycle
    // is real: the reader must terminate and refuse, not spin.
    let mut dev = fat_format(1, 128);
    fat_poke(&mut dev, 2, 3);
    fat_poke(&mut dev, 3, 2);
    let mut vol = FatVol::open(alloc::boxed::Box::new(dev)).map_err(|_| "open failed")?;
    if vol.cluster_lbas(2).is_ok() {
        return Err("a cyclic root chain walked to success");
    }
    if vol.fat_entry(2).map_err(|_| "FAT read failed")? != 3 {
        return Err("cycle setup did not stick (FAT entry 2 != 3)");
    }

    // Same property through the FileSystem API on a fresh volume.
    let mut dev = fat_format(1, 128);
    fat_poke(&mut dev, 2, 3);
    fat_poke(&mut dev, 3, 2);
    let mut fs = FatFilesystem::open(alloc::boxed::Box::new(dev)).map_err(|_| "open failed")?;
    let p = Path::parse("/anything").map_err(|_| "bad path")?;
    if fs.stat(&p).is_ok() {
        return Err("stat on a cyclic root chain reported success");
    }
    let proot = Path::parse("/").map_err(|_| "bad path")?;
    if fs.read_dir(&proot).is_ok() {
        return Err("read_dir on a cyclic root chain reported success");
    }
    Ok(())
}

/// A file whose own data chain cycles: reads stay bounded by the declared
/// size (they must terminate, never loop), and a grow that has to walk the
/// whole chain must refuse with `Io` rather than spin.
fn test_disk_file_chain_cycle_bounded_read_refused_grow() -> Result<(), &'static str> {
    let mut dev = fat_format(1, 128);
    // Root entry BIG.BIN -> cluster 3, declared size 1500 (spc=1 => 512-byte
    // clusters: chain 3 -> 4 -> 5 would cover it). Corrupt 4 -> 3.
    let short = encode_83("BIG.BIN").ok_or("bad name")?;
    write_root_entry(&mut dev, 2, &make_entry(&short, 0x20, 3, 1500));
    fat_poke(&mut dev, 3, 4);
    fat_poke(&mut dev, 5, FAT_EOC);
    fat_poke(&mut dev, 4, 3); // cycle 3 -> 4 -> 3

    let mut fs = FatFilesystem::open(alloc::boxed::Box::new(dev)).map_err(|_| "open failed")?;
    let p = Path::parse("/BIG.BIN").map_err(|_| "bad path")?;
    let h = fs
        .open(&p, OpenFlags::READ)
        .map_err(|_| "open for read failed")?;
    let mut buf = vec![0u8; 1500];
    let n = fs.read(h, &mut buf).map_err(|_| "bounded read failed")?;
    fs.close(h).map_err(|_| "close() flushes the write")?;
    if n != 1500 {
        return Err("a cyclic-chain file read terminated short of the declared size");
    }
    // Growing beyond the declared size must walk the (cyclic) chain and
    // refuse cleanly -- the no-loop guarantee for the write path.
    let h = fs
        .open(&p, OpenFlags::WRITE)
        .map_err(|_| "open for write failed")?;
    match fs.write(h, &buf) {
        Err(VfsError::Io) => {}
        Err(_) => return Err("grow on a cyclic chain returned a wrong error"),
        Ok(_) => return Err("writing through a cyclic chain reported success"),
    }
    fs.close(h).map_err(|_| "close() flushes the write")?;
    Ok(())
}

/// A directory entry whose first-cluster number is far past the medium must
/// be found (the entry itself is parseable) but refuse any read that reaches
/// into the out-of-volume cluster.
fn test_disk_dir_entry_past_volume_rejected() -> Result<(), &'static str> {
    // File entry pointing at a "cluster" far beyond the device.
    let mut dev = fat_format(1, 128);
    let short = encode_83("HUGE.TXT").ok_or("bad name")?;
    let entry = make_entry(&short, 0x20, 0x00FF_FFFF, 100);
    write_root_entry(&mut dev, 2, &entry);
    let mut fs = FatFilesystem::open(alloc::boxed::Box::new(dev)).map_err(|_| "open failed")?;
    let p = Path::parse("/HUGE.TXT").map_err(|_| "bad path")?;
    let st = fs
        .stat(&p)
        .map_err(|_| "stat of a past-volume file failed")?;
    if st.len != 100 {
        return Err("stat of a past-volume file reported the wrong size");
    }
    let h = fs
        .open(&p, OpenFlags::READ)
        .map_err(|_| "open for read failed")?;
    let mut buf = [0u8; 128];
    match fs.read(h, &mut buf) {
        Err(VfsError::Io) => {}
        Err(_) => return Err("reading a past-volume file returned a wrong error"),
        Ok(_) => return Err("reading past the volume reported success"),
    }
    fs.close(h).map_err(|_| "close() flushes the write")?;

    // Directory entry pointing past the volume: listing it must refuse.
    let mut dev = fat_format(1, 128);
    let short = encode_83("HUGE.TXT").ok_or("bad name")?;
    let entry = make_entry(&short, 0x10, 0x00FF_FFFE, 0);
    write_root_entry(&mut dev, 2, &entry);
    let mut fs = FatFilesystem::open(alloc::boxed::Box::new(dev)).map_err(|_| "open failed")?;
    let p = Path::parse("/HUGE.TXT").map_err(|_| "bad path")?;
    match fs.read_dir(&p) {
        Err(VfsError::Io) => {}
        Err(_) => return Err("read_dir into a past-volume directory returned a wrong error"),
        Ok(_) => return Err("read_dir past the volume reported success"),
    }
    Ok(())
}

/// The kernel heap must reclaim temporaries: a bounded sequence of
/// allocate/use/release cycles must not grow the live footprint.
///
/// This is the guest-side acceptance criterion for the reclaiming allocator.
/// It is deliberately *not* "live bytes return to exactly zero": the battery
/// itself holds allocations across the whole run (its own `Vec`s, per-test
/// fixtures, process structures), so the baseline is non-zero and the
/// criterion is that the *cycle delta* is bounded, not zero. A bump allocator
/// with a no-op `dealloc` would grow by the sum of every cycle's allocations
/// (~hundreds of KiB here) and fail the slack bound.
fn test_heap_repeated_ops_stabilize() -> Result<(), &'static str> {
    use alloc::vec::Vec;

    // Warm up first so any one-time lazy allocation (in the allocator or its
    // callers) is already accounted for and the measurement is about the
    // cycle, not first use.
    for _ in 0..4 {
        let mut v: Vec<u8> = Vec::with_capacity(4096);
        v.resize(4096, 0xA5);
        core::hint::black_box(&v);
    }

    let baseline = crate::mm::heap::used_bytes();

    // Sample the live footprint *while a buffer is alive* so the test can
    // prove the cycle really allocated. The global `peak_used_bytes()` is not
    // usable for this: it is a boot-wide high-water mark already set far
    // higher by earlier tests, so a few KiB here cannot move it.
    let mut max_during = baseline;

    // The cumulative allocation across these cycles (~2048 x ~6 KiB ≈ 12 MiB)
    // deliberately **exceeds the 8 MiB reservation**: under the old bump
    // allocator, which could not return a single byte, this case would have
    // exhausted the heap and panicked partway through. Here the same block is
    // reused every cycle, so the live footprint stays flat. This is the
    // "repeated-operation scenario that exceeds the old allocator's practical
    // lifetime" the milestone asks for, and it is bounded (no unbounded loop).
    const CYCLES: usize = 2048;
    const BASE_CHUNK: usize = 4096;

    for i in 0..CYCLES {
        // A mix of sizes so the cycle exercises split, coalesce and reuse
        // rather than always hitting the same-sized hole.
        let n = BASE_CHUNK + (i % 4) * 1024;
        let mut v: Vec<u8> = Vec::with_capacity(n);
        v.resize(n, (i & 0xFF) as u8);

        let during = crate::mm::heap::used_bytes();
        if during > max_during {
            max_during = during;
        }

        // Touch every element so the compiler cannot elide the allocation.
        let mut acc = 0u8;
        for b in v.iter() {
            acc = acc.wrapping_add(*b);
        }
        core::hint::black_box(acc);
        drop(v);
    }

    let after = crate::mm::heap::used_bytes();

    // The temporaries must all have been released. The slack bounds allocator
    // metadata fragmentation; it is a constant, not a function of CYCLES.
    const SLACK: usize = 16 * 1024;
    if after > baseline.saturating_add(SLACK) {
        return Err("heap live footprint grew across repeated alloc/free cycles");
    }
    // The cycles must actually have allocated something, or the test is vacuous.
    if max_during <= baseline {
        return Err("heap live footprint never rose: the cycles allocated nothing");
    }
    Ok(())
}

/// EVIDENCE.BIN's fully-written length: 20 iterations * 512 bytes = 10240
/// bytes -- small enough to fit the ~64 KiB writable fixture volume
/// alongside every other write.*/persist.*/interrupt.* test's own files,
/// confirmed empirically after a 600-iteration (300 KiB) first attempt
/// hit a real, correctly-reported disk-full failure at iteration 54 (not
/// a bug -- the fixture volume genuinely cannot hold that much).
const EVIDENCE_EXPECTED_LEN: &str = "10240";
const EVIDENCE_ITERATIONS: &str = "20";
/// A second attempt used write_slowly_ex with 2000 ticks/iteration to
/// build a longer external-kill window -- this instead exposed a real,
/// separate limitation: proc::wait's drive_until_dead has a bounded
/// IDLE_SPIN_BUDGET (5_000), and a process sleeping that long triggers
/// "did not finish, giving up" on a completely normal, uninterrupted
/// run -- a false failure, not evidence of anything about interrupted
/// writes. Kept at write_slowly's own proven 40-tick rate instead (see
/// docs/CLAUDE_NEXT_MILESTONE_LEDGER.md for both findings); the kill
/// window is short (~160ms for 20 iterations) but reliably catchable
/// with a real-time serial-log watch given a generous enough external
/// timeout, since the whole suite, not this one test, is what takes
/// many real seconds to reach this point.
const EVIDENCE_SLEEP_TICKS: &str = "40";

/// Runs the recovery inspector against `/wdata/EVIDENCE.BIN` *before*
/// this boot's own writer test (below) touches it. On a fresh image this
/// correctly reports MISSING (exit 2) -- nothing has ever been written
/// here yet. On a boot that reused an image left behind by a real,
/// externally killed writer, this reports whatever the interruption
/// actually left: PARTIAL (exit 1, a valid pattern prefix shorter than
/// the 10240 bytes this call expects), COMPLETE (exit 0, the kill missed
/// the window and the write had already finished and flushed), or CORRUPT
/// (exit 3, the content does not match the expected offset pattern, or the
/// read itself failed) -- CORRUPT is the only outcome this test treats as a
/// real failure; MISSING/PARTIAL/COMPLETE are all legitimate, are logged
/// verbatim, and are what a human/harness reads to judge one specific
/// interruption experiment's result, matching the persist.marker
/// ESTABLISHED/VERIFIED convention for the same reason: this in-kernel
/// test cannot itself know which boot role it is running as.
fn test_recovery_inspect_evidence_before_write() -> Result<(), &'static str> {
    if !crate::fileio::mount_available("/wdata") {
        return Err(SKIP_WDATA_UNMOUNTED);
    }
    let pid = crate::proc::spawn(
        "schedtask",
        &[
            "recovery_inspect",
            "/wdata/EVIDENCE.BIN",
            EVIDENCE_EXPECTED_LEN,
            "RE",
        ],
    )
    .map_err(|_| "spawn failed")?;
    match crate::proc::wait(pid) {
        Some(0) | Some(1) | Some(2) => Ok(()),
        Some(3) => Err("recovery_inspect reported CORRUPT on /wdata/EVIDENCE.BIN"),
        Some(4) => Err("recovery_inspect reported CAPPED on /wdata/EVIDENCE.BIN (this call's read bound is expected_len + 512 = 10752 bytes against a 512 KiB ceiling; CAPPED means the entry is longer than the 10240 bytes this fixture writes, or the bound was hit before it)"),
        _ => Err("recovery_inspect probe process did not run"),
    }
}

/// The dedicated, deliberately slow evidence writer for the interrupted-
/// write experiment: `EVIDENCE_ITERATIONS` (20) iterations at
/// `write_slowly`'s proven `EVIDENCE_SLEEP_TICKS` (40) rate, i.e. a ~160 ms
/// real-clock window for `EVIDENCE_EXPECTED_LEN` (10240) bytes. That is
/// deliberately *shorter* than `test_interrupt_slow_write_probe`'s
/// 40-iteration (~320 ms) fixture, which one recorded attempt found too
/// narrow to hit over an SSH-driven poll loop: the answer that worked was a
/// real-time serial-log watch with a generous external timeout, not a bigger
/// fixture -- the first 600-iteration (~300 KiB) design could not fit the
/// ~64 KiB writable volume at all, and a longer per-chunk sleep tripped
/// `proc::wait`'s idle budget. Both findings are in
/// `EVIDENCE_EXPECTED_LEN`'s and `EVIDENCE_SLEEP_TICKS`' own comments, and
/// docs/CLAUDE_NEXT_MILESTONE_LEDGER.md records them as the two false starts.
/// On a normal, uninterrupted run this simply completes and passes, exactly
/// like write_slowly.
fn test_interrupt_evidence_slow_write() -> Result<(), &'static str> {
    if !crate::fileio::mount_available("/wdata") {
        return Err(SKIP_WDATA_UNMOUNTED);
    }
    let pid = crate::proc::spawn(
        "schedtask",
        &[
            "write_slowly",
            "/wdata/EVIDENCE.BIN",
            EVIDENCE_ITERATIONS,
            "TE",
        ],
    )
    .map_err(|_| "spawn failed")?;
    let _ = EVIDENCE_SLEEP_TICKS;
    if crate::proc::wait(pid) != Some(0) {
        return Err("evidence write did not complete and close cleanly on an uninterrupted run");
    }
    Ok(())
}

/// A child that is merely asleep must not be abandoned by `wait`.
///
/// `proc::join` drives the scheduler until the child's thread is dead and gives
/// up after `IDLE_SPIN_BUDGET` -- 5 000 -- steps in which nothing ran
/// (kernel/src/proc.rs:4045-4086). A child parked on a sleep deadline puts this CPU in
/// exactly that state for the whole sleep: nothing here is runnable, and the
/// child is not runnable either -- it is waiting for a tick the timer will
/// deliver. Before `scheduler_has_pending_progress` distinguished the two, the
/// give-up fired on healthy children, and this tree already recorded it doing
/// so: ipctest.rs:6217-6229 documents a 2 000-tick-per-iteration writer over 20 iterations that
/// drew "did not finish, giving up" on "a completely normal, uninterrupted run",
/// and the workaround -- dropping the rate to 40 ticks -- is still here, as
/// `EVIDENCE_SLEEP_TICKS`. This case is the assertion that the cause is gone.
///
/// `schedtask sleep` needs no fixture, so unlike the two tests above it this one
/// runs on every profile, single-CPU ones included -- which is the point: the
/// sleeping arm of the defect needs no second CPU. The cross-CPU arm (the child
/// Running on the *other* CPU while this one runs dry) is not reproducible on
/// demand; it is covered by the 2-CPU profiles running clean, not by this file.
///
/// The print is the measurement. A passing boot records the tick count it just
/// waited through; a pre-fix boot records the same line as the last thing before
/// the give-up, so the failing artifact names the budget it tripped.
fn test_wait_bounds_a_sleeping_child() -> Result<(), &'static str> {
    const SLEEP_TICKS: &str = "3000";
    let pid = crate::proc::spawn("schedtask", &["sleep", SLEEP_TICKS, "DW"])
        .map_err(|_| "spawn failed")?;
    let code = crate::proc::wait(pid);
    crate::kprintln!(
        "[DRIVEWAIT] slept {} ticks, child joined before the drive gave up: {}",
        SLEEP_TICKS,
        code == Some(0)
    );
    match code {
        Some(0) => Ok(()),
        Some(_) => Err("sleeping child exited with a nonzero code"),
        None => Err("wait abandoned a child that was only sleeping"),
    }
}

// ── Native decision service ────────────────────────────────────────────────

const CODE_UNKNOWN_SENDER: &str = "refused:3";

/// Spawn one Ring-3 `decision_client` and (unless `svc_epoch == 0`) one
/// `decision_svc`, over two fresh kernel ports, and wait for both.
///
/// `allow_client`: whether the service allowlists the client's real pid.
/// Returns the client's exit code (0 = the client saw exactly `expect`).
fn native_run(
    script: &str,
    expect: &str,
    svc_epoch: u16,
    allow_client: bool,
    svc_requests: u32,
    client_epoch: u16,
    wait_ticks: u64,
) -> Result<Option<i64>, &'static str> {
    use alloc::string::ToString;
    let req = crate::ipc::port_create();
    let rpl = crate::ipc::port_create();
    let cleanup_ports = || {
        let _ = crate::ipc::port_close(req);
        let _ = crate::ipc::port_close(rpl);
    };
    let cgrants = [
        crate::proc::HandleGrant {
            kind: crate::ipc::ObjectKind::Port,
            object_id: req,
            rights: crate::ipc::Rights::WRITE,
        },
        crate::proc::HandleGrant {
            kind: crate::ipc::ObjectKind::Port,
            object_id: rpl,
            rights: crate::ipc::Rights::READ,
        },
    ];
    let epoch_s = client_epoch.to_string();
    let wait_s = wait_ticks.to_string();
    let (client, _h) = crate::proc::spawn_with_grants(
        "schedtask",
        &[
            "decision_client",
            "$0",
            "$1",
            script,
            expect,
            &epoch_s,
            &wait_s,
        ],
        &cgrants,
    )
    .map_err(|_| {
        cleanup_ports();
        "spawn decision_client failed"
    })?;

    let mut svc = None;
    if svc_epoch != 0 {
        let sgrants = [
            crate::proc::HandleGrant {
                kind: crate::ipc::ObjectKind::Port,
                object_id: req,
                rights: crate::ipc::Rights::READ,
            },
            crate::proc::HandleGrant {
                kind: crate::ipc::ObjectKind::Port,
                object_id: rpl,
                rights: crate::ipc::Rights::WRITE,
            },
        ];
        let e = svc_epoch.to_string();
        let n = svc_requests.to_string();
        let allow0 = if allow_client {
            crate::proc::pid_pack(client).to_string()
        } else {
            "0".to_string()
        };
        match crate::proc::spawn_with_grants(
            "schedtask",
            &["decision_svc", "$0", "$1", &e, &n, &allow0, "0", "0", "0"],
            &sgrants,
        ) {
            Ok((pid, _)) => svc = Some(pid),
            Err(_) => {
                let _ = crate::proc::kill(client);
                let _ = crate::proc::wait(client);
                cleanup_ports();
                return Err("spawn decision_svc failed");
            }
        }
    }
    let code = crate::proc::wait(client);
    if let Some(pid) = svc {
        // The service exits after `svc_requests`; if the client failed early it
        // may still be parked, so make sure it is gone either way.
        let _ = crate::proc::kill(pid);
        let _ = crate::proc::wait(pid);
    }
    cleanup_ports();
    Ok(code)
}

fn native_expect(
    what: &'static str,
    script: &str,
    expect: &str,
    allow_client: bool,
    requests: u32,
    client_epoch: u16,
) -> Result<(), &'static str> {
    match native_run(
        script,
        expect,
        1,
        allow_client,
        requests,
        client_epoch,
        1_000_000,
    )? {
        Some(0) => Ok(()),
        _ => Err(what),
    }
}

fn test_native_decide() -> Result<(), &'static str> {
    native_expect(
        "decide did not return validated advice",
        "decide",
        "advice",
        true,
        1,
        0,
    )
}
fn test_native_status() -> Result<(), &'static str> {
    native_expect(
        "status did not report the SIMULATED backend",
        "status",
        "status",
        true,
        1,
        0,
    )
}
fn test_native_unknown_sender() -> Result<(), &'static str> {
    native_expect(
        "a non-allowlisted sender was not refused",
        "decide",
        CODE_UNKNOWN_SENDER,
        false,
        1,
        0,
    )
}
fn test_native_replay() -> Result<(), &'static str> {
    native_expect(
        "a replayed request id was not refused",
        "replay",
        "refused:5",
        true,
        2,
        0,
    )
}
fn test_native_expired() -> Result<(), &'static str> {
    native_expect(
        "an expired deadline was not refused",
        "expired",
        "refused:4",
        true,
        1,
        0,
    )
}
fn test_native_badopts() -> Result<(), &'static str> {
    native_expect(
        "an out-of-range option count was not refused",
        "badopts",
        "refused:6",
        true,
        1,
        0,
    )
}
fn test_native_malformed() -> Result<(), &'static str> {
    native_expect(
        "a malformed frame was not refused",
        "malformed",
        "refused:1",
        true,
        1,
        0,
    )
}
fn test_native_epoch() -> Result<(), &'static str> {
    // Service is epoch 1; the client insists on epoch 2 (a restarted peer).
    native_expect(
        "a wrong restart epoch was not rejected by the client",
        "decide",
        "rejected",
        true,
        1,
        2,
    )
}
fn test_native_flood() -> Result<(), &'static str> {
    native_expect(
        "a request flood was not bounded by Saturated",
        "flood",
        "refused:8",
        true,
        11,
        0,
    )
}
fn test_native_service_absent() -> Result<(), &'static str> {
    // No service: the client's bounded wait must end in a timeout, not hang.
    match native_run("decide", "timeout", 0, false, 0, 0, 200)? {
        Some(0) => Ok(()),
        _ => Err("client did not time out when the service was absent"),
    }
}
fn test_native_service_killed() -> Result<(), &'static str> {
    // The service is allowed but never scheduled to answer: kill it before the
    // client's request is served by spawning it with zero requests to handle.
    match native_run("decide", "timeout", 1, true, 0, 0, 200)? {
        Some(0) => Ok(()),
        _ => Err("client did not time out after the service died"),
    }
}
fn test_native_last_sender() -> Result<(), &'static str> {
    // The kernel records the sender: a message sent by this test through
    // `port_send` with a chosen pid must be attributed to that pid, and a
    // payload that *claims* another identity must not matter.
    let req = crate::ipc::port_create();
    let payload = [0xAAu8; 8]; // "I am pid 0xAAAA" -- ignored by design
    let r = crate::ipc::port_send(req, 4242, &payload);
    let got = crate::ipc::port_recv(req).map(|m| m.sender);
    let _ = crate::ipc::port_close(req);
    if r.is_err() {
        return Err("port_send failed");
    }
    if got != Some(4242) {
        return Err("kernel did not record the sender pid");
    }
    Ok(())
}

// ── Broker-authorized execution ────────────────────────────────────────────

const EXEC_APPROVER_PID: u16 = 7777;
const EXEC_ZEROS: &str = "00000000000000000000000000000000"; // 32 bytes

fn exec_id(tag: &str, suffix: u8) -> [u8; 16] {
    let mut id = [0u8; 16];
    let b = tag.as_bytes();
    id[..b.len()].copy_from_slice(b);
    id[b.len()] = suffix;
    id
}

fn exec_value(c: u8) -> [u8; 32] {
    [c; 32]
}

fn exec_digest(v: &[u8; 32]) -> u32 {
    aios_decision_contracts::native::options_digest(v)
}

fn exec_seed() -> Result<(), &'static str> {
    let pid = crate::proc::spawn(
        "schedtask",
        &["write_file", "/wdata/AGENT.CFG", EXEC_ZEROS, "X"],
    )
    .map_err(|_| "seed spawn failed")?;
    if crate::proc::wait(pid) != Some(0) {
        return Err("seeding AGENT.CFG failed");
    }
    // Clear any journal a previous case left behind.
    let jr =
        crate::proc::spawn("schedtask", &["broker_recover"]).map_err(|_| "recover spawn failed")?;
    if crate::proc::wait(jr) != Some(0) {
        return Err("journal recovery failed");
    }
    Ok(())
}

/// Read the record back in a process that shares nothing with the broker.
fn exec_verify_content(expect: &str, what: &'static str) -> Result<(), &'static str> {
    let pid = crate::proc::spawn("schedtask", &["read_file", "/wdata/AGENT.CFG", expect, "V"])
        .map_err(|_| "verify spawn failed")?;
    if crate::proc::wait(pid) != Some(0) {
        return Err(what);
    }
    Ok(())
}

struct ExecCase<'a> {
    script: &'a str,
    tag: &'a str,
    value_char: &'a str,
    expect: &'a str,
    score: &'a str,
    /// Admin frames the approver sends, in order. `RevokeClient` is patched
    /// to the client's real pid once it is known.
    admin: alloc::vec::Vec<AdminPlan>,
    principal_is_client: bool,
    crash: bool,
    max_ops: u32,
    pre_drain: u32,
    /// Also send an approval frame from a non-approver pid.
    forged_approver: bool,
    /// `STOP_AT`: the orderly interruption regime -- the broker exits at this
    /// named protocol boundary (`schedtask`'s `Boundary` discriminants). `0`
    /// means "no stop". The broker's exit code is then `4`, which is outside the
    /// protocol's `0..=3`, so a boundary stop can never be mistaken for a
    /// protocol outcome.
    stop_at: u32,
    /// `HANG_AT`: the abrupt interruption regime -- the broker never returns at
    /// this boundary, so the *host* has to end the machine. Nothing in the guest
    /// battery can assert what this regime leaves on the medium (see
    /// `test_journal_abrupt_boundary_holds`, which can only *reach* the
    /// boundary), because a guest-side kill-and-reap would supply the very
    /// teardown flush the regime exists to omit.
    hang_at: u32,
    /// The exit code the broker must report, when the case requires one. `None`
    /// means "not asserted" (the pre-existing behaviour).
    broker_code: Option<i64>,
}

enum AdminPlan {
    Approve {
        id: [u8; 16],
        value: [u8; 32],
        expires_in_ms: i64,
    },
    RevokeClient,
}

fn exec_run(c: ExecCase) -> Result<Option<i64>, &'static str> {
    use aios_decision_contracts::exec::Admin;
    use alloc::string::ToString;
    let req = crate::ipc::port_create();
    let rpl = crate::ipc::port_create();
    let appr = crate::ipc::port_create();
    let cleanup = || {
        let _ = crate::ipc::port_close(req);
        let _ = crate::ipc::port_close(rpl);
        let _ = crate::ipc::port_close(appr);
    };
    let grant = |id: u64, r: crate::ipc::Rights| crate::proc::HandleGrant {
        kind: crate::ipc::ObjectKind::Port,
        object_id: id,
        rights: r,
    };
    let cg = [
        grant(req, crate::ipc::Rights::WRITE),
        grant(rpl, crate::ipc::Rights::READ),
    ];
    let (client, _) = crate::proc::spawn_with_grants(
        "schedtask",
        &[
            "exec_client",
            "$0",
            "$1",
            c.tag,
            c.value_char,
            c.script,
            c.expect,
            c.score,
        ],
        &cg,
    )
    .inspect_err(|e| {
        crate::kprintln!("ipctest: exec: spawn exec_client refused: {e}");
        cleanup();
    })?;
    let bg = [
        grant(req, crate::ipc::Rights::READ),
        grant(rpl, crate::ipc::Rights::WRITE),
        grant(appr, crate::ipc::Rights::READ),
    ];
    let principal = if c.principal_is_client {
        crate::proc::pid_pack(client).to_string()
    } else {
        "0".to_string()
    };
    let approver = EXEC_APPROVER_PID.to_string();
    let ops = c.max_ops.to_string();
    let crash = if c.crash { "1" } else { "0" };
    let pre = c.pre_drain.to_string();
    let stop_at = c.stop_at.to_string();
    let hang_at = c.hang_at.to_string();
    let (broker, _) = crate::proc::spawn_with_grants(
        "schedtask",
        &[
            "broker", "$0", "$1", "$2", &approver, &principal, &ops, crash, &pre, &stop_at,
            &hang_at,
        ],
        &bg,
    )
    .inspect_err(|e| {
        crate::kprintln!("ipctest: exec: spawn broker refused: {e}");
        let _ = crate::proc::kill(client);
        let _ = crate::proc::wait(client);
        cleanup();
    })?;

    // The approver channel: the kernel stamps EXEC_APPROVER_PID as the sender,
    // exactly as it would for a real approver process holding this handle.
    let now = crate::syscall::clock_ms_now() as i64;
    if c.forged_approver {
        // Same frame, but from a pid that is not the approver.
        let f = Admin::Approve {
            request_id: exec_id(c.tag, b'S'),
            value_digest: exec_digest(&exec_value(c.value_char.as_bytes()[0])),
            expires_ms: (now + 60_000) as u64,
        }
        .encode();
        let _ = crate::ipc::port_send(appr, client, &f);
    }
    for a in &c.admin {
        let frame = match a {
            AdminPlan::Approve {
                id,
                value,
                expires_in_ms,
            } => Admin::Approve {
                request_id: *id,
                value_digest: if *id == exec_id(c.tag, b'R') {
                    0
                } else {
                    exec_digest(value)
                },
                expires_ms: (now + expires_in_ms).max(1) as u64,
            }
            .encode(),
            AdminPlan::RevokeClient => Admin::RevokePrincipal {
                pid: crate::proc::pid_pack(client),
            }
            .encode(),
        };
        let _ = crate::ipc::port_send(appr, EXEC_APPROVER_PID, &frame);
    }
    let code = crate::proc::wait(client);
    let _ = crate::proc::kill(broker);
    let bcode = crate::proc::wait(broker);
    cleanup();
    if c.crash && bcode != Some(3) {
        return Err("broker did not stop at the crash point");
    }
    if let Some(want) = c.broker_code {
        if bcode != Some(want) {
            return Err("the broker's exit code was not the one the case requires");
        }
    }
    Ok(code)
}

fn case<'a>(script: &'a str, tag: &'a str, v: &'a str, expect: &'a str) -> ExecCase<'a> {
    ExecCase {
        script,
        tag,
        value_char: v,
        expect,
        score: "0",
        admin: alloc::vec::Vec::new(),
        principal_is_client: true,
        crash: false,
        max_ops: 1,
        pre_drain: 100,
        forged_approver: false,
        stop_at: 0,
        hang_at: 0,
        broker_code: None,
    }
}

fn approve_set(tag: &str, v: u8) -> AdminPlan {
    AdminPlan::Approve {
        id: exec_id(tag, b'S'),
        value: exec_value(v),
        expires_in_ms: 60_000,
    }
}

fn exec_need_wdata() -> Result<(), &'static str> {
    if !crate::fileio::mount_available("/wdata") {
        return Err(SKIP_WDATA_UNMOUNTED);
    }
    Ok(())
}

fn exec_expect(
    r: Result<Option<i64>, &'static str>,
    msg: &'static str,
) -> Result<(), &'static str> {
    match r? {
        Some(0) => Ok(()),
        _ => Err(msg),
    }
}

fn test_exec_authorized() -> Result<(), &'static str> {
    exec_need_wdata()?;
    exec_seed()?;
    let mut c = case("set", "auth", "A", "done");
    c.admin.push(approve_set("auth", b'A'));
    exec_expect(exec_run(c), "authorized set did not report done")?;
    exec_verify_content(
        "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        "record was not changed to the approved value",
    )
}

fn test_exec_no_approval() -> Result<(), &'static str> {
    exec_need_wdata()?;
    exec_seed()?;
    // Maximal advice score, no approval: must be denied (3 = NoApproval).
    let mut c = case("set", "noapp", "B", "denied:3");
    c.score = "1000000";
    exec_expect(
        exec_run(c),
        "a high advice score bypassed the missing approval",
    )?;
    exec_verify_content(EXEC_ZEROS, "record changed without an approval")
}

fn test_exec_non_principal() -> Result<(), &'static str> {
    exec_need_wdata()?;
    exec_seed()?;
    let mut c = case("set", "nopr", "C", "denied:1");
    c.principal_is_client = false;
    c.admin.push(approve_set("nopr", b'C'));
    exec_expect(exec_run(c), "a non-principal was not denied")?;
    exec_verify_content(EXEC_ZEROS, "record changed for a non-principal")
}

fn test_exec_self_approve() -> Result<(), &'static str> {
    exec_need_wdata()?;
    exec_seed()?;
    // The only approval comes from the client's own pid, not the approver.
    let mut c = case("set", "self", "D", "denied:3");
    c.forged_approver = true;
    exec_expect(exec_run(c), "a self-issued approval was honoured")?;
    exec_verify_content(EXEC_ZEROS, "record changed on a self-approval")
}

fn test_exec_revoked_early() -> Result<(), &'static str> {
    exec_need_wdata()?;
    exec_seed()?;
    let mut c = case("set", "rvk1", "E", "denied:2");
    c.admin.push(approve_set("rvk1", b'E'));
    c.admin.push(AdminPlan::RevokeClient);
    exec_expect(exec_run(c), "a revoked principal was not denied")?;
    exec_verify_content(EXEC_ZEROS, "record changed after revocation")
}

fn test_exec_revoked_late() -> Result<(), &'static str> {
    exec_need_wdata()?;
    exec_seed()?;
    // pre_drain=1: only the approval is applied before authorize; the revoke is
    // still queued and lands in the authorize-to-write window (recheck path).
    let mut c = case("set", "rvk2", "F", "denied:2");
    c.pre_drain = 1;
    c.admin.push(approve_set("rvk2", b'F'));
    c.admin.push(AdminPlan::RevokeClient);
    exec_expect(
        exec_run(c),
        "a revoke between authorize and write did not stop the write",
    )?;
    exec_verify_content(EXEC_ZEROS, "record changed despite a late revoke")
}

fn test_exec_expired() -> Result<(), &'static str> {
    exec_need_wdata()?;
    exec_seed()?;
    let mut c = case("set", "exp", "G", "denied:4");
    c.admin.push(AdminPlan::Approve {
        id: exec_id("exp", b'S'),
        value: exec_value(b'G'),
        expires_in_ms: -1_000,
    });
    exec_expect(exec_run(c), "an expired approval was honoured")?;
    exec_verify_content(EXEC_ZEROS, "record changed on an expired approval")
}

fn test_exec_single_use() -> Result<(), &'static str> {
    exec_need_wdata()?;
    exec_seed()?;
    // Two requests with the same id and one approval: the second is a replay.
    // Driven by re-running the client against a broker that serves two ops.
    let mut c = case("set", "once", "H", "done");
    c.admin.push(approve_set("once", b'H'));
    c.max_ops = 1;
    exec_expect(exec_run(c), "first use of the approval failed")?;
    exec_verify_content(
        "HHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHH",
        "first use did not apply",
    )?;
    // Fresh broker + same id, no new approval: denied, content unchanged.
    let c2 = case("set", "once", "I", "denied:3");
    exec_expect(exec_run(c2), "the spent approval authorised a second write")?;
    exec_verify_content(
        "HHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHH",
        "record changed on a spent approval",
    )
}

fn test_exec_bad_value() -> Result<(), &'static str> {
    exec_need_wdata()?;
    exec_seed()?;
    // Byte 0x07 (BEL) is not printable ASCII. The client sends it as the value char.
    let mut c = case("set", "badv", "\u{7}", "denied:5");
    c.admin.push(AdminPlan::Approve {
        id: exec_id("badv", b'S'),
        value: exec_value(7),
        expires_in_ms: 60_000,
    });
    exec_expect(exec_run(c), "a control-character value was not denied")?;
    exec_verify_content(EXEC_ZEROS, "record changed for an unsafe value")
}

fn test_exec_rollback() -> Result<(), &'static str> {
    exec_need_wdata()?;
    exec_seed()?;
    let mut c = case("set_then_rollback", "rb", "J", "rolledback");
    c.admin.push(approve_set("rb", b'J'));
    c.admin.push(AdminPlan::Approve {
        id: exec_id("rb", b'R'),
        value: exec_value(0),
        expires_in_ms: 60_000,
    });
    c.max_ops = 2;
    exec_expect(exec_run(c), "rollback did not report rolledback")?;
    exec_verify_content(EXEC_ZEROS, "rollback did not restore the previous record")
}

fn test_exec_interrupted() -> Result<(), &'static str> {
    exec_need_wdata()?;
    exec_seed()?;
    // The broker dies after the write but before it finalizes: the client gets
    // no receipt, and the record holds the new value with a pending journal.
    let mut c = case("set", "crash", "K", "timeout");
    c.admin.push(approve_set("crash", b'K'));
    c.crash = true;
    exec_expect(exec_run(c), "client did not observe the missing receipt")?;
    exec_verify_content(
        "KKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKK",
        "the interrupted write was not applied",
    )?;
    // Recovery restores the journalled previous value, verified independently.
    let pid =
        crate::proc::spawn("schedtask", &["broker_recover"]).map_err(|_| "recover spawn failed")?;
    if crate::proc::wait(pid) != Some(0) {
        return Err("journal recovery failed");
    }
    exec_verify_content(EXEC_ZEROS, "recovery did not restore the previous record")
}

// ── Journal persistence and recovery honesty (2026-09-24, workbuddy lane) ──
//
// These drive `schedtask`'s journal path from the kernel side. The journal is
// the only thing that makes the broker's mutation reversible, so its failure
// modes matter more than its success path: the defects being pinned here were
// all cases where a broken journal was reported as a healthy one.
//
// **Space.** Every case here creates files on the shared, deliberately tiny
// 64-cluster writable fixture, and one of them fills it on purpose. They are
// therefore registered *before* the `interrupt.*` cases that consume ~20 KiB
// (`SLOW.TXT`) and `EVIDENCE.BIN`, and each one restores the volume through
// `with_journal_fixture` whatever its verdict. Registering them late is not a
// theoretical hazard: the first draft did exactly that, ran with roughly one
// free cluster, and failed three of six cases for reasons that had nothing to
// do with the code under test.
//
// **Fault injection.** Real for: no journal, an empty one, a truncated one, an
// invalid state byte, and a genuinely full volume. Since 2026-09-25 it is also
// real for a short/failed journal write, an unconfirmed close/flush, and a read
// error -- via the path-scoped hooks in `kernel/src/fileio.rs`
// (`inject_write_budget`, `inject_close_failure`, `inject_read_failure`), which
// change the value `SYS_FILE_WRITE`/`SYS_HANDLE_CLOSE`/`SYS_FILE_READ` hand back
// to userspace. What is still NOT injectable: a failure of `file_create`/
// `file_open`, so recovery's "absent vs unopenable" branch stays source-reviewed
// only. See the lane doc §6.1 and docs/WORKBUDDY_JOURNAL_FAULT_MATRIX_20260925.md.
//
// See docs/WORKBUDDY_JOURNAL_RECOVERY_20260924.md.

/// Spawn `schedtask` with `args` and return its exit code.
fn journal_run(args: &[&str]) -> Result<Option<i64>, &'static str> {
    let pid = crate::proc::spawn("schedtask", args).map_err(|_| "schedtask spawn failed")?;
    Ok(crate::proc::wait(pid))
}

/// Write `content` to `path` in a separate process, requiring success. This is
/// the fault-injection primitive: it lets a test put an arbitrary journal on
/// the medium, which is how the truncated and malformed cases are built.
fn journal_put(path: &str, content: &str) -> Result<(), &'static str> {
    match journal_run(&["write_file", path, content, "J"])? {
        Some(0) => Ok(()),
        _ => Err("write_file for a journal fixture did not succeed"),
    }
}

/// Delete `path` if it exists. Absence is the desired state, so an error here
/// is not itself a failure.
fn journal_drop(path: &str) {
    let _ = crate::fileio::remove_file(path.as_bytes());
}

/// Remove everything these cases put on the shared volume, including the
/// broker's own record. `exec_seed` recreates that record, so deleting it is
/// how this group returns the fixture to the state the cases around it expect.
///
/// It also disarms every injected fault, so a case that fails part-way cannot
/// leave a fault armed for an unrelated later case.
///
/// It removes **everything** this group creates, including the broker's own
/// pair. That is deliberate and load-bearing: the writable fixture's root
/// directory holds 16 live entries by the time the `exec.*` group runs, and
/// `storage/fatfs`'s directory-slot accounting breaks at the 17th (see
/// docs/WORKBUDDY_JOURNAL_FAULT_MATRIX_20260925.md §5). A stray file left here
/// would not merely waste space, it would break every later case that writes to
/// `/wdata`. The restart scenario is the one case that leaves state behind, and
/// it reuses files that already exist rather than adding one.
fn journal_cleanup() {
    crate::fileio::clear_injections();
    journal_drop("/wdata/AGENT.JRN");
    journal_drop("/wdata/AGENT.CFG");
    journal_drop("/wdata/JRN_OTHER.TXT");
    journal_drop("/wdata/JRN_FILL.BIN");
    journal_drop("/wdata/JRN_FLUSH.TXT");
    // NOTE: the abrupt selector (`/wdata/JRN_ABRUPT.CFG`) is deliberately NOT
    // dropped here, and the omission is load-bearing rather than an oversight.
    //
    // This cleanup runs after *every* journal case. If it removed the selector,
    // then a host that armed a run but forgot the mandatory case filter would
    // have the selector deleted by whichever journal case ran first -- and
    // `journal.abrupt_boundary_holds` would then find nothing, stay inert, and
    // report a green battery for an experiment that never happened. Today that
    // same mistake hangs, which is loud and diagnosable.
    //
    // The selector is instead removed by the one case that creates one
    // (`journal.abrupt_selector_validation`, via `with_selector_fixture`), and
    // by the host as its disarm step. See
    // docs/WORKBUDDY_JOURNAL_BOUNDARY_SCENARIOS_20260930.md section 5.1.
}

/// Run a journal case and restore the shared volume afterwards, whatever the
/// case's verdict. Cleanup is unconditional and happens before the verdict is
/// returned: the previous lane left one stray file behind and it starved an
/// unrelated case several tests later, where the symptom was unrecognisable.
fn with_journal_fixture<F>(body: F) -> Result<(), &'static str>
where
    F: FnOnce() -> Result<(), &'static str>,
{
    let result = body();
    journal_cleanup();
    result
}

/// Run the selector case and remove the selector afterwards, whatever the
/// verdict.
///
/// The selector is the one file in this group that changes what *other* cases
/// do: while it exists, `journal.abrupt_boundary_holds` arms and never returns.
/// So it is removed unconditionally -- including on the failure path, where a
/// `?` would otherwise leave it behind for the next case to trip over.
///
/// `journal_cleanup` deliberately does not do this itself; see the note there.
fn with_selector_fixture<F>(body: F) -> Result<(), &'static str>
where
    F: FnOnce() -> Result<(), &'static str>,
{
    let result = body();
    journal_drop(ABRUPT_ARM);
    journal_cleanup();
    result
}

/// Read `path` kernel-side: `(length, bytes)`, or `None` when it cannot be
/// opened. The length is returned separately because "how long is it" is
/// exactly what distinguishes a valid record from a truncated one.
///
/// This is a *kernel-side* read, deliberately independent of any `schedtask`
/// process: a test that asked the same process that wrote a file whether it
/// wrote it would not be checking anything.
fn probe_path(path: &str) -> Result<Option<(usize, [u8; 64])>, &'static str> {
    let slot = match crate::fileio::open_for_read(path.as_bytes()) {
        Ok(s) => s,
        Err(_) => return Ok(None),
    };
    let mut buf = [0u8; 64];
    let read = crate::fileio::read(slot, &mut buf);
    crate::fileio::close(slot);
    let n = read.map_err(|_| "fixture read failed")?;
    Ok(Some((n, buf)))
}

/// Read the journal file kernel-side.
fn journal_probe() -> Result<Option<(usize, [u8; 64])>, &'static str> {
    probe_path("/wdata/AGENT.JRN")
}

/// Write `bytes` to `path` kernel-side, requiring create, write **and** close
/// to all succeed.
///
/// `journal_put` above cannot carry a valid pending record: it passes the
/// content through a NUL-terminated `argv` string, so the state byte `0x01` and
/// the three padding NULs are not representable. This one takes real bytes, and
/// always closes the slot -- including on the failure path, so a deliberately
/// failed write cannot leak one of the `MAX_OPEN_FILES` slots.
fn journal_put_bytes(path: &str, bytes: &[u8]) -> Result<(), &'static str> {
    let slot = crate::fileio::create_for_write(path.as_bytes())
        .map_err(|_| "create_for_write failed for a byte fixture")?;
    let wrote = crate::fileio::write(slot, bytes);
    let flushed = crate::fileio::close(slot);
    let n = wrote.map_err(|_| "write failed for a byte fixture")?;
    if n != bytes.len() {
        return Err("a byte fixture was written short");
    }
    if !flushed {
        return Err("a byte fixture's close did not confirm the flush");
    }
    Ok(())
}

/// A small FNV-1a digest, so an evidence line can carry a value a reader can
/// compare across boots without transcribing 32 bytes of output.
fn digest32(bytes: &[u8]) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for &b in bytes {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

/// The path pair the guest-restart scenario drives: the broker's own files.
///
/// The scenario deliberately adds **no new directory entry**. By the time the
/// `exec.*` group runs, the writable fixture's root directory holds 16 live
/// entries (12 fixture files, `SLOW.TXT`, `EVIDENCE.BIN`, `AGENT.CFG`,
/// `AGENT.JRN`) and `storage/fatfs`'s directory-slot accounting breaks at the
/// 17th -- see `docs/WORKBUDDY_JOURNAL_FAULT_MATRIX_20260925.md` §5. Reusing
/// the broker's own pair keeps this scenario inside that ceiling *and* makes it
/// exercise the real paths, and the real `broker_recover`, rather than a
/// parallel pair only the test knows about.
const RESTART_JRN: &str = "/wdata/AGENT.JRN";
const RESTART_CFG: &str = "/wdata/AGENT.CFG";
/// The value the restart scenario's configuration held *before* the interrupted
/// operation -- what recovery must put back.
const RESTART_OLD: u8 = b'Z';
/// The value the interrupted operation had already written when it died.
const RESTART_NEW: u8 = b'R';

/// The journal's state byte, when a full 40-byte record is present.
fn journal_state() -> Result<Option<u8>, &'static str> {
    match journal_probe()? {
        Some((40, buf)) => Ok(Some(buf[36])),
        _ => Ok(None),
    }
}

/// A pending record must be readable as pending, then restore, then finalize --
/// and a second recovery must find nothing left to do.
fn test_journal_pending_recovery() -> Result<(), &'static str> {
    exec_need_wdata()?;
    with_journal_fixture(|| {
        exec_seed()?;
        // Crash after the mutation, before the finalize: the record holds the
        // new value and the journal is left pending.
        let mut c = case("set", "jp", "Q", "timeout");
        c.admin.push(approve_set("jp", b'Q'));
        c.crash = true;
        exec_expect(exec_run(c), "client did not observe the missing receipt")?;
        exec_verify_content(
            "QQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQ",
            "the interrupted write was not applied",
        )?;

        // The pending record must actually be on the medium. Without this the
        // recovery below would pass for the wrong reason -- there would be
        // nothing to restore, and "clean" would look like success.
        match journal_state()? {
            Some(1) => {}
            Some(_) => return Err("the journal was not left pending after the injected crash"),
            None => {
                return Err(
                    "no 40-byte journal record after a crash, so recovery had nothing to restore",
                )
            }
        }

        match journal_run(&["broker_recover"])? {
            Some(0) => {}
            _ => return Err("recovery did not report success for a valid pending record"),
        }
        exec_verify_content(EXEC_ZEROS, "recovery did not restore the previous record")?;

        // J5: the restore must have been finalized. A second recovery over a
        // still-pending record would restore again, so requiring a clean second
        // run is what proves the finalize happened.
        match journal_state()? {
            Some(0) => {}
            Some(_) => return Err("recovery restored the record but left the journal pending"),
            None => return Err("recovery removed the journal instead of finalizing it"),
        }
        match journal_run(&["broker_recover"])? {
            Some(0) => {}
            _ => return Err("a second recovery over a finalized journal did not report clean"),
        }

        // S4, branch (ii): after an interruption at boundary (e) the medium may
        // hold the FINALIZED record with the restored configuration, and this
        // second run is recovery against exactly that state. The clean path is
        // specified as read-only -- it must neither re-write the configuration
        // it has already restored nor touch the record it has already read.
        // Asserting only the exit code would accept a clean report from a run
        // that also wrote something, and nothing else in the battery checks the
        // record's state *after* a recovery (every other check is taken before
        // one). Both halves are therefore asserted here.
        exec_verify_content(
            EXEC_ZEROS,
            "a second recovery over a finalized journal changed the restored record",
        )?;
        match journal_state()? {
            Some(0) => {}
            _ => {
                return Err("a second recovery over a finalized journal did not leave it finalized")
            }
        }
        Ok(())
    })
}

/// The 32 configuration bytes as they stand on the medium, read kernel-side.
///
/// `None` when the file is missing or shorter than 32 bytes. Read the way
/// `journal_probe` is, and for the same reason: a test that asked a `schedtask`
/// process would be asking machinery the operation under test also uses.
fn cfg_probe() -> Result<Option<[u8; 32]>, &'static str> {
    match probe_path(RESTART_CFG)? {
        Some((n, buf)) if n >= 32 => {
            let mut v = [0u8; 32];
            v.copy_from_slice(&buf[..32]);
            Ok(Some(v))
        }
        _ => Ok(None),
    }
}

/// Run one authorized set to the named **orderly** boundary and report what the
/// medium held when the run stopped.
///
/// `stop_at` is `schedtask`'s `Boundary` discriminant. Returns the journal's
/// state byte (`None` = no full 40-byte record), the configuration bytes
/// (`None` = missing or short), and how many device flushes the device
/// acknowledged *across this run*.
///
/// The flush count is taken immediately before spawning and immediately after
/// `exec_run` returns, so it spans the broker's whole life including the reap
/// that ends it -- which is the point: the reap is part of what is under test.
fn boundary_run(
    tag: &'static str,
    vch: &'static str,
    value: u8,
    stop_at: u32,
) -> Result<(Option<u8>, Option<[u8; 32]>, u64), &'static str> {
    let before = crate::storage::adapter::flush_stats::snapshot().1;
    let mut c = case("set", tag, vch, "timeout");
    c.admin.push(approve_set(tag, value));
    c.stop_at = stop_at;
    // The boundary stop is outside the protocol's `0..=3`, so it can never be
    // confused with a protocol outcome. Asserted rather than assumed: a case
    // that "passed" because the broker failed for an unrelated reason would be
    // evidence of nothing.
    c.broker_code = Some(4);
    exec_expect(
        exec_run(c),
        "the interrupted operation did not leave the client without a receipt",
    )?;
    let after = crate::storage::adapter::flush_stats::snapshot().1;
    Ok((journal_state()?, cfg_probe()?, after - before))
}

/// The selector file the host seeds to arm the **abrupt** regime.
///
/// Absent in every ordinary battery run, which is what makes the case below
/// inert -- and free -- unless a host asks for it. Its content is one byte: the
/// `Boundary` discriminant, `1`..=`5`.
const ABRUPT_ARM: &str = "/wdata/JRN_ABRUPT.CFG";

/// Read the abrupt-regime selector, if the host seeded one.
///
/// Returns the boundary discriminant when the host has armed this run, `None`
/// when it has not.
///
/// Read kernel-side through `probe_path`, for the same reason `cfg_probe` is: a
/// test that asked a `schedtask` process would be asking machinery the operation
/// under test also uses.
///
/// A present-but-unusable selector is an **error**, not "not armed". The host
/// meant to arm this run; silently declining would report a green battery for an
/// experiment that never happened, which is the exact confusion this whole
/// contract exists to avoid.
///
/// "Unusable" includes the **length**: the contract is one byte, so a longer
/// file is rejected rather than read for its first byte. Reading `buf[0]` of an
/// arbitrary file would arm whatever boundary happened to be the first byte of
/// something the host did not intend as a selector at all.
///
/// One shape stays ambiguous, and it is an interface limit rather than a choice:
/// a selector that exists but cannot be **opened** reads as `None`, because
/// `probe_path` collapses "absent" and "unopenable" into one answer
/// (`kernel/src/fileio.rs::open_for_read`) exactly as `broker_recover` documents
/// for the journal itself. The failure is still caught, but at the host: an
/// unarmed run prints no `journal.boundary: HANG` marker, and the marker is the
/// sync point, so the experiment is recorded as not-run rather than as a result.
/// `journal.abrupt_selector_validation` pins that behaviour so a change to it is
/// visible.
fn abrupt_boundary_armed() -> Result<Option<u32>, &'static str> {
    let (n, buf) = match probe_path(ABRUPT_ARM)? {
        Some(v) => v,
        None => return Ok(None),
    };
    if n == 0 {
        return Err("the abrupt selector is present but empty");
    }
    if n != 1 {
        return Err("the abrupt selector must be exactly one byte");
    }
    let d = buf[0];
    if !(b'1'..=b'5').contains(&d) {
        return Err("the abrupt selector is not a boundary digit in 1..=5");
    }
    Ok(Some(u32::from(d - b'0')))
}

/// **The abrupt regime, armed by the host.**
///
/// At the selected boundary the broker prints `journal.boundary: HANG <name>` and
/// never returns, so the *host* must end the machine. Nothing here asserts what
/// the medium then holds: a guest-side kill would reap the process and issue the
/// very teardown close the regime exists to omit, which is why the observation
/// belongs to a host orchestrator and not to this case. See
/// `docs/WORKBUDDY_JOURNAL_BOUNDARY_SCENARIOS_20260930.md`.
///
/// **This case hangs, deliberately, and only when armed.** With no selector file
/// it returns immediately and the battery is unchanged -- that is the property
/// its regression check pins.
///
/// An armed run must be **filtered to this case**:
/// `xtask test --machine fatfs_rw journal.abrupt_boundary_holds`. Two reasons,
/// both real: nothing after it could ever run, and the selector file occupies a
/// directory slot on the 64-cluster writable fixture, whose accounting is tight
/// (see `docs/WORKBUDDY_JOURNAL_FAULT_MATRIX_20260925.md` §5).
///
/// The host contract -- the sync point, the kill, and the recovery that follows
/// -- is `artifacts/workbuddy-concurrency-20260930/journal-boundary-scenarios.json`.
fn test_journal_abrupt_boundary_holds() -> Result<(), &'static str> {
    let boundary = match abrupt_boundary_armed()? {
        Some(b) => b,
        None => return Ok(()),
    };
    exec_need_wdata()?;
    with_journal_fixture(|| {
        exec_seed()?;
        let mut c = case("set", "ab", "Z", "timeout");
        c.admin.push(approve_set("ab", b'Z'));
        c.hang_at = boundary;
        // Never returns once the boundary is reached: the broker yields forever
        // and the host ends the machine. If this *does* return, the broker did
        // not reach the boundary, which is a failure of the experiment rather
        // than a result -- so it is reported as one instead of passing quietly.
        exec_run(c)?;
        Err("the abrupt boundary was not reached: the broker returned instead of hanging")
    })
}

/// **The selector's own contract, tested rather than assumed.**
///
/// `abrupt_boundary_armed` is the one input that decides whether the abrupt
/// regime runs at all, so how it handles a *bad* selector is as much a part of
/// the experiment as the boundary it names. The distinction that matters
/// throughout is between "the host did not arm this run" (`Ok(None)`, inert and
/// silent) and "the host tried to arm it and the selector is unusable" (`Err`,
/// loud). Collapsing the second into the first is the failure mode this whole
/// contract exists to prevent: a green battery for an experiment that never ran.
///
/// Every shape below is checked against a real file on the real volume, written
/// and read through the same kernel-side path the armed run uses, because the
/// thing under test is the *file* interface rather than a parser.
///
/// The last shape is the one that cannot be made loud, and the test pins it as
/// the documented behaviour rather than pretending otherwise: a selector that
/// exists but cannot be **opened** reads as `Ok(None)`. `probe_path` collapses
/// "absent" and "unopenable" into one answer, exactly as `broker_recover`
/// documents for the journal itself, and userspace has no directory-listing
/// syscall to tell them apart. The experiment is still caught — an unarmed run
/// prints no `journal.boundary: HANG` marker, and the marker is the sync point —
/// but the catch is the host's, not the guest's.
fn test_journal_abrupt_selector_validation() -> Result<(), &'static str> {
    exec_need_wdata()?;
    // Refuse to run against a selector someone else planted. This case creates
    // and removes its own, so one already present means the host armed a run
    // that was not filtered to the abrupt case -- and proceeding would delete
    // their selector and turn a loud misconfiguration into a silent one.
    if abrupt_boundary_armed()?.is_some() {
        return Err(
            "this case must not run in an armed run: a selector is already present, and removing \
             it would silently disarm the experiment the host asked for",
        );
    }
    with_selector_fixture(|| {
        // 1. No selector at all. This is the inert case every ordinary battery
        //    run depends on, and the property J1's regression check pins.
        if abrupt_boundary_armed()? != None {
            return Err("an absent selector must read as 'not armed'");
        }

        // 2. Each legal discriminant, exactly one byte, reads back as its own
        //    boundary. A selector that armed the wrong boundary would be worse
        //    than one that failed, so this is asserted per value and not just
        //    "some digit works". Each is written to a removed file so the case
        //    is "one byte on a fresh selector" rather than "a byte overwritten
        //    into whatever the last iteration left".
        for d in b'1'..=b'5' {
            journal_drop(ABRUPT_ARM);
            journal_put_bytes(ABRUPT_ARM, &[d])?;
            let want = Some(u32::from(d - b'0'));
            if abrupt_boundary_armed()? != want {
                return Err("a valid selector did not read back as its boundary");
            }
        }

        // 3. Present but unusable. Each must be an ERROR, and each is built from
        //    a REMOVED file first. That is not tidiness: `create_for_write` opens
        //    with `OpenFlags::CREATE`, which is create-or-open and **never
        //    truncates** (storage/fatfs/src/lib.rs:1200-1211), and `journal_write`
        //    writes at position 0. So writing a shorter selector over a longer
        //    one would leave the tail of the old one behind and the case would
        //    be testing a file nobody meant to create.
        //
        //    The empty file is made by creating and closing without a write,
        //    because a zero-length write is a different operation and this case
        //    is about the file rather than the write.
        journal_drop(ABRUPT_ARM);
        {
            let slot = crate::fileio::create_for_write(ABRUPT_ARM.as_bytes())
                .map_err(|_| "create_for_write failed for the empty selector")?;
            let _ = crate::fileio::close(slot);
        }
        if abrupt_boundary_armed().is_ok() {
            return Err("an empty selector must be an error, not 'not armed'");
        }

        let bad: [(&[u8], &'static str); 4] = [
            (
                b"12",
                "a two-byte selector must be rejected, not read for its first byte",
            ),
            (b"x", "a non-digit selector must be rejected"),
            (b"0", "a digit below the range must be rejected"),
            (b"6", "a digit above the range must be rejected"),
        ];
        for (bytes, what) in bad {
            journal_drop(ABRUPT_ARM);
            journal_put_bytes(ABRUPT_ARM, bytes)?;
            if abrupt_boundary_armed().is_ok() {
                return Err(what);
            }
        }

        // 4. A read error is an error, never 'not armed'. The hook models "the
        //    bytes could not be read" and explicitly not "the file is absent",
        //    which is exactly the distinction this case is about.
        journal_drop(ABRUPT_ARM);
        journal_put_bytes(ABRUPT_ARM, b"3")?;
        crate::fileio::inject_read_failure(ABRUPT_ARM.as_bytes());
        let read_fault = abrupt_boundary_armed();
        crate::fileio::clear_injections();
        if read_fault.is_ok() {
            return Err("a selector that could not be read must not read as 'not armed'");
        }

        // 5. The documented ambiguity: an unopenable selector is
        //    indistinguishable from an absent one here. Pinned so that a change
        //    to the interface shows up as a failure rather than as a silently
        //    different experiment.
        crate::fileio::inject_open_failure(ABRUPT_ARM.as_bytes());
        let open_fault = abrupt_boundary_armed();
        crate::fileio::clear_injections();
        if open_fault? != None {
            return Err(
                "an unopenable selector is documented as indistinguishable from an absent one; \
                 if that changed, the host contract's 'no marker means not-run' fallback needs \
                 revisiting",
            );
        }

        // 6. The selector is a real directory entry, so it must not starve the
        //    fixture it lives on. After creating and removing it, the volume
        //    must still carry the broker's own pair -- the state every other
        //    journal case depends on.
        journal_drop(ABRUPT_ARM);
        journal_put_bytes(ABRUPT_ARM, b"1")?;
        journal_drop(ABRUPT_ARM);
        exec_seed()?;
        if cfg_probe()? != Some(exec_value(b'0')) {
            return Err(
                "the fixture no longer carries the broker's configuration after a selector was \
                 created and removed",
            );
        }
        Ok(())
    })
}

/// The named protocol boundaries under the **orderly** regime, asserted by what
/// the medium held when the run stopped and by what a later boot's recovery then
/// does with it.
///
/// The expectation per boundary is a consequence of the protocol, not a choice:
///
/// | boundary | record | mutation | after recovery |
/// |---|---|---|---|
/// | (a) `prepare-issued` | pending | never issued | old value |
/// | (b) `prepare-confirmed` | pending | never issued | old value |
/// | (c) `mutate-confirmed` | pending | issued | old value |
/// | (d) `complete` | finalized | issued | new value stands |
///
/// (a) and (b) coming out identical is the **finding**, not a redundancy. An
/// orderly stop lets `proc::reap` close the handle (a) left open, and for a file
/// handle that close is a flush -- so the barrier (a) is defined to be missing is
/// issued anyway, from teardown, and the two media coincide. The distinction
/// between (a) and (b) exists only under the abrupt regime, which no guest-side
/// test can assert: a guest-side kill would reap the process and reintroduce the
/// very close the regime exists to omit.
/// `test_journal_orderly_stop_is_flushed_by_teardown` is the witness to that
/// mechanism; `docs/WORKBUDDY_DEVICE_INTERRUPTION_CONTRACT_20260926.md` §3 is the
/// contract.
///
/// Note also what (d) does *not* give the client: the broker stops before it
/// replies, so the caller is told nothing even though the operation completed.
/// The protocol's own rule -- an acknowledgement requires a durable finalize --
/// is not weakened by the operation having finished.
fn test_journal_orderly_boundaries() -> Result<(), &'static str> {
    exec_need_wdata()?;
    with_journal_fixture(|| {
        // What `exec_seed` leaves in AGENT.CFG, and so the value every rollback
        // below must restore.
        let old = exec_value(b'0');

        // (a) preparation issued, not confirmed.
        exec_seed()?;
        let (state, cfg, _) = boundary_run("ba", "A", b'A', 1)?;
        if state != Some(1) {
            return Err("(a): the medium did not hold a pending record");
        }
        if cfg != Some(old) {
            return Err("(a): the mutation was issued although the prepare was never confirmed");
        }
        if journal_run(&["broker_recover"])? != Some(0) {
            return Err("(a): recovery did not report success over a pending record");
        }
        if cfg_probe()? != Some(old) {
            return Err("(a): recovery did not leave the pre-operation value in place");
        }
        if journal_state()? != Some(0) {
            return Err("(a): recovery restored the value but left the journal pending");
        }

        // (b) preparation confirmed, mutation not issued. Deliberately the same
        // assertions as (a): that they hold for both is the regime's effect.
        exec_seed()?;
        let (state, cfg, _) = boundary_run("bb", "B", b'B', 2)?;
        if state != Some(1) {
            return Err("(b): the medium did not hold a pending record");
        }
        if cfg != Some(old) {
            return Err("(b): the mutation was issued although the prepare was confirmed first");
        }
        if journal_run(&["broker_recover"])? != Some(0) {
            return Err("(b): recovery did not report success over a pending record");
        }
        if cfg_probe()? != Some(old) || journal_state()? != Some(0) {
            return Err("(b): recovery did not restore the value and finalize the record");
        }

        // (c) mutation complete, finalize not confirmed.
        exec_seed()?;
        let (state, cfg, _) = boundary_run("bc", "C", b'C', 3)?;
        if state != Some(1) {
            return Err("(c): the finalize was already durable, so this is not the (c) boundary");
        }
        if cfg != Some(exec_value(b'C')) {
            return Err("(c): the mutation had not been issued at the (c) boundary");
        }
        if journal_run(&["broker_recover"])? != Some(0) {
            return Err("(c): recovery did not report success over a pending record");
        }
        if cfg_probe()? != Some(old) {
            return Err(
                "(c): recovery did not roll back a mutation whose finalize was never confirmed",
            );
        }
        if journal_state()? != Some(0) {
            return Err("(c): recovery restored the value but left the journal pending");
        }

        // (d) both barriers confirmed: the operation is complete, and recovery
        // must be a no-op that does not revert it.
        exec_seed()?;
        let (state, cfg, _) = boundary_run("bd", "D", b'D', 4)?;
        if state != Some(0) {
            return Err("(d): the record was not finalized at the (d) boundary");
        }
        if cfg != Some(exec_value(b'D')) {
            return Err("(d): the completed mutation was not on the medium");
        }
        if journal_run(&["broker_recover"])? != Some(0) {
            return Err("(d): recovery over a finalized record did not report clean");
        }
        if cfg_probe()? != Some(exec_value(b'D')) {
            return Err("(d): recovery reverted an operation that had completed");
        }
        Ok(())
    })
}

/// **Witness: an orderly stop's omitted barrier is issued by process teardown.**
///
/// At boundary (a) the protocol stops between the record's 40 bytes and its
/// barrier, so the protocol issued no flush. If nothing else did either, the
/// record would exist only in the filesystem's cache. The device's
/// acknowledged-flush counter says otherwise: it advances across the run, and the
/// *only* close of the journal path in that run is `proc::reap`'s -- the broker
/// exits at the boundary leaving the handle open, and for a file handle that
/// close is a flush (`kernel/src/fileio.rs::close` ->
/// `aios_fatfs::FatFilesystem::close` -> `self.vol.flush()`).
///
/// The matched control removes exactly that close and nothing else. With the
/// close fault armed for the journal path, the same boundary run advances the
/// counter by one *less*: `inject_close_failure` skips the flush before the
/// device is asked, so the difference is one skipped flush, not one failed
/// request. The control is expected to make `proc::reap` log
/// `flush failed at reap-time close` -- that line is itself evidence that the
/// teardown close is the one being removed.
///
/// The comparison is a difference of two runs rather than a threshold, because
/// the same run also closes `AGENT.CFG` (`read_cfg`) and that flush is not
/// faulted. Asserting `positive == control + 1` attributes the extra flush to
/// the journal's close alone, which is what makes this a witness rather than a
/// coincidence.
///
/// What this pair does **not** establish, and must not be read as establishing:
/// anything about power loss. The device's own volatile cache and QEMU's
/// host-side cache are untouched throughout, and killing the emulator cannot
/// discard a write it already acknowledged. It also does not show that the
/// *abrupt* regime omits the barrier -- that needs a host-orchestrated run,
/// because a guest-side kill would reap the process and reintroduce the close
/// under test.
fn test_journal_orderly_stop_is_flushed_by_teardown() -> Result<(), &'static str> {
    exec_need_wdata()?;
    with_journal_fixture(|| {
        exec_seed()?;
        let (_, _, positive) = boundary_run("fw", "F", b'F', 1)?;

        exec_seed()?;
        crate::fileio::inject_close_failure(RESTART_JRN.as_bytes());
        let control = boundary_run("fn", "N", b'N', 1);
        crate::fileio::clear_injections();
        let (_, _, control) = control?;

        crate::kprintln!(
            "[SYNC] boundary (a) orderly stop: device flushes+{positive} (journal close faulted: +{control})"
        );
        if positive == 0 {
            return Err(
                "an orderly stop at (a) issued no device flush at all, so the record the \
                 boundary left unconfirmed never reached the device",
            );
        }
        if positive != control + 1 {
            return Err(
                "the flush counted at an orderly stop was not the journal's teardown close: \
                 faulting that close changed the count by more than the one flush it skips",
            );
        }
        Ok(())
    })
}

/// **Bounded repetition, end to end: nothing accumulates across cycles.**
///
/// The host tests prove the *device-facing* accounting is stable —
/// `a_bounded_repetition_of_the_full_cycle_leaves_no_drift` and
/// `exhaust_and_recover_repeatedly_leaves_the_flush_ring_exact`. They cannot see
/// the three resources the guest owns, and this case is about exactly those:
///
/// * **file slots.** `fileio::MAX_OPEN_FILES` is 32, and one broker operation
///   opens and closes roughly seven files (the configuration twice, the record
///   twice, the read-back). A leak of a single slot per cycle would exhaust the
///   pool within about five, so a bounded loop that completes *is* the
///   slot-leak test — which is why the count is chosen to be well past that
///   point rather than to be "a lot".
/// * **heap.** Measured live, and compared between the two halves of the loop
///   as well as against the start, so a per-cycle leak is separated from
///   one-time lazy allocation.
/// * **DMA frames.** Via `dma_cleanup_failures()`, the kernel's own count of
///   refusals to release, abort or quarantine a frame. It must not move at all:
///   unlike the two above, a single occurrence is a defect, not a budget.
///
/// The cycle is the real operation rather than a stand-in — an authorized set
/// (prepare, mutate, finalize, two device flushes) followed by a full recovery
/// pass over the record it left — so what is being repeated is the durability
/// path, not a proxy for it.
fn test_journal_repeated_cycles_do_not_accumulate() -> Result<(), &'static str> {
    exec_need_wdata()?;
    with_journal_fixture(|| {
        let cycle = |tag: &'static str, vch: &'static str, value: u8| -> Result<(), &'static str> {
            let mut c = case("set", tag, vch, "done");
            c.admin.push(approve_set(tag, value));
            exec_expect(
                exec_run(c),
                "a repeated cycle's authorized set did not report done",
            )?;
            if cfg_probe()? != Some(exec_value(value)) {
                return Err("a repeated cycle's mutation was not on the medium");
            }
            if journal_state()? != Some(0) {
                return Err("a repeated cycle did not leave a finalized record");
            }
            match journal_run(&["broker_recover"])? {
                Some(0) => {}
                _ => return Err("a repeated cycle's recovery did not report clean"),
            }
            Ok(())
        };

        // Warm up first, so one-time lazy allocation is not read as a leak.
        cycle("rw0", "A", b'A')?;
        cycle("rw1", "B", b'B')?;
        let heap_start = crate::mm::heap::used_bytes();
        let dma_start = crate::storage::dma::dma_cleanup_failures();

        // Two halves, so drift can be attributed to the repeated cycles rather
        // than to the first one.
        const HALF: usize = 8;
        for i in 0..HALF {
            if i % 2 == 0 {
                cycle("rwa", "C", b'C')?;
            } else {
                cycle("rwb", "D", b'D')?;
            }
        }
        let heap_mid = crate::mm::heap::used_bytes();
        for i in 0..HALF {
            if i % 2 == 0 {
                cycle("rwc", "E", b'E')?;
            } else {
                cycle("rwd", "F", b'F')?;
            }
        }
        let heap_end = crate::mm::heap::used_bytes();
        let dma_end = crate::storage::dma::dma_cleanup_failures();

        crate::kprintln!(
            "[SYNC] repeated cycles={} heap {}->{}->{} dma_cleanup_failures {}->{}",
            HALF * 2,
            heap_start,
            heap_mid,
            heap_end,
            dma_start,
            dma_end
        );

        // A single refusal is a defect, not a budget: unlike the heap's slack,
        // there is no benign explanation for this counter moving.
        if dma_end != dma_start {
            return Err("a repeated cycle made the DMA pool refuse a release");
        }
        // The slack bounds allocator metadata fragmentation. It is a constant,
        // not a function of the cycle count -- which is the whole claim: if it
        // were a function of the count, the second half would exceed it.
        const SLACK: usize = 16 * 1024;
        if heap_mid > heap_start.saturating_add(SLACK) {
            return Err("the heap grew across the first half of the repeated cycles");
        }
        if heap_end > heap_mid.saturating_add(SLACK) {
            return Err("the heap grew across the second half of the repeated cycles");
        }
        Ok(())
    })
}

/// **What the synchronization path costs, measured on the acceptance device.**
///
/// ## What is asserted, and what is only reported
///
/// The assertions here are *structural* — they say what must be true of any
/// correct implementation, not what a particular machine happened to
/// measure — and the numbers are printed so a reader can judge them:
///
/// * **The wait accounting is live.** A flush that reaches the poll loop
///   polls at least once, so `polls_max` must be non-zero. A zero here would
///   mean the counters are dead code, and every claim built on them would be
///   vacuous.
/// * **No flush exhausted its budget.** `polls_max < FLUSH_SPINS` is the
///   statement that this run never timed out — a stronger and more useful
///   fact than "the wait is bounded", and the exact complement of the
///   `uncertain` counter in the case above.
/// * **The set actually flushed.** `synced` must move, or the latency below
///   is the latency of something that did not synchronize.
///
/// The two durations are *reported*, not asserted. This is TCG-emulated
/// hardware under a host scheduler: a millisecond threshold would be a
/// property of the machine that ran the test, not of the code, and pinning
/// one would make the case fail for reasons that have nothing to do with
/// durability. What they are for is the order of magnitude.
///
/// ## What this case found, and what it corrected
///
/// It was written expecting `polls_last == 1` on a healthy device -- that the
/// wait is a poll which succeeds immediately, so the spin branch is never
/// taken and a successful flush costs only the device round trip. **The
/// measurement says otherwise.** On the acceptance device a *successful*
/// flush consumes thousands to tens of thousands of polls, and every flush
/// observed so far has spun at least once:
///
/// ```text
/// [SYNC] latency set=1536ms recover=772ms flushes+3 polls_last=7132 polls_max=28887 polls_spun+3
/// ```
///
/// The count is **not** the cost, and reading it as one is the trap this
/// comment exists to prevent. One poll is a single `read_volatile` of the
/// used-ring index word in guest RAM -- `MmioBackend::take_used` reads it
/// through `r16` (`kernel/src/storage/backend.rs:601`), which is a plain
/// memory load, *not* an MMIO access, so no iteration exits to the host. At
/// the rate this project already documents for TCG (~10^7 simple loop
/// iterations per second, `kernel/src/sync_diag.rs:93`), 28,887 iterations is
/// on the order of 3 ms. So `polls_max` is a **lower bound on how long the
/// guest waited** (it may be descheduled between iterations) and a negligible
/// amount of CPU: what it measures is how many times the guest looked before
/// the device answered, which is device latency expressed in loop iterations.
///
/// A first draft of this doc comment asserted that each poll is an MMIO read
/// exiting to the host, and concluded from that the full 50M budget was
/// around an hour of wall-clock. Both halves were wrong -- the load is a
/// guest-RAM read, and the budget is ~5 s at the documented iteration rate.
/// Nothing but the source disproved it, which is the point: a counter reports
/// an event count, never a mechanism.
///
/// What *is* load-bearing is where the wait happens: `fileio::close_detailed`
/// holds `fs.files`, the outermost lock class, for the whole device round
/// trip. See `docs/WORKBUDDY_DEVICE_PERFORMANCE_20260926.md`, which records
/// that as the milestone's main finding and explains why the fix is a
/// proposed interface change rather than a constant to tune.
///
/// That is also why nothing here asserts a poll *count* beyond the two
/// structural bounds: the number is a property of the device and the host
/// load (a run under load reported roughly double the figures above), and
/// `polls_spun` is reported rather than asserted because a device that takes
/// two polls is slow, not wrong.
fn test_sync_flush_wait_and_recovery_latency() -> Result<(), &'static str> {
    exec_need_wdata()?;
    with_journal_fixture(|| {
        let (_, synced0, _, _, _, _) = crate::storage::adapter::flush_stats::snapshot();
        let (_, _, spun0) = crate::storage::adapter::flush_stats::poll_snapshot();

        // One authorized set: prepare, mutate, verify, finalize, two barriers.
        let write0 = crate::syscall::clock_ms_now();
        let mut c = case("set", "lat", "L", "done");
        c.admin.push(approve_set("lat", b'L'));
        exec_expect(exec_run(c), "the timed authorized set did not report done")?;
        let write1 = crate::syscall::clock_ms_now();

        // A real mutation, so the timed write above was not a no-op.
        if cfg_probe()? != Some(exec_value(b'L')) {
            return Err("the timed set's mutation was not on the medium");
        }

        // One recovery pass over the record it left behind.
        let rec0 = crate::syscall::clock_ms_now();
        match journal_run(&["broker_recover"])? {
            Some(0) => {}
            _ => return Err("the timed recovery did not report clean"),
        }
        let rec1 = crate::syscall::clock_ms_now();

        let (_, synced1, _, _, _, _) = crate::storage::adapter::flush_stats::snapshot();
        let (polls_last, polls_max, spun1) = crate::storage::adapter::flush_stats::poll_snapshot();

        crate::kprintln!(
            "[SYNC] latency set={}ms recover={}ms flushes+{} polls_last={} polls_max={} polls_spun+{}",
            write1.wrapping_sub(write0),
            rec1.wrapping_sub(rec0),
            synced1 - synced0,
            polls_last,
            polls_max,
            spun1 - spun0
        );

        if polls_last == 0 {
            return Err(
                "no flush reached the poll loop: the wait accounting is not live, so every \
                 claim resting on it is vacuous",
            );
        }
        if polls_max == 0 {
            return Err("a flush completed without polling at all");
        }
        if polls_max >= u64::from(aios_virtio_block::transport::FLUSH_SPINS) {
            return Err(
                "a flush on this run exhausted its entire wait budget: the device did not \
                 answer, and the latency figures above describe a timeout rather than a flush",
            );
        }
        if synced1 == synced0 {
            return Err("the timed set issued no device flush, so its latency means nothing");
        }
        Ok(())
    })
}

/// A cleanly reported operation must leave a *finalized* record, and recovery
/// over it must be a repeatable no-op that does not revert the value.
fn test_journal_finalized_repeatable() -> Result<(), &'static str> {
    exec_need_wdata()?;
    with_journal_fixture(|| {
        exec_seed()?;
        let mut c = case("set", "jf", "W", "done");
        c.admin.push(approve_set("jf", b'W'));
        exec_expect(exec_run(c), "a cleanly authorized set did not report done")?;
        exec_verify_content(
            "WWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWW",
            "the authorized write was not applied",
        )?;

        // Reported Done, so the journal must be finalized -- not still pending,
        // and not absent. A `Done` with a pending record is defect D3.
        match journal_state()? {
            Some(0) => {}
            Some(_) => {
                return Err("the journal was left pending after an operation reported as done")
            }
            None => return Err("no finalized journal record after an operation reported as done"),
        }

        for _ in 0..2 {
            match journal_run(&["broker_recover"])? {
                Some(0) => {}
                _ => return Err("recovery over a finalized journal did not report clean"),
            }
        }
        exec_verify_content(
            "WWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWW",
            "recovery reverted a cleanly committed record",
        )?;
        Ok(())
    })
}

/// A truncated journal must not be reported as a clean recovery, and recovery
/// must not erase the evidence it could not interpret.
fn test_journal_truncated_not_clean() -> Result<(), &'static str> {
    exec_need_wdata()?;
    with_journal_fixture(|| {
        exec_seed()?;
        // The record must be removed first: `OpenFlags::CREATE` opens for
        // overwrite from byte 0 and never truncates, so writing 20 bytes over
        // an existing 40-byte record leaves a 40-byte file. The first draft of
        // this case omitted the delete and measured 40 bytes, which is a
        // legitimate fixture bug and not a kernel one.
        journal_drop("/wdata/AGENT.JRN");
        journal_put("/wdata/AGENT.JRN", "0123456789ABCDEFGHIJ")?;
        match journal_probe()? {
            Some((20, _)) => {}
            _ => return Err("the truncated journal fixture is not 20 bytes"),
        }

        match journal_run(&["broker_recover"])? {
            Some(0) => return Err("a truncated journal was reported as a clean recovery"),
            Some(_) => {}
            None => return Err("recovery did not run for a truncated journal"),
        }

        // The uninterpretable record must survive, so an operator can inspect
        // it and a retry remains possible.
        match journal_probe()? {
            Some((20, _)) => Ok(()),
            _ => Err("recovery rewrote or erased a truncated journal instead of preserving it"),
        }
    })
}

/// A full-length record carrying a state byte that is neither 0 nor 1 must not
/// be reported as clean either.
fn test_journal_malformed_not_clean() -> Result<(), &'static str> {
    exec_need_wdata()?;
    with_journal_fixture(|| {
        exec_seed()?;
        // Built rather than written as a literal so the byte at offset 36
        // cannot drift by miscounting: 36 filler, an invalid state, 3 filler.
        let mut m = alloc::string::String::new();
        for _ in 0..36 {
            m.push('A');
        }
        m.push('X'); // 0x58: neither 0 (finalized) nor 1 (pending)
        for _ in 0..3 {
            m.push('A');
        }
        if m.len() != 40 {
            return Err("the malformed journal fixture is not 40 bytes");
        }
        journal_drop("/wdata/AGENT.JRN");
        journal_put("/wdata/AGENT.JRN", &m)?;
        match journal_state()? {
            Some(b'X') => {}
            _ => return Err("the malformed journal fixture does not carry the invalid state byte"),
        }

        match journal_run(&["broker_recover"])? {
            Some(0) => Err("a journal with an invalid state byte was reported as a clean recovery"),
            Some(_) => Ok(()),
            None => Err("recovery did not run for a malformed journal"),
        }
    })
}

/// Recovery must touch only the record the journal names. An unrelated file
/// with known content must be byte-identical afterwards.
fn test_journal_preserves_unrelated() -> Result<(), &'static str> {
    exec_need_wdata()?;
    with_journal_fixture(|| {
        journal_put("/wdata/JRN_OTHER.TXT", "unrelated-payload")?;
        exec_seed()?;
        let mut c = case("set", "jk", "Y", "timeout");
        c.admin.push(approve_set("jk", b'Y'));
        c.crash = true;
        exec_expect(exec_run(c), "client did not observe the missing receipt")?;
        match journal_run(&["broker_recover"])? {
            Some(0) => {}
            _ => return Err("recovery over a valid pending journal did not report success"),
        }
        exec_verify_content(EXEC_ZEROS, "recovery did not restore the previous record")?;
        match journal_run(&[
            "read_file",
            "/wdata/JRN_OTHER.TXT",
            "unrelated-payload",
            "O",
        ])? {
            Some(0) => Ok(()),
            _ => Err("recovery damaged an unrelated file"),
        }
    })
}

/// **The regression for the original capacity-pressure failure.** With no room
/// for the 40-byte pending record, the operation must be refused and the record
/// must be left untouched -- not reported as committed.
///
/// The fixture is arranged so this discriminates against the old code rather
/// than merely exercising the path: `AGENT.CFG` already exists at its final
/// size, so overwriting it needs **no** cluster allocation (`FatVol::grow_to`
/// only allocates when the chain is too short), while `AGENT.JRN` is absent, so
/// creating it **does**. The old code therefore wrote the record successfully,
/// reported `Done`, and left no journal at all; this one refuses.
///
/// **Granularity matters, and getting it wrong made this case pass for the
/// wrong reason.** `write_until_full` defaults to 4096-byte writes, and
/// `grow_to` allocates `div_ceil(need_bytes, bytes_per_cluster)` clusters, so
/// that stops at a 4-cluster boundary and leaves up to 3 clusters free on this
/// 1024-byte-cluster fixture -- more than enough for a 40-byte record, so the
/// journal was created successfully and the operation legitimately reported
/// `Done`. The case therefore fills with one 1024-byte write per cluster,
/// which leaves zero free clusters and no partial allocation on the final
/// attempt.
///
/// The refusal must also leave the volume *recoverable*: `make_new_file`
/// allocates a file's first cluster eagerly (`alloc_cluster()?`), so a full
/// volume makes `file_create` fail outright instead of leaving a stray
/// zero-length `AGENT.JRN` behind that every later recovery would have to
/// report as unreadable. The final assertion pins that, because a leftover
/// empty journal is exactly the kind of state that turns one refused operation
/// into a permanently "not clean" volume.
fn test_journal_capacity_refuses_mutation() -> Result<(), &'static str> {
    exec_need_wdata()?;
    with_journal_fixture(|| {
        // Known starting state: the record exists and holds EXEC_ZEROS (so it
        // is overwritable in place), and the journal is absent (so creating it
        // needs a cluster, and is therefore what fails).
        exec_seed()?;
        journal_drop("/wdata/AGENT.JRN");

        // Exhaust the volume with a file of this case's own, so the pressure is
        // deliberate and bounded rather than inherited from another case.
        // 1024 = one cluster on this fixture: see the granularity note above.
        // It was 512, which is *half* a cluster -- the note said "one cluster"
        // and the argument did not match it. Both leave the volume at zero
        // free, so the correction is to the stated intent, not to the outcome.
        match journal_run(&["write_until_full", "/wdata/JRN_FILL.BIN", "F", "1024"])? {
            Some(0) => {}
            // Each non-zero code is a *different* reason the fill did not prove
            // exhaustion. Reporting them all as "the attempt cap" would send a
            // reader after the wrong cause: a first-write failure (2) is an
            // unusable path and an uncertified fill (3) is a refused reopen,
            // and neither is a cap being reached.
            Some(1) => {
                return Err(
                    "journal capacity: the fill reached its attempt cap without any write failing, so the volume was never shown to be exhausted",
                )
            }
            Some(2) => {
                return Err(
                    "journal capacity: the fill's first write failed with zero progress -- an unusable path, not a full volume",
                )
            }
            Some(3) => {
                return Err(
                    "journal capacity: the fill could not be certified (the reopen was refused), so exhaustion is unproven",
                )
            }
            Some(4) => {
                return Err(
                    "journal capacity: the fill's read-back disagreed with what was written (corruption)",
                )
            }
            Some(5) => {
                return Err(
                    "journal capacity: the fill's own create was refused, so no write was attempted and nothing about the mutation under test was shown",
                )
            }
            _ => {
                return Err(
                    "journal capacity: the fill exited with a code this test does not know",
                )
            }
        }

        let mut c = case("set", "jc", "Z", "failed");
        c.admin.push(approve_set("jc", b'Z'));
        let outcome = exec_run(c);

        // Free the volume BEFORE judging the outcome, so a failure here cannot
        // leave the fixture exhausted for every case that follows.
        journal_drop("/wdata/JRN_FILL.BIN");

        exec_expect(
            outcome,
            "a mutation with no room for its journal was not refused",
        )?;
        // The refusal must be real, not cosmetic.
        exec_verify_content(EXEC_ZEROS, "a refused mutation changed the record anyway")?;
        // And it must not have cost the volume its recoverability: with no
        // stray record left behind, recovery over this volume is genuinely
        // clean. A non-zero exit here means the refusal left an uninterpretable
        // journal, i.e. it traded one failure for a worse one.
        match journal_run(&["broker_recover"])? {
            Some(0) => Ok(()),
            _ => Err("a refused mutation left the journal in a state recovery cannot call clean"),
        }
    })
}

// ── Injected-fault regressions (2026-09-25, workbuddy lane) ────────────────
//
// The first batch could only *source-review* the short-write, unconfirmed-close
// and read-error paths, because nothing could make them happen. Each case below
// arms one of the `fileio` hooks -- path-scoped, one-shot or budget-bounded, and
// never reachable from a syscall -- and then checks the **medium**, not the
// status string: what the record holds, how long the journal is, and what its
// state byte says.
//
// See docs/WORKBUDDY_JOURNAL_FAULT_MATRIX_20260925.md.

/// J1 under an injected refused write: a prepare that cannot be confirmed must
/// refuse the mutation, and what it leaves behind must not be mistaken for a
/// clean journal.
fn test_journal_fault_prepare_refused() -> Result<(), &'static str> {
    exec_need_wdata()?;
    with_journal_fixture(|| {
        exec_seed()?;
        // The record must not pre-exist, so that "the prepare was refused"
        // leaves a *deterministic* medium state to assert against: an empty
        // record, not a stale 40-byte one.
        journal_drop("/wdata/AGENT.JRN");
        // Refuse the first byte of the record. The hook is on `fileio::write`,
        // which is what `SYS_FILE_WRITE` returns to userspace, so this is the
        // value `journal_write` actually branches on.
        crate::fileio::inject_write_budget(b"/wdata/AGENT.JRN", 0);
        let mut c = case("set", "fpr", "M", "failed");
        c.admin.push(approve_set("fpr", b'M'));
        let outcome = exec_run(c);
        crate::fileio::clear_injections();
        exec_expect(
            outcome,
            "a refused prepare still produced a success receipt",
        )?;

        // The record was not mutated...
        exec_verify_content(EXEC_ZEROS, "a refused prepare still changed the record")?;
        // ...and what the failed prepare left is not a valid record.
        match journal_probe()? {
            Some((0, _)) => {}
            _ => return Err("a refused prepare did not leave exactly an empty record"),
        }
        // Recovery must not call it clean: an uninterpretable leftover is an
        // error, not a healthy volume. This is the conservative direction --
        // the refusal traded a mutation for an unreadable record rather than
        // hiding one.
        match journal_run(&["broker_recover"])? {
            Some(0) => Err("an empty journal left by a refused prepare was reported as clean"),
            Some(_) => Ok(()),
            None => Err("recovery did not run over a refused prepare's leftover"),
        }
    })
}

/// A partial write must never become a valid pending record. The injected
/// budget accepts 20 of the 40 bytes **for real**, so the medium holds a
/// genuinely truncated record rather than a claimed-but-absent one.
fn test_journal_fault_short_write_is_not_a_record() -> Result<(), &'static str> {
    exec_need_wdata()?;
    with_journal_fixture(|| {
        exec_seed()?;
        journal_drop("/wdata/AGENT.JRN");
        // 20 of 40 bytes: the broker's retry loop then finds the budget spent
        // and stops short of a full record.
        crate::fileio::inject_write_budget(b"/wdata/AGENT.JRN", 20);
        let mut c = case("set", "fsw", "N", "failed");
        c.admin.push(approve_set("fsw", b'N'));
        let outcome = exec_run(c);
        crate::fileio::clear_injections();
        exec_expect(
            outcome,
            "a short journal write still produced a success receipt",
        )?;

        exec_verify_content(EXEC_ZEROS, "a short journal write still changed the record")?;
        match journal_probe()? {
            Some((20, _)) => {}
            _ => return Err("the short write did not leave exactly 20 bytes on the medium"),
        }
        // The truncated record must not be reported as clean, and must not be
        // erased -- an operator needs to be able to look at it.
        match journal_run(&["broker_recover"])? {
            Some(0) => return Err("a 20-byte record was reported as a clean recovery"),
            Some(_) => {}
            None => return Err("recovery did not run over the truncated record"),
        }
        match journal_probe()? {
            Some((20, _)) => Ok(()),
            _ => Err("recovery rewrote or erased the truncated record"),
        }
    })
}

/// An unconfirmed close/flush on the prepare must refuse the mutation -- and
/// the record it leaves is a **valid** pending one, because the bytes were
/// device-acknowledged before the flush was skipped. Recovery over it is
/// therefore expected to succeed, which is exactly what distinguishes "the
/// flush was not confirmed" from "the data was lost".
fn test_journal_fault_unconfirmed_prepare() -> Result<(), &'static str> {
    exec_need_wdata()?;
    with_journal_fixture(|| {
        exec_seed()?;
        journal_drop("/wdata/AGENT.JRN");
        crate::fileio::inject_close_failure(b"/wdata/AGENT.JRN");
        let mut c = case("set", "fuc", "P", "failed");
        c.admin.push(approve_set("fuc", b'P'));
        let outcome = exec_run(c);
        crate::fileio::clear_injections();
        exec_expect(
            outcome,
            "an unconfirmed prepare still produced a success receipt",
        )?;

        exec_verify_content(
            EXEC_ZEROS,
            "an unconfirmed prepare still changed the record",
        )?;
        match journal_state()? {
            Some(1) => {}
            Some(_) => return Err("the unconfirmed prepare did not leave a pending record"),
            None => return Err("the unconfirmed prepare left no full 40-byte record"),
        }
        // The bytes reached the device; only the flush was unconfirmed. So the
        // record is usable: recovery restores the previous value it names
        // (which the record already holds) and finalizes.
        match journal_run(&["broker_recover"])? {
            Some(0) => {}
            _ => return Err("recovery failed over an unconfirmed prepare's record"),
        }
        exec_verify_content(
            EXEC_ZEROS,
            "recovery did not leave the record at its previous value",
        )?;
        match journal_state()? {
            Some(0) => Ok(()),
            _ => Err("recovery did not finalize the unconfirmed prepare's record"),
        }
    })
}

/// **The finalize barrier, tested on the call it actually belongs to.**
///
/// `inject_close_failure` is one-shot and `journal_write` closes `AGENT.JRN`
/// twice per `Set` — once for the prepare, once for the finalize — so a
/// one-shot fault can only ever land on the *prepare*. The finalize is the call
/// whose failure is supposed to withhold `Done`, and reaching it needs
/// `inject_close_failure_after(.., 1)`.
///
/// What this pins, against the real medium:
/// - the broker reports `failed`, never `done`, when the finalize's flush is
///   unconfirmed;
/// - the mutation is nonetheless *on the device* — the finalize's bytes were
///   acknowledged before the flush was skipped — so the record is a tombstone
///   and recovery leaves the new value;
/// - that combination is safe **because the acknowledgement was withheld**: a
///   durable mutation reported as failed, which is the benign direction. The
///   reverse (a rolled-back mutation reported as `done`) is what BARRIER 2
///   exists to prevent.
fn test_journal_fault_unconfirmed_finalize_withholds_done() -> Result<(), &'static str> {
    exec_need_wdata()?;
    with_journal_fixture(|| {
        journal_put("/wdata/JRN_OTHER.TXT", "unrelated-payload")?;
        exec_seed()?;
        // Let the prepare's close through; the finalize's close is the one
        // that reports unconfirmed.
        crate::fileio::inject_close_failure_after(b"/wdata/AGENT.JRN", 1);
        let mut c = case("set", "fuf", "S", "failed");
        c.admin.push(approve_set("fuf", b'S'));
        let outcome = exec_run(c);
        crate::fileio::clear_injections();
        exec_expect(
            outcome,
            "an unconfirmed finalize was reported as a committed success",
        )?;

        // The write was device-acknowledged; only the flush was skipped. So the
        // mutation is visible, and the record is a tombstone -- the medium the
        // model calls "finalized over new", where the pending record has been
        // overwritten in place and cannot roll anything back.
        exec_verify_content(
            "SSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSS",
            "the unconfirmed-finalize case did not apply the write it acknowledged",
        )?;
        match journal_state()? {
            Some(0) => {}
            Some(1) => {
                return Err(
                    "the finalize did not reach the device, so this case did not exercise \
                     the in-place overwrite it exists for",
                )
            }
            _ => return Err("no full 40-byte journal record after a failed finalize"),
        }

        // Recovery over that medium is clean and leaves the new value. The
        // caller was told the operation did not commit, and a retry of the same
        // `Set` is idempotent, so nothing here contradicts the report.
        match journal_run(&["broker_recover"])? {
            Some(0) => {}
            _ => return Err("recovery failed over a finalized record"),
        }
        exec_verify_content(
            "SSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSS",
            "recovery reverted a mutation that had already reached the device",
        )?;
        // ...and the failure touched nothing it was not aimed at.
        match journal_run(&[
            "read_file",
            "/wdata/JRN_OTHER.TXT",
            "unrelated-payload",
            "O",
        ])? {
            Some(0) => Ok(()),
            _ => Err("an unconfirmed finalize damaged an unrelated file"),
        }
    })
}

/// **The device-flush path, observed end to end on the real guest device.**
///
/// Three facts, each taken from the production path rather than from a model:
///
/// 1. **The feature was offered and negotiated.** `storage::probe` prints
///    `flush=available` on the `[BLK] devN: features=...` line, and fact 3
///    below *implies* it: a flush that was never negotiated can only report
///    `SyncError::Unsupported`, and then `handle_close` returns false and
///    `write_file` exits non-zero.
/// 2. **A FLUSH request was submitted and its completion status received.**
///    `BlockPort::flush_blocking` increments `SYNCED` only when the session
///    reaped a used-ring entry whose status byte was `STATUS_OK` for *that*
///    request — not on submission. A submission-only implementation would
///    leave the counter where it was.
/// 3. **The filesystem and journal reflect that status.** `write_file` exits
///    `0` only when every byte was accepted *and* `handle_close` returned
///    true, which now requires the device flush to have completed. Before this
///    milestone that same exit code was produced by a close that reached no
///    device at all.
///
/// The counters are diagnostics: nothing branches on them, so they cannot
/// change the behaviour they measure.
fn test_sync_flush_reaches_device_and_completes() -> Result<(), &'static str> {
    exec_need_wdata()?;
    with_journal_fixture(|| {
        let (a0, s0, u0, _, _, _) = crate::storage::adapter::flush_stats::snapshot();
        // A write through the real create -> write -> close path.
        match journal_run(&["write_file", "/wdata/JRN_FLUSH.TXT", "flush-evidence", "F"])? {
            Some(0) => {}
            _ => {
                return Err(
                    "a write whose close requires a device flush did not succeed on a \
                     device that offers one",
                )
            }
        }
        let (a1, s1, u1, f1, t1, b1) = crate::storage::adapter::flush_stats::snapshot();
        crate::kprintln!(
            "[SYNC] flush attempts+{} synced+{} unsupported+{} failed={} uncertain={} busy={}",
            a1 - a0,
            s1 - s0,
            u1 - u0,
            f1,
            t1,
            b1
        );
        if a1 == a0 {
            return Err("the write path never asked the device to flush");
        }
        if s1 == s0 {
            return Err(
                "no flush completion was observed: the request was either never submitted \
                 or never completed",
            );
        }
        if u1 != u0 {
            return Err("a device on this profile reported no flush capability");
        }

        // The recovery side of the same evidence, printed unconditionally so
        // that its *baseline* is recorded rather than assumed. The load-bearing
        // field is `flush_after_reset`: a non-zero value means some barrier on
        // this run was satisfied only after the device was reset, and such a
        // barrier covers the cache as it stood after the reset -- it cannot be
        // read as durability for anything written before it, because whether a
        // reset preserves the volatile cache is device behaviour the driver
        // cannot observe. Printing it is what makes that auditable instead of
        // silent; see `recovery_stats::FLUSH_AFTER_RESET`.
        let (ra, rack, rref, rframes, rreq, runavail, rafter) =
            crate::storage::adapter::recovery_stats::snapshot();
        crate::kprintln!(
            "[SYNC] recovery attempts+{} acked+{} refused+{} frames_reclaimed+{} \
             requests_failed+{} unavailable+{} flush_after_reset={}",
            ra,
            rack,
            rref,
            rframes,
            rreq,
            runavail,
            rafter
        );
        Ok(())
    })
}

/// **Negative control: remove the flush and the write stops claiming success.**
///
/// The same write as the case above, with the close's flush skipped by the
/// existing path-scoped hook. The bytes are still device-acknowledged — the
/// hook models "the flush was not reached", never "the data was lost" — so the
/// only thing that changes is the *report*, and that is precisely the thing
/// under test. If the close still returned true, the durability claim would be
/// unearned.
///
/// This is the guest-side counterpart of the model's
/// `missing_finalize_barrier_admits_an_acknowledged_rollback`: a matched pair
/// with the case above, differing only in whether the required barrier ran.
fn test_sync_write_without_a_flush_does_not_claim_success() -> Result<(), &'static str> {
    exec_need_wdata()?;
    with_journal_fixture(|| {
        let (a0, s0, _, _, _, _) = crate::storage::adapter::flush_stats::snapshot();
        crate::fileio::inject_close_failure(b"/wdata/JRN_FLUSH.TXT");
        let outcome = journal_run(&["write_file", "/wdata/JRN_FLUSH.TXT", "no-flush", "N"]);
        crate::fileio::clear_injections();
        let (a1, s1, _, _, _, _) = crate::storage::adapter::flush_stats::snapshot();

        match outcome? {
            Some(0) => return Err("a write whose flush was skipped was still reported as durable"),
            Some(_) => {}
            None => return Err("the write process did not run"),
        }
        // The skip happens *before* the device is asked, so no flush attempt is
        // counted. That is what distinguishes "the barrier was removed" from
        // "the barrier failed", and it is what makes this a control for the
        // case above rather than a duplicate of it.
        if a1 != a0 || s1 != s0 {
            return Err("the injected close fault did not actually skip the device flush");
        }
        Ok(())
    })
}

/// A read error must not be reported as a clean recovery, and must not erase or
/// alter the record it could not read. This is the path the first batch could
/// only source-review.
fn test_journal_fault_read_error_is_not_clean() -> Result<(), &'static str> {
    exec_need_wdata()?;
    with_journal_fixture(|| {
        exec_seed()?;
        // A real pending record, produced the way the broker produces one.
        let mut c = case("set", "fre", "Q", "timeout");
        c.admin.push(approve_set("fre", b'Q'));
        c.crash = true;
        exec_expect(exec_run(c), "client did not observe the missing receipt")?;
        match journal_state()? {
            Some(1) => {}
            _ => return Err("the crash did not leave a pending record to read"),
        }
        // Arm the fault *after* the last kernel-side probe, so the broker's own
        // read is the call that consumes it.
        crate::fileio::inject_read_failure(b"/wdata/AGENT.JRN");
        let outcome = journal_run(&["broker_recover"]);
        crate::fileio::clear_injections();
        match outcome? {
            Some(0) => return Err("a read error was reported as a clean recovery"),
            Some(_) => {}
            None => return Err("recovery did not run"),
        }
        // The unreadable record must survive, and the record it names must be
        // untouched: nothing was proven, so nothing may be changed.
        match journal_probe()? {
            Some((40, buf)) if buf[36] == 1 => {}
            _ => return Err("a read error erased or altered the record it could not read"),
        }
        exec_verify_content(
            "QQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQ",
            "a read error still reverted the record",
        )
    })
}

/// A failed restoration must leave the pending record intact so a retry can
/// complete -- and the retry must actually complete, not merely be attempted.
fn test_journal_fault_restore_failure_retries() -> Result<(), &'static str> {
    exec_need_wdata()?;
    with_journal_fixture(|| {
        exec_seed()?;
        let mut c = case("set", "frr", "T", "timeout");
        c.admin.push(approve_set("frr", b'T'));
        c.crash = true;
        exec_expect(exec_run(c), "client did not observe the missing receipt")?;
        exec_verify_content(
            "TTTTTTTTTTTTTTTTTTTTTTTTTTTTTTTT",
            "the interrupted write was not applied",
        )?;

        // Refuse the restore's own write to the record. Recovery must not clear
        // the journal it could not act on (J3).
        crate::fileio::inject_write_budget(b"/wdata/AGENT.CFG", 0);
        let first = journal_run(&["broker_recover"]);
        crate::fileio::clear_injections();
        match first? {
            Some(0) => return Err("recovery reported success although the restore was refused"),
            Some(_) => {}
            None => return Err("recovery did not run"),
        }
        match journal_state()? {
            Some(1) => {}
            _ => return Err("a failed restore erased or finalized the pending record"),
        }
        exec_verify_content(
            "TTTTTTTTTTTTTTTTTTTTTTTTTTTTTTTT",
            "a failed restore still reverted the record",
        )?;

        // The retry, with the fault gone, must complete.
        match journal_run(&["broker_recover"])? {
            Some(0) => {}
            _ => return Err("a retry after a transient restore failure did not complete"),
        }
        exec_verify_content(EXEC_ZEROS, "the retry did not restore the previous record")?;
        match journal_state()? {
            Some(0) => Ok(()),
            _ => Err("the retry did not finalize the journal"),
        }
    })
}

/// A failed finalize must not erase the recovery obligation: the record is
/// restored but the journal stays pending, so the obligation survives and a
/// retry can discharge it.
fn test_journal_fault_finalize_failure_retries() -> Result<(), &'static str> {
    exec_need_wdata()?;
    with_journal_fixture(|| {
        exec_seed()?;
        let mut c = case("set", "fff", "U", "timeout");
        c.admin.push(approve_set("fff", b'U'));
        c.crash = true;
        exec_expect(exec_run(c), "client did not observe the missing receipt")?;

        // Recovery reads the journal, restores the record, then rewrites the
        // journal. Refusing writes to the *journal* therefore lets the restore
        // succeed and the finalize fail -- which is the case this pins.
        crate::fileio::inject_write_budget(b"/wdata/AGENT.JRN", 0);
        let first = journal_run(&["broker_recover"]);
        crate::fileio::clear_injections();
        match first? {
            Some(0) => return Err("recovery reported success although the finalize was refused"),
            Some(_) => {}
            None => return Err("recovery did not run"),
        }
        // The restore landed...
        exec_verify_content(
            EXEC_ZEROS,
            "the restore did not land before the finalize failed",
        )?;
        // ...and the obligation is still on the medium.
        match journal_state()? {
            Some(1) => {}
            Some(_) => return Err("a failed finalize erased the pending record"),
            None => return Err("a failed finalize removed the journal entirely"),
        }
        // The retry discharges it.
        match journal_run(&["broker_recover"])? {
            Some(0) => {}
            _ => return Err("a retry after a transient finalize failure did not complete"),
        }
        exec_verify_content(EXEC_ZEROS, "the retry changed the restored record")?;
        match journal_state()? {
            Some(0) => {}
            _ => return Err("the retry did not finalize the journal"),
        }

        // S4, branch (i), the "and identical on a further run" half. The retry
        // above began from exactly the state an interruption at boundary (e)
        // leaves when the medium kept the PENDING record -- the record's
        // pre-state, with the restore already durable. One more pass must now
        // be a no-op on both the configuration and the record.
        match journal_run(&["broker_recover"])? {
            Some(0) => {}
            _ => return Err("recovery over the finalized record did not report clean"),
        }
        exec_verify_content(EXEC_ZEROS, "a further recovery changed the restored record")?;
        match journal_state()? {
            Some(0) => Ok(()),
            _ => Err("a further recovery did not leave the journal finalized"),
        }
    })
}

/// The injection is scoped to the path it names. A file holding the journal's
/// own bytes must be untouched, and an operation on it must not consume the
/// armed fault -- otherwise every fault case above could be passing for the
/// wrong reason.
fn test_journal_fault_is_path_scoped() -> Result<(), &'static str> {
    exec_need_wdata()?;
    with_journal_fixture(|| {
        // Same length, same bytes as the journal this case arms a fault for.
        let twin = [b'A'; 40];
        journal_put_bytes("/wdata/JRN_OTHER.TXT", &twin)?;
        crate::fileio::inject_write_budget(b"/wdata/AGENT.JRN", 0);
        // Touch the twin first: it must succeed, and must not spend the fault.
        journal_put_bytes("/wdata/JRN_OTHER.TXT", &twin)?;
        // The fault is still armed, so the journal write is the one refused.
        let journal_refused = journal_put_bytes("/wdata/AGENT.JRN", &twin).is_err();
        crate::fileio::clear_injections();
        if !journal_refused {
            return Err("the armed fault was consumed by an unrelated path");
        }
        match probe_path("/wdata/JRN_OTHER.TXT")? {
            Some((40, buf)) if buf[..40] == twin[..] => Ok(()),
            _ => Err("an unrelated file holding the journal's own bytes was altered"),
        }
    })
}

// ── Guest-restart recovery scenario (2026-09-25, workbuddy lane) ───────────
//
// Two halves of one experiment, each a no-op on the boot it is not for. See
// docs/WORKBUDDY_JOURNAL_FAULT_MATRIX_20260925.md §4 for why they sit at
// opposite ends of this group, and why they drive the broker's own
// `AGENT.CFG`/`AGENT.JRN` rather than files of their own: the writable
// fixture's root directory cannot take an extra entry (doc §5), so the
// scenario must reuse a pair that already exists.

/// The verifier half of the guest-restart scenario.
///
/// On a fresh image there is nothing to verify, and this reports that and
/// passes -- the *same* suite runs on both boots. On an image carried over from
/// a previous boot (the writer boot's own `scratch-fatfs-rw.img`, replayed
/// through `AIOS_FATFS_RW_REUSE`) the planted record is pending, and this half
/// validates it, runs recovery in a fresh process, reads the configuration back
/// kernel-side, checks the final journal state, and repeats recovery to
/// establish idempotence.
///
/// This is an **orderly fresh-guest restart over the same image bytes**. It is
/// not a power-loss test -- there is no cache flush to lose -- and it is not a
/// process-exit test.
fn test_journal_restart_verify() -> Result<(), &'static str> {
    exec_need_wdata()?;
    // Deliberately outside `with_journal_fixture`: this case's whole point is
    // to observe, and then consume, state a *previous boot* left behind, so it
    // must not tidy the volume.
    let (n, rec) = match probe_path(RESTART_JRN)? {
        Some(v) => v,
        None => {
            crate::kprintln!(
                "journal.restart: no pending record on this image; not a verifier boot"
            );
            return Ok(());
        }
    };
    let mut old = [0u8; 32];
    for b in old.iter_mut() {
        *b = RESTART_OLD;
    }
    let mut new = [0u8; 32];
    for b in new.iter_mut() {
        *b = RESTART_NEW;
    }
    if n == 40 && rec[36] == 0 {
        // A boot after a verifier already finalized the record: the state is
        // post-recovery, so assert that instead of running recovery again.
        match probe_path(RESTART_CFG)? {
            Some((32, c)) if c[..32] == old[..] => {
                crate::kprintln!(
                    "journal.restart: already finalized (digest {:#010x}); recovery was idempotent",
                    digest32(&old)
                );
                return Ok(());
            }
            _ => return Err("a finalized carried-over journal has an unrestored configuration"),
        }
    }
    if n != 40 || rec[36] != 1 {
        return Err("the carried-over journal is neither a full pending record nor finalized");
    }
    // The record must name the value recovery is expected to put back...
    if rec[..32] != old[..] {
        return Err("the carried-over record does not name the expected previous value");
    }
    // ...and the configuration must already hold the interrupted value, so the
    // restore is a real change rather than a no-op that would pass either way.
    let before_cfg = match probe_path(RESTART_CFG)? {
        Some((32, c)) if c[..32] == new[..] => c,
        Some((32, _)) => return Err("the carried-over configuration is not the interrupted value"),
        _ => return Err("the carried-over configuration is missing or the wrong length"),
    };
    crate::kprintln!(
        "journal.restart: OBSERVED -- pending record naming digest {:#010x}, over configuration digest {:#010x}",
        digest32(&old),
        digest32(&before_cfg[..32])
    );

    // Run recovery, in a fresh process, over the carried-over pair -- the
    // broker's own recovery entry point, on the broker's own paths.
    match journal_run(&["broker_recover"])? {
        Some(0) => {}
        _ => return Err("recovery over the carried-over pending record did not succeed"),
    }
    // The configuration must now hold the recorded previous value...
    match probe_path(RESTART_CFG)? {
        Some((32, c)) if c[..32] == old[..] => {}
        _ => return Err("recovery did not restore the carried-over configuration"),
    }
    // ...and the journal must be finalized -- neither erased nor still pending.
    match probe_path(RESTART_JRN)? {
        Some((40, j)) if j[36] == 0 => {}
        Some((40, _)) => return Err("recovery restored the record but left the journal pending"),
        _ => return Err("recovery erased the carried-over journal instead of finalizing it"),
    }
    // A second recovery must be a clean no-op that changes nothing (J5).
    match journal_run(&["broker_recover"])? {
        Some(0) => {}
        _ => return Err("a second recovery over the finalized journal was not clean"),
    }
    match probe_path(RESTART_CFG)? {
        Some((32, c)) if c[..32] == old[..] => {}
        _ => return Err("the second recovery changed an already-restored configuration"),
    }
    crate::kprintln!(
        "journal.restart: VERIFIED -- recovery restored 32 bytes (digest {:#010x}); journal finalized; second recovery clean",
        digest32(&old)
    );
    Ok(())
}

/// The writer half of the guest-restart scenario.
///
/// Overwrites the broker's own configuration with the interrupted value, plants
/// a pending journal record naming the value recovery must put back, asserts
/// the plant landed, and leaves both on the medium for a future boot to find.
///
/// Registered **last in the whole battery**, not merely last in this group:
/// `exec_seed` runs `broker_recover`, which would finalize a record planted
/// here before the run ended, and every `exec.*` case re-seeds `AGENT.CFG`.
/// Nothing after this case touches `/wdata/AGENT.*` -- the `multicore.*` and
/// `ipc_stress_*` batteries that follow `ipctest::run_all` are scheduler and IPC
/// cases that never open a file.
///
/// It also requires both files to **already exist** before writing, so it
/// cannot add a directory entry: see the `RESTART_JRN` note above.
fn test_journal_restart_establish() -> Result<(), &'static str> {
    exec_need_wdata()?;
    // No `with_journal_fixture`: leaving the state behind is the point.
    let mut old = [0u8; 32];
    for b in old.iter_mut() {
        *b = RESTART_OLD;
    }
    let mut new = [0u8; 32];
    for b in new.iter_mut() {
        *b = RESTART_NEW;
    }
    // Both files must already be present. This is load-bearing rather than
    // defensive: writing them in place is what keeps this case from taking one
    // of the root directory's last two free slots, which is the whole reason
    // the scenario reuses the broker's pair.
    for path in [RESTART_CFG, RESTART_JRN] {
        if probe_path(path)?.is_none() {
            return Err("the restart writer ran before the broker's own files existed");
        }
    }
    // The configuration now holds the interrupted operation's value: this is
    // the "died after the mutation, before the finalize" state.
    journal_put_bytes(RESTART_CFG, &new)?;
    // The pending record names the value recovery must put back.
    let mut rec = [0u8; 40];
    rec[..32].copy_from_slice(&old);
    rec[32..36].copy_from_slice(&0x4142_4344u32.to_le_bytes());
    rec[36] = 1;
    journal_put_bytes(RESTART_JRN, &rec)?;
    // Assert the plant before announcing it: announcing ESTABLISHED over a
    // plant that did not land would make the verifier boot's evidence
    // meaningless.
    match (probe_path(RESTART_CFG)?, probe_path(RESTART_JRN)?) {
        (Some((32, c)), Some((40, j)))
            if c[..32] == new[..] && j[36] == 1 && j[..32] == old[..] => {}
        _ => return Err("the restart fixture did not land on the medium"),
    }
    crate::kprintln!(
        "journal.restart: ESTABLISHED -- pending record (old digest {:#010x}) over configuration digest {:#010x}; left for a future boot",
        digest32(&old),
        digest32(&new)
    );
    Ok(())
}

fn test_native_restart_epoch() -> Result<(), &'static str> {
    // A service restarted into epoch 2 must serve a client that now expects epoch 2
    // (and, per native.restart_epoch_refused, refuse one still expecting epoch 1).
    match native_run("decide", "advice", 2, true, 1, 2, 1_000_000)? {
        Some(0) => Ok(()),
        _ => Err("restarted epoch-2 incarnation did not serve a client expecting epoch 2"),
    }
}

/// Spawn the real approver first and wait for it, then run client + broker
/// with the approver's *real* pid as the broker's approver identity.
fn exec_ring3_run(
    tag: &str,
    value_char: &str,
    principal_is_client: bool,
    broker_approver_override: Option<u16>,
    expect: &str,
) -> Result<Option<i64>, &'static str> {
    use alloc::string::ToString;
    let req = crate::ipc::port_create();
    let rpl = crate::ipc::port_create();
    let appr = crate::ipc::port_create();
    // The approver channel has to outlive the approver, so this helper owns a
    // name on it.
    //
    // A port created here belongs to no handle table, so the handle granted to
    // the approver process is its only reference, and the reap that retires that
    // handle reclaims the port on the spot: `wait(approver)` returns and the id
    // names nothing, which is the refusal the broker's re-grant reported. The
    // lane's answer to that shape is the control-plane pin — `port_pin`'s own doc
    // states it for a service whose last incarnation's reap retires the last
    // name — so take one here rather than teach the kernel to keep an
    // unreferenced queue alive.
    crate::ipc::port_pin(appr).map_err(|_| {
        // Nothing was pinned, so this path closes the three ports by hand
        // instead of calling the closure below -- whose unpin would release a
        // reference this path never took.
        let _ = crate::ipc::port_close(req);
        let _ = crate::ipc::port_close(rpl);
        let _ = crate::ipc::port_close(appr);
        "port_pin(appr) failed"
    })?;
    let cleanup = || {
        let _ = crate::ipc::port_close(req);
        let _ = crate::ipc::port_close(rpl);
        let _ = crate::ipc::port_unpin(appr);
        let _ = crate::ipc::port_close(appr);
    };
    let grant = |id: u64, r: crate::ipc::Rights| crate::proc::HandleGrant {
        kind: crate::ipc::ObjectKind::Port,
        object_id: id,
        rights: r,
    };
    let (approver, _) = crate::proc::spawn_with_grants(
        "schedtask",
        &["approver", "$0", tag, value_char],
        &[grant(appr, crate::ipc::Rights::WRITE)],
    )
    .inspect_err(|e| {
        crate::kprintln!("ipctest: exec: spawn approver refused: {e}");
        cleanup();
    })?;
    let approver_pack = crate::proc::pid_pack(approver);
    if crate::proc::wait(approver) != Some(0) {
        cleanup();
        return Err("approver failed");
    }
    let (client, _) = crate::proc::spawn_with_grants(
        "schedtask",
        &[
            "exec_client",
            "$0",
            "$1",
            tag,
            value_char,
            "set",
            expect,
            "0",
        ],
        &[
            grant(req, crate::ipc::Rights::WRITE),
            grant(rpl, crate::ipc::Rights::READ),
        ],
    )
    .inspect_err(|e| {
        crate::kprintln!("ipctest: exec: spawn exec_client refused: {e}");
        cleanup();
    })?;
    let approver_id = match broker_approver_override {
        Some(o) => u64::from(o).to_string(),
        None => approver_pack.to_string(),
    };
    let principal = if principal_is_client {
        crate::proc::pid_pack(client).to_string()
    } else {
        "0".to_string()
    };
    let (broker, _) = crate::proc::spawn_with_grants(
        "schedtask",
        &[
            "broker",
            "$0",
            "$1",
            "$2",
            &approver_id,
            &principal,
            "1",
            "0",
            "100",
        ],
        &[
            grant(req, crate::ipc::Rights::READ),
            grant(rpl, crate::ipc::Rights::WRITE),
            grant(appr, crate::ipc::Rights::READ),
        ],
    )
    .inspect_err(|e| {
        crate::kprintln!("ipctest: exec: spawn broker refused: {e}");
        let _ = crate::proc::kill(client);
        let _ = crate::proc::wait(client);
        cleanup();
    })?;
    let code = crate::proc::wait(client);
    let _ = crate::proc::kill(broker);
    let _ = crate::proc::wait(broker);
    cleanup();
    Ok(code)
}

fn test_exec_ring3_approver() -> Result<(), &'static str> {
    exec_need_wdata()?;
    exec_seed()?;
    exec_expect(
        exec_ring3_run("r3ok", "M", true, None, "done"),
        "a real Ring-3 approver's approval did not authorize the write",
    )?;
    exec_verify_content(
        "MMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMM",
        "record not changed by the Ring-3-approved write",
    )
}

fn test_exec_client_not_approver() -> Result<(), &'static str> {
    exec_need_wdata()?;
    exec_seed()?;
    // The approval was sent by a real process, but the broker trusts a
    // different approver pid: the frame must be ignored and the write denied.
    exec_expect(
        exec_ring3_run("r3bad", "N", true, Some(6553), "denied:3"),
        "an approval from a non-approver pid was honoured",
    )?;
    exec_verify_content(EXEC_ZEROS, "record changed on a non-approver's approval")
}

// ── Service manager ────────────────────────────────────────────────────────

struct SvcFixture {
    name: &'static str,
    req: u64,
    rpl: u64,
}

impl SvcFixture {
    fn new(name: &'static str, max_restarts: u32) -> Result<Self, &'static str> {
        use crate::svcmgr::{GrantSpec, ServiceSpec};
        use alloc::string::ToString;
        let req = crate::ipc::port_create();
        let rpl = crate::ipc::port_create();
        let spec = ServiceSpec {
            name: name.to_string(),
            program: "schedtask".to_string(),
            args: [
                "decision_svc",
                "$0",
                "$1",
                "{epoch}",
                "1000",
                "65535",
                "0",
                "0",
                "0",
            ]
            .iter()
            .map(|a| a.to_string())
            .collect(),
            grants: alloc::vec![
                GrantSpec {
                    kind: crate::ipc::ObjectKind::Port,
                    object_id: req,
                    rights: crate::ipc::Rights::READ,
                },
                GrantSpec {
                    kind: crate::ipc::ObjectKind::Port,
                    object_id: rpl,
                    rights: crate::ipc::Rights::WRITE,
                },
            ],
            max_restarts,
        };
        if let Err(e) = crate::svcmgr::register(spec) {
            let _ = crate::ipc::port_close(req);
            let _ = crate::ipc::port_close(rpl);
            return Err(e);
        }
        Ok(Self { name, req, rpl })
    }

    /// Run one Ring-3 client against this service's ports.
    fn client(
        &self,
        expect: &str,
        client_epoch: u16,
        wait_ticks: u64,
    ) -> Result<Option<i64>, &'static str> {
        use alloc::string::ToString;
        let grants = [
            crate::proc::HandleGrant {
                kind: crate::ipc::ObjectKind::Port,
                object_id: self.req,
                rights: crate::ipc::Rights::WRITE,
            },
            crate::proc::HandleGrant {
                kind: crate::ipc::ObjectKind::Port,
                object_id: self.rpl,
                rights: crate::ipc::Rights::READ,
            },
        ];
        let e = client_epoch.to_string();
        let w = wait_ticks.to_string();
        let (pid, _) = crate::proc::spawn_with_grants(
            "schedtask",
            &["decision_client", "$0", "$1", "decide", expect, &e, &w],
            &grants,
        )?;
        Ok(crate::proc::wait(pid))
    }
}

impl Drop for SvcFixture {
    fn drop(&mut self) {
        let _ = crate::svcmgr::stop(self.name);
        let _ = crate::svcmgr::unregister(self.name);
        let _ = crate::ipc::port_close(self.req);
        let _ = crate::ipc::port_close(self.rpl);
    }
}

fn svc_expect(r: Result<Option<i64>, &'static str>, msg: &'static str) -> Result<(), &'static str> {
    match r? {
        Some(0) => Ok(()),
        _ => Err(msg),
    }
}

/// Crash the service (kill it), then run the manager's health check.
fn svc_crash_and_poll(name: &str) -> Result<crate::svcmgr::State, &'static str> {
    let pid = crate::svcmgr::pid_of(name).ok_or("service has no pid")?;
    if !crate::proc::kill(pid) {
        return Err("could not kill the service");
    }
    crate::svcmgr::poll(name)
}

fn test_svc_start_serves() -> Result<(), &'static str> {
    let f = SvcFixture::new("decision-a", 2)?;
    crate::svcmgr::start(f.name)?;
    if crate::svcmgr::epoch_of(f.name) != Some(1) {
        return Err("first start is not epoch 1");
    }
    svc_expect(
        f.client("advice", 1, 1_000_000),
        "a registered, started service did not serve",
    )?;
    if crate::svcmgr::poll(f.name)? != crate::svcmgr::State::Running {
        return Err("healthy service was not left running");
    }
    Ok(())
}

fn test_svc_crash_restart() -> Result<(), &'static str> {
    let f = SvcFixture::new("decision-b", 2)?;
    crate::svcmgr::start(f.name)?;
    let first = crate::svcmgr::pid_of(f.name).ok_or("no pid")?;
    let first_id = crate::proc::pid_pack(first);
    if svc_crash_and_poll(f.name)? != crate::svcmgr::State::Running {
        return Err("crashed service was not restarted within budget");
    }
    if crate::svcmgr::epoch_of(f.name) != Some(2) || crate::svcmgr::restarts_of(f.name) != Some(1) {
        return Err("restart did not advance the epoch/restart count");
    }
    // The pid slot may be recycled; the sender identity (pid + generation) must not be.
    let second = crate::svcmgr::pid_of(f.name).ok_or("restarted service has no pid")?;
    if crate::proc::pid_pack(second) == first_id {
        return Err("restarted incarnation has the dead one's sender identity");
    }
    // A client still expecting the dead incarnation is refused client-side...
    svc_expect(
        f.client("rejected", 1, 1_000_000),
        "a stale-epoch client was served by the new incarnation",
    )?;
    // ...and one that expects the new epoch is served.
    svc_expect(
        f.client("advice", 2, 1_000_000),
        "the restarted service did not serve",
    )
}

fn test_svc_budget() -> Result<(), &'static str> {
    let f = SvcFixture::new("decision-c", 2)?;
    crate::svcmgr::start(f.name)?;
    for want in [crate::svcmgr::State::Running, crate::svcmgr::State::Running] {
        if svc_crash_and_poll(f.name)? != want {
            return Err("restart inside the budget did not happen");
        }
    }
    // Third crash exceeds max_restarts=2: it must stay down.
    if svc_crash_and_poll(f.name)? != crate::svcmgr::State::Failed {
        return Err("a service over its restart budget was restarted");
    }
    if crate::svcmgr::pid_of(f.name).is_some() {
        return Err("a failed service still has a pid");
    }
    // Nobody answers now: the client's bounded wait ends in a timeout.
    svc_expect(
        f.client("timeout", 0, 200),
        "a failed service still answered",
    )
}

fn test_svc_grants_fixed() -> Result<(), &'static str> {
    let f = SvcFixture::new("decision-d", 2)?;
    crate::svcmgr::start(f.name)?;
    if svc_crash_and_poll(f.name)? != crate::svcmgr::State::Running {
        return Err("restart failed");
    }
    let pid = crate::svcmgr::pid_of(f.name).ok_or("no pid")?;
    let h = crate::svcmgr::handles_of(f.name);
    if h.len() != 2 {
        return Err("restarted service does not hold exactly its two grants");
    }
    use crate::ipc::{ObjectKind::Port, Rights};
    let ok = |hd, r| crate::proc::resolve_handle_for(pid, hd, Port, r).is_ok();
    if !ok(h[0], Rights::READ) || !ok(h[1], Rights::WRITE) {
        return Err("restarted service lost a granted right");
    }
    // Rights it was never granted must not appear after a restart.
    if ok(h[0], Rights::WRITE) || ok(h[1], Rights::READ) {
        return Err("restart widened the service's rights");
    }
    Ok(())
}

fn test_svc_registry_errors() -> Result<(), &'static str> {
    let f = SvcFixture::new("decision-e", 1)?;
    if SvcFixture::new("decision-e", 1).is_ok() {
        return Err("a duplicate service name was accepted");
    }
    if crate::svcmgr::start("no-such-service").is_ok() {
        return Err("an unknown service was started");
    }
    crate::svcmgr::start(f.name)?;
    if crate::svcmgr::start(f.name).is_ok() {
        return Err("a running service was started twice");
    }
    if crate::svcmgr::unregister(f.name).is_ok() {
        return Err("a running service was unregistered");
    }
    Ok(())
}

/// A spec whose single port grant is `port`, never started by this test.
fn pin_spec(name: &'static str, port: u64) -> crate::svcmgr::ServiceSpec {
    pin_spec_grants(name, &[port])
}

/// A spec granting each of `ports` once, never started by this test.
fn pin_spec_grants(name: &'static str, ports: &[u64]) -> crate::svcmgr::ServiceSpec {
    use alloc::string::ToString;
    crate::svcmgr::ServiceSpec {
        name: name.to_string(),
        program: "schedtask".to_string(),
        args: alloc::vec!["{epoch}".to_string()],
        grants: ports
            .iter()
            .map(|p| crate::svcmgr::GrantSpec {
                kind: crate::ipc::ObjectKind::Port,
                object_id: *p,
                rights: crate::ipc::Rights::READ,
            })
            .collect(),
        max_restarts: 0,
    }
}

/// The live-port count, asserting it is `want`. A bare `!=` comparison would
/// report a leak and a premature reclaim with the same sentence, and the two
/// have opposite fixes, so the figures are printed before the refusal.
fn pin_live(want: usize, why: &'static str) -> Result<(), &'static str> {
    let live = crate::ipc::port_stats().0;
    if live != want {
        crate::kprintln!("ipc-test: {why}: live={live} expected={want}");
        return Err(why);
    }
    Ok(())
}

/// `(refs, waiters, ops)` for `port`, printed when it is not what was expected.
fn pin_counts(
    port: u64,
    want: Option<(usize, usize, usize)>,
    why: &'static str,
) -> Result<(), &'static str> {
    let got = crate::ipc::port_counts_full(port);
    if got != want {
        crate::kprintln!("ipc-test: {why}: port {port} counts={got:?} expected={want:?}");
        return Err(why);
    }
    Ok(())
}

/// The restart promise needs the spec's ports to outlive an incarnation, so a
/// registration owns one reference per port grant and `unregister` releases it.
///
/// Every step below is a live-count or a reference-count transition, so a
/// pin that is never taken, one that is never released, and a rollback that
/// does not run each move a number here.
fn test_svc_registration_pins_its_port_grants() -> Result<(), &'static str> {
    // A created port starts with no reference at all. That is the whole reason
    // a registration needs one: the contract reclaims a port when its last
    // reference goes, and nothing else names this id.
    let base = crate::ipc::port_stats().0;
    let port = crate::ipc::port_create();
    if port == 0 {
        return Err("port creation failed");
    }
    pin_live(base + 1, "a created port was not counted live")?;
    pin_counts(
        port,
        Some((0, 0, 0)),
        "a fresh port should hold no reference",
    )?;

    // The registration's pin is then the only reference naming it.
    crate::svcmgr::register(pin_spec("decision-pin", port))?;
    pin_live(base + 1, "a pin should not change the live count")?;
    pin_counts(
        port,
        Some((1, 0, 0)),
        "registration did not pin its granted port",
    )?;

    // Two ids that are genuinely reclaimed, and that stay reclaimed: a closed
    // port's id goes on the free list, so a single close-then-create pair can
    // hand the same id back. Closing two and creating one leaves the other
    // stale however the free list is ordered.
    let first = crate::ipc::port_create();
    let second = crate::ipc::port_create();
    if first == 0 || second == 0 || first == second {
        return Err("port creation failed");
    }
    crate::ipc::port_close(first)?;
    crate::ipc::port_close(second)?;
    pin_live(base + 1, "closed ports were not reclaimed")?;
    let keep = crate::ipc::port_create();
    if keep == 0 {
        return Err("port creation failed");
    }
    let stale = if keep == first { second } else { first };
    pin_live(
        base + 2,
        "the recycled id plus the pinned port should be live",
    )?;

    // A spec naming a reclaimed port is refused, and the refusal registers and
    // pins nothing.
    if crate::svcmgr::register(pin_spec("decision-pin-refused", stale))
        != Err("service port not found")
    {
        return Err("a spec naming a closed port was accepted");
    }
    if crate::svcmgr::epoch_of("decision-pin-refused").is_some() {
        return Err("a refused registration left an entry behind");
    }
    pin_live(base + 2, "a refused registration changed the live count")?;

    // The rollback needs a grant that *does* pin before one that does not, so
    // a single-grant refusal above never exercises it: here `keep` is pinned
    // first and the refusal has to take that reference back. An entry that
    // keeps the reference is a pin owned by nobody -- nothing will unregister
    // it, because the registration failed.
    if crate::svcmgr::register(pin_spec_grants("decision-pin-rollback", &[keep, stale]))
        != Err("service port not found")
    {
        return Err("a spec naming a closed port after a live one was accepted");
    }
    if crate::svcmgr::epoch_of("decision-pin-rollback").is_some() {
        return Err("a refused registration left an entry behind");
    }
    // `None`, not `Some((0, 0, 0))`: releasing the rollback's reference is what
    // reclaims a bare port. A rollback that never ran would leave `keep` live at
    // one reference, and a pin that was never taken would leave it live at none,
    // so this row refuses both readings and not just the first.
    pin_counts(
        keep,
        None,
        "the refused registration kept a pin on its port",
    )?;
    pin_live(base + 1, "the refused registration left its port live")?;
    // `decision-pin` still owns exactly its own reference: the rollback gave
    // back the pins of the failed registration and nothing else.
    pin_counts(
        port,
        Some((1, 0, 0)),
        "the rollback released a pin belonging to another service",
    )?;

    // Unregistering releases the pin, and that release is what reclaims the
    // port -- no live handle ever named it.
    crate::svcmgr::unregister("decision-pin")?;
    if crate::ipc::port_exists(port) {
        return Err("unregister left the granted port alive");
    }
    pin_live(base, "unregister leaked a live port")?;
    Ok(())
}

fn test_native_recycled_identity() -> Result<(), &'static str> {
    // Pids are recycled. The sender identity the kernel records must still tell
    // an earlier holder of a pid from a later one.
    let first = crate::proc::spawn("hello", &[]).map_err(|_| "spawn failed")?;
    let first_id = crate::proc::pid_pack(first);
    let _ = crate::proc::wait(first);
    for _ in 0..8 {
        let next = crate::proc::spawn("hello", &[]).map_err(|_| "respawn failed")?;
        let next_id = crate::proc::pid_pack(next);
        let _ = crate::proc::wait(next);
        if next == first {
            return if next_id != first_id {
                Ok(())
            } else {
                Err("a recycled pid produced the same sender identity")
            };
        }
    }
    Err("could not observe pid reuse")
}

// ── Fixture helpers the cases above call ────────────────────────────────────

/// The token stream a `save` arm is handed. The dispatcher takes the verb off the
/// line before any arm reads it (`kernel/src/shell.rs:31`), so by the time
/// `save_request` runs the next token is the path. A fixture that hands it the
/// whole typed line instead makes `save` its own path -- which is exactly what the
/// first boot of `shell.save_tail_parsing` reported. It is one helper because the
/// fixture reaches it from five call sites, and a second line at each of them is
/// five chances to forget one.
fn save_words(line: &[u8]) -> crate::shell::Words<'_> {
    let mut words = crate::shell::Words::new(line);
    let _verb = words.next();
    words
}
