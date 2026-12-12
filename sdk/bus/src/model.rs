//! Exhaustive host evidence for `ROBOTICS_BUS_SPEC.md` §11.1.
//!
//! Two complementary checks use the production step plans:
//!
//! * **Death at every step:** execute every production store in a publish,
//!   stop at every prefix, and run the real reader.  Pool reservation, all 16
//!   descriptor-byte stores, metadata, head and notify are separate cuts.
//! * **Small-step interleavings:** enumerate every ordering of the production
//!   writer plan and the reader's seqlock-critical actions (sequence/header
//!   snapshot, each payload byte, sequence re-check, tail release).  Header
//!   fields are one snapshot action; frame/descriptor publication is a phase.
//!
//! The reader must return only the complete baseline sample or the complete
//! replacement — never mixed payload/metadata, an invented sequence, or a gap.
//! Adversarial same-slot/same-frame runs additionally overwrite the location a
//! reader is copying and require `Torn`, corruption, or post-read generation
//! failure rather than a mixed sample.

use crate::header::{
    Config, Region, SampleInfo, SampleRead, SampleWrite, SlotRead, TailRegion,
    POOL_GENERATION_OFFSET, POOL_META_OFFSET, TAIL_MIN_BYTES,
};
use crate::latest;
use crate::pool;
use crate::ring;
use crate::test_support::Aligned;

const OLD: [u8; 2] = [0x01, 0x02];
const NEW: [u8; 2] = [0x03, 0x04];
const SLOT: usize = 64;
const FRAME: usize = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Transport {
    Latest,
    Ring,
    Pool,
}

struct World {
    transport: Transport,
    #[allow(dead_code)] // keeps the descriptor mapping alive
    data: Box<Aligned<8192>>,
    _tail: Box<Aligned<4096>>,
    #[allow(dead_code)] // keeps the frame mapping alive
    pool: Box<Aligned<16384>>,
    data_region: Region,
    tail_region: TailRegion,
    pool_region: Option<Region>,
    descriptor_region: Option<Region>,
}

impl World {
    fn new(transport: Transport) -> Self {
        match transport {
            Transport::Latest => Self::latest(),
            Transport::Ring => Self::ring(),
            Transport::Pool => Self::pool(),
        }
    }

    fn latest() -> Self {
        let mut data = Aligned::<8192>::new();
        let data_region = unsafe {
            Region::init(
                data.0.as_mut_ptr(),
                8192,
                Config::latest(0x101, 1, SLOT as u32).single_writer(),
            )
        }
        .unwrap();
        let mut publisher = unsafe { latest::Publisher::new(data_region) }.unwrap();
        publisher.publish(&OLD, 100, 1).unwrap();
        // The model drives the next publish explicitly.  Forget the setup
        // publisher so teardown is process death, not a graceful `close()`.
        core::mem::forget(publisher);
        let mut tail = Aligned::<4096>::new();
        let tail_region =
            unsafe { TailRegion::attach(tail.0.as_mut_ptr(), TAIL_MIN_BYTES) }.unwrap();
        World {
            transport: Transport::Latest,
            data,
            _tail: tail,
            pool: Box::new(Aligned([0u8; 16384])),
            data_region,
            tail_region,
            pool_region: None,
            descriptor_region: None,
        }
    }

    fn ring() -> Self {
        let mut data = Aligned::<8192>::new();
        let mut tail = Aligned::<4096>::new();
        let data_region = unsafe {
            Region::init(
                data.0.as_mut_ptr(),
                8192,
                Config::ring(0x102, 1, SLOT as u32, 4).single_writer(),
            )
        }
        .unwrap();
        let tail_region = unsafe { TailRegion::init(tail.0.as_mut_ptr(), 4096) }.unwrap();
        let mut publisher = unsafe { ring::Publisher::new(data_region, tail_region) }.unwrap();
        publisher.publish(&OLD, 100, 1).unwrap();
        core::mem::forget(publisher);
        World {
            transport: Transport::Ring,
            data,
            _tail: tail,
            pool: Box::new(Aligned([0u8; 16384])),
            data_region,
            tail_region,
            pool_region: None,
            descriptor_region: None,
        }
    }

