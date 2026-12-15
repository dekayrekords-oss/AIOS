use super::{
    archive, compact,
    host::{encode_from, restore_to, Volume},
    timing::{Release, Totals, PERIOD_NS as P},
    trace::{Export, STALE, VETO, WORK_MISS},
};
use aios_vfs::{FileSystem, OpenFlags, Path};
use std::io::{self, Write};

fn capture(rows: &[[u64; 5]], source: u64) -> Vec<u8> {
    let mut text = Vec::new();
    let mut writer = Export::begin(|line: &[u8]| {
        text.extend_from_slice(line);
        true
    }, source, P, rows.len() as u64).unwrap();
    let mut next = P;
    let mut totals = Totals::default();
    for &[due, wake, end, waits, flags] in rows {
        // Independent schedule arithmetic for the footer.
        totals.waits += waits;
        totals.skipped += (due - next) / P - waits + (wake - due) / P;
        next = due + ((wake - due) / P + 1) * P;
        totals.late_outputs += u64::from(end > next);
        writer.tick(due, wake, end, waits, flags).unwrap();
    }
    writer.finish(totals).unwrap();
    text
}

fn packed(text: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0; text.len() + 256];
    let n = encode_from(text, &mut bytes).unwrap();
    bytes.truncate(n);
    bytes
}

fn round_trip(text: &[u8]) -> Vec<u8> {
    let bytes = packed(text);
    let mut restored = Vec::new();
    restore_to(&bytes, &mut restored).unwrap();
    assert_eq!(restored, text);
    assert_eq!(packed(&restored), bytes);
    bytes
}

fn reseal(bytes: &mut [u8]) {
    let last = bytes.len() - 8;
    let mut h = 14695981039346656037u64;
    for &b in &bytes[..last] {
        h ^= u64::from(b);
        h = h.wrapping_mul(1099511628211);
    }
    bytes[last..].copy_from_slice(&h.to_le_bytes());
}

fn refused(bytes: &[u8]) {
    let mut output = Vec::new();
    assert!(restore_to(bytes, &mut output).is_err());
    assert!(output.is_empty());
}

#[test]
fn compact_boundaries_and_known_record_layout() {
    for delay in [0, P - 1, P, (1 << 20) - 1, 1 << 20, P * 17] {
        for work in [0, 5 * P, 5 * P + 1, (1 << 23) - 1, 1 << 23] {
            for decision in [0, STALE, VETO] {
                let flags = decision | if work > 5 * P { WORK_MISS } else { 0 };
                let bytes = round_trip(&capture(&[[P, P + delay, P + delay + work, 0, flags]], 0));
                if delay < 1 << 20 && work < 1 << 23 {
                    assert_eq!(bytes.len(), 87);
                    let record = delay | work << 20 | flags << 43;
                    assert_eq!(&bytes[41..47], &record.to_le_bytes()[..6]);
                } else {
                    assert_eq!(bytes.len(), 127);
                    assert_eq!(&bytes[41..47], &[0, 0, 0, 0, 0, 128]);
                }
            }
        }
    }
}

#[test]
fn compact_scripted_and_mixed_terminators_are_lossless() {
    let rows: Vec<_> = (1..=16).map(|i| [i * P, i * P + 1, i * P + 9, 0, 0]).collect();
    for style in 0u8..8 {
        let original = capture(&rows, 1);
        let mut text = vec![];
        for (i, row) in original.split_inclusive(|&b| b == b'\n').enumerate() {
            text.extend_from_slice(&row[..row.len() - 1]);
            let bit = match i { 0 => 1, 17 => 2, _ if i % 2 == 0 => 4, _ => 0 };
            if style & bit != 0 {
                text.push(b'\r');
            }
            text.push(b'\n');
        }
        let bytes = round_trip(&text);
        assert_eq!(bytes[8], style & 3);
        assert_eq!(compact::inspect(&bytes).unwrap().origin, 1);
    }
}

