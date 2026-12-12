#![no_std]
#![no_main]

//! AIOS Robotics Bus Publisher test program (`ROBOTICS_BUS_SPEC.md` §4).

use aios_bus::header::{Config, Kind};
use aios_bus::registry::{Message as RegistryMessage, MsgType};
use aios_bus::schema::schema_id;
use aios_bus::sys::{clock_ns, LatestPublisher, RingPublisher};
use core::sync::atomic::{fence, AtomicU32, AtomicU64, Ordering};
use userlib::{
    clock_ms, clock_ns as user_clock_ns, getpid, handle_close, ipc_create_port, ipc_grant,
    ipc_lookup, ipc_send, out, out_dec, rdtsc, shm_create, shm_info, shm_map, shm_unmap, tsc_hz,
    wait_word, wake_word, yield_, SHM_PROT_READ, SHM_PROT_RW, SHM_RIGHT_GRANT, SHM_RIGHT_READ,
    SHM_RIGHT_WRITE, WAIT_ERR,
};

const HEADER_MAGIC: [u8; 8] = *b"AIOSBUS\0";
const DATA_OFFSET: usize = 4096;
const SAMPLE_HEADER_BYTES: usize = 32;
const SLOT_SIZE: usize = 64;
const OFF_KIND: usize = 0x0C;
const OFF_SCHEMA_ID: usize = 0x10;
const OFF_SCHEMA_VERSION: usize = 0x18;
const OFF_WRITER_ID: usize = 0x30;
const OFF_WRITER_EPOCH: usize = 0x38;
const OFF_SLOT_SIZE: usize = 0x1C;
const OFF_SLOT_COUNT: usize = 0x20;
const OFF_DATA_OFFSET: usize = 0x28;
const OFF_STATE: usize = 0x40;
const OFF_NOTIFY: usize = 0x44;
const OFF_CTRL_LATEST: usize = 0x80; // Kind 1 u32 index
const OFF_CTRL_HEAD: usize = 0x80; // Kind 2 u64 monotonic head
const OFF_CTRL_TAIL: usize = 0x00; // Kind 2 separate tail region u64 tail (followed by u32 wake word at +8)
const OFF_TAIL_NOTIFY: usize = 0x08;

unsafe fn arg_str<'a>(argv: *const *const u8, idx: usize) -> &'a str {
    let p = *argv.add(idx);
    if p.is_null() {
        return "";
    }
    let mut len = 0usize;
    while len < 128 && *p.add(len) != 0 {
        len += 1;
    }
    let bytes = core::slice::from_raw_parts(p, len);
    core::str::from_utf8(bytes).unwrap_or("")
}

fn parse_u64(s: &str, default: u64) -> u64 {
    if s.is_empty() {
        return default;
    }
    let mut v = 0u64;
    for &b in s.as_bytes() {
        if !b.is_ascii_digit() {
            return default;
        }
        v = v.saturating_mul(10).saturating_add((b - b'0') as u64);
    }
    v
}

#[inline]
unsafe fn at_u32(base: u64, off: usize) -> &'static AtomicU32 {
    &*((base + off as u64) as *const AtomicU32)
}

#[inline]
unsafe fn at_u64(base: u64, off: usize) -> &'static AtomicU64 {
    &*((base + off as u64) as *const AtomicU64)
}

#[inline]
fn sample_checksum(seq: u64, tag: u64) -> u64 {
    seq.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ tag ^ 0xA105_B050_5A5A_1234
}

unsafe fn write_header(base: u64, kind: u32, slot_count: u32) {
    let dst = base as *mut u8;
    for (i, &b) in HEADER_MAGIC.iter().enumerate() {
        core::ptr::write_volatile(dst.add(i), b);
    }
    at_u32(base, OFF_KIND).store(kind, Ordering::Relaxed);
    at_u64(base, OFF_SCHEMA_ID).store(0xB051_0001_0001_0001, Ordering::Relaxed);
    at_u64(base, OFF_WRITER_ID).store(getpid(), Ordering::Relaxed);
    at_u64(base, OFF_WRITER_EPOCH).store(1, Ordering::Relaxed);
    at_u32(base, OFF_SLOT_SIZE).store(SLOT_SIZE as u32, Ordering::Relaxed);
    at_u32(base, OFF_SLOT_COUNT).store(slot_count, Ordering::Relaxed);
    at_u64(base, OFF_DATA_OFFSET).store(DATA_OFFSET as u64, Ordering::Relaxed);
    at_u32(base, OFF_NOTIFY).store(0, Ordering::Relaxed);
}

unsafe fn write_sample(slot_base: u64, seq: u64, stamp: u64) {
    let seq_atom = &*(slot_base as *const AtomicU64);
    seq_atom.store(0, Ordering::Release);
    fence(Ordering::Release);
    core::ptr::write_volatile((slot_base + 8) as *mut u64, stamp);
    core::ptr::write_volatile((slot_base + 16) as *mut u32, 32);
    core::ptr::write_volatile((slot_base + 20) as *mut u32, 0);
    core::ptr::write_volatile((slot_base + 24) as *mut u64, seq ^ 0x7777);
    let payload = slot_base + SAMPLE_HEADER_BYTES as u64;
    let w0 = seq ^ 0x1111_2222_3333_4444;
    let w1 = stamp;
    let w2 = sample_checksum(seq, stamp);
    let w3 = !seq;
    core::ptr::write_volatile(payload as *mut u64, w0);
    core::ptr::write_volatile((payload + 8) as *mut u64, w1);
    core::ptr::write_volatile((payload + 16) as *mut u64, w2);
    core::ptr::write_volatile((payload + 24) as *mut u64, w3);
    seq_atom.store(seq, Ordering::Release);
}

