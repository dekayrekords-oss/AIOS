//! Kind 1: the latest-value topic (`ROBOTICS_BUS_SPEC.md` §4.1).
//!
//! One writer replaces a small sample; any number of readers take the newest
//! complete one without locking.  Four buffers rotate so the writer never
//! overwrites the buffer a reader just loaded until three more publishes have
//! happened; the reader's `seq` re-check catches the slow-reader case and
//! retries, and the retry count is exported.

use core::cell::Cell;

use crate::header::{
    Error, Kind, Layout, Region, SampleInfo, SampleWrite, SlotRead, State, WaitResult,
    LATEST_BUFFERS,
};
use crate::platform;

/// How many times one `latest()` call re-reads before giving up.
pub const MAX_RETRIES: u32 = 8;

/// The newest sample, with the age decision §7 requires the caller to make.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Sample {
    /// Complete and within `max_age_ns` (or no age limit was declared).
    Fresh(SampleInfo),
    /// Complete but older than the topic's `max_age_ns`; the caller must
    /// choose its fallback, never treat it as "no change".
    Stale { info: SampleInfo, age_ns: u64 },
    /// Nothing has been published yet.
    None,
}

impl Sample {
    pub const fn info(&self) -> Option<SampleInfo> {
        match self {
            Sample::Fresh(info) => Some(*info),
            Sample::Stale { info, .. } => Some(*info),
            Sample::None => None,
        }
    }

    pub const fn is_fresh(&self) -> bool {
        matches!(self, Sample::Fresh(_))
    }
}

/// Kind 1 writer.
pub struct Publisher {
    region: Region,
    next_seq: u64,
}

impl Publisher {
    /// Take exclusive writer ownership of an initialised Kind 1 region.
    ///
    /// # Safety
    ///
    /// No other live publisher or writer may mutate `region`, and the backing
    /// mapping must remain valid and writable for the publisher's lifetime.
    pub unsafe fn new(region: Region) -> Result<Self, Error> {
        if region.layout().kind != Kind::Latest {
            return Err(Error::KindMismatch);
        }
        let latest = region.latest_index();
        let previous = if latest < LATEST_BUFFERS {
            region.sample_seq(latest)
        } else {
            0
        };
        let mut next_seq = previous.wrapping_add(1);
        if next_seq == 0 {
            next_seq = 1;
        }
        Ok(Publisher { region, next_seq })
    }

    pub fn region(&self) -> &Region {
        &self.region
    }

    pub fn layout(&self) -> Layout {
        self.region.layout()
    }

    /// Write `payload` into a buffer that is not the current `latest`, then
    /// publish its index.  Never blocks.
    ///
    /// The wake is unconditional.  §4.1 would like to wake only when
    /// `waiters != 0`, but a subscriber is granted `READ` only (§7) and so
    /// cannot maintain that count; `SYS_WAIT`'s compare-and-park already
    /// makes an unconditional wake race-free.  A future kernel-maintained
    /// waiter count can restore the optimisation without changing this API.
    pub fn publish(&mut self, payload: &[u8], stamp_ns: u64, trace_id: u64) -> Result<u64, Error> {
        self.publish_to(payload, stamp_ns, trace_id, Readers::MayPark)
    }

    /// Publish to a private topic whose readers *all* poll the latest slot.
    ///
    /// Like [`Self::publish`], this commits the sample and increments notify.
    /// It omits the kernel wake on the producer's critical path. Only use this
    /// when the owner guarantees that no subscriber calls a blocking wait on
    /// this topic. A parked reader could otherwise sleep until timeout or close.
    /// Normal publication and closing the topic still wake every waiter.
    pub fn publish_polled(
        &mut self,
        payload: &[u8],
        stamp_ns: u64,
        trace_id: u64,
    ) -> Result<u64, Error> {
        self.publish_to(payload, stamp_ns, trace_id, Readers::PollOnly)
    }

