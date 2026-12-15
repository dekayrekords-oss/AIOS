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

The reusable `archive` module takes an exclusively owned AIOS filesystem. Its default text mode uses slots 0 through 15 and a maximum of 1 MiB per segment. Supply separate scratch space for the larger of the incoming and last committed segments. Split longer recordings into independently complete Edge1 captures before text archival. The 600,000-slot replay intentionally exceeds this small-segment bound.

- The reserved namespace is `/E0000000.TMP` through `/E0000015.TMP` and their `.LOG` names. The caller must guarantee a single writer and a filesystem supporting rename. The VFS has no exclusive-create flag.
- A 32-byte header binds each segment to its slot, size and numeric trace checksum. The application never overwrites old files. Each visible stage consumes a slot even if publication fails. At capacity, retain the old volume and provide a new one.
- Recovery reports leftover stages alongside the highest published slot. A damaged published capture fails recovery. An explicit older-slot read is available. A publication error can occur after the rename is visible. Reopen and inspect before retrying. Never retry a failed close.
- A successful in-memory reopen proves the recorded bytes suffice for that reader. It does not qualify physical media, sudden power loss, reliable flush support or a booted background service.

## Compact captures

Use this optional format to retain a longer stream and recover it in a separate process. Both modes that write to the in-memory volume follow the same stage, verification, publication and reopen procedure as the original text example. By default the text example retains its 1 MiB limit and rejects the long demonstration. Choose unused output filenames. On any error discard the command's output, including a partial write.

```sh
./edge-replay --demo-long > long.edge1
target/release/examples/edge_archive --pack < long.edge1 > long.pack
target/release/examples/edge_archive --unpack < long.pack > restored.edge1
cmp long.edge1 restored.edge1
./edge-replay --html < restored.edge1 > history.html
```

- `--pack` reads a line at a time, validates the full sequence and emits the packed payload after reopening the in-memory volume. The external file contains no VFS slot envelope. Save that file to retain it after exit.
- `--unpack` validates an entire packed payload before emitting Edge1 text. This path needs no exFAT instance. It preserves each LF or CRLF terminator. Both forms carry the original numeric checksum.
- `--compact` combines storage and restoration in one process, returning the original text. It is useful for a direct round trip.
- Compact segments use a separate set of 16 names from `/P0000000.TMP` to `/P0000015.TMP` and their `.LOG` equivalents. The same exclusive-writer rule applies. Their payload limit is 4 MiB per segment. The host fixture creates space for one maximum-size segment. Reserve space for directory entries and unfinished stages. The payload bound excludes the volume, readback buffers and host process. The codec has no allocator or device dependency.
- Size depends on the data. A segment costs 81 bytes plus six bytes per ordinary output and 46 bytes per wide output. Every wait, wake delay at or above 1,048,576 ns, or work interval at or above 8,388,608 ns requires a wide output. A capture that exceeds the byte or record limit is rejected in full. Split at complete capture boundaries.

### EDGEPK01 layout

All integers are little endian. An eight-byte ASCII magic is followed by one byte with CRLF flags for the header and footer in bits 0 and 1. Other bits are zero. The four original start fields are unsigned 64-bit integers. The count fixes the number of rows. The ID follows from the zero-based row index.

Each row starts with a 48-bit word. In ordinary rows bits 0–19 encode nanoseconds from due to wake, 20–42 nanoseconds from wake to publication, and 43–45 the original Edge1 flags. Bit 46 indicates CRLF. With zero waits the original due time equals the next expected release on the same grid, including any periods skipped during the preceding wake.

Bit 47 marks a wide row. In that case bits 0–45 must be zero, followed after the word by five unsigned 64-bit values for due, wake, publication, waits and flags. A wide record is invalid if an ordinary one suffices. The four original end fields follow the last row. A final unsigned 64-bit FNV-1a over every preceding packed byte binds the exact representation. Both checksums detect accidental corruption and provide no authentication. No compressor, OS service or model is required to reconstruct the event history.

