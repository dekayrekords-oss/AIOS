# AIOS test harness

Owner: Agent D. Everything the harness is made of lives in `xtask/`,
`tests/`, `.github/workflows/`, `Makefile`, and the artifact formats described
below. `kernel/src/**` is not touched by this branch.

Status: the guarantees below are verified locally. **CI is configured but
unverified** — `.github/workflows/ci.yml` has never executed on a runner.

## Commands

```sh
make test          # host suite (xtask), gated on >0 tests actually running
make test-live     # #[ignore]d stub-QEMU self-tests (isolation, stale logs,
                   # hung guest, slow-but-progressing guest)
make test-hygiene  # the three guest behaviours, end to end, with real QEMU
make test-qemu     # real QEMU suite, takes /tmp/aios-qemu-lock, derived budget
make test-stress   # 10 isolated boot/soak iterations
make test-soak1    # one-vCPU boot/teardown soak (--count, default 10)
make test-matrix   # smp1, smp2, smp4, smp8, in that order
make soak25        # 25 sequential suite runs with a teardown check each
make cleanup       # report leftover runs; `cargo xtask cleanup --kill` reaps
make preflight     # worktree/ref integrity preflight (read-only; exit 1 if a
                   # checked-out branch moved behind its checkout)
make preflight-prune   # as above, after `git worktree prune`
```

Proof-of-isolation scripts (each prints PASS/FAIL and exits accordingly):

```sh
scripts/timeout-cleanup-check.sh [SECS]   # forced timeout leaves zero QEMU
scripts/concurrency-check.sh [SECS]       # two suites serialize behind the lock
scripts/guest-behaviour-check.sh          # suite passes, hung guest fails,
                                          # slow-but-progressing guest passes
scripts/soak-runs.sh [RUNS]               # N sequential runs, teardown audited
```

## Developer acceptance workflow (CP1–CP5)

One reproducible sequence, gates front to back (new agents reproduce these
results on a fresh checkout):

```sh
make preflight               # worktree/ref integrity, read-only. Exit 1 iff a
                             # checked-out branch moved behind its checkout
                             # (Divergent) or a worktree is Unavailable;
                             # StaleEntry paths are informational. Run
                             # `make preflight-prune` first if pruning suspects.
cargo xtask acceptance       # the full C2 gate (OVMF_DIR set): build (never
                             # stale) -> host suite -> profile matrix (smp1,
                             # smp2, smp4, smp8, virtio, fatfs) -> persistence
                             # (writer -> verifier on fatfs_rw) -> bounded soak
                             # -> required coverage -> fold. One manifest per
                             # run: acceptance.txt (git state, per-stage
                             # pass/fail/skip/timeout, elapsed + host context,
                             # verdict). Fails rc=1 on any stage failure.
```

Every QEMU run goes through `RunEnv::prepare`, which refuses a boot disk whose
recorded `source_digest`/`git_commit` no longer match the current tree and
current HEAD (a ref moved between build and launch is refused, with rebuild
guidance). That same per-run `manifest.txt` identity is frozen for the process,
so a ref moving mid-run cannot relabel artifacts. To recover an interrupted
session safely: re-run `make preflight`, clear a genuinely stuck lock with
`cargo xtask cleanup --release-lock`, and re-run `cargo xtask acceptance` — the
manifest in the previous run's directory is the record of where it stopped,
and `cargo xtask cleanup` reaps any leftover runs.

Directly — note the absence of `--timeout`, which is the point of the current
gate: the budget is derived, not constant (see "Timeouts and progress" below).

```sh
PATH="$HOME/aios-tools/bin:$PATH" \
  cargo run --release --manifest-path xtask/Cargo.toml -- test
```

To pin a budget anyway (debugging, or a hard CI ceiling), `--timeout SECS` or
`AIOS_QEMU_TIMEOUT` still sets the total exactly.

## Environment

