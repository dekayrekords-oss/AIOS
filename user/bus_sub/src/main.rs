#![no_std]
#![no_main]

//! AIOS Robotics Bus Subscriber test program (`ROBOTICS_BUS_SPEC.md` §4).

use aios_bus::registry::{Message as RegistryMessage, MsgType, Status};
use aios_bus::ring::Read as RingRead;
use aios_bus::schema::{schema_id, SchemaExpectation};
use aios_bus::sys::{clock_ns, LatestSubscriber, RingSubscriber};
use aios_bus::LatestSample;
use core::sync::atomic::{fence, AtomicU32, AtomicU64, Ordering};
use userlib::{
    clock_ms, getpid, handle_close, ipc_grant, ipc_lookup, ipc_recv_deadline, ipc_send, out,
    out_dec, rdtsc, shm_info, shm_map, shm_unmap, sleep_ticks, tsc_hz, wait_word, wake_word,
    RecvOutcome, IPC_RIGHT_SEND, SHM_PROT_READ, SHM_PROT_RW, SHM_RIGHT_READ, SHM_RIGHT_WRITE,
    WAIT_CANCELLED, WAIT_DIFFERED, WAIT_ERR, WAIT_TIMED_OUT, WAIT_WOKEN,
};

const DATA_OFFSET: usize = 4096;
const SAMPLE_HEADER_BYTES: usize = 32;
const SLOT_SIZE: usize = 64;
const OFF_STATE: usize = 0x40;
const OFF_NOTIFY: usize = 0x44;
const OFF_CTRL_LATEST: usize = 0x80;
const OFF_CTRL_HEAD: usize = 0x80;
const OFF_CTRL_TAIL: usize = 0x00;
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

unsafe fn verify_slot_payload(slot_base: u64) -> Option<u64> {
    let seq_atom = &*(slot_base as *const AtomicU64);
    let seq1 = seq_atom.load(Ordering::Acquire);
    if seq1 == 0 {
        return None;
    }
    let stamp = core::ptr::read_volatile((slot_base + 8) as *const u64);
    let payload = slot_base + SAMPLE_HEADER_BYTES as u64;
    let w0 = core::ptr::read_volatile(payload as *const u64);
    let w1 = core::ptr::read_volatile((payload + 8) as *const u64);
    let w2 = core::ptr::read_volatile((payload + 16) as *const u64);
    let w3 = core::ptr::read_volatile((payload + 24) as *const u64);
    fence(Ordering::Acquire);
    let seq2 = seq_atom.load(Ordering::Acquire);
    if seq1 != seq2 {
        return None;
    }
    if w0 != (seq1 ^ 0x1111_2222_3333_4444)
        || w1 != stamp
        || w2 != sample_checksum(seq1, stamp)
        || w3 != !seq1
    {
        return None;
    }
    Some(seq1)
}

// ---------------------------------------------------------------------------
// Latency bench (`bus.latency_bench`, `ROBOTICS_BUS_SPEC.md` §10).
// The control-page offsets and phase values must match `bus_pub`'s.
// ---------------------------------------------------------------------------

const CTL_HZ: usize = 0x00;
const CTL_PHASE: usize = 0x08;
const CTL_ACK: usize = 0x10;
const CTL_READY: usize = 0x28;
const CTL_PUB_MEAN: usize = 0x30;
const CTL_PUB_N: usize = 0x38;
const BENCH_PHASE_DONE: u64 = 3;

/// Latency histogram: 8192 buckets of 128 ns, so the range covers ~1 M ns
/// and overflow is counted.
const HIST_BUCKETS: usize = 8192;
const LAT_BUCKET: u64 = 128;
/// Samples acknowledged but not recorded: the first samples still race the
/// publisher's serial prints and the offset-free clock's first floors.
const WARMUP: u64 = 64;

fn bench_ns(cycles: u64, hz: u64) -> u64 {
    if hz == 0 {
        0
    } else {
        ((cycles as u128 * 1_000_000_000u128) / hz as u128) as u64
    }
}