    fn pool() -> Self {
        let mut pool = Aligned::<16384>::new();
        let mut data = Aligned::<8192>::new();
        let mut tail = Aligned::<4096>::new();
        let pool_region = unsafe {
            Region::init(
                pool.0.as_mut_ptr(),
                16384,
                Config::pool(0x103, 1, FRAME as u32, 4).single_writer(),
            )
        }
        .unwrap();
        let descriptor_region = unsafe {
            Region::init(
                data.0.as_mut_ptr(),
                8192,
                Config::ring(0x103, 1, pool::DESCRIPTOR_SLOT_SIZE as u32, 4).single_writer(),
            )
        }
        .unwrap();
        let tail_region = unsafe { TailRegion::init(tail.0.as_mut_ptr(), 4096) }.unwrap();
        let mut publisher =
            unsafe { pool::Publisher::new(pool_region, descriptor_region, tail_region) }.unwrap();
        let mut frame = publisher.acquire().unwrap();
        assert_eq!(frame.index(), 0);
        frame.write(&OLD).unwrap();
        assert_eq!(frame.publish(OLD.len(), 100, 1).unwrap().generation, 2);
        core::mem::forget(publisher);
        World {
            transport: Transport::Pool,
            data,
            _tail: tail,
            pool,
            data_region: descriptor_region,
            tail_region,
            pool_region: Some(pool_region),
            descriptor_region: Some(descriptor_region),
        }
    }

    fn pool_regions(&self) -> (Region, Region) {
        (self.pool_region.unwrap(), self.descriptor_region.unwrap())
    }

    /// Run the production reader and require a complete old or new sample.
    /// Ring/pool also consume the replacement once its head is published.
    fn read_and_check(&self, cut: usize) {
        match self.transport {
            Transport::Latest => {
                let subscriber = unsafe { latest::Subscriber::new(self.data_region) }.unwrap();
                let mut out = [0u8; 8];
                let sample = subscriber.latest(200, &mut out).unwrap();
                let info = sample.info().expect("baseline sample must remain visible");
                check_info(info, &out[..info.len]);
            }
            Transport::Ring => {
                let subscriber =
                    unsafe { ring::Subscriber::new(self.data_region, self.tail_region) }.unwrap();
                let mut out = [0u8; 8];
                let first = subscriber.read(&mut out).unwrap();
                let ring::Read::Sample(info) = first else {
                    panic!("reader invented an empty ring at cut {cut}");
                };
                check_info(
                    SampleInfo {
                        seq: info.seq,
                        stamp_ns: info.stamp_ns,
                        len: info.len,
                        flags: info.flags,
                        trace_id: info.trace_id,
                    },
                    &out[..info.len],
                );
                if self.data_region.head() == 2 {
                    let ring::Read::Sample(next) = subscriber.read(&mut out).unwrap() else {
                        panic!("published replacement disappeared at cut {cut}");
                    };
                    assert_eq!(next.seq, 2);
                    assert_eq!(next.dropped, 0);
                    check_info(
                        SampleInfo {
                            seq: next.seq,
                            stamp_ns: next.stamp_ns,
                            len: next.len,
                            flags: next.flags,
                            trace_id: next.trace_id,
                        },
                        &out[..next.len],
                    );
                }
            }
            Transport::Pool => {
                let (pool_region, descriptor_region) = self.pool_regions();
                let mut subscriber = unsafe {
                    pool::Subscriber::new(pool_region, descriptor_region, self.tail_region)
                }
                .unwrap();
                let read_one = |subscriber: &mut pool::Subscriber| {
                    let frame = subscriber
                        .checkout()
                        .unwrap()
                        .unwrap_or_else(|| panic!("reader invented an empty pool at cut {cut}"));
                    let info = frame.info();
                    check_info(info.sample, frame.payload());
                    assert_eq!(info.index, if info.sample.seq == 1 { 0 } else { 1 });
                    assert_eq!(info.generation, 2);
                    frame.checked_release().unwrap();
                };
                read_one(&mut subscriber);
                if descriptor_region.head() == 2 {
                    read_one(&mut subscriber);
                }
            }
        }
    }
}

