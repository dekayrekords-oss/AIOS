// Unwired until the Gate 5B kernel integration (see
// docs/gate5b-shootdown-model.md); every item here is exercised by the
// xtask host suite either way.
#![allow(dead_code)]
//! Host-testable TLB-shootdown state machine (Gate 5B).
//!
//! This module is the *pure* core of the cross-CPU TLB-shootdown protocol:
//! which CPUs must be IPI'd, which acknowledgements gate the return of an
//! unmap or permission revocation, when an address space may be destroyed,
//! and what a bounded timeout must report. It is written with **no
//! `crate::` dependencies, no allocator and no `arch` types** — only
//! `core` — for the same reason `sched_model` is: so
//! `xtask/src/shootdown_tests.rs` can pull it in with
//! `#[path = "../../kernel/src/mm/shootdown.rs"] mod shootdown;` and test the
//! *same* state machine the kernel will run, rather than a paraphrase of it.
//!
//! # What belongs here and what does not
//!
//! Here: everything that is a *decision* — is this CPU a shootdown target,
//! may this unmap return yet, may this frame be reused, may this address
//! space be destroyed, which CPUs and generation are missing at timeout.
//!
//! Not here: anything that touches a register, an APIC, a page table or a
//! CR3. The IPI send, the remote flush and the CR3 switch live in `arch` and
//! `smp` on the kernel side; `docs/gate5b-shootdown-model.md` sketches the
//! wiring. Deliberately out of scope: PCID/ASID-tagged TLB entries (see the
//! integration sketch's "PCID caveat").
//!
//! # The model
//!
//! Every address space carries:
//!
//! - an **active-CPU mask** — the set of CPUs that may currently hold
//!   translations for it (they entered via a CR3 load and have not left);
//! - a monotonically increasing **generation** — bumped by every shootdown
//!   on the space, so acknowledgements are unambiguous.
//!
//! A shootdown targets exactly the active, online CPUs of the space. A CPU
//! that enters *during* a shootdown cannot hold stale entries for it (its
//! CR3 load flushed the non-global TLB), so it flushes the pending range
//! itself and is never added to the wait set. A CPU that *leaves* mid-
//! shootdown also flushes everything (CR3 switch), so it is dropped from the
//! wait set rather than waited on.
//!
//! # Invariants the tests prove
//!
//! 1. An unmap or permission revocation returns only once every target has
//!    acknowledged (`try_complete` never reports `Complete` with a non-empty
//!    wait set).
//! 2. IPIs go only to CPUs that may hold relevant translations: active,
//!    online, and — for per-space operations — members of that space.
//! 3. No IPI at all when the active mask is empty (single-CPU fast path).
//! 4. A frame freed by an unmap is reusable only after that generation is
//!    fully acknowledged.
//! 5. An address space is destroyable only after `retire`, an empty active
//!    mask and no pending shootdown (delayed CR3/page-table destruction).
//! 6. Generations are strictly monotonic; acknowledgements for stale
//!    generations are rejected and cannot complete a newer operation.
//! 7. A timeout diagnostic names the missing CPUs, the generation, the
//!    operation and the elapsed time — and *does not* let the caller
//!    proceed.

/// Maximum CPUs the model tracks. One `u64` mask, one bit per CPU.
pub const MAX_CPUS: usize = 64;

/// Maximum concurrently registered address spaces (fixed slots, no
/// allocation). The kernel maps `SpaceId` onto its process slots.
pub const MAX_SPACES: usize = 64;

/// A CPU index.
pub type Cpu = u8;
/// One bit per CPU.
pub type CpuMask = u64;
/// Address-space slot index.
pub type SpaceId = u16;
/// Per-space generation counter.
pub type Gen = u64;

/// Page size the model reasons in (matches `vmm::PAGE_SIZE`).
pub const PAGE_SIZE: u64 = 4096;

// ── Ranges ─────────────────────────────────────────────────────────────────

