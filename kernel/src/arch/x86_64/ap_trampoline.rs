//! Low-memory AP trampoline.
//!
//! A small, fully hand-assembled x86 real→protected→long-mode stub copied into
//! a low 4-KiB page (below the 1 MiB mark). It is fixed at the physical
//! address `TRAMPOLINE_ADDR` (0x9000); the BSP patches a separate low page
//! (`PATCH_ADDR` 0x8000) with each AP's pml4, stack top, `ap_main` address and
//! cpu id, then launches the AP with an INIT/SIPI sequence. Because each AP is
//! launched one at a time and the BSP waits for a "progress" flag before
//! reprogramming the patch block, the shared trampoline cannot race.
//!
//! The byte stream is authored by hand (no assembler at build time) so the
//! exact offsets and encodings are fully under our control.
//!
//! # Why the patch block carries control-register templates
//!
//! An INIT-SIPI resets the AP, so it arrives in long mode with CR0/CR4/EFER at
//! their reset values — not at the BSP's values. The BSP has already finished
//! setting up paging, and three of those settings are load-bearing for the
//! *page tables the AP is about to load*:
//!
//! * `EFER.NXE` (bit 11). `mm::enforce::phase_split` sets the NX bit (63) on
//!   every page of identity-mapped RAM outside the kernel image. With NXE
//!   clear that bit is *reserved*, so the very first instruction of the
//!   64-bit entry — `movabs rax, [0x8000]` — faults with `#PF` error code
//!   `0x8` (reserved bit set), and with no IDT loaded that double-faults into
//!   a triple fault. This is what made AP startup fail.
//! * `CR0.WP` (bit 16). Without it the supervisor read-only protections
//!   `mm::enforce` installed do not apply on the AP.
//! * `CR0.CD`/`CR0.NW` (bits 30/29). Set at reset, so a trampoline that only
//!   ORs bits in leaves the AP with caching disabled.
//! * `CR4` (PAE, MCE, OSFXSR, OSXMMEXCPT, DE). PAE is required for the 64-bit
//!   page tables; the rest keep the AP's FPU/SSE behaviour identical to the
//!   BSP's.
//!
//! Rather than hard-coding those bits, the BSP publishes its own CR0/CR4/EFER
//! in the patch block and the trampoline merges them in. The AP then ends up
//! with exactly the paging semantics the BSP has, and a future change to the
//! BSP's control registers cannot desynchronise the two.

/// Physical (==virtual, identity mapped) address of the trampoline code.
pub const TRAMPOLINE_ADDR: u64 = 0x9000;

/// Physical address of the shared patch/progress block.
pub const PATCH_ADDR: u64 = 0x8000;

// Patch block layout (relative to `PATCH_ADDR`).
pub const PATCH_PML4: u64 = 0x00; // u64: kernel PML4 to load into CR3
pub const PATCH_STACK: u64 = 0x08; // u64: this AP's stack top (RSP)
pub const PATCH_ENTRY: u64 = 0x10; // u64: ap_main address
pub const PATCH_CPU: u64 = 0x18; // u64: cpu_id (1st arg, RCX)
pub const PATCH_PROGRESS: u64 = 0x20; // u64: AP writes 1 after consuming patch
pub const PATCH_CR0: u64 = 0x28; // u64: BSP CR0 bits to merge into the AP's CR0
pub const PATCH_CR4: u64 = 0x30; // u64: BSP CR4 bits to merge into the AP's CR4
pub const PATCH_EFER: u64 = 0x38; // u64: BSP EFER bits (low half) to merge in

/// Size of the trampoline byte stream.
pub const TRAMPOLINE_LEN: usize = 0x160;

