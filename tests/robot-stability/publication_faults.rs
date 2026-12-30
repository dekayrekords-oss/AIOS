//! Compare the recovered name against an independent byte oracle after
//! dropping every volatile object, including during a second recovery.
mod atomic_publication;
use atomic_publication::{Disk, Document, Failure, Loss, Options, Step, MAX};
use aios_storage_block::SyncBehaviour;

fn bytes(seed: u8, n: usize) -> Vec<u8> {
    (0..n).map(|i| (i as u8).wrapping_mul(37).wrapping_add(seed)).collect()
}

fn prepare(initial: Option<&[u8]>, reuse: bool) -> (Vec<u8>, Document) {
    let mut d = if reuse { Disk::format(Some(b"generation zero")) } else { Disk::format(initial) };
    let mut doc = d.recover().unwrap();
    if reuse {
        doc = d.commit(d.token().unwrap(), 7, initial.unwrap(), Options::default()).unwrap();
    }
    (d.stable().to_vec(), doc)
}

fn validate_restart(image: &[u8], old: &Document, next: &[u8]) -> bool {
    let mut cold = Disk::from_stable(image);
    let actual = cold.recover().expect("restart must find one unambiguous name");
    let published = actual.tx == 8;
    if published {
        assert_eq!(actual.data.as_deref(), Some(next), "torn or padded new file");
        assert_eq!(actual.generation, old.generation + 1);
    } else {
        assert_eq!(&actual, old, "old mapping must be byte-for-byte unchanged");
    }
    assert_eq!(cold.reconcile(8, next), Ok(published));
    assert_eq!(cold.neighbor(), &[0x63; 512]);
    assert_eq!(cold.stable(), image);
    assert_eq!(cold.recover().unwrap(), actual);
    assert_eq!(cold.stable(), image);
    published
}

#[test]
fn crash_before_and_after_every_write_barrier_cursor_close_and_reply() {
    let old = bytes(23, 1705);
    let mut actions = 0;
    let mut faults = 0;
    let mut successful = 0;
    let mut prior = 0;
    let mut second = 0;
    for (present, next, reuse) in [
        (false, vec![], false), (false, bytes(9, 513), false),
        (true, vec![], false), (true, "猫🧭αβ\0note".as_bytes().to_vec(), true),
        (true, bytes(7, 511), false), (true, bytes(11, 512), true),
        (true, bytes(12, 1705), true), (true, bytes(13, MAX), false),
    ] {
        let (base, start) = prepare(present.then_some(old.as_slice()), reuse);
        let opt = Options { limit: 211, ..Options::default() };
        let mut reference = Disk::from_stable(&base);
        reference.recover().unwrap();
        reference.history.clear();
        let finished = reference.commit(reference.token().unwrap(), 8, &next, opt).unwrap();
        assert_eq!(finished.data.as_deref(), Some(next.as_slice()));
        assert!(validate_restart(reference.stable(), &start, &next));
        let steps = reference.history;
        let commit = steps.iter().position(|p| *p == Step::Publish).unwrap();
        let verify = steps.iter().position(|p| *p == Step::VerifyNamespace).unwrap();
        assert!(commit < verify);
        assert!(steps.contains(&Step::FlushHeader) && steps.contains(&Step::FlushData));
        assert!(steps.contains(&Step::FlushNamespace) && steps.contains(&Step::RetireDescriptor));
        for (i, step) in steps.iter().enumerate() {
            actions += 1;
            for loss in [Loss::Before, Loss::After, Loss::Prefix(1), Loss::Prefix(4),
                         Loss::Prefix(37), Loss::Prefix(511), Loss::Prefix(512),
                         Loss::Subset(0x55555), Loss::Subset(0xaaaaa)] {
                let mut d = Disk::from_stable(&base);
                d.recover().unwrap();
                let token = d.token().unwrap();
                d.arm(i, loss);
                let failure = d.commit(token, 8, &next, opt).unwrap_err();
                assert_eq!(d.history, steps[..=i], "first divergence at {step:?}");
                assert!(d.retired());
                assert!(d.token().is_err());
                let committed = validate_restart(d.stable(), &start, &next);
                if i < commit {
                    assert_eq!(failure, Failure::Interrupted);
                    assert!(!committed, "early publish");
                } else {
                    assert_eq!(failure, Failure::Unknown);
                    if i >= verify { assert!(committed, "lost confirmed state"); }
                }
                if committed { successful += 1; } else { prior += 1; }
                faults += 1;
                // Recovery is deliberately write-free. Interrupt each step
                // on a new instance rather than clearing an in-memory flag.
                if matches!(loss, Loss::After | Loss::Subset(0x55555)) {
                    for j in 0..4 {
                        let mut interrupted = Disk::from_stable(d.stable());
                        interrupted.arm(j, Loss::Before);
                        assert_eq!(interrupted.recover(), Err(Failure::Interrupted));
                        assert!(interrupted.token().is_err());
                        assert_eq!(interrupted.stable(), d.stable());
                        assert_eq!(validate_restart(interrupted.stable(), &start, &next), committed);
                        second += 1;
                    }
                }
            }
        }
    }
    assert!(actions > 140 && successful > 150 && prior > 900);
    assert_eq!(faults, actions * 9);
    assert_eq!(second, actions * 8);
    assert_eq!(successful + prior, faults);
    println!("PUBLISH_MATRIX cases=8 stages={actions} cuts={faults} old={prior} new={successful} second={second}");
}