| Variable | Meaning |
| --- | --- |
| `QEMU` | path to `qemu-system-x86_64` (checked first) |
| `PATH` | `qemu-system-x86_64` is looked up here second |
| `QEMU_FALLBACK` | explicit fallback path |
| `AIOS_TOOLS` | tool root (default `~/aios-tools`); `$AIOS_TOOLS/bin/qemu-system-x86_64` and the newest `$AIOS_TOOLS/edk2*-bin/x64` firmware are discovered from it |
| `OVMF_DIR` | directory holding `code.fd` + `vars.fd` (wins over discovery) |
| `QEMU_BIOS_DIR` | QEMU data directory for `-L` |
| `AIOS_HARNESS_TMPDIR` | where per-run directories are created |
| `AIOS_CARGO` | cargo binary for `cargo xtask host-test` (default `cargo`) |
| `AIOS_QEMU_TIMEOUT` / `--timeout` | pin the **total** budget, in seconds (see below) |
| `AIOS_TEST_ALLOWANCE_SECS` | seconds of budget per test (default `4`) |
| `AIOS_BOOT_ALLOWANCE_SECS` | seconds of budget for boot, before the first test (default `40`) |
| `AIOS_EXPECTED_TESTS` | test count the budget is sized for (default `64`) |
| `AIOS_INACTIVITY_SECS` | pin the inactivity budget: silence this long means hung |
| `AIOS_QEMU_LOCK` / `AIOS_QEMU_LOCK_TIMEOUT` | lock path, and how long to wait for it |

No path in tracked source is host-specific. BIOS/firmware discovery is
version independent: the newest `edk2*-bin/x64` under `$AIOS_TOOLS` wins, so a
runner can use whatever release it downloaded.

## Timeouts and progress

A healthy 47-test run takes ~48s under TCG on a fast host. The harness used to
give every run a flat 30 seconds, so a *healthy* suite was killed at test 21
and reported exactly like a hung guest: `"QEMU timed out after 30s with the
suite unfinished"`. Two different failures, one verdict, and the only fix was
to hand the command a `--timeout 60` by hand — which is a number nobody can
justify and every host disagrees with.

The budget is now **derived** (`xtask/src/timeout.rs`), and there are two
clocks instead of one:

| | total (backstop) | inactivity (diagnosis) |
| --- | --- | --- |
| fires when | the run has consumed its whole budget | the serial log has been silent for the whole allowance |
| derived from | boot allowance + per-test allowance × test count, × a per-vCPU factor | boot allowance + per-test allowance × 12, × the same factor |
| floor / ceiling | 300s / 1800s | 90s / 600s |
| extended by | every test observed (each buys its own allowance) | every byte on the serial log, and by the slowest test already finished |
| what it catches | a guest that ran out of road | a guest that stopped talking |

Defaults: `AIOS_BOOT_ALLOWANCE_SECS=40`, `AIOS_TEST_ALLOWANCE_SECS=4`,
`AIOS_EXPECTED_TESTS=64`. A vCPU costs `1 + 0.25 × (cpus − 1)` (TCG emulation
gets more expensive with every vCPU), so `-smp 8` budgets ~2.75× a
uniprocessor run. On this host that yields **300s total / 90s inactivity** for
the 47-test suite, which finished in 48s — roughly 6× headroom on the total
and 5× on the inactivity clock, so a host several times slower reaches the
same verdict.

Three properties matter more than the numbers:

* **Progress, not markers.** Any new byte on the serial log resets the
  inactivity clock, not just a `[TEST:...]` line. A kernel that prints a
  progress banner every second is alive and is not killed, however slowly it
  is getting there.
* **The allowance follows the evidence.** Once the suite has shown it can stay
  quiet for 18s (the measured slowest test here), silence of 4× that is not
  treated as a hang. A hung guest has finished no tests, so it gets the base
  90s and is reported while the evidence is still fresh.
* **A slower host is not a regression.** The inactivity allowance is derived
  from what this suite actually did on this host, so a 5× slower machine gets
  a proportionally larger one instead of a timeout.

`--timeout SECS` (or `AIOS_QEMU_TIMEOUT`) still pins the total exactly — an
operator who asks for 15 seconds gets 15 seconds — but the inactivity clock is
still applied and is clamped to the pin.

Every timeout is diagnosed rather than merely reported. The fatal error, the
console and the artifact sidecar all carry the test that was in flight, the
last marker seen, how long the log had been silent, and the elapsed time:

```
FATAL: QEMU timed out: no serial progress for 20.1s (inactivity budget 20s,
elapsed 20.2s of 20s total, 0 test(s) completed, 47 bytes of serial output, no
markers seen)

FATAL: QEMU timed out: total budget of 20s exhausted (last progress 10.6s ago,
elapsed 20.1s of 20s total, 14 test(s) completed, 28816 bytes of serial output,
last marker: "[TEST:BEGIN] syscall_interrupt_nesting", test in flight:
syscall_interrupt_nesting)
```

The first is a guest that stopped talking; the second is a guest that was
still talking when its budget ran out. They are different failures and now
read differently — and the second one is what a pinned `--timeout` buys you,
since a pin is a ceiling the operator chose rather than a starting point the
suite may extend.