/// The trampoline machine code template (copied verbatim to `TRAMPOLINE_ADDR`).
///
/// Layout (offsets from `TRAMPOLINE_ADDR`):
///   0x00  16-bit real-mode entry
///   0x40  GDTR (limit, base)
///   0x60  GDT (null, 32-bit CS, 32-bit DS, 64-bit CS)
///   0xB0  32-bit protected-mode entry
///   0x100 64-bit long-mode entry
const TRAMPOLINE: [u8; TRAMPOLINE_LEN] = {
    // 16-bit real-mode entry (0x00): cli; xor ax,ax; mov ds/es/ss, ax;
    // lgdt [0x9040]; enable PE; far jmp 0x08:0x90B0.
    let mut t = [0u8; TRAMPOLINE_LEN];
    t[0x00] = 0xFA; // cli
    t[0x01] = 0x31; // xor ax, ax
    t[0x02] = 0xC0;
    t[0x03] = 0x8E; // mov ds, ax
    t[0x04] = 0xD8;
    t[0x05] = 0x8E; // mov es, ax
    t[0x06] = 0xC0;
    t[0x07] = 0x8E; // mov ss, ax
    t[0x08] = 0xD0;
    t[0x09] = 0x0F; // lgdt [0x9040]
    t[0x0A] = 0x01;
    t[0x0B] = 0x16;
    t[0x0C] = 0x40;
    t[0x0D] = 0x90;
    t[0x0E] = 0x0F; // mov eax, cr0
    t[0x0F] = 0x20;
    t[0x10] = 0xC0;
    t[0x11] = 0x83; // or ax, 1   (PE; 16-bit operand size)
    t[0x12] = 0xC8;
    t[0x13] = 0x01;
    t[0x14] = 0x0F; // mov cr0, eax
    t[0x15] = 0x22;
    t[0x16] = 0xC0;
    t[0x17] = 0xEA; // far jmp 0x08:0x90B0  (EA off16 sel16)
    t[0x18] = 0xB0;
    t[0x19] = 0x90;
    t[0x1A] = 0x08; // selector 0x08 = 32-bit code descriptor
    t[0x1B] = 0x00;

    // GDTR at 0x40: limit 0x1F (4 descriptors), base 0x9060.
    t[0x40] = 0x1F;
    t[0x41] = 0x00;
    t[0x42] = 0x60; // base low (0x9060)
    t[0x43] = 0x90;
    t[0x44] = 0x00;
    t[0x45] = 0x00;

    // GDT at 0x60, 4 descriptors (32 bytes).
    // [0] null
    {
        let mut i = 0x60;
        while i < 0x68 {
            t[i] = 0;
            i += 1;
        }
    }
    // [1] 32-bit code: FF FF 00 00 00 9A CF 00
    t[0x68] = 0xFF;
    t[0x69] = 0xFF;
    t[0x6A] = 0x00;
    t[0x6B] = 0x00;
    t[0x6C] = 0x00;
    t[0x6D] = 0x9A;
    t[0x6E] = 0xCF;
    t[0x6F] = 0x00;
    // [2] 32-bit data: FF FF 00 00 00 92 CF 00
    t[0x70] = 0xFF;
    t[0x71] = 0xFF;
    t[0x72] = 0x00;
    t[0x73] = 0x00;
    t[0x74] = 0x00;
    t[0x75] = 0x92;
    t[0x76] = 0xCF;
    t[0x77] = 0x00;
    // [3] 64-bit code: 00 00 00 00 00 9A 20 00
    t[0x78] = 0x00;
    t[0x79] = 0x00;
    t[0x7A] = 0x00;
    t[0x7B] = 0x00;
    t[0x7C] = 0x00;
    t[0x7D] = 0x9A;
    t[0x7E] = 0x20;
    t[0x7F] = 0x00;

    // 32-bit protected-mode entry (0xB0).
    //   mov ax,0x10; mov ds/es/ss, ax
    t[0xB0] = 0x66;
    t[0xB1] = 0xB8;
    t[0xB2] = 0x10;
    t[0xB3] = 0x00;
    t[0xB4] = 0x8E;
    t[0xB5] = 0xD8; // mov ds, ax
    t[0xB6] = 0x8E;
    t[0xB7] = 0xC0; // mov es, ax
    t[0xB8] = 0x8E;
    t[0xB9] = 0xD0; // mov ss, ax
                    // mov eax, cr4; or eax, [0x8030] (BSP's CR4, incl. PAE); mov cr4, eax
    t[0xBA] = 0x0F;
    t[0xBB] = 0x20;
    t[0xBC] = 0xE0;
    t[0xBD] = 0x0B; // or eax, [0x8030]
    t[0xBE] = 0x05;
    t[0xBF] = 0x30;
    t[0xC0] = 0x80;
    t[0xC1] = 0x00;
    t[0xC2] = 0x00;
    t[0xC3] = 0x0F; // mov cr4, eax
    t[0xC4] = 0x22;
    t[0xC5] = 0xE0;
    // mov eax, [0x8000]   (pml4)
    t[0xC6] = 0x8B;
    t[0xC7] = 0x05;
    t[0xC8] = 0x00;
    t[0xC9] = 0x80;
    t[0xCA] = 0x00;
    t[0xCB] = 0x00;
    // mov cr3, eax
    t[0xCC] = 0x0F;
    t[0xCD] = 0x22;
    t[0xCE] = 0xD8;
    // mov ecx, 0xC0000080; rdmsr; or eax, [0x8038] (BSP's EFER low half);
    // wrmsr
    t[0xCF] = 0xB9;
    t[0xD0] = 0x80;
    t[0xD1] = 0x00;
    t[0xD2] = 0x00;
    t[0xD3] = 0xC0;
    t[0xD4] = 0x0F; // rdmsr
    t[0xD5] = 0x32;
    t[0xD6] = 0x0B; // or eax, [0x8038]
    t[0xD7] = 0x05;
    t[0xD8] = 0x38;
    t[0xD9] = 0x80;
    t[0xDA] = 0x00;
    t[0xDB] = 0x00;
    t[0xDC] = 0x0F; // wrmsr
    t[0xDD] = 0x30;
    // mov eax, cr0
    t[0xDE] = 0x0F;
    t[0xDF] = 0x20;
    t[0xE0] = 0xC0;
    // and eax, 0x9FFFFFFF   (clear CR0.CD (30) and CR0.NW (29): both are set
    // at reset, and leaving the caches disabled would make the AP run at
    // firmware-reset speed)
    t[0xE1] = 0x25;
    t[0xE2] = 0xFF;
    t[0xE3] = 0xFF;
    t[0xE4] = 0xFF;
    t[0xE5] = 0x9F;
    // or eax, [0x8028]  (BSP's CR0: PE, MP, ET, NE, WP, AM, PG)
    t[0xE6] = 0x0B;
    t[0xE7] = 0x05;
    t[0xE8] = 0x28;
    t[0xE9] = 0x80;
    t[0xEA] = 0x00;
    t[0xEB] = 0x00;
    // mov cr0, eax
    t[0xEC] = 0x0F;
    t[0xED] = 0x22;
    t[0xEE] = 0xC0;
    // far jmp 0x18:0x9100  (EA off32 sel16)
    t[0xEF] = 0xEA;
    t[0xF0] = 0x00;
    t[0xF1] = 0x91; // offset 0x9100 (identity/physical addr of 64-bit entry)
    t[0xF2] = 0x00;
    t[0xF3] = 0x00;
    t[0xF4] = 0x18; // selector 0x18 = 64-bit code descriptor
    t[0xF5] = 0x00;

    // 64-bit long-mode entry (0x100).
    // movabs rax, [0x8000]
    t[0x100] = 0x48;
    t[0x101] = 0xA1;
    t[0x102] = 0x00;
    t[0x103] = 0x80;
    t[0x104] = 0x00;
    t[0x105] = 0x00;
    t[0x106] = 0x00;
    t[0x107] = 0x00;
    t[0x108] = 0x00;
    t[0x109] = 0x00;
    // mov cr3, rax
    t[0x10A] = 0x0F;
    t[0x10B] = 0x22;
    t[0x10C] = 0xD8;
    // movabs rax, [0x8008]; mov rsp, rax
    t[0x10D] = 0x48;
    t[0x10E] = 0xA1;
    t[0x10F] = 0x08;
    t[0x110] = 0x80;
    t[0x111] = 0x00;
    t[0x112] = 0x00;
    t[0x113] = 0x00;
    t[0x114] = 0x00;
    t[0x115] = 0x00;
    t[0x116] = 0x00;
    t[0x117] = 0x48;
    t[0x118] = 0x89;
    t[0x119] = 0xC4;
    // xor rbp, rbp
    t[0x11A] = 0x48;
    t[0x11B] = 0x31;
    t[0x11C] = 0xED;
    // movabs rax, [0x8018]; mov rcx, rax   (cpu_id -> 1st arg)
    t[0x11D] = 0x48;
    t[0x11E] = 0xA1;
    t[0x11F] = 0x18;
    t[0x120] = 0x80;
    t[0x121] = 0x00;
    t[0x122] = 0x00;
    t[0x123] = 0x00;
    t[0x124] = 0x00;
    t[0x125] = 0x00;
    t[0x126] = 0x00;
    t[0x127] = 0x48;
    t[0x128] = 0x89;
    t[0x129] = 0xC1;
    // progress: movabs rax,1; movabs rdx,0x8020; mov [rdx], rax
    t[0x12A] = 0x48;
    t[0x12B] = 0xB8;
    t[0x12C] = 0x01;
    t[0x12D] = 0x00;
    t[0x12E] = 0x00;
    t[0x12F] = 0x00;
    t[0x130] = 0x00;
    t[0x131] = 0x00;
    t[0x132] = 0x00;
    t[0x133] = 0x00;
    t[0x134] = 0x48;
    t[0x135] = 0xBA;
    t[0x136] = 0x20;
    t[0x137] = 0x80;
    t[0x138] = 0x00;
    t[0x139] = 0x00;
    t[0x13A] = 0x00;
    t[0x13B] = 0x00;
    t[0x13C] = 0x00;
    t[0x13D] = 0x00;
    t[0x13E] = 0x48;
    t[0x13F] = 0x89;
    t[0x140] = 0x02;
    // movabs rax, [0x8010]; call rax; hlt
    t[0x141] = 0x48;
    t[0x142] = 0xA1;
    t[0x143] = 0x10;
    t[0x144] = 0x80;
    t[0x145] = 0x00;
    t[0x146] = 0x00;
    t[0x147] = 0x00;
    t[0x148] = 0x00;
    t[0x149] = 0x00;
    t[0x14A] = 0x00;
    // The UEFI C ABI requires 32 bytes of caller-owned shadow space.
    // stack_top is 16-byte aligned; CALL then gives the callee RSP % 16 == 8.
    // Without this reservation its home slots extend beyond the AP stack.
    t[0x14B] = 0x48; // sub rsp, 32
    t[0x14C] = 0x83;
    t[0x14D] = 0xEC;
    t[0x14E] = 0x20;
    t[0x14F] = 0xFF; // call rax
    t[0x150] = 0xD0;
    t[0x151] = 0xF4; // hlt

    t
};