fn check_info(info: SampleInfo, payload: &[u8]) {
    assert!(
        info.seq == 1 || info.seq == 2,
        "invented sequence {}",
        info.seq
    );
    assert_eq!(info.stamp_ns, info.seq * 100);
    assert_eq!(info.trace_id, info.seq);
    assert_eq!(info.len, OLD.len());
    assert_eq!(payload, if info.seq == 1 { &OLD[..] } else { &NEW[..] });
}

fn latest_plan(world: &World) -> latest::PublishPlan<'_> {
    latest::PublishPlan::new(world.data_region, 2, 200, 2, &NEW).unwrap()
}

fn ring_plan(world: &World) -> ring::PublishPlan<'_> {
    ring::PublishPlan::new(world.data_region, world.tail_region, 2, 200, 2, &NEW).unwrap()
}

fn descriptor_bytes(index: u32, generation: u32, len: usize) -> [u8; 16] {
    pool::Descriptor {
        index,
        generation,
        len: len as u32,
        flags: 0,
    }
    .to_bytes()
}

fn pool_reservation(world: &World) -> pool::ReservationPlan {
    pool::ReservationPlan::new(world.pool_region.unwrap()).unwrap()
}

fn pool_publish_plan<'a>(
    world: &World,
    reservation: &pool::ReservationPlan,
    bytes: &'a [u8],
) -> pool::PublishPlan<'a> {
    let (pool_region, descriptor_region) = world.pool_regions();
    pool::PublishPlan::new(
        pool_region,
        descriptor_region,
        world.tail_region,
        reservation.index,
        reservation.generation,
        NEW.len(),
        200,
        2,
        bytes,
    )
    .unwrap()
}

fn fill_frame(world: &World, index: u32, generation: u32, byte_index: usize) {
    unsafe {
        pool::write_frame_byte(
            world.pool_region.unwrap(),
            index,
            generation,
            byte_index,
            NEW[byte_index],
        )
    }
    .unwrap();
}

fn plan_len(mut step: impl FnMut() -> Result<bool, crate::Error>) -> usize {
    let mut count = 1;
    while step().unwrap() {
        count += 1;
    }
    count
}

fn death_cuts(transport: Transport) -> usize {
    match transport {
        Transport::Latest => {
            let world = World::new(transport);
            let mut plan = latest_plan(&world);
            plan_len(|| plan.step())
        }
        Transport::Ring => {
            let world = World::new(transport);
            let mut plan = ring_plan(&world);
            plan_len(|| plan.step())
        }
        Transport::Pool => {
            let world = World::new(transport);
            let reservation_steps = 3;
            let mut reservation = pool_reservation(&world);
            for _ in 0..reservation_steps {
                reservation.step().unwrap();
            }
            for byte in 0..NEW.len() {
                fill_frame(&world, reservation.index, reservation.generation, byte);
            }
            let bytes = descriptor_bytes(reservation.index, reservation.generation, NEW.len());
            let mut publish = pool_publish_plan(&world, &reservation, &bytes);
            let publish_steps = plan_len(|| publish.step());
            reservation_steps + NEW.len() + publish_steps
        }
    }
}

fn execute_pool_prefix(world: &World, cut: usize, reservation_steps: usize, publish_steps: usize) {
    let mut reservation = pool_reservation(world);
    let mut remaining = cut;
    let reserve = remaining.min(reservation_steps);
    for _ in 0..reserve {
        reservation.step().unwrap();
    }
    remaining -= reserve;
    let fill = remaining.min(NEW.len());
    for byte in 0..fill {
        fill_frame(world, reservation.index, reservation.generation, byte);
    }
    remaining -= fill;
    if remaining != 0 {
        let bytes = descriptor_bytes(reservation.index, reservation.generation, NEW.len());
        let mut publish = pool_publish_plan(world, &reservation, &bytes);
        for _ in 0..remaining.min(publish_steps) {
            publish.step().unwrap();
        }
    }
}