fn run_grant_self_test() -> isize {
    // M2-1 made flag bit 0 (SHM_PINNED) valid and raised the page ceiling,
    // so use a genuinely invalid flag bit and an over-cap page count.
    if shm_create(0, 0).is_some() || shm_create(1, 4).is_some() || shm_create(16385, 0).is_some() {
        out("bus_pub: invalid shm_create accepted\n");
        return 1;
    }
    let Some(h) = shm_create(1, 0) else {
        out("bus_pub: shm_create(1, 0) failed\n");
        return 2;
    };
    if shm_map(h, 0, 0).is_some()
        || shm_map(h, 0, 2).is_some()
        || shm_map(h, 0x40_0000, SHM_PROT_RW).is_some()
    {
        out("bus_pub: invalid shm_map accepted\n");
        return 3;
    }
    let Some(va) = shm_map(h, 0, SHM_PROT_RW) else {
        out("bus_pub: shm_map RW failed\n");
        return 4;
    };
    // Double map of same handle/region in same process must fail.
    if shm_map(h, 0, SHM_PROT_RW).is_some() {
        out("bus_pub: duplicate map accepted\n");
        return 5;
    }
    // Unaligned wait address must fail.
    if wait_word(va + 1, 0, 0) != WAIT_ERR {
        out("bus_pub: unaligned wait_word accepted\n");
        return 6;
    }
    if !shm_unmap(h) || shm_unmap(h) {
        out("bus_pub: unmap semantics wrong\n");
        return 7;
    }
    // Remap read-only and verify SYS_WAKE on RO mapping is refused.
    let Some(va_ro) = shm_map(h, 0, SHM_PROT_READ) else {
        out("bus_pub: shm_map RO failed\n");
        return 8;
    };
    if wake_word(va_ro, 1) != WAIT_ERR {
        out("bus_pub: wake_word on RO mapping accepted\n");
        return 9;
    }
    if !handle_close(h) || handle_close(h) {
        out("bus_pub: close semantics wrong\n");
        return 10;
    }
    if shm_map(h, 0, SHM_PROT_READ).is_some() || shm_map(0xDEAD_BEEF, 0, SHM_PROT_READ).is_some() {
        out("bus_pub: closed or forged handle accepted\n");
        return 11;
    }
    let pid = getpid();
    if let Some(h2) = shm_create(1, 0) {
        if ipc_grant(h2, pid, SHM_RIGHT_WRITE).is_some() {
            out("bus_pub: grant to self accepted unexpectedly\n");
            let _ = handle_close(h2);
            return 12;
        }
        let _ = handle_close(h2);
    }
    0
}

fn register_audit_topic(
    req_id: u64,
    registry_pid: u64,
    name: &str,
    epoch: u64,
    _tag: u64,
) -> Result<u64, isize> {
    let sid = schema_id(name, 1);
    let config = Config::latest(sid, 1, 64).with_writer(getpid(), epoch);
    let region_size = config.required_bytes().map_err(|_| 10isize)?.div_ceil(4096) * 4096;
    let publisher = LatestPublisher::create(config).map_err(|_| 11isize)?;
    let granted = ipc_grant(
        publisher.handle(),
        registry_pid,
        SHM_RIGHT_READ | SHM_RIGHT_GRANT,
    )
    .ok_or(12isize)?;
    drop(publisher);
    let mut msg = RegistryMessage::blank(MsgType::Register);
    msg.set_name(name);
    msg.kind = Kind::Latest as u32;
    msg.schema_id = sid;
    msg.schema_version = 1;
    msg.region_size = region_size as u64;
    msg.handle = granted;
    msg.reply_port = 0;
    let req = ipc_lookup(req_id).ok_or(13isize)?;
    let mut buf = [0u8; 256];
    let n = msg.encode(&mut buf).ok_or(14isize)?;
    ipc_send(req, &buf[..n]).ok_or(15isize)?;
    Ok(granted)
}

// ---------------------------------------------------------------------------
// Latency bench (`bus.latency_bench`, `ROBOTICS_BUS_SPEC.md` §10).
//
// Every number this file prints comes from `rdtsc` around the unmodified SDK
// call, except `.memory_only`, which repeats the SDK publish's stores without
// its `SYS_WAKE` so the syscall's share of the cost is separable, and the
// wake-latency stamp, which uses `clock_ns` (`SYS_CLOCK_NS`) so the subscriber
// can subtract it on another CPU without a TSC offset.  Cycles are converted
// with a `clock_ms`-calibrated TSC rate; the guest prints the rate it measured
// rather than assuming the host's.
// ---------------------------------------------------------------------------

const BENCH_SLOT: usize = 64;
const BENCH_PAYLOAD: usize = 32;
const BENCH_REGION_BYTES: usize = 2 * 4096;
const RING_SLOT: usize = 1024 + 32;
const RING_SLOTS: u32 = 64;
const RING_REGION_BYTES: usize = 18 * 4096;