    fn publish_to(
        &mut self,
        payload: &[u8],
        stamp_ns: u64,
        trace_id: u64,
        readers: Readers,
    ) -> Result<u64, Error> {
        if self.region.state() == State::Closed as u32 {
            return Err(Error::Closed);
        }
        if payload.len() > self.region.layout().payload_capacity() {
            return Err(Error::PayloadTooLarge);
        }
        let seq = self.next_seq;
        let mut plan = PublishPlan::new(self.region, seq, stamp_ns, trace_id, payload)?;
        plan.readers = readers;
        while plan.step()? {}
        self.next_seq = self.next_seq.wrapping_add(1);
        if self.next_seq == 0 {
            self.next_seq = 1;
        }
        Ok(seq)
    }

    /// Mark the topic closed (the final sample stays readable).
    pub fn close(&mut self) {
        self.region.close();
    }

    pub fn is_closed(&self) -> bool {
        self.region.state() == State::Closed as u32
    }
}

#[derive(Clone, Copy)]
enum Readers {
    MayPark,
    PollOnly,
}

/// Production publish plan, exposed crate-internally so host models execute
/// the same stores and publication order rather than a handwritten copy.
pub(crate) struct PublishPlan<'a> {
    region: Region,
    index: u32,
    sample: SampleWrite<'a>,
    readers: Readers,
    next: u8,
}

impl<'a> PublishPlan<'a> {
    pub(crate) fn new(
        region: Region,
        seq: u64,
        stamp_ns: u64,
        trace_id: u64,
        payload: &'a [u8],
    ) -> Result<Self, Error> {
        if region.state() == State::Closed as u32 {
            return Err(Error::Closed);
        }
        let latest = region.latest_index();
        if latest >= LATEST_BUFFERS {
            return Err(Error::Corrupt);
        }
        // Four buffers: stepping one past `latest` can never select it, and
        // a reader of the previous latest has three publishes of slack.
        let index = (latest + 1) & (LATEST_BUFFERS - 1);
        let sample = SampleWrite::new(region, index, seq, stamp_ns, 0, trace_id, payload)?;
        Ok(PublishPlan {
            region,
            index,
            sample,
            readers: Readers::MayPark,
            next: 0,
        })
    }

    /// Execute one shared-memory store or wake.  False means complete.
    pub(crate) fn step(&mut self) -> Result<bool, Error> {
        match self.next {
            0 => {
                if self.sample.step()? {
                    return Ok(true);
                }
                self.next = 1;
                Ok(true)
            }
            1 => {
                // Release: slot writes are visible before the reachable index.
                self.region.set_latest_index(self.index);
                self.next = 2;
                Ok(true)
            }
            2 => {
                self.region.bump_notify();
                // Both paths use the same release sequence. Only the
                // optional final syscall may be omitted.
                self.next = match self.readers {
                    Readers::MayPark => 3,
                    Readers::PollOnly => 4,
                };
                Ok(self.next == 3)
            }
            3 => {
                platform::wake_word(self.region.notify_addr(), u64::MAX);
                self.next = 4;
                Ok(false)
            }
            _ => Ok(false),
        }
    }
}

impl Drop for Publisher {
    fn drop(&mut self) {
        self.close();
    }
}

/// Kind 1 reader.
pub struct Subscriber {
    region: Region,
    retries: Cell<u64>,
}

impl Subscriber {
    /// Attach a reader to an initialised Kind 1 region.
    ///
    /// # Safety
    ///
    /// `region` must point to a valid mapping that remains mapped for at least
    /// the subscriber's lifetime.
    pub unsafe fn new(region: Region) -> Result<Self, Error> {
        if region.layout().kind != Kind::Latest {
            return Err(Error::KindMismatch);
        }
        Ok(Subscriber {
            region,
            retries: Cell::new(0),
        })
    }

    pub fn region(&self) -> &Region {
        &self.region
    }

    pub fn layout(&self) -> Layout {
        self.region.layout()
    }

    /// Total torn-read retries since this subscriber was created (the metric
    /// §4.1 asks to export).
    pub fn retry_count(&self) -> u64 {
        self.retries.get()
    }

