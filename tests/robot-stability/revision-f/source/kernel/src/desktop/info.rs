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

#[path = "wall_clock.rs"]
mod wall_clock;
pub use wall_clock::WallClock;

static CLOCK: wall_clock::BootClock = wall_clock::BootClock::new();

pub(super) fn align_local_time(text: &str, started_ns: u64, received_ns: u64) -> bool {
    let Some(local_ns) = wall_clock::parse_local_time(text) else {
        return false;
    };
    let hz = crate::arch::x86_64::apic::tsc_hz();
    if crate::syscall::clock_ns_now() == 0 || hz == 0 {
        return false;
    }
    CLOCK.align_local_time(local_ns, started_ns, received_ns, hz)
}

pub(crate) fn mark_start() {
    CLOCK.mark_start(crate::arch::x86_64::apic::rdtsc());
}

/// The boot CPU samples the firmware's local time before the final memory map.
/// Keep only numbers. No firmware service is needed during a desktop refresh.
pub(crate) fn sample_boot_clock() {
    CLOCK.capture(|| {
        if !crate::console_services_live() {
            return None;
        }
        let table = uefi::table::system_table_raw()?;
        // SAFETY: the EFI entry installed this table, the BSP is still in boot
        // services, and no other CPU can begin the exit transaction here.
        // The uefi get_time wrapper expects a non-null runtime services table.
        let table = unsafe { table.as_ref() };
        if table.boot_services.is_null() || table.runtime_services.is_null() {
            return None;
        }
        let time = uefi::runtime::get_time().ok()?;
        let ticks = crate::arch::x86_64::apic::rdtsc();
        time.is_valid().ok()?;
        let local = WallClock {
            hour: time.hour(),
            minute: time.minute(),
            second: time.second(),
        };
        Some((local, time.nanosecond(), ticks))
    });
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
    /// Firmware time of day plus elapsed time, or `None` without a valid clock.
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
/// * wall clock — advance the boot sample with the same calibrated clock.
pub fn read() -> SystemInfo {
    let now_ns = crate::syscall::clock_ns_now();
    let uptime_secs = CLOCK.uptime_secs(now_ns, crate::arch::x86_64::apic::tsc_hz());
    let clock = CLOCK.at(now_ns, crate::arch::x86_64::apic::tsc_hz());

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
        clock,
    }
}