// Control page shared read-write by the bench publisher and subscriber.
const CTL_HZ: usize = 0x00;
const CTL_PHASE: usize = 0x08;
const CTL_ACK: usize = 0x10;
const CTL_READY: usize = 0x28;
const CTL_PUB_MEAN: usize = 0x30;
const CTL_PUB_N: usize = 0x38;
const BENCH_PHASE_RUN: u64 = 2;
const BENCH_PHASE_DONE: u64 = 3;

fn bench_ns(cycles: u64, hz: u64) -> u64 {
    if hz == 0 {
        0
    } else {
        ((cycles as u128 * 1_000_000_000u128) / hz as u128) as u64
    }
}

fn bench_print(tag: &str, cycles: u64, n: u64, hz: u64) {
    out("[BENCH] ");
    out(tag);
    out(" cycles.mean=");
    out_dec(cycles);
    out(" ns.mean=");
    out_dec(bench_ns(cycles, hz));
    out(" n=");
    out_dec(n);
    out("\n");
}

/// Publish with no subscriber at all: the SDK path (including its unconditional
/// `SYS_WAKE`) and then the same stores minus that syscall.
fn run_bench_pub(data_h: u64) -> isize {
    let config = Config::latest(0xBE0C_0001, 1, BENCH_SLOT as u32);
    let mut publisher = match LatestPublisher::open(data_h, BENCH_REGION_BYTES, config) {
        Ok(p) => p,
        Err(_) => {
            out("bus_pub: bench: latest open failed\n");
            return 10;
        }
    };
    let hz = tsc_hz(250);
    out("[BENCH] tsc.hz=");
    out_dec(hz);
    out("\n");

    let payload = [0x5Au8; BENCH_PAYLOAD];
    let mut seq = 0u64;
    for _ in 0..256 {
        seq += 1;
        let _ = publisher.publish(&payload, seq, seq);
    }

    const BLOCKS: u64 = 200;
    const PER_BLOCK: u64 = 1000;
    let mut sum = 0u64;
    let mut block_min = u64::MAX;
    let mut block_max = 0u64;
    for _ in 0..BLOCKS {
        let t0 = rdtsc();
        for _ in 0..PER_BLOCK {
            seq += 1;
            let _ = publisher.publish(&payload, seq, seq);
        }
        let c = rdtsc().wrapping_sub(t0);
        sum += c;
        block_min = block_min.min(c);
        block_max = block_max.max(c);
    }
    let total = BLOCKS * PER_BLOCK;
    bench_print("publish.no_sleeper.sdk", sum / total, total, hz);
    out("[BENCH] publish.no_sleeper.sdk block_min.cycles=");
    out_dec(block_min / PER_BLOCK);
    out(" block_max.cycles=");
    out_dec(block_max / PER_BLOCK);
    out("\n");

    // The same rotation and stores `latest::Publisher::publish` makes, without
    // the trailing `SYS_WAKE`: §10's "zero syscalls" publish path.
    let region = publisher.region();
    let region_base = (region.notify_addr() - OFF_NOTIFY as u64) as usize;
    let latest_word = (region_base + OFF_CTRL_LATEST) as *const AtomicU32;
    let notify_word = region.notify_addr() as *const AtomicU32;
    let mut latest = region.latest_index();
    let mut notify = unsafe { (*notify_word).load(Ordering::Relaxed) };
    for _ in 0..256 {
        seq += 1;
        latest = (latest + 1) & 3;
        let _ = unsafe { region.write_sample(latest, seq, seq, 0, seq, &payload[..]) };
        unsafe { (*latest_word).store(latest, Ordering::Release) };
        notify = notify.wrapping_add(1);
        unsafe { (*notify_word).store(notify, Ordering::Release) };
    }
    let mut sum = 0u64;
    for _ in 0..BLOCKS {
        let t0 = rdtsc();
        for _ in 0..PER_BLOCK {
            seq += 1;
            latest = (latest + 1) & 3;
            let _ = unsafe { region.write_sample(latest, seq, seq, 0, seq, &payload[..]) };
            unsafe { (*latest_word).store(latest, Ordering::Release) };
            notify = notify.wrapping_add(1);
            unsafe { (*notify_word).store(notify, Ordering::Release) };
        }
        sum += rdtsc().wrapping_sub(t0);
    }
    bench_print("publish.no_sleeper.memory_only", sum / total, total, hz);

    // One trivial syscall, measured the same way: the yardstick that says
    // whether a per-publish cost could be hiding a kernel entry.
    const SYS_ITERS: u64 = 20_000;
    let mut sink = 0u64;
    let t0 = rdtsc();
    for _ in 0..SYS_ITERS {
        sink = sink.wrapping_add(getpid());
    }
    let sys_cycles = rdtsc().wrapping_sub(t0) / SYS_ITERS;
    bench_print("syscall.getpid", sys_cycles, SYS_ITERS, hz);
    if sink == 0 {
        out("bus_pub: bench: impossible pid\n");
    }

    // The exact syscall `publish` issues, on the same word, with no waiter.
    let notify = region.notify_addr();
    let t0 = rdtsc();
    for _ in 0..SYS_ITERS {
        let _ = wake_word(notify, u64::MAX);
    }
    let wake_cycles = rdtsc().wrapping_sub(t0) / SYS_ITERS;
    bench_print("syscall.wake_no_waiter", wake_cycles, SYS_ITERS, hz);
    0
}