/// A page-aligned virtual range a shootdown covers.
///
/// Ranges make shootdowns *targeted*: a CPU whose translations fall outside
/// the range could in principle be skipped. The model currently targets the
/// whole active mask for correctness first; the range is carried so the
/// remote flush is bounded and so a future refinement (per-CPU range
/// tracking) can shrink target sets without changing the protocol.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VaRange {
    /// First virtual address (must be page-aligned).
    pub start: u64,
    /// Number of 4 KiB pages.
    pub pages: u64,
}

impl VaRange {
    /// The whole address space (full flush on CR3 reuse / destroy paths).
    pub const EVERYTHING: VaRange = VaRange {
        start: 0,
        pages: u64::MAX,
    };

    /// A range of `pages` pages at `start`. Rejects unaligned or empty
    /// ranges — a shootdown of zero pages is a protocol bug, not a no-op.
    pub fn new(start: u64, pages: u64) -> Option<Self> {
        if pages == 0 || start % PAGE_SIZE != 0 {
            return None;
        }
        // Reject overflow: a wrapping end would describe a *smaller*
        // range than the caller changed, and INVLPG/reuse would miss pages.
        // `EVERYTHING` is the one saturating range and is the named const,
        // not constructed here.
        let bytes = pages.checked_mul(PAGE_SIZE)?;
        let _end = start.checked_add(bytes)?;
        Some(VaRange { start, pages })
    }

    /// Round `[addr, addr+len)` outward to whole pages. Never shrinks.
    ///
    /// Used by production unmap so an unaligned or odd-length change cannot
    /// shoot down fewer pages than were edited.
    pub fn covering(addr: u64, len: u64) -> Option<Self> {
        if len == 0 {
            return None;
        }
        let start = addr & !(PAGE_SIZE - 1);
        let end = addr.checked_add(len)?;
        let end_round = if end & (PAGE_SIZE - 1) == 0 {
            end
        } else {
            end.checked_add(PAGE_SIZE - (end & (PAGE_SIZE - 1)))?
        };
        if end_round <= start {
            return None;
        }
        let pages = (end_round - start) / PAGE_SIZE;
        VaRange::new(start, pages)
    }

    /// One page of `pages` pages starting at `start`.
    pub fn page(start: u64) -> Option<Self> {
        VaRange::new(start, 1)
    }

    /// First address NOT covered (saturating; `EVERYTHING` ends at `u64::MAX`).
    pub fn end(self) -> u64 {
        self.start
            .saturating_add(self.pages.saturating_mul(PAGE_SIZE))
    }

    /// True if the two ranges share at least one page.
    pub fn intersects(self, other: VaRange) -> bool {
        self.start < other.end() && other.start < self.end()
    }

    /// True if `vaddr` lies inside the range.
    pub fn covers(self, vaddr: u64) -> bool {
        vaddr >= self.start && vaddr < self.end()
    }
}

// ── Operations ─────────────────────────────────────────────────────────────

/// The mapping change a shootdown publishes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    /// Mapping removed: remote CPUs must drop the translation before the
    /// caller may reuse the frame.
    Unmap,
    /// Write permission revoked (RW demoted to RO): remote CPUs must drop
    /// the stale writable translation before the revocation is visible.
    RevokeWrite,
    /// Whole address space invalidated (destroy path).
    FullFlush,
}

impl Op {
    /// Short name for diagnostics.
    pub fn name(self) -> &'static str {
        match self {
            Op::Unmap => "Unmap",
            Op::RevokeWrite => "RevokeWrite",
            Op::FullFlush => "FullFlush",
        }
    }
}

// ── CPU lists ──────────────────────────────────────────────────────────────

/// A fixed-capacity list of CPUs (no allocation).
#[derive(Clone, Copy, Debug)]
pub struct CpuList {
    bits: [Cpu; MAX_CPUS],
    len: usize,
}

impl CpuList {
    pub const fn empty() -> Self {
        CpuList {
            bits: [0; MAX_CPUS],
            len: 0,
        }
    }