fn hist_percentile(hist: &[u32], count: u64, pct: u64) -> u64 {
    let target = (count * pct + 99) / 100;
    let mut cum = 0u64;
    for (i, &c) in hist.iter().enumerate() {
        cum += c as u64;
        if cum >= target {
            return (i as u64 + 1) * LAT_BUCKET;
        }
    }
    HIST_BUCKETS as u64 * LAT_BUCKET
}

/// Read the newest sample `n` times, timing the unmodified SDK call.
fn run_bench_read(data_h: u64, n: u64) -> isize {
    let subscriber = match unsafe { LatestSubscriber::open(data_h, None) } {
        Ok(s) => s,
        Err(_) => {
            out("bus_sub: bench: latest open failed\n");
            return 10;
        }
    };
    let hz = tsc_hz(250);
    out("[BENCH] tsc.hz=");
    out_dec(hz);
    out("\n");

    let mut sample = [0u8; 32];
    for _ in 0..1000 {
        let _ = subscriber.latest(0, &mut sample);
    }
    const PER_BLOCK: u64 = 1000;
    let blocks = (n / PER_BLOCK).max(1);
    let mut sum = 0u64;
    let mut block_min = u64::MAX;
    let mut block_max = 0u64;
    for _ in 0..blocks {
        let t0 = rdtsc();
        for _ in 0..PER_BLOCK {
            let _ = subscriber.latest(0, &mut sample);
        }
        let c = rdtsc().wrapping_sub(t0);
        sum += c;
        block_min = block_min.min(c);
        block_max = block_max.max(c);
    }
    let total = blocks * PER_BLOCK;
    out("[BENCH] read.latest.sdk cycles.mean=");
    out_dec(sum / total);
    out(" ns.mean=");
    out_dec(bench_ns(sum / total, hz));
    out(" n=");
    out_dec(total);
    out(" retries=");
    out_dec(subscriber.retry_count());
    out(" block_min.cycles=");
    out_dec(block_min / PER_BLOCK);
    out(" block_max.cycles=");
    out_dec(block_max / PER_BLOCK);
    out("\n");
    0
}

