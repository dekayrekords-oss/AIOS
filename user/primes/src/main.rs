#![no_std]
#![no_main]

mod report;

/// Sieve of Eratosthenes up to an optional argument (default 199). Prints the
/// primes then their count — a CPU-and-syscall smoke test. Returns the count
/// mod 256 as the exit code so `wait` can be asserted on.
#[no_mangle]
pub extern "C" fn prog_main(argc: isize, argv: *const *const u8) -> isize {
    let limit = parse_limit(argc, argv).max(2) as usize;
    // Buffer the whole report, then write it in CONSOLE_MAX chunks. The old
    // shape issued two writes per prime (the decimal and a space) plus five.
    // One `SYS_WRITE` longer than `CONSOLE_MAX` writes nothing, so `primes
    // 4096` would print nothing and still exit with the count.
    let report = report::format_report(limit);
    if !report::write_chunks(report.as_slice(), |chunk| {
        userlib::write(userlib::STDOUT_FD, chunk)
    }) {
        return -1;
    }
    (report.count() & 0xFF) as isize
}

fn parse_limit(argc: isize, argv: *const *const u8) -> u64 {
    if argc < 2 {
        return 199;
    }
    // argv layout: [argv[0]=name, argv[1], ...] each a NUL-terminated string.
    let argp = unsafe { argv.add(1) };
    let p = unsafe { *argp };
    let mut v = 0u64;
    let mut i = 0usize;
    loop {
        let b = unsafe { *p.add(i) };
        if b == 0 {
            break;
        }
        if !b.is_ascii_digit() {
            return 199;
        }
        v = v.saturating_mul(10).saturating_add((b - b'0') as u64);
        i += 1;
        if v > 4096 {
            return 4096;
        }
    }
    v
}