    /// The CPUs named by `mask`, lowest index first.
    ///
    /// The kernel needs this to turn a mask back into a list outside the
    /// model — a diagnostic that says "CPUs 2 and 5 are still resident" has to
    /// be printed from an active-mask read, not from a ticket it never saw.
    pub fn from_mask(mask: CpuMask) -> Self {
        let mut list = CpuList::empty();
        for cpu in 0..MAX_CPUS {
            if mask & bit(cpu as Cpu) != 0 {
                list.push(cpu as Cpu);
            }
        }
        list
    }

    fn push(&mut self, cpu: Cpu) {
        if self.len < MAX_CPUS {
            self.bits[self.len] = cpu;
            self.len += 1;
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn contains(&self, cpu: Cpu) -> bool {
        self.bits[..self.len].contains(&cpu)
    }

    pub fn get(&self, i: usize) -> Option<Cpu> {
        self.bits.get(i).copied()
    }

    pub fn as_slice(&self) -> &[Cpu] {
        &self.bits[..self.len]
    }

    pub fn iter(&self) -> core::slice::Iter<'_, Cpu> {
        self.as_slice().iter()
    }
}

impl PartialEq for CpuList {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Eq for CpuList {}

impl fmt::Display for CpuList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_empty() {
            return write!(f, "none");
        }
        for (i, cpu) in self.iter().enumerate() {
            if i > 0 {
                write!(f, ", ")?;
            }
            write!(f, "{}", cpu)?;
        }
        Ok(())
    }
}

/// Expand a mask into a list (ascending CPU order, since bit scan is
/// low-to-high).
fn mask_to_list(mask: CpuMask) -> CpuList {
    let mut list = CpuList::empty();
    let mut m = mask;
    while m != 0 {
        let bit = m.trailing_zeros() as Cpu;
        list.push(bit);
        m &= m - 1;
    }
    list
}

#[inline]
fn bit(cpu: Cpu) -> CpuMask {
    1u64 << cpu
}

// ── Results and diagnostics ────────────────────────────────────────────────

/// What an `enter` requires from the entering CPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnterReceipt {
    /// No shootdown in flight: load CR3 and run.
    Fresh,
    /// A shootdown is in flight on this space. The entering CPU has no stale
    /// entries (its CR3 load flushed), but it must *also* flush `range`
    /// locally after the CR3 load and record `gen` as its generation, so a
    /// subsequent `leave`/`ack` accounting stays coherent. It is NOT added
    /// to the wait set: nobody waits on a CPU that provably holds nothing.
    FlushPending { gen: Gen, op: Op, range: VaRange },
}

/// What a `leave` did to any in-flight shootdown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaveOutcome {
    /// The CPU was not resident; nothing changed.
    NotResident,
    /// The CPU left; any shootdown still waits on others.
    WasResident,
    /// The CPU was the last unacknowledged target, so its departure (its CR3
    /// switch flushed everything it held) completed the operation.
    CompletedOp { gen: Gen },
}

/// Result of an `ack`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AckResult {
    /// Recorded; may have completed the operation.
    Recorded,
    /// Acknowledgement for a generation no longer (or never) in flight —
    /// ignored. A CPU re-acking an old generation after a restart must not
    /// complete an unrelated newer operation.
    Stale,
    /// Right generation but the CPU was not a waited-on target (double ack,
    /// or a CPU that entered after the op began). Ignored.
    Unexpected,
}

/// Outcome of `try_complete` — the gate an unmap/revocation waits on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Completion {
    /// Every target acknowledged; the caller may return to userspace, reuse
    /// frames, or hand pages out.
    Complete(Gen),
    /// Still waiting; `missing` names who. Retry after `advance_tick`.
    Pending {
        gen: Gen,
        missing: CpuList,
        elapsed: u64,
    },
    /// Bounded timeout expired. The diagnostic names the missing CPUs and
    /// the generation. The caller MUST NOT treat this as completion.
    TimedOut(TimeoutDiag),
}