fn exhaust_death(transport: Transport) -> usize {
    let cuts = death_cuts(transport);
    let reservation_steps = if transport == Transport::Pool { 3 } else { 0 };
    let publish_steps = cuts - reservation_steps - NEW.len();
    for cut in 0..=cuts {
        let world = World::new(transport);
        match transport {
            Transport::Latest => {
                let mut plan = latest_plan(&world);
                for _ in 0..cut {
                    plan.step().unwrap();
                }
            }
            Transport::Ring => {
                let mut plan = ring_plan(&world);
                for _ in 0..cut {
                    plan.step().unwrap();
                }
            }
            Transport::Pool => execute_pool_prefix(&world, cut, reservation_steps, publish_steps),
        }
        world.read_and_check(cut);
    }
    cuts + 1
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Action {
    Writer,
    Reader,
}

fn enumerate(
    writer: usize,
    reader: usize,
    path: &mut Vec<Action>,
    visit: &mut dyn FnMut(&[Action]),
) {
    if writer == 0 && reader == 0 {
        visit(path);
        return;
    }
    if writer != 0 {
        path.push(Action::Writer);
        enumerate(writer - 1, reader, path, visit);
        path.pop();
    }
    if reader != 0 {
        path.push(Action::Reader);
        enumerate(writer, reader - 1, path, visit);
        path.pop();
    }
}

fn choose(n: usize, k: usize) -> usize {
    let mut result = 1usize;
    for i in 1..=k {
        result = result * (n - k + i) / i;
    }
    result
}

struct LatestReader<'a> {
    out: Option<&'a mut [u8]>,
    sample: Option<SampleRead<'a>>,
    next: usize,
    result: Option<SampleInfo>,
}

impl<'a> LatestReader<'a> {
    fn new(out: &'a mut [u8]) -> Self {
        Self {
            out: Some(out),
            sample: None,
            next: 0,
            result: None,
        }
    }

    fn step(&mut self, region: Region) {
        match self.next {
            0 => {
                let index = region.latest_index();
                let out = self.out.take().unwrap();
                let mut sample = SampleRead::new(region, index, out).unwrap();
                for _ in 0..6 {
                    assert!(sample.step().unwrap().is_none());
                }
                self.sample = Some(sample);
            }
            1 | 2 => assert!(self.sample.as_mut().unwrap().step().unwrap().is_none()),
            3 => match self.sample.as_mut().unwrap().step().unwrap() {
                Some(SlotRead::Sample(info)) => self.result = Some(info),
                other => panic!("latest reader returned {other:?}"),
            },
            _ => panic!("reader stepped past completion"),
        }
        self.next += 1;
    }
}

fn replay_latest(path: &[Action]) {
    let world = World::new(Transport::Latest);
    let mut writer = latest_plan(&world);
    let mut out = [0u8; 8];
    let info = {
        let mut reader = LatestReader::new(&mut out);
        for action in path {
            match action {
                Action::Writer => {
                    writer.step().unwrap();
                }
                Action::Reader => reader.step(world.data_region),
            }
        }
        reader.result.unwrap()
    };
    check_info(info, &out[..info.len]);
}

struct RingReader<'a> {
    out: Option<&'a mut [u8]>,
    sample: Option<SampleRead<'a>>,
    expected: u64,
    next: usize,
    result: Option<SampleInfo>,
}

impl<'a> RingReader<'a> {
    fn new(out: &'a mut [u8]) -> Self {
        Self {
            out: Some(out),
            sample: None,
            expected: 0,
            next: 0,
            result: None,
        }
    }

