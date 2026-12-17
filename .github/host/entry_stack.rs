//! Host fixture: real image-stack code and extracted real page-table routines.
extern crate alloc;
#[path = "../../kernel/src/mm/audit.rs"]
pub mod audit_real;
#[path = "../../kernel/src/entry_stack.rs"]
mod entry_stack;

mod mm {
    pub use crate::audit_real as audit;
    pub struct Frame { pub start: u64 }
    pub fn mem_top() -> u64 { u64::MAX }
    #[repr(C, align(4096))]
    struct Page([u64; 512]);
    pub fn alloc_frame() -> Option<Frame> {
        // Fixture-owned backing for actual four-level page tables, not data RAM.
        Some(Frame { start: Box::into_raw(Box::new(Page([0; 512]))) as u64 })
    }
    pub mod vmm { include!(env!("AIOS_ENTRY_VMM_PATH")); }
}
use entry_stack::{Layout, EntryStackRegion, CANARY, CANARY_OFFSETS, CALL_OFFSET,
    ENTRY_STACK_PAGES, GUARD_PAGES, PAGE_BYTES, REGION_BYTES, SAVED_RSP_OFFSET};
use mm::{audit::Range, vmm::{self, flags}};

use vmm::ProtectOutcome;
include!(env!("AIOS_ENTRY_ENFORCE_PATH"));

fn tables() -> (u64, Layout, Vec<Range>) {
    let root = mm::alloc_frame().unwrap().start;
    let stack = Layout::new(0x40_0000).unwrap();
    // Real enforcement deliberately leaves writable data executable.
    for i in 0..(GUARD_PAGES + ENTRY_STACK_PAGES) {
        let addr = stack.guard + (i * PAGE_BYTES) as u64;
        vmm::map_page(root, addr, addr, flags::PRESENT | flags::WRITABLE).unwrap();
    }
    let witnesses = vec![Range::new(0x30_0000, 2), Range::new(0x50_0000, 2)];
    for r in &witnesses {
        for i in 0..r.pages {
            let addr = r.start + i * PAGE_BYTES as u64;
            vmm::map_page(root, addr, addr, flags::PRESENT | flags::WRITABLE).unwrap();
        }
    }
    (root, stack, witnesses)
}
fn writable(s: Layout) -> [Range; 1] {
    [Range::new(s.guard, (GUARD_PAGES + ENTRY_STACK_PAGES) as u64)]
}

#[test]
fn entry_stack_layout_is_aligned_and_guarded() {
    assert_eq!(core::mem::align_of::<EntryStackRegion>(), PAGE_BYTES);
    assert_eq!(core::mem::size_of::<EntryStackRegion>(), REGION_BYTES);
    assert_eq!(core::mem::offset_of!(EntryStackRegion, stack), PAGE_BYTES);
    assert_eq!(REGION_BYTES, 33 * 4096);
    let s = Layout::new(0x40_0000).unwrap();
    assert_eq!(s.body, s.guard + 4096);
    assert_eq!(s.top - s.body, 128 * 1024);
    assert!(s.inside_image(s.guard, REGION_BYTES as u64));
    assert!(!s.inside_image(s.guard + 4096, REGION_BYTES as u64));
    assert!(!s.inside_image(s.guard, REGION_BYTES as u64 - 1));
    assert!(!s.inside_image(u64::MAX - 4095, 8192));
    assert!(Layout::new(u64::MAX & !4095).is_none());
    assert!(Layout::new(1).is_none());
    assert!(Layout::new(0).is_none());
    // Actual compiler-placed object: the host layout agrees with the model.
    assert!(entry_stack::layout().unwrap().top > entry_stack::layout().unwrap().guard);
}