#[test]
fn compact_waits_skips_overruns_and_recovery() {
    let due = P * 1_000_010;
    let rows = [
        [P, P, P + 100, 0, VETO],
        [due, due + P * 4, due + P * 13, 1000, STALE | WORK_MISS],
        [due + P * 5, due + P * 13, due + P * 13 + 1, 0, 0],
        [due + P * 14, due + P * 14, due + P * 14 + 1, 0, 0],
    ];
    let bytes = round_trip(&capture(&rows, 0));
    let r = compact::inspect(&bytes).unwrap();
    assert_eq!((r.totals.waits, r.totals.skipped, r.totals.late_outputs), (1000, 999_020, 1));
    assert_eq!((r.vetoes, r.stale, r.work_misses), (1, 1, 1));
    assert_eq!(r.last_incident.unwrap().recovered.unwrap().id, 3);
}

#[test]
fn compact_varied_stream_reconstructs_the_original_grid() {
    let series = |serialize: bool| {
        let mut previous_end = 0;
        let mut rows = Vec::new();
        let mut due = P;
        for i in 0..12000 {
            let waits = if i % 173 == 11 { 3 } else { 0 };
            due += waits * P;
            let proposed = due + (i * 7919) % (P * 3);
            let wake = if serialize { proposed.max(previous_end) } else { proposed };
            let end = wake + (i * 811) % 60000;
            let flags = match i % 37 { 1 => VETO, 2 => STALE, _ => 0 };
            rows.push([due, wake, end, waits, flags]);
            previous_end = end;
            due = Release::at(due, wake).unwrap().next_ns;
        }
        rows
    };
    // Preserve the original sawtooth wrap as a refusal case. Its proposed
    // wake sometimes precedes the previous publication, even on a fixed grid.
    let overlapping = series(false);
    assert!(overlapping.windows(2).any(|w| w[1][1] < w[0][2]));
    let invalid = capture(&overlapping, 0);
    let mut scratch = vec![0; invalid.len() + 256];
    assert_eq!(encode_from(&invalid[..], &mut scratch), Err("overlapping updates"));

    let rows = series(true);
    assert!(rows.windows(2).all(|w| w[1][1] >= w[0][2]));
    assert!(rows.iter().any(|r| r[1] - r[0] >= P));
    assert!(rows.iter().any(|r| r[3] != 0));
    let text = capture(&rows, 0);
    let bytes = round_trip(&text);
    assert_eq!(compact::inspect(&bytes).unwrap().count, rows.len() as u64);
}

#[test]
fn compact_length_checksum_and_trailing_errors_are_atomic() {
    let mut bytes = packed(&capture(&[[P, P, P + 1, 0, 0], [4 * P, 4 * P, 4 * P, 2, 0]], 0));
    for end in 0..bytes.len() {
        refused(&bytes[..end]);
    }
    for i in 0..bytes.len() {
        bytes[i] ^= 1;
        refused(&bytes);
        bytes[i] ^= 1;
    }
    bytes.push(0);
    reseal(&mut bytes);
    refused(&bytes);
    refused(&vec![0; compact::LIMIT + 1]);
}

#[test]
fn compact_rejects_resealed_noncanonical_and_overflow_data() {
    let original = packed(&capture(&[[P, P + 1, P + 3, 0, 0]], 0));
    for (index, mask) in [(0, 1), (8, 4), (41, 2), (46, 24), (47, 1), (71, 1)] {
        let mut bytes = original.clone();
        bytes[index] ^= mask;
        reseal(&mut bytes);
        refused(&bytes);
    }
    let mut bytes = original.clone();
    bytes[25..33].copy_from_slice(&u64::MAX.to_le_bytes());
    reseal(&mut bytes);
    assert_eq!(compact::inspect(&bytes).err(), Some("invalid compact record"));
    let mut wide = original;
    wide[41..47].copy_from_slice(&[0, 0, 0, 0, 0, 128]);
    let fields: Vec<u8> = [P, P + 1, P + 3, 0, 0].into_iter().flat_map(u64::to_le_bytes).collect();
    drop(wide.splice(47..47, fields));
    reseal(&mut wide);
    assert_eq!(compact::inspect(&wide).err(), Some("redundant wide record"));
    wide[42] = 1;
    reseal(&mut wide);
    refused(&wide);
}