    fn step(&mut self, world: &World) {
        match self.next {
            0 => {
                let head = world.data_region.head();
                let tail = world.tail_region.tail();
                assert!(head > tail);
                self.expected = tail + 1;
                let index = (tail & (world.data_region.layout().slot_count as u64 - 1)) as u32;
                let out = self.out.take().unwrap();
                let mut sample = SampleRead::new(world.data_region, index, out).unwrap();
                for _ in 0..6 {
                    assert!(sample.step().unwrap().is_none());
                }
                self.sample = Some(sample);
            }
            1 | 2 => assert!(self.sample.as_mut().unwrap().step().unwrap().is_none()),
            3 => match self.sample.as_mut().unwrap().step().unwrap() {
                Some(SlotRead::Sample(info)) => {
                    assert_eq!(info.seq, self.expected);
                    self.result = Some(info);
                }
                other => panic!("ring reader returned {other:?}"),
            },
            4 => {
                world.tail_region.set_tail(self.expected);
                world.tail_region.bump_notify();
                if world.tail_region.waiters() != 0 {
                    crate::platform::wake_word(world.tail_region.notify_addr(), u64::MAX);
                }
            }
            _ => panic!("reader stepped past completion"),
        }
        self.next += 1;
    }
}

fn replay_ring(path: &[Action]) {
    let world = World::new(Transport::Ring);
    let mut writer = ring_plan(&world);
    let mut out = [0u8; 8];
    let info = {
        let mut reader = RingReader::new(&mut out);
        for action in path {
            match action {
                Action::Writer => {
                    writer.step().unwrap();
                }
                Action::Reader => reader.step(&world),
            }
        }
        reader.result.unwrap()
    };
    check_info(info, &out[..info.len]);
}

struct PoolWriter<'a> {
    reservation: pool::ReservationPlan,
    publish: pool::PublishPlan<'a>,
    phase: usize,
    fill: usize,
}

impl<'a> PoolWriter<'a> {
    fn new(world: &World, bytes: &'a [u8]) -> Self {
        let reservation = pool_reservation(world);
        let publish = pool_publish_plan(world, &reservation, bytes);
        Self {
            reservation,
            publish,
            phase: 0,
            fill: 0,
        }
    }

    fn step(&mut self, world: &World) {
        match self.phase {
            0 => {
                while self.reservation.step().unwrap() {}
                self.phase = 1;
            }
            1 => {
                fill_frame(
                    world,
                    self.reservation.index,
                    self.reservation.generation,
                    self.fill,
                );
                self.fill += 1;
                if self.fill == NEW.len() {
                    self.phase = 2;
                }
            }
            2 => {
                while self.publish.step().unwrap() && !self.publish.sample_complete() {}
                self.phase = 3;
            }
            3 => {
                for _ in 0..3 {
                    assert!(self.publish.step().unwrap());
                }
                self.phase = 4;
            }
            4 => {
                assert!(self.publish.step().unwrap());
                assert!(!self.publish.step().unwrap());
                self.phase = 5;
            }
            _ => panic!("writer stepped past completion"),
        }
    }
}

struct PoolReader<'s, 'o> {
    subscriber: Option<&'s mut pool::Subscriber>,
    frame: Option<pool::FrameRead<'s>>,
    out: &'o mut [u8],
    next: usize,
    result: Option<pool::FrameInfo>,
}

impl<'s, 'o> PoolReader<'s, 'o> {
    fn new(subscriber: &'s mut pool::Subscriber, out: &'o mut [u8]) -> Self {
        Self {
            subscriber: Some(subscriber),
            frame: None,
            out,
            next: 0,
            result: None,
        }
    }

    fn step(&mut self) {
        match self.next {
            0 => {
                let subscriber = self.subscriber.take().unwrap();
                let frame = subscriber.checkout().unwrap().unwrap();
                self.result = Some(frame.info());
                self.frame = Some(frame);
            }
            1 | 2 => {
                let byte = self.frame.as_ref().unwrap().payload()[self.next - 1];
                self.out[self.next - 1] = byte;
            }
            3 => self.frame.as_ref().unwrap().validate().unwrap(),
            4 => self.frame.take().unwrap().checked_release().unwrap(),
            _ => panic!("reader stepped past completion"),
        }
        self.next += 1;
    }
}

