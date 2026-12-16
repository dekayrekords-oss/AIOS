//! DESKTOP-3 data provider: what the system-info window and the top-bar clock
//! display.
//!
//! The **visuals** are the drawing code's (DESKTOP-3); the **numbers** are
//! this provider's. This file is the contract between them: the session
//! calls [`read`] once per refresh and formats whatever comes back, so a
//! provider change never touches the drawing code and vice versa.
//!
//! Rules for an implementation of [`read`]:
//!
//! * cheap — it runs on the desktop thread about once a second, next to a
//!   redraw, so no allocation, no logging and no framebuffer lock;
//! * total — it must not panic and must not block; a source that is not
//!   available reports zero or `None` rather than failing;
//! * honest — a field that cannot be measured says so (zero, or `None` for the
//!   wall clock), because the window prints it verbatim.

/// Wall-clock time of day, when the machine has a source for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WallClock {
    /// Hour, `0..=23`.
    pub hour: u8,
    /// Minute, `0..=59`.
    pub minute: u8,
    /// Second, `0..=59`.
    pub second: u8,
}

/// One snapshot of the numbers the desktop shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SystemInfo {
    /// Seconds since boot.
    pub uptime_secs: u64,
    /// CPUs currently online.
    pub cpu_online: u32,
    /// CPUs the kernel knows about.
    pub cpu_total: u32,
    /// Physical memory the kernel manages, in KiB.
    pub mem_total_kb: u64,
    /// Physical memory in use, in KiB. Never more than `mem_total_kb`.
    pub mem_used_kb: u64,
    /// Time of day, or `None` when there is no clock source (AIOS has no RTC
    /// driver today, so `None` is the expected answer on most boots).
    pub clock: Option<WallClock>,
}

/// Read one snapshot. See the module documentation for the rules.
///
/// Every source is a lock-free atomic read, so this runs on the desktop
/// thread next to a redraw without blocking on `pmm.frames` or any other
/// lock, allocates nothing, and cannot panic:
///
/// * uptime — [`crate::syscall::clock_ns_now`], the calibrated-TSC clock
///   (the `SYS_CLOCK_NS` source) with its cross-CPU monotonic floor; `0`
///   until the TSC is calibrated.
/// * CPUs — [`crate::arch::x86_64::smp::online_count`] for the online set
///   and [`crate::percpu::configured_cpus`] for the MADT-reported total.
/// * memory — [`crate::mm::pmm::counters_lockfree`], the frame allocator's
///   own total/allocated pages (not the UEFI memory map).
/// * wall clock — `None`: AIOS has no RTC driver, and the contract says an
///   unmeasurable field reports `None` rather than guessing.
pub fn read() -> SystemInfo {
    let uptime_secs = crate::syscall::clock_ns_now() / 1_000_000_000;

    let cpu_online = crate::arch::x86_64::smp::online_count() as u32;
    let cpu_total = crate::percpu::configured_cpus() as u32;

    let (total_pages, allocated_pages) = crate::mm::pmm::counters_lockfree();
    let kb_per_page = crate::mm::PAGE_SIZE / 1024;
    let mem_total_kb = total_pages * kb_per_page;
    // `allocated <= total` holds inside the allocator; the min keeps the
    // printed value honest even if a mirror read raced a teardown.
    let mem_used_kb = allocated_pages.min(total_pages) * kb_per_page;

    SystemInfo {
        uptime_secs,
        cpu_online,
        cpu_total,
        mem_total_kb,
        mem_used_kb,
        clock: None,
    }
}