/// Publish exactly one sample and leave: the read bench needs a region with a
/// sample in it, and the subscriber's handle keeps the region alive after this
/// process exits.
fn run_bench_seed(data_h: u64) -> isize {
    let config = Config::latest(0xBE0C_0001, 1, BENCH_SLOT as u32);
    let mut publisher = match LatestPublisher::open(data_h, BENCH_REGION_BYTES, config) {
        Ok(p) => p,
        Err(_) => return 10,
    };
    let payload = [0x5Au8; BENCH_PAYLOAD];
    let _ = publisher.publish(&payload, 1, 1);
    0
}

/// Publisher half of the wake-latency bench: one sample in flight at a time,
/// each stamped before `publish` so the subscriber can time publish→running.
fn run_bench_wake_pub(data_h: u64, ctl_h: u64, n: u64) -> isize {
    let config = Config::latest(0xBE0C_0001, 1, BENCH_SLOT as u32);
    let mut publisher = match LatestPublisher::open(data_h, BENCH_REGION_BYTES, config) {
        Ok(p) => p,
        Err(_) => return 10,
    };
    let Some(ctl) = shm_map(ctl_h, 0, SHM_PROT_RW) else {
        return 11;
    };
    let hz = tsc_hz(250);
    out("[BENCH] wake.pub hz=");
    out_dec(hz);
    out("\n");
    unsafe {
        at_u64(ctl, CTL_HZ).store(hz, Ordering::Release);
    }
    // Yield-poll for the subscriber: the rendezvous direction (subscriber wakes
    // publisher) is not what this bench measures, and a parked waiter here
    // makes a failure look like a hang.  yield_() still lets the caller spawn
    // the subscriber on this CPU.
    let ready_deadline = clock_ms().saturating_add(30_000);
    loop {
        if unsafe { at_u64(ctl, CTL_READY).load(Ordering::Acquire) } != 0 {
            break;
        }
        if clock_ms() > ready_deadline {
            out("bus_pub: bench: subscriber never set ready\n");
            return 12;
        }
        yield_();
    }
    unsafe {
        at_u64(ctl, CTL_HZ).store(hz, Ordering::Release);
        at_u64(ctl, CTL_PHASE).store(BENCH_PHASE_RUN, Ordering::Release);
    }
    out("[BENCH] wake.pub run\n");

    let payload = [0x5Au8; BENCH_PAYLOAD];
    let mut sum = 0u64;
    let mut sent = 0u64;
    for seq in 1..=n {
        // Stamp in kernel nanoseconds (`SYS_CLOCK_NS`), the same clock the
        // subscriber reads after the wake, so no cross-vCPU TSC offset is
        // needed at all.
        let t_ns = user_clock_ns();
        if seq <= 4 {
            out("[BENCH] wake.pub pub ");
            out_dec(seq);
            out("\n");
        }
        let _ = publisher.publish(&payload, t_ns, seq);
        let t0 = rdtsc();
        let deadline = t0.saturating_add(hz.saturating_mul(2));
        unsafe {
            while at_u64(ctl, CTL_ACK).load(Ordering::Acquire) < seq {
                if rdtsc() > deadline {
                    out("bus_pub: bench: subscriber fell behind at seq=");
                    out_dec(seq);
                    out("\n");
                    at_u64(ctl, CTL_PUB_N).store(seq, Ordering::Release);
                    at_u64(ctl, CTL_PHASE).store(BENCH_PHASE_DONE, Ordering::Release);
                    return 13;
                }
                core::hint::spin_loop();
            }
        }
        sum += rdtsc().wrapping_sub(t0);
        if seq <= 4 {
            out("[BENCH] wake.pub acked ");
            out_dec(seq);
            out("\n");
        }
        sent = seq;
    }
    unsafe {
        // The subscriber prints the result line (one writer per phase keeps the
        // serial log parseable); hand it the publisher-side cost through the
        // control page.
        at_u64(ctl, CTL_PUB_MEAN).store(sum / sent.max(1), Ordering::Release);
        at_u64(ctl, CTL_PUB_N).store(sent, Ordering::Release);
        at_u64(ctl, CTL_PHASE).store(BENCH_PHASE_DONE, Ordering::Release);
    }
    // Let the subscriber print before this process exits and the console
    // interleaves two writers again.
    let done_deadline = rdtsc().saturating_add(hz.saturating_mul(5));
    unsafe {
        while at_u64(ctl, CTL_ACK).load(Ordering::Acquire) < u64::MAX {
            if rdtsc() > done_deadline {
                break;
            }
            core::hint::spin_loop();
        }
    }
    let _ = shm_unmap(ctl_h);
    0
}