/// Subscriber half of the wake-latency bench: park on the topic's notify word,
/// read kernel nanoseconds (`SYS_CLOCK_NS`) at the moment the wake is handled,
/// and subtract the publisher's pre-publish stamp from the same clock.
fn run_bench_wake_sub(data_h: u64, ctl_h: u64, n: u64) -> isize {
    let subscriber = match unsafe { LatestSubscriber::open(data_h, None) } {
        Ok(s) => s,
        Err(_) => {
            out("bus_sub: bench: latest open failed\n");
            return 10;
        }
    };
    let Some(ctl) = shm_map(ctl_h, 0, SHM_PROT_RW) else {
        return 11;
    };
    let join = clock_ms();
    let hz = loop {
        let hz = unsafe { at_u64(ctl, CTL_HZ).load(Ordering::Acquire) };
        if hz != 0 {
            break hz;
        }
        if clock_ms().saturating_sub(join) > 20_000 {
            out("bus_sub: bench: publisher never started\n");
            return 12;
        }
        core::hint::spin_loop();
    };
    unsafe {
        at_u64(ctl, CTL_READY).store(1, Ordering::Release);
    }
    // Wake a parked publisher if one is waiting; the yielding poll in bus_pub
    // needs no wake and treats this as harmless.
    let _ = wake_word(ctl + CTL_READY as u64, 1);
    out("[BENCH] wake.sub joined\n");

    let mut hist = [0u32; HIST_BUCKETS];
    let mut count = 0u64;
    let mut overflow = 0u64;
    let mut min_lat = u64::MAX;
    let mut max_lat = 0u64;
    let mut last_seq = 0u64;
    let mut sample = [0u8; 32];
    let mut deadline_waits = 0u64;
    let mut changed_waits = 0u64;
    let mut next_hb_tsc = rdtsc().saturating_add(hz.saturating_mul(5));
    let notify_addr = subscriber.region().notify_addr();
    loop {
        if unsafe { at_u64(ctl, CTL_PHASE).load(Ordering::Acquire) } >= BENCH_PHASE_DONE {
            break;
        }
        // Standard wait/wake pattern: snapshot the notify word *before*
        // reading the data, then park on that snapshot.  A publish that lands
        // after the snapshot changes the word, so SYS_WAIT returns `changed`
        // instead of sleeping through it; a publish before the snapshot is
        // visible in the read below.  Parking on the value read *after* the
        // data would lose the wakeup, because the publisher only publishes
        // the next sample once this one is acknowledged.
        let notify_before = subscriber.region().notify();
        let latest = match subscriber.latest(0, &mut sample) {
            Ok(s) => s,
            Err(_) => continue,
        };
        let fresh = match latest.info() {
            Some(info) if info.seq > last_seq => Some(info),
            _ => None,
        };
        if let Some(info) = fresh {
            // `clock_ns` is the kernel's monotonic TSC-ns (SYS_CLOCK_NS): the
            // publisher stamped the same clock, so the delta needs no
            // cross-vCPU offset estimate.
            let t1 = clock_ns();
            last_seq = info.seq;
            // Ack every sample, warmup included: the publisher gates the next
            // publish on this ack.
            unsafe {
                at_u64(ctl, CTL_ACK).store(info.seq, Ordering::Release);
            }
            if info.seq <= WARMUP {
                continue;
            }
            let lat = t1.saturating_sub(info.stamp_ns);
            if count < 8 {
                out("[BENCH] wake.sub lat it=");
                out_dec(count);
                out(" seq=");
                out_dec(info.seq);
                out(" ns=");
                out_dec(lat);
                out("\n");
            }
            count += 1;
            if count % 5000 == 0 {
                out("[BENCH] wake.sub progress count=");
                out_dec(count);
                out("\n");
            }
            min_lat = min_lat.min(lat);
            max_lat = max_lat.max(lat);
            let b = (lat / LAT_BUCKET) as usize;
            if b < HIST_BUCKETS {
                hist[b] += 1;
            } else {
                overflow += 1;
            }
            if info.seq >= n {
                break;
            }
            continue;
        }
        let deadline = clock_ms().saturating_add(50);
        let wr = wait_word(notify_addr, notify_before, deadline);
        match wr {
            WAIT_TIMED_OUT => deadline_waits += 1,
            WAIT_DIFFERED => changed_waits += 1,
            _ => {}
        }
        if count < 8 {
            out("[BENCH] wake.sub wait rc=");
            out_dec(wr);
            out("\n");
        }
        let now = rdtsc();
        if now >= next_hb_tsc {
            out("[BENCH] wake.sub hb count=");
            out_dec(count);
            out(" deadline_waits=");
            out_dec(deadline_waits);
            out(" changed_waits=");
            out_dec(changed_waits);
            out("\n");
            next_hb_tsc = now.saturating_add(hz.saturating_mul(5));
        }
    }

    // If the last sample arrived before the publisher set DONE, wait for it so
    // the publisher-side mean it left in the control page is final.
    let done_deadline = clock_ms().saturating_add(20_000);
    while unsafe { at_u64(ctl, CTL_PHASE).load(Ordering::Acquire) } < BENCH_PHASE_DONE {
        if clock_ms() > done_deadline {
            out("bus_sub: bench: publisher never finished\n");
            return 14;
        }
        core::hint::spin_loop();
    }
    let pub_mean = unsafe { at_u64(ctl, CTL_PUB_MEAN).load(Ordering::Acquire) };
    let pub_n = unsafe { at_u64(ctl, CTL_PUB_N).load(Ordering::Acquire) };

    let p50 = hist_percentile(&hist, count, 50);
    let p99 = hist_percentile(&hist, count, 99);
    out("[BENCH] latency.wake tsc.hz=");
    out_dec(hz);
    out(" count=");
    out_dec(count);
    out(" warmup=");
    out_dec(WARMUP);
    out(" min.ns=");
    out_dec(if min_lat == u64::MAX { 0 } else { min_lat });
    out(" p50.ns=");
    out_dec(p50);
    out(" p99.ns=");
    out_dec(p99);
    out(" max.ns=");
    out_dec(max_lat);
    out(" overflow=");
    out_dec(overflow);
    out(" pub.mean.cycles=");
    out_dec(pub_mean);
    out(" pub.n=");
    out_dec(pub_n);
    out("\n");
    // Release the publisher's exit wait now the line is written.
    unsafe {
        at_u64(ctl, CTL_ACK).store(u64::MAX, Ordering::Release);
    }
    0
}