static INSTALLED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Copy the trampoline into admitted scratch memory. The caller checks both
/// low pages against the final memory map and identity mapping first.
pub fn install() {
    // SAFETY: 0x9000 is a free low (identity-mapped) page below 1 MiB.
    unsafe {
        core::ptr::copy_nonoverlapping(
            TRAMPOLINE.as_ptr(),
            TRAMPOLINE_ADDR as *mut u8,
            TRAMPOLINE_LEN,
        );
    }
    // Zero the patch block progress flag for the first launch.
    unsafe {
        core::ptr::write_volatile((PATCH_ADDR + PATCH_PROGRESS) as *mut u64, 0);
    }
    INSTALLED.store(true, core::sync::atomic::Ordering::Release);
}

/// Publish the BSP's control-register state so the trampoline can reproduce it.
///
/// Called once, before any AP is launched. See the module docs for why the AP
/// cannot simply use its reset values.
pub fn set_control_state(cr0: u64, cr4: u64, efer: u64) {
    // SAFETY: fixed low pages, identity mapped.
    unsafe {
        core::ptr::write_volatile((PATCH_ADDR + PATCH_CR0) as *mut u64, cr0);
        core::ptr::write_volatile((PATCH_ADDR + PATCH_CR4) as *mut u64, cr4);
        core::ptr::write_volatile((PATCH_ADDR + PATCH_EFER) as *mut u64, efer);
    }
}

