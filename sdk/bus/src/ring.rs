//! Kind 2: the single-producer / single-consumer ring
//! (`ROBOTICS_BUS_SPEC.md` §4.2).
//!
//! The payload region carries a monotonic `head`; the subscriber owns a
//! separate one-page tail region (`tail` at 0x00, `notify` at 0x08,
//! `waiters` at 0x0C).  Both sides map that page read-write because each
//! owns different words: the subscriber writes `tail`/`notify`, the
//! publisher writes `waiters` (producers parked for space).  Neither side
//! gets write access to the other's memory.  A reliable ring refuses a
//! publish when full; a lossy ring overwrites the oldest sample and the
//! subscriber reports the gap.  `seq` in each sample header is what makes a
//! lost sample visible.

use crate::header::{
    Error, Kind, Layout, Region, SampleWrite, SlotRead, State, TailRegion, WaitResult, FLAG_LOSSY,
};
use crate::platform;

/// How many times one `read()` re-checks before giving up.
pub const MAX_RETRIES: u32 = 8;

/// One complete sample taken off the ring.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReadInfo {
    pub seq: u64,
    pub stamp_ns: u64,
    pub len: usize,
    pub flags: u32,
    pub trace_id: u64,
    /// Samples the consumer skipped because the producer had already
    /// overwritten them.  Zero on a reliable ring.
    pub dropped: u64,
}

/// Result of a non-blocking ring read.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Read {
    Empty,
    Sample(ReadInfo),
}

/// Kind 2 writer.
pub struct Publisher {
    data: Region,
    tail: TailRegion,
}

impl Publisher {
    /// Take exclusive producer ownership of the payload and tail views.
    ///
    /// # Safety
    ///
    /// No other live publisher or writer may access these mappings.  `Region`
    /// and `TailRegion` are copyable views, so constructing a second publisher
    /// over the same bytes would violate the single-writer precondition.
    pub unsafe fn new(data: Region, tail: TailRegion) -> Result<Self, Error> {
        if data.layout().kind != Kind::Ring {
            return Err(Error::KindMismatch);
        }
        Ok(Publisher { data, tail })
    }

    pub fn region(&self) -> &Region {
        &self.data
    }

    pub fn tail_region(&self) -> &TailRegion {
        &self.tail
    }

    pub fn layout(&self) -> Layout {
        self.data.layout()
    }

    pub fn capacity(&self) -> u64 {
        self.data.layout().slot_count as u64
    }

    pub fn lossy(&self) -> bool {
        self.data.layout().flags & FLAG_LOSSY != 0
    }

    /// Publish one sample.  Never blocks: a reliable ring returns
    /// [`Error::Full`] when the consumer is behind; a lossy ring overwrites
    /// the oldest sample.
    pub fn publish(&mut self, payload: &[u8], stamp_ns: u64, trace_id: u64) -> Result<u64, Error> {
        if self.data.state() == State::Closed as u32 {
            return Err(Error::Closed);
        }
        if payload.len() > self.data.layout().payload_capacity() {
            return Err(Error::PayloadTooLarge);
        }
        let head = self.data.head();
        let seq = head.wrapping_add(1);
        let mut plan = PublishPlan::new(self.data, self.tail, seq, stamp_ns, trace_id, payload)?;
        while plan.step()? {}
        Ok(seq)
    }

    /// Sleep until the ring has a free slot.  `deadline_ms` is absolute on
    /// `SYS_CLOCK_MS`; 0 waits forever.  A lossy ring never needs this.
    pub fn wait_for_space(&self, deadline_ms: u64) -> WaitResult {
        let capacity = self.capacity();
        let notify = self.tail.notify();
        let head = self.data.head();
        let tail = self.tail.tail();
        if head.wrapping_sub(tail) < capacity {
            return WaitResult::Changed;
        }
        self.tail.add_waiter();
        if self.tail.notify() != notify || self.tail.tail() != tail {
            self.tail.remove_waiter();
            return WaitResult::Changed;
        }
        let result = platform::wait_word(self.tail.notify_addr(), notify, deadline_ms);
        self.tail.remove_waiter();
        result
    }