/// Ring publisher for the frame hand-off proxy: a 16-byte descriptor, then a
/// 1024-byte payload, into the same ring geometry.
fn run_bench_ring_pub(data_h: u64, tail_h: u64, n_small: u64, n_big: u64) -> isize {
    let config = Config::ring(0xBE0C_0002, 1, RING_SLOT as u32, RING_SLOTS);
    let mut publisher = match RingPublisher::open(data_h, RING_REGION_BYTES, tail_h, config) {
        Ok(p) => p,
        Err(_) => {
            out("bus_pub: bench: ring open failed\n");
            return 10;
        }
    };
    let hz = tsc_hz(250);
    out("[BENCH] tsc.hz=");
    out_dec(hz);
    out("\n");

    let small = [0x11u8; 16];
    let big = [0x22u8; 1024];
    let (mut sum_small, mut sum_big) = (0u64, 0u64);
    let mut seq = 0u64;
    for i in 0..(n_small + n_big) {
        seq += 1;
        let payload: &[u8] = if i < n_small { &small[..] } else { &big[..] };
        let mut spins = 0u64;
        loop {
            let t0 = rdtsc();
            match publisher.publish(payload, seq, seq) {
                Ok(_) => {
                    let d = rdtsc().wrapping_sub(t0);
                    if i < n_small {
                        sum_small += d;
                    } else {
                        sum_big += d;
                    }
                    break;
                }
                Err(_) => {
                    spins += 1;
                    if spins > 50_000_000 {
                        out("bus_pub: bench: ring never drained\n");
                        return 11;
                    }
                    core::hint::spin_loop();
                }
            }
        }
    }
    // Wait for the consumer to take the last sample so the two ring lines are
    // the only writers on the serial port in this phase.
    let drain_deadline = rdtsc().saturating_add(hz.saturating_mul(20));
    while publisher.tail() < seq {
        if rdtsc() > drain_deadline {
            out("bus_pub: bench: ring consumer stalled at tail=");
            out_dec(publisher.tail());
            out("\n");
            break;
        }
        core::hint::spin_loop();
    }
    bench_print(
        "publish.ring.desc16",
        sum_small / n_small.max(1),
        n_small,
        hz,
    );
    bench_print(
        "publish.ring.payload1024",
        sum_big / n_big.max(1),
        n_big,
        hz,
    );
    out("[BENCH] read.ring count=");
    out_dec(publisher.tail());
    out("\n");
    0
}