/// The CR0/CR4/EFER values currently published in the patch block.
pub fn control_state() -> Option<(u64, u64, u64)> {
    if !INSTALLED.load(core::sync::atomic::Ordering::Acquire) {
        return None;
    }
    // SAFETY: install only publishes after its caller admitted both pages.
    Some(unsafe {
        (
            core::ptr::read_volatile((PATCH_ADDR + PATCH_CR0) as *const u64),
            core::ptr::read_volatile((PATCH_ADDR + PATCH_CR4) as *const u64),
            core::ptr::read_volatile((PATCH_ADDR + PATCH_EFER) as *const u64),
        )
    })
}

/// Write a CPU's launch parameters into the shared patch block.
pub fn set_patch(pml4: u64, stack_top: u64, entry: u64, cpu_id: u64) {
    // SAFETY: fixed low pages, identity mapped.
    unsafe {
        core::ptr::write_volatile((PATCH_ADDR + PATCH_PML4) as *mut u64, pml4);
        core::ptr::write_volatile((PATCH_ADDR + PATCH_STACK) as *mut u64, stack_top);
        core::ptr::write_volatile((PATCH_ADDR + PATCH_ENTRY) as *mut u64, entry);
        core::ptr::write_volatile((PATCH_ADDR + PATCH_CPU) as *mut u64, cpu_id);
        core::ptr::write_volatile((PATCH_ADDR + PATCH_PROGRESS) as *mut u64, 0);
    }
}

/// Read the current progress flag (AP writes 1 once it has consumed the patch).
pub fn progress() -> u64 {
    // SAFETY: fixed low page, identity mapped.
    unsafe { core::ptr::read_volatile((PATCH_ADDR + PATCH_PROGRESS) as *const u64) }
}