### Per-test durations

Every test is timed from `[TEST:BEGIN]` to the `[TEST:PASS]`/`[TEST:FAIL]`
that closes it, against the harness monotonic clock
(`xtask/src/progress.rs`). The report prints each duration next to its result,
then the slowest tests and the longest silence:

```
Test durations: 46 timed, 119.848s total, 2.605s mean, 17.652s slowest
Longest silence: 18.114s
Slowest tests:
  timer_irq                           17.652s
  syscall_interrupt_nesting           17.095s
```

The sum can exceed the run's elapsed time because the kernel **batches**
markers: it emits `[TEST:BEGIN]` for a group of tests, runs them, and then
emits the `[TEST:PASS]` lines together, so the measured windows overlap. Each
individual duration is still the wall clock that test took; the aggregate is
not additive. This is a property of the suite, not of the harness — and it is
worth knowing, because the longest *silence* (18.1s here) is the number the
inactivity budget has to beat, which is why it is printed next to it.

## The `/tmp/aios-qemu-lock` protocol

**Every** QEMU invocation must hold this lock. It is a directory used as an
atomic mutex, and **the harness owns it**: `qemu`, `test`, `stress-boot`,
`soak1` and `smp-matrix` each acquire it before they build, prepare a run
directory or spawn a guest, and release it when the command returns.

Do **not** take it in a wrapper. A shell that does

```sh
while ! mkdir /tmp/aios-qemu-lock 2>/dev/null; do sleep 5; done   # WRONG
```

before calling `cargo xtask test` makes the harness wait for a lock that
nobody will ever release, and the run dies with

```
QEMU launch failed: QEMU lock: could not acquire QEMU lock
/tmp/aios-qemu-lock within 1800s
```

That is exactly what `make test-qemu` used to do; the wrapper lock has been
removed from the `Makefile` and from the CI `qemu` job. To clear a genuinely
stuck lock, use `cargo xtask cleanup --release-lock`.

Command scope, not just guest scope: the lock covers the build and the
run-directory preparation too, not only the QEMU spawn. Two suites launched
together serialize at the guest level either way, but the one that boots while
the other is copying its 48 MiB disk image stalls in `BdsDxe` with the same
signature as two concurrent guests — heavy host I/O during preparation is
enough to cause it. `lock::QemuLock` is re-entrant for the owning thread, so
the nested acquire inside `launch_qemu` does not self-deadlock.

This is a mitigation for a real limitation, not a style choice. See below.

## Concurrency limitation (real, reproducible, unexplained)

Two suites launched together each get their own run directory and each cleans
up correctly — isolation is fine — but **both stall in the firmware and never
boot**. The stall is not slowness: OVMF's `BdsDxe` cannot read the IDE disk at
all and falls through to the boot manager, where it parks forever because the
harness runs `-display none -monitor none` with no stdin, so no key can ever
arrive.

Exact signature, from two concurrent runs (PIDs 76998 / 76999, same second,
preserved as `artifacts/baselines/aios-failed-7699{8,9}-1788281327*.log`):

```
BdsDxe: failed to load Boot0002 "UEFI QEMU HARDDISK QM00001 " from PciRoot(0x0)/Pci(0x1,0x1)/Ata(Primary,Master,0x0): Not Found
BdsDxe: failed to load Boot0003 "UEFI Misc Device" from PciRoot(0x4,0x0): Not Found
BdsDxe: No bootable option or device was found.
BdsDxe: Press any key to enter the Boot Manager Menu.
```

A healthy boot instead emits `BdsDxe: loading Boot0002 "UEFI QEMU HARDDISK"`.

Because this costs a full timeout with no diagnosis, `protocol::firmware_stall_line`
recognises the signature: the runner then prints a hint naming
`/tmp/aios-qemu-lock`, reports `Firmware: STALLED`, and records
`firmware_stalled=1` in the artifact sidecar. A stalled run can never validate.

Not re-run while other agents are testing: reproducing it means deliberately
starting two suites at once, which the lock protocol forbids. The evidence
above is from the run that established the limitation.

## SMP profiles: present, but not yet bootable

`tests/machines/smp{1,2,4,8}.toml` exist and `make test-matrix` runs them in
order, but only **smp1** is green. Measured on this branch (commit `5158c2e`,
kernel untouched):