/// Bounded-timeout diagnostic for a stuck shootdown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimeoutDiag {
    pub space: SpaceId,
    pub gen: Gen,
    pub op: Op,
    pub range: VaRange,
    /// CPUs that have not acknowledged.
    pub missing: CpuList,
    pub elapsed_ticks: u64,
    pub timeout_ticks: u64,
}

impl fmt::Display for TimeoutDiag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "TLB shootdown timed out: space {} generation {} op {} range [0x{:x}..0x{:x}): \
             no ack from CPU(s) [{}] after {} ticks (timeout {})",
            self.space,
            self.gen,
            self.op.name(),
            self.range.start,
            self.range.end(),
            self.missing,
            self.elapsed_ticks,
            self.timeout_ticks
        )
    }
}

/// Errors from the state machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShootdownError {
    /// Slot not registered (or out of range).
    NoSuchSpace(SpaceId),
    /// Slot already registered.
    DoubleRegister(SpaceId),
    /// CPU index >= `MAX_CPUS`.
    CpuOutOfRange(Cpu),
    /// CPU not marked online.
    CpuNotOnline(Cpu),
    /// Space retired; no new residency allowed (destroy path in progress).
    SpaceRetired(SpaceId),
    /// A shootdown is already in flight on this space; operations are
    /// serialized per space (the kernel holds the space's mm lock across
    /// begin..complete).
    OpInFlight { space: SpaceId, gen: Gen },
    /// A global (kernel-mapping) flush is already in flight.
    GlobalFlushInFlight { gen: Gen },
    /// The global generation counter is exhausted. Fail closed rather than
    /// wrapping and aliasing an outstanding ticket with a stale generation.
    GlobalGenerationExhausted,
    /// Destroy refused: CPUs still resident.
    SpaceNotEmpty { space: SpaceId, active: CpuList },
    /// Destroy refused: a shootdown on this space has not completed.
    DestroyWithPending { space: SpaceId, gen: Gen },
    /// Cannot take a CPU offline while it owes an acknowledgement.
    CpuOwesAck { cpu: Cpu, gen: Gen },
}

/// Target list for one operation: who to IPI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ticket {
    pub gen: Gen,
    /// CPUs to IPI (already filtered to active ∧ online ∧ resident).
    pub targets: CpuList,
    /// True when no CPU needed an IPI (empty active mask): the operation is
    /// already complete and the caller must not wait.
    pub immediate: bool,
}

// ── Per-space state ────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug)]
struct PendingOp {
    gen: Gen,
    op: Op,
    range: VaRange,
    /// CPUs still owing an ack. Always a subset of `active ∧ online` at
    /// begin time, shrinking as acks and leaves arrive.
    waiting: CpuMask,
    started: u64,
}

#[derive(Clone, Copy, Debug)]
struct SpaceState {
    registered: bool,
    /// Destroy requested; no new enters accepted.
    retired: bool,
    gen: Gen,
    active: CpuMask,
    pending: Option<PendingOp>,
    /// Highest generation fully acknowledged (or begun with no targets).
    completed_gen: Gen,
}

impl SpaceState {
    const EMPTY: SpaceState = SpaceState {
        registered: false,
        retired: false,
        gen: 0,
        active: 0,
        pending: None,
        completed_gen: 0,
    };
}

#[derive(Clone, Copy, Debug)]
struct GlobalOp {
    gen: Gen,
    waiting: CpuMask,
    started: u64,
}

// ── The machine ────────────────────────────────────────────────────────────

/// The shootdown state machine: one instance for the whole machine.
///
/// In the kernel this lives behind the mm lock (or becomes lock-free with
/// atomics per CPU; the state machine is identical either way — see the
/// integration sketch). On the host it is a plain struct driven by tests.
#[derive(Clone, Copy, Debug)]
pub struct Shootdown {
    online: CpuMask,
    tick: u64,
    timeout: u64,
    global: Option<GlobalOp>,
    global_gen: Gen,
    spaces: [SpaceState; MAX_SPACES],
}

