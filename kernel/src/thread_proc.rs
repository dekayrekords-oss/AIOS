//! Pure per-process rules for user threads, kept out of `proc` so the host
//! suites compile and run them. Stage E2 holds only the CPU policy a
//! process's thread group is created with (OQ2). Like `thread_model`, this is
//! an ordinary module of the kernel crate: it reads no kernel state and takes
//! no lock; `proc` gathers the inputs under the scheduler guard.
use crate::thread_model as policy;

/// The values a thread group is created from. `limit_mask` is never zero.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GroupCpuPolicy {
    /// The CPUs a member may run on: the parent's, without isolated RT CPUs.
    pub affinity: u32,
    /// CPUs reserved for RT threads when the group is created.
    pub rt_isolated: u32,
    /// The group's budget mask: the process budget's mask, else every
    /// eligible CPU.
    pub limit_mask: u32,
    /// Ordinary CPUs that take work.
    pub eligible: u32,
    /// The budget clock.
    pub now: u64,
}

/// OQ2. No second live budget: the group takes its mask from the process.
/// The affinity is the child rule of `thread_model` (an RT parent pinned to
/// an isolated CPU falls back to every non-isolated CPU) limited to
/// `eligible`. `None` when no CPU would be left: a zero budget mask is
/// refused here and never reaches `Limit::new`, which would widen 0 to every
/// eligible CPU.
pub fn group_cpu_policy(parent_affinity: u32, rt_isolated: u32, eligible: u32,
                        budget_mask: Option<u32>, now: u64) -> Option<GroupCpuPolicy> {
    let affinity = policy::child_affinity(parent_affinity, rt_isolated) & eligible;
    let limit_mask = budget_mask.map_or(eligible, |m| m & eligible);
    if limit_mask == 0 || affinity & !rt_isolated & limit_mask == 0 {
        return None;
    }
    Some(GroupCpuPolicy { affinity, rt_isolated, limit_mask, eligible, now })
}
