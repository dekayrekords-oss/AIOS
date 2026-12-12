# `aios-bus`

User-space library for the AIOS robotics shared-memory bus
(`docs/ROBOTICS_BUS_SPEC.md` §4, §6, §12).

It is the safe wrapper around `userlib`'s
`shm_create` / `shm_map` / `shm_unmap` / `wait_word` / `wake_word`: the
kernel does zero work per sample, and a sleeping subscriber is the only
reason a publish ever makes a syscall.

## Modules

| Module | What it is |
| --- | --- |
| `header` | The wire format: `RegionHeader` at 0x00, the 32-byte `SampleHeader`, `Region`/`TailRegion` views, `Config`, `Layout`, `Error`. Syscall-free. |
| `latest` | Kind 1: one writer, four rotating buffers, any number of lock-free readers, `Fresh`/`Stale`/`None` with the age decision §7 requires. |
| `ring` | Kind 2: single producer / single consumer, monotonic `head`, separate read-write tail region, reliable (`Full`) or lossy (overwrite + `dropped`). |
| `pool` | Kind 3: fixed-size frames handed off by 16-byte descriptor with zero payload copies, generation-checked reader leases and publisher-owned reclamation. |
| `schema` | Topic-name validation and the compile-time `schema_id` hash the registry will use. |
| `sys` | **User target only.** Types that own their `SYS_SHM_*` mappings: latest, ring and pool publishers/subscribers, `Mapping`, `clock_ns`. |

## Kind 1 in one page

```rust
use aios_bus::{header::Config, sys, schema::SchemaExpectation};

let mut publisher = sys::LatestPublisher::create(
    Config::latest(0x1234_5678, 1, 64)   // schema id, major, bytes per slot
        .with_max_age_ns(50_000_000)
        .single_writer(),
)?;
let handle = publisher.handle();         // SYS_IPC_GRANT READ to subscribers

publisher.publish(&payload, stamp_ns, trace_id)?;
```

The subscriber maps the granted handle read-only and takes the newest
complete sample:

```rust
// SAFETY: the granted mapping is known to fit the publisher's declared header.
let subscriber = unsafe {
    sys::LatestSubscriber::open(
        granted_handle,
        Some(SchemaExpectation::new(0x1234_5678, 1)),
    )?
};
let mut buf = [0u8; 32];
match subscriber.latest(sys::clock_ns(), &mut buf)? {
    aios_bus::LatestSample::Fresh(info) => { /* use &buf[..info.len] */ }
    aios_bus::LatestSample::Stale { info, age_ns } => { /* fall back */ }
    aios_bus::LatestSample::None => { /* nothing published yet */ }
}
```

## Kind 2 and the tail region

A Kind 2 publisher owns the payload region **and** a one-page tail region.
The payload handle is granted `READ`; the tail handle is granted
`READ | WRITE` because the subscriber writes `tail` and `notify`.  The
publisher keeps its own read-write mapping of the same page because it owns
the `waiters` word (producers parked for space).

```rust
let (mut publisher, tail_handle) = sys::RingPublisher::create(
    Config::ring(schema_id, 1, 64, 256).lossy(),
)?;
let data_handle = publisher.handle();
// grant data_handle READ and tail_handle READ|WRITE to the subscriber

publisher.publish(&sample, stamp_ns, trace_id)?;   // Full or overwrite
```

Tail region layout (one page; this crate defines the first 0x14 bytes):

| Offset | Field |
| --- | --- |
| 0x00 | `u64` monotonic `tail` |
| 0x08 | `u32` `notify` (bumped on every consume) |
| 0x0C | `u32` `waiters` (producers parked for space) |
| 0x10 | `u32` subscriber `waiters` (readers parked for data) |

`bus_pub`/`bus_sub` already use offsets 0x00 and 0x08; 0x0C and 0x10 are
additive.

### Wake-ups and `waiters`