    /// `wait_for_space` with a timeout relative to now; 0 means no deadline.
    pub fn wait_for_space_timeout(&self, timeout_ms: u64) -> WaitResult {
        self.wait_for_space(platform::deadline_from_timeout(timeout_ms))
    }

    /// Mark the ring closed (already-published samples stay readable).
    pub fn close(&mut self) {
        self.data.close();
    }

    pub fn is_closed(&self) -> bool {
        self.data.state() == State::Closed as u32
    }
}

/// Production ring publish plan used by the host small-step model.
pub(crate) struct PublishPlan<'a> {
    data: Region,
    tail: TailRegion,
    seq: u64,
    sample: SampleWrite<'a>,
    next: u8,
}

impl<'a> PublishPlan<'a> {
    pub(crate) fn new(
        data: Region,
        tail: TailRegion,
        seq: u64,
        stamp_ns: u64,
        trace_id: u64,
        payload: &'a [u8],
    ) -> Result<Self, Error> {
        if data.state() == State::Closed as u32 {
            return Err(Error::Closed);
        }
        let capacity = data.layout().slot_count as u64;
        let head = data.head();
        let consumer_tail = tail.tail();
        if consumer_tail > head {
            return Err(Error::Corrupt);
        }
        if head.wrapping_sub(consumer_tail) >= capacity && data.layout().flags & FLAG_LOSSY == 0 {
            return Err(Error::Full);
        }
        let index = (head & (capacity - 1)) as u32;
        let sample = SampleWrite::new(data, index, seq, stamp_ns, 0, trace_id, payload)?;
        Ok(PublishPlan {
            data,
            tail,
            seq,
            sample,
            next: 0,
        })
    }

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
                // Release: the sample is visible before the publishing head.
                self.data.set_head(self.seq);
                self.next = 2;
                Ok(true)
            }
            2 => {
                self.data.bump_notify();
                self.next = 3;
                Ok(true)
            }
            3 => {
                if self.tail.subscriber_waiters() != 0 {
                    platform::wake_word(self.data.notify_addr(), u64::MAX);
                }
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

/// Kind 2 reader.
pub struct Subscriber {
    data: Region,
    tail: TailRegion,
}

impl Subscriber {
    /// Take exclusive consumer ownership of the payload and tail views.
    ///
    /// # Safety
    ///
    /// No other live subscriber may advance `tail` or modify the subscriber
    /// waiter count in `tail`.
    pub unsafe fn new(data: Region, tail: TailRegion) -> Result<Self, Error> {
        if data.layout().kind != Kind::Ring {
            return Err(Error::KindMismatch);
        }
        Ok(Subscriber { data, tail })
    }

    pub fn region(&self) -> &Region {
        &self.data
    }

    pub fn tail_region(&self) -> &TailRegion {
        &self.tail
    }

    pub fn layout(&self) -> Layout {
        self.data.layout()
    }

    pub fn capacity(&self) -> u64 {
        self.data.layout().slot_count as u64
    }

    pub fn lossy(&self) -> bool {
        self.data.layout().flags & FLAG_LOSSY != 0
    }

    /// Consume the next sample, if one is available.
    pub fn read(&self, out: &mut [u8]) -> Result<Read, Error> {
        let capacity = self.capacity();
        let initial_tail = self.tail.tail();
        let mut tail = initial_tail;
        let mut attempts = 0;
        loop {
            let head = self.data.head();
            if head == tail {
                return Ok(Read::Empty);
            }
            if tail > head {
                return Err(Error::Corrupt);
            }
            let in_flight = head - tail;
            if in_flight > capacity {
                if !self.lossy() {
                    return Err(Error::Corrupt);
                }
                // The producer wrapped: the oldest `capacity` samples are
                // the ones still valid.  Advance only the local candidate
                // `tail`; shared `tail` commits once a sample is delivered.
                tail = head - capacity;
            }
            let index = (tail & (capacity - 1)) as u32;
            let expected = tail.wrapping_add(1);
            match self.data.read_slot(index, out)? {
                SlotRead::Empty => {
                    if self.lossy() && self.data.head() - tail >= capacity {
                        let latest_head = self.data.head();
                        if latest_head - tail > capacity {
                            tail = latest_head - capacity;
                        } else if tail + 1 < latest_head {
                            tail += 1;
                        }
                        attempts += 1;
                        if attempts >= MAX_RETRIES {
                            return Err(Error::RetryExhausted);
                        }
                        continue;
                    }
                    // `head` says a sample is published but the slot is
                    // empty: a broken publisher, never a valid state.
                    return Err(Error::Corrupt);
                }
                SlotRead::Torn => {
                    if self.lossy() && self.data.head() - tail >= capacity {
                        let latest_head = self.data.head();
                        if latest_head - tail > capacity {
                            tail = latest_head - capacity;
                        } else if tail + 1 < latest_head {
                            tail += 1;
                        }
                    }
                    attempts += 1;
                    if attempts >= MAX_RETRIES {
                        return Err(Error::RetryExhausted);
                    }
                }
                SlotRead::Sample(info) => {
                    if info.seq == expected {
                        let dropped = tail - initial_tail;
                        self.tail.set_tail(expected);
                        self.tail.bump_notify();
                        if self.tail.waiters() != 0 {
                            platform::wake_word(self.tail.notify_addr(), u64::MAX);
                        }
                        return Ok(Read::Sample(ReadInfo {
                            seq: info.seq,
                            stamp_ns: info.stamp_ns,
                            len: info.len,
                            flags: info.flags,
                            trace_id: info.trace_id,
                            dropped,
                        }));
                    }
                    if !self.lossy() {
                        return Err(Error::Corrupt);
                    }
                    if info.seq > expected {
                        // A lossy producer overwrote this slot after we
                        // loaded `head`.  Validate that `info.seq` belongs to
                        // this slot index and is within the producer's reach,
                        // then advance local `tail` to the oldest surviving
                        // sample (`head - capacity` or `info.seq - capacity`),
                        // never to `info.seq - 1` (which would skip the other
                        // `capacity - 1` unread slots).
                        let latest_head = self.data.head();
                        if ((info.seq - 1) & (capacity - 1)) as u32 != index
                            || info.seq > latest_head.saturating_add(1)
                            || info.seq <= capacity
                        {
                            return Err(Error::Corrupt);
                        }
                        let min_surviving_tail = info.seq - capacity;
                        if min_surviving_tail < latest_head {
                            tail = tail.max(min_surviving_tail);
                        }
                        attempts += 1;
                        if attempts >= MAX_RETRIES {
                            return Err(Error::RetryExhausted);
                        }
                    } else {
                        // An older sample than the tail says should be here.
                        return Err(Error::Corrupt);
                    }
                }
            }
        }
    }

    /// Sleep until a sample is available.  `deadline_ms` is absolute on
    /// `SYS_CLOCK_MS`; 0 waits forever.
    ///
    /// The subscriber owns the tail's subscriber-waiter word, so the
    /// publisher wakes only when a reader is parked.  `SYS_WAIT`'s
    /// compare-and-park re-check closes the zero-waiter race.
    pub fn wait_for_data(&self, deadline_ms: u64) -> WaitResult {
        let notify = self.data.notify();
        let head = self.data.head();
        let tail = self.tail.tail();
        if head != tail {
            return WaitResult::Changed;
        }
        self.tail.add_subscriber_waiter();
        if self.data.notify() != notify || self.data.head() != head {
            self.tail.remove_subscriber_waiter();
            return WaitResult::Changed;
        }
        let result = platform::wait_word(self.data.notify_addr(), notify, deadline_ms);
        self.tail.remove_subscriber_waiter();
        result
    }

    /// `wait_for_data` with a timeout relative to now; 0 means no deadline.
    pub fn wait_for_data_timeout(&self, timeout_ms: u64) -> WaitResult {
        self.wait_for_data(platform::deadline_from_timeout(timeout_ms))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::header::{Config, TailRegion};
    use crate::test_support::Aligned;

    const SLOT: usize = 64;
    const PAYLOAD: usize = 16;

    struct Ring {
        // Close through the raw views before their backing allocations drop.
        publisher: Publisher,
        subscriber: Subscriber,
        _data_buf: Box<Aligned<8192>>,
        _tail_buf: Box<Aligned<4096>>,
    }

    fn make(capacity: u32, flags: u32) -> Ring {
        let mut data_buf = Aligned::<8192>::new();
        let mut tail_buf = Aligned::<4096>::new();
        let config = Config::ring(0xB2, 1, SLOT as u32, capacity).with_flags(flags);
        let data = unsafe { Region::init(data_buf.0.as_mut_ptr(), 8192, config) }.unwrap();
        let tail = unsafe { TailRegion::init(tail_buf.0.as_mut_ptr(), 4096) }.unwrap();
        let publisher = unsafe { Publisher::new(data, tail) }.unwrap();
        let subscriber = unsafe { Subscriber::new(data, tail) }.unwrap();
        Ring {
            publisher,
            subscriber,
            _data_buf: data_buf,
            _tail_buf: tail_buf,
        }
    }

    fn payload(n: u64) -> [u8; PAYLOAD] {
        let mut out = [0u8; PAYLOAD];
        for (i, byte) in out.iter_mut().enumerate() {
            *byte = (n as u8).wrapping_add(i as u8);
        }
        out
    }

    fn check(info: &ReadInfo, n: u64, out: &[u8]) {
        assert_eq!(info.seq, n);
        assert_eq!(info.stamp_ns, n * 100);
        assert_eq!(info.len, PAYLOAD);
        assert_eq!(&out[..PAYLOAD], &payload(n));
    }

    #[test]
    fn empty_ring_reads_empty() {
        let ring = make(4, 0);
        let mut out = [0u8; SLOT];
        assert_eq!(ring.subscriber.read(&mut out).unwrap(), Read::Empty);
    }

    #[test]
    fn samples_come_back_in_order() {
        let mut ring = make(4, 0);
        let mut out = [0u8; SLOT];
        for n in 1..=4u64 {
            assert_eq!(ring.publisher.publish(&payload(n), n * 100, n).unwrap(), n);
        }
        for n in 1..=4u64 {
            match ring.subscriber.read(&mut out).unwrap() {
                Read::Sample(info) => {
                    check(&info, n, &out);
                    assert_eq!(info.dropped, 0);
                    assert_eq!(info.trace_id, n);
                }
                Read::Empty => panic!("expected sample {n}"),
            }
        }
        assert_eq!(ring.subscriber.read(&mut out).unwrap(), Read::Empty);
    }

    #[test]
    fn index_wraps_across_many_samples() {
        let mut ring = make(4, 0);
        let mut out = [0u8; SLOT];
        for n in 1..=100u64 {
            ring.publisher.publish(&payload(n), n * 100, 0).unwrap();
            match ring.subscriber.read(&mut out).unwrap() {
                Read::Sample(info) => check(&info, n, &out),
                Read::Empty => panic!("expected sample {n}"),
            }
        }
        assert_eq!(ring.subscriber.region().head(), 100);
        assert_eq!(ring.subscriber.tail_region().tail(), 100);
    }

    #[test]
    fn a_reliable_ring_refuses_to_overwrite() {
        let mut ring = make(4, 0);
        let mut out = [0u8; SLOT];
        for n in 1..=4u64 {
            ring.publisher.publish(&payload(n), n * 100, 0).unwrap();
        }
        assert_eq!(
            ring.publisher.publish(&payload(5), 500, 0).unwrap_err(),
            Error::Full
        );
        // One read frees exactly one slot.
        ring.subscriber.read(&mut out).unwrap();
        assert_eq!(ring.publisher.publish(&payload(5), 500, 0).unwrap(), 5);
    }

    #[test]
    fn a_lossy_ring_overwrites_and_reports_the_gap() {
        let mut ring = make(4, FLAG_LOSSY);
        let mut out = [0u8; SLOT];
        for n in 1..=8u64 {
            ring.publisher.publish(&payload(n), n * 100, 0).unwrap();
        }
        // Four valid samples remain: seq 5..=8.
        for n in 5..=8u64 {
            match ring.subscriber.read(&mut out).unwrap() {
                Read::Sample(info) => {
                    check(&info, n, &out);
                    if n == 5 {
                        assert_eq!(info.dropped, 4);
                    } else {
                        assert_eq!(info.dropped, 0);
                    }
                }
                Read::Empty => panic!("expected sample {n}"),
            }
        }
        assert_eq!(ring.subscriber.read(&mut out).unwrap(), Read::Empty);
    }

    #[test]
    fn lossy_mid_read_slot_overwrite_advances_to_oldest_surviving_sample_not_newest() {
        let mut ring = make(4, FLAG_LOSSY);
        let mut out = [0u8; SLOT];
        for n in 1..=4u64 {
            ring.publisher.publish(&payload(n), n * 100, 0).unwrap();
        }
        // Simulate a producer that has overwritten slot 0 with seq 5 right
        // after the reader observed `head = 4, tail = 0` (before `head` becomes
        // 5).  Only seq 1 in slot 0 was overwritten; seq 2, 3, 4 in slots 1..=3
        // are still valid and must be delivered in order with `dropped == 1`.
        unsafe {
            ring.publisher
                .region()
                .write_sample(0, 5, 500, 0, 0, &payload(5))
        }
        .unwrap();
        match ring.subscriber.read(&mut out).unwrap() {
            Read::Sample(info) => {
                check(&info, 2, &out);
                assert_eq!(info.dropped, 1);
            }
            Read::Empty => panic!("expected sample 2"),
        }
        // Now the producer finishes updating `head` to 5; samples 3, 4, 5 follow.
        ring.publisher.region().set_head(5);
        for n in 3..=5u64 {
            match ring.subscriber.read(&mut out).unwrap() {
                Read::Sample(info) => {
                    check(&info, n, &out);
                    assert_eq!(info.dropped, 0);
                }
                Read::Empty => panic!("expected sample {n}"),
            }
        }
        assert_eq!(ring.subscriber.read(&mut out).unwrap(), Read::Empty);
    }

    #[test]
    fn lossy_failed_read_does_not_advance_shared_tail_or_lose_dropped_count() {
        let mut ring = make(4, FLAG_LOSSY);
        for n in 1..=8u64 {
            ring.publisher.publish(&payload(n), n * 100, 0).unwrap();
        }
        let mut short = [0u8; 4];
        assert_eq!(
            ring.subscriber.read(&mut short).unwrap_err(),
            Error::BufferTooSmall
        );
        // Shared tail must still be 0 so retrying with a full buffer reports dropped == 4.
        assert_eq!(ring.subscriber.tail_region().tail(), 0);
        let mut out = [0u8; SLOT];
        match ring.subscriber.read(&mut out).unwrap() {
            Read::Sample(info) => {
                check(&info, 5, &out);
                assert_eq!(info.dropped, 4);
            }
            Read::Empty => panic!("expected sample 5"),
        }
        assert_eq!(ring.subscriber.tail_region().tail(), 5);
    }

    #[test]
    fn lossy_empty_tombstone_on_wrapped_oldest_slot_resyncs_to_next_slot() {
        let mut ring = make(4, FLAG_LOSSY);
        let mut out = [0u8; SLOT];
        for n in 1..=4u64 {
            ring.publisher.publish(&payload(n), n * 100, 0).unwrap();
        }
        // Simulate a producer mid-overwrite of slot 0 (`seq == 0` tombstone
        // while `head == 4`).  The reader on a lossy ring must resynchronise to
        // slot 1 (`seq = 2, dropped = 1`) rather than failing with `Corrupt`.
        unsafe {
            core::ptr::write_volatile(ring.publisher.region().sample(0) as *mut u64, 0);
        }
        match ring.subscriber.read(&mut out).unwrap() {
            Read::Sample(info) => {
                check(&info, 2, &out);
                assert_eq!(info.dropped, 1);
            }
            Read::Empty => panic!("expected sample 2"),
        }
    }

    #[test]
    fn a_reliable_ring_reports_a_gap_as_corruption() {
        let mut ring = make(4, 0);
        let mut out = [0u8; SLOT];
        ring.publisher.publish(&payload(1), 100, 0).unwrap();
        ring.subscriber.read(&mut out).unwrap();
        unsafe {
            ring.publisher
                .region()
                .write_sample(2, 3, 300, 0, 0, &payload(3))
        }
        .unwrap();
        ring.publisher.region().set_head(3);
        assert_eq!(ring.subscriber.read(&mut out).unwrap_err(), Error::Corrupt);
    }

    #[test]
    fn a_publish_bumps_the_data_notify_word() {
        let mut ring = make(4, 0);
        let before = ring.subscriber.region().notify();
        ring.publisher.publish(&payload(1), 100, 0).unwrap();
        assert_eq!(ring.subscriber.region().notify(), before.wrapping_add(1));
    }

    #[test]
    fn consuming_bumps_the_tail_notify_word() {
        let mut ring = make(4, 0);
        let mut out = [0u8; SLOT];
        ring.publisher.publish(&payload(1), 100, 0).unwrap();
        assert_eq!(ring.subscriber.tail_region().notify(), 0);
        ring.subscriber.read(&mut out).unwrap();
        assert_eq!(ring.subscriber.tail_region().notify(), 1);
        assert_eq!(ring.subscriber.tail_region().waiters(), 0);
    }

    #[test]
    fn a_short_output_buffer_is_refused_without_consuming() {
        let mut ring = make(4, 0);
        ring.publisher.publish(&payload(1), 100, 0).unwrap();
        let mut short = [0u8; 4];
        assert_eq!(
            ring.subscriber.read(&mut short).unwrap_err(),
            Error::BufferTooSmall
        );
        // The tail did not move, so the sample is still there.
        assert_eq!(ring.subscriber.tail_region().tail(), 0);
        let mut out = [0u8; SLOT];
        assert!(matches!(
            ring.subscriber.read(&mut out).unwrap(),
            Read::Sample(_)
        ));
    }

    #[test]
    fn a_payload_larger_than_the_slot_is_refused() {
        let mut ring = make(4, 0);
        let too_big = [0u8; SLOT];
        assert_eq!(
            ring.publisher.publish(&too_big, 0, 0).unwrap_err(),
            Error::PayloadTooLarge
        );
    }

    #[test]
    fn wait_with_data_present_returns_changed() {
        let mut ring = make(4, 0);
        assert_eq!(
            ring.subscriber.wait_for_data_timeout(1),
            WaitResult::Changed
        );
        ring.publisher.publish(&payload(1), 100, 0).unwrap();
        assert_eq!(
            ring.subscriber.wait_for_data_timeout(1),
            WaitResult::Changed
        );
        assert_eq!(ring.subscriber.region().waiters(), 0);
        assert_eq!(ring.subscriber.tail_region().subscriber_waiters(), 0);
    }

    #[test]
    fn wait_for_space_returns_changed_while_the_ring_has_room() {
        let mut ring = make(4, 0);
        assert_eq!(
            ring.publisher.wait_for_space_timeout(1),
            WaitResult::Changed
        );
        for n in 1..=4u64 {
            ring.publisher.publish(&payload(n), n * 100, 0).unwrap();
        }
        assert_eq!(
            ring.publisher.wait_for_space_timeout(1),
            WaitResult::Changed
        );
        assert_eq!(ring.publisher.tail_region().waiters(), 0);
    }

    #[test]
    fn close_sets_the_closed_state() {
        let mut ring = make(4, 0);
        ring.publisher.close();
        assert!(ring.publisher.is_closed());
        assert_eq!(
            ring.publisher.publish(&payload(1), 100, 0).unwrap_err(),
            Error::Closed
        );
    }
}