#[test]
fn compact_input_and_buffer_limits_never_truncate() {
    let text = capture(&[[P, P + 2, P + 5, 0, 0]], 0);
    let mut buf = [0; 87];
    assert_eq!(encode_from(&text[..], &mut buf), Ok(87));
    assert!(encode_from(&text[..], &mut buf[..86]).is_err());
    let bad = [&text[..], b"extra"].concat();
    assert!(encode_from(&bad[..], &mut buf).is_err());
    assert!(encode_from(&text[..text.len() - 1], &mut buf).is_err());
    assert!(encode_from(&[b'x'; 193][..], &mut buf).is_err());
    assert!(compact::encode(|_| Ok(usize::MAX), &mut buf).is_err());
    assert_eq!(compact::encode(|_| Err("input fault"), &mut buf), Err("input fault"));
}

#[test]
fn compact_output_failure_reaches_the_caller() {
    struct Sink(bool);
    impl Write for Sink {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            Ok(if self.0 { bytes.len() } else { 0 })
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::other("flush failed"))
        }
    }
    let bytes = packed(&capture(&[[P, P, P, 0, 0]], 0));
    assert_eq!(restore_to(&bytes, Sink(false)), Err("output failed"));
    assert_eq!(restore_to(&bytes, Sink(true)), Err("flush failed"));
}

#[test]
fn compact_independent_names_and_damage_on_real_memory_exfat() {
    let volume = Volume::packed();
    let text = capture(&[[P, P, P + 10, 0, 0]], 0);
    let bytes = packed(&text);
    let mut scratch = [0; 512];
    let p = Path::parse("/P0000001.LOG").unwrap();
    {
        let mut fs = volume.open().unwrap();
        assert!(archive::append_compact(&mut fs, &text, &mut scratch).is_err());
        assert!(archive::append(&mut fs, &bytes, &mut scratch).is_err());
        assert!(archive::append_compact(&mut fs, &bytes, &mut scratch[..86]).is_err());
        assert_eq!(archive::append(&mut fs, &text, &mut scratch).unwrap(), 0);
        assert_eq!(archive::append_compact(&mut fs, &bytes, &mut scratch).unwrap(), 0);
        assert_eq!(archive::append_compact(&mut fs, &bytes, &mut scratch).unwrap(), 1);
    }
    let fresh = volume.reopen().unwrap();
    let mut fs = fresh.open().unwrap();
    let c = archive::recover_compact(&mut fs, &mut scratch).unwrap().capture;
    assert_eq!(c.slot, 1);
    assert_eq!(&scratch[..c.len], &bytes[..]);
    let file = fs.open(&p, OpenFlags::TRUNCATE).unwrap();
    assert_eq!(fs.write(file, &[0; 120]).unwrap(), 120);
    fs.close(file).unwrap();
    fs.flush_cache().unwrap();
    assert!(archive::recover_compact(&mut fs, &mut scratch).is_err());
    assert!(archive::append_compact(&mut fs, &bytes, &mut scratch).is_err());
    let old = archive::recover(&mut fs, &mut scratch).unwrap().capture;
    assert_eq!(old.slot, 0);
    assert_eq!(&scratch[..old.len], &text[..]);
}

#[test]
fn compact_full_store_never_seals_a_prefix() {
    use super::trace::Digest;
    let mut dst = vec![0xa5; compact::LIMIT + 64];
    for count in [699_037u64, 699_038] {
        let mut index = 0;
        let mut hash = Digest::new();
        let result = compact::encode(|buf| {
            let line = if index == 0 {
                hash.add(&[0, P, P, count]);
                format!("edge1 start 0 {P} {P} {count}\n")
            } else if index <= count {
                let id = index - 1;
                let t = index * P;
                hash.add(&[id, t, t, t, 0, 0]);
                format!("edge1 tick {id} {t} {t} {t} 0 0\n")
            } else if index == count + 1 {
                let digest = hash.add(&[0, 0, 0]);
                format!("edge1 end 0 0 0 {digest}\n")
            } else {
                return Ok(0);
            };
            index += 1;
            buf[..line.len()].copy_from_slice(line.as_bytes());
            Ok(line.len())
        }, &mut dst);
        if count == 699_037 {
            let len = result.unwrap();
            assert_eq!(len, compact::LIMIT - 1);
            assert_eq!(compact::inspect(&dst[..len]).unwrap().count, count);
        } else {
            assert_eq!(result, Err("compact capture full"));
            assert!(compact::inspect(&dst[..compact::LIMIT - 1]).is_err());
        }
        assert_eq!(dst[compact::LIMIT..], [0xa5; 64]);
    }
}