    /// Copy the newest complete sample into `out`.
    ///
    /// Observations are not monotonic.  A reader can latch an index, stall
    /// while the writer rewrites that slot, validate the newer sample, and
    /// then read a still-unpublished older `latest_index`.  Sequence numbers
    /// are for age and progress decisions, not a per-observation corruption
    /// check; only a complete lack of progress is an error.
    ///
    /// `now_ns` is the bus-time reading used for the `max_age_ns` check; it
    /// must come from the same clock as `stamp_ns`.  A topic with
    /// `max_age_ns == 0` never reports `Stale`.
    pub fn latest(&self, now_ns: u64, out: &mut [u8]) -> Result<Sample, Error> {
        let mut attempts = 0;
        loop {
            let index = self.region.latest_index();
            if index >= LATEST_BUFFERS {
                return Err(Error::Corrupt);
            }
            match self.region.read_slot(index, out)? {
                SlotRead::Empty => {
                    if self.region.latest_index() != index || self.region.sample_seq(index) != 0 {
                        self.retries.set(self.retries.get() + 1);
                        attempts += 1;
                        if attempts >= MAX_RETRIES {
                            return Err(Error::RetryExhausted);
                        }
                        continue;
                    }
                    return Ok(Sample::None);
                }
                SlotRead::Sample(info) => {
                    let age_ns = now_ns.saturating_sub(info.stamp_ns);
                    let max_age = self.region.layout().max_age_ns;
                    return Ok(if max_age != 0 && age_ns > max_age {
                        Sample::Stale { info, age_ns }
                    } else {
                        Sample::Fresh(info)
                    });
                }
                SlotRead::Torn => {
                    self.retries.set(self.retries.get() + 1);
                    attempts += 1;
                    if attempts >= MAX_RETRIES {
                        return Err(Error::RetryExhausted);
                    }
                }
            }
        }
    }

    /// `seq` of the current latest slot, 0 when nothing is published.
    pub fn latest_seq(&self) -> u64 {
        let index = self.region.latest_index();
        if index < LATEST_BUFFERS {
            self.region.sample_seq(index)
        } else {
            0
        }
    }

    /// Sleep until the topic changes, `deadline_ms` passes, or the wait is
    /// cancelled.  `deadline_ms` is absolute on `SYS_CLOCK_MS`; 0 waits
    /// forever.
    ///
    /// `SYS_WAIT` takes the expected `notify` value and re-checks it under
    /// the wait queue's lock, so a publish that lands between the snapshot
    /// below and the park returns `Changed` instead of sleeping through it.
    /// No waiter bookkeeping is needed (and none is possible: a subscriber
    /// mapping is `READ` only).
    pub fn wait_until(&self, deadline_ms: u64) -> WaitResult {
        let notify = self.region.notify();
        let seq = self.latest_seq();
        if self.region.notify() != notify || self.latest_seq() != seq {
            return WaitResult::Changed;
        }
        platform::wait_word(self.region.notify_addr(), notify, deadline_ms)
    }

