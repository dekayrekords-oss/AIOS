//! Hardware-free CPU bring-up transitions shared by the kernel and host tests.
use core::sync::atomic::{AtomicU8, Ordering};

/// Bring-up state of one CPU, published through `CpuBringup`.
///
/// The transition `Accepted -> Online` is claimed with a compare-exchange, so
/// it can only happen once per CPU no matter how many times the AP entry point
/// runs. `Parked` is set after the CPU reaches its HLT loop.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum CpuState {
    /// No `CpuLocal` has been filled in for this slot yet.
    Offline = 0,
    /// This slot has stacks/GDT/TSS; the BSP has not accepted its launch.
    Starting = 1,
    /// The CPU has executed its entry point and claimed the slot.
    Online = 2,
    /// The CPU has finished initializing and is parked (Stage 3 terminal state).
    Parked = 3,
    /// The CPU has left its park loop and is running its own scheduler loop
    /// (Gate 5A). It is still "online" for every purpose that asks; the
    /// distinction matters only for reporting, because a scheduling CPU takes
    /// timer interrupts and a parked one deliberately does not.
    Scheduling = 4,
    /// The BSP confirmed patch progress and a compatible FPU probe.
    Accepted = 5,
    /// Launch was refused or timed out. This slot cannot be restarted.
    Failed = 6,
}

impl CpuState {
    /// Human-readable name, for boot reporting.
    pub fn name(self) -> &'static str {
        match self {
            CpuState::Offline => "offline",
            CpuState::Starting => "starting",
            CpuState::Online => "online",
            CpuState::Parked => "parked",
            CpuState::Scheduling => "scheduling",
            CpuState::Accepted => "accepted",
            CpuState::Failed => "failed",
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            1 => CpuState::Starting,
            2 => CpuState::Online,
            3 => CpuState::Parked,
            4 => CpuState::Scheduling,
            5 => CpuState::Accepted,
            6 => CpuState::Failed,
            _ => CpuState::Offline,
        }
    }
}

/// One monotonic launch decision. BSP acceptance and the AP's decision-wait
/// timeout compete for Starting. The loser defers to the winner; Accepted
/// already belongs to the BSP's target count and cannot be revoked.
#[repr(transparent)]
pub(crate) struct CpuBringup(AtomicU8);

impl CpuBringup {
    pub(crate) const fn new() -> Self {
        Self(AtomicU8::new(CpuState::Offline as u8))
    }

    fn transition(&self, from: CpuState, to: CpuState) -> bool {
        self.0
            .compare_exchange(from as u8, to as u8, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    pub(crate) fn mark_starting(&self) -> bool {
        self.transition(CpuState::Offline, CpuState::Starting)
    }

    pub(crate) fn accept_launch(&self) -> bool {
        self.transition(CpuState::Starting, CpuState::Accepted)
    }

    /// Resolve the wait with one ownership decision, even if its last sample
    /// reported timeout just before the BSP accepted. Never fail an Accepted
    /// slot: its BSP target count has already committed to this AP arriving.
    pub(crate) fn finish_launch_wait(&self) -> bool {
        match self.0.compare_exchange(
            CpuState::Starting as u8,
            CpuState::Failed as u8,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => false,
            Err(winner) => CpuState::from_u8(winner) == CpuState::Accepted,
        }
    }

    pub(crate) fn claim_online(&self) -> bool {
        self.transition(CpuState::Accepted, CpuState::Online)
    }

    pub(crate) fn mark_parked(&self) -> bool {
        self.transition(CpuState::Online, CpuState::Parked)
    }

    pub(crate) fn claim_scheduling(&self) -> bool {
        self.transition(CpuState::Parked, CpuState::Scheduling)
    }

    /// Cancel only before BSP acceptance. Accepted already contributes to the
    /// BSP's target, so neither it nor an online CPU may be silently removed
    /// by a stale cancellation.
    pub(crate) fn mark_launch_failed(&self) {
        let _ =
            self.0.fetch_update(
                Ordering::SeqCst,
                Ordering::SeqCst,
                |state| match CpuState::from_u8(state) {
                    CpuState::Offline | CpuState::Starting => Some(CpuState::Failed as u8),
                    _ => None,
                },
            );
    }

    pub(crate) fn state(&self) -> CpuState {
        CpuState::from_u8(self.0.load(Ordering::SeqCst))
    }

    pub(crate) fn is_online(&self) -> bool {
        matches!(
            self.state(),
            CpuState::Online | CpuState::Parked | CpuState::Scheduling
        )
    }
}
