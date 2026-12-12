//! x86_64 GDT (Global Descriptor Table).
//!
//! Provides Ring 0 code/data segments, Ring 3 code/data segments, and a TSS
//! with IST stacks for interrupt handling. Loaded once during Phase 3 handover.
//!
//! Layout (16-byte entries, 7 total):
//! ```text
//! [0] Null
//! [1] Kernel code (0x08)  — 64-bit, Ring 0, exec/read
//! [2] Kernel data (0x10)  — 64-bit, Ring 0, read/write
//! [3] User data   (0x18)  — 64-bit, Ring 3, read/write
//! [4] User code   (0x20)  — 64-bit, Ring 3, exec/read
//! [5] TSS low     (0x28)  — TSS descriptor
//! [6] TSS high    (0x30)  — TSS upper half
//! ```

use core::arch::asm;
use core::mem::MaybeUninit;

/// GDT entry (8 bytes, repr(C) so the array is contiguous).
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct GdtEntry {
    pub limit_low: u16,
    pub base_low: u16,
    pub base_mid: u8,
    pub access: u8,
    pub granularity: u8,
    pub base_high: u8,
}

impl GdtEntry {
    pub const fn null() -> Self {
        GdtEntry {
            limit_low: 0,
            base_low: 0,
            base_mid: 0,
            access: 0,
            granularity: 0,
            base_high: 0,
        }
    }

    pub const fn code_segment(dpl: u8) -> Self {
        GdtEntry {
            limit_low: 0xFFFF,
            base_low: 0,
            base_mid: 0,
            access: 0x9A | (dpl << 5),
            granularity: 0x20 | 0x02,
            base_high: 0,
        }
    }

    pub const fn data_segment(dpl: u8) -> Self {
        GdtEntry {
            limit_low: 0xFFFF,
            base_low: 0,
            base_mid: 0,
            access: 0x92 | (dpl << 5),
            granularity: 0x20 | 0x02,
            base_high: 0,
        }
    }

    pub const fn tss_low(base: u64) -> Self {
        GdtEntry {
            limit_low: 0x0067,
            base_low: base as u16,
            base_mid: (base >> 16) as u8,
            access: 0x89,
            granularity: 0x00,
            base_high: (base >> 24) as u8,
        }
    }

    pub const fn tss_high(base: u64) -> Self {
        // The 16-byte system-descriptor tail maps onto GdtEntry (repr(C),
        // packed) as: limit_low = descriptor bytes 8..10, base_low = bytes
        // 10..12. Bytes 8..12 hold base[63:32] — so base[47:32] belongs in
        // `limit_low`, NOT `base_low`. Writing it in `base_low` leaves bit 48
        // set in the TSS base: TR then holds a non-canonical address and every
        // IST delivery reads its stack pointer from garbage (RAM-layout
        // dependent #GP(0) during the push — the smp8 4096 MB boot failure).
        GdtEntry {
            limit_low: (base >> 32) as u16,
            base_low: (base >> 48) as u16,
            base_mid: 0,
            access: 0,
            granularity: 0,
            base_high: 0,
        }
    }
}

/// TSS (Task State Segment) for x86_64.
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct Tss {
    pub reserved0: u32,
    pub rsp0: u64,
    pub rsp1: u64,
    pub rsp2: u64,
    pub reserved1: u64,
    pub ist1: u64,
    pub ist2: u64,
    pub ist3: u64,
    pub ist4: u64,
    pub ist5: u64,
    pub ist6: u64,
    pub ist7: u64,
    pub reserved2: u64,
    pub reserved3: u32,
    pub reserved4: u32,
    pub reserved5: u64,
    pub ist1_default: u64,
}

impl Tss {
    pub const fn empty() -> Self {
        Tss {
            reserved0: 0,
            rsp0: 0,
            rsp1: 0,
            rsp2: 0,
            reserved1: 0,
            ist1: 0,
            ist2: 0,
            ist3: 0,
            ist4: 0,
            ist5: 0,
            ist6: 0,
            ist7: 0,
            reserved2: 0,
            reserved3: 0,
            reserved4: 0,
            reserved5: 0,
            ist1_default: 0,
        }
    }

    pub fn set_kernel_stack(&mut self, rsp0: u64) {
        self.rsp0 = rsp0;
    }

    /// Set IST1: the stack the IRQ gates switch to.
    ///
    /// `smp::install_irq_gate` calls `set_interrupt_ist` with IST index 1 for
    /// the timer, I/O APIC test, spurious and reschedule vectors. The
    /// exception gates use index 2 — see [`Tss::set_ist2`].
    pub fn set_ist1(&mut self, ist1: u64) {
        self.ist1 = ist1;
    }