impl Shootdown {
    /// A machine with no online CPUs and no spaces. `timeout_ticks` bounds
    /// how long `try_complete` waits before reporting a diagnostic.
    pub const fn new(timeout_ticks: u64) -> Self {
        Shootdown {
            online: 0,
            tick: 0,
            timeout: timeout_ticks,
            global: None,
            global_gen: 0,
            spaces: [SpaceState::EMPTY; MAX_SPACES],
        }
    }

    // -- topology --

    /// Mark a CPU online (SMP bring-up).
    pub fn set_online(&mut self, cpu: Cpu) -> Result<(), ShootdownError> {
        self.check_cpu(cpu)?;
        self.online |= bit(cpu);
        Ok(())
    }

    /// Mark a CPU offline. Refused if it owes an acknowledgement: an
    /// offline CPU can never ack, so the op would hang until timeout.
    pub fn set_offline(&mut self, cpu: Cpu) -> Result<(), ShootdownError> {
        self.check_cpu(cpu)?;
        if let Some(g) = &self.global {
            if g.waiting & bit(cpu) != 0 {
                return Err(ShootdownError::CpuOwesAck { cpu, gen: g.gen });
            }
        }
        for s in &self.spaces {
            if let Some(p) = &s.pending {
                if p.waiting & bit(cpu) != 0 {
                    return Err(ShootdownError::CpuOwesAck { cpu, gen: p.gen });
                }
            }
        }
        self.online &= !bit(cpu);
        Ok(())
    }

    pub fn online(&self) -> CpuMask {
        self.online
    }

    /// Advance the logical clock (kernel: timer tick on the initiating CPU;
    /// host tests: explicit).
    pub fn advance_tick(&mut self) {
        self.tick = self.tick.saturating_add(1);
    }

    /// Jump the logical clock (tests and coarse timer granularity).
    pub fn advance_ticks(&mut self, n: u64) {
        self.tick = self.tick.saturating_add(n);
    }

    pub fn tick(&self) -> u64 {
        self.tick
    }

    // -- address-space lifecycle --

    /// Register an address-space slot (process creation).
    pub fn register_space(&mut self, id: SpaceId) -> Result<(), ShootdownError> {
        if id as usize >= MAX_SPACES {
            return Err(ShootdownError::NoSuchSpace(id));
        }
        if self.spaces[id as usize].registered {
            return Err(ShootdownError::DoubleRegister(id));
        }
        self.spaces[id as usize] = SpaceState {
            registered: true,
            ..SpaceState::EMPTY
        };
        Ok(())
    }

    /// Record a CPU entering the address space (CR3 load onto that CPU).
    ///
    /// Returns [`EnterReceipt::FlushPending`] when a shootdown is in flight:
    /// the CPU must flush the pending range after its CR3 load. The CPU is
    /// NOT added to the wait set — it holds nothing stale (the CR3 load
    /// flushed it) and the op must not wait on it.
    pub fn enter(&mut self, id: SpaceId, cpu: Cpu) -> Result<EnterReceipt, ShootdownError> {
        self.check_space(id)?;
        self.check_cpu(cpu)?;
        let s = &mut self.spaces[id as usize];
        if s.retired {
            return Err(ShootdownError::SpaceRetired(id));
        }
        s.active |= bit(cpu);
        if let Some(p) = &s.pending {
            return Ok(EnterReceipt::FlushPending {
                gen: p.gen,
                op: p.op,
                range: p.range,
            });
        }
        Ok(EnterReceipt::Fresh)
    }

