//! Graphics subsystem: UEFI GOP acquisition, physical memory mapping,
//! and validated surface contract for Workbuddy's text/glyph renderer.

mod boot;
mod fallback;
pub mod demo;
pub mod framebuffer;
pub mod surface;
pub mod viewport;

pub use demo::render_terminal_demo;
pub use framebuffer::{FramebufferDescriptor, PixelFormat};
pub use surface::{Color, FramebufferSurface};

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use log::info;

struct FramebufferCell {
    inner: UnsafeCell<Option<FramebufferDescriptor>>,
}
unsafe impl Sync for FramebufferCell {}

static FRAMEBUFFER: FramebufferCell = FramebufferCell {
    inner: UnsafeCell::new(None),
};

// 0 = uninit, 1 = BSP acquiring GOP. Ready, quiet absence, and the named
// misses are the constants in `fallback`.
static STATE: AtomicU8 = AtomicU8::new(0);

/// Acquire GOP framebuffer before exit from UEFI boot services.
///
/// Called from `boot_main` in `kernel/src/main.rs`.
pub fn init_boot_graphics() {
    if STATE
        .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }

    match boot::acquire_gop() {
        Ok(got) => {
            let desc = got.desc;
            info!(
                "[GRAPHICS] GOP acquired ({}): {}x{} stride={} fmt={} phys=0x{:x} size={} KiB size_pages={}",
                got.reason,
                desc.width,
                desc.height,
                desc.stride,
                desc.format.name(),
                desc.phys_addr,
                desc.size_bytes / 1024,
                desc.page_count()
            );
            unsafe {
                *FRAMEBUFFER.inner.get() = Some(desc);
            }
            STATE.store(fallback::STATE_READY, Ordering::Release);
        }
        Err(failure) => {
            let state = fallback::state_for_miss(failure.miss);
            if let Some(reason) = fallback::fallback_reason(state) {
                info!(
                    "[GRAPHICS] {}; serial console only ({:?})",
                    reason,
                    failure.error
                );
            } else {
                info!(
                    "[GRAPHICS] GOP unavailable or unsupported ({:?}); continuing headless",
                    failure.error
                );
            }
            STATE.store(state, Ordering::Release);
        }
    }
}

/// Returns the global framebuffer descriptor if available.
pub fn descriptor() -> Option<FramebufferDescriptor> {
    if fallback::descriptor_visible(STATE.load(Ordering::Acquire)) {
        unsafe { *FRAMEBUFFER.inner.get() }
    } else {
        None
    }
}

/// The serial sentence for the current graphics state, when one was named.
pub fn fallback_reason() -> Option<&'static str> {
    fallback::fallback_reason(STATE.load(Ordering::Acquire))
}

/// Disable framebuffer access after the kernel mapping could not be established.
///
/// The stored descriptor stays in the cell. `descriptor` hides it because
/// this state is not ready, so nothing paints over the firmware image.
pub fn disable_after_mapping_failure() {
    STATE.store(fallback::state_after_map_failure(), Ordering::Release);
}

/// Identity-map the framebuffer extent in a PML4 page table.
///
/// The only extent is [`descriptor`], the one store in [`init_boot_graphics`].
/// This function does not keep a base, a size, or a pointer of its own.
pub fn map_framebuffer(pml4_phys: u64) -> Result<(), &'static str> {
    let Some(desc) = descriptor() else {
        return Ok(());
    };

    let start = desc.phys_addr;
    let end = start.saturating_add(desc.size_bytes as u64);
    let attrs = crate::mm::vmm::flags::PRESENT
        | crate::mm::vmm::flags::WRITABLE
        | crate::mm::vmm::flags::NXE
        | crate::mm::vmm::flags::WRITE_THROUGH;

    crate::mm::vmm::map_identity(pml4_phys, start, end, attrs)
}

/// Global spinlock for hardware framebuffer synchronization.
///
/// Ensures exclusive volatile access to MMIO video memory across CPUs and interrupt contexts.
static FRAMEBUFFER_LOCK: AtomicBool = AtomicBool::new(false);

/// Acquire exclusive access to the hardware framebuffer with interrupts disabled.
///
/// # Concurrency & Lock Invariants:
/// - **Rule G1 (No logging under lock):** Callers MUST NOT call `kprintln!`, `log::info!`, or any
///   console print while holding this lock. Console logging acquires `CONSOLE_LOCKED` (Rank 4);
///   logging while holding the framebuffer lock would introduce unnecessary nesting.
/// - **Rule G2 (No heap allocation under lock):** Render into offscreen DRAM buffers first,
///   then enter `with_surface` solely for the blit/transfer phase.
/// - **Rule G3 (IRQ safety):** Interrupts are disabled before acquiring the spinlock, preventing
///   local interrupt handlers from attempting re-entrant acquisition.
pub fn with_surface<F, R>(f: F) -> Option<R>
where
    F: FnOnce(&mut FramebufferSurface<'static>) -> R,
{
    if !fallback::descriptor_visible(STATE.load(Ordering::Acquire)) {
        return None;
    }

    // 1. Read rflags and disable interrupts
    let rflags: u64;
    unsafe {
        core::arch::asm!("pushfq; pop {}", out(reg) rflags, options(nomem));
        core::arch::asm!("cli", options(nomem, nostack));
    }

    // 2. Spin-acquire the lock
    while FRAMEBUFFER_LOCK
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }

    // 3. Construct surface and execute closure
    let cell_ptr = FRAMEBUFFER.inner.get();
    let res = if let Some(desc_ref) = unsafe { (*cell_ptr).as_ref() } {
        let buffer_ptr = desc_ref.phys_addr as *mut u8;
        let mut surf = unsafe { FramebufferSurface::new(desc_ref, buffer_ptr) };
        Some(f(&mut surf))
    } else {
        None
    };

    // 4. Release lock
    FRAMEBUFFER_LOCK.store(false, Ordering::Release);

    // 5. Restore interrupt state if interrupts were previously enabled (IF bit 9)
    if (rflags & 0x200) != 0 {
        unsafe {
            core::arch::asm!("sti", options(nomem, nostack));
        }
    }

    res
}

/// Clear the entire hardware screen to `color` under the device lock with interrupts disabled.
///
/// The write goes through [`with_surface`], which reads the stored descriptor
/// and no earlier framebuffer pointer.
pub fn clear_screen(color: Color) {
    with_surface(|hw| {
        hw.clear(color);
    });
}

/// Render the minimal diagnostic pattern if graphics is available (opt-in).
///
/// Complies with Rule G1 by printing the banner outside `with_surface`.
pub fn render_diagnostic_pattern() {
    let Some(desc) = descriptor() else {
        return;
    };
    crate::kprintln!(
        "[GRAPHICS] Rendering diagnostic test pattern ({}x{}, fmt={})",
        desc.width,
        desc.height,
        desc.format.name()
    );
    with_surface(|surf| {
        surf.draw_diagnostic_pattern();
    });
}