| Profile | CPUs | Machine | Result |
| --- | --- | --- | --- |
| `smp1` | 1 | `pc` | 30/30 PASS |
| `smp2` | 2 | `q35` | guest dies at `[SMP] step 8: launch APs (total=2)` |
| `smp4` | 4 | `q35` | guest dies at `[SMP] step 8: launch APs (total=4)` |
| `smp8` | 8 | `q35` | not run (same signature as smp2/smp4, and slower) |

Two separate kernel-level findings, distinguished with a control profile
(`q35`, virtio on, **1** CPU, since the shipped profiles change the CPU count
and the machine type together):

1. **AP bring-up.** With `-smp 2` or `-smp 4` the kernel never gets past
   `[SMP] step 8: launch APs`; QEMU then exits 0 on its own (it runs
   `-no-reboot`, so that is a guest reset/triple fault, not a clean shutdown)
   and the run validates as `TIMEOUT`. The harness correctly refuses to
   certify it. `smp1` passes only because there are no APs to start, so SMP
   bring-up is currently unexercised by any green run.
2. **`q35` + virtio.** The 1-CPU control reached the suite but scored
   20 passed / 10 failed, starting with
   `[TEST:FAIL] ring3_entry reason="exit code -1"` and a page fault at the
   user entry point (`CR2=0x400550 RIP=0x400550`, vector 14). The same ELF
   loads at `entry=0x201760` under `pc`, so `q35`'s different memory map
   exposes something in the loader/address-space setup.

Both are in `kernel/**`, which this branch does not touch. They are reported,
not fixed. Until they are resolved, `make test-matrix` is expected to fail at
`smp2`; that is a real signal, not a harness bug.

## What makes a run pass

`TestReport::validate()` (xtask/src/runner.rs) requires all of:

1. no fatal condition (panic, `DOUBLE FAULT`, `TRIPLE FAULT`,
   `GENERAL PROTECTION FAULT`, `unexpected reboot`, duplicate test name,
   duplicate or malformed suite-complete marker, unusable serial log),
2. a boot marker,
3. at least one test result,
4. no `FAIL` result and no unfinished (`TIMEOUT`) result,
5. a `[TEST:SUITE_COMPLETE]` marker,
6. a serial log that is **not truncated** mid-line, and
7. the kernel's reported totals equal the observed totals.

And before any of that, the log itself must pass `run::verify_artifact`: it
must exist, live inside *this* run's directory, be non-empty, and have been
written after the run started. A missing, foreign, empty, truncated or stale
log is a hard failure, never a pass.

Truncation is **not** excused by the suite having completed. A log whose final
line has no newline was cut short while the guest was writing it, and a
`[TEST:SUITE_COMPLETE]` in that partial tail is the case that matters most:
the guest was killed *while reporting success*, so the report is not
necessarily the whole report. `runner::apply_truncation` was previously
skipped when the suite had completed, which let exactly that log certify a
run even though `validate()` has always rejected a truncated report — the two
disagreed, and the disagreement was a silent pass. It is now unconditional:
`tests/qemu-stub-truncated-complete.sh` is the live proof. A healthy kernel log
ends `failed=0\r\r\n`, so a real run never trips it.

## Test marker interface (for other agents)

Emit exactly these lines on the serial port; anything else is ignored.

```
[TEST:BEGIN] <name>
[TEST:PASS] <name> [details…]
[TEST:FAIL] <name> reason="<reason>"
[TEST:SUITE_COMPLETE] passed=<n> failed=<m>
```

Rules:

* The tag must be followed by **one space**; `[TEST:PASS]boot` is not a marker.
* `<name>` must be **unique within a run** — a duplicate `[TEST:BEGIN]` name is
  a fatal error, because it makes the accounting ambiguous.
* Every `[TEST:BEGIN]` must be closed by a `[TEST:PASS]` or `[TEST:FAIL]`.
  An unclosed test is reported as `TIMEOUT` and fails the run.
* `[TEST:SUITE_COMPLETE]` must appear **exactly once**, and its `passed=`/`failed=`
  values must be integers and must match what the markers say. A malformed
  value is a failure, *not* a zero. (An older branch degraded unparseable
  totals to 0, which let a malformed summary pass; that was deliberately not
  ported.)
* `reason=` may be quoted or unquoted; a missing reason becomes
  `kernel reported failure`.
* Leading/trailing whitespace and a trailing `\r` (CRLF) are stripped from
  names.
* Do **not** print `[TEST:...]`-shaped text for any other purpose.
* Names are matched by substring when a filter is passed (`cargo xtask test smp`);
  a filter that matches nothing is an error rather than a narrower green run.

## Artifacts and provenance