A Kind 1 subscriber is granted `READ` only (§7 of the spec), so it cannot write
the header's `waiters` word.  A publish therefore bumps `notify` and calls
`SYS_WAKE` unconditionally; correctness does not depend on the count because
`SYS_WAIT` takes the expected `notify` value and re-checks it under the wait
queue's lock (a publish between the snapshot and the park returns `Changed`,
never sleeps through).  The header `waiters` word stays 0 and is advisory.

The Kind 2/3 tail page is different: each side owns separate words.  A
consuming subscriber wakes producers only when at least one is parked, and a
publisher wakes subscribers only when the subscriber-owned count at 0x10 is
nonzero.  Attaching a replacement consumer clears a count left by a dead one.

Restoring the §4.1 Kind 1 "wake only if `waiters != 0`" optimisation still
needs a kernel-maintained count (or a separate subscriber-owned region); it is
an open item, not a correctness gap.

## Kind 3: zero-copy frames

A pool topic owns three regions: the read-only-to-subscribers frame pool, a
reliable Kind 2 descriptor ring, and the consumer's read-write tail region.
The publisher fills a reserved frame in place and publishes only a 16-byte
`Descriptor { index, generation, len, flags }`; the subscriber reads that same
frame in place.  No frame bytes are copied by the hand-off.

```rust
use aios_bus::{header::Config, pool, sys};

let (mut publisher, handles) = sys::PoolPublisher::create(
    Config::pool(0x1234, 1, 256 * 1024, 16), // schema, version, frame bytes, frames
    256,                                     // descriptor slots, power of two
)?;
// In the subscriber process, after granting handles.pool and
// handles.descriptors READ and handles.tail READ|WRITE:

let mut frame = publisher.acquire()?;
frame.payload_mut()[..payload.len()].copy_from_slice(payload);
let published = frame.publish(payload.len(), stamp_ns, trace_id)?;

// SAFETY: this process is the tail's exclusive consumer. Declared geometries
// are checked against the kernel-authoritative sizes from SYS_SHM_INFO.
let mut subscriber = unsafe { sys::PoolSubscriber::open(handles, None)? };
if let Some(frame) = subscriber.checkout()? {
    assert_eq!(frame.info(), published);
    consume_in_place(frame.payload());
    frame.checked_release()?; // revalidates generation after the read
}
// Or: subscriber.checkout_at(now_ns)? makes the Fresh/Stale decision for you.
```

The pool metadata table starts at 0x1000, with one 64-byte record per frame
(`generation`, descriptor `refs`, `state`); frame data starts on the next page
after that table.  `refs` is publisher-owned and counts descriptors still in
the published ring window, not consumers.  A reader lease keeps its descriptor
in that window until release, so the publisher cannot regenerate a frame while
it is reachable.  Reclamation retires newly released descriptors incrementally;
opening a publisher reconciles metadata left by a writer that died mid-fill.
Core `Publisher::new`/`Subscriber::new` are unsafe because their copyable region
views must have exclusive writer/consumer ownership; the syscall wrappers
provide that ownership.  `checkout(&mut self)` returns an exclusive lease, so a
second checkout or direct tail advance cannot alias a live payload borrow.

The subscriber-owned tail word at 0x10 counts parked readers.  A pool publish
calls `SYS_WAKE` only when that count is nonzero; the compare-and-park re-check
closes the race when it is zero, preserving the no-sleeper zero-syscall path.

The descriptor ring is deliberately **reliable**.  A lossy overwrite could
invalidate a descriptor whose frame a reader still holds.  A crashed consumer
therefore leaves its private ring full until registry cleanup, matching §4.2;
it does not leave an atomic reference the publisher waits on.  Writer death
before descriptor publication exposes no new frame; death after publication
leaves a complete frame and descriptor.

## Wire format

Region header (`ROBOTICS_BUS_SPEC.md` §4), little-endian, naturally aligned:

