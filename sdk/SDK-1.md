# MEOW OS desktop kit 1

Swatch opens a dark blue window. Press Space to open the trusted Files picker.
Select one document and its bytes determine a new color. Cancel keeps the old
color. Escape closes the window. The C and Rust versions use the same protocol.
The app receives no path, permission token, directory, other document or device.

## Try the portable pieces

From the source root use an empty output directory. The samples compile without
Cargo dependencies, a network fetch or a signing key.

```sh
umask 077
out=$(mktemp -d)
rustc --edition=2021 --crate-name meow_wire --crate-type rlib sdk/client.rs -o "$out/libmeow_wire.rlib"
rustc --edition=2021 --crate-name swatch_rust --crate-type rlib --extern meow_wire="$out/libmeow_wire.rlib" sdk/example.rs -o "$out/libswatch_rust.rlib"
cc -std=c11 -Wall -Wextra -Werror -c sdk/example.c -o "$out/swatch.o"
python3 -I -B sdk/bundle.py c "$out/c.source"
python3 -I -B sdk/bundle.py rust "$out/rust.source"
```

The packer writes a new, unsigned MEOWPK01 source envelope. It refuses an
existing destination. It pins the interface and sample via SHA-256 over
SWATCH01, little-endian u32 interface size, interface bytes then source bytes.
It requests UI, EVENTS and READ_SELECTED, with version, SDK and schema 1.
The two languages have distinct package names. Rebuild from the same bytes
to obtain identical output for each language. Signing and installation in
the test rely on a fresh in-process fixture key and the package store. Only
the unsigned portion is reproducible. Never run untrusted source. The test
builds the two pinned samples separately from package validation.

## Application callback

Rust calls swatch(&[u8]) and returns Option<[u8;32]>. C calls
swatch(input, byte_count, output) with a readable span and a disjoint
writable 32-byte output. C returns 1 for a reply or 0 for invalid input,
leaving the output untouched in the latter case. No pointers cross the wire.
Send exactly one reply per valid delivery. No periodic polling is required
by an app. The host calls the app again when it has an event.

All integers use little-endian order. Fields and lengths are exact.

| Offset | Type | Meaning |
|---|---|---|
| 0 | u16 | Version 1 |
| 2 | u8 | Kind below |
| 3 | u8 | Zero |
| 4 | u32 | Total size including header |
| 8 | u64 | Nonzero window epoch and slot, echoed unchanged |
| 16 | u64 | Nonzero per-window sequence, echoed unchanged |
| 24 | u32 | A |
| 28 | u32 | B |
| 32 | bytes | Only a selected file may append 0 to 3584 bytes |

| Input | A | B |
|---|---|---|
| 1 open | client pixel width | height |
| 2 key down | 16-bit logical code | 8-bit modifiers |
| 3 pointer | local x, y in low, high 16 bits | button mask |
| 4 selected | 0 | 0 |
| 5 canceled | 0 | 0 |
| 6 events lost | 0 | 0 |

All replies are exactly 32 bytes. Kind 16 fills the client with A in
0x00RRGGBB, B zero. Kind 17 asks for the picker, 18 waits and 19 exits.
These three require A and B zero. A focus-checked, unmodified Space delivery
and READ_SELECTED are both required for the picker. The host retains the
ticket. The chooser closes before delivery. Each choice consumes that request
and queued gestures are discarded. No write operation is defined in v1.

## Host integration

The trusted loader must match a verified installed package to its principal,
pixel format and mounted home. Route::open creates one real client surface.
Drive Route::event on launch and input, Route::reply on return and
Route::complete only from a trusted selection or cancellation. Busy means
a delivery is outstanding or focus is elsewhere. Closed invalidates the route
and wins over a pending choice. Lost requires discarding transient gestures.
Size, Version, Malformed, Stale and Denied reject invalid messages. A denied
selection consumes that ticket and returns the host to idle. On transport
error, timeout or client death the supervisor calls Route::stop or disconnects
the principal. Do not routinely retry invalid replies. Unavailable requires
a fresh session. No timeout scheduler is included.

The guarded host suite in tests/robot-stability/sdk_checks.rs links the real
desktop, vault and package adapters, compares C and Rust, and checks actual
composed pixels. It uses an in-memory disk. This is a host reference kit.
The kernel loader, process boundary, persistent keystore and live syscall
delivery still need integration. No guest, robot or physical display is used.