## Recorder isolation on a Linux host

The Linux test harness starts only its own inference fixture in another process. It runs the M1 int8 network and the small, generated GGUF transformer. The healthy control supplies a response for each 64 ms window of simulated input. In separate cases the child waits between token evaluations, panics there, or exits during an incomplete reply. Only the test coordinator can release the wait or start a replacement. The archive thread has no model or child handle.

The telemetry source stays alive by design. It sends M1 wire records with a synthetic 1 ms release grid and flags an unavailable answer as stale. Only advice may be dropped on a full queue. Before any recovery, six 1,024-output segments must commit and reopen from in-memory exFAT sectors. The first segment spans the fault. The last 1,024 observations require healthy replies again. The tests independently check the grid, all flags, per-segment checksums and exact restored text, then read all seven files again. A stopped, gapped or duplicate telemetry source must fail the segment.

On the hosted Linux test lane the command is `cargo test --locked --release -p xtask --example edge_archive -- resilience::proof:: --test-threads=1 --show-output`. The ignored child entry point is selected explicitly by the parent. A child failure is accepted only at the specified boundary with its expected exit and no complete reply.

This measures the supplied-data recording path under worker failure. The opt-in scripted controller still exports after its loop finishes and can exhaust its own wait budget. These results cannot establish continuous controller publication, a deadline guarantee, a boot result or physical storage durability.

## Independent observations on a host

On an approved host, run the built `edge_archive --observe` with a dedicated controller pipe on standard input. Save stdout in a fresh file and check the exit status and the final `EDGE_OBSERVER audited=32` message on stderr. Use `edge_archive --check-observations` with that file on stdin to verify the recording offline. An empty or closed input is also a valid diagnostic case.

The default capture has four windows of 2,048 observations each, nominally 8.192 seconds. For a different horizon, give both commands the same explicit number of windows, from 1 through 300. For example, `--observe 1` and `--check-observations 1` use the original single window. The maximum covers 614,400 measurements. The caller determines the required length so a missing final window is detectable. Each window uses a fresh memory volume anchored to the prior verified sequence, due time and controller history. The exported stream retains earlier windows. The verifier uses one window of memory regardless of the capture length.

A separate thread measures actual time since start on a 1 ms grid. Each row gives the sequence number, due time, wake time, time after yielding to the scheduler (all times in ns) and periods skipped through that return. Yield duration is the difference between return and wake. Scheduling can be late. There is no backfill, real-time guarantee, model dependency, sensor emulation or motor command. A silent open pipe cannot prolong a capture. The output queue buffers four full windows. Exceeding that backlog stops capture with an explicit error.

The optional observation feed accepts one M1 script. Each LF-terminated line is `m1 tick wakeup_ns publish_ns jitter_ns trace_id flags` in decimal, starting at tick zero. The sender must forward actual ring publications in order and may send `timeout 7` only on observing that controller result. Original controller timestamps are in a separate clock domain. The collector places received events before the next probe. It never extrapolates controller output or infers a timeout from silence. A terminal event ends input collection. Later bytes are ignored. The host integration test taps the existing publication transport. The default controller and its post-loop Edge1 export are unchanged.

Each `watch1 start` carries the next sequence, due time, publication count, last publication timestamp and state (0 open, 1 EOF, 2 invalid, 7 reported timeout). A collector can remain open without any publications. The reader quarantines malformed or out-of-order events. Each `watch1 end` contains the decimal FNV-1a checksum of that segment's preceding bytes. These records are observations, never a completed Edge1 run. Checking integrity does not authenticate a sender.

Each group of 256 measurements commits through the AIOS VFS in a separate W namespace on memory-backed exFAT. Only data reopened from the sectors is emitted. The process audits all files again at the end. After a failed run keep any verified prefix as partial evidence. Full-stream verification rejects a short capture, corruption, discontinuities or extra bytes. No physical persistence or guest operation is implied.