#[test]
fn every_prefix_of_a_publication_sector_and_all_dirty_data_subsets() {
    let new = bytes(91, MAX);
    let (image, old) = prepare(Some(b"old"), false);
    let mut r = Disk::from_stable(&image);
    r.recover().unwrap();
    r.history.clear();
    r.commit(r.token().unwrap(), 8, &new, Options::default()).unwrap();
    let publish = r.history.iter().position(|x| *x == Step::Publish).unwrap();
    let barrier = r.history.iter().position(|x| *x == Step::FlushData).unwrap();
    for len in 0..=512 {
        let mut d = Disk::from_stable(&image);
        d.recover().unwrap();
        d.arm(publish, Loss::Prefix(len));
        assert_eq!(d.commit(d.token().unwrap(), 8, &new, Options::default()), Err(Failure::Unknown));
        assert_eq!(validate_restart(d.stable(), &old, &new), len == 512);
    }
    for subset in 0..256 {
        let mut d = Disk::from_stable(&image);
        d.recover().unwrap();
        d.arm(barrier, Loss::Subset(subset << 10));
        assert_eq!(d.commit(d.token().unwrap(), 8, &new, Options::default()), Err(Failure::Interrupted));
        assert!(!validate_restart(d.stable(), &old, &new));
    }
}

#[test]
fn preflight_limited_progress_cancellation_and_writeback_failures() {
    let (base, old) = prepare(Some(b"unchanged"), true);
    let new = bytes(3, 777);
    for (option, error) in [
        (Options { limit: 0, ..Options::default() }, Failure::NoProgress),
        (Options { excess_write: true, ..Options::default() }, Failure::TooMuch),
        (Options { cancel_before_publish: true, ..Options::default() }, Failure::Cancelled),
        (Options { space: 776, ..Options::default() }, Failure::Full),
        (Options { corrupt_cache: true, ..Options::default() }, Failure::Corrupt),
    ] {
        let mut d = Disk::from_stable(&base);
        d.recover().unwrap();
        let token = d.token().unwrap();
        assert_eq!(d.commit(token, 8, &new, option), Err(error));
        assert!(d.retired() && !d.history.contains(&Step::Publish));
        assert!(!validate_restart(d.stable(), &old, &new));
        assert_eq!(d.token().unwrap(), token);
        d.commit(token, 8, &new, Options { limit: 1, ..Options::default() }).unwrap();
        assert!(validate_restart(d.stable(), &old, &new));
    }
    for (mode, error) in [
        (SyncBehaviour::Unsupported, Failure::Unsupported),
        (SyncBehaviour::Fails, Failure::Unconfirmed),
        (SyncBehaviour::NeverCompletes, Failure::Unconfirmed),
    ] {
        let mut d = Disk::from_stable(&base);
        d.recover().unwrap();
        d.set_sync(mode);
        assert_eq!(d.commit(d.token().unwrap(), 8, &new, Options::default()), Err(error));
        assert_eq!(d.stable(), base);
        assert!(d.retired());
    }
}

#[test]
fn competing_writers_aba_and_lost_ack_cannot_be_replayed() {
    let mut d = Disk::format(Some(b"01234567"));
    d.recover().unwrap();
    let a = d.token().unwrap();
    let b = a;
    d.commit(a, 1, b"12345678", Options::default()).unwrap();
    assert_eq!(d.commit(b, 2, b"ABCDEFGH", Options::default()), Err(Failure::Stale));
    let now = d.token().unwrap();
    d.commit(now, 2, b"01234567", Options::default()).unwrap();
    let current = d.token().unwrap();
    assert_eq!(d.commit(a, 3, b"still-old", Options::default()), Err(Failure::Stale));
    assert_eq!(d.reconcile(1, b"12345678"), Err(Failure::Stale));
    assert_eq!(d.reconcile(2, b"mismatch"), Err(Failure::Stale));
    assert_eq!(d.reconcile(2, b"01234567"), Ok(true));
    assert_eq!(d.reconcile(3, b"next"), Ok(false));
    d.recover().unwrap();
    assert_eq!(d.commit(current, 3, b"late", Options::default()), Err(Failure::Stale));
    let after = d.token().unwrap();
    assert_eq!(d.commit(after, 2, b"01234567", Options::default()), Err(Failure::Stale));
    assert_eq!(d.commit(after, 3, &bytes(11, MAX + 1), Options::default()), Err(Failure::Full));
}

#[test]
fn older_committed_slot_is_independent_of_invalid_stage_and_stale_tail() {
    let mut d = Disk::format(Some(&bytes(16, MAX)));
    d.recover().unwrap();
    for (tx, content) in [(1, bytes(4, MAX)), (2, b"hi".to_vec()), (3, vec![])] {
        d.commit(d.token().unwrap(), tx, &content, Options::default()).unwrap();
        let mut cold = Disk::from_stable(d.stable());
        let recovered = cold.recover().unwrap();
        assert_eq!(recovered.data.unwrap(), content);
        assert_eq!(cold.neighbor(), &[0x63; 512]);
    }
}
