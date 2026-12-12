//! Host check that a primes report longer than `CONSOLE_MAX` is fully written.
//!
//! `user/primes/src/report.rs` has no `userlib` dependency, so this compiles
//! the guest's chunker and report formatter. The sink copies `console_write`:
//! a slice longer than 256 returns -1 and commits nothing.

#![cfg(test)]

#[path = "../../user/primes/src/report.rs"]
mod report;

use report::{format_report, write_chunks, CONSOLE_MAX};

/// Kernel rule: longer than `CONSOLE_MAX` fails the call and writes nothing.
fn console_write(out: &mut Vec<u8>, chunk: &[u8]) -> i64 {
    if chunk.len() > CONSOLE_MAX {
        return -1;
    }
    out.extend_from_slice(chunk);
    chunk.len() as i64
}

#[test]
fn primes_199_fits_in_one_write_and_comes_back_whole() {
    let report = format_report(199);
    let bytes = report.as_slice();
    assert!(bytes.len() <= CONSOLE_MAX, "len {}", bytes.len());
    assert!(bytes.starts_with(b"2 3 5 7 "));
    assert!(bytes.ends_with(b"\nprimes up to 199: 46\n"));
    assert_eq!(report.count(), 46);

    let mut out = Vec::new();
    let mut calls = 0usize;
    assert!(write_chunks(bytes, |chunk| {
        calls += 1;
        console_write(&mut out, chunk)
    }));
    assert_eq!(calls, 1);
    assert_eq!(out, bytes);
}

#[test]
fn primes_4096_is_longer_than_one_write_and_comes_back_whole() {
    let report = format_report(4096);
    let bytes = report.as_slice();
    assert!(bytes.len() > CONSOLE_MAX, "len {}", bytes.len());
    let trailer = format!("\nprimes up to 4095: {}\n", report.count());
    assert!(bytes.ends_with(trailer.as_bytes()));

    let mut refused = Vec::new();
    assert_eq!(console_write(&mut refused, bytes), -1);
    assert!(refused.is_empty());

    let mut out = Vec::new();
    let mut calls = Vec::new();
    assert!(write_chunks(bytes, |chunk| {
        calls.push(chunk.len());
        console_write(&mut out, chunk)
    }));
    assert!(calls.len() > 1);
    assert!(calls.iter().all(|n| *n <= CONSOLE_MAX));
    assert_eq!(calls.iter().sum::<usize>(), bytes.len());
    assert_eq!(out, bytes);
}

#[test]
fn a_refused_or_short_chunk_stops_and_does_not_claim_success() {
    let report = format_report(4096);
    let bytes = report.as_slice();

    let mut calls = 0usize;
    let mut out = Vec::new();
    let refused = write_chunks(&bytes, |chunk| {
        calls += 1;
        if calls == 2 {
            return -1;
        }
        console_write(&mut out, chunk)
    });
    assert!(!refused);
    assert_eq!(calls, 2);
    assert_eq!(out.as_slice(), &bytes[..CONSOLE_MAX]);

    let mut short_calls = 0usize;
    let short = write_chunks(&bytes, |chunk| {
        short_calls += 1;
        if chunk.len() > 1 {
            1
        } else {
            chunk.len() as i64
        }
    });
    assert!(!short);
    assert_eq!(short_calls, 1);
}

#[test]
fn console_max_matches_the_kernel() {
    let kernel = include_str!("../../kernel/src/syscall.rs");
    assert!(
        kernel.contains("const CONSOLE_MAX: usize = 256;"),
        "primes CONSOLE_MAX must stay equal to the kernel constant"
    );
    assert_eq!(CONSOLE_MAX, 256);
}