| Offset | Size | Field |
| ---: | ---: | --- |
| 0x00 | 8 | `magic` = `AIOSBUS\0` |
| 0x08 | 2 | `abi_major` (0) |
| 0x0A | 2 | `abi_minor` |
| 0x0C | 4 | `kind` (1 latest, 2 ring, 3 pool) |
| 0x10 | 8 | `schema_id` |
| 0x18 | 4 | `schema_version` |
| 0x1C | 4 | `slot_size` (sample header + payload for Kind 1/2; raw frame bytes for Kind 3) |
| 0x20 | 4 | `slot_count` (4 for Kind 1, power of two for Kind 2, frame count for Kind 3) |
| 0x24 | 4 | `flags` (bit 0 single writer, bit 1 lossy) |
| 0x28 | 8 | `data_offset` (page aligned) |
| 0x30 | 8 | `writer_id` |
| 0x38 | 8 | `writer_epoch` |
| 0x40 | 4 | `state` (0 initialising, 1 live, 2 closed) |
| 0x44 | 4 | `notify` |
| 0x48 | 4 | `waiters` |
| 0x4C | 4 | `reserved` (must be 0) |
| 0x50 | 8 | `period_ns` |
| 0x58 | 8 | `max_age_ns` |
| 0x80 | — | Kind 1 `latest` (u32) / Kind 2 `head` (u64) |

Sample header: `seq` at 0x00, `stamp_ns` at 0x08, `len` at 0x10, `flags` at
0x14, `trace_id` at 0x18 (32 bytes total).  In a Kind 3 descriptor ring this
header's 16-byte payload is `Descriptor { index, generation, len, flags }`;
the referenced pool frame itself is raw payload and has no sample header.

## Building and testing

- Host (the same crate, syscall-free core):
  `cargo test -p aios-bus` — also run by `make test` as the `aios-bus`
  suite.  The `model` tests exhaust every writer shared-memory step for
  latest-value, ring and frame pool, stopping the writer at each prefix and
  checking the real reader sees only a complete old or new sample.
- AIOS user target:
  `cargo build -p aios-bus --target x86_64-unknown-none --release`
  (`scripts/build-user.sh` includes it, so `make userspace` keeps it
  compiling).

The `sys` module exists only under
`cfg(all(target_arch = "x86_64", target_os = "none"))`; that is also where
the `userlib` path dependency applies.  On the host, a `wait` reports
`Changed` and a `wake` is a no-op, so the host tests exercise the memory
algorithms rather than the scheduler.

### R1 host evidence

The crate baseline was 68 passing tests.  The frame-pool work adds 33:
18 pool protocol tests, six layout/validation tests, and nine model tests.
Production step plans cover 11 latest-value death prefixes, 11 ring prefixes
and 32 frame-pool prefixes (54 total, including every descriptor-byte store).
The compliant interleaving models exhaust 1,001 latest-value, 3,003 ring and
462 pool orderings.  Slow-reader same-slot/same-frame models add 6,435
latest-value, 6,435 ring and 56 pool orderings to stress sequence/generation
re-validation (17,392 interleavings total).  Debug and release runs both pass
all 101 tests.

No new guest test is required for this card: Kind 3 adds no syscall or kernel
state machine.  It composes the already guest-qualified read-only payload
mapping and read-write tail mapping; the new descriptor, generation, lease and
reclamation protocol is exercised exhaustively on the host.

## Deliberately out of scope

- **The registry service (§6).** It is a separate card. This crate carries
  the header fields, schema checking and topic-name rules the registry will
  use.
- **The §5 time page.** `sys::clock_ns()` uses `SYS_CLOCK_MS` (1 ms
  resolution) until the vDSO-style page lands.
- **Revocation.** `SYS_SHM_INFO` now supplies the kernel-authoritative mapped
  length, and syscall-backed opens reject geometry larger than the mapping.
  `open`/`open_sized` remain unsafe because the caller must still guarantee
  exclusive ownership of a consumer tail.
- **Fan-out.** §4.2 gives each subscriber its own ring; a multi-subscriber
  publisher creates one ring per subscriber. This crate provides the
  single-ring building block, not a registry-backed fan-out manager.
