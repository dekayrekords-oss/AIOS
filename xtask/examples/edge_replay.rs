//! Dependency-free offline replay. The analysis also builds for freestanding x86-64.
#![cfg_attr(target_os = "none", no_std)]
#![forbid(unsafe_code)]

#[path = "../../user/m1_rt_ctrl/src/timing.rs"]
pub mod timing;
#[path = "../../user/m1_rt_ctrl/src/trace.rs"]
pub mod trace;
#[path = "edge_replay/analysis.rs"]
pub mod analysis;

#[cfg(not(target_os = "none"))]
fn main() {
    if let Err(error) = host::run() {
        eprintln!("edge-replay: {error}");
        std::process::exit(2);
    }
}

#[cfg(not(target_os = "none"))]
mod host {
    use super::analysis::{fields, Check, Replay, Report, Row, BINS};
    use super::timing::{Release, Totals, PERIOD_NS};
    use super::trace::{self, Export, LINE_CAP, STALE, VETO, WORK_MISS};
    use std::fmt::Write as _;
    use std::io::{self, BufRead, BufWriter, Read, Write as _};

    fn read_fields<const N: usize>(
        reader: &mut impl BufRead,
        line: &mut Vec<u8>,
        tag: &[u8],
    ) -> Check<[u64; N]> {
        line.clear();
        (&mut *reader)
            .take(LINE_CAP as u64 + 1)
            .read_until(b'\n', line)
            .map_err(|_| "input read failed")?;
        fields(line, tag)
    }

    fn read_trace(mut reader: impl BufRead) -> Check<Report> {
        let mut line = Vec::with_capacity(LINE_CAP + 1);
        let header = read_fields(&mut reader, &mut line, b"edge1 start ")?;
        let mut state = Replay::start(header)?;
        for _ in 0..header[3] {
            state.push(read_fields(&mut reader, &mut line, b"edge1 tick ")?)?;
        }
        let footer = read_fields(&mut reader, &mut line, b"edge1 end ")?;
        if !reader.fill_buf().map_err(|_| "input read failed")?.is_empty() {
            return Err("trailing bytes");
        }
        state.finish(footer)
    }

    // A deterministic 10,000-slot synthetic example. No wall clock, sleeps or I/O
    // from a robot. All numbers here are chosen inputs, never benchmark results.
    fn demo(sink: impl FnMut(&[u8]) -> bool) -> Option<()> {
        simulation(sink, 1)
    }

    fn simulation(sink: impl FnMut(&[u8]) -> bool, cycles: u64) -> Option<()> {
        let mut due = PERIOD_NS;
        let mut out = Export::begin(sink, 0, due, 9995 * cycles)?;
        let mut totals = Totals::default();
        for index in 0..(9995 * cycles) {
            let id = index % 9995;
            let waits = if id == 7201 { 2 } else { 0 };
            for _ in 0..waits {
                let waiting = Release::at(due, due + 20_000)?;
                totals.record(waiting, None)?;
                due = waiting.next_ns;
            }
            let delay = if id == 2501 { 3 * PERIOD_NS } else { 20_000 + (id * 7919) % 60_001 };
            let wake = due + delay;
            let end = match id {
                2501 => wake + 50_000,
                5356 => due + PERIOD_NS + 10_000,
                _ => wake + 115_000 + (id * 541) % 50_001,
            };
            let flags = match id {
                7200 => VETO,
                7201 => STALE,
                _ => 0,
            };
            let release = Release::at(due, wake)?;
            totals.record(release, Some(end))?;
            out.tick(due, wake, end, waits, flags)?;
            due = release.next_ns;
        }
        out.finish(totals)
    }