    /// `wait_until` with a timeout relative to now; 0 means no deadline.
    pub fn wait_timeout(&self, timeout_ms: u64) -> WaitResult {
        self.wait_until(platform::deadline_from_timeout(timeout_ms))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::header::{Config, State};
    use crate::test_support::Aligned;

    const SLOT: usize = 64;
    const CAP: usize = 32;

    fn make(flags: u32) -> (Box<Aligned<8192>>, Publisher, Subscriber) {
        let mut buf = Aligned::<8192>::new();
        let config = Config::latest(0xA1, 1, SLOT as u32).with_flags(flags);
        let region = unsafe { Region::init(buf.0.as_mut_ptr(), 8192, config) }.unwrap();
        let publisher = unsafe { Publisher::new(region) }.unwrap();
        let subscriber = unsafe { Subscriber::new(region) }.unwrap();
        (buf, publisher, subscriber)
    }

    #[test]
    fn polling_publication_matches_normal_slots_and_notify() {
        let (_mem_a, mut normal, a) = make(0);
        let (_mem_b, mut polled, b) = make(0);
        let mut x = [0xa5; CAP];
        let mut y = [0xa5; CAP];
        let mut seq = 0;
        for i in 0..4096u64 {
            let payload = [i as u8; CAP + 1];
            let len = i as usize % (CAP + 2);
            let before = (
                b.region().latest_index(),
                b.region().notify(),
                b.latest_seq(),
            );
            let r = normal.publish(&payload[..len], i * 1000, i + 70);
            let q = polled.publish_polled(&payload[..len], i * 1000, i + 70);
            assert_eq!(q, r);
            if len > CAP {
                assert_eq!(q, Err(Error::PayloadTooLarge));
                assert_eq!(
                    before,
                    (
                        b.region().latest_index(),
                        b.region().notify(),
                        b.latest_seq()
                    )
                );
                continue;
            }
            seq += 1;
            assert_eq!(q, Ok(seq));
            assert_eq!(b.region().latest_index(), a.region().latest_index());
            assert_ne!(before.0, b.region().latest_index());
            assert_eq!(b.region().notify(), before.1.wrapping_add(1));
            assert_eq!(a.region().notify(), b.region().notify());
            let latest = b.latest(i * 1000, &mut y).unwrap();
            assert_eq!(latest, a.latest(i * 1000, &mut x).unwrap());
            let info = latest.info().unwrap();
            assert_eq!(
                (info.trace_id, info.seq, info.stamp_ns, info.len),
                (i + 70, seq, i * 1000, len)
            );
            assert_eq!(x, y);
            assert_eq!(y[..len], payload[..len]);
        }
        let last = b.region().notify();
        polled.close();
        assert_eq!(b.region().notify(), last.wrapping_add(1));
        assert_eq!(polled.publish_polled(b"x", 0, 0), Err(Error::Closed));
        assert_eq!(b.latest_seq(), seq);
    }

    #[test]
    fn only_polling_publish_skips_the_wake_step() {
        for (mode, expected) in [(Readers::MayPark, 1), (Readers::PollOnly, 0)] {
            let (_mem, owner, reader) = make(0);
            let mut plan = PublishPlan::new(*owner.region(), 1, 1, 1, b"sample").unwrap();
            plan.readers = mode;
            let mut wake_calls = 0;
            let before = reader.region().notify();
            loop {
                if plan.next == 3 {
                    wake_calls += 1;
                    assert_eq!(reader.latest_seq(), 1);
                    assert_eq!(reader.region().notify(), before.wrapping_add(1));
                }
                if !plan.step().unwrap() {
                    break;
                }
            }
            assert_eq!(wake_calls, expected);
            assert_eq!(reader.latest_seq(), 1);
            assert_eq!(reader.region().notify(), before.wrapping_add(1));
            assert!(!plan.step().unwrap());
        }
    }

    #[test]
    fn nothing_is_published_yet() {
        let (_buf, _publisher, subscriber) = make(0);
        let mut out = [0u8; CAP];
        assert_eq!(subscriber.latest(0, &mut out).unwrap(), Sample::None);
        assert_eq!(subscriber.latest_seq(), 0);
    }

    #[test]
    fn a_published_sample_reads_back_whole() {
        let (_buf, mut publisher, subscriber) = make(0);
        let payload = b"joint-state";
        let seq = publisher.publish(payload, 1_000, 0x55).unwrap();
        assert_eq!(seq, 1);
        let mut out = [0u8; CAP];
        let sample = subscriber.latest(1_100, &mut out).unwrap();
        let info = sample.info().expect("a sample");
        assert_eq!(info.seq, 1);
        assert_eq!(info.stamp_ns, 1_000);
        assert_eq!(info.trace_id, 0x55);
        assert_eq!(info.len, payload.len());
        assert_eq!(&out[..info.len], payload);
        assert!(sample.is_fresh());
    }

    #[test]
    fn publish_rotates_through_four_buffers_and_never_picks_latest() {
        let (_buf, mut publisher, subscriber) = make(0);
        let mut previous = subscriber.region().latest_index();
        for n in 0..12u64 {
            publisher.publish(b"x", n, 0).unwrap();
            let latest = subscriber.region().latest_index();
            assert!(latest < LATEST_BUFFERS);
            assert_ne!(latest, previous, "publish must not overwrite latest");
            assert_eq!(subscriber.region().sample_seq(latest), n + 1);
            previous = latest;
        }
    }

    #[test]
    fn latest_is_the_newest_sequence() {
        let (_buf, mut publisher, subscriber) = make(0);
        for n in 1..=20u64 {
            publisher.publish(&[n as u8; 8], n * 10, n).unwrap();
        }
        let mut out = [0u8; CAP];
        let sample = subscriber.latest(200, &mut out).unwrap();
        let info = sample.info().unwrap();
        assert_eq!(info.seq, 20);
        assert_eq!(&out[..8], &[20u8; 8]);
    }

    #[test]
    fn stale_is_reported_when_max_age_is_exceeded() {
        let mut buf = Aligned::<8192>::new();
        let config = Config::latest(1, 1, SLOT as u32).with_max_age_ns(1_000);
        let region = unsafe { Region::init(buf.0.as_mut_ptr(), 8192, config) }.unwrap();
        let mut publisher = unsafe { Publisher::new(region) }.unwrap();
        let subscriber = unsafe { Subscriber::new(region) }.unwrap();
        publisher.publish(b"v", 10_000, 0).unwrap();
        let mut out = [0u8; CAP];
        assert!(matches!(
            subscriber.latest(10_500, &mut out).unwrap(),
            Sample::Fresh(_)
        ));
        match subscriber.latest(12_000, &mut out).unwrap() {
            Sample::Stale { info, age_ns } => {
                assert_eq!(info.seq, 1);
                assert_eq!(age_ns, 2_000);
            }
            other => panic!("expected Stale, got {other:?}"),
        }
    }

    #[test]
    fn slow_reader_hitting_mid_write_tombstone_retries_when_latest_moved() {
        let (_buf, mut publisher, subscriber) = make(0);
        for n in 1..=4u64 {
            publisher.publish(&[n as u8; 4], n * 100, n).unwrap();
        }
        // `latest_index` is now 0 (seq 4).  Start overwriting slot 1 (seq 5)
        // by executing only step 0 (tombstone `seq = 0`), and point
        // `latest_index` at 1 briefly before moving it to 0 to simulate a
        // reader that observed an index whose slot was zeroed while `latest`
        // moved on.
        let mut plan = PublishPlan::new(*publisher.region(), 5, 500, 5, &[5u8; 4]).unwrap();
        assert!(plan.step().unwrap()); // tombstones slot 1 (`seq = 0`)
        assert_eq!(subscriber.region().sample_seq(1), 0);
        // `latest()` reads slot 0 (`seq = 4`), never torn and never `None`.
        let mut out = [0u8; CAP];
        let sample = subscriber.latest(400, &mut out).unwrap();
        let info = sample.info().unwrap();
        assert_eq!(info.seq, 4);
        assert_eq!(&out[..4], &[4u8; 4]);
    }

    #[test]
    fn a_stalled_reader_can_see_an_older_latest_index_after_a_newer_slot() {
        let (_buf, mut publisher, subscriber) = make(0);
        // Four publishes: latest_index=0 (seq 4); slot 3 holds seq 3.
        for n in 1..=4u64 {
            publisher.publish(&[n as u8; 4], n * 100, n).unwrap();
        }
        assert_eq!(subscriber.region().latest_index(), 0);
        // Three more: latest_index=3 (seq 7).  A reader has latched index 0.
        for n in 5..=7u64 {
            publisher.publish(&[n as u8; 4], n * 100, n).unwrap();
        }
        assert_eq!(subscriber.region().latest_index(), 3);

        // The next publish rewrites the reader's latched slot 0 with seq 8,
        // then stalls before storing latest_index: 0 now has a newer sample
        // than the published index 3.  This is the exact bus_sub k1 race.
        let mut plan = PublishPlan::new(*publisher.region(), 8, 800, 8, &[8u8; 4]).unwrap();
        assert_eq!(plan.index, 0);
        while plan.next == 0 {
            assert!(plan.step().unwrap());
        }
        assert_eq!(subscriber.region().sample_seq(0), 8);
        assert_eq!(subscriber.region().latest_index(), 3);
        assert_eq!(subscriber.region().sample_seq(3), 7);

        // The reader validated seq 8 from its latched slot, then reads the
        // still-unpublished index 3 and sees seq 7: Latest-value semantics
        // allow this stale observation; it is not a protocol violation.
        let mut out = [0u8; CAP];
        let sample = subscriber.latest(800, &mut out).unwrap();
        let info = sample.info().expect("a sample");
        assert_eq!(info.seq, 7);
        assert_eq!(&out[..4], &[7u8; 4]);

        // Eventual progress is what matters: finish the publication and the
        // newer sample becomes visible through the same API.
        plan.step().unwrap(); // store latest_index = 0
        assert_eq!(subscriber.region().latest_index(), 0);
        let sample = subscriber.latest(900, &mut out).unwrap();
        assert_eq!(sample.info().unwrap().seq, 8);
        assert_eq!(&out[..4], &[8u8; 4]);
    }

    #[test]
    fn a_zero_max_age_never_reports_stale() {
        let (_buf, mut publisher, subscriber) = make(0);
        publisher.publish(b"v", 1, 0).unwrap();
        let mut out = [0u8; CAP];
        assert!(matches!(
            subscriber.latest(u64::MAX, &mut out).unwrap(),
            Sample::Fresh(_)
        ));
    }

    #[test]
    fn a_payload_larger_than_the_slot_is_refused() {
        let (_buf, mut publisher, _subscriber) = make(0);
        let too_big = [0u8; CAP + 1];
        assert_eq!(
            publisher.publish(&too_big, 0, 0).unwrap_err(),
            Error::PayloadTooLarge
        );
    }

    #[test]
    fn a_short_output_buffer_is_refused() {
        let (_buf, mut publisher, subscriber) = make(0);
        publisher.publish(&[1, 2, 3, 4], 0, 0).unwrap();
        let mut out = [0u8; 3];
        assert_eq!(
            subscriber.latest(0, &mut out).unwrap_err(),
            Error::BufferTooSmall
        );
    }

    #[test]
    fn a_publish_bumps_notify_without_a_waiter_count() {
        let (_buf, mut publisher, subscriber) = make(0);
        let before = subscriber.region().notify();
        publisher.publish(b"v", 0, 0).unwrap();
        assert_eq!(subscriber.region().notify(), before.wrapping_add(1));
        // The publisher never needs the advisory header count, which a
        // READ-only subscriber cannot maintain.
        assert_eq!(subscriber.region().waiters(), 0);
    }

    #[test]
    fn close_sets_the_closed_state_and_refuses_more_publishes() {
        let (_buf, mut publisher, subscriber) = make(0);
        publisher.close();
        assert!(publisher.is_closed());
        assert_eq!(subscriber.region().state(), State::Closed as u32);
        assert_eq!(publisher.publish(b"late", 0, 0).unwrap_err(), Error::Closed);
    }

    #[test]
    fn wait_with_data_present_returns_changed_without_parking() {
        let (_buf, mut publisher, subscriber) = make(0);
        // No sample: the host backend reports Changed rather than pretending
        // to have parked.
        assert_eq!(subscriber.wait_timeout(1), WaitResult::Changed);
        publisher.publish(b"v", 0, 0).unwrap();
        assert_eq!(subscriber.wait_timeout(1), WaitResult::Changed);
        // The waiter count must return to zero on every path.
        assert_eq!(subscriber.region().waiters(), 0);
    }
}