#[test]
fn entry_trampoline_stack_math_matches_uefi_abi() {
    let base = 0x40_0000usize;
    let caller = base + CALL_OFFSET;
    let callee = caller - 8;
    let shadow = caller..caller + 32;
    let saved = base + SAVED_RSP_OFFSET;
    assert_eq!(caller % 16, 0);
    assert_eq!(callee % 16, 8);
    assert!(shadow.end <= saved);
    assert_eq!(saved + 8, base + REGION_BYTES);
    assert!(base + PAGE_BYTES <= callee);
}

#[test]
fn entry_stack_canary_detects_every_witness_overwrite() {
    assert!(entry_stack::canaries_intact([CANARY; 3]));
    assert!(!entry_stack::canary_ok()); // Host has not run the trampoline.
    assert_eq!(CANARY_OFFSETS, [0, 2048, 4088]);
    assert!(CANARY_OFFSETS.iter().all(|off| off + 8 <= PAGE_BYTES));
    for i in 0..3 {
        for byte in 0..8 {
            let mut values = [CANARY; 3];
            values[i] ^= 1u64 << (byte * 8);
            assert!(!entry_stack::canaries_intact(values));
        }
        let mut values = [CANARY; 3]; values[i] = 0;
        assert!(!entry_stack::canaries_intact(values));
    }
    assert!(!entry_stack::canaries_intact([0; 3]));
}

#[test]
fn entry_stack_pass_makes_only_body_nx_and_leaves_guard_absent() {
    let (root, stack, mut witnesses) = tables();
    assert!(entry_stack::verify_tables(root, stack).is_err());
    // A stack must become ordinary WB RAM even if its old leaf carried
    // another cache encoding. At PT level bit 7 is PAT, not a huge-page bit.
    use audit_real::CachePolicy::{WriteBack, WriteThrough, UncachableMinus,
        Uncachable, WriteCombining};
    let cache_modes = [
        (0, WriteBack),
        (flags::WRITE_THROUGH, WriteThrough),
        (flags::CACHE_DISABLE, UncachableMinus),
        (flags::WRITE_THROUGH | flags::CACHE_DISABLE, Uncachable),
        (flags::PAT, WriteBack),
        (flags::PAT | flags::WRITE_THROUGH, WriteThrough),
        (flags::PAT | flags::CACHE_DISABLE, WriteCombining),
        (flags::PAT | flags::WRITE_THROUGH | flags::CACHE_DISABLE, Uncachable),
    ];
    let ad = audit_real::flags::ACCESSED | audit_real::flags::DIRTY;
    for (i, (cache, policy)) in cache_modes.into_iter().enumerate() {
        let addr = stack.body + (i * PAGE_BYTES) as u64;
        let attrs = flags::PRESENT | flags::WRITABLE | cache;
        vmm::map_page(root, addr, addr, attrs | ad).unwrap();
        let dirty = vmm::walk(root, addr).unwrap();
        assert_eq!(dirty.size, PAGE_BYTES as u64);
        assert_eq!(audit_real::cache_policy(dirty.attrs), policy);
        assert_eq!(dirty.attrs & ad, ad);
        assert_eq!(dirty.stable_attrs(), attrs);
        // The real remapper clears A/D while preserving the requested policy.
        vmm::map_page(root, addr, addr, attrs).unwrap();
        let clean = vmm::walk(root, addr).unwrap();
        assert_eq!(clean.attrs & ad, 0);
        assert_eq!(clean.stable_attrs(), dirty.stable_attrs());
        assert_eq!(audit_real::cache_policy(clean.attrs), policy);
    }
    // Additional executable image witnesses retain their cache policy and
    // read-only permissions; keep the original writable WB witnesses too.
    let extra_witnesses = [Range::new(0x60_0000, 1), Range::new(0x70_0000, 1)];
    for (range, cache) in extra_witnesses.iter().zip([
        flags::WRITE_THROUGH, flags::PAT | flags::CACHE_DISABLE,
    ]) {
        for i in 0..range.pages {
            let addr = range.start + i * PAGE_BYTES as u64;
            vmm::map_page(root, addr, addr, flags::PRESENT | cache).unwrap();
        }
    }
    witnesses.extend(extra_witnesses);
    let before: Vec<_> = witnesses.iter().flat_map(|r| (0..r.pages).map(move |i| r.start + i * 4096))
        .map(|addr| (addr, vmm::walk(root, addr))).collect();
    entry_stack::protect_tables(root, stack, &writable(stack), &[], &witnesses, true).unwrap();
    entry_stack::verify_tables(root, stack).unwrap();
    for (addr, old) in before { assert_eq!(vmm::walk(root, addr), old); }
    assert!(vmm::walk(root, stack.guard).is_none());
    for i in 0..ENTRY_STACK_PAGES {
        let addr = stack.body + (i * PAGE_BYTES) as u64;
        let m = vmm::walk(root, addr).unwrap();
        assert_eq!((m.virt, m.phys, m.size), (addr, addr, 4096));
        assert_eq!(m.attrs().entry & (flags::PRESENT | flags::WRITABLE | flags::USER | flags::NXE), flags::KERNEL_RW);
        assert_eq!(m.stable_attrs(), flags::KERNEL_RW);
        assert_eq!(audit_real::cache_policy(m.attrs), WriteBack);
    }
}

