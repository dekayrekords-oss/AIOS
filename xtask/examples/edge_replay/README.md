# AIOS offline controller replay

Inspect the events around a missed update on an x86-64 host. No model, daemon, driver, network connection or third-party crate is required. The command reads a finite capture from standard input. All reports wait for the entire input to pass validation. Invalid input or an output error returns exit status 2.

## Host use

From the repository root on an authorized build machine, build the tool in a fresh working destination.

```sh
rustc --edition=2021 -C target-cpu=x86-64 -O xtask/examples/edge_replay.rs -o edge-replay
./edge-replay --demo > example.edge1
./edge-replay < example.edge1
./edge-replay --recent < example.edge1
./edge-replay --html < example.edge1 > example.html
```

Choose unused output filenames. Keep the capture if a later pass needs to reproduce the report. The HTML file is standalone. Its chart groups consecutive outputs by index and plots the peak response in each group. The 1 ms dashed line is a reference. Orange marks a group containing an interruption. A row can have an on-time publication in its final slot after multiple earlier skips. A veto alone does not count as an interruption. Recovery means the next output without a gap, late completion or stale fallback. This is a description of the data, never a claim about physical recovery.

The short synthetic trace represents 10,000 slots. A delayed wake skips three periods. A separate publication ends 10 µs late. After a veto at output 7200, two wakes yield no output. The next output uses stale fallback. Regular output resumes at 7202. The longer `--demo-long` repeats the same inputs 60 times for a 600,000-slot file. Both generators run as fast as the host permits. Represented time, processing time and physical timing are different quantities.

## Controller source

The explicit `trace` argument to the existing standalone M1 fixture selects a post-loop export of the 16 simulated records. Normal standalone and coexist modes retain their normal summaries. Command, plant and telemetry schemas are unchanged. Capture only the dedicated output stream. Diagnostics mixed with records are rejected. Retain the controller exit code separately, including functional failure 15. A failed or short write ends the export with an error. A complete capture can describe a failed test. No launcher, boot change, hardware driver, guest run or network service is part of the example.

## Input contract

- ASCII decimal integers without leading zeros. Exactly one space between fields. LF or CRLF, including the final line. Limit 192 bytes per line including terminator. No trailing content.
- `edge1 start source period_ns first_due_ns output_count`. Source 0 is synthetic. Source 1 is a self-declared 16-output script. Period must be 1,000,000 ns. Initial due time is positive. The count is between 1 and 1,000,000.
- `edge1 tick id due_ns wake_ns published_ns waits flags`. IDs start at zero. The due time is the original release for this wake. Publication is sampled after the command is written. Waits are preceding wakes without output since the last record. The first record also accounts for any initial waits. A wait may itself have skipped releases. The schedule determines the exact aggregate gaps but does not recover individual wait timestamps. Flag bits are 1 for veto, 2 for stale fallback, 4 for work over 5 ms. Stale and veto are mutually exclusive.
- `edge1 end waits skipped late checksum`. The last number is unsigned decimal FNV-1a 64 over every prior numeric field in order, including the three totals. Each value contributes eight little-endian bytes. This detects accidental damage. Anyone can generate a consistent trace. It provides no authentication.
- A slot ending exactly at its deadline is on time. The next slot begins at the first grid boundary strictly after the wake. Scheduled slots equal outputs plus skipped periods plus waits. A late publication is already counted in outputs. A final overrun is recorded separately, without guessing future slots after the capture ends.
- The reported wake p99 is nearest rank, rounded up to the next whole microsecond. Values beyond the histogram range are labeled over 1000 µs. Only wakes with publications are measured. A capture with missing outputs cannot be used to show continuous timing compliance.

The analyzer holds a fixed 96-bin plot, histogram, 16 recent rows and latest interruption. Neither the analyzer nor the encoder needs the standard library. The CLI adds buffered host I/O and formats text, CSV and a static report. Its readback tests do not establish crash durability, performance on a particular PC or hardware timing acceptance.

## AIOS filesystem round trip

The sibling `edge_archive` example takes one Edge1 capture on standard input. It exercises the actual AIOS VFS and exFAT driver on a freshly allocated memory block, closes the file, checks the staged bytes, publishes a new name and reads it back. It drops the filesystem, creates a separate memory block from its sector contents, reopens exFAT, revalidates the newest committed capture, then returns its exact bytes on standard output. The buffer and all filesystem state are discarded on exit. This host example never takes a device or path argument.

```sh
cargo build --locked --release -p xtask --example edge_archive
target/release/examples/edge_archive < example.edge1 > recovered.edge1
cmp example.edge1 recovered.edge1
./edge-replay --html < recovered.edge1 > recovered.html
```

The reusable `archive` module takes an exclusively owned AIOS filesystem. It uses slots 0 through 15 and a maximum of 1 MiB per segment. Supply separate scratch space for the larger of the incoming and last committed segments. Split longer recordings into independently complete Edge1 captures before archival. The 600,000-slot replay intentionally exceeds this small-segment bound.

- The reserved namespace is `/E0000000.TMP` through `/E0000015.TMP` and their `.LOG` names. The caller must guarantee a single writer and a filesystem supporting rename. The VFS has no exclusive-create flag.
- A 32-byte header binds each segment to its slot, size and numeric trace checksum. The application never overwrites old files. Each visible stage consumes a slot even if publication fails. At capacity, retain the old volume and provide a new one.
- Recovery reports leftover stages alongside the highest published slot. A damaged published capture fails recovery. An explicit older-slot read is available. A publication error can occur after the rename is visible. Reopen and inspect before retrying. Never retry a failed close.
- A successful in-memory reopen proves the recorded bytes suffice for that reader. It does not qualify physical media, sudden power loss, reliable flush support or a booted background service.