    /// Set IST2: the stack the 32 exception gates switch to.
    ///
    /// `smp::setup_shared_idt` installs vectors `0..32` — which includes NMI
    /// (2), `#DF` (8) and `#PF` (14) — as interrupt gates on IST2, and the IRQ
    /// gates on IST1, so a fault taken while an IRQ handler is running nests
    /// onto a different stack instead of into that handler's frames.
    ///
    /// The split is not a tidiness preference. Exceptions are the only gates
    /// that can be taken at Ring 3, and `TSS.rsp0` is the scheduler loop's own
    /// stack: a Ring-3 fault entering on `rsp0` built its frame over the loop's
    /// saved return address, and the resumed loop `ret`d into whatever the
    /// handler left there. The comment at `smp.rs:250-261` records the
    /// observation (`EXCEPTION RIP=0 CS=0x8` on an AP).
    ///
    /// The second stack exists so NMI and `#DF` do not land inside a timer
    /// frame on IST1, and the split relocates that problem rather than
    /// removing it: all 32 vectors share this one stack, so an NMI taken while
    /// the generic exception handler is already running on IST2 pushes its
    /// frame over the handler's own. Nothing in the tree generates an NMI
    /// (`apic.rs:434` leaves the LINT1 pin unmasked deliberately, to keep real
    /// hardware errors visible) and the harness injects none, so this is a
    /// hazard with no reproducer — recorded so that wiring up an NMI source
    /// means giving it a stack of its own.
    pub fn set_ist2(&mut self, ist2: u64) {
        self.ist2 = ist2;
    }
}

/// GDT descriptor (GDTR).
#[repr(C, packed)]
pub struct GdtDescriptor {
    pub limit: u16,
    pub base: u64,
}

/// The GDT: 7 GDT entries + 1 TSS = 80 bytes (fits in one page).
#[repr(align(8))]
pub struct Gdt {
    pub entries: [GdtEntry; 7],
    pub tss: Tss,
}

impl Gdt {
    pub const fn empty() -> Self {
        Gdt {
            entries: [
                GdtEntry::null(),          // [0] Null
                GdtEntry::code_segment(0), // [1] Kernel CS (0x08)
                GdtEntry::data_segment(0), // [2] Kernel DS (0x10)
                // SYSRET requires SS immediately before CS in the GDT.
                GdtEntry::data_segment(3), // [3] User DS  (0x18, DPL=3)
                GdtEntry::code_segment(3), // [4] User CS  (0x20, DPL=3)
                GdtEntry::null(),          // [5] TSS low  (0x28)
                GdtEntry::null(),          // [6] TSS high (0x30)
            ],
            tss: Tss::empty(),
        }
    }

    /// Install the TSS base into entries [5] and [6].
    pub fn set_tss_base(&mut self, tss_base: u64) {
        self.entries[5] = GdtEntry::tss_low(tss_base);
        self.entries[6] = GdtEntry::tss_high(tss_base);
    }

    /// Load the GDT via `lgdt` and set up the TSS via `ltr`.
    pub unsafe fn load(&mut self) {
        let base = self as *const Gdt as u64;
        let limit = (core::mem::size_of::<Gdt>() - 1) as u16;
        let desc = GdtDescriptor { limit, base };

        asm!(
            "lgdt [{}]",
            in(reg) &desc as *const GdtDescriptor,
            options(nostack)
        );

        // Load TSS into TR. Selector 0x28 = index 5, TI=0, RPL=0.
        asm!("ltr {0:x}", in(reg) 0x28u16, options(nostack));
    }

    /// Get a mutable reference to the TSS.
    pub fn tss(&mut self) -> Option<&mut Tss> {
        Some(&mut self.tss)
    }
}

/// GDT layout: 0 null, 1 KC, 2 KD, 3 UD, 4 UC, 5/6 TSS.
pub const KERNEL_CS: u16 = 0x08;
pub const KERNEL_DS: u16 = 0x10;
pub const USER_DS: u16 = 0x18 | 0x3; // = 0x1B
pub const USER_CS: u16 = 0x20 | 0x3; // = 0x23
pub const TSS_SELECTOR: u16 = 0x28;

/// Reload kernel data segment registers after switching from UEFI GDT, and
/// reload CS into the kernel code segment. Reloading CS is required before
/// enabling interrupts: otherwise an IRQ's `iretq` pops a stale/non-code
/// selector and triggers a #GP on the ring-transition stack switch.
pub unsafe fn reload_kernel_segments() {
    asm!(
        "mov ds, {0:x}",
        "mov es, {0:x}",
        "mov ss, {0:x}",
        "xor ax, ax
         mov fs, ax
         mov gs, ax",
        in(reg) KERNEL_DS,
        options(nostack)
    );
    reload_kernel_cs();
}

/// Reload CS into the kernel code segment (KERNEL_CS = 0x08) via a far return.
/// Must be called with the kernel GDT (a DPL-0 code descriptor at `KERNEL_CS`)
/// already loaded. Implemented in raw assembly (labels are disallowed in
/// inline `asm!`, so this is a `global_asm!` external function).
core::arch::global_asm!(
    r#"
    .text
    .global reload_kernel_cs
reload_kernel_cs:
    # Push the far-return selector and the 64-bit offset of the target label.
    # KERNEL_CS = 0x08 (index 1, RPL 0) -- see the GDT layout comment above.
    push 0x08
    lea rax, [rip + reload_cs_done]
    push rax
    retfq
reload_cs_done:
    # Normal return to the caller (its return address is still on the stack
    # below the two values we pushed, so this `ret` restores it).
    ret
"#,
);
/// Raw pointer to the CS-reload routine (see `global_asm!` above).
extern "C" {
    fn reload_kernel_cs();
}