Every run gets a unique, exclusively created directory
(`$AIOS_HARNESS_TMPDIR/aios-run-<hex>-<pid>-<seq>`, default
`$TMPDIR/aios-harness/...`) holding `disk.img`, `ovmf-vars.fd`, `scratch.img`,
`serial.log`, `qemu.pid`, `qemu-argv.txt` and `manifest.txt`. It is removed on
drop unless `--keep-artifacts` was passed.

`manifest.txt` (and, for preserved runs, the `.log.meta` sidecar) records:

```
run_id=aios-run-…
created_unix=…
pid=…
git_branch=feature/harness-ci
git_commit=<40 hex>
git_short_commit=<7 hex>
git_dirty=0|1
```

Failed runs always preserve `artifacts/baselines/aios-failed-<pid>-<ns>.log`
plus `….log.meta` and the whole run directory; passing runs preserve the same
pair under `aios-passed-…` when `--keep-artifacts` is given. Both patterns are
git-ignored; CI uploads them.

The sidecar records the run id, QEMU exit, the derived budget
(`timeout_secs` / `inactivity_secs` / `timeout_pinned`), cpus/memory/machine,
git state, the validation verdict and reason, the pass/fail/timeout counts,
the per-test `durations=`, the slowest tests, `max_silence_secs`, and — when
the run was killed — the timeout diagnosis (`timeout_reason`,
`elapsed_at_kill_secs`, `since_progress_secs`, `last_marker`, `running_test`,
`tests_completed`, `serial_bytes`).

The sidecar also names the mutable state that produced the run, and
`artifacts/baselines/aios-failed-<pid>-<ns>.run/` holds a copy of everything
in the run directory except `disk.img` (48 MiB per failure is not worth it —
its preserved path is recorded instead): the OVMF variable store the guest
mutated, the scratch disk, `qemu-argv.txt`, `qemu.pid`, `manifest.txt` and
`validation.txt`. A failure therefore survives `$TMPDIR` being reclaimed,
which is the only place the run directory itself lives.

## Host test layout

* **Default suite** (`make test`): 695 tests over six packages -- 588 of them
  in `xtask`, plus the 9 `#[ignore]`d live cases that stay out of the count --
  with no QEMU and
  no disk image required, so CI and a local run execute exactly the same set.
  Retained log of that run:
  `artifacts/qoder-combined-20260920/m6-host-gate/positive.out`.
  `make test` runs `cargo run --release --manifest-path xtask/Cargo.toml --
  host-test`, which invokes one `cargo test` per std harness in the workspace,
  parses each one's `test result:` lines and **fails if that package passed
  fewer than `--min` (default 1) tests** — an empty suite, or a filter that
  matches nothing, is a red run, not a green one, and a healthy package cannot
  cover for either. `--min` is a flag: this file's environment table named an
  `AIOS_MIN_HOST_TESTS` that no version of the code ever read, and that row is
  corrected above rather than kept quietly. The accounting is written to
  `target/host-test-summary.txt`: the totals line the file has always led with,
  then one verdict per suite.
  The budget model (`timeout.rs`), the log tail and progress tracker
  (`progress.rs`) are covered here: the floor/ceiling clamps, the CPU-count and
  test-count scaling, the extension rule, the inactivity rule and its adaptive
  allowance, per-test timing, and the timeout diagnosis are all asserted
  against synthetic input, so none of them has to be validated by waiting for
  a real timeout on real hardware.
* **Live suite** (`make test-live`): 8 `#[ignore]`d tests that drive stub QEMU
  binaries in `tests/` through the real launch/monitor/terminate/reap path.
  They need `target/disk.img` and OVMF and they mutate `$QEMU`, so they run
  serially with `--test-threads=1`. Along with run isolation and the
  stale/incomplete/truncated/foreign-log rejections, they cover the two
  behaviours the budget model is judged on — `qemu-stub-hung.sh` (prints a banner, then never
  speaks again) must fail on the inactivity clock, and `qemu-stub-slow.sh`
  (a marker every `$AIOS_STUB_DELAY` seconds, finishing after ~48s) must pass
  the derived budget that the old flat 30s constant failed.

## CI

`.github/workflows/ci.yml`: `fmt` → `host-tests` + `clippy` → `build` → `qemu`
(single vCPU, serial logs uploaded with `if: always()`).

Only the cargo registry/git/bin is cached. `target/` is deliberately not
cached: it holds `target/disk.img`, which is a mutable VM artifact, and a
stale cached disk image is exactly the class of silent staleness the harness
exists to reject.

**CI is configured, not verified.**
