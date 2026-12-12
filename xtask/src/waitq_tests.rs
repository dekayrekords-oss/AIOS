//! Host unit tests for Stage 2 wait/wake data structures & single-completion
//! rules (`kernel/src/waitq_model.rs`).

#[allow(dead_code)]
#[path = "../../kernel/src/waitq_model.rs"]
mod waitq_model;

use waitq_model::{
    bucket_index, validate_word_addr, BucketQueue, CompletionEvent, WaitEntry, WaitKey,
    WaitSlotState, BUCKET_CAP, WAITQ_BUCKETS, WAIT_CANCELLED, WAIT_TIMED_OUT, WAIT_WOKEN,
};

const USER_MIN: u64 = 0x1_0000;
const USER_TOP: u64 = 0x0000_7fff_ffff_ffff;

#[test]
fn word_addr_alignment_and_bounds() {
    assert!(!validate_word_addr(0, USER_MIN, USER_TOP));
    assert!(!validate_word_addr(USER_MIN - 4, USER_MIN, USER_TOP));
    assert!(!validate_word_addr(USER_MIN + 1, USER_MIN, USER_TOP));
    assert!(!validate_word_addr(USER_MIN + 2, USER_MIN, USER_TOP));
    assert!(!validate_word_addr(USER_MIN + 3, USER_MIN, USER_TOP));
    assert!(validate_word_addr(USER_TOP - 3, USER_MIN, USER_TOP)); // last valid 4-byte aligned word <= USER_TOP
    assert!(!validate_word_addr(USER_TOP + 1, USER_MIN, USER_TOP));
    assert!(!validate_word_addr(
        (USER_TOP + 1) - 4 + 4,
        USER_MIN,
        USER_TOP
    ));
    assert!(validate_word_addr(USER_MIN, USER_MIN, USER_TOP));
    assert!(validate_word_addr(
        0x0000_4000_0000_0044,
        USER_MIN,
        USER_TOP
    ));
}

#[test]
fn different_vas_mapping_same_phys_word_share_key_and_bucket() {
    let phys_word = 0x1234_5044;
    let k1 = WaitKey::new(phys_word);
    let k2 = WaitKey::new(0x1234_5000 + 0x44);
    let k_other = WaitKey::new(0x1234_5048);
    assert_eq!(k1, k2);
    assert_ne!(k1, k_other);
    assert_eq!(bucket_index(k1), bucket_index(k2));
    assert!(bucket_index(k1) < WAITQ_BUCKETS);
}

#[test]
fn bucket_queue_fifo_stale_discard_and_cap() {
    let mut q = BucketQueue::new();
    let k1 = WaitKey::new(0x10_0044);
    let k2 = WaitKey::new(0x10_0048);

    // 3 waiters on k1, 1 on k2.
    assert!(q.push(WaitEntry {
        key: k1,
        tid: 1,
        gen: 10,
        cr3: 0x1000
    }));
    assert!(q.push(WaitEntry {
        key: k2,
        tid: 2,
        gen: 11,
        cr3: 0x1000
    }));
    // Stale entry (tid=3, gen=12) will return false from wake_fn.
    assert!(q.push(WaitEntry {
        key: k1,
        tid: 3,
        gen: 12,
        cr3: 0x2000
    }));
    assert!(q.push(WaitEntry {
        key: k1,
        tid: 4,
        gen: 13,
        cr3: 0x2000
    }));

    let mut woken_tids = Vec::new();
    let woken = q.pop_matching(k1, 2, |e| {
        if e.tid == 3 {
            false
        } else {
            woken_tids.push(e.tid);
            true
        }
    });
    // Requested 2: stale tid=3 discarded without consuming budget -> wakes 1 & 4.
    assert_eq!(woken, 2);
    assert_eq!(woken_tids, vec![1, 4]);
    // Only k2 (tid=2) stays in the bucket.
    assert_eq!(q.len(), 1);
    assert!(q.remove_tid_gen(2, 11));
    assert!(q.is_empty());

    // Push replaces stale same-tid entry rather than leaking slots.
    for g in 0..(BUCKET_CAP as u64 * 2) {
        assert!(q.push(WaitEntry {
            key: k1,
            tid: 7,
            gen: g,
            cr3: 0x3000
        }));
    }
    assert_eq!(q.len(), 1);
}

#[test]
fn unmap_drains_only_matching_cr3_and_phys_range() {
    let mut q = BucketQueue::new();
    let k_in_a = WaitKey::new(0x200_044);
    let k_in_b = WaitKey::new(0x201_044);
    let k_out = WaitKey::new(0x202_044);

    assert!(q.push(WaitEntry {
        key: k_in_a,
        tid: 1,
        gen: 1,
        cr3: 0xAAAA
    }));
    assert!(q.push(WaitEntry {
        key: k_in_a,
        tid: 2,
        gen: 2,
        cr3: 0xBBBB
    }));
    assert!(q.push(WaitEntry {
        key: k_in_b,
        tid: 3,
        gen: 3,
        cr3: 0xAAAA
    }));
    assert!(q.push(WaitEntry {
        key: k_out,
        tid: 4,
        gen: 4,
        cr3: 0xAAAA
    }));

    let mut cancelled = Vec::new();
    let n = q.drain_cr3_phys_range(0xAAAA, 0x200_000, 2, |e| {
        cancelled.push(e.tid);
        true
    });
    assert_eq!(n, 2);
    assert_eq!(cancelled, vec![1, 3]);
    assert_eq!(q.len(), 2); // tid 2 (other cr3) and tid 4 (page outside range) remain
}

#[test]
fn wait_slot_single_completion_across_all_race_orders() {
    let events = [
        CompletionEvent::Wake,
        CompletionEvent::Timeout,
        CompletionEvent::Cancel,
        CompletionEvent::Kill,
    ];
    for first in events {
        for second in events {
            let mut slot = WaitSlotState::parked(42);
            // Wrong generation must never complete.
            assert!(!slot.try_complete(41, first));
            assert_eq!(slot.completions, 0);

            assert!(slot.try_complete(42, first));
            assert!(!slot.try_complete(42, second));
            assert_eq!(slot.completions, 1);
            match first {
                CompletionEvent::Wake => assert_eq!(slot.outcome, Some(WAIT_WOKEN)),
                CompletionEvent::Timeout => assert_eq!(slot.outcome, Some(WAIT_TIMED_OUT)),
                CompletionEvent::Cancel => assert_eq!(slot.outcome, Some(WAIT_CANCELLED)),
                CompletionEvent::Kill => assert!(slot.killed && slot.outcome.is_none()),
            }
        }
    }
}
