//! Host timings for the stages this process can actually see.
//!
//! Each sample is one batch. The report is min, p50, p95, and max of those
//! batches, nearest rank, after one untimed warmup. Per-op is the p50 batch
//! divided by the operation count. Nothing here is a guest cycle count, a
//! QEMU `sendkey` delay, or the wall time of one `help` command.
//!
//! Key injection and delivery are not measured. `sendkey` returns when QEMU
//! accepts the monitor command, before the byte is queued and before the
//! hold ends. Splitting guest poll, accept, edit, and present would need
//! timestamps inside the kernel, which this batch does not add.

use std::hint::black_box;
use std::time::Instant;

use aios_ps2kbd::{shell_byte, Damage, Decoder, LineEdit, MARK_CAP};
use aios_text_render::{draw_cell, Cell, PixelFormat, Surface, TextTerminal};

const COLS: usize = 80;
const ROWS: usize = 24;
const SAMPLES: usize = 32;
const POLLS: u32 = 200;
const LINES: u32 = 200;
const EDITS: u32 = 200;
const PAINTS: u32 = 8;

struct Spread {
    min: u128,
    p50: u128,
    p95: u128,
    max: u128,
}

fn spread(mut samples: Vec<u128>) -> Spread {
    assert_eq!(samples.len(), SAMPLES);
    samples.sort_unstable();
    let n = samples.len();
    let rank = |numer: usize| {
        let ceil = (numer * n).div_ceil(100);
        samples[ceil.saturating_sub(1)]
    };
    let out = Spread {
        min: samples[0],
        p50: rank(50),
        p95: rank(95),
        max: samples[n - 1],
    };
    assert!(out.min > 0);
    assert!(out.p50 >= out.min && out.p95 >= out.p50 && out.max >= out.p95);
    out
}

fn report(stage: &str, ops: u32, spread: &Spread) {
    let per = spread.p50 / u128::from(ops);
    eprintln!(
        "{stage} batch_ns min={} p50={} p95={} max={} ops={ops} per_op_p50_ns={per}",
        spread.min, spread.p50, spread.p95, spread.max
    );
}

fn decode_batch() -> u128 {
    let mut dec = Decoder::new();
    let mut produced = 0u32;
    let started = Instant::now();
    for _ in 0..POLLS {
        for _ in 0..8 {
            if dec.push(0x1E).is_some() {
                produced += 1;
            }
            black_box(dec.push(0x9E));
        }
    }
    let elapsed = started.elapsed().as_nanos();
    assert_eq!(produced, POLLS * 8);
    elapsed
}

fn accept_batch() -> u128 {
    let mut dec = Decoder::new();
    let mut events = Vec::new();
    for byte in [0x23u8, 0xA3, 0x17, 0x97, 0x1C, 0x9C] {
        if let Some(ev) = dec.push(byte) {
            events.push(ev);
        }
    }
    let started = Instant::now();
    let mut submits = 0u32;
    let mut bytes = 0u32;
    for _ in 0..LINES {
        for ev in &events {
            match shell_byte(black_box(*ev)) {
                Some(b'\n') => submits += 1,
                Some(_) => bytes += 1,
                None => {}
            }
        }
    }
    let elapsed = started.elapsed().as_nanos();
    assert_eq!(submits, LINES);
    assert_eq!(bytes, LINES * 2);
    elapsed
}

fn enter_batch() -> u128 {
    let mut dec = Decoder::new();
    let press = dec.push(0x1C).unwrap();
    let release = dec.push(0x9C).unwrap();
    assert_eq!(shell_byte(press), Some(b'\n'));
    assert!(shell_byte(release).is_none());
    let started = Instant::now();
    let mut submits = 0u32;
    for _ in 0..LINES {
        if shell_byte(black_box(press)) == Some(b'\n') {
            submits += 1;
        }
        black_box(shell_byte(release));
    }
    let elapsed = started.elapsed().as_nanos();
    assert_eq!(submits, LINES);
    elapsed
}

fn idle_edit_batch() -> u128 {
    let mut term = TextTerminal::<COLS, ROWS>::new();
    let mut edit = LineEdit::<COLS, ROWS>::new();
    let started = Instant::now();
    for _ in 0..EDITS {
        let dmg = edit.insert_char(&mut term, 'm');
        assert_eq!(dmg, Damage::cell(0, 0));
        assert_eq!(edit.backspace(&mut term), Damage::cell(0, 0));
        black_box(term.cell(0, 0));
    }
    started.elapsed().as_nanos()
}

fn capped_edit_batch() -> u128 {
    let mut term = TextTerminal::<COLS, ROWS>::new();
    term.write_str("aios> ");
    let mut edit = LineEdit::<COLS, ROWS>::new();
    for _ in 0..MARK_CAP {
        edit.insert_char(&mut term, 'x');
    }
    let before = term.clone();
    let started = Instant::now();
    for _ in 0..EDITS {
        assert!(edit.insert_char(&mut term, 'a').is_empty());
    }
    let elapsed = started.elapsed().as_nanos();
    assert_eq!(term.cells(), before.cells());
    assert_eq!(edit.tracked(), MARK_CAP);
    elapsed
}