    /// Record a CPU leaving the address space (CR3 switch away).
    ///
    /// The CR3 switch flushed everything the CPU held for this space, so if
    /// it was a shootdown target its obligation is discharged by leaving.
    /// Dropping it from the wait set is what lets "migrate then destroy"
    /// complete without waiting for a CPU that is gone.
    pub fn leave(&mut self, id: SpaceId, cpu: Cpu) -> Result<LeaveOutcome, ShootdownError> {
        self.check_space(id)?;
        self.check_cpu(cpu)?;
        let s = &mut self.spaces[id as usize];
        if s.active & bit(cpu) == 0 {
            return Ok(LeaveOutcome::NotResident);
        }
        s.active &= !bit(cpu);
        if let Some(p) = s.pending.as_mut() {
            p.waiting &= !bit(cpu);
            if p.waiting == 0 {
                let gen = p.gen;
                s.completed_gen = s.completed_gen.max(gen);
                s.pending = None;
                return Ok(LeaveOutcome::CompletedOp { gen });
            }
        }
        Ok(LeaveOutcome::WasResident)
    }

    /// Begin a shootdown for a mapping change on one space.
    ///
    /// `initiator` is the CPU making the change; it flushes itself
    /// synchronously (local INVLPG), so it is neither IPI'd nor waited on.
    /// Targets = active ∧ online CPUs of the space, minus the initiator.
    /// With an empty target set the operation completes immediately: no
    /// IPI, no waiting, and the generation is recorded as complete so frame
    /// reuse is allowed at once (the single-CPU fast path).
    pub fn begin(
        &mut self,
        id: SpaceId,
        op: Op,
        range: VaRange,
        initiator: Cpu,
    ) -> Result<Ticket, ShootdownError> {
        self.check_space(id)?;
        self.check_cpu(initiator)?;
        let s = &mut self.spaces[id as usize];
        if let Some(p) = &s.pending {
            return Err(ShootdownError::OpInFlight {
                space: id,
                gen: p.gen,
            });
        }
        s.gen = s.gen.wrapping_add(1);
        let gen = s.gen;
        let targets = s.active & self.online & !bit(initiator);
        if targets == 0 {
            s.completed_gen = s.completed_gen.max(gen);
            return Ok(Ticket {
                gen,
                targets: CpuList::empty(),
                immediate: true,
            });
        }
        s.pending = Some(PendingOp {
            gen,
            op,
            range,
            waiting: targets,
            started: self.tick,
        });
        Ok(Ticket {
            gen,
            targets: mask_to_list(targets),
            immediate: false,
        })
    }

    /// Record a target's acknowledgement (remote CPU after its INVLPG loop).
    pub fn ack(&mut self, id: SpaceId, cpu: Cpu, gen: Gen) -> Result<AckResult, ShootdownError> {
        self.check_space(id)?;
        self.check_cpu(cpu)?;
        let s = &mut self.spaces[id as usize];
        let Some(p) = s.pending.as_mut() else {
            // Nothing in flight: only ever a late or duplicate ack for an
            // already-completed generation.
            return Ok(if gen <= s.completed_gen {
                AckResult::Stale
            } else {
                AckResult::Unexpected
            });
        };
        if p.gen != gen {
            return Ok(AckResult::Stale);
        }
        if p.waiting & bit(cpu) == 0 {
            return Ok(AckResult::Unexpected);
        }
        p.waiting &= !bit(cpu);
        if p.waiting == 0 {
            s.completed_gen = s.completed_gen.max(p.gen);
            s.pending = None;
        }
        Ok(AckResult::Recorded)
    }

    /// The gate every unmap / permission revocation returns through.
    ///
    /// Returns [`Completion::Complete`] only when every target has
    /// acknowledged (or was never targeted). [`Completion::TimedOut`] is a
    /// diagnostic: the mapping change is NOT yet globally visible-safe, the
    /// caller must not reuse frames or return, and the diagnostic names the
    /// missing CPUs and generation.
    pub fn try_complete(&mut self, id: SpaceId) -> Result<Completion, ShootdownError> {
        self.check_space(id)?;
        let s = &self.spaces[id as usize];
        let Some(p) = s.pending else {
            return Ok(Completion::Complete(s.completed_gen));
        };
        let elapsed = self.tick.saturating_sub(p.started);
        let missing = mask_to_list(p.waiting);
        if elapsed >= self.timeout {
            return Ok(Completion::TimedOut(TimeoutDiag {
                space: id,
                gen: p.gen,
                op: p.op,
                range: p.range,
                missing,
                elapsed_ticks: elapsed,
                timeout_ticks: self.timeout,
            }));
        }
        Ok(Completion::Pending {
            gen: p.gen,
            missing,
            elapsed,
        })
    }