fn replay_pool(path: &[Action]) {
    let world = World::new(Transport::Pool);
    let reservation = pool_reservation(&world);
    let bytes = descriptor_bytes(reservation.index, reservation.generation, NEW.len());
    let mut writer = PoolWriter::new(&world, &bytes);
    let (pool_region, descriptor_region) = world.pool_regions();
    let mut subscriber =
        unsafe { pool::Subscriber::new(pool_region, descriptor_region, world.tail_region) }
            .unwrap();
    let mut out = [0u8; 8];
    let mut reader = PoolReader::new(&mut subscriber, &mut out);
    for action in path {
        match action {
            Action::Writer => writer.step(&world),
            Action::Reader => reader.step(),
        }
    }
    let info = reader.result.unwrap();
    drop(reader);
    check_info(info.sample, &out[..info.sample.len]);
}

fn exhaust_interleavings(transport: Transport) -> usize {
    let (writer, reader) = match transport {
        Transport::Latest => (11, 4),
        Transport::Ring => (11, 5),
        Transport::Pool => (6, 5),
    };
    let mut count = 0;
    let mut path = Vec::new();
    enumerate(writer, reader, &mut path, &mut |path| {
        match transport {
            Transport::Latest => replay_latest(path),
            Transport::Ring => replay_ring(path),
            Transport::Pool => replay_pool(path),
        }
        count += 1;
    });
    assert_eq!(count, choose(writer + reader, reader));
    count
}

fn replay_same_slot(transport: Transport, path: &[Action]) {
    let world = World::new(transport);
    let index = match transport {
        Transport::Latest => world.data_region.latest_index(),
        Transport::Ring => 0,
        Transport::Pool => unreachable!(),
    };
    let mut writer = SampleWrite::new(world.data_region, index, 2, 200, 0, 2, &NEW).unwrap();
    let mut out = [0u8; 8];
    let mut writer_steps = 0usize;
    let mut reader_steps = 0usize;
    let mut writer_at_reader_start = None;
    let mut writer_at_reader_end = None;
    let result = {
        let mut reader = SampleRead::new(world.data_region, index, &mut out).unwrap();
        let mut result = None;
        for action in path {
            match action {
                Action::Writer => {
                    writer.step().unwrap();
                    writer_steps += 1;
                }
                Action::Reader => {
                    if result.is_none() {
                        if reader_steps == 0 {
                            writer_at_reader_start = Some(writer_steps);
                        }
                        reader_steps += 1;
                        if let Some(terminal) = reader.step().unwrap() {
                            writer_at_reader_end = Some(writer_steps);
                            result = Some(terminal);
                        }
                    }
                }
            }
        }
        result.unwrap()
    };
    let w_start = writer_at_reader_start.unwrap();
    let w_end = writer_at_reader_end.unwrap();
    match result {
        SlotRead::Torn => {
            // If the reader started before the writer tombstoned `seq` (`w_start == 0`)
            // and the writer modified the slot before the reader finished (`w_end > 0`),
            // `read_slot` must report `Torn`.
            assert!(w_start == 0 && w_end > 0);
        }
        SlotRead::Empty => {
            // Writer-first overwrite: the reader started after step 0 (tombstone
            // `seq = 0`) and before the final step 8 (`store(seq, 2)`), so it
            // stopped at step 0 without trusting any header or payload bytes.
            assert!((1..8).contains(&w_start));
        }
        SlotRead::Sample(info) => {
            check_info(info, &out[..info.len]);
            if w_start == 0 {
                assert_eq!(w_end, 0);
                assert_eq!(info.seq, 1);
            } else {
                assert_eq!(w_start, 8);
                assert_eq!(info.seq, 2);
            }
        }
    }
}