#[no_mangle]
pub extern "C" fn prog_main(argc: isize, argv: *const *const u8) -> isize {
    if argc < 2 {
        return 2;
    }
    let mode = unsafe { arg_str(argv, 1) };
    match mode {
        "grant_self_test" => run_grant_self_test(),
        "k1" => {
            if argc < 4 {
                return 2;
            }
            let h = parse_u64(unsafe { arg_str(argv, 2) }, 0);
            let count = parse_u64(unsafe { arg_str(argv, 3) }, 1);
            let Some(va) = shm_map(h, 0, SHM_PROT_RW) else {
                return 10;
            };
            unsafe {
                write_header(va, 1, 4);
                at_u32(va, OFF_CTRL_LATEST).store(0, Ordering::Relaxed);
                fence(Ordering::Release);
                at_u32(va, OFF_STATE).store(1, Ordering::Release);
                let _ = wake_word(va + OFF_NOTIFY as u64, u64::MAX);

                let mut buf_idx = 0usize;
                for seq in 1..=count {
                    let latest = at_u32(va, OFF_CTRL_LATEST).load(Ordering::Relaxed) as usize;
                    buf_idx = (buf_idx + 1) & 3;
                    if buf_idx == latest {
                        buf_idx = (buf_idx + 1) & 3;
                    }
                    let slot = va + DATA_OFFSET as u64 + (buf_idx * SLOT_SIZE) as u64;
                    write_sample(slot, seq, seq.wrapping_mul(1000));
                    fence(Ordering::Release);
                    at_u32(va, OFF_CTRL_LATEST).store(buf_idx as u32, Ordering::Release);
                    let _ = at_u32(va, OFF_NOTIFY).fetch_add(1, Ordering::AcqRel);
                    if (seq & 0xFF) == 0 || seq <= 4 || seq == count {
                        let _ = wake_word(va + OFF_NOTIFY as u64, u64::MAX);
                    }
                }
                at_u32(va, OFF_STATE).store(2, Ordering::Release);
                let _ = at_u32(va, OFF_NOTIFY).fetch_add(1, Ordering::AcqRel);
                let _ = wake_word(va + OFF_NOTIFY as u64, u64::MAX);
            }
            let _ = shm_unmap(h);
            let _ = handle_close(h);
            0
        }
        "k2" => {
            if argc < 5 {
                return 2;
            }
            let data_h = parse_u64(unsafe { arg_str(argv, 2) }, 0);
            let tail_h = parse_u64(unsafe { arg_str(argv, 3) }, 0);
            let count = parse_u64(unsafe { arg_str(argv, 4) }, 1);
            let Some(data_va) = shm_map(data_h, 0, SHM_PROT_RW) else {
                return 10;
            };
            let Some(tail_va) = shm_map(tail_h, 0, SHM_PROT_READ) else {
                return 11;
            };
            const RING_SLOTS: u64 = 64;
            unsafe {
                write_header(data_va, 2, RING_SLOTS as u32);
                at_u64(data_va, OFF_CTRL_HEAD).store(0, Ordering::Relaxed);
                fence(Ordering::Release);
                at_u32(data_va, OFF_STATE).store(1, Ordering::Release);
                let _ = wake_word(data_va + OFF_NOTIFY as u64, u64::MAX);

                let mut head = 0u64;
                for seq in 1..=count {
                    loop {
                        let tail = at_u64(tail_va, OFF_CTRL_TAIL).load(Ordering::Acquire);
                        if head.wrapping_sub(tail) < RING_SLOTS {
                            break;
                        }
                        let tw = at_u32(tail_va, OFF_TAIL_NOTIFY).load(Ordering::Acquire);
                        let now = clock_ms();
                        let _ = wait_word(tail_va + OFF_TAIL_NOTIFY as u64, tw, now + 50);
                    }
                    let slot_idx = (head & (RING_SLOTS - 1)) as usize;
                    let slot = data_va + DATA_OFFSET as u64 + (slot_idx * SLOT_SIZE) as u64;
                    write_sample(slot, seq, seq.wrapping_mul(100));
                    head += 1;
                    fence(Ordering::Release);
                    at_u64(data_va, OFF_CTRL_HEAD).store(head, Ordering::Release);
                    let _ = at_u32(data_va, OFF_NOTIFY).fetch_add(1, Ordering::AcqRel);
                    let _ = wake_word(data_va + OFF_NOTIFY as u64, 1);
                }
                at_u32(data_va, OFF_STATE).store(2, Ordering::Release);
                let _ = wake_word(data_va + OFF_NOTIFY as u64, u64::MAX);
                // Let consumer drain cleanly before exiting.
                let start = clock_ms();
                while at_u64(tail_va, OFF_CTRL_TAIL).load(Ordering::Acquire) < count {
                    if clock_ms().saturating_sub(start) > 5000 {
                        out("bus_pub: k2 drain timeout\n");
                        return 12;
                    }
                    let tw = at_u32(tail_va, OFF_TAIL_NOTIFY).load(Ordering::Acquire);
                    let _ = wait_word(tail_va + OFF_TAIL_NOTIFY as u64, tw, clock_ms() + 20);
                }
            }
            let _ = shm_unmap(tail_h);
            let _ = handle_close(tail_h);
            let _ = shm_unmap(data_h);
            let _ = handle_close(data_h);
            0
        }
        "exit_hold" => {
            if argc < 3 {
                return 2;
            }
            let h = parse_u64(unsafe { arg_str(argv, 2) }, 0);
            let Some(va) = shm_map(h, 0, SHM_PROT_RW) else {
                return 10;
            };
            unsafe {
                at_u32(va, 0).store(0xCAFE_1234, Ordering::Release);
            }
            for _ in 0..8 {
                let _ = yield_();
            }
            out("bus_pub: exit_hold pid=");
            out_dec(getpid());
            out("\n");
            // Deliberately exit without calling unmap/close to test reap cleanup!
            0
        }
        "shm_info_test" => {
            let Some(h) = shm_create(1, 0) else {
                return 10;
            };
            if shm_info(h) != Some(4096) {
                return 11;
            }
            if shm_info(0xDEAD_BEEF).is_some() {
                return 12;
            }
            let Some(va) = shm_map(h, 0, SHM_PROT_RW) else {
                return 13;
            };
            if shm_info(h) != Some(4096) {
                return 14;
            }
            // Header geometry is publisher-controlled and must not change the
            // kernel-authoritative answer.
            unsafe {
                write_header(va, 1, 4);
            }
            if shm_info(h) != Some(4096) {
                return 15;
            }
            let Some(port) = ipc_create_port() else {
                return 16;
            };
            if shm_info(port).is_some() {
                return 17;
            }
            let _ = handle_close(port);
            if !shm_unmap(h) || !handle_close(h) {
                return 19;
            }
            if shm_info(h).is_some() {
                return 20;
            }
            0
        }
        "clock_ns_probe" => {
            if argc < 4 {
                return 2;
            }
            let h = parse_u64(unsafe { arg_str(argv, 2) }, 0);
            let rounds = parse_u64(unsafe { arg_str(argv, 3) }, 128) as u32;
            let Some(va) = shm_map(h, 0, SHM_PROT_RW) else {
                return 10;
            };
            let mut prev = user_clock_ns();
            if prev == 0 {
                let _ = shm_unmap(h);
                let _ = handle_close(h);
                return 11;
            }
            let mut min_pos_delta = u64::MAX;
            for _ in 0..64 {
                for _ in 0..32 {
                    core::hint::spin_loop();
                }
                let now = clock_ns();
                if now < prev {
                    let _ = shm_unmap(h);
                    let _ = handle_close(h);
                    return 12;
                }
                let d = now - prev;
                if d > 0 && d < min_pos_delta {
                    min_pos_delta = d;
                }
                prev = now;
            }
            if min_pos_delta == 0 || min_pos_delta >= 1_000_000 {
                let _ = shm_unmap(h);
                let _ = handle_close(h);
                return 13;
            }
            unsafe {
                at_u64(va, 0x10).store(min_pos_delta, Ordering::Release);
            }
            let turn = unsafe { at_u32(va, 0x00) };
            let abort = unsafe { at_u32(va, 0x04) };
            let last_ns = unsafe { at_u64(va, 0x08) };
            for r in 1..=rounds {
                let want = r * 2 - 1;
                let mut spins = 0usize;
                while turn.load(Ordering::Acquire) != want {
                    if abort.load(Ordering::Acquire) != 0 {
                        let _ = shm_unmap(h);
                        let _ = handle_close(h);
                        return 15;
                    }
                    spins = spins.wrapping_add(1);
                    if (spins & 0xFFF) == 0 {
                        yield_();
                    } else {
                        core::hint::spin_loop();
                    }
                }
                let before = last_ns.load(Ordering::Acquire);
                let now = clock_ns();
                if now < before {
                    let _ = shm_unmap(h);
                    let _ = handle_close(h);
                    return 14;
                }
                last_ns.store(now, Ordering::Release);
                turn.store(r * 2, Ordering::Release);
            }
            if !shm_unmap(h) || !handle_close(h) {
                return 16;
            }
            0
        }
        "grant_pid" => {
            // Audit helper: pass a packed process identity through SYS_IPC_GRANT.
            // The kernel must reject a stale generation instead of truncating it.
            if argc < 5 {
                return 2;
            }
            let h = parse_u64(unsafe { arg_str(argv, 2) }, 0);
            let target = parse_u64(unsafe { arg_str(argv, 3) }, 0);
            let rights = parse_u64(unsafe { arg_str(argv, 4) }, 0);
            if ipc_grant(h, target, rights).is_some() {
                0
            } else {
                1
            }
        }
        "map_guard" => {
            // Audit helper: the deliberately unmapped stack guard is not a free
            // SHM hint, even though its PTE is absent.
            let Some(h) = shm_create(1, 0) else {
                return 10;
            };
            let mapped = shm_map(h, 0x0000_7fff_fef0_0000, SHM_PROT_RW);
            let _ = handle_close(h);
            if mapped.is_some() {
                1
            } else {
                0
            }
        }
        "handle_alias" => {
            // Audit helper: bits above the packed handle's defined width must
            // not alias the same live capability.
            let Some(h) = shm_create(1, 0) else {
                return 10;
            };
            let mapped = shm_map(h | (1u64 << 39), 0, SHM_PROT_RW);
            let _ = handle_close(h);
            if mapped.is_some() {
                1
            } else {
                0
            }
        }
        "registry_admission" => {
            if argc < 5 {
                return 2;
            }
            let req_id = parse_u64(unsafe { arg_str(argv, 2) }, 0);
            let registry_pid = parse_u64(unsafe { arg_str(argv, 3) }, 0);
            let epoch = parse_u64(unsafe { arg_str(argv, 4) }, 1);
            let names = [
                "robot/audit/admit0",
                "robot/audit/admit1",
                "robot/audit/admit2",
                "robot/audit/admit3",
                "robot/audit/admit4",
            ];
            let mut first_handle = 0;
            for (i, name) in names.iter().enumerate() {
                match register_audit_topic(req_id, registry_pid, name, epoch, i as u64) {
                    Ok(handle) => {
                        if i == 0 {
                            first_handle = handle;
                        }
                    }
                    Err(code) => return code,
                }
            }
            let mut msg = RegistryMessage::blank(MsgType::Unregister);
            msg.set_name(names[0]);
            msg.handle = first_handle;
            msg.region_size = epoch;
            let Some(req) = ipc_lookup(req_id) else {
                return 20;
            };
            let mut buf = [0u8; 256];
            let Some(n) = msg.encode(&mut buf) else {
                return 21;
            };
            if ipc_send(req, &buf[..n]).is_none() {
                return 22;
            }
            if let Err(code) = register_audit_topic(req_id, registry_pid, names[4], epoch, 5) {
                return code;
            }
            0
        }
        "registry_bad_size" => {
            // Audit helper: register a one-page region while claiming the two
            // pages required by the Latest geometry stored in its header.
            if argc < 6 {
                return 2;
            }
            let req_id = parse_u64(unsafe { arg_str(argv, 2) }, 0);
            let registry_pid = parse_u64(unsafe { arg_str(argv, 3) }, 0);
            let name = unsafe { arg_str(argv, 4) };
            let version = parse_u64(unsafe { arg_str(argv, 5) }, 1) as u32;
            let sid = schema_id(name, version);
            let Some(h) = shm_create(1, 0) else {
                return 10;
            };
            let Some(va) = shm_map(h, 0, SHM_PROT_RW) else {
                let _ = handle_close(h);
                return 11;
            };
            unsafe {
                write_header(va, 1, 4);
                at_u64(va, OFF_SCHEMA_ID).store(sid, Ordering::Relaxed);
                at_u32(va, OFF_SCHEMA_VERSION).store(version, Ordering::Relaxed);
            }
            let Some(granted) = ipc_grant(h, registry_pid, SHM_RIGHT_READ | SHM_RIGHT_GRANT) else {
                let _ = handle_close(h);
                return 12;
            };
            let mut msg = RegistryMessage::blank(MsgType::Register);
            msg.set_name(name);
            msg.kind = Kind::Latest as u32;
            msg.schema_id = sid;
            msg.schema_version = version;
            msg.region_size = 8192;
            msg.handle = granted;
            msg.reply_port = 0;
            let Some(req) = ipc_lookup(req_id) else {
                return 13;
            };
            let mut buf = [0u8; 256];
            let Some(n) = msg.encode(&mut buf) else {
                return 14;
            };
            if ipc_send(req, &buf[..n]).is_none() {
                return 15;
            }
            0
        }
        "registry_wrong_writer" => {
            // Audit helper: present a valid region whose header writer does not
            // match the kernel-stamped sender. The registry must refuse it
            // without closing the unauthenticated granted handle.
            if argc < 5 {
                return 2;
            }
            let req_id = parse_u64(unsafe { arg_str(argv, 2) }, 0);
            let registry_pid = parse_u64(unsafe { arg_str(argv, 3) }, 0);
            let name = unsafe { arg_str(argv, 4) };
            let version = 1u32;
            let sid = schema_id(name, version);
            let Some(h) = shm_create(2, 0) else {
                return 10;
            };
            let Some(va) = shm_map(h, 0, SHM_PROT_RW) else {
                let _ = handle_close(h);
                return 11;
            };
            unsafe {
                write_header(va, 1, 4);
                at_u64(va, OFF_SCHEMA_ID).store(sid, Ordering::Relaxed);
                at_u32(va, OFF_SCHEMA_VERSION).store(version, Ordering::Relaxed);
                let forged = (getpid() as u16).wrapping_add(1) as u64;
                at_u64(va, OFF_WRITER_ID).store(forged.max(1), Ordering::Relaxed);
            }
            let Some(granted) = ipc_grant(h, registry_pid, SHM_RIGHT_READ | SHM_RIGHT_GRANT) else {
                let _ = handle_close(h);
                return 12;
            };
            let mut msg = RegistryMessage::blank(MsgType::Register);
            msg.set_name(name);
            msg.kind = Kind::Latest as u32;
            msg.schema_id = sid;
            msg.schema_version = version;
            msg.region_size = 8192;
            msg.handle = granted;
            let Some(req) = ipc_lookup(req_id) else {
                return 13;
            };
            let mut buf = [0u8; 256];
            let Some(n) = msg.encode(&mut buf) else {
                return 14;
            };
            if ipc_send(req, &buf[..n]).is_none() {
                return 15;
            }
            0
        }
        "registry" => {
            // Register a Kind 1 topic with the registry service, then publish one
            // sample for the subscriber it hands a read-only handle to.
            // argv: registry <req-port> <registry-pid> <name> <version> <slot> <epoch> <tag>
            if argc < 9 {
                return 2;
            }
            let req_id = parse_u64(unsafe { arg_str(argv, 2) }, 0);
            let registry_pid = parse_u64(unsafe { arg_str(argv, 3) }, 0);
            let name = unsafe { arg_str(argv, 4) };
            let version = parse_u64(unsafe { arg_str(argv, 5) }, 1) as u32;
            let slot_size = parse_u64(unsafe { arg_str(argv, 6) }, 64) as u32;
            let epoch = parse_u64(unsafe { arg_str(argv, 7) }, 1);
            let tag = parse_u64(unsafe { arg_str(argv, 8) }, 0x1234);

            let sid = schema_id(name, version);
            let config = Config::latest(sid, version, slot_size).with_writer(getpid(), epoch);
            let Ok(req_bytes) = config.required_bytes() else {
                return 10;
            };
            // What the region actually occupies: whole pages, which is exactly
            // what `SYS_SHM_CREATE(pages)` reserved.  This is the size the
            // registry records and hands to subscribers.
            let region_size = req_bytes.div_ceil(4096) * 4096;
            let mut publisher = match LatestPublisher::create(config) {
                Ok(p) => p,
                Err(_) => {
                    out("bus_pub: registry: create failed\n");
                    return 11;
                }
            };
            let Some(granted) = ipc_grant(
                publisher.handle(),
                registry_pid,
                SHM_RIGHT_READ | SHM_RIGHT_GRANT,
            ) else {
                out("bus_pub: registry: grant to registry failed\n");
                return 12;
            };
            let mut msg = RegistryMessage::blank(MsgType::Register);
            msg.set_name(name);
            msg.kind = Kind::Latest as u32;
            msg.schema_id = sid;
            msg.schema_version = version;
            msg.region_size = region_size as u64;
            msg.handle = granted;
            msg.reply_port = 0;
            let Some(req) = ipc_lookup(req_id) else {
                return 13;
            };
            let mut buf = [0u8; 256];
            let Some(n) = msg.encode(&mut buf) else {
                return 14;
            };
            if ipc_send(req, &buf[..n]).is_none() {
                out("bus_pub: registry: send failed\n");
                return 15;
            }

            let mut payload = [0u8; 16];
            payload[..8].copy_from_slice(b"REGISTRY");
            payload[8..].copy_from_slice(&tag.to_le_bytes());
            if publisher.publish(&payload, clock_ns(), tag).is_err() {
                out("bus_pub: registry: publish failed\n");
                return 16;
            }
            0
        }
        "bench_pub" => {
            if argc < 3 {
                return 2;
            }
            run_bench_pub(parse_u64(unsafe { arg_str(argv, 2) }, 0))
        }
        "bench_seed" => {
            if argc < 3 {
                return 2;
            }
            run_bench_seed(parse_u64(unsafe { arg_str(argv, 2) }, 0))
        }
        "bench_wake_pub" => {
            if argc < 5 {
                return 2;
            }
            run_bench_wake_pub(
                parse_u64(unsafe { arg_str(argv, 2) }, 0),
                parse_u64(unsafe { arg_str(argv, 3) }, 0),
                parse_u64(unsafe { arg_str(argv, 4) }, 1),
            )
        }
        "bench_ring_pub" => {
            if argc < 6 {
                return 2;
            }
            run_bench_ring_pub(
                parse_u64(unsafe { arg_str(argv, 2) }, 0),
                parse_u64(unsafe { arg_str(argv, 3) }, 0),
                parse_u64(unsafe { arg_str(argv, 4) }, 1),
                parse_u64(unsafe { arg_str(argv, 5) }, 1),
            )
        }
        _ => 2,
    }
}