#[test]
fn entry_stack_admission_rejects_nxe_missing_or_code_overlap() {
    let (root, stack, witnesses) = tables();
    assert!(entry_stack::protect_tables(root, stack, &writable(stack), &[], &witnesses, false).is_err());
    assert!(entry_stack::protect_tables(root, stack, &[], &[], &witnesses, true).is_err());
    assert!(entry_stack::protect_tables(root, stack, &writable(stack), &[stack.body_range()], &witnesses, true).is_err());
    assert!(entry_stack::protect_tables(root, stack, &writable(stack), &[], &[Range::new(stack.guard, 1)], true).is_err());
    assert!(vmm::walk(root, stack.guard).is_some()); // Admission has not edited tables.
    assert!(vmm::walk(root, stack.body).unwrap().attrs().executable());
}

#[test]
fn entry_stack_verification_rejects_every_bad_body_page() {
    let (root, stack, witnesses) = tables();
    entry_stack::protect_tables(root, stack, &writable(stack), &[], &witnesses, true).unwrap();
    for i in 0..ENTRY_STACK_PAGES {
        let addr = stack.body + (i * PAGE_BYTES) as u64;
        // Neither user instruction pages nor read-only user data may be
        // admitted as a supervisor-only writable entry-stack body.
        for attrs in [flags::PRESENT, flags::PRESENT | flags::WRITABLE,
            flags::USER_RW, flags::USER_RX, flags::USER_RO, 0] {
            vmm::map_page(root, addr, addr, attrs).unwrap();
            assert!(entry_stack::verify_tables(root, stack).is_err());
        }
        vmm::map_page(root, addr, addr + 4096, flags::KERNEL_RW).unwrap();
        assert!(entry_stack::verify_tables(root, stack).is_err());
        vmm::map_page(root, addr, addr, flags::KERNEL_RW).unwrap();
        entry_stack::verify_tables(root, stack).unwrap();
    }
    vmm::map_page(root, stack.guard, stack.guard, flags::KERNEL_RW).unwrap();
    assert!(entry_stack::verify_tables(root, stack).is_err());
}