    fn source(r: &Report) -> &'static str {
        if r.origin == trace::SCRIPTED { "Scripted controller" } else { "Synthetic replay" }
    }

    fn flags(row: Row) -> &'static str {
        match (row.flags & VETO != 0, row.flags & STALE != 0, row.flags & WORK_MISS != 0) {
            (true, _, true) => "veto + work overrun",
            (_, true, true) => "stale fallback + work overrun",
            (true, _, _) => "veto",
            (_, true, _) => "stale fallback",
            (_, _, true) => "work overrun",
            _ => "none",
        }
    }

    fn interruption(r: &Report) -> String {
        let Some(issue) = r.last_incident else {
            return "No skipped periods, waits, late publications or stale fallbacks.".into();
        };
        let mut s = String::new();
        match issue.before {
            Some(row) => write!(
                s, "Output #{} finished in {} µs ({}). ",
                row.id, (row.end - row.due).div_ceil(1000), flags(row)
            ).unwrap(),
            None => s.push_str("The interruption began with the first output. "),
        }
        let first = issue.first;
        if first.skipped != 0 {
            write!(s, "The controller skipped {} scheduled period{}. ",
                first.skipped, if first.skipped == 1 { "" } else { "s" }).unwrap();
        }
        if first.waits != 0 {
            write!(s, "The controller woke {} time{} without publishing. ",
                first.waits, if first.waits == 1 { "" } else { "s" }).unwrap();
        }
        write!(s, "Output #{}", first.id).unwrap();
        if first.flags & STALE != 0 {
            s.push_str(" used the fallback for stale advice");
        } else if first.flags & VETO != 0 {
            s.push_str(" carried a veto");
        } else {
            s.push_str(" was published");
        }
        s.push_str(if first.late { " after its slot ended. " } else { " within its slot. " });
        if first.id != issue.last.id {
            write!(s, "This continued through #{}. ", issue.last.id).unwrap();
        }
        match issue.recovered {
            Some(row) => write!(s, "Regular output resumed at #{}.", row.id).unwrap(),
            None => s.push_str("The trace ends before recovery."),
        }
        s
    }

    fn percentile(r: &Report) -> String {
        r.wake_p99_us().map_or_else(|| "over 1000".into(), |n| n.to_string())
    }

    fn summary(r: &Report) -> String {
        format!(
            "{} | slots={} outputs={} skipped={} waits={} late={} incidents={}\n\
             wake_p99_us={} max_wake_ns={} max_response_ns={} max_work_ns={}\n\
             vetoes={} stale={} work_misses={} checksum={:016x}\n{}\n",
            source(r), r.slots(), r.count, r.totals.skipped, r.totals.waits,
            r.totals.late_outputs, r.interrupted, percentile(r), r.max_wake,
            r.totals.max_response_ns, r.max_work, r.vetoes, r.stale, r.work_misses,
            r.checksum, interruption(r)
        )
    }

    fn recent(r: &Report) -> String {
        let mut s = String::from("id,due_ns,wake_ns,published_ns,waits,skipped,late,flags\n");
        for row in r.recent() {
            writeln!(s, "{},{},{},{},{},{},{},{}", row.id, row.due, row.wake,
                row.end, row.waits, row.skipped, u8::from(row.late), row.flags).unwrap();
        }
        s
    }

    fn grouped(n: u64) -> String {
        let s = n.to_string();
        let mut out = String::new();
        for (i, ch) in s.chars().enumerate() {
            if i > 0 && (s.len() - i) % 3 == 0 {
                out.push(',');
            }
            out.push(ch);
        }
        out
    }

    fn plot(r: &Report) -> String {
        // Position by output number, not by elapsed time. Use u128 for tall outliers.
        let top = r.totals.max_response_ns.max(PERIOD_NS);
        let height = |n| ((n as u128 * 168) / top as u128) as u64;
        let mut s = String::new();
        for i in 0..BINS {
            let start = (i as u64 * r.count).div_ceil(BINS as u64);
            let stop = ((i + 1) as u64 * r.count).div_ceil(BINS as u64);
            if start == stop {
                continue;
            }
            let peak = r.peaks[i];
            let h = height(peak).max(1);
            let style = if r.gaps[i] { "issue" } else { "bar" };
            writeln!(s,
                r#"<rect class="{}" x="{}" y="{}" width="7" height="{}" rx="2"><title>Outputs {}–{} · peak {} ns</title></rect>"#,
                style, 4 + i * 9, 186 - h, h, start, stop - 1, peak).unwrap();
        }
        let line = 186 - height(PERIOD_NS);
        write!(s, r#"<path class="limit" d="M0 {line}H870"/>"#).unwrap();
        s
    }

    fn context(r: &Report) -> String {
        let mut s = String::new();
        if let Some(issue) = r.last_incident {
            let mut entry = |name: &str, row: Row| {
                writeln!(s, "<tr><th scope=\"row\">{}</th><td>#{}</td><td>{}</td><td>{}</td>\
                    <td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                    name, row.id, grouped((row.wake - row.due).div_ceil(1000)),
                    grouped((row.end - row.due).div_ceil(1000)), row.skipped, row.waits,
                    if row.late { "yes" } else { "no" }, flags(row)).unwrap();
            };
            if let Some(prev) = issue.before {
                entry("Before", prev);
            }
            entry("Start", issue.first);
            if issue.first.id != issue.last.id {
                entry("Last affected", issue.last);
            }
            if let Some(recovered) = issue.recovered {
                entry("Recovery", recovered);
            }
        } else {
            s.push_str("<tr><td colspan=\"8\">All outputs were on schedule.</td></tr>");
        }
        s
    }

    fn html(r: &Report) -> String {
        // The static document contains derived numbers and fixed labels only.
        include_str!("edge_replay/report.html")
            .replace("@SOURCE@", source(r))
            .replace("@CHECKSUM@", &format!("{:016x}", r.checksum))
            .replace("@SLOTS@", &grouped(r.slots()))
            .replace("@OUTPUTS@", &grouped(r.count))
            .replace("@END@", &grouped(r.count - 1))
            .replace("@SKIP@", &grouped(r.totals.skipped))
            .replace("@WAIT@", &grouped(r.totals.waits))
            .replace("@LATE@", &grouped(r.totals.late_outputs))
            .replace("@INCIDENTS@", &grouped(r.interrupted))
            .replace("@VETO@", &grouped(r.vetoes))
            .replace("@STALE@", &grouped(r.stale))
            .replace("@MISSES@", &grouped(r.work_misses))
            .replace("@P99@", &percentile(r))
            .replace("@MAXWAKE@", &grouped(r.max_wake.div_ceil(1000)))
            .replace("@MAXWORK@", &grouped(r.max_work.div_ceil(1000)))
            .replace("@MAXRESPONSE@", &grouped(r.totals.max_response_ns.div_ceil(1000)))
            .replace("@BARS@", &plot(r))
            .replace("@STORY@", &interruption(r))
            .replace("@ROWS@", &context(r))
    }

    pub fn run() -> Check<()> {
        let mut args = std::env::args_os().skip(1);
        let mode = args.next();
        let option = match &mode {
            None => "",
            Some(s) => s.to_str().ok_or("invalid option")?,
        };
        if args.next().is_some() || (mode.is_some() && option.is_empty())
            || !matches!(option, "" | "--demo" | "--demo-long" | "--recent" | "--html")
        {
            return Err("usage: edge-replay [--demo | --demo-long | --recent | --html]");
        }
        let mut out = BufWriter::new(io::stdout().lock());
        if option == "--demo" {
            demo(|bytes| out.write_all(bytes).is_ok()).ok_or("demo output failed")?;
        } else if option == "--demo-long" {
            simulation(|bytes| out.write_all(bytes).is_ok(), 60).ok_or("long demo output failed")?;
        } else {
            let report = read_trace(io::stdin().lock())?;
            let text = match option {
                "--recent" => recent(&report),
                "--html" => html(&report),
                _ => summary(&report),
            };
            out.write_all(text.as_bytes()).map_err(|_| "output failed")?;
        }
        out.flush().map_err(|_| "output flush failed")
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::analysis::{Row, MAX_ROWS, RECENT};

        // Independent wire fixture, including an externally calculated checksum.
        const ONE: &str = "edge1 start 0 1000000 1000000 1\n\
            edge1 tick 0 1000000 1000000 1000010 0 0\n\
            edge1 end 0 0 0 4544576755639215775\n";

        fn example() -> Vec<u8> {
            let mut data = Vec::new();
            demo(|b| { data.extend_from_slice(b); true }).unwrap();
            data
        }

        fn at(count: u64) -> Replay {
            Replay::start([0, PERIOD_NS, PERIOD_NS, count]).unwrap()
        }

        #[test]
        fn edge_wire_round_trip_and_short_writes() {
            let mut data = Vec::new();
            let mut tx = Export::begin(|b: &[u8]| { data.extend_from_slice(b); true }, 0, PERIOD_NS, 1).unwrap();
            tx.tick(PERIOD_NS, PERIOD_NS, PERIOD_NS + 10, 0, 0).unwrap();
            assert!(tx.tick(0, 0, 0, 0, 0).is_none());
            tx.finish(Totals::default()).unwrap();
            assert_eq!(data, ONE.as_bytes());
            let r = read_trace(io::BufReader::with_capacity(1, data.as_slice())).unwrap();
            assert_eq!(r.totals.max_response_ns, 10);
            assert_eq!(r.wake_p99_us(), Some(0));
            assert_eq!(r.interrupted, 0);
            assert!(read_trace(ONE.replace('\n', "\r\n").as_bytes()).is_ok());
            assert!(Export::begin(|_| false, 0, 1, 1).is_none());
            assert!(Export::begin(|_| true, 0, 1, 1).unwrap().finish(Totals::default()).is_none());
            for stop in [1, 2, 9997] {
                let mut n = 0;
                assert!(demo(|_| { n += 1; n != stop }).is_none());
                assert_eq!(n, stop);
            }
        }

        #[test]
        fn edge_ten_second_overload_and_recovery() {
            let data = example();
            let r = read_trace(data.as_slice()).unwrap();
            assert_eq!((r.slots(), r.count, r.interrupted), (10_000, 9995, 3));
            assert_eq!((r.totals.skipped, r.totals.waits, r.totals.late_outputs), (3, 2, 1));
            assert_eq!((r.vetoes, r.stale, r.work_misses), (1, 1, 0));
            assert_eq!((r.max_wake, r.totals.max_response_ns), (3_000_000, 3_050_000));
            assert_eq!(r.wake_p99_us(), Some(80));
            let last = r.last_incident.unwrap();
            assert_eq!((last.before.unwrap().id, last.before.unwrap().flags), (7200, VETO));
            assert_eq!((last.first.id, last.first.flags, last.first.waits), (7201, STALE, 2));
            assert_eq!(last.last, last.first);
            assert_eq!(last.recovered.unwrap().id, 7202);
            assert_eq!(r.gaps.iter().filter(|v| **v).count(), 3);
            assert_eq!(r.recent().count(), RECENT);
            assert_eq!(r.recent().next().unwrap().id, 9979);
            assert_eq!(r.recent().last().unwrap().id, 9994);
            let csv = recent(&r);
            assert_eq!(csv.lines().count(), 17);
            assert!(csv.lines().last().unwrap().starts_with("9994,10000000000,"));
            assert_eq!(summary(&r), summary(&read_trace(data.as_slice()).unwrap()));
        }

        #[test]
        fn edge_scripted_ring_keeps_waits_and_skips_distinct() {
            let mut bytes = Vec::new();
            let mut tx = Export::begin(|b: &[u8]| { bytes.extend_from_slice(b); true },
                trace::SCRIPTED, PERIOD_NS, 16).unwrap();
            let mut due = PERIOD_NS;
            let mut totals = Totals::default();
            for id in 0..16 {
                let waits = if (8..12).contains(&id) { 3 } else { 0 };
                for i in 0..waits {
                    let delay = if id == 8 && i == 0 { 2 * PERIOD_NS } else { 0 };
                    let x = Release::at(due, due + delay).unwrap();
                    totals.record(x, None).unwrap();
                    due = x.next_ns;
                }
                let x = Release::at(due, due + 99).unwrap();
                let end = x.wake_ns + 55;
                totals.record(x, Some(end)).unwrap();
                let flag = if waits > 0 { STALE } else if (4..8).contains(&id) { VETO } else { 0 };
                tx.tick(due, x.wake_ns, end, waits, flag).unwrap();
                due = x.next_ns;
            }
            tx.finish(totals).unwrap();
            let r = read_trace(bytes.as_slice()).unwrap();
            assert_eq!(r.totals, totals);
            assert_eq!((r.count, r.slots(), r.vetoes, r.stale), (16, 30, 4, 4));
            assert_eq!((r.totals.waits, r.totals.skipped), (12, 2));
            let last = r.last_incident.unwrap();
            assert_eq!((last.first.id, last.last.id, last.recovered.unwrap().id), (8, 11, 12));
            assert_eq!(last.first.skipped, 2);
            assert_eq!(r.recent().count(), 16);
            assert!(summary(&r).starts_with("Scripted controller"));
        }

        #[test]
        fn edge_truncation_corruption_and_trailing_data() {
            for n in 0..ONE.len() {
                assert!(read_trace(&ONE.as_bytes()[..n]).is_err());
            }
            for i in 0..ONE.len() {
                let mut bad = ONE.as_bytes().to_vec();
                bad[i] ^= 1;
                assert!(read_trace(bad.as_slice()).is_err(), "accepted damaged byte {i}");
            }
            for tail in ["x", "\n", ONE] {
                assert!(read_trace(format!("{ONE}{tail}").as_bytes()).is_err());
            }
            assert_eq!(read_trace(ONE.replace("end 0", "end 1").as_bytes()).err(),
                Some("incomplete trace or inconsistent totals"));
            assert_eq!(read_trace(ONE.replace("1000010", "1000011").as_bytes()).err(),
                Some("checksum mismatch"));
        }

        #[test]
        fn edge_bounded_records_and_header_validation() {
            let mut stream = io::BufReader::with_capacity(8, io::repeat(b'9'));
            assert_eq!(read_trace(&mut stream).err(), Some("oversized line"));
            for header in [
                [0, 1, 1, 1], [0, PERIOD_NS, 0, 1], [0, PERIOD_NS, 1, 0],
                [2, PERIOD_NS, 1, 1], [1, PERIOD_NS, 1, 15], [0, PERIOD_NS, 1, MAX_ROWS + 1],
            ] {
                assert!(Replay::start(header).is_err());
            }
            for bad in ["00", "+1", " 1", "-1", "18446744073709551616", "9\t", "1 0", "<script>"] {
                assert!(read_trace(ONE.replace("start 0", &format!("start {bad}")).as_bytes()).is_err());
            }
            assert!(core::mem::size_of::<Replay>() < 8192);
            assert!(core::mem::size_of::<Report>() < 8192);
            assert!(at(MAX_ROWS).finish([0; 4]).is_err());
        }

        #[test]
        fn edge_rejects_bad_sequence_clock_and_flags() {
            let p = PERIOD_NS;
            for row in [
                [1, p, p, p, 0, 0], [0, p, p - 1, p, 0, 0], [0, p, p, p - 1, 0, 0],
                [0, p, p, p, 1, 0], [0, p + 1, 2*p, 2*p, 1, 0], [0, 2*p, 2*p, 2*p, 0, 0],
                [0, 2*p, 2*p, 2*p, 2, 0], [0, p, u64::MAX, u64::MAX, 0, 0],
                [0, p, p, p, 0, 8], [0, p, p, p, 0, STALE | VETO],
                [0, p, p, 6*p, 0, WORK_MISS], [0, p, p, 6*p + 1, 0, 0],
            ] {
                assert!(at(1).push(row).is_err(), "{row:?}");
            }
            let mut r = at(2);
            r.push([0, p, p, 3*p, 0, 0]).unwrap();
            assert!(r.push([0, 2*p, 3*p, 3*p, 0, 0]).is_err());
            assert!(r.push([1, 2*p, 2*p, 2*p, 0, 0]).is_err());
            assert!(r.push([1, 3*p, 3*p, 3*p, 1, 0]).is_err());
            assert!(r.push([1, 2*p, 3*p, 3*p, 0, 0]).is_ok());
            assert!(r.push([2, 4*p, 4*p, 4*p, 0, 0]).is_err());
        }

        #[test]
        fn edge_exact_deadline_overrun_and_open_incident() {
            let p = PERIOD_NS;
            let mut bytes = Vec::new();
            let mut tx = Export::begin(|b: &[u8]| { bytes.extend_from_slice(b); true }, 0, p, 2).unwrap();
            tx.tick(p, p, 2*p, 0, 0).unwrap();
            tx.tick(2*p, 4*p, 9*p + 1, 0, WORK_MISS).unwrap();
            tx.finish(Totals { skipped: 2, late_outputs: 1, ..Totals::default() }).unwrap();
            let r = read_trace(bytes.as_slice()).unwrap();
            assert_eq!(r.wake_p99_us(), None);
            assert_eq!((r.work_misses, r.totals.late_outputs, r.interrupted), (1, 1, 1));
            let last = r.last_incident.unwrap();
            assert_eq!(last.before.unwrap(), Row { due: p, wake: p, end: 2*p, ..Row::default() });
            assert!(last.recovered.is_none());
            assert!(interruption(&r).contains("ends before recovery"));
        }

        #[test]
        fn edge_static_report_has_context_and_no_active_content() {
            let doc = html(&read_trace(example().as_slice()).unwrap());
            for term in ["Synthetic replay", "10,000 scheduled periods", "9,995", "3,050 µs",
                "#7200", "#7201", "#7202", "stale fallback", "default-src 'none'", "No hardware verdict"] {
                assert!(doc.contains(term), "missing {term}");
            }
            for term in ["<script", "src=", "href=", "http:", "https:", "url(", "@ROWS@", "@BARS@"] {
                assert!(!doc.contains(term), "unexpected {term}");
            }
            assert_eq!(doc.matches("<rect ").count(), BINS);
            assert_eq!(doc.matches("class=\"issue\"").count(), 3);
            let single = html(&read_trace(ONE.as_bytes()).unwrap());
            assert!(single.contains("All outputs were on schedule."));
            assert_eq!(single.matches("<rect ").count(), 1);
        }
    }
}