fn replay_pool_same_slot(path: &[Action]) {
    let world = World::new(Transport::Pool);
    let (pool_region, descriptor_region) = world.pool_regions();
    let mut subscriber =
        unsafe { pool::Subscriber::new(pool_region, descriptor_region, world.tail_region) }
            .unwrap();
    let mut out = [0u8; 8];
    let mut subscriber_slot = Some(&mut subscriber);
    let mut frame: Option<pool::FrameRead<'_>> = None;
    let mut checkout_failed = false;
    let mut release_result = None;
    let mut writer_phase = 0usize;
    let mut reader_phase = 0usize;
    let meta = unsafe { pool_region.base().add(POOL_META_OFFSET) };
    for action in path {
        match action {
            Action::Writer => match writer_phase {
                // Adversarial same-frame reuse: advance generation first, then
                // overwrite payload.  A compliant publisher cannot do this while
                // the descriptor is live; the reader must fail closed if it does.
                0 => unsafe {
                    core::ptr::write_volatile(meta.add(POOL_GENERATION_OFFSET) as *mut u32, 3)
                },
                1 | 2 => unsafe {
                    core::ptr::write_volatile(
                        pool_region.sample(0).add(writer_phase - 1),
                        NEW[writer_phase - 1],
                    )
                },
                _ => unreachable!(),
            },
            Action::Reader => match reader_phase {
                0 => match subscriber_slot.take().unwrap().checkout() {
                    Ok(Some(read)) => frame = Some(read),
                    Ok(None) => panic!("baseline frame disappeared"),
                    Err(crate::Error::Corrupt) => checkout_failed = true,
                    Err(error) => panic!("unexpected checkout error: {error:?}"),
                },
                1 | 2 => {
                    if let Some(read) = frame.as_ref() {
                        out[reader_phase - 1] = read.payload()[reader_phase - 1];
                    }
                }
                3 => {
                    if let Some(read) = frame.as_ref() {
                        let _ = read.validate();
                    }
                }
                4 => {
                    if let Some(read) = frame.take() {
                        release_result = Some(read.checked_release());
                    }
                }
                _ => unreachable!(),
            },
        }
        if matches!(action, Action::Writer) {
            writer_phase += 1;
        } else {
            reader_phase += 1;
        }
    }
    if checkout_failed {
        return;
    }
    match release_result {
        Some(Ok(())) => assert_eq!(&out[..OLD.len()], &OLD),
        Some(Err(crate::Error::Corrupt)) => {}
        other => panic!("unexpected same-frame release result: {other:?}"),
    }
}

fn exhaust_same_slot(transport: Transport) -> usize {
    let mut count = 0;
    let mut path = Vec::new();
    match transport {
        Transport::Latest | Transport::Ring => {
            // Enumerate all writer-first and reader-first interleavings of the
            // 8-step SampleWrite (tombstone, 4 header stores, 2 payload bytes,
            // final release store of `seq`) and 9-step SampleRead.
            enumerate(8, 9, &mut path, &mut |path| {
                replay_same_slot(transport, path);
                count += 1;
            });
            assert_eq!(count, choose(17, 8));
        }
        Transport::Pool => {
            enumerate(3, 5, &mut path, &mut |path| {
                replay_pool_same_slot(path);
                count += 1;
            });
            assert_eq!(count, choose(8, 3));
        }
    }
    count
}

#[test]
fn latest_value_writer_death_at_every_production_step() {
    assert_eq!(exhaust_death(Transport::Latest), 12);
}

#[test]
fn ring_writer_death_at_every_production_step() {
    assert_eq!(exhaust_death(Transport::Ring), 12);
}

#[test]
fn frame_pool_writer_death_at_every_production_step() {
    assert_eq!(exhaust_death(Transport::Pool), 33);
}

#[test]
fn latest_value_small_step_interleavings_are_exhaustive() {
    assert_eq!(exhaust_interleavings(Transport::Latest), 1_365);
}

#[test]
fn ring_small_step_interleavings_are_exhaustive() {
    assert_eq!(exhaust_interleavings(Transport::Ring), 4_368);
}

#[test]
fn frame_pool_small_step_interleavings_are_exhaustive() {
    assert_eq!(exhaust_interleavings(Transport::Pool), 462);
}

#[test]
fn latest_value_same_slot_tears_are_detected() {
    assert_eq!(exhaust_same_slot(Transport::Latest), 24_310);
}

#[test]
fn ring_same_slot_tears_are_detected() {
    assert_eq!(exhaust_same_slot(Transport::Ring), 24_310);
}

#[test]
fn frame_pool_same_frame_reuse_is_detected() {
    assert_eq!(exhaust_same_slot(Transport::Pool), 56);
}