#[test]
fn entry_stack_protection_refuses_missing_or_huge_body_leaf() {
    let (root, stack, witnesses) = tables();
    vmm::unmap_page(root, stack.body + 31 * 4096).unwrap();
    assert!(entry_stack::protect_tables(root, stack, &writable(stack), &[], &witnesses, true).is_err());
    assert!(vmm::walk(root, stack.guard).is_some());
    // Replace the real PDE by a huge leaf, using the actual table indices.
    let (root, stack, witnesses) = tables();
    unsafe {
        let pdpt = vmm::entry_addr(vmm::read_entry(root, vmm::pml4_index(stack.body)));
        let pd = vmm::entry_addr(vmm::read_entry(pdpt, vmm::pdpt_index(stack.body)));
        (pd as *mut u64).add(vmm::pd_index(stack.body)).write_volatile(
            (stack.guard & !0x1f_ffff) | flags::PRESENT | flags::WRITABLE | flags::HUGE);
    }
    assert!(entry_stack::protect_tables(root, stack, &writable(stack), &[], &witnesses, true).is_err());
}

#[test]
fn entry_stack_requires_split_and_readonly_enforcement_success() {
    let complete = vmm::ProtectOutcome { pages: 32, skipped: 0, failed: 0 };
    let mut report = EnforcementReport { ran: true, verified: true, split: complete, readonly: complete, ..EnforcementReport::default() };
    assert!(report.ok());
    assert!(unpack(pack(&report)).ok());
    for bad in [vmm::ProtectOutcome::default(),
        vmm::ProtectOutcome { pages: 32, skipped: 1, failed: 0 },
        vmm::ProtectOutcome { pages: 32, skipped: 0, failed: 1 }] {
        report.readonly = bad; assert!(!report.ok()); assert!(!unpack(pack(&report)).ok()); report.readonly = complete;
        report.split = bad; assert!(!report.ok()); assert!(!unpack(pack(&report)).ok()); report.split = complete;
    }
    report.ran = false; assert!(!report.ok()); report.ran = true;
    report.verified = false; assert!(!report.ok());
}

#[test]
fn entry_return_epilogue_refuses_every_post_ebs_return() {
    // Interpret only the actual post-call instructions. This is not CPU/ABI
    // execution; unexpected assembly must fail this model, not be skipped.
    let main = include_str!("../../kernel/src/main.rs");
    let trampoline = main.split_once("\"efi_main:\",").expect("EFI trampoline label").1
        .split_once("\n);").expect("EFI assembly block end").0;
    assert_eq!(trampoline.matches("\"call {rust_entry}\",").count(), 1);
    let block = trampoline.split_once("\"call {rust_entry}\",").expect("Rust entry call").1
        .split_once("rust_entry = sym aios_rust_entry,").expect("Rust entry operand").0;
    let ops: Vec<_> = block.lines().filter_map(|line| line.trim().strip_prefix('"'))
        .map(|line| line.split('"').next().unwrap()).collect();
    assert!(!entry_stack::AIOS_EBS_COMMITTED.load(core::sync::atomic::Ordering::SeqCst));
    // Pre-EBS, immediate return, later pre-relocation return, impossible tail return.
    for committed in [false, true, true, true] {
        let saved_rsp = 0x1234_5678u64;
        let mut rsp = 0x40_0000 + CALL_OFFSET as u64;
        let mut read_old = false;
        let mut returned = false;
        let mut halted = false;
        let mut pc = 0;
        while pc < ops.len() {
            match ops[pc] {
                "cmp byte ptr [rip + {phase}], 0" => {},
                "jne 2f" if committed => {
                    pc = ops.iter().position(|op| *op == "2:").unwrap(); continue;
                }
                "jne 2f" => {},
                "mov rsp, qword ptr [rip + {region} + {saved}]" => { rsp = saved_rsp; read_old = true; },
                "ret" => { returned = true; break; },
                "2:" | "3:" | "cli" => {},
                "hlt" => { halted = true; break; },
                other => panic!("unexpected epilogue instruction: {other}"),
            }
            pc += 1;
        }
        if committed { assert!(halted && !returned && !read_old); }
        else { assert!(returned && read_old && !halted); assert_eq!(rsp, saved_rsp); }
        // The epilogue has no instruction writing RAX, so Status is preserved.
        assert!(!ops.iter().any(|op| op.contains("rax")));
    }
}