fn scroll_edit_batch() -> u128 {
    let mut term = TextTerminal::<COLS, ROWS>::new();
    let mut edit = LineEdit::<COLS, ROWS>::new();
    term.set_cursor(0, ROWS - 1);
    let started = Instant::now();
    for _ in 0..EDITS {
        let dmg = edit.write_output(&mut term, b'\n');
        assert!(dmg.full);
        black_box(dmg.cells);
    }
    started.elapsed().as_nanos()
}

fn glyph_scroll_batch() -> u128 {
    let mut term = TextTerminal::<COLS, ROWS>::new();
    let mut edit = LineEdit::<COLS, ROWS>::new();
    let started = Instant::now();
    for _ in 0..EDITS {
        term.set_cursor(COLS - 1, ROWS - 1);
        term.put_char(' ');
        let dmg = edit.write_output(&mut term, b'Q');
        assert!(dmg.full);
        black_box(term.cell(0, ROWS - 1));
    }
    started.elapsed().as_nanos()
}

fn present_batches() -> (u128, u128) {
    let mut buf = vec![0u32; COLS * 8 * ROWS * 8];
    let mut surface =
        Surface::new(&mut buf, COLS * 8, ROWS * 8, COLS * 8, PixelFormat::GOP_BGR).unwrap();
    let mut term = TextTerminal::<COLS, ROWS>::new();
    term.put_char('q');
    let cell = term.cell(0, 0).unwrap();
    let started = Instant::now();
    for _ in 0..PAINTS {
        term.render_into(&mut surface).unwrap();
    }
    let full = started.elapsed().as_nanos();
    let started = Instant::now();
    for _ in 0..PAINTS {
        draw_cell(&mut surface, 0, 0, 8, 8, &cell);
    }
    let one = started.elapsed().as_nanos();
    black_box(surface);
    (full, one)
}

#[test]
fn host_stages_report_percentiles_without_a_help_benchmark() {
    eprintln!(
        "latency clock=std::time::Instant profile=debug-unoptimized thread=1 samples={SAMPLES} \
         warmup=1 rank=nearest"
    );
    eprintln!(
        "latency blocked: key injection and delivery (QEMU sendkey returns before the byte is \
         queued); guest poll, edit, present, and command-completion splits (no kernel timestamps \
         this batch)"
    );
    eprintln!(
        "latency bytes scale1 cell=256 row=20480 console=491520; scale2 cell=1024 row=81920 \
         console=1966080"
    );

    let _ = decode_batch();
    let _ = accept_batch();
    let _ = enter_batch();
    let _ = idle_edit_batch();
    let _ = capped_edit_batch();
    let _ = scroll_edit_batch();
    let _ = glyph_scroll_batch();
    let _ = present_batches();

    let decode = spread((0..SAMPLES).map(|_| decode_batch()).collect());
    let accept = spread((0..SAMPLES).map(|_| accept_batch()).collect());
    let enter = spread((0..SAMPLES).map(|_| enter_batch()).collect());
    let idle = spread((0..SAMPLES).map(|_| idle_edit_batch()).collect());
    let capped = spread((0..SAMPLES).map(|_| capped_edit_batch()).collect());
    let scroll = spread((0..SAMPLES).map(|_| scroll_edit_batch()).collect());
    let glyph = spread((0..SAMPLES).map(|_| glyph_scroll_batch()).collect());
    let mut full_samples = Vec::with_capacity(SAMPLES);
    let mut cell_samples = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        let (full, one) = present_batches();
        full_samples.push(full);
        cell_samples.push(one);
    }
    let full = spread(full_samples);
    let cell = spread(cell_samples);

    report("decode 200 polls x 16 bytes", POLLS, &decode);
    report("accept shell_byte 200 hi+Enter lines", LINES, &accept);
    report("complete Enter shell_byte x200 (not help)", LINES, &enter);
    report("edit idle insert+backspace x200", EDITS, &idle);
    report("edit reject past 128 x200", EDITS, &capped);
    report("edit newline on last row x200", EDITS, &scroll);
    report("edit glyph scroll on last row x200", EDITS, &glyph);
    report("present render_into 80x24 x8", PAINTS, &full);
    report("present draw_cell x8", PAINTS, &cell);

    assert!(
        full.p50 > cell.p50,
        "one cell must stay cheaper than a full grid"
    );
    assert!(
        capped.p50 < scroll.p50,
        "a rejected byte must stay cheaper than a scroll"
    );
    assert_eq!(Cell::blank(0).ch, ' ');
    assert_eq!(8 * 8 * 4, 256);
    assert_eq!(640 * 8 * 4, 20_480);
    assert_eq!(640 * 192 * 4, 491_520);
    assert_eq!(16 * 16 * 4, 1_024);
    assert_eq!(1280 * 16 * 4, 81_920);
    assert_eq!(1280 * 384 * 4, 1_966_080);
}