    /// True when generation `gen` of `id` is fully acknowledged — the
    /// precondition for reusing a frame that generation's unmap freed.
    pub fn can_reuse(&self, id: SpaceId, gen: Gen) -> Result<bool, ShootdownError> {
        self.check_space(id)?;
        Ok(gen <= self.spaces[id as usize].completed_gen)
    }

    /// Mark the space retired: no new `enter`s, destroy pending. The CR3
    /// and page tables must stay alive until every user is gone.
    pub fn retire(&mut self, id: SpaceId) -> Result<(), ShootdownError> {
        self.check_space(id)?;
        self.spaces[id as usize].retired = true;
        Ok(())
    }

    /// Destroy the space slot. Refused while any CPU is resident or any
    /// shootdown on it is unacknowledged — this is the delayed-destruction
    /// gate: the caller keeps the page tables (and the CR3 value) alive and
    /// retries after `leave`/`try_complete`.
    pub fn destroy(&mut self, id: SpaceId) -> Result<(), ShootdownError> {
        self.check_space(id)?;
        let s = &self.spaces[id as usize];
        if let Some(p) = &s.pending {
            return Err(ShootdownError::DestroyWithPending {
                space: id,
                gen: p.gen,
            });
        }
        if s.active != 0 {
            return Err(ShootdownError::SpaceNotEmpty {
                space: id,
                active: mask_to_list(s.active),
            });
        }
        self.spaces[id as usize] = SpaceState::EMPTY;
        Ok(())
    }

    // -- global (kernel-mapping) flush --

    /// Begin a global invalidation for kernel mapping changes.
    ///
    /// Kernel mappings are present in every address space (and with the
    /// GLOBAL page bit survive CR3 switches), so every online CPU is a
    /// target regardless of what it currently runs — except `initiator`,
    /// which flushes itself synchronously.
    pub fn begin_global(&mut self, initiator: Cpu) -> Result<Ticket, ShootdownError> {
        self.check_cpu(initiator)?;
        if let Some(g) = &self.global {
            return Err(ShootdownError::GlobalFlushInFlight { gen: g.gen });
        }
        let Some(gen) = self.global_gen.checked_add(1) else {
            return Err(ShootdownError::GlobalGenerationExhausted);
        };
        self.global_gen = gen;
        let targets = self.online & !bit(initiator);
        if targets == 0 {
            return Ok(Ticket {
                gen,
                targets: CpuList::empty(),
                immediate: true,
            });
        }
        self.global = Some(GlobalOp {
            gen,
            waiting: targets,
            started: self.tick,
        });
        Ok(Ticket {
            gen,
            targets: mask_to_list(targets),
            immediate: false,
        })
    }

    /// Record a CPU's acknowledgement of a global flush.
    pub fn ack_global(&mut self, cpu: Cpu, gen: Gen) -> Result<AckResult, ShootdownError> {
        self.check_cpu(cpu)?;
        let Some(g) = self.global.as_mut() else {
            return Ok(if gen < self.global_gen {
                AckResult::Stale
            } else {
                AckResult::Unexpected
            });
        };
        if g.gen != gen {
            return Ok(AckResult::Stale);
        }
        if g.waiting & bit(cpu) == 0 {
            return Ok(AckResult::Unexpected);
        }
        g.waiting &= !bit(cpu);
        if g.waiting == 0 {
            self.global = None;
        }
        Ok(AckResult::Recorded)
    }

