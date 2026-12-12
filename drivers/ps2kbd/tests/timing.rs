//! Pairing rules for the guest timing log. No clock and no guest.

use aios_ps2kbd::{
    collect_spans, Record, SpanError, Stage, TimingLog, FLAG_KEYBOARD, FLAG_REJECTED, TIMING_CAP,
};

fn rec(stage: Stage, event: u32, cmd: u32, tsc: u64, cpu: u32) -> Record {
    Record {
        seq: 0,
        poll_id: 1,
        event_id: event,
        cmd_id: cmd,
        tsc,
        cpu,
        stage,
        flags: FLAG_KEYBOARD,
    }
}

#[test]
fn disabled_log_stores_nothing_and_does_not_count_a_drop() {
    let mut log = TimingLog::new();
    assert!(!log.enabled());
    assert!(!log.push(rec(Stage::Accepted, 1, 0, 10, 0)));
    assert_eq!(log.len(), 0);
    assert_eq!(log.dropped(), 0);
}

#[test]
fn overflow_keeps_the_oldest_and_counts_the_refused() {
    let mut log = TimingLog::new();
    log.enable();
    for i in 0..TIMING_CAP {
        assert!(log.push(rec(Stage::ControllerRead, 0, 0, i as u64, 0)));
    }
    assert!(!log.push(rec(Stage::ControllerRead, 0, 0, 999, 0)));
    assert_eq!(log.dropped(), 1);
    assert_eq!(log.len(), TIMING_CAP as u32);
    assert_eq!(log.records()[0].tsc, 0);
    assert_eq!(log.records()[TIMING_CAP - 1].tsc, (TIMING_CAP - 1) as u64);
    log.enable();
    assert_eq!(log.len(), 0);
    assert_eq!(log.dropped(), 0);
    assert!(log.records().is_empty());
}

#[test]
fn accept_to_present_pairs_one_event_and_leaves_a_rejected_byte_unmatched() {
    let records = [
        rec(Stage::ControllerRead, 0, 0, 100, 0),
        rec(Stage::Accepted, 1, 0, 110, 0),
        rec(Stage::EditDone, 1, 0, 120, 0),
        rec(Stage::PresentDone, 1, 0, 150, 0),
        rec(Stage::Accepted, 2, 0, 200, 0),
        Record {
            flags: FLAG_REJECTED,
            ..rec(Stage::EditDone, 2, 0, 205, 0)
        },
    ];
    let mut out = [0u64; 8];
    let (n, unmatched) = collect_spans(
        &records,
        Stage::Accepted,
        Stage::PresentDone,
        true,
        &mut out,
    )
    .unwrap();
    assert_eq!(n, 1);
    assert_eq!(out[0], 40);
    assert_eq!(unmatched, 1, "the rejected byte has no present record");
    let (edits, _) =
        collect_spans(&records, Stage::Accepted, Stage::EditDone, true, &mut out).unwrap();
    assert_eq!(edits, 2);
    assert_eq!(out[0], 10);
    assert_eq!(out[1], 5);
}

#[test]
fn a_different_cpu_or_a_backwards_counter_is_not_a_span() {
    let other_cpu = [
        rec(Stage::Submit, 0, 7, 10, 0),
        rec(Stage::CommandDone, 0, 7, 50, 1),
    ];
    let mut out = [0u64; 4];
    assert_eq!(
        collect_spans(
            &other_cpu,
            Stage::Submit,
            Stage::CommandDone,
            false,
            &mut out
        ),
        Err(SpanError::CpuChange),
        "the pair's records are on two CPUs"
    );
    let backwards = [
        rec(Stage::Submit, 0, 7, 50, 0),
        rec(Stage::CommandDone, 0, 7, 10, 0),
    ];
    assert_eq!(
        collect_spans(
            &backwards,
            Stage::Submit,
            Stage::CommandDone,
            false,
            &mut out
        ),
        Err(SpanError::BackwardsCounter),
        "the to record's counter is below the from record's"
    );
}

#[test]
fn a_short_buffer_still_counts_every_span() {
    let records = [
        rec(Stage::Submit, 0, 1, 10, 0),
        rec(Stage::CommandDone, 0, 1, 30, 0),
        rec(Stage::Submit, 0, 2, 40, 0),
        rec(Stage::CommandDone, 0, 2, 90, 0),
    ];
    let mut out = [0u64; 1];
    let (n, unmatched) =
        collect_spans(&records, Stage::Submit, Stage::CommandDone, false, &mut out).unwrap();
    assert_eq!(n, 2, "the count includes the span that did not fit");
    assert_eq!(unmatched, 0);
    assert_eq!(out[0], 20);
}

#[test]
fn command_spans_do_not_cross_ids() {
    let records = [
        rec(Stage::Submit, 0, 1, 10, 0),
        rec(Stage::CommandDone, 0, 1, 30, 0),
        rec(Stage::Submit, 0, 2, 40, 0),
        rec(Stage::CommandDone, 0, 2, 90, 0),
    ];
    let mut out = [0u64; 4];
    let (n, unmatched) =
        collect_spans(&records, Stage::Submit, Stage::CommandDone, false, &mut out).unwrap();
    assert_eq!(n, 2);
    assert_eq!(unmatched, 0);
    assert_eq!(out[0], 20);
    assert_eq!(out[1], 50);
}
