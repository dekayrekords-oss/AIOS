// Read-only probe. The only reference to the simulated system is via
// the three shared publication pages. There is no path to the controller.
use super::{Clock, History, Reading, Report, ResultPage, Row, ARM, END, MS, slide_page};
use std::cell::Cell;
use std::time::{Instant, Duration};
use std::sync::OnceLock;

thread_local! { static INTERRUPTION: Cell<u64> = const { Cell::new(0) }; }
fn clock_ns() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_nanos() as u64
}
fn yield_() {
    let pause = INTERRUPTION.with(|slot| slot.replace(0));
    if pause != 0 { std::thread::sleep(Duration::from_millis(pause)); }
}

pub(super) struct Trace {
    row: [u64; 5],
    frame: Reading,
    start: u64,
    end: u64,
    class: usize,
    fresh: bool,
    retry: bool,
    pause: u64,
}

pub(super) fn run(c: Clock, report: &Report, history: &History, result: &ResultPage) -> Vec<Trace> {
    let mode = std::env::var("JOINT").unwrap();
    let delays = if mode == "ordinary" { &[][..] } else {
        &[(940u64, 640u64), (3310, 130), (9530, 115)][..]
    };
    let mut next = 0;
    let mut ok = vec![0; MODEL_FILE_BYTES];
    let mut large = vec![0; MODEL_FILE_BYTES];
    let active = if mode == "full" { load(file(8, 446), &mut ok) } else {
        load(file(4, 128), &mut ok)
    };
    let unsupported = if mode == "retry" { Some(load(file(8, 447), &mut large)) } else { None };
    let mut last = 0;
    let mut trace = Vec::with_capacity(4250);
    c.until(ARM);
    while c.now() < END {
        let Some(state) = report.read() else { super::poll(); continue; };
        if state[0] <= last { super::poll(); continue; }
        let Some(row) = history.retained(state[0]) else { super::poll(); continue; };
        assert_eq!(row[..4], state[..4]);
        let Some(raw) = result.read() else { super::poll(); continue; };
        let Some(frame) = Reading::decode(core::array::from_fn(|i| raw[i])) else {
            super::poll(); continue;
        };
        let start = c.now();
        if !slide_page::fresh(row[1], start, slide_page::SENSOR_TTL) ||
           !frame.id.unexpired(start) || frame.end > start { super::poll(); continue; }
        last = row[0];
        let class = usize::from(row[3] != 0) + 2 * usize::from(frame.pred.label != 0);
        let mut req = request();
        req.req_id = last;
        req.trace_id = frame.id.seq;
        req.seq_id = last as u32;
        req.set_prompt_tokens(&[1, ((row[2] / 1000) % 4) as u32,
            (frame.pred.label % 4) as u32, class as u32]).unwrap();
        let retry = unsupported.is_some() && trace.len() % 3 == 0;
        if retry {
            let big = unsupported.as_ref().unwrap();
            assert!(matches!(generate(big, &req, 1, false, false), Err(Error::BufferTooSmall)));
        }
        let pause = if next < delays.len() && (start - ARM) / MS >= delays[next].0 {
            next += 1;
            delays[next - 1].1
        } else { 0 };
        INTERRUPTION.with(|slot| assert_eq!(slot.replace(pause), 0));
        let answer = generate(&active, &req, 1, false, false).unwrap();
        let end = c.now();
        assert_eq!(answer.6, 0);
        assert_eq!(answer.0.tokens_generated, 2);
        assert_eq!(answer.0.req_id, last);
        assert_eq!(answer.0.seq_id as u64, last);
        assert_eq!(answer.0.trace_id, frame.id.seq);
        assert_eq!(answer.0.status, aios_bus::m2::RESP_STATUS_DONE);
        assert_eq!(answer.0.text(), [b"<pad><pad>".as_slice(), b"<bos><bos>", b"<eos><eos>", b"AA"][class]);
        let fresh = slide_page::fresh(row[1], end, slide_page::SENSOR_TTL) && frame.id.unexpired(end);
        trace.push(Trace { row, frame, start, end, class, fresh, retry, pause });
    }
    assert_eq!(next, delays.len());
    trace
}

pub(super) fn verify(trace: &[Trace], rows: &[Row], readings: &[Reading], records: &[[u64; 5]]) {
    let mode = std::env::var("JOINT").unwrap();
    let mut last = 0;
    let mut valid = 0;
    let mut moving = 0;
    let mut retries = 0;
    let mut pauses = 0;
    let mut max_age = 0;
    let mut times = Vec::new();
    let mut codes = [0usize; 4];
    for (i, t) in trace.iter().enumerate() {
        let tick = t.row[0];
        assert!(tick > last);
        last = tick;
        assert_eq!(records[tick as usize - 1], t.row);
        let actual = &rows[tick as usize - 1];
        assert_eq!(&actual.state[..4], &t.row[..4]);
        let j = readings.binary_search_by_key(&t.frame.id.seq, |f| f.id.seq).unwrap();
        assert_eq!(readings[j], t.frame);
        let stamp = actual.state[1];
        let exposure = t.frame.id.ns;
        assert!(stamp <= t.start && t.start <= t.end && exposure <= t.frame.end && t.frame.end <= t.start);
        assert!(t.start - stamp <= 40 * MS && t.start - exposure < 90 * MS);
        let timely = t.end - stamp <= 40 * MS && t.end - exposure < 90 * MS;
        assert_eq!(timely, t.fresh);
        let code = match (actual.state[3] != 0, readings[j].pred.label != 0) {
            (false, false) => 0, (true, false) => 1, (false, true) => 2, (true, true) => 3,
        };
        assert_eq!(code, t.class);
        if timely {
            valid += 1;
            if actual.state[3] != 0 { moving += 1; }
            codes[code] += 1;
            max_age = max_age.max(t.end - stamp);
        }
        retries += usize::from(t.retry);
        if t.pause == 0 { times.push(t.end - t.start); continue; }
        assert!(!timely && t.end - t.start >= t.pause * MS);
        let after = trace[i+1..].iter().find(|v| v.fresh).unwrap();
        assert!(after.row[0] > tick && after.frame.id.seq > t.frame.id.seq);
        let recovered = after.end - t.end;
        assert!(recovered < 500 * MS);
        let concurrent = rows.iter().filter(|r| r.state[1] > t.start && r.state[1] < t.end);
        let moving_during = concurrent.clone().filter(|r| r.state[3] != 0).count();
        let pictures = readings.iter().filter(|r| r.start > t.start && r.end < t.end).count();
        if t.pause == 640 { assert!(moving_during >= 100 && pictures >= 10); }
        println!("STALL pause_ms={} releases={} moving={} images={} expired=true recovery_us={}",
            t.pause, concurrent.count(), moving_during, pictures, recovered/1000);
        pauses += 1;
    }
    assert_eq!(pauses, if mode == "ordinary" { 0 } else { 3 });
    if mode == "retry" { assert_eq!(retries, trace.len().div_ceil(3)); } else { assert_eq!(retries, 0); }
    assert!(valid >= 1500 && moving >= 500 && codes.iter().all(|&n| n > 10));
    times.sort_unstable();
    println!("JOINT mode={mode} generated={} timely={valid} expired={} moving={moving} refusals={retries} delays={pauses} p50_us={} p99_us={} max_us={} max_timely_age_us={} outputs={codes:?}",
        trace.len(), trace.len()-valid, super::percentile(&times,50)/1000, super::percentile(&times,99)/1000,
        times.last().unwrap()/1000, max_age/1000);
    println!("JOINT_VERIFIED");
}