/// Ring consumer for the frame hand-off proxy: drain until `total` samples.
fn run_bench_ring_sub(data_h: u64, tail_h: u64, total: u64) -> isize {
    let subscriber = match unsafe { RingSubscriber::open(data_h, tail_h, None) } {
        Ok(s) => s,
        Err(_) => {
            out("bus_sub: bench: ring open failed\n");
            return 10;
        }
    };
    let mut buf = [0u8; 1024];
    let mut count = 0u64;
    let start = clock_ms();
    while count < total {
        match subscriber.read(&mut buf) {
            Ok(RingRead::Sample(_)) => {
                count += 1;
            }
            Ok(RingRead::Empty) => {
                if clock_ms().saturating_sub(start) > 30_000 {
                    break;
                }
                core::hint::spin_loop();
            }
            Err(_) => {
                if clock_ms().saturating_sub(start) > 30_000 {
                    break;
                }
                core::hint::spin_loop();
            }
        }
    }
    // Silent: the publisher prints both ring lines once its tail says the
    // consumer is done, so the serial log keeps one writer per phase.
    if count == total {
        0
    } else {
        11
    }
}

#[no_mangle]
pub extern "C" fn prog_main(argc: isize, argv: *const *const u8) -> isize {
    if argc < 2 {
        return 2;
    }
    let mode = unsafe { arg_str(argv, 1) };
    match mode {
        "k1" => {
            if argc < 4 {
                return 2;
            }
            let h = parse_u64(unsafe { arg_str(argv, 2) }, 0);
            let target_seq = parse_u64(unsafe { arg_str(argv, 3) }, 1);
            let Some(va) = shm_map(h, 0, SHM_PROT_READ) else {
                return 10;
            };
            // RO mapping must reject SYS_WAKE.
            if wake_word(va + OFF_NOTIFY as u64, 1) != WAIT_ERR {
                return 11;
            }
            unsafe {
                // Wait for live state (state >= 1).
                let start = clock_ms();
                while at_u32(va, OFF_STATE).load(Ordering::Acquire) == 0 {
                    if clock_ms().saturating_sub(start) > 5000 {
                        return 12;
                    }
                    let n = at_u32(va, OFF_NOTIFY).load(Ordering::Acquire);
                    let _ = wait_word(va + OFF_NOTIFY as u64, n, clock_ms() + 10);
                }

                let mut last_seq = 0u64;
                let mut idle_iters = 0u64;
                loop {
                    let idx = (at_u32(va, OFF_CTRL_LATEST).load(Ordering::Acquire) as usize) & 3;
                    let slot = va + DATA_OFFSET as u64 + (idx * SLOT_SIZE) as u64;
                    let seq1 = at_u64(slot, 0).load(Ordering::Acquire);
                    if seq1 > 0 {
                        match verify_slot_payload(slot) {
                            Some(seq) => {
                                // Latest-value delivery only promises eventual progress, not that every
                                // observation is newer than the last one. bus_pub writes the slot before
                                // publishing OFF_CTRL_LATEST, so a slow reader can latch an index, stall
                                // through four publishes until that slot is rewritten with seq+4, then
                                // read the still-unpublished previous index and see seq+3. That sample is
                                // stale, not a protocol violation: ignore it and let the 10s bound below
                                // catch a genuine non-progressing publisher.
                                if seq > last_seq {
                                    last_seq = seq;
                                }
                            }
                            None => {
                                // Only fail if slot couldn't simply have been overwritten in 4-slot rotation;
                                // re-read once to distinguish genuine corruption from slow-reader wrap.
                                let seq_after = at_u64(slot, 0).load(Ordering::Acquire);
                                if seq_after == seq1 {
                                    out("bus_sub: k1 corrupt sample\n");
                                    return 14;
                                }
                            }
                        }
                    }
                    let st = at_u32(va, OFF_STATE).load(Ordering::Acquire);
                    if last_seq >= target_seq {
                        break;
                    }
                    if st == 2 && last_seq > 0 {
                        // Writer finished: verify final latest slot holds target_seq.
                        let idx_f =
                            (at_u32(va, OFF_CTRL_LATEST).load(Ordering::Acquire) as usize) & 3;
                        let slot_f = va + DATA_OFFSET as u64 + (idx_f * SLOT_SIZE) as u64;
                        if let Some(s) = verify_slot_payload(slot_f) {
                            if s >= target_seq {
                                break;
                            }
                        }
                        return 15;
                    }
                    idle_iters += 1;
                    if (idle_iters & 0x7FFF) == 0 {
                        let n = at_u32(va, OFF_NOTIFY).load(Ordering::Acquire);
                        let _ = wait_word(va + OFF_NOTIFY as u64, n, clock_ms() + 10);
                        if clock_ms().saturating_sub(start) > 10_000 {
                            out("bus_sub: k1 timeout last=");
                            out_dec(last_seq);
                            out("\n");
                            return 16;
                        }
                    }
                }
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
            let Some(data_va) = shm_map(data_h, 0, SHM_PROT_READ) else {
                return 10;
            };
            let Some(tail_va) = shm_map(tail_h, 0, SHM_PROT_RW) else {
                return 11;
            };
            const RING_SLOTS: u64 = 64;
            unsafe {
                let start = clock_ms();
                while at_u32(data_va, OFF_STATE).load(Ordering::Acquire) == 0 {
                    if clock_ms().saturating_sub(start) > 5000 {
                        return 12;
                    }
                    let n = at_u32(data_va, OFF_NOTIFY).load(Ordering::Acquire);
                    let _ = wait_word(data_va + OFF_NOTIFY as u64, n, clock_ms() + 10);
                }
                let mut tail = 0u64;
                for expected_seq in 1..=count {
                    loop {
                        let head = at_u64(data_va, OFF_CTRL_HEAD).load(Ordering::Acquire);
                        if head > tail {
                            break;
                        }
                        if clock_ms().saturating_sub(start) > 10_000 {
                            out("bus_sub: k2 empty timeout\n");
                            return 13;
                        }
                        let n = at_u32(data_va, OFF_NOTIFY).load(Ordering::Acquire);
                        let _ = wait_word(data_va + OFF_NOTIFY as u64, n, clock_ms() + 50);
                    }
                    let slot_idx = (tail & (RING_SLOTS - 1)) as usize;
                    let slot = data_va + DATA_OFFSET as u64 + (slot_idx * SLOT_SIZE) as u64;
                    match verify_slot_payload(slot) {
                        Some(seq) if seq == expected_seq => {}
                        _ => {
                            out("bus_sub: k2 seq/payload mismatch\n");
                            return 14;
                        }
                    }
                    tail += 1;
                    at_u64(tail_va, OFF_CTRL_TAIL).store(tail, Ordering::Release);
                    let _ = at_u32(tail_va, OFF_TAIL_NOTIFY).fetch_add(1, Ordering::AcqRel);
                    let _ = wake_word(tail_va + OFF_TAIL_NOTIFY as u64, 1);
                }
            }
            let _ = shm_unmap(tail_h);
            let _ = handle_close(tail_h);
            let _ = shm_unmap(data_h);
            let _ = handle_close(data_h);
            0
        }
        "ro_fault" => {
            if argc < 3 {
                return 2;
            }
            let h = parse_u64(unsafe { arg_str(argv, 2) }, 0);
            let Some(va) = shm_map(h, 0, SHM_PROT_READ) else {
                return 10;
            };
            if wake_word(va, 1) != WAIT_ERR {
                return 11;
            }
            unsafe {
                let _v = core::ptr::read_volatile(va as *const u32);
                // Faults cleanly here (#PF write on supervisor-protected RO user page):
                core::ptr::write_volatile(va as *mut u32, 0xCAFE_BABE);
            }
            // Must never reach this line!
            0
        }
        "shm_info_denied" => {
            if argc < 3 {
                return 2;
            }
            let h = parse_u64(unsafe { arg_str(argv, 2) }, 0);
            if shm_info(h).is_none() {
                0
            } else {
                1
            }
        }
        "bad_grant" => {
            if argc < 3 {
                return 2;
            }
            let h = parse_u64(unsafe { arg_str(argv, 2) }, 0);
            // Holding only READ right: must NOT map RW, must NOT grant WRITE onward!
            if shm_map(h, 0, SHM_PROT_RW).is_some() {
                return 10;
            }
            if ipc_grant(h, getpid(), SHM_RIGHT_READ | SHM_RIGHT_WRITE).is_some() {
                return 11;
            }
            if shm_info(h) != Some(4096) {
                return 14;
            }
            let Some(va) = shm_map(h, 0, SHM_PROT_READ) else {
                return 12;
            };
            if wake_word(va, 1) != WAIT_ERR {
                return 13;
            }
            let _ = shm_unmap(h);
            let _ = handle_close(h);
            0
        }
        "wait_timeout" => {
            if argc < 5 {
                return 2;
            }
            let h = parse_u64(unsafe { arg_str(argv, 2) }, 0);
            let expected = parse_u64(unsafe { arg_str(argv, 3) }, 0) as u32;
            let delta_ms = parse_u64(unsafe { arg_str(argv, 4) }, 5);
            let Some(va) = shm_map(h, 0, SHM_PROT_READ) else {
                return 10;
            };
            let dl = if delta_ms == 0 {
                0
            } else {
                clock_ms() + delta_ms
            };
            let r = wait_word(va + OFF_NOTIFY as u64, expected, dl);
            let _ = shm_unmap(h);
            let _ = handle_close(h);
            r as isize
        }
        "wait_park" => {
            if argc < 3 {
                return 2;
            }
            let h = parse_u64(unsafe { arg_str(argv, 2) }, 0);
            let Some(va) = shm_map(h, 0, SHM_PROT_READ) else {
                return 10;
            };
            let r = wait_word(va + OFF_NOTIFY as u64, 0, 0);
            let _ = shm_unmap(h);
            let _ = handle_close(h);
            if r == WAIT_WOKEN {
                0
            } else {
                r as isize
            }
        }
        "wait_unmap_race" => {
            if argc < 5 {
                return 2;
            }
            let race_h = parse_u64(unsafe { arg_str(argv, 2) }, 0);
            let sync_h = parse_u64(unsafe { arg_str(argv, 3) }, 0);
            let iters = parse_u64(unsafe { arg_str(argv, 4) }, 1) as u32;
            let Some(sync_va) = shm_map(sync_h, 0, SHM_PROT_RW) else {
                return 19;
            };
            unsafe {
                let ready = at_u32(sync_va, 0x00);
                let unmap_done = at_u32(sync_va, 0x40);
                let iter_done = at_u32(sync_va, 0x80);
                let completions = at_u32(sync_va, 0xC0);
                let cancelled = at_u32(sync_va, 0xC4);
                let pre_err = at_u32(sync_va, 0xC8);
                let abort = at_u32(sync_va, 0xCC);

                for iter in 1..=iters {
                    if abort.load(Ordering::Acquire) != 0 {
                        let _ = shm_unmap(sync_h);
                        let _ = handle_close(sync_h);
                        let _ = handle_close(race_h);
                        return 22;
                    }
                    let Some(va) = shm_map(race_h, 0, SHM_PROT_READ) else {
                        abort.store(1, Ordering::Release);
                        let _ = shm_unmap(sync_h);
                        let _ = handle_close(sync_h);
                        let _ = handle_close(race_h);
                        return 20;
                    };
                    ready.store(iter, Ordering::Release);
                    let rc = wait_word(va + OFF_NOTIFY as u64, 0, 0);
                    if rc == WAIT_CANCELLED {
                        let _ = cancelled.fetch_add(1, Ordering::Relaxed);
                    } else if rc == WAIT_ERR {
                        let _ = pre_err.fetch_add(1, Ordering::Relaxed);
                    } else {
                        abort.store(1, Ordering::Release);
                        let _ = shm_unmap(sync_h);
                        let _ = handle_close(sync_h);
                        let _ = handle_close(race_h);
                        return 21;
                    }
                    let _ = completions.fetch_add(1, Ordering::Relaxed);
                    iter_done.store(iter, Ordering::Release);
                    while unmap_done.load(Ordering::Acquire) < iter {
                        if abort.load(Ordering::Acquire) != 0 {
                            let _ = shm_unmap(sync_h);
                            let _ = handle_close(sync_h);
                            let _ = handle_close(race_h);
                            return 23;
                        }
                        core::hint::spin_loop();
                    }
                }
            }
            let _ = shm_unmap(sync_h);
            let _ = handle_close(sync_h);
            let _ = handle_close(race_h);
            0
        }
        "registry_lookup" => {
            // Ask the registry for a read-only handle to `name`, open it with
            // the size the *registry* vouched for (never the header's claim),
            // and verify the sample the publisher left behind.
            // argv: registry_lookup <req-port> <reply-port> <registry-pid> <name>
            //       <version> <expected-size> [fill|abandon]
            //
            // Every request owns a fresh, launcher-announced reply port. The
            // subscriber holds the receive endpoint and grants the registry
            // only SEND, so a reply cannot be consumed by another subscriber.
            // `fill` uses the subscriber's own SEND right to saturate
            // that port before the request to exercise pending-reply retry;
            // `abandon` then exits without draining so the registry must clean
            // up after subscriber death.
            if argc < 8 {
                return 2;
            }
            let req_id = parse_u64(unsafe { arg_str(argv, 2) }, 0);
            let reply_id = parse_u64(unsafe { arg_str(argv, 3) }, 0);
            let registry_pid = parse_u64(unsafe { arg_str(argv, 4) }, 0);
            let name = unsafe { arg_str(argv, 5) };
            let version = parse_u64(unsafe { arg_str(argv, 6) }, 1) as u32;
            let expected_size = parse_u64(unsafe { arg_str(argv, 7) }, 0);
            let reply_mode = if argc > 8 {
                unsafe { arg_str(argv, 8) }
            } else {
                ""
            };
            let fill = reply_mode == "fill" || reply_mode == "abandon";
            let abandon = reply_mode == "abandon";

            let sid = schema_id(name, version);
            let Some(req) = ipc_lookup(req_id) else {
                return 20;
            };
            let Some(reply_h) = ipc_lookup(reply_id) else {
                return 21;
            };
            if fill {
                for i in 0..16 {
                    let filler = [i as u8];
                    if ipc_send(reply_h, &filler).is_none() {
                        return 23;
                    }
                }
            }
            if ipc_grant(reply_h, registry_pid, IPC_RIGHT_SEND).is_none() {
                return 24;
            }
            let mut msg = RegistryMessage::blank(MsgType::Lookup);
            msg.set_name(name);
            msg.schema_id = sid;
            msg.schema_version = version;
            msg.reply_port = reply_id;
            let mut buf = [0u8; 256];
            let Some(n) = msg.encode(&mut buf) else {
                return 25;
            };
            if ipc_send(req, &buf[..n]).is_none() {
                out("bus_sub: registry: lookup send failed\n");
                return 26;
            }
            if abandon {
                // Give the registry a chance to mint the granted handle and
                // observe the full queue, then exit without draining it. The
                // registry must notice subscriber death and release its pending
                // grant.
                sleep_ticks(2);
                return 0;
            }

            let mut rbuf = [0u8; 256];
            // `ipc_recv_deadline` arms `t.recv_deadline` against the calling
            // CPU's per-CPU `tick_now()`, while `expire_sleepers` compares it
            // against whichever CPU calls `sched_step()`.  Late in an `--smp 4`
            // suite run, per-CPU tick counters can drift by more than 5,000
            // ticks across CPUs, expiring a single 5,000-tick wait in 0 ms.
            // Anchor the 5,000 ms timeout to the global `clock_ms()` clock.
            let wait_start_ms = clock_ms();
            let mut fillers_left = if fill { 16 } else { 0 };
            let n = loop {
                match ipc_recv_deadline(reply_h, &mut rbuf, 5000) {
                    RecvOutcome::Message(n) => {
                        if fillers_left != 0 {
                            if n != 1 || rbuf[0] != (16 - fillers_left) as u8 {
                                out("bus_sub: registry: filler mismatch\n");
                                return 27;
                            }
                            fillers_left -= 1;
                            continue;
                        }
                        break n;
                    }
                    RecvOutcome::TimedOut => {
                        if clock_ms().saturating_sub(wait_start_ms) >= 5000 {
                            out("bus_sub: registry: reply timeout\n");
                            return 28;
                        }
                    }
                    RecvOutcome::Failed => {
                        out("bus_sub: registry: reply recv failed\n");
                        return 29;
                    }
                }
            };
            let Some(reply) = RegistryMessage::decode(&rbuf[..n]) else {
                return 26;
            };
            if reply.msg_type != MsgType::LookupReply {
                return 27;
            }
            if reply.status != Status::Ok {
                out("bus_sub: registry: status=");
                out_dec(reply.status.as_raw() as u64);
                out("\n");
                return 28;
            }
            if reply.region_size != expected_size {
                out("bus_sub: registry: size=");
                out_dec(reply.region_size);
                out(" expected=");
                out_dec(expected_size);
                out("\n");
                return 29;
            }
            let expected = Some(SchemaExpectation::named(name, version));
            // The registry records the kernel-authoritative size from
            // SYS_SHM_INFO; open_sized also rechecks it against the mapping.
            let subscriber = match unsafe {
                LatestSubscriber::open_sized(reply.handle, reply.region_size as usize, expected)
            } {
                Ok(s) => s,
                Err(_) => {
                    out("bus_sub: registry: open_sized failed\n");
                    return 30;
                }
            };
            let mut sample = [0u8; 64];
            match subscriber.latest(clock_ns(), &mut sample) {
                Ok(LatestSample::Fresh(info)) => {
                    if info.len != 16 || &sample[..8] != b"REGISTRY" {
                        out("bus_sub: registry: payload mismatch\n");
                        return 31;
                    }
                }
                Ok(_) => {
                    out("bus_sub: registry: no fresh sample\n");
                    return 32;
                }
                Err(_) => {
                    out("bus_sub: registry: latest error\n");
                    return 33;
                }
            }
            if !handle_close(reply_h) {
                return 34;
            }
            0
        }
        "bench_read" => {
            if argc < 4 {
                return 2;
            }
            run_bench_read(
                parse_u64(unsafe { arg_str(argv, 2) }, 0),
                parse_u64(unsafe { arg_str(argv, 3) }, 1),
            )
        }
        "bench_wake_sub" => {
            if argc < 5 {
                return 2;
            }
            run_bench_wake_sub(
                parse_u64(unsafe { arg_str(argv, 2) }, 0),
                parse_u64(unsafe { arg_str(argv, 3) }, 0),
                parse_u64(unsafe { arg_str(argv, 4) }, 1),
            )
        }
        "bench_ring_sub" => {
            if argc < 5 {
                return 2;
            }
            run_bench_ring_sub(
                parse_u64(unsafe { arg_str(argv, 2) }, 0),
                parse_u64(unsafe { arg_str(argv, 3) }, 0),
                parse_u64(unsafe { arg_str(argv, 4) }, 1),
            )
        }
        _ => 2,
    }
}