    /// Global-flush completion gate for one issued ticket.
    ///
    /// `expected` must be a generation returned by [`Self::begin_global`]. A
    /// successor may begin as soon as the last target acknowledges, before the
    /// original initiator returns from its transport wait. In that window the
    /// current global generation is newer, but the expected ticket is already
    /// complete. Report that ticket's completion rather than the successor's
    /// pending state; otherwise the initiator can mistake another CPU's flush
    /// for its own timeout (or completion).
    ///
    /// This is an observation only: it never clears `global`, records an ack,
    /// or otherwise completes a ticket on another CPU's behalf.
    pub fn try_complete_global(&mut self, expected: Gen) -> Completion {
        let Some(g) = self.global else {
            return Completion::Complete(expected);
        };
        if g.gen != expected {
            // `begin_global` can publish a successor only after `global` was
            // cleared, which happens only when the previous generation's last
            // target acknowledged. An issued ticket therefore cannot still be
            // pending once a different generation is visible.
            return Completion::Complete(expected);
        }
        let elapsed = self.tick.saturating_sub(g.started);
        let missing = mask_to_list(g.waiting);
        if elapsed >= self.timeout {
            return Completion::TimedOut(TimeoutDiag {
                space: 0,
                gen: g.gen,
                op: Op::FullFlush,
                range: VaRange::EVERYTHING,
                missing,
                elapsed_ticks: elapsed,
                timeout_ticks: self.timeout,
            });
        }
        Completion::Pending {
            gen: g.gen,
            missing,
            elapsed,
        }
    }

    // -- inspection (tests, diagnostics, kernel assertions) --

    pub fn gen(&self, id: SpaceId) -> Result<Gen, ShootdownError> {
        self.check_space(id)?;
        Ok(self.spaces[id as usize].gen)
    }

    pub fn active_mask(&self, id: SpaceId) -> Result<CpuMask, ShootdownError> {
        self.check_space(id)?;
        Ok(self.spaces[id as usize].active)
    }

    pub fn waiting_mask(&self, id: SpaceId) -> Result<CpuMask, ShootdownError> {
        self.check_space(id)?;
        Ok(self.spaces[id as usize]
            .pending
            .map(|p| p.waiting)
            .unwrap_or(0))
    }

    pub fn pending(&self, id: SpaceId) -> Result<Option<(Gen, Op, VaRange)>, ShootdownError> {
        self.check_space(id)?;
        Ok(self.spaces[id as usize]
            .pending
            .map(|p| (p.gen, p.op, p.range)))
    }

    pub fn is_retired(&self, id: SpaceId) -> Result<bool, ShootdownError> {
        self.check_space(id)?;
        Ok(self.spaces[id as usize].retired)
    }

    /// The pending operation's generation covers `vaddr` (used by fault
    /// paths and by tests modelling "a CPU writes the page while revocation
    /// is in flight").
    pub fn pending_covers(&self, id: SpaceId, vaddr: u64) -> Result<bool, ShootdownError> {
        self.check_space(id)?;
        Ok(self.spaces[id as usize]
            .pending
            .map(|p| p.range.covers(vaddr))
            .unwrap_or(false))
    }

    /// Highest global-flush generation issued (0 if none).
    pub fn global_gen(&self) -> Gen {
        self.global_gen
    }

    /// Seed the global generation for the host exhaustion regression.
    #[cfg(test)]
    pub fn seed_global_gen_for_test(&mut self, gen: Gen) {
        self.global_gen = gen;
    }

    // -- internal checks --

    fn check_cpu(&self, cpu: Cpu) -> Result<(), ShootdownError> {
        if cpu as usize >= MAX_CPUS {
            return Err(ShootdownError::CpuOutOfRange(cpu));
        }
        Ok(())
    }

    fn check_space(&self, id: SpaceId) -> Result<(), ShootdownError> {
        if id as usize >= MAX_SPACES {
            return Err(ShootdownError::NoSuchSpace(id));
        }
        if !self.spaces[id as usize].registered {
            return Err(ShootdownError::NoSuchSpace(id));
        }
        Ok(())
    }
}

use core::fmt;
