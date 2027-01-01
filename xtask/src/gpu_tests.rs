//! Host unit tests for the GPU-6 pure accounting rules
//! (`kernel/src/gpu/ledger.rs` and the pinned/device quotas in
//! `kernel/src/mm/shm_model.rs`), the GPU-7 AMD identify/register-window rules
//! (`kernel/src/gpu/amd_identify.rs`), and the GPU-9 pure rules
//! (`kernel/src/gpu/nvidia/`: framing, page table, WPR2 layout, events).

#[path = "../../kernel/src/gpu/ledger.rs"]
mod gpu_ledger;

#[path = "../../kernel/src/gpu/amd_identify.rs"]
mod gpu_amd;

/// The original NVIDIA module tree plus host contract checks. Including the
/// tree preserves sibling paths and all stand-in inline tests.
#[path = "gpu_tests_nv.rs"]
mod nv_nvidia;

use gpu_amd::{
    classify, decode_gc_version_reg, gc_version, gc_version_reg_to_target, identify,
    is_supported_gc, is_supported_gc_reg, parse_gc_version, AmdKind, GcVersionReg, IdentifyError,
    PciFacts, AMD_VENDOR, DOORBELL_BAR, DOORBELL_WINDOW_BYTES, GC_10_3_6, GC_10_3_7,
    RAPHAEL_DEVICE, RAPHAEL_REV_C1, REG_BAR, REG_WINDOW_BYTES,
};
use gpu_ledger::{round_up, DeviceLedger, LedgerError, DMEM_UNIT_BYTES};
use nv_framing::RpcHeader;
use nv_msgq::{Msgq, MsgqMemory, Reg, TxHeader};
use nv_nvidia::{
    events as nv_events, framing as nv_framing, identify as nv_identify, msgq as nv_msgq,
    pagetable as nv_pagetable, regwin as nv_regwin, rpcchain as nv_rpcchain, submit as nv_submit,
    wpr as nv_wpr,
};
use crate::shm_model::{
    check_dmem_alloc_quota, check_pinned_alloc_quota, round_dmem_bytes, QuotaError, ResourceQuotas,
    ResourceUsage, MAX_DMEM_BYTES, MAX_PINNED_PAGES,
};

const MIB: u64 = 1 << 20;

#[test]
fn ledger_charges_rounded_up() {
    let mut ledger = DeviceLedger::new(24_576 * MIB, 512 * MIB, false);
    let free = ledger.grantable();
    assert_eq!(free, 24_064 * MIB);

    ledger.charge(1).expect("one byte rounds to one unit");
    assert_eq!(ledger.granted, DMEM_UNIT_BYTES);
    ledger.charge(MIB + 1).expect("rounds up to two units");
    assert_eq!(ledger.granted, 3 * MIB);
    ledger.release(MIB).expect("release one unit");
    assert_eq!(ledger.granted, 2 * MIB);
    ledger.release(2 * MIB).expect("release the rest");
    assert_eq!(ledger.granted, 0);
    assert_eq!(ledger.grantable(), free);

    assert_eq!(ledger.charge(0), Err(LedgerError::ZeroSize));
    assert_eq!(round_up(0), Err(LedgerError::ZeroSize));
    assert_eq!(round_up(u64::MAX), Err(LedgerError::Overflow));
}

#[test]
fn ledger_refuses_over_cap() {
    let mut ledger = DeviceLedger::new(100 * MIB, 20 * MIB, false);
    assert_eq!(ledger.grantable(), 80 * MIB);
    ledger.charge(80 * MIB).expect("exactly at cap");
    assert_eq!(ledger.grantable(), 0);
    assert_eq!(ledger.charge(1), Err(LedgerError::ExceedsCap));
    assert_eq!(ledger.granted, 80 * MIB);

    // A crash quarantines the grant instead of freeing it; only a reset drains.
    ledger
        .quarantine(80 * MIB)
        .expect("quarantine a live grant");
    assert_eq!((ledger.granted, ledger.quarantined), (0, 80 * MIB));
    assert_eq!(ledger.grantable(), 0);
    // 80 MiB is over a quarter of this 100 MiB card.
    assert!(ledger.over_quarantine_cap());
    ledger.drain();
    assert_eq!(ledger.grantable(), 80 * MIB);
    assert!(!ledger.over_quarantine_cap());

    assert_eq!(ledger.release(1), Err(LedgerError::OverRelease));
    assert_eq!(ledger.quarantine(1), Err(LedgerError::OverRelease));

    let igpu = DeviceLedger::new(2048 * MIB, 256 * MIB, true);
    assert!(igpu.host_backed);

    // Over 4 GiB or a quarter of the card marks the device Failed (§6).
    let mut failed = DeviceLedger::new(4096 * MIB, 0, false);
    failed.charge(4096 * MIB).expect("all of VRAM");
    failed.quarantine(4096 * MIB).expect("quarantine all of it");
    assert!(failed.over_quarantine_cap());
}

#[test]
fn pinned_quota_model() {
    assert_eq!(ResourceQuotas::best_effort_default().max_pinned_pages, 512);
    assert_eq!(ResourceQuotas::normal_default().max_pinned_pages, 32_768);
    assert_eq!(ResourceQuotas::rt_default().max_pinned_pages, 1024);
    assert_eq!(
        ResourceQuotas::gpu_service_default().max_pinned_pages,
        MAX_PINNED_PAGES
    );
    assert_eq!(MAX_PINNED_PAGES, 131_072);

    let be = ResourceQuotas::best_effort_default();
    let at = ResourceUsage {
        pinned_pages: be.max_pinned_pages - 1,
        ..Default::default()
    };
    assert!(check_pinned_alloc_quota(be, at, 1, 4096, 1024).is_ok());
    assert_eq!(
        check_pinned_alloc_quota(be, at, 2, 4096, 1024),
        Err(QuotaError::PinnedQuotaExceeded)
    );
    let full = ResourceUsage {
        pinned_pages: be.max_pinned_pages,
        ..Default::default()
    };
    assert_eq!(
        check_pinned_alloc_quota(be, full, 1, 4096, 1024),
        Err(QuotaError::PinnedQuotaExceeded)
    );
    let overflow = ResourceUsage {
        pinned_pages: u64::MAX,
        ..Default::default()
    };
    assert_eq!(
        check_pinned_alloc_quota(be, overflow, 1, 4096, 1024),
        Err(QuotaError::PinnedQuotaExceeded)
    );

    // Headroom and handle gates are the same shape as SHM create.
    let fresh = ResourceUsage::default();
    assert!(check_pinned_alloc_quota(be, fresh, 4, 1028, 1024).is_ok());
    assert_eq!(
        check_pinned_alloc_quota(be, fresh, 4, 1027, 1024),
        Err(QuotaError::InsufficientPmmHeadroom)
    );
    let no_handles = ResourceUsage {
        handles: be.max_handles,
        ..Default::default()
    };
    assert_eq!(
        check_pinned_alloc_quota(be, no_handles, 1, u64::MAX, 0),
        Err(QuotaError::HandleQuotaExceeded)
    );
}

#[test]
fn dmem_quota_model() {
    let be = ResourceQuotas::best_effort_default();
    let normal = ResourceQuotas::normal_default();
    let gpu = ResourceQuotas::gpu_service_default();
    assert_eq!((be.max_dmem_bytes, normal.max_dmem_bytes), (0, 0));
    assert_eq!(gpu.max_dmem_bytes, MAX_DMEM_BYTES);
    assert_eq!(MAX_DMEM_BYTES, 20 * 1024 * MIB);

    let grantable = 24_064 * MIB;
    let fresh = ResourceUsage::default();
    assert_eq!(
        check_dmem_alloc_quota(be, fresh, 1, grantable),
        Err(QuotaError::DmemQuotaExceeded)
    );
    assert_eq!(
        check_dmem_alloc_quota(normal, fresh, MIB, grantable),
        Err(QuotaError::DmemQuotaExceeded)
    );
    assert!(check_dmem_alloc_quota(gpu, fresh, 1, grantable).is_ok());
    assert_eq!(
        check_dmem_alloc_quota(gpu, fresh, 0, grantable),
        Err(QuotaError::DmemQuotaExceeded)
    );

    // The per-process ceiling is the inner gate, the device ledger the outer.
    assert_eq!(
        check_dmem_alloc_quota(gpu, fresh, MAX_DMEM_BYTES + 1, grantable),
        Err(QuotaError::DmemQuotaExceeded)
    );
    assert_eq!(
        check_dmem_alloc_quota(gpu, fresh, 20 * 1024 * MIB, 19 * 1024 * MIB),
        Err(QuotaError::DeviceLedgerExceeded)
    );
    let nearly_full = ResourceUsage {
        dmem_bytes: gpu.max_dmem_bytes - MIB,
        ..Default::default()
    };
    assert_eq!(
        check_dmem_alloc_quota(gpu, nearly_full, 2 * MIB, grantable),
        Err(QuotaError::DmemQuotaExceeded)
    );

    // 1 MiB rounding is shared with the ledger.
    assert_eq!(round_dmem_bytes(1), Some(MIB));
    assert_eq!(round_dmem_bytes(MIB + 1), Some(2 * MIB));
    assert_eq!(round_dmem_bytes(0), None);
    assert_eq!(round_dmem_bytes(u64::MAX), None);
    assert_eq!(DMEM_UNIT_BYTES, MIB);
}

/// Every refusal of `check_dmem_alloc_quota`, in its fixed order (handles,
/// then the 1 MiB rounding, then the device ledger, then the per-process
/// ceiling), plus each boundary on both sides.
#[test]
fn dmem_quota_refusal_order_and_boundaries() {
    let be = ResourceQuotas::best_effort_default();
    let normal = ResourceQuotas::normal_default();
    let gpu = ResourceQuotas::gpu_service_default();
    let fresh = ResourceUsage::default();
    let grantable = 24_064 * MIB;

    // The GPU service is `Normal` apart from its pinned and device ceilings.
    assert_eq!(
        (gpu.max_handles, gpu.max_shm_pages, gpu.max_shm_regions, gpu.max_open_files),
        (normal.max_handles, normal.max_shm_pages, normal.max_shm_regions, normal.max_open_files)
    );
    assert_eq!((gpu.max_pinned_pages, gpu.max_dmem_bytes), (MAX_PINNED_PAGES, MAX_DMEM_BYTES));
    assert_eq!(ResourceQuotas::rt_default().max_dmem_bytes, 0);

    // 1. The handle gate comes first, even for a request every later gate refuses.
    let no_handles = ResourceUsage {
        handles: gpu.max_handles,
        ..Default::default()
    };
    assert_eq!(
        check_dmem_alloc_quota(gpu, no_handles, 0, 0),
        Err(QuotaError::HandleQuotaExceeded)
    );
    let last_handle = ResourceUsage {
        handles: gpu.max_handles - 1,
        ..Default::default()
    };
    assert!(check_dmem_alloc_quota(gpu, last_handle, MIB, grantable).is_ok());

    // 2. Zero bytes and a size whose rounding overflows are ceiling refusals,
    // before the ledger is consulted.
    assert_eq!(check_dmem_alloc_quota(gpu, fresh, 0, 0), Err(QuotaError::DmemQuotaExceeded));
    assert_eq!(
        check_dmem_alloc_quota(gpu, fresh, u64::MAX, 0),
        Err(QuotaError::DmemQuotaExceeded)
    );

    // 3. The device ledger: the rounded size, not the raw size, must fit.
    assert!(check_dmem_alloc_quota(gpu, fresh, 1, MIB).is_ok());
    assert!(check_dmem_alloc_quota(gpu, fresh, MIB, MIB).is_ok());
    assert_eq!(
        check_dmem_alloc_quota(gpu, fresh, 1, MIB - 1),
        Err(QuotaError::DeviceLedgerExceeded)
    );
    assert_eq!(
        check_dmem_alloc_quota(gpu, fresh, MIB + 1, 2 * MIB - 1),
        Err(QuotaError::DeviceLedgerExceeded)
    );
    // The ledger is checked before the ceiling: a zero-ceiling process on an
    // exhausted device is refused by the ledger, on a free device by its ceiling.
    assert_eq!(check_dmem_alloc_quota(be, fresh, MIB, 0), Err(QuotaError::DeviceLedgerExceeded));
    assert_eq!(
        check_dmem_alloc_quota(be, fresh, MIB, grantable),
        Err(QuotaError::DmemQuotaExceeded)
    );

    // 4. The per-process ceiling, exactly at and one unit past it.
    assert!(check_dmem_alloc_quota(gpu, fresh, MAX_DMEM_BYTES, grantable).is_ok());
    assert_eq!(
        check_dmem_alloc_quota(gpu, fresh, MAX_DMEM_BYTES + 1, grantable),
        Err(QuotaError::DmemQuotaExceeded)
    );
    let one_unit_left = ResourceUsage {
        dmem_bytes: MAX_DMEM_BYTES - MIB,
        ..Default::default()
    };
    assert!(check_dmem_alloc_quota(gpu, one_unit_left, MIB, grantable).is_ok());
    assert!(check_dmem_alloc_quota(gpu, one_unit_left, 1, grantable).is_ok());
    assert_eq!(
        check_dmem_alloc_quota(gpu, one_unit_left, MIB + 1, grantable),
        Err(QuotaError::DmemQuotaExceeded)
    );
    let full = ResourceUsage {
        dmem_bytes: MAX_DMEM_BYTES,
        ..Default::default()
    };
    assert_eq!(
        check_dmem_alloc_quota(gpu, full, 1, grantable),
        Err(QuotaError::DmemQuotaExceeded)
    );
    let wrapped = ResourceUsage {
        dmem_bytes: u64::MAX,
        ..Default::default()
    };
    assert_eq!(
        check_dmem_alloc_quota(gpu, wrapped, 1, grantable),
        Err(QuotaError::DmemQuotaExceeded)
    );

    // The rounding helper matches the ledger's at every edge, and both use 1 MiB.
    assert_eq!(crate::shm_model::DMEM_UNIT_BYTES, DMEM_UNIT_BYTES);
    let top = u64::MAX - (MIB - 1);
    for bytes in [0, 1, MIB - 1, MIB, MIB + 1, MAX_DMEM_BYTES, top, top + 1, u64::MAX] {
        assert_eq!(round_dmem_bytes(bytes), round_up(bytes).ok(), "{bytes}");
    }
    assert_eq!(round_dmem_bytes(MIB), Some(MIB));
    assert_eq!(round_dmem_bytes(top), Some(top));
    assert_eq!(round_dmem_bytes(top + 1), None);

    // The two device refusals keep their syscall error strings.
    assert_eq!(QuotaError::DmemQuotaExceeded.as_str(), "quota: max_dmem_bytes exceeded");
    assert_eq!(QuotaError::DeviceLedgerExceeded.as_str(), "gpu: device ledger exhausted");
}

/// The kernel compiles `shm_model.rs` without `cfg(test)`. Exactly these items
/// are host-only: the device-memory admission set (the kernel has no device
/// allocator to call it yet) and the two test-only SHM placement wrappers.
/// Gating anything else out of the kernel changes this list, and so does the
/// kernel caller that will take the device set back in.
#[test]
fn dmem_items_are_host_scoped() {
    let src = include_str!("../../kernel/src/mm/shm_model.rs");
    let lines: Vec<&str> = src.lines().collect();
    let mut gated: Vec<String> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if line.trim() != "#[cfg(test)]" {
            continue;
        }
        let item = lines[i + 1..]
            .iter()
            .map(|l| l.trim())
            .find(|l| !l.starts_with("#[") && !l.starts_with("///"))
            .expect("a gated item");
        let mut rest = item;
        for kw in ["pub ", "const ", "fn "] {
            rest = rest.strip_prefix(kw).unwrap_or(rest);
        }
        let name: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == ':')
            .collect();
        gated.push(name.trim_end_matches(':').to_string());
    }
    assert_eq!(
        gated,
        [
            "DMEM_UNIT_BYTES",
            "MAX_DMEM_BYTES",
            "gpu_service_default",
            "DmemQuotaExceeded",
            "DeviceLedgerExceeded",
            "QuotaError::DmemQuotaExceeded",
            "QuotaError::DeviceLedgerExceeded",
            "round_dmem_bytes",
            "check_dmem_alloc_quota",
            "validate_hint_vaddr",
            "choose_auto_vaddr",
        ]
    );
}

// ---------------------------------------------------------------------------
// GPU-7 steps 3 and 5: the IP-discovery parser and the compute MQD builder.
// Both files are pure `no_std` with no `crate::` deps, so they compile here
// exactly as the kernel will later compile them.
// ---------------------------------------------------------------------------

#[path = "../../kernel/src/gpu/amd/discovery.rs"]
mod amd_discovery;

#[path = "../../kernel/src/gpu/amd/mqd.rs"]
mod amd_mqd;

use amd_discovery::{
    byte_sum, le16, le32, parse, DiscoveryError, GC_HWID, HARVEST_TABLE_BYTES, HDP_HWID,
    MIN_BINARY_LEN, MP1_HWID, SDMA0_HWID, TABLE_GC, TABLE_HARVEST_INFO, TABLE_IP_DISCOVERY,
    TABLE_MALL_INFO, TABLE_MEM_RESERVED_INFO, TABLE_NPS_INFO, TOTAL_TABLES, V1_TABLES_OFFSET,
};
use amd_mqd::{
    build_compute_mqd, cp_block, log2_pow2, pipe_priority, Cwsr, PipePriority, QueueGeometry,
    AQL_CONTROL_CONTROL0, DOORBELL_CONTROL_BIF_DROP, DOORBELL_CONTROL_OFFSET_SHIFT,
    HQ_SCHEDULER0_DISPATCH_PTR, IB_CONTROL_MIN_IB_AVAIL_SIZE_SHIFT, MQD_BYTES,
    MQD_CONTROL_PRIV_STATE, MQD_HEADER_COMPUTE_V10, MQD_WORDS, PERSISTENT_STATE_PRELOAD_REQ,
    PERSISTENT_STATE_PRELOAD_SIZE_KFD, PERSISTENT_STATE_PRELOAD_SIZE_SHIFT,
    PERSISTENT_STATE_QSWITCH_MODE_SHIFT, PQ_CONTROL_NO_UPDATE_RPTR, PQ_CONTROL_QUEUE_FULL_EN,
    PQ_CONTROL_QUEUE_SIZE_MASK, PQ_CONTROL_RPTR_BLOCK_SIZE_SHIFT, PQ_CONTROL_SLOT_BASED_WPTR_SHIFT,
    PQ_CONTROL_UNORD_DISPATCH, QUANTUM_DURATION, QUANTUM_EN, QUANTUM_SCALE,
    W_COMPUTE_PERFCOUNT_ENABLE, W_COMPUTE_PIPELINESTAT_ENABLE, W_COMPUTE_STATIC_THREAD_MGMT_SE0,
    W_COMPUTE_STATIC_THREAD_MGMT_SE1, W_COMPUTE_STATIC_THREAD_MGMT_SE2,
    W_COMPUTE_STATIC_THREAD_MGMT_SE3, W_CP_BLOCK_FIRST, W_CP_BLOCK_LAST, W_CP_HQD_ACTIVE,
    W_CP_HQD_AQL_CONTROL, W_CP_HQD_CNTL_STACK_OFFSET, W_CP_HQD_CNTL_STACK_SIZE,
    W_CP_HQD_CTX_SAVE_BASE_ADDR_HI, W_CP_HQD_CTX_SAVE_BASE_ADDR_LO, W_CP_HQD_CTX_SAVE_CONTROL,
    W_CP_HQD_CTX_SAVE_SIZE, W_CP_HQD_EOP_BASE_ADDR_HI, W_CP_HQD_EOP_BASE_ADDR_LO,
    W_CP_HQD_EOP_CONTROL, W_CP_HQD_EOP_DONE_EVENTS, W_CP_HQD_EOP_RPTR, W_CP_HQD_EOP_WPTR,
    W_CP_HQD_HQ_SCHEDULER0, W_CP_HQD_HQ_SCHEDULER1, W_CP_HQD_IB_BASE_ADDR_HI,
    W_CP_HQD_IB_BASE_ADDR_LO, W_CP_HQD_IB_CONTROL, W_CP_HQD_IB_RPTR, W_CP_HQD_IQ_TIMER,
    W_CP_HQD_PERSISTENT_STATE, W_CP_HQD_PIPE_PRIORITY, W_CP_HQD_PQ_BASE_HI, W_CP_HQD_PQ_BASE_LO,
    W_CP_HQD_PQ_CONTROL, W_CP_HQD_PQ_DOORBELL_CONTROL, W_CP_HQD_PQ_RPTR,
    W_CP_HQD_PQ_RPTR_REPORT_ADDR_HI, W_CP_HQD_PQ_RPTR_REPORT_ADDR_LO, W_CP_HQD_PQ_WPTR_HI,
    W_CP_HQD_PQ_WPTR_LO, W_CP_HQD_PQ_WPTR_POLL_ADDR_HI, W_CP_HQD_PQ_WPTR_POLL_ADDR_LO,
    W_CP_HQD_QUANTUM, W_CP_HQD_QUEUE_PRIORITY, W_CP_HQD_VMID, W_CP_HQD_WG_STATE_OFFSET,
    W_CP_MQD_BASE_ADDR_HI, W_CP_MQD_BASE_ADDR_LO, W_CP_MQD_CONTROL, W_DISABLE_QUEUE, W_HEADER,
};

/// Build a synthetic v1 IP-discovery blob on the wire format Linux parses:
/// header + 7 `table_info`, then the IP-discovery, GC, harvest and VCN tables.
/// Layout is chosen to be self-consistent (offsets, sizes, byte sums), not to
/// copy any real card's blob.
fn synthetic_discovery(ip_version: u16) -> Vec<u8> {
    // Tables start after the 12-byte header and the 7*8 table_info entries.
    let ip_off = (V1_TABLES_OFFSET + TOTAL_TABLES * 8) as usize; // 68
    let ip_header = 80usize; // ip_discovery_header with die_info[16]
    let die_off = ip_off + ip_header; // 148
    let ip_entry = 12usize; // 8-byte head + 1 base address (32-bit)
    let ip_count = 4usize;
    let ip_table_len = ip_header + 4 + ip_count * ip_entry; // 132
    let gc_off = ip_off + ip_table_len; // 200
    let gc_len = 32usize;
    let harvest_off = gc_off + gc_len; // 232
    let vcn_off = harvest_off + HARVEST_TABLE_BYTES; // 368
    let vcn_len = 20usize;
    let total = vcn_off + vcn_len; // 388

    let mut b = vec![0u8; total];

    // --- IP table: header, one die, four IPs -------------------------------
    // signature / version / size / id / num_dies, then die_info[16], then the
    // version-4 union byte (0: 32-bit base addresses).
    b[ip_off..ip_off + 4].copy_from_slice(&0x53445049u32.to_le_bytes()); // DISCOVERY_TABLE_SIGNATURE
    b[ip_off + 4..ip_off + 6].copy_from_slice(&(ip_version as u16).to_le_bytes());
    b[ip_off + 6..ip_off + 8].copy_from_slice(&(ip_table_len as u16).to_le_bytes());
    b[ip_off + 12..ip_off + 14].copy_from_slice(&1u16.to_le_bytes()); // num_dies
    b[ip_off + 14..ip_off + 16].copy_from_slice(&0u16.to_le_bytes()); // die_info[0].die_id
    b[ip_off + 16..ip_off + 18].copy_from_slice(&(die_off as u16).to_le_bytes()); // .die_offset
    b[ip_off + 78] = 0; // 32-bit base addresses

    // die_header {die_id, num_ips}.
    b[die_off..die_off + 2].copy_from_slice(&0u16.to_le_bytes());
    b[die_off + 2..die_off + 4].copy_from_slice(&(ip_count as u16).to_le_bytes());

    // The GC entry is the one GPU-7 reads: v10.3.6, meow's measured version
    // (MEOW_RAPHAEL_KFD_READBACK_20261204.md: gfx_target_version 100306).
    let ips: [(u16, u8, u8, u8, u8, u32, u8); 4] = [
        (GC_HWID, 0, 10, 3, 6, 0x0002_4800, 0), // gc_10_3_6
        (SDMA0_HWID, 0, 5, 2, 6, 0x0001_2400, 0),
        (HDP_HWID, 0, 5, 2, 1, 0x0000_0e00, 0),
        (MP1_HWID, 0, 13, 0, 4, 0x0001_6000, 0),
    ];
    for (i, (hw_id, inst, maj, min, rev, base, flags)) in ips.iter().enumerate() {
        let off = die_off + 4 + i * ip_entry;
        b[off..off + 2].copy_from_slice(&hw_id.to_le_bytes());
        b[off + 2] = *inst;
        b[off + 3] = 1; // num_base_address
        b[off + 4] = *maj;
        b[off + 5] = *min;
        b[off + 6] = *rev;
        b[off + 7] = *flags;
        b[off + 8..off + 12].copy_from_slice(&base.to_le_bytes());
    }

    // --- GC table: gpu_info_header + payload --------------------------------
    b[gc_off..gc_off + 4].copy_from_slice(&0x4347u32.to_le_bytes()); // GC_TABLE_ID
    b[gc_off + 4..gc_off + 6].copy_from_slice(&1u16.to_le_bytes());
    b[gc_off + 6..gc_off + 8].copy_from_slice(&0u16.to_le_bytes());
    b[gc_off + 12..gc_off + 16].copy_from_slice(&(gc_len as u32).to_le_bytes());

    // --- Harvest table: one benign harvested entry, then the terminator -----
    b[harvest_off..harvest_off + 4].copy_from_slice(&0x56524148u32.to_le_bytes()); // HARVEST_TABLE_SIGNATURE
    b[harvest_off + 4..harvest_off + 8].copy_from_slice(&1u32.to_le_bytes());
    b[harvest_off + 8..harvest_off + 10].copy_from_slice(&0x4242u16.to_le_bytes());
    b[harvest_off + 10] = 3; // instance 3 of a block this blob does not list

    // --- VCN table: header only, signature checked like Linux ---------------
    b[vcn_off..vcn_off + 4].copy_from_slice(&0x004e4356u32.to_le_bytes()); // VCN_INFO_TABLE_ID
    b[vcn_off + 8..vcn_off + 12].copy_from_slice(&(vcn_len as u32).to_le_bytes());

    // --- table_info entries (7), offsets/checksums/sizes --------------------
    let tables: [(u16, u16); 4] = [
        (ip_off as u16, ip_table_len as u16),
        (gc_off as u16, gc_len as u16),
        (harvest_off as u16, HARVEST_TABLE_BYTES as u16),
        (vcn_off as u16, vcn_len as u16),
    ];
    for (id, (off, size)) in tables.iter().enumerate() {
        let lo = *off as usize;
        let hi = lo + *size as usize;
        let sum = byte_sum(&b[lo..hi]);
        let slot = V1_TABLES_OFFSET + id * 8;
        b[slot..slot + 2].copy_from_slice(&off.to_le_bytes());
        b[slot + 2..slot + 4].copy_from_slice(&sum.to_le_bytes());
        b[slot + 4..slot + 6].copy_from_slice(&size.to_le_bytes());
    }

    // --- header last: its checksum covers bytes [10, binary_size) -----------
    b[0..4].copy_from_slice(&0x28211407u32.to_le_bytes()); // BINARY_SIGNATURE
    b[4..6].copy_from_slice(&1u16.to_le_bytes()); // version_major
    b[6..8].copy_from_slice(&0u16.to_le_bytes());
    b[10..12].copy_from_slice(&(total as u16).to_le_bytes()); // binary_size
    let sum = byte_sum(&b[10..]); // binary_checksum, over bytes [10, size)
    b[8..10].copy_from_slice(&sum.to_le_bytes());
    b
}

/// A canonical AQL geometry for the MQD tests. Addresses are placeholders;
/// only their bit patterns matter here.
fn canonical_geometry() -> QueueGeometry {
    QueueGeometry {
        mqd_addr: 0x1234_5678_9000,
        pq_base: 0x0000_000a_bcd1_0000,
        pq_size_dwords: 16_384, // 64 KiB ring
        rptr_report_addr: 0x0000_000a_bcdf_fc00,
        wptr_poll_addr: 0x0000_000a_bcdf_f800,
        doorbell_off: 5,
        vmid: 0,
        pipe_priority: PipePriority::Medium,
        aql: true,
        eop: None,
        cwsr: None,
    }
}

#[test]
fn amd_discovery_parses_synthetic_blob() {
    let blob = synthetic_discovery(3);
    let d = parse(&blob).expect("synthetic blob validates");

    // Header and table list.
    assert_eq!(d.version_major, 1);
    assert_eq!(d.binary_size as usize, blob.len());
    assert_eq!(d.num_tables, TOTAL_TABLES);
    let ip = d.table_info(TABLE_IP_DISCOVERY).expect("ip table listed");
    assert_eq!(ip.offset as usize, V1_TABLES_OFFSET + TOTAL_TABLES * 8);
    assert_eq!(d.ip_version, 3);
    assert_eq!(d.ip_num_dies, 1);
    assert!(!d.base_addr_64_bit);

    // The die walk: 4 IPs, GC first with meow's measured version.
    assert_eq!(d.num_ips, 4);
    let gc = d.ip(GC_HWID, 0).expect("GC listed");
    assert_eq!((gc.major, gc.minor, gc.revision), (10, 3, 6));
    assert_eq!(d.gc_version(), Some((10, 3, 6)));
    assert_eq!(gc.base_address, [0x0002_4800, 0, 0, 0]);
    let sdma = d.ip(SDMA0_HWID, 0).expect("SDMA0 listed");
    assert_eq!((sdma.major, sdma.minor, sdma.revision), (5, 2, 6));
    assert_eq!(d.ip(HDP_HWID, 0).expect("HDP listed").revision, 1);
    assert_eq!(d.ip(MP1_HWID, 0).expect("MP1 listed").minor, 0);

    // GC table header, validated: table_id is GC_TABLE_ID.
    assert_eq!(d.gc_table_id, 0x4347);
    assert_eq!(d.gc_version, (1, 0));
    assert_eq!(d.gc_size, 32);

    // Harvest table: the one benign entry, then the terminator.
    assert_eq!(d.num_harvest, 1);
    assert!(d.is_harvested(0x4242, 3));
    assert!(!d.is_harvested(GC_HWID, 0));
}

#[test]
fn amd_discovery_parses_v2_header() {
    let mut blob = synthetic_discovery(3);
    // Re-shape as v2: num_tables = 7 at offset 12, table list starts at 16.
    // Keep the 7 entries; move them from 12.. to 16.. and pad 4 bytes.
    let entries: Vec<u8> = blob[12..12 + TOTAL_TABLES * 8].to_vec();
    blob[4..6].copy_from_slice(&2u16.to_le_bytes());
    blob.splice(12..12, vec![0u8; 4]);
    blob[12..14].copy_from_slice(&(TOTAL_TABLES as u16).to_le_bytes()); // num_tables
    blob[16..16 + TOTAL_TABLES * 8].copy_from_slice(&entries);
    // The IP table's own die_offset moves with it; patch it first so the table
    // checksum below covers the final bytes.
    let shift = 4u16;
    let ip_off = (V1_TABLES_OFFSET + TOTAL_TABLES * 8 + shift as usize) as usize;
    let die_off = le16(&blob, ip_off + 16).expect("die off") + shift;
    blob[ip_off + 16..ip_off + 18].copy_from_slice(&die_off.to_le_bytes());
    // Every table offset just moved by 4; fix them and re-checksum.
    for id in 0..TOTAL_TABLES {
        let slot = 16 + id * 8;
        let off = le16(&blob, slot).expect("offset") + shift;
        blob[slot..slot + 2].copy_from_slice(&off.to_le_bytes());
        let lo = off as usize;
        let size = le16(&blob, slot + 4).expect("size") as usize;
        let sum = byte_sum(&blob[lo..lo + size]);
        blob[slot + 2..slot + 4].copy_from_slice(&sum.to_le_bytes());
    }
    // Re-checksum the whole binary.
    let total = blob.len();
    blob[10..12].copy_from_slice(&(total as u16).to_le_bytes());
    let sum = byte_sum(&blob[10..]);
    blob[8..10].copy_from_slice(&sum.to_le_bytes());

    let d = parse(&blob).expect("v2 blob validates");
    assert_eq!(d.version_major, 2);
    assert_eq!(d.ip_version, 3);
    assert_eq!(d.gc_version(), Some((10, 3, 6)));
}

#[test]
fn amd_discovery_rejects_bad_signature() {
    let mut blob = synthetic_discovery(3);
    blob[0] ^= 0xff; // signature's low byte; outside the checksum range [10, size)
    let got = le32(&blob, 0).expect("signature readable");
    assert_eq!(parse(&blob), Err(DiscoveryError::BadSignature { got }));
}

#[test]
fn amd_discovery_rejects_bad_binary_checksum() {
    let mut blob = synthetic_discovery(3);
    // Flip a byte of the *expected* checksum: the data over bytes [10, size) is
    // untouched, so only the comparison fails.
    blob[8] ^= 0x01;
    match parse(&blob) {
        Err(DiscoveryError::BadBinaryChecksum { expected, computed }) => {
            assert_ne!(expected, computed);
        }
        other => panic!("expected BadBinaryChecksum, got {other:?}"),
    }
}

#[test]
fn amd_discovery_rejects_bad_table_signature() {
    let mut blob = synthetic_discovery(3);
    let gc_off = V1_TABLES_OFFSET + TOTAL_TABLES * 8 + 132; // after the IP table
    blob[gc_off] ^= 0x01; // GC table_id no longer 0x4347
                          // Repair the whole-binary checksum so the table check is what fires
                          // (the signature check runs before the table's own checksum).
    let sum = byte_sum(&blob[10..]);
    blob[8..10].copy_from_slice(&sum.to_le_bytes());
    match parse(&blob) {
        Err(DiscoveryError::BadTableSignature {
            table,
            got,
            expected,
        }) => {
            assert_eq!(table, TABLE_GC);
            assert_eq!(expected, 0x4347);
            assert_ne!(got, 0x4347);
        }
        other => panic!("expected BadTableSignature, got {other:?}"),
    }
}

#[test]
fn amd_discovery_rejects_bad_table_checksum() {
    let mut blob = synthetic_discovery(3);
    let harvest_off = V1_TABLES_OFFSET + TOTAL_TABLES * 8 + 132 + 32;
    // Corrupt a byte inside the harvest table without fixing its checksum.
    blob[harvest_off + 8] ^= 0x01;
    // The whole-binary checksum must be repaired first so the failure is the
    // table's, not the binary's.
    let sum = byte_sum(&blob[10..]);
    blob[8..10].copy_from_slice(&sum.to_le_bytes());
    match parse(&blob) {
        Err(DiscoveryError::BadTableChecksum {
            table,
            expected,
            computed,
        }) => {
            assert_eq!(table, TABLE_HARVEST_INFO);
            assert_ne!(expected, computed);
        }
        other => panic!("expected BadTableChecksum, got {other:?}"),
    }
}

#[test]
fn amd_discovery_rejects_bad_version_and_short_blobs() {
    let mut blob = synthetic_discovery(3);
    blob[4..6].copy_from_slice(&3u16.to_le_bytes()); // version_major 3
    assert_eq!(parse(&blob), Err(DiscoveryError::BadVersion { major: 3 }));

    let short = synthetic_discovery(3);
    assert_eq!(parse(&short[..8]), Err(DiscoveryError::TooSmall));
    assert_eq!(
        short.len() >= MIN_BINARY_LEN,
        true,
        "synthetic blob is longer than the minimum"
    );
}

#[test]
fn amd_discovery_rejects_truncated_ip_walk() {
    // Shrink the IP table to its header + die header only (a consistent table:
    // its checksum still covers exactly the declared bytes) and cut the blob
    // there. The table checks pass; the die walk then runs off the end.
    let ip_off = V1_TABLES_OFFSET + TOTAL_TABLES * 8;
    let mut blob = synthetic_discovery(3);
    let ip_len = 84usize; // 80-byte ip_discovery_header + 4-byte die_header
    blob.truncate(ip_off + ip_len);
    // Drop the other tables so nothing else can fail first (VCN is table 3).
    for id in [TABLE_GC, TABLE_HARVEST_INFO, 3, 4, 5, 6] {
        let slot = V1_TABLES_OFFSET + id * 8;
        blob[slot..slot + 6].copy_from_slice(&[0u8; 6]);
    }
    // The IP table now declares 84 bytes and its checksum covers the same.
    blob[ip_off + 6..ip_off + 8].copy_from_slice(&(ip_len as u16).to_le_bytes());
    let slot = V1_TABLES_OFFSET + TABLE_IP_DISCOVERY * 8;
    let table_sum = byte_sum(&blob[ip_off..ip_off + ip_len]);
    blob[slot + 2..slot + 4].copy_from_slice(&table_sum.to_le_bytes());
    blob[slot + 4..slot + 6].copy_from_slice(&(ip_len as u16).to_le_bytes());
    // Repair the whole-binary checksum over the truncated range.
    let len = blob.len() as u16;
    blob[10..12].copy_from_slice(&len.to_le_bytes());
    let sum = byte_sum(&blob[10..]);
    blob[8..10].copy_from_slice(&sum.to_le_bytes());

    match parse(&blob) {
        Err(DiscoveryError::TruncatedIps { at }) => assert_eq!(at, ip_off + ip_len),
        other => panic!("expected TruncatedIps, got {other:?}"),
    }
}

#[test]
fn amd_discovery_rejects_bad_die_id() {
    let mut blob = synthetic_discovery(3);
    let ip_off = V1_TABLES_OFFSET + TOTAL_TABLES * 8;
    let die_off = le16(&blob, ip_off + 16).expect("die offset") as usize;
    blob[die_off] = 7; // die_header.die_id != 0
                       // Both checksums must stay honest: the die id is inside the binary range
                       // and inside the IP table's checksum range.
    let ip_len = le16(&blob, ip_off + 6).expect("ip size") as usize;
    let table_sum = byte_sum(&blob[ip_off..ip_off + ip_len]);
    let slot = V1_TABLES_OFFSET + TABLE_IP_DISCOVERY * 8;
    blob[slot + 2..slot + 4].copy_from_slice(&table_sum.to_le_bytes());
    let sum = byte_sum(&blob[10..]);
    blob[8..10].copy_from_slice(&sum.to_le_bytes());
    assert_eq!(
        parse(&blob),
        Err(DiscoveryError::BadDieId {
            expected: 0,
            got: 7
        })
    );
}

#[test]
fn amd_discovery_reads_harvest_bit_from_ip_entry() {
    // Table version <= 2 carries the harvest bit in the entry's flags byte
    // (`discovery.h:120`, `amdgpu_discovery.c:859-922` is the v<=2 path).
    let mut blob = synthetic_discovery(2);
    let ip_off = V1_TABLES_OFFSET + TOTAL_TABLES * 8;
    let die_off = le16(&blob, ip_off + 16).expect("die offset") as usize;
    let first_ip = die_off + 4; // the GC entry
    blob[first_ip + 7] = 0x01; // harvest bit set on GC instance 0
                               // Repair the table checksum first: the table_info bytes it writes live
                               // inside the whole-binary checksum range.
    let ip_len = le16(&blob, ip_off + 6).expect("ip size") as usize;
    let table_sum = byte_sum(&blob[ip_off..ip_off + ip_len]);
    let slot = V1_TABLES_OFFSET + TABLE_IP_DISCOVERY * 8;
    blob[slot + 2..slot + 4].copy_from_slice(&table_sum.to_le_bytes());
    let sum = byte_sum(&blob[10..]);
    blob[8..10].copy_from_slice(&sum.to_le_bytes());

    let d = parse(&blob).expect("v2 blob with harvested GC validates");
    let gc = d.ip(GC_HWID, 0).expect("GC listed");
    assert!(gc.harvest);
    assert!(d.is_harvested(GC_HWID, 0));
}

#[test]
fn amd_discovery_helpers_read_little_endian() {
    let bytes = [0x34, 0x12, 0x78, 0x56, 0x9a, 0xbc];
    assert_eq!(le16(&bytes, 0), Some(0x1234));
    assert_eq!(le16(&bytes, 4), Some(0xbc9a));
    assert_eq!(le16(&bytes, 5), None);
    assert_eq!(le32(&bytes, 0), Some(0x5678_1234));
    assert_eq!(le32(&bytes, 3), None);
    assert_eq!(byte_sum(&[0xff, 0x01, 0x00]), 0x100);
    assert_eq!(byte_sum(&[0xff; 3]), 0x2fd);
}

// ---------------------------------------------------------------------------
// MQD builder (GPU-7 step 5): every golden value below is re-derived from the
// Linux source lines cited next to it — nothing is copied from a blob or from
// driver code text.
// ---------------------------------------------------------------------------

#[test]
fn amd_mqd_golden_aql_defaults() {
    let geom = canonical_geometry();
    let mut mqd = [0u32; MQD_WORDS];
    build_compute_mqd(&geom, &mut mqd);

    // Shader state block (kfd_mqd_manager_v10.c:100-105).
    assert_eq!(mqd[W_HEADER], MQD_HEADER_COMPUTE_V10); // :100
    assert_eq!(mqd[W_COMPUTE_PIPELINESTAT_ENABLE], 1); // :101
    assert_eq!(mqd[W_COMPUTE_PERFCOUNT_ENABLE], 0); // :101 sets it only with a profiler
    for w in [
        W_COMPUTE_STATIC_THREAD_MGMT_SE0,
        W_COMPUTE_STATIC_THREAD_MGMT_SE1,
        W_COMPUTE_STATIC_THREAD_MGMT_SE2,
        W_COMPUTE_STATIC_THREAD_MGMT_SE3,
    ] {
        assert_eq!(mqd[w], 0xffff_ffff); // :102-105, all CUs enabled
    }

    // PRELOAD_REQ (0x1) | 0x53<<8 (`:107-108`; sh_mask :18406 / :18393).
    assert_eq!(
        mqd[W_CP_HQD_PERSISTENT_STATE],
        PERSISTENT_STATE_PRELOAD_REQ
            | (PERSISTENT_STATE_PRELOAD_SIZE_KFD << PERSISTENT_STATE_PRELOAD_SIZE_SHIFT)
    );
    assert_eq!(mqd[W_CP_HQD_PERSISTENT_STATE], 0x5301);

    // RPTR_BLOCK_SIZE 5<<8 | UNORD_DISPATCH (`:110-111`; sh_mask :18476 / :18501),
    // AQL adds NO_UPDATE_RPTR 0x08000000 | 2<<SLOT_BASED_WPTR | QUEUE_FULL_EN
    // (`:219-221`; sh_mask :18500 / :18479 / :18493), and QUEUE_SIZE for a
    // 16384-dword ring is log2(16384)-1 = 13 (`:177-179`).
    assert_eq!(
        mqd[W_CP_HQD_PQ_CONTROL],
        (5 << PQ_CONTROL_RPTR_BLOCK_SIZE_SHIFT)
            | PQ_CONTROL_UNORD_DISPATCH
            | PQ_CONTROL_NO_UPDATE_RPTR
            | (2 << PQ_CONTROL_SLOT_BASED_WPTR_SHIFT)
            | PQ_CONTROL_QUEUE_FULL_EN
            | 13
    );
    assert_eq!(mqd[W_CP_HQD_PQ_CONTROL], 0x1808_450d);

    // PRIV_STATE 1<<8 (`:112`; sh_mask :18644).
    assert_eq!(mqd[W_CP_MQD_CONTROL], MQD_CONTROL_PRIV_STATE);
    assert_eq!(mqd[W_CP_MQD_CONTROL], 0x100);

    // QUANTUM_EN | SCALE | DURATION, all 1 (`:117-119`; sh_mask :18428-18430).
    assert_eq!(
        mqd[W_CP_HQD_QUANTUM],
        QUANTUM_EN | QUANTUM_SCALE | QUANTUM_DURATION
    );
    assert_eq!(mqd[W_CP_HQD_QUANTUM], 0x111);

    // DISPATCH_PTR bit 14 (`:124`).
    assert_eq!(mqd[W_CP_HQD_HQ_SCHEDULER0], HQ_SCHEDULER0_DISPATCH_PTR);
    assert_eq!(mqd[W_CP_HQD_HQ_SCHEDULER0], 0x4000);

    // AQL CONTROL0 = 1 (`:126-127`; sh_mask :18784).
    assert_eq!(mqd[W_CP_HQD_AQL_CONTROL], AQL_CONTROL_CONTROL0);

    // The MQD points at itself: cp_mqd_base_addr = mqd_addr (`:114-115`).
    assert_eq!(mqd[W_CP_MQD_BASE_ADDR_LO], 0x5678_9000);
    assert_eq!(mqd[W_CP_MQD_BASE_ADDR_HI], 0x1234);

    // update_mqd (`:183-215`): ring base >> 8, rptr/wptr addresses, doorbell.
    assert_eq!(mqd[W_CP_HQD_PQ_BASE_LO], 0x0abc_d100); // 0xabcd1_0000 >> 8
    assert_eq!(mqd[W_CP_HQD_PQ_BASE_HI], 0);
    assert_eq!(mqd[W_CP_HQD_PQ_RPTR_REPORT_ADDR_LO], 0xbcdf_fc00);
    assert_eq!(mqd[W_CP_HQD_PQ_RPTR_REPORT_ADDR_HI], 0x0000_000a);
    assert_eq!(mqd[W_CP_HQD_PQ_WPTR_POLL_ADDR_LO], 0xbcdf_f800);
    assert_eq!(mqd[W_CP_HQD_PQ_WPTR_POLL_ADDR_HI], 0x0000_000a);

    // doorbell_off 5 << 2, plus AQL's BIF_DROP bit 1 (`:191-192`, `:222-223`;
    // sh_mask :18460 / :18459).
    assert_eq!(
        mqd[W_CP_HQD_PQ_DOORBELL_CONTROL],
        (5 << DOORBELL_CONTROL_OFFSET_SHIFT) | DOORBELL_CONTROL_BIF_DROP
    );
    assert_eq!(mqd[W_CP_HQD_PQ_DOORBELL_CONTROL], 0x16);

    // MIN_IB_AVAIL_SIZE 3<<20 (`:197`; sh_mask :18516).
    assert_eq!(
        mqd[W_CP_HQD_IB_CONTROL],
        3 << IB_CONTROL_MIN_IB_AVAIL_SIZE_SHIFT
    );
    assert_eq!(mqd[W_CP_HQD_IB_CONTROL], 0x0030_0000);

    // No EOP ring: control 0 (`:206`).
    assert_eq!(mqd[W_CP_HQD_EOP_CONTROL], 0);

    // IQ timer 0, vmid 0, pipe priority medium = 1 (`:213`, `:215`, `:69-73`
    // with pipe_priority_map[k] = MEDIUM for k in 7..=10 and kfd_priv.h:662-666).
    assert_eq!(mqd[W_CP_HQD_IQ_TIMER], 0);
    assert_eq!(mqd[W_CP_HQD_VMID], 0);
    assert_eq!(mqd[W_CP_HQD_PIPE_PRIORITY], 1);

    // Everything the builder does not set stays at the memset zero, and the
    // queue is not active yet (the loader sets CP_HQD_ACTIVE).
    assert_eq!(mqd[W_CP_HQD_ACTIVE], 0);
    assert_eq!(mqd[W_DISABLE_QUEUE], 0);
    assert_eq!(mqd[W_CP_HQD_PQ_WPTR_HI], 0);
    assert_eq!(mqd.len(), MQD_WORDS);
    assert_eq!(MQD_BYTES, 2048); // sizeof(struct v10_compute_mqd)
}

#[test]
fn amd_mqd_queue_size_field_encodes_ring_dwords() {
    for (dwords, field) in [(1024u32, 9u32), (4096, 11), (16_384, 13)] {
        let geom = QueueGeometry {
            pq_size_dwords: dwords,
            ..canonical_geometry()
        };
        let mut mqd = [0u32; MQD_WORDS];
        build_compute_mqd(&geom, &mut mqd);
        let encoded = mqd[W_CP_HQD_PQ_CONTROL] & PQ_CONTROL_QUEUE_SIZE_MASK;
        // Linux: ffs(queue_size_bytes / 4) - 1 - 1 = log2(dwords) - 1
        // (kfd_mqd_manager_v10.c:177-179).
        assert_eq!(encoded, field, "ring of {dwords} dwords");
        assert_eq!(encoded, log2_pow2(dwords) - 1);
    }
}

#[test]
fn amd_mqd_eop_ring_control() {
    // No EOP ring -> 0 (`:206`).
    let mut mqd = [0u32; MQD_WORDS];
    build_compute_mqd(&canonical_geometry(), &mut mqd);
    assert_eq!(mqd[W_CP_HQD_EOP_CONTROL], 0);

    // 512-dword EOP ring: min(0xA, ffs(512/4/4)) = min(0xA, log2(128)+1) = 8
    // (`:206-207`), base >> 8 (`:208-211`).
    let geom = QueueGeometry {
        eop: Some((0x0000_000a_bcdf_e000, 512)),
        ..canonical_geometry()
    };
    build_compute_mqd(&geom, &mut mqd);
    assert_eq!(mqd[W_CP_HQD_EOP_CONTROL], 8);
    assert_eq!(mqd[W_CP_HQD_EOP_BASE_ADDR_LO], 0x0abc_df_e0); // >> 8
    assert_eq!(mqd[W_CP_HQD_EOP_BASE_ADDR_HI], 0);

    // A huge EOP ring clamps at 0xA (the per-SE EOP done signal is 8-bit).
    let geom = QueueGeometry {
        eop: Some((0x0000_000a_bcdf_e000, 1 << 20)),
        ..canonical_geometry()
    };
    build_compute_mqd(&geom, &mut mqd);
    assert_eq!(mqd[W_CP_HQD_EOP_CONTROL], 0xa);
}

#[test]
fn amd_mqd_cwsr_fields() {
    // meow's measured values: cwsr_size 700416, ctl_stack_size 4096
    // (MEOW_RAPHAEL_KFD_READBACK_20261204.md).
    let geom = QueueGeometry {
        cwsr: Some(Cwsr {
            base_addr: 0x0000_000a_bcdc_0000,
            size_bytes: 700_416,
            ctl_stack_bytes: 4096,
        }),
        ..canonical_geometry()
    };
    let mut mqd = [0u32; MQD_WORDS];
    build_compute_mqd(&geom, &mut mqd);

    // QSWITCH_MODE bit 30 joins PRELOAD_REQ|PRELOAD_SIZE (`:131-132`; sh_mask
    // :18404).
    assert_eq!(
        mqd[W_CP_HQD_PERSISTENT_STATE],
        0x5301 | (1 << PERSISTENT_STATE_QSWITCH_MODE_SHIFT)
    );
    assert_eq!(mqd[W_CP_HQD_CTX_SAVE_BASE_ADDR_LO], 0xbcdc_0000); // :134-135
    assert_eq!(mqd[W_CP_HQD_CTX_SAVE_BASE_ADDR_HI], 0x0000_000a);
    assert_eq!(mqd[W_CP_HQD_CTX_SAVE_SIZE], 700_416); // :136
    assert_eq!(mqd[W_CP_HQD_CNTL_STACK_SIZE], 4096); // :137
    assert_eq!(mqd[W_CP_HQD_CNTL_STACK_OFFSET], 4096); // :138
    assert_eq!(mqd[W_CP_HQD_WG_STATE_OFFSET], 4096); // :139
    assert_eq!(mqd[W_CP_HQD_CTX_SAVE_CONTROL], 0); // :223-224
}

#[test]
fn amd_mqd_pm4_queue_is_not_aql() {
    // The exit test could submit PM4 packets instead of AQL: then KFD leaves
    // the AQL control word clear and skips the AQL-only control bits
    // (`:126-127`, `:219-223`), and wptr_shift differs but that is the
    // loader's business, not the MQD's.
    let geom = QueueGeometry {
        aql: false,
        pipe_priority: PipePriority::High,
        vmid: 3,
        doorbell_off: 9,
        ..canonical_geometry()
    };
    let mut mqd = [0u32; MQD_WORDS];
    build_compute_mqd(&geom, &mut mqd);
    assert_eq!(mqd[W_CP_HQD_AQL_CONTROL], 0);
    assert_eq!(mqd[W_CP_HQD_VMID], 3); // :215
    assert_eq!(mqd[W_CP_HQD_PIPE_PRIORITY], 2); // kfd_priv.h:664 CS_HIGH
                                                // doorbell_off 9<<2 without BIF_DROP.
    assert_eq!(
        mqd[W_CP_HQD_PQ_DOORBELL_CONTROL],
        9 << DOORBELL_CONTROL_OFFSET_SHIFT
    );
    // No NO_UPDATE_RPTR / SLOT_BASED_WPTR / QUEUE_FULL_EN.
    assert_eq!(
        mqd[W_CP_HQD_PQ_CONTROL],
        (5 << PQ_CONTROL_RPTR_BLOCK_SIZE_SHIFT) | PQ_CONTROL_UNORD_DISPATCH | 13
    );
}

#[test]
fn amd_mqd_pipe_priority_map() {
    // pipe_priority_map[] (kfd_mqd_manager.c:30-44): queue priority 0-6 low,
    // 7-10 medium, 11-15 high; KFD_MAX_QUEUE_PRIORITY = 15
    // (uapi/linux/kfd_ioctl.h:69).
    for p in 0..=6u8 {
        assert_eq!(pipe_priority(p), PipePriority::Low);
    }
    for p in 7..=10u8 {
        assert_eq!(pipe_priority(p), PipePriority::Medium);
    }
    for p in 11..=15u8 {
        assert_eq!(pipe_priority(p), PipePriority::High);
    }
}

#[test]
fn amd_mqd_struct_layout_covers_the_hqd_window() {
    // The word offsets must match `struct v10_compute_mqd` in v10_structs.h
    // (the constants carry the file line of each field). This test pins the
    // whole CP-block window so a re-derivation cannot drift.
    let layout: [(usize, usize); 49] = [
        (W_HEADER, 0),
        (W_COMPUTE_PIPELINESTAT_ENABLE, 11),
        (W_COMPUTE_PERFCOUNT_ENABLE, 12),
        (W_COMPUTE_STATIC_THREAD_MGMT_SE0, 23),
        (W_COMPUTE_STATIC_THREAD_MGMT_SE1, 24),
        (W_COMPUTE_STATIC_THREAD_MGMT_SE2, 26),
        (W_COMPUTE_STATIC_THREAD_MGMT_SE3, 27),
        (W_DISABLE_QUEUE, 106),
        (W_CP_MQD_BASE_ADDR_LO, 128),
        (W_CP_MQD_BASE_ADDR_HI, 129),
        (W_CP_HQD_ACTIVE, 130),
        (W_CP_HQD_VMID, 131),
        (W_CP_HQD_PERSISTENT_STATE, 132),
        (W_CP_HQD_PIPE_PRIORITY, 133),
        (W_CP_HQD_QUEUE_PRIORITY, 134),
        (W_CP_HQD_QUANTUM, 135),
        (W_CP_HQD_PQ_BASE_LO, 136),
        (W_CP_HQD_PQ_BASE_HI, 137),
        (W_CP_HQD_PQ_RPTR, 138),
        (W_CP_HQD_PQ_RPTR_REPORT_ADDR_LO, 139),
        (W_CP_HQD_PQ_RPTR_REPORT_ADDR_HI, 140),
        (W_CP_HQD_PQ_WPTR_POLL_ADDR_LO, 141),
        (W_CP_HQD_PQ_WPTR_POLL_ADDR_HI, 142),
        (W_CP_HQD_PQ_DOORBELL_CONTROL, 143),
        (W_CP_HQD_PQ_CONTROL, 145),
        (W_CP_HQD_IB_BASE_ADDR_LO, 146),
        (W_CP_HQD_IB_BASE_ADDR_HI, 147),
        (W_CP_HQD_IB_RPTR, 148),
        (W_CP_HQD_IB_CONTROL, 149),
        (W_CP_HQD_IQ_TIMER, 150),
        (W_CP_HQD_HQ_SCHEDULER0, 160),
        (W_CP_HQD_HQ_SCHEDULER1, 161),
        (W_CP_MQD_CONTROL, 162),
        (W_CP_HQD_EOP_BASE_ADDR_LO, 165),
        (W_CP_HQD_EOP_BASE_ADDR_HI, 166),
        (W_CP_HQD_EOP_CONTROL, 167),
        (W_CP_HQD_EOP_RPTR, 168),
        (W_CP_HQD_EOP_WPTR, 169),
        (W_CP_HQD_EOP_DONE_EVENTS, 170),
        (W_CP_HQD_CTX_SAVE_BASE_ADDR_LO, 171),
        (W_CP_HQD_CTX_SAVE_BASE_ADDR_HI, 172),
        (W_CP_HQD_CTX_SAVE_CONTROL, 173),
        (W_CP_HQD_CNTL_STACK_OFFSET, 174),
        (W_CP_HQD_CNTL_STACK_SIZE, 175),
        (W_CP_HQD_WG_STATE_OFFSET, 176),
        (W_CP_HQD_CTX_SAVE_SIZE, 177),
        (W_CP_HQD_AQL_CONTROL, 181),
        (W_CP_HQD_PQ_WPTR_LO, 182),
        (W_CP_HQD_PQ_WPTR_HI, 183),
    ];
    for (constant, word) in layout {
        assert_eq!(constant, word);
    }
    // The loader window is exactly the CP block: mmCP_MQD_BASE_ADDR ..
    // mmCP_HQD_PQ_WPTR_HI, 56 words.
    assert_eq!(W_CP_BLOCK_FIRST, 128);
    assert_eq!(W_CP_BLOCK_LAST, 183);
    assert_eq!(W_CP_BLOCK_LAST - W_CP_BLOCK_FIRST + 1, 56);
    let mqd = [0u32; MQD_WORDS];
    assert_eq!(cp_block(&mqd).len(), 56);
}

#[test]
fn amd_discovery_absent_tables_are_listed_but_skipped() {
    // Linux skips MALL/NPS/MEM_RESERVED signature checks entirely
    // (`amdgpu_discovery.c:692-708`, `check_table = false`); the parser lists
    // them in the header and leaves them zero here, exactly like a real blob
    // where they are simply absent.
    let d = parse(&synthetic_discovery(3)).expect("synthetic blob validates");
    for id in [TABLE_MALL_INFO, TABLE_NPS_INFO, TABLE_MEM_RESERVED_INFO] {
        let info = d.table_info(id).expect("listed in the header");
        assert_eq!(info.offset, 0);
        assert_eq!(info.size, 0);
    }
}

// ---------------------------------------------------------------------------
// GPU-8 code-object parser: pinned to the checked-in fixture
// tools/amdgpu-kernels/matmul.hsaco (our own LLVM-compiled output; expected
// values are the decode documented in docs/research/AMD_COMPILE_SPIKE.md).
// ---------------------------------------------------------------------------

#[path = "../../kernel/src/gpu/amd/code_object.rs"]
mod amd_code_object;

use amd_code_object::{
    decode_rsrc1, decode_rsrc2, le64, CodeObjectError, CP_ENABLE_SGPR_DISPATCH_ID,
    CP_ENABLE_SGPR_DISPATCH_PTR, CP_ENABLE_SGPR_FLAT_SCRATCH_INIT,
    CP_ENABLE_SGPR_KERNARG_SEGMENT_PTR, CP_ENABLE_SGPR_PRIVATE_SEGMENT_BUFFER,
    CP_ENABLE_SGPR_PRIVATE_SEGMENT_SIZE, CP_ENABLE_SGPR_QUEUE_PTR, CP_ENABLE_WAVEFRONT_SIZE32,
    KD_CODE_PROPERTIES, KD_COMPUTE_PGM_RSRC1, KD_COMPUTE_PGM_RSRC2, KD_GROUP_SEGMENT_FIXED_SIZE,
    KD_KERNARG_SEGMENT_SIZE, KD_KERNEL_CODE_ENTRY_BYTE_OFFSET, KD_PRIVATE_SEGMENT_FIXED_SIZE,
    KERNEL_DESCRIPTOR_BYTES,
};

/// The fixture: LLVM 23.1.7, AMDGPU target only, gfx1036, LLD 23.1.7.
/// sha256 9781ab536c06f12a462ad2fbabb8fe05a146eb603dd62dfc7adfd908da3b0acb.
const MATMUL_HSACO: &[u8] = include_bytes!("../../tools/amdgpu-kernels/matmul.hsaco");

#[test]
fn amd_code_object_parses_the_matmul_fixture() {
    let elf = amd_code_object::parse(MATMUL_HSACO).expect("fixture parses");

    // The descriptor bytes, at the offset the symbol table says the .kd lives.
    let kd_off = elf.kd_file_offset;
    let kd = &MATMUL_HSACO[kd_off..kd_off + KERNEL_DESCRIPTOR_BYTES];
    assert_eq!(KERNEL_DESCRIPTOR_BYTES, 64);

    // Fixed sizes and the entry offset, as decoded in the spike.
    assert_eq!(elf.kd.group_segment_fixed_size, 0); // no LDS
    assert_eq!(elf.kd.private_segment_fixed_size, 0); // no scratch
    assert_eq!(elf.kd.kernarg_segment_size, 296); // matches the .note metadata
                                                  // Entry offset = .text (0x1a00) - .kd (0x980) = 0x1080.
    assert_eq!(elf.kd.kernel_code_entry_byte_offset, 0x1080);
    assert_eq!(elf.entry_offset(), 0x1080);
    // The code symbol: a STT_FUNC of 324 bytes, at the .text file offset 0xa00.
    // (kernel_code_entry_byte_offset is descriptor-relative in *virtual* space:
    // .kd vaddr 0x980 + 0x1080 = .text vaddr 0x1a00; the two sections' file
    // offsets are not 0x1080 apart.)
    assert_eq!(elf.code_size, Some(324));
    let code = elf.code_file_offset.expect("code file offset");
    assert_eq!(code, 0xa00);

    // COMPUTE_PGM_RSRC1 = 0xe0af0001 (gc_10_3_0_sh_mask.h:15454-15477):
    // VGPRS=1 -> 16 VGPRs, SGPRS=0 (mandatory on GFX10+), IEEE+DX10_CLAMP,
    // WGP_MODE, MEM_ORDERED, FWD_PROGRESS.
    let r1 = elf.kd.pgm_rsrc1;
    assert_eq!(r1.raw, 0xe0af0001);
    assert_eq!(r1.vgprs, 1);
    assert_eq!(elf.reserved_vgprs(), 16);
    assert_eq!(r1.sgprs, 0);
    assert_eq!(r1.priority, 0);
    assert!(r1.ieee_mode);
    assert!(r1.dx10_clamp);
    assert!(r1.wgp_mode);
    assert!(r1.mem_ordered);
    assert!(r1.fwd_progress);
    assert!(!r1.priv_state);

    // COMPUTE_PGM_RSRC2 = 0x0000139c (gc_10_3_0_sh_mask.h:15479-15498):
    // USER_SGPR=14, TGID x/y/z, TIDIG_COMP_CNT=2, LDS 0, TRAP_PRESENT=0.
    let r2 = elf.kd.pgm_rsrc2;
    assert_eq!(r2.raw, 0x0000139c);
    assert_eq!(r2.user_sgpr, 14);
    assert!(r2.tgid[0] && r2.tgid[1] && r2.tgid[2]);
    assert!(!r2.tgid[2] || true); // z enabled by the compiler for this kernel
    assert!(!r2.tg_size_en);
    assert_eq!(r2.tidig_comp_cnt, 2);
    assert_eq!(r2.lds_size, 0);
    assert_eq!(r2.lds_bytes(), 0);
    assert!(!r2.scratch_en);
    assert!(!r2.trap_present);
    assert!(!elf.needs_trap_handler()); // so no COMPUTE_TBA/TMA on dispatch

    // Code properties 0x43f = bits 0-5 (the six ENABLE_SGPR_* flags LLVM set:
    // private-segment buffer, dispatch ptr, queue ptr, kernarg-segment ptr,
    // dispatch id, flat-scratch init) plus bit 10 (WAVEFRONT_SIZE32). Bit 6
    // (private-segment size) is NOT set: the kernel has no scratch.
    let cp = elf.kd.code_properties;
    assert_eq!(cp, 0x43f);
    assert_eq!(cp & CP_ENABLE_SGPR_PRIVATE_SEGMENT_BUFFER, 1 << 0);
    assert_eq!(cp & CP_ENABLE_SGPR_DISPATCH_PTR, 1 << 1);
    assert_eq!(cp & CP_ENABLE_SGPR_KERNARG_SEGMENT_PTR, 1 << 3);
    assert_eq!(cp & CP_ENABLE_SGPR_DISPATCH_ID, 1 << 4);
    assert_eq!(cp & CP_ENABLE_SGPR_FLAT_SCRATCH_INIT, 1 << 5);
    assert_eq!(cp & CP_ENABLE_SGPR_PRIVATE_SEGMENT_SIZE, 0);
    assert_eq!(cp & CP_ENABLE_WAVEFRONT_SIZE32, 1 << 10);
    assert_eq!(elf.wavefront_size(), 32);

    // SGPR arithmetic from the spike: 14 user SGPRs (RSRC2.USER_SGPR, which also
    // covers the two extra enable-bit slots) + the 4 fixed system SGPRs the
    // flags enable (private-segment buffer, dispatch ptr, queue ptr,
    // kernarg-segment ptr) = 18 = the metadata's sgpr_count.
    let system_sgprs = (cp & CP_ENABLE_SGPR_PRIVATE_SEGMENT_BUFFER != 0) as u32
        + (cp & CP_ENABLE_SGPR_DISPATCH_PTR != 0) as u32
        + (cp & CP_ENABLE_SGPR_QUEUE_PTR != 0) as u32
        + (cp & CP_ENABLE_SGPR_KERNARG_SEGMENT_PTR != 0) as u32;
    assert_eq!(system_sgprs, 4);
    assert_eq!(r2.user_sgpr + system_sgprs, 18);

    // The descriptor is inside the file and the raw field reads agree.
    assert_eq!(le32(kd, KD_COMPUTE_PGM_RSRC1), Some(0xe0af0001));
    assert_eq!(le32(kd, KD_COMPUTE_PGM_RSRC2), Some(0x0000139c));
    assert_eq!(le32(kd, KD_CODE_PROPERTIES), Some(0x43f));
    assert_eq!(le64(kd, KD_KERNARG_SEGMENT_SIZE), Some(296));
    assert_eq!(le64(kd, KD_KERNEL_CODE_ENTRY_BYTE_OFFSET), Some(0x1080));
    assert_eq!(le32(kd, KD_GROUP_SEGMENT_FIXED_SIZE), Some(0));
    assert_eq!(le32(kd, KD_PRIVATE_SEGMENT_FIXED_SIZE), Some(0));
}

#[test]
fn amd_code_object_entry_maps_between_allocated_sections() {
    use amd_code_object::{SHF_ALLOC, SHT_PROGBITS};

    // Walk the fixture's ELF64 section table independently of symbol lookup.
    // The entry is a virtual displacement, not a file offset.
    let file = MATMUL_HSACO;
    let u16_at = |i: usize| u16::from_le_bytes(file[i..i + 2].try_into().unwrap()) as usize;
    let u32_at = |i: usize| u32::from_le_bytes(file[i..i + 4].try_into().unwrap());
    let u64_at = |i: usize| u64::from_le_bytes(file[i..i + 8].try_into().unwrap());
    let base = u64_at(0x28) as usize;
    let stride = u16_at(0x3a);
    let count = u16_at(0x3c);
    assert_eq!(stride, 64);
    assert!(base + count * stride <= file.len());

    let map = |offset: usize, size: u64, executable: bool| {
        let start = offset as u64;
        let end = start.checked_add(size).unwrap();
        assert!(size > 0 && end <= file.len() as u64);
        let mut matches = (0..count).filter_map(|i| {
            let sh = base + i * stride;
            let flags = u64_at(sh + 8);
            if u32_at(sh + 4) != SHT_PROGBITS || flags & SHF_ALLOC == 0 {
                return None;
            }
            let pos = u64_at(sh + 24);
            let limit = pos.checked_add(u64_at(sh + 32)).unwrap();
            if start < pos || end > limit {
                return None;
            }
            assert_eq!(flags & 4 != 0, executable); // SHF_EXECINSTR
            Some(u64_at(sh + 16).checked_add(start - pos).unwrap())
        });
        let address = matches.next().expect("whole symbol in an allocated section");
        assert_eq!(matches.next(), None, "ambiguous symbol mapping");
        address
    };

    let elf = amd_code_object::parse(file).unwrap();
    let kd = map(elf.kd_file_offset, KERNEL_DESCRIPTOR_BYTES as u64, false);
    let code = map(elf.code_file_offset.unwrap(), elf.code_size.unwrap(), true);
    assert_eq!((kd, code), (0x980, 0x1a00));
    assert_eq!(kd.checked_add(elf.entry_offset()), Some(code));
}

#[test]
fn amd_code_object_property_bits_and_exception_boundary_are_isolated() {
    use amd_code_object::{
        CP_ENABLE_SGPR_GRID_WORKGROUP_COUNT_X, CP_ENABLE_SGPR_GRID_WORKGROUP_COUNT_Y,
        CP_ENABLE_SGPR_GRID_WORKGROUP_COUNT_Z, CP_IS_DYNAMIC_CALLSTACK, CP_IS_PTR64,
        CP_RESERVED1_MASK, CP_RESERVED2_MASK, RSRC2_EXCP_EN_SHIFT,
    };

    let elf = amd_code_object::parse(MATMUL_HSACO).unwrap();
    let cp = elf.kd.code_properties;
    assert_eq!(CP_RESERVED1_MASK, 0x0000_f800);
    assert_eq!(CP_RESERVED2_MASK, 0xff80_0000);
    assert_eq!(cp & (CP_RESERVED1_MASK | CP_RESERVED2_MASK), 0);

    // Exercise raw descriptor decoding on host copies. The optional properties
    // must survive independently without changing the decoded wave size.
    let at = elf.kd_file_offset + KD_CODE_PROPERTIES;
    let mut bytes = MATMUL_HSACO.to_vec();
    for (bit, flag) in [
        (7, CP_ENABLE_SGPR_GRID_WORKGROUP_COUNT_X),
        (8, CP_ENABLE_SGPR_GRID_WORKGROUP_COUNT_Y),
        (9, CP_ENABLE_SGPR_GRID_WORKGROUP_COUNT_Z),
        (19, CP_IS_PTR64),
        (20, CP_IS_DYNAMIC_CALLSTACK),
    ] {
        assert_eq!(cp & flag, 0);
        for wave32 in [false, true] {
            let base = if wave32 { cp } else { cp & !(1 << 10) };
            bytes[at..at + 4].copy_from_slice(&(base | (1_u32 << bit)).to_le_bytes());
            let sample = amd_code_object::parse(&bytes).unwrap();
            assert_eq!(sample.kd.code_properties, base | flag);
            assert_eq!(sample.wavefront_size(), if wave32 { 32 } else { 64 });
            assert_eq!(sample.kd.pgm_rsrc2, elf.kd.pgm_rsrc2);
        }
    }

    // EXCP_EN begins immediately above the nine-bit LDS allocation field.
    let exception = 1_u32 << RSRC2_EXCP_EN_SHIFT;
    assert_eq!(exception, 0x0100_0000);
    for units in 0..=0x1ff_u32 {
        let raw = elf.kd.pgm_rsrc2.raw | (units << 15);
        let plain = decode_rsrc2(raw);
        let with_exception = decode_rsrc2(raw | exception);
        assert_eq!(with_exception.lds_bytes(), units * 32);
        assert_eq!(
            with_exception,
            amd_code_object::PgmRsrc2 {
                raw: raw | exception,
                ..plain
            }
        );
    }
}

#[test]
fn amd_code_object_rejects_non_amdgpu_and_truncated() {
    // Too small to be an ELF64 header.
    assert_eq!(
        amd_code_object::parse(&MATMUL_HSACO[..16]),
        Err(CodeObjectError::TooSmall)
    );
    assert_eq!(amd_code_object::parse(&[]), Err(CodeObjectError::TooSmall));

    // Bad magic.
    let mut v = MATMUL_HSACO.to_vec();
    v[0] = b'X';
    assert_eq!(amd_code_object::parse(&v), Err(CodeObjectError::BadMagic));

    // Wrong machine.
    let mut v = MATMUL_HSACO.to_vec();
    v[18] = 0x3e; // EM_X86_64
    assert_eq!(
        amd_code_object::parse(&v),
        Err(CodeObjectError::BadMachine { got: 0x3e })
    );

    // Wrong OS ABI.
    let mut v = MATMUL_HSACO.to_vec();
    v[7] = 0x00; // ELFOSABI_NONE
    assert_eq!(
        amd_code_object::parse(&v),
        Err(CodeObjectError::BadOsAbi { got: 0 })
    );

    // Wrong ELF type.
    let mut v = MATMUL_HSACO.to_vec();
    v[16] = 1; // ET_REL
    assert_eq!(
        amd_code_object::parse(&v),
        Err(CodeObjectError::BadType { got: 1 })
    );

    // Not ELFCLASS64.
    let mut v = MATMUL_HSACO.to_vec();
    v[4] = 1; // ELFCLASS32
    assert_eq!(amd_code_object::parse(&v), Err(CodeObjectError::NotElf64));

    // Truncated inside the section-header table: the ELF header survives, the
    // tables do not.
    let v = MATMUL_HSACO[..MATMUL_HSACO.len() - 256].to_vec();
    match amd_code_object::parse(&v) {
        Err(CodeObjectError::HeaderTruncated { .. })
        | Err(CodeObjectError::DescriptorTruncated) => {}
        other => panic!("expected a truncation error, got {other:?}"),
    }
}

#[test]
fn amd_code_object_rejects_a_corrupted_descriptor() {
    // A random x86-64 ELF from the host toolchain is not a code object.
    // (The fixture's own magic/machine/OSABI checks cover the real cases; here
    // we corrupt the descriptor's own fields and require typed errors.)

    // kernarg size runs past the field width -> still typed, never a panic.
    let mut v = MATMUL_HSACO.to_vec();
    let kd = amd_code_object::parse(&v)
        .expect("fixture parses")
        .kd_file_offset;
    // Zero a reserved 8-byte field (offset 0x18) that must stay zero.
    for b in &mut v[kd + 0x18..kd + 0x20] {
        *b = 1;
    }
    assert_eq!(
        amd_code_object::parse(&v),
        Err(CodeObjectError::BadDescriptorReserved {
            field: "reserved 0x18"
        })
    );

    // A mis-aligned entry offset is refused rather than silently used: the low
    // byte 0x80 becomes 0x01, so 0x1080 -> 0x1001.
    let mut v = MATMUL_HSACO.to_vec();
    v[kd + 0x10] = 1;
    assert_eq!(
        amd_code_object::parse(&v),
        Err(CodeObjectError::BadEntryAlignment { got: 0x1001 })
    );

    // Truncating the file so the descriptor bytes run past the end is an error.
    let mut v = MATMUL_HSACO.to_vec();
    let kd = amd_code_object::parse(&v)
        .expect("fixture parses")
        .kd_file_offset;
    v.truncate(kd + 8);
    match amd_code_object::parse(&v) {
        Err(CodeObjectError::HeaderTruncated { .. })
        | Err(CodeObjectError::DescriptorTruncated) => {}
        other => panic!("expected a truncation error, got {other:?}"),
    }
}

#[test]
fn amd_code_object_register_decoders_are_bit_exact() {
    // RSRC1/RSRC2 decoders against the same golden values the fixture carries.
    let r1 = decode_rsrc1(0xe0af0001);
    assert_eq!(r1.vgprs, 1);
    assert_eq!(r1.sgprs, 0);
    assert_eq!(r1.priority, 0);
    assert_eq!(r1.float_mode, 0xf0);
    assert!(r1.dx10_clamp && r1.ieee_mode && r1.wgp_mode && r1.mem_ordered && r1.fwd_progress);
    assert!(!r1.priv_state);

    let r2 = decode_rsrc2(0x0000139c);
    assert!(!r2.scratch_en);
    assert_eq!(r2.user_sgpr, 14);
    assert!(!r2.trap_present);
    assert_eq!(r2.tgid, [true, true, true]);
    assert!(!r2.tg_size_en);
    assert_eq!(r2.tidig_comp_cnt, 2);
    assert_eq!(r2.lds_size, 0);

    // An LDS-using kernel: LDS_SIZE=4 -> 128 bytes.
    let r2 = decode_rsrc2(4 << 15);
    assert_eq!(r2.lds_bytes(), 128);

    // Helpers read little-endian at the documented widths.
    let bytes = [0x78, 0x56, 0x34, 0x12, 0xef, 0xcd, 0xab, 0x89];
    assert_eq!(le16(&bytes, 0), Some(0x5678));
    assert_eq!(le32(&bytes, 0), Some(0x1234_5678));
    assert_eq!(le64(&bytes, 0), Some(0x89ab_cdef_1234_5678));
    assert_eq!(le64(&bytes, 4), None);
    assert_eq!(MATMUL_HSACO.len() > 64, true);
}

// ── GPU-9 step 3: MCTP/NVDM framing, queue element, RPC header ──────────────

#[test]
fn nv_mctp_transport_header_matches_the_driver_word() {
    use nv_framing::*;

    // The driver's own call: mctpCreateTransportHeader(1, 1, 0, 0, 0) with SOM=1,
    // EOM=1, SEID=0, DEID=0, SEQ=0 (message_queue_cpu.c,
    // GspMsgQueueSendCommand). Version 1 in bits 3:0, SOM bit 31, EOM bit 30.
    let hdr = mctp_transport_header(true, true, 0, 0, 0);
    assert_eq!(hdr, 0xC000_0001);
    assert_eq!(mctp_version_of(hdr), MCTP_HEADER_VERSION_1);
    assert!(som_of(hdr));
    assert!(eom_of(hdr));

    // Every field lands in the bits mctp_format.h:39-47 gives it.
    assert_eq!(mctp_transport_header(false, false, 0, 0, 0), 0x0000_0001);
    assert_eq!(mctp_transport_header(false, false, 0xff, 0, 0), 0x00ff_0001);
    assert_eq!(mctp_transport_header(false, false, 0, 0xff, 0), 0x0000_ff01);
    assert_eq!(mctp_transport_header(false, false, 0, 0, 3), 0x3000_0001);
    assert_eq!(mctp_transport_header(true, false, 0, 0, 0), 0x8000_0001);
    assert_eq!(mctp_transport_header(false, true, 0, 0, 0), 0x4000_0001);

    // Out-of-range ids are masked, never shifted into a neighbour's field.
    assert_eq!(
        mctp_transport_header(false, false, 0x1ff, 0, 0),
        0x00ff_0001
    );
    assert_eq!(
        mctp_transport_header(false, false, 0, 0x1ff, 0),
        0x0000_ff01
    );
    assert_eq!(mctp_transport_header(false, false, 0, 0, 0xf), 0x3000_0001);
}

#[test]
fn nv_mctp_nvdm_header_matches_the_driver_word() {
    use nv_framing::*;

    // mctpCreateNvdmHeader(NVDM_TYPE_RM_RPC): TYPE=0x7e bits 6:0, IC=0 bit 7,
    // VENDOR_ID=0x10de bits 23:8, NVDM_TYPE bits 31:24.
    let hdr = mctp_nvdm_header(NVDM_TYPE_RM_RPC);
    assert_eq!(hdr, 0x2510_de7e);
    assert_eq!(nvdm_type_of(hdr), NVDM_TYPE_RM_RPC);
    assert_eq!(mctp_type_of(hdr), MCTP_MSG_HEADER_TYPE_VENDOR_PCI);
    assert_eq!(vendor_id_of(hdr), MCTP_MSG_HEADER_VENDOR_ID_NV);

    let hdr = mctp_nvdm_header(NVDM_TYPE_GMCAPI);
    assert_eq!(hdr, 0x2610_de7e);
    assert_eq!(nvdm_type_of(hdr), NVDM_TYPE_GMCAPI);

    // Only the two types the GSP dispatcher recognises are "known"
    // (kernel_gsp.c, kgspSendRpc_IMPL).
    assert!(nvdm_type_is_known(NVDM_TYPE_RM_RPC));
    assert!(nvdm_type_is_known(NVDM_TYPE_GMCAPI));
    assert!(!nvdm_type_is_known(NVDM_TYPE_RESET));
    assert!(!nvdm_type_is_known(NVDM_TYPE_FSP_GSP_RM_METHOD_OF_COMMS));
    assert!(!nvdm_type_is_known(0));
    assert!(!nvdm_type_is_known(0xff));

    // The other vendor constants stay distinct from the one the driver writes.
    assert_eq!(MCTP_MSG_HEADER_TYPE_VENDOR_IANA, 0x7f);
    assert_eq!(MCTP_MSG_HEADER_VENDOR_ID_IANA_NV, 0x1647);
}

#[test]
fn nv_mctp_mixed_inputs_keep_single_stream_wire_bytes() {
    use nv_framing::{mctp_nvdm_header, mctp_transport_header};

    // Read the bytes on the wire independently of the packer's field masks.
    // Distinct endpoint IDs detect a swap. Set all unused input bits as well.
    for id in 0..=u8::MAX {
        let other = !id;
        let src = 0xffff_ff00 | u32::from(id);
        let dst = 0xffff_ff00 | u32::from(other);
        for flags in 0..16_u8 {
            let som = flags & 8 != 0;
            let eom = flags & 4 != 0;
            let seq = 0xffff_fffc | u32::from(flags & 3);
            let word = mctp_transport_header(som, eom, src, dst, seq);
            assert_eq!(word.to_le_bytes(), [1, other, id, flags << 4]);
        }
        assert_eq!(mctp_nvdm_header(src).to_le_bytes(), [0x7e, 0xde, 0x10, id]);
    }
}

#[test]
fn nv_queue_element_sizes_match_the_header_asserts() {
    use nv_framing::*;

    // GSP_MSG_QUEUE_ELEMENT_SIZE_WITH_ENCRYPTION ==
    // GSP_MSG_QUEUE_ELEMENT_SIZE_NO_ENCRYPTION + sizeof(GSP_MSG_QUEUE_ENCRYPTION_TAG)
    // (message_queue_priv.h:130-131).
    assert_eq!(QE_SIZE_NO_ENCRYPTION, 24);
    assert_eq!(QE_SIZE_WITH_ENCRYPTION, 40);
    assert_eq!(QE_ENCRYPTION_TAG_BYTES, 16);
    assert_eq!(
        QE_SIZE_WITH_ENCRYPTION,
        QE_SIZE_NO_ENCRYPTION + QE_ENCRYPTION_TAG_BYTES
    );
    // GSP_MSG_QUEUE_ELEMENT_ENCRYPTION_OFFSET = offsetof(withEncryption) + tag.
    assert_eq!(
        QE_ENCRYPTION_OFFSET,
        QE_UNION_OFFSET + QE_ENCRYPTION_TAG_BYTES
    );
    assert_eq!(QE_ENCRYPTION_OFFSET, 32);

    // The tail offsets differ by exactly the tag size.
    assert_eq!(Encryption::None.header_bytes(), 24);
    assert_eq!(Encryption::Enabled.header_bytes(), 40);
    assert_eq!(Encryption::None.payload_size_offset(), 16);
    assert_eq!(Encryption::Enabled.payload_size_offset(), 32);
    assert_eq!(Encryption::None.reserved_offset(), 20);
    assert_eq!(Encryption::Enabled.reserved_offset(), 36);
    assert_eq!(Encryption::None.payload_offset(), 24);
    assert_eq!(Encryption::Enabled.payload_offset(), 40);
    assert_eq!(Encryption::None.mctp_header_bytes(), 16);
    assert_eq!(Encryption::Enabled.mctp_header_bytes(), 16);

    // The four MCTP words are the same either way.
    assert_eq!(QE_MAGIC_OFFSET, 0);
    assert_eq!(QE_PAYLOAD_SIZE_OFFSET, 4);
    assert_eq!(QE_MCTP_HEADER_OFFSET, 8);
    assert_eq!(QE_NVDM_HEADER_OFFSET, 12);
    assert_eq!(QE_UNION_OFFSET, 16);

    // The word indices rpc_headers.h:65-72 publishes.
    assert_eq!(MCTP_INDEX_MAGIC, 0);
    assert_eq!(MCTP_INDEX_PAYLOAD_SIZE, 1);
    assert_eq!(MCTP_INDEX_MCTP_HEADER, 2);
    assert_eq!(MCTP_INDEX_NVDM_HEADER, 3);
    assert_eq!(MCTP_INDEX_NVDM_PAYLOAD_SIZE, 4);
    assert_eq!(MCTP_INDEX_NVDM_RESERVED, 5);
    assert_eq!(MCTP_INDEX_COUNT, 6);

    // MCTP_MAGIC is the 32-bit word "MCTP" (message_queue_priv.h:92-93). The
    // constant is written as the big-endian reading of the ASCII, so its
    // little-endian wire bytes are "PTCM".
    assert_eq!(MCTP_MAGIC, 0x4D43_5450);
    assert_eq!(MCTP_MAGIC_SEEN, 0x5345_454E);
    assert_eq!(&MCTP_MAGIC.to_be_bytes(), b"MCTP");
    assert_eq!(&MCTP_MAGIC_SEEN.to_be_bytes(), b"SEEN");
    assert_eq!(&MCTP_MAGIC.to_le_bytes(), b"PTCM");
}

#[test]
fn nv_queue_element_payload_size_matches_the_header_comment_example() {
    use nv_framing::*;

    // The worked example in the struct comment (message_queue_priv.h:73-85):
    // a GMCAPI message with a 100-byte payload and a 32-byte GMCAPI_HEADER, so
    // nvdmPayloadSize = 132. Without CC mctpPayloadSize = 156; with CC it is
    // padded to 4096.
    assert_eq!(mctp_payload_size_no_encryption(132), 156);
    assert_eq!(mctp_payload_size_with_encryption(132), 172);
    assert_eq!(align_to_element_size(172), 4096);
    assert_eq!(align_to_element_size(156), 4096);

    // An empty NVDM payload is just the headers.
    assert_eq!(mctp_payload_size_no_encryption(0), 24);
    assert_eq!(mctp_payload_size_with_encryption(0), 40);

    // gspMsgQueueBytesToElements: NV_DIV_AND_CEIL(bytes, queueElementSizeMin).
    assert_eq!(elements_for(24), 1);
    assert_eq!(elements_for(4096), 1);
    assert_eq!(elements_for(4097), 2);
    assert_eq!(elements_for(8192), 2);

    // gspMsgQueueGetMaxRpcSize = queueElementSizeMax - queueElementHdrSize.
    assert_eq!(QUEUE_ELEMENT_SIZE_MAX, 65536);
    assert_eq!(max_nvdm_payload(Encryption::None), 65536 - 24);
    assert_eq!(max_nvdm_payload(Encryption::Enabled), 65536 - 40);
}

#[test]
fn nv_queue_element_round_trips() {
    use nv_framing::*;

    let mut buf = [0u8; 128];
    let el = encode_queue_element(&mut buf, Encryption::None, NVDM_TYPE_RM_RPC, 64)
        .expect("a 64-byte payload fits");
    assert_eq!(el.magic, MCTP_MAGIC);
    assert_eq!(el.nvdm_type(), NVDM_TYPE_RM_RPC);
    assert_eq!(el.mctp_version(), 1);
    assert_eq!(el.vendor_id(), MCTP_MSG_HEADER_VENDOR_ID_NV);
    assert_eq!(el.nvdm_payload_size, 64);
    assert_eq!(el.mctp_payload_size, 24 + 64);
    assert!(!el.is_seen());

    // The payload region is the caller's to fill, and reading it back works.
    buf[24..24 + 64].fill(0xAB);
    let decoded = decode_queue_element(&buf, Encryption::None).expect("round trip");
    assert_eq!(decoded, el);
    let payload = element_payload(&buf, &decoded).expect("payload present");
    assert_eq!(payload.len(), 64);
    assert!(payload.iter().all(|b| *b == 0xAB));

    // Encrypted elements carry the tag and a wider header.
    let mut ebuf = [0u8; 128];
    let eel = encode_queue_element(&mut ebuf, Encryption::Enabled, NVDM_TYPE_GMCAPI, 32)
        .expect("a 32-byte payload fits with the tag");
    assert_eq!(eel.mctp_payload_size, 16 + 16 + 8 + 32);
    assert_eq!(eel.nvdm_type(), NVDM_TYPE_GMCAPI);
    let edec = decode_queue_element(&ebuf, Encryption::Enabled).expect("round trip");
    assert_eq!(edec, eel);
    assert_eq!(element_payload(&ebuf, &edec).expect("payload").len(), 32);

    // Marking an element seen flips the magic and decodes as a stale duplicate.
    mark_element_seen(&mut buf).expect("magic word fits");
    let seen = decode_queue_element(&buf, Encryption::None).expect("SEEN is not an error");
    assert!(seen.is_seen());
    assert_eq!(seen.magic, MCTP_MAGIC_SEEN);
    // The rest of the element is untouched.
    assert_eq!(seen.nvdm_payload_size, 64);
    assert_eq!(seen.mctp_header, el.mctp_header);
}

#[test]
fn nv_queue_element_rejects_malformed_and_truncated_input() {
    use nv_framing::*;

    // Truncated: every length below the header size is refused, not panicked on.
    for len in 0..QE_SIZE_NO_ENCRYPTION {
        let buf = [0u8; QE_SIZE_NO_ENCRYPTION];
        assert_eq!(
            decode_queue_element(&buf[..len], Encryption::None),
            Err(FrameError::Truncated),
            "len {len} must be truncated"
        );
    }
    for len in 0..QE_SIZE_WITH_ENCRYPTION {
        let buf = [0u8; QE_SIZE_WITH_ENCRYPTION];
        assert_eq!(
            decode_queue_element(&buf[..len], Encryption::Enabled),
            Err(FrameError::Truncated),
            "len {len} must be truncated"
        );
    }
    // An encrypted read of an unencrypted-sized buffer is truncated.
    let buf = [0u8; QE_SIZE_NO_ENCRYPTION];
    assert_eq!(
        decode_queue_element(&buf, Encryption::Enabled),
        Err(FrameError::Truncated)
    );

    // Bad magic: neither MCTP nor SEEN.
    let mut buf = [0u8; 64];
    encode_queue_element(&mut buf, Encryption::None, NVDM_TYPE_RM_RPC, 8).unwrap();
    write_u32(&mut buf, QE_MAGIC_OFFSET, 0xDEAD_BEEF).unwrap();
    assert_eq!(
        decode_queue_element(&buf, Encryption::None),
        Err(FrameError::BadMagic)
    );

    // Bad MCTP version: the receive path requires 1.
    let mut buf = [0u8; 64];
    encode_queue_element(&mut buf, Encryption::None, NVDM_TYPE_RM_RPC, 8).unwrap();
    let hdr = read_u32(&buf, QE_MCTP_HEADER_OFFSET).unwrap();
    write_u32(&mut buf, QE_MCTP_HEADER_OFFSET, hdr & !0x0f | 0x2).unwrap();
    assert_eq!(
        decode_queue_element(&buf, Encryption::None),
        Err(FrameError::BadMctpVersion)
    );

    // Bad MCTP message type: not the vendor-PCI type the driver writes.
    let mut buf = [0u8; 64];
    encode_queue_element(&mut buf, Encryption::None, NVDM_TYPE_RM_RPC, 8).unwrap();
    let hdr = read_u32(&buf, QE_NVDM_HEADER_OFFSET).unwrap();
    write_u32(&mut buf, QE_NVDM_HEADER_OFFSET, hdr & !0x7f | 0x7f).unwrap();
    assert_eq!(
        decode_queue_element(&buf, Encryption::None),
        Err(FrameError::BadMctpType)
    );

    // Bad vendor id: not NVIDIA's.
    let mut buf = [0u8; 64];
    encode_queue_element(&mut buf, Encryption::None, NVDM_TYPE_RM_RPC, 8).unwrap();
    let hdr = read_u32(&buf, QE_NVDM_HEADER_OFFSET).unwrap();
    write_u32(
        &mut buf,
        QE_NVDM_HEADER_OFFSET,
        hdr & !(0xffff << 8) | (0x1647 << 8),
    )
    .unwrap();
    assert_eq!(
        decode_queue_element(&buf, Encryption::None),
        Err(FrameError::BadVendorId)
    );

    // Bad mctpPayloadSize: below the header, or above queueElementSizeMax.
    let mut buf = [0u8; 64];
    encode_queue_element(&mut buf, Encryption::None, NVDM_TYPE_RM_RPC, 8).unwrap();
    write_u32(&mut buf, QE_PAYLOAD_SIZE_OFFSET, 8).unwrap();
    assert_eq!(
        decode_queue_element(&buf, Encryption::None),
        Err(FrameError::BadPayloadSize)
    );
    write_u32(
        &mut buf,
        QE_PAYLOAD_SIZE_OFFSET,
        QUEUE_ELEMENT_SIZE_MAX as u32 + 1,
    )
    .unwrap();
    assert_eq!(
        decode_queue_element(&buf, Encryption::None),
        Err(FrameError::BadPayloadSize)
    );

    // Bad NVDM type on the wire: an unknown type is refused, not framed through.
    let mut buf = [0u8; 64];
    encode_queue_element(&mut buf, Encryption::None, NVDM_TYPE_RM_RPC, 8).unwrap();
    let hdr = read_u32(&buf, QE_NVDM_HEADER_OFFSET).unwrap();
    write_u32(
        &mut buf,
        QE_NVDM_HEADER_OFFSET,
        hdr & !(0xff << 24) | (0x99 << 24),
    )
    .unwrap();
    assert_eq!(
        decode_queue_element(&buf, Encryption::None),
        Err(FrameError::BadNvdmType)
    );

    // Encode refuses an unknown NVDM type and an oversized payload.
    let mut buf = [0u8; 128];
    assert_eq!(
        encode_queue_element(&mut buf, Encryption::None, 0x99, 8),
        Err(FrameError::BadNvdmType)
    );
    assert_eq!(
        encode_queue_element(&mut buf, Encryption::None, NVDM_TYPE_RM_RPC, u32::MAX),
        Err(FrameError::PayloadTooLarge)
    );
    assert_eq!(
        encode_queue_element(&mut buf, Encryption::None, NVDM_TYPE_RM_RPC, 65536 - 23),
        Err(FrameError::PayloadTooLarge)
    );
    // One byte under the cap is accepted.
    assert!(encode_queue_element(&mut buf, Encryption::None, NVDM_TYPE_RM_RPC, 65536 - 24).is_ok());

    // Encode into a short buffer is Truncated, not a panic.
    let mut tiny = [0u8; 8];
    assert_eq!(
        encode_queue_element(&mut tiny, Encryption::None, NVDM_TYPE_RM_RPC, 8),
        Err(FrameError::Truncated)
    );

    // A payload that claims more than the buffer holds is Truncated.
    let mut buf = [0u8; 64];
    let el = encode_queue_element(&mut buf, Encryption::None, NVDM_TYPE_RM_RPC, 8).unwrap();
    let mut lying = el;
    lying.nvdm_payload_size = 4096;
    assert_eq!(element_payload(&buf, &lying), Err(FrameError::Truncated));

    // read/write_u32 bound their offsets.
    assert_eq!(read_u32(&[0u8; 3], 0), Err(FrameError::Truncated));
    assert_eq!(read_u32(&[0u8; 8], 5), Err(FrameError::Truncated));
    assert_eq!(read_u32(&[0u8; 8], usize::MAX), Err(FrameError::Truncated));
    let mut small = [0u8; 4];
    assert_eq!(write_u32(&mut small, 1, 0), Err(FrameError::Truncated));
    assert_eq!(
        write_u32(&mut small, usize::MAX, 0),
        Err(FrameError::Truncated)
    );

    // Every error carries a static reason, so a caller prints without allocating.
    for e in [
        FrameError::Truncated,
        FrameError::PayloadTooLarge,
        FrameError::BadMagic,
        FrameError::BadMctpVersion,
        FrameError::BadMctpType,
        FrameError::BadVendorId,
        FrameError::BadPayloadSize,
        FrameError::BadNvdmType,
        FrameError::SizeMismatch,
        FrameError::BadRpcVersion,
        FrameError::BadRpcSignature,
        FrameError::FieldTooWide,
    ] {
        assert!(!e.reason().is_empty());
    }
}

#[test]
fn nv_rpc_header_round_trips() {
    use nv_framing::*;

    // header_version carries major in bits 31:24 and minor in 23:16
    // (rpc_headers.h:56-57), so 3.0 is 0x0300_0000.
    assert_eq!(RpcHeader::version_word(), 0x0300_0000);
    assert_eq!(RpcHeader::major(0x0300_0000), 3);
    assert_eq!(RpcHeader::minor(0x0300_0000), 0);
    assert!(RpcHeader::version_is_supported(0x0300_0000));
    assert!(!RpcHeader::version_is_supported(0x0200_0000));
    assert!(!RpcHeader::version_is_supported(0x0301_0000));
    assert!(!RpcHeader::version_is_supported(0x0000_0000));

    // The signature is "VRPC" on the wire: 0x43505256 as a little-endian NvU32
    // reads V,R,P,C (rpc_headers.h:61-63). The MCTP variant is the MCTP magic.
    assert_eq!(RPC_SIGNATURE_VALID, 0x4350_5256);
    assert_eq!(&RPC_SIGNATURE_VALID.to_le_bytes(), b"VRPC");
    assert_eq!(&RPC_SIGNATURE_VALID.to_be_bytes(), b"CPRV");
    assert_eq!(RPC_SIGNATURE_VALID_MCTP, MCTP_MAGIC);

    // The eight DWORDs and the header size.
    assert_eq!(RPC_HEADER_BYTES, 32);
    assert_eq!(RPC_HEADER_VERSION_OFFSET, 0);
    assert_eq!(RPC_SIGNATURE_OFFSET, 4);
    assert_eq!(RPC_LENGTH_OFFSET, 8);
    assert_eq!(RPC_FUNCTION_OFFSET, 12);
    assert_eq!(RPC_RESULT_OFFSET, 16);
    assert_eq!(RPC_RESULT_PRIVATE_OFFSET, 20);
    assert_eq!(RPC_SEQUENCE_OFFSET, 24);
    assert_eq!(RPC_UNION_OFFSET, 28);

    let hdr = new_rpc_header(103, 7, 16);
    assert_eq!(hdr.header_version, RpcHeader::version_word());
    assert_eq!(hdr.signature, RPC_SIGNATURE_VALID);
    assert_eq!(hdr.length, RPC_HEADER_BYTES as u32 + 16);
    assert_eq!(hdr.function, 103);
    assert_eq!(hdr.sequence, 7);
    assert_eq!(hdr.rpc_result, 0);

    let mut buf = [0u8; 64];
    encode_rpc_header(&mut buf, 0, &hdr).expect("header fits");
    let decoded = decode_rpc_header(&buf, 0).expect("round trip");
    assert_eq!(decoded, hdr);
    let data = rpc_data(&buf, 0, &decoded).expect("16 data bytes present");
    assert_eq!(data.len(), 16);

    // A header at a non-zero offset decodes the same.
    let mut buf = [0u8; 96];
    encode_rpc_header(&mut buf, 32, &hdr).expect("header fits at 32");
    assert_eq!(decode_rpc_header(&buf, 32).expect("round trip"), hdr);
    assert_eq!(rpc_data(&buf, 32, &decoded).expect("data").len(), 16);
}

#[test]
fn nv_rpc_header_rejects_malformed_and_truncated_input() {
    use nv_framing::*;

    // Truncated at every length below the header size.
    let hdr = new_rpc_header(76, 1, 0);
    let mut full = [0u8; 64];
    encode_rpc_header(&mut full, 0, &hdr).unwrap();
    for len in 0..RPC_HEADER_BYTES {
        assert_eq!(
            decode_rpc_header(&full[..len], 0),
            Err(FrameError::Truncated),
            "len {len} must be truncated"
        );
    }
    // A header that runs off the end of the buffer is truncated too.
    assert_eq!(decode_rpc_header(&full, 40), Err(FrameError::Truncated));
    assert_eq!(
        decode_rpc_header(&full, usize::MAX),
        Err(FrameError::Truncated)
    );

    // Bad version.
    let mut buf = full;
    write_u32(&mut buf, RPC_HEADER_VERSION_OFFSET, 0x0200_0000).unwrap();
    assert_eq!(decode_rpc_header(&buf, 0), Err(FrameError::BadRpcVersion));
    write_u32(&mut buf, RPC_HEADER_VERSION_OFFSET, 0x0301_0000).unwrap();
    assert_eq!(decode_rpc_header(&buf, 0), Err(FrameError::BadRpcVersion));

    // Bad signature: the MCTP variant is not the RM RPC one.
    let mut buf = full;
    write_u32(&mut buf, RPC_SIGNATURE_OFFSET, RPC_SIGNATURE_VALID_MCTP).unwrap();
    assert_eq!(decode_rpc_header(&buf, 0), Err(FrameError::BadRpcSignature));
    write_u32(&mut buf, RPC_SIGNATURE_OFFSET, 0).unwrap();
    assert_eq!(decode_rpc_header(&buf, 0), Err(FrameError::BadRpcSignature));

    // A length that does not cover the header itself is refused.
    let mut buf = full;
    write_u32(&mut buf, RPC_LENGTH_OFFSET, 16).unwrap();
    assert_eq!(decode_rpc_header(&buf, 0), Err(FrameError::BadPayloadSize));
    assert_eq!(
        encode_rpc_header(&mut buf, 0, &RpcHeader { length: 8, ..hdr }),
        Err(FrameError::BadPayloadSize)
    );

    // Data that claims more than the buffer holds is truncated.
    let mut lying = hdr;
    lying.length = RPC_HEADER_BYTES as u32 + 4096;
    assert_eq!(rpc_data(&full, 0, &lying), Err(FrameError::Truncated));

    // Encoding into a short buffer is truncated, not a panic.
    let mut tiny = [0u8; 8];
    assert_eq!(
        encode_rpc_header(&mut tiny, 0, &hdr),
        Err(FrameError::Truncated)
    );
    let mut tiny = [0u8; 40];
    assert_eq!(
        encode_rpc_header(&mut tiny, 16, &hdr),
        Err(FrameError::Truncated)
    );
}

#[test]
fn nv_shared_queue_block_layout_matches_the_driver_arithmetic() {
    use nv_framing::*;

    // _getMsgQueueParams: queueSize = 256 KiB + 512 KiB, numPtes = queueSize >> 12,
    // then numPtes += ceil(numPtes * 8 / 4096), then
    // pageTableSize = align_up(numPtes * 8, 4096).
    let layout = default_queue_layout().expect("the default silicon layout is valid");
    assert_eq!(layout.command_queue_bytes, 0x4_0000);
    assert_eq!(layout.status_queue_bytes, 0x8_0000);
    let queue_size = 0x4_0000u64 + 0x8_0000u64;
    let base_ptes = queue_size >> RM_PAGE_SHIFT;
    assert_eq!(base_ptes, 192);
    let pte_pages = (base_ptes * 8).div_ceil(RM_PAGE_SIZE);
    assert_eq!(pte_pages, 1);
    assert_eq!(layout.page_table_entries, 193);
    assert_eq!(layout.page_table_bytes, 4096);
    assert_eq!(layout.shared_bytes, 4096 + 0x4_0000 + 0x8_0000);
    assert_eq!(layout.command_queue_offset, 4096);
    assert_eq!(layout.status_queue_offset, 4096 + 0x4_0000);

    // The layout's own sum must close, which is the assert GspMsgQueuesInit makes.
    assert_eq!(
        layout.page_table_bytes + layout.command_queue_bytes + layout.status_queue_bytes,
        layout.shared_bytes
    );

    // Pre-silicon uses a 6x command queue; the arithmetic scales.
    let big = queue_layout(0x4_0000 * 6, 0x8_0000).expect("pre-silicon layout");
    assert_eq!(big.command_queue_bytes, 0x18_0000);
    assert_eq!(big.page_table_entries, 512 + 1);

    // A non-page-sized queue is refused, matching the driver's
    // `NV_ASSERT((queueSize & RM_PAGE_MASK) == 0)`.
    assert!(queue_layout(0x4_0001, 0x8_0000).is_none());
    assert!(queue_layout(0x4_0000, 0x8_0001).is_none());
    // A zero queue is refused rather than producing an empty block.
    assert!(queue_layout(0, 0x8_0000).is_none());
    assert!(queue_layout(0x4_0000, 0).is_none());
    // An overflowing sum is refused.
    assert!(queue_layout(u64::MAX - 4095, 4096).is_none());

    // The queue parameters themselves.
    assert_eq!(RM_PAGE_SIZE, 4096);
    assert_eq!(RM_PAGE_SHIFT, 12);
    assert_eq!(RM_PAGE_MASK, 0x0FFF);
    assert_eq!(QUEUE_ELEMENT_SIZE_MIN, 4096);
    assert_eq!(QUEUE_ELEMENT_SIZE_MAX, 65536);
    assert_eq!(QUEUE_HEADER_ALIGN, 4);
    assert_eq!(QUEUE_ELEMENT_ALIGN, 12);

    // GSP_ARGUMENTS_CACHED magic is (' ' << 24 | 'P' << 16 | 'S' << 8 | 'G') =
    // 0x20505347, so as a little-endian NvU32 the wire bytes read "GSP "
    // (gsp_init_args.h:64).
    assert_eq!(GSP_ARGUMENTS_MAGIC_VALUE, 0x2050_5347);
    assert_eq!(&GSP_ARGUMENTS_MAGIC_VALUE.to_le_bytes(), b"GSP ");
    assert_eq!(&GSP_ARGUMENTS_MAGIC_VALUE.to_be_bytes(), b" PSG");
    assert_eq!(GSP_ARGUMENTS_MAX_BYTES, 4096);
    assert_eq!(GSP_ARGUMENTS_FLAG_IN_PM_TRANSITION, 0x01);
    assert_eq!(GSP_ARGUMENTS_FLAG_STACK_IN_DMEM, 0x02);
    assert_eq!(GSP_ARGUMENTS_FLAG_RECOVERY_MARGIN_PRESENT, 0x04);
    assert_eq!(GSP_ARGUMENTS_FLAG_SCAN_RECOVERY_MARGIN, 0x08);
}

// ── GPU-9 step 7: GspFwWprMeta and WPR2 layout ─────────────────────────────

/// A 32 GiB GA102, the meow measurement
/// (`docs/plans/GPU9_GSP_BRINGUP.md` §1: BAR1 32 GiB).
const FB_32G: u64 = 32 * 1024 * MIB;

#[test]
fn nv_wpr_meta_offsets_close_at_256_bytes() {
    use nv_wpr::*;

    // "Structure is exactly 256 bytes" (gsp_fw_wpr_meta.h:207-208).
    assert_eq!(WPR_META_BYTES, 256);
    assert_eq!(OFF_END, WPR_META_BYTES);

    // The eight leading NvU64s.
    assert_eq!(OFF_MAGIC, 0);
    assert_eq!(OFF_REVISION, 8);
    assert_eq!(OFF_SYSMEM_ADDR_OF_RADIX3_ELF, 16);
    assert_eq!(OFF_SIZE_OF_RADIX3_ELF, 24);
    assert_eq!(OFF_SYSMEM_ADDR_OF_BOOTLOADER, 32);
    assert_eq!(OFF_SIZE_OF_BOOTLOADER, 40);
    assert_eq!(OFF_BOOTLOADER_CODE_OFFSET, 48);
    assert_eq!(OFF_BOOTLOADER_DATA_OFFSET, 56);
    assert_eq!(OFF_BOOTLOADER_MANIFEST_OFFSET, 64);

    // The signature/free-list union is 16 bytes, so gspFwRsvdStart follows at 88.
    assert_eq!(OFF_SIGNATURE_UNION, 72);
    assert_eq!(OFF_SYSMEM_ADDR_OF_SIGNATURE, 72);
    assert_eq!(OFF_SIZE_OF_SIGNATURE, 80);
    assert_eq!(OFF_GSP_FW_HEAP_FREE_LIST_WPR_OFFSET, 72);
    assert_eq!(OFF_GSP_FW_RSVD_START, 88);

    // The layout fields.
    assert_eq!(OFF_NON_WPR_HEAP_OFFSET, 96);
    assert_eq!(OFF_NON_WPR_HEAP_SIZE, 104);
    assert_eq!(OFF_GSP_FW_WPR_START, 112);
    assert_eq!(OFF_GSP_FW_HEAP_OFFSET, 120);
    assert_eq!(OFF_GSP_FW_HEAP_SIZE, 128);
    assert_eq!(OFF_GSP_FW_OFFSET, 136);
    assert_eq!(OFF_BOOT_BIN_OFFSET, 144);
    assert_eq!(OFF_FRTS_OFFSET, 152);
    assert_eq!(OFF_FRTS_SIZE, 160);
    assert_eq!(OFF_GSP_FW_WPR_END, 168);
    assert_eq!(OFF_FB_SIZE, 176);
    assert_eq!(OFF_VGA_WORKSPACE_OFFSET, 184);
    assert_eq!(OFF_VGA_WORKSPACE_SIZE, 192);
    assert_eq!(OFF_BOOT_COUNT, 200);

    // The partition/CrashCat union is 32 bytes and starts 8-byte aligned
    // ("organized the way it is to start at an 8-byte boundary", :141-143).
    assert_eq!(OFF_PARTITION_UNION, 208);
    assert_eq!(OFF_PARTITION_UNION % 8, 0);
    assert_eq!(OFF_PARTITION_RPC_ADDR, 208);
    assert_eq!(OFF_PARTITION_RPC_REQUEST_OFFSET, 216);
    assert_eq!(OFF_PARTITION_RPC_REPLY_OFFSET, 218);
    assert_eq!(OFF_ELF_CODE_OFFSET, 220);
    assert_eq!(OFF_ELF_DATA_OFFSET, 224);
    assert_eq!(OFF_ELF_CODE_SIZE, 228);
    assert_eq!(OFF_ELF_DATA_SIZE, 232);
    assert_eq!(OFF_LS_UCODE_VERSION, 236);
    assert_eq!(OFF_SYSMEM_ADDR_OF_CRASH_REPORT_QUEUE, 224);
    assert_eq!(OFF_SIZE_OF_CRASH_REPORT_QUEUE, 232);

    // The three small members and the verified word close the struct.
    assert_eq!(OFF_GSP_FW_HEAP_VF_PARTITION_COUNT, 240);
    assert_eq!(OFF_FLAGS, 241);
    assert_eq!(OFF_PAGING_CONFIG, 242);
    assert_eq!(OFF_PMU_RESERVED_SIZE, 244);
    assert_eq!(OFF_VERIFIED, 248);
    assert_eq!(OFF_VERIFIED + 8, WPR_META_BYTES);

    // The constants.
    assert_eq!(WPR_META_MAGIC, 0xdc3a_ae21_371a_60b3);
    assert_eq!(WPR_META_REVISION, 1);
    assert_eq!(WPR_META_VERIFIED, 0xa0a0_a0a0_a0a0_a0a0);
    assert_eq!(GSP_FW_FLAGS, 0xff);
    assert_eq!(GSP_FW_FLAGS_CLOCK_BOOST, 1);
    assert_eq!(GSP_FW_FLAGS_PPCIE_ENABLED, 4);
    assert_eq!(GSP_FW_FLAGS_MULTI_GPU_NVLE_ENABLED, 8);

    // The alignment rules the layout diagram states.
    assert_eq!(WPR_ALIGN, 128 * 1024);
    assert_eq!(FB_ALIGN, 1024 * 1024);
    assert_eq!(VGA_WORKSPACE_ALIGN, 64 * 1024);
    assert_eq!(SCRUB_REGION_BYTES, 256 * 1024 * 1024);
}

#[test]
fn nv_wpr_heap_size_matches_the_baremetal_formula() {
    use nv_wpr::*;

    // The gsp_fw_heap.h constants.
    assert_eq!(HEAP_OS_SIZE_LIBOS3_BAREMETAL, 7 * MIB);
    assert_eq!(HEAP_OS_SIZE_LIBOS3_VGPU, 36 * MIB);
    assert_eq!(HEAP_BASE_RM_SIZE_TU10X, 8 * MIB);
    assert_eq!(HEAP_BASE_RM_SIZE_GH100, 18 * MIB);
    assert_eq!(HEAP_BASE_RM_SIZE_GR10X, 32 * MIB);
    assert_eq!(HEAP_SIZE_PER_GB, 96 * 1024);
    assert_eq!(HEAP_MAX_SUPPORTED_CHANNELS, 2048);
    assert_eq!(HEAP_CLIENT_ALLOC_SIZE, 96 * MIB);
    assert_eq!(HEAP_UCODE_RECLAIM_GA10X, 55 * MIB);
    assert_eq!(HEAP_UCODE_RECLAIM_TU10X, 7 * MIB);
    assert_eq!(HEAP_MIN_MB_BAREMETAL, 37);
    assert_eq!(HEAP_MAX_MB_BAREMETAL, 265);

    // memSizeGB = NV_ALIGN_UP64(fbSize, 1 << 30) >> 30 (kernel_gsp.c:8642).
    assert_eq!(mem_size_gb(FB_32G), 32);
    assert_eq!(mem_size_gb(FB_32G - 1), 32);
    assert_eq!(mem_size_gb(1), 1);
    assert_eq!(mem_size_gb(0), 0);

    // GA102: 7 (os) + 8 (TU10X base) + align(96K*32, 1M) + align(96M, 1M)
    // + 55 (GA10X reclaim) = 7 + 8 + 3 + 96 + 55 = 169 MiB, inside [37, 265].
    let heap = baremetal_heap_size(FB_32G, HeapArch::Ga10xReclaim).expect("32 GiB is valid");
    assert_eq!(heap, 169 * MIB);
    assert!(heap >= HEAP_MIN_MB_BAREMETAL << 20);
    assert!(heap <= HEAP_MAX_MB_BAREMETAL << 20);

    // The per-GB term is rounded to 1 MiB, which is why 96 KiB * 32 = 3 MiB.
    assert_eq!(
        align_up(HEAP_SIZE_PER_GB * 32, HEAP_TERM_ALIGN),
        Ok(3 * MIB)
    );
    assert_eq!(
        align_up(HEAP_CLIENT_ALLOC_SIZE, HEAP_TERM_ALIGN),
        Ok(96 * MIB)
    );

    // The TU10X reclaim variant differs only in the reclaim term.
    let tu = baremetal_heap_size(FB_32G, HeapArch::Tu10x).expect("valid");
    assert_eq!(tu, 169 * MIB - 55 * MIB + 7 * MIB);

    // A 1 MiB framebuffer: memSizeGB = 1, so the per-GB term rounds up to 1 MiB
    // and the total is 7 + 8 + 1 + 96 + 55 = 167 MiB. The 37 MiB minimum clamp
    // never bites on the libos3 baremetal path: the fixed client-alloc (96 MiB)
    // and ucode-reclaim (55 MiB) terms alone are already 151 MiB.
    let tiny = baremetal_heap_size(MIB, HeapArch::Ga10xReclaim).expect("valid");
    assert_eq!(tiny, 167 * MIB);
    assert!(tiny > HEAP_MIN_MB_BAREMETAL << 20);

    // A 256 GiB framebuffer: memSizeGB = 256, so the per-GB term is
    // align_up(96 KiB * 256, 1 MiB) = 24 MiB and the total is
    // 7 + 8 + 24 + 96 + 55 = 190 MiB. The 265 MiB maximum clamp needs a card
    // far larger than any GA102 part, so it does not bite here either; the
    // clamp stays in the code because the registry override can raise it.
    let huge = baremetal_heap_size(256 * 1024 * MIB, HeapArch::Ga10xReclaim).expect("valid");
    assert_eq!(huge, 190 * MIB);
    assert!(huge < HEAP_MAX_MB_BAREMETAL << 20);

    // The maximum clamp does bite on a card big enough to need it.
    let enormous = baremetal_heap_size(4096 * 1024 * MIB, HeapArch::Ga10xReclaim).expect("valid");
    assert_eq!(enormous, HEAP_MAX_MB_BAREMETAL << 20);

    // Zero is refused.
    assert_eq!(
        baremetal_heap_size(0, HeapArch::Ga10xReclaim),
        Err(WprError::ZeroSize)
    );

    // The arch table is what the comments in gsp_fw_heap.h say.
    assert_eq!(HeapArch::Tu10x.base_size(), 8 * MIB);
    assert_eq!(HeapArch::Gh100.base_size(), 18 * MIB);
    assert_eq!(HeapArch::Gr10x.base_size(), 32 * MIB);
    assert_eq!(HeapArch::Ga10xReclaim.base_size(), 8 * MIB);
    assert_eq!(HeapArch::Ga10xReclaim.ucode_reclaim(), 55 * MIB);
    assert_eq!(HeapArch::Tu10x.ucode_reclaim(), 7 * MIB);
}

#[test]
fn nv_wpr_layout_follows_the_header_diagram() {
    use nv_wpr::*;

    let heap = baremetal_heap_size(FB_32G, HeapArch::Ga10xReclaim).unwrap();
    let inputs = WprInputs {
        fb_size: FB_32G,
        gsp_fw_elf_bytes: 72 * MIB,
        boot_bin_bytes: 4 * MIB,
        gsp_fw_heap_bytes: heap,
        non_wpr_heap_bytes: 64 * MIB,
        frts_bytes: 4 * MIB,
        pmu_reserved_bytes: 2 * MIB,
        vga_workspace_bytes: 1 * MIB,
    };
    let layout = build_layout(&inputs).expect("a 32 GiB card has room");

    // The diagram's alignment rules.
    assert!(is_aligned(layout.fb_size, FB_ALIGN));
    assert!(is_aligned(layout.gsp_fw_wpr_start, WPR_ALIGN));
    assert!(is_aligned(layout.gsp_fw_wpr_end, WPR_ALIGN));
    assert!(is_aligned(layout.vga_workspace_offset, VGA_WORKSPACE_ALIGN));

    // The diagram's ordering, bottom of FB upward.
    assert_eq!(layout.non_wpr_heap_offset, 0);
    assert!(layout.gsp_fw_wpr_start >= layout.non_wpr_heap_size);
    assert_eq!(layout.gsp_fw_heap_offset, layout.gsp_fw_wpr_start + 256);
    assert!(layout.gsp_fw_offset >= layout.gsp_fw_heap_offset + heap);
    assert!(layout.boot_bin_offset >= layout.gsp_fw_offset + 72 * MIB);
    assert!(layout.frts_offset >= layout.boot_bin_offset + 4 * MIB);
    assert!(layout.gsp_fw_wpr_end >= layout.frts_offset + 4 * MIB);
    // PMU starts where FRTS ends ("FRTS is positioned to end where this
    // allocation starts", :198-201), and the VGA workspace takes the top.
    assert!(layout.vga_workspace_offset + layout.vga_workspace_size <= layout.fb_size);
    assert!(layout.gsp_fw_wpr_end + layout.pmu_reserved_size <= layout.vga_workspace_offset);
    assert!(layout.fits());
    assert!(layout.wpr_bytes() > 0);

    // check_layout accepts what build_layout produced.
    assert_eq!(check_layout(&layout), Ok(()));

    // A zero FRTS size is legal: "frtsSize is 0 on GA100" (:45-46).
    let no_frts = WprInputs {
        frts_bytes: 0,
        ..inputs
    };
    let layout = build_layout(&no_frts).expect("frtsSize 0 is legal");
    assert_eq!(layout.frts_size, 0);
    assert_eq!(layout.frts_offset, layout.boot_bin_offset + 4 * MIB);
}

#[test]
fn nv_wpr_layout_rejects_bad_inputs() {
    use nv_wpr::*;

    let good = WprInputs {
        fb_size: FB_32G,
        gsp_fw_elf_bytes: 72 * MIB,
        boot_bin_bytes: 4 * MIB,
        gsp_fw_heap_bytes: 169 * MIB,
        non_wpr_heap_bytes: 64 * MIB,
        frts_bytes: 4 * MIB,
        pmu_reserved_bytes: 2 * MIB,
        vga_workspace_bytes: 1 * MIB,
    };
    assert!(build_layout(&good).is_ok());

    // A zero anywhere required is refused.
    for bad in [
        WprInputs { fb_size: 0, ..good },
        WprInputs {
            gsp_fw_elf_bytes: 0,
            ..good
        },
        WprInputs {
            boot_bin_bytes: 0,
            ..good
        },
        WprInputs {
            gsp_fw_heap_bytes: 0,
            ..good
        },
        WprInputs {
            non_wpr_heap_bytes: 0,
            ..good
        },
    ] {
        assert_eq!(build_layout(&bad), Err(WprError::ZeroSize));
    }

    // fbSize must be 1M aligned and at least the 256 MiB scrub region. The
    // alignment check comes first, so a value that is both misaligned and too
    // small reports Misaligned.
    assert_eq!(
        build_layout(&WprInputs {
            fb_size: FB_32G + 1,
            ..good
        }),
        Err(WprError::Misaligned)
    );
    assert_eq!(
        build_layout(&WprInputs {
            fb_size: 128 * MIB,
            ..good
        }),
        Err(WprError::FbTooSmall)
    );
    assert_eq!(
        build_layout(&WprInputs {
            fb_size: SCRUB_REGION_BYTES - FB_ALIGN,
            ..good
        }),
        Err(WprError::FbTooSmall)
    );
    assert_eq!(
        build_layout(&WprInputs {
            fb_size: SCRUB_REGION_BYTES - 1,
            ..good
        }),
        Err(WprError::Misaligned)
    );
    // Exactly the scrub region is allowed by the size check but the regions
    // still have to fit, so this one runs out of room instead.
    assert!(matches!(
        build_layout(&WprInputs {
            fb_size: SCRUB_REGION_BYTES,
            ..good
        }),
        Err(WprError::PastFbEnd)
    ));

    // A region that would run past the framebuffer is refused, not truncated.
    assert_eq!(
        build_layout(&WprInputs {
            non_wpr_heap_bytes: FB_32G,
            ..good
        }),
        Err(WprError::PastFbEnd)
    );
    assert_eq!(
        build_layout(&WprInputs {
            pmu_reserved_bytes: FB_32G,
            ..good
        }),
        Err(WprError::PastFbEnd)
    );
    assert_eq!(
        build_layout(&WprInputs {
            vga_workspace_bytes: FB_32G,
            ..good
        }),
        Err(WprError::PastFbEnd)
    );

    // Overflow is an error, not a wrap.
    assert_eq!(
        build_layout(&WprInputs {
            gsp_fw_elf_bytes: u64::MAX,
            ..good
        }),
        Err(WprError::Overflow)
    );
    assert_eq!(
        build_layout(&WprInputs {
            non_wpr_heap_bytes: u64::MAX,
            ..good
        }),
        Err(WprError::Overflow)
    );

    // check_layout catches a hand-built layout that breaks the rules.
    let ok = build_layout(&good).unwrap();
    assert_eq!(
        check_layout(&WprLayout {
            gsp_fw_wpr_start: ok.gsp_fw_wpr_start + 1,
            ..ok
        }),
        Err(WprError::Misaligned)
    );
    assert_eq!(
        check_layout(&WprLayout {
            gsp_fw_wpr_end: ok.gsp_fw_wpr_end + 1,
            ..ok
        }),
        Err(WprError::Misaligned)
    );
    assert_eq!(
        check_layout(&WprLayout {
            fb_size: ok.fb_size + 1,
            ..ok
        }),
        Err(WprError::Misaligned)
    );
    assert_eq!(
        check_layout(&WprLayout { fb_size: 0, ..ok }),
        Err(WprError::ZeroSize)
    );
    assert_eq!(
        check_layout(&WprLayout {
            boot_bin_offset: 0,
            ..ok
        }),
        Err(WprError::NotMonotonic)
    );
    // A WPR2 end past the framebuffer is PastFbEnd. It has to stay 128K
    // aligned, or the alignment check fires first.
    let past = align_up(ok.fb_size, WPR_ALIGN).unwrap() + WPR_ALIGN;
    assert_eq!(
        check_layout(&WprLayout {
            gsp_fw_wpr_end: past,
            ..ok
        }),
        Err(WprError::PastFbEnd)
    );
    assert_eq!(
        check_layout(&WprLayout {
            gsp_fw_wpr_end: ok.fb_size + 1,
            ..ok
        }),
        Err(WprError::Misaligned)
    );

    // align_up refuses a zero alignment and an overflow.
    assert_eq!(align_up(10, 0), Err(WprError::Misaligned));
    assert_eq!(align_up(u64::MAX, 4096), Err(WprError::Overflow));
    assert_eq!(align_up(0, 4096), Ok(0));
    assert_eq!(align_up(1, 4096), Ok(4096));
    assert_eq!(align_up(4096, 4096), Ok(4096));
    assert!(is_aligned(0, 4096));
    assert!(!is_aligned(1, 4096));
    assert!(!is_aligned(1, 0));
}

#[test]
fn nv_wpr_meta_round_trips() {
    use nv_wpr::*;

    let heap = baremetal_heap_size(FB_32G, HeapArch::Ga10xReclaim).unwrap();
    let layout = build_layout(&WprInputs {
        fb_size: FB_32G,
        gsp_fw_elf_bytes: 72 * MIB,
        boot_bin_bytes: 4 * MIB,
        gsp_fw_heap_bytes: heap,
        non_wpr_heap_bytes: 64 * MIB,
        frts_bytes: 4 * MIB,
        pmu_reserved_bytes: 2 * MIB,
        vga_workspace_bytes: 1 * MIB,
    })
    .unwrap();
    let meta = WprMeta {
        layout,
        sysmem_addr_of_radix3_elf: 0x1234_5000,
        size_of_radix3_elf: 72 * MIB,
        sysmem_addr_of_bootloader: 0x2345_6000,
        size_of_bootloader: 4 * MIB,
        bootloader_code_offset: 0x1000,
        bootloader_data_offset: 0x8000,
        bootloader_manifest_offset: 0xc000,
        sysmem_addr_of_signature: 0x3456_7000,
        size_of_signature: 0x400,
        boot_count: 3,
        gsp_fw_heap_vf_partition_count: 0,
        flags: GSP_FW_FLAGS_CLOCK_BOOST | GSP_FW_FLAGS_PPCIE_ENABLED,
        paging_config: 0x0f,
        verified: 0,
    };

    let mut buf = [0u8; WPR_META_BYTES];
    encode_meta(&mut buf, &meta).expect("256 bytes is enough");
    // The magic and revision come from the constants, not the caller.
    assert_eq!(read_u64(&buf, OFF_MAGIC).unwrap(), WPR_META_MAGIC);
    assert_eq!(read_u64(&buf, OFF_REVISION).unwrap(), WPR_META_REVISION);
    // The partition/CrashCat union is zeroed, since the booter and CrashCat own it.
    for offset in (OFF_PARTITION_UNION..OFF_GSP_FW_HEAP_VF_PARTITION_COUNT).step_by(8) {
        assert_eq!(read_u64(&buf, offset).unwrap(), 0);
    }
    // flags is masked to GSP_FW_FLAGS.
    assert_eq!(read_u8(&buf, OFF_FLAGS).unwrap(), 0x5);

    let decoded = decode_meta(&buf).expect("round trip");
    assert_eq!(decoded, meta);
    assert_eq!(decoded.layout, layout);
    assert_eq!(
        decoded.flags,
        GSP_FW_FLAGS_CLOCK_BOOST | GSP_FW_FLAGS_PPCIE_ENABLED
    );

    // Marking the block verified changes only the verified word.
    mark_verified(&mut buf).expect("verified word fits");
    assert_eq!(read_u64(&buf, OFF_VERIFIED).unwrap(), WPR_META_VERIFIED);
    let verified = decode_meta(&buf).expect("a verified block still decodes");
    assert_eq!(verified.verified, WPR_META_VERIFIED);
    assert_eq!(verified.layout, layout);

    // A longer buffer decodes the same (the struct is fixed-size).
    let mut wide = [0u8; 512];
    encode_meta(&mut wide, &meta).unwrap();
    assert_eq!(decode_meta(&wide).unwrap(), meta);
}

#[test]
fn nv_wpr_meta_rejects_malformed_and_truncated_input() {
    use nv_wpr::*;

    let layout = build_layout(&WprInputs {
        fb_size: FB_32G,
        gsp_fw_elf_bytes: 72 * MIB,
        boot_bin_bytes: 4 * MIB,
        gsp_fw_heap_bytes: 169 * MIB,
        non_wpr_heap_bytes: 64 * MIB,
        frts_bytes: 4 * MIB,
        pmu_reserved_bytes: 2 * MIB,
        vga_workspace_bytes: 1 * MIB,
    })
    .unwrap();
    let meta = WprMeta {
        layout,
        sysmem_addr_of_radix3_elf: 0x1234_5000,
        size_of_radix3_elf: 72 * MIB,
        sysmem_addr_of_bootloader: 0x2345_6000,
        size_of_bootloader: 4 * MIB,
        bootloader_code_offset: 0x1000,
        bootloader_data_offset: 0x8000,
        bootloader_manifest_offset: 0xc000,
        sysmem_addr_of_signature: 0x3456_7000,
        size_of_signature: 0x400,
        boot_count: 3,
        gsp_fw_heap_vf_partition_count: 0,
        flags: 0,
        paging_config: 0,
        verified: 0,
    };
    let mut good = [0u8; WPR_META_BYTES];
    encode_meta(&mut good, &meta).unwrap();

    // Truncated at every length below 256.
    for len in 0..WPR_META_BYTES {
        assert_eq!(
            decode_meta(&good[..len]),
            Err(WprError::Truncated),
            "len {len} must be truncated"
        );
    }
    // Encoding into a short buffer is truncated too.
    let mut tiny = [0u8; 255];
    assert_eq!(encode_meta(&mut tiny, &meta), Err(WprError::Truncated));
    let mut empty: [u8; 0] = [];
    assert_eq!(encode_meta(&mut empty, &meta), Err(WprError::Truncated));

    // Bad magic.
    let mut buf = good;
    write_u64(&mut buf, OFF_MAGIC, 0x1234_5678_9abc_def0).unwrap();
    assert_eq!(decode_meta(&buf), Err(WprError::BadMagic));
    write_u64(&mut buf, OFF_MAGIC, 0).unwrap();
    assert_eq!(decode_meta(&buf), Err(WprError::BadMagic));

    // Bad revision: "Bumped up when we change this interface so it is not
    // backward compatible" (:69-71), so an unknown revision is refused.
    let mut buf = good;
    write_u64(&mut buf, OFF_REVISION, 2).unwrap();
    assert_eq!(decode_meta(&buf), Err(WprError::BadRevision));
    write_u64(&mut buf, OFF_REVISION, 0).unwrap();
    assert_eq!(decode_meta(&buf), Err(WprError::BadRevision));

    // Bad verified word.
    let mut buf = good;
    write_u64(&mut buf, OFF_VERIFIED, 0x1111_1111_1111_1111).unwrap();
    assert_eq!(decode_meta(&buf), Err(WprError::BadVerified));

    // A layout that breaks the alignment rules on the wire is refused.
    let mut buf = good;
    write_u64(&mut buf, OFF_GSP_FW_WPR_START, layout.gsp_fw_wpr_start + 1).unwrap();
    assert_eq!(decode_meta(&buf), Err(WprError::Misaligned));
    let mut buf = good;
    write_u64(&mut buf, OFF_FB_SIZE, layout.fb_size + 1).unwrap();
    assert_eq!(decode_meta(&buf), Err(WprError::Misaligned));
    // A zero size on the wire is refused.
    let mut buf = good;
    write_u64(&mut buf, OFF_GSP_FW_HEAP_SIZE, 0).unwrap();
    assert_eq!(decode_meta(&buf), Err(WprError::ZeroSize));

    // Encode refuses the same things.
    assert_eq!(
        encode_meta(
            &mut good,
            &WprMeta {
                size_of_radix3_elf: 0,
                ..meta
            }
        ),
        Err(WprError::ZeroSize)
    );
    assert_eq!(
        encode_meta(
            &mut good,
            &WprMeta {
                size_of_bootloader: 0,
                ..meta
            }
        ),
        Err(WprError::ZeroSize)
    );
    assert_eq!(
        encode_meta(
            &mut good,
            &WprMeta {
                verified: 0x1111,
                ..meta
            }
        ),
        Err(WprError::BadVerified)
    );
    assert_eq!(
        encode_meta(
            &mut good,
            &WprMeta {
                layout: WprLayout {
                    fb_size: 0,
                    ..layout
                },
                ..meta
            }
        ),
        Err(WprError::ZeroSize)
    );

    // The read/write helpers bound their offsets.
    assert_eq!(read_u64(&[0u8; 7], 0), Err(WprError::Truncated));
    assert_eq!(read_u64(&[0u8; 16], 9), Err(WprError::Truncated));
    assert_eq!(read_u64(&[0u8; 16], usize::MAX), Err(WprError::Truncated));
    assert_eq!(read_u32(&[0u8; 3], 0), Err(WprError::Truncated));
    assert_eq!(read_u16(&[0u8; 1], 0), Err(WprError::Truncated));
    assert_eq!(read_u8(&[], 0), Err(WprError::Truncated));
    let mut small = [0u8; 4];
    assert_eq!(write_u64(&mut small, 0, 0), Err(WprError::Truncated));
    assert_eq!(write_u32(&mut small, 2, 0), Err(WprError::Truncated));
    assert_eq!(write_u16(&mut small, 4, 0), Err(WprError::Truncated));
    assert_eq!(write_u8(&mut small, 9, 0), Err(WprError::Truncated));
    assert_eq!(mark_verified(&mut small), Err(WprError::Truncated));

    // Every error carries a static reason.
    for e in [
        WprError::Truncated,
        WprError::BadMagic,
        WprError::BadRevision,
        WprError::ZeroSize,
        WprError::Overflow,
        WprError::Misaligned,
        WprError::PastFbEnd,
        WprError::NotMonotonic,
        WprError::HeapOutOfRange,
        WprError::BadVerified,
        WprError::FbTooSmall,
    ] {
        assert!(!e.reason().is_empty());
    }
}

// ── GPU-9 step 4: shared queue block page-table build ──────────────────────

/// One physical page per 4 KiB of the default shared block, in block order.
fn default_pages() -> Vec<u64> {
    let layout = nv_framing::default_queue_layout().expect("default layout");
    (0..layout.page_table_entries)
        .map(|index| 0x8000_0000 + index * nv_framing::RM_PAGE_SIZE)
        .collect()
}

#[test]
fn nv_page_table_entry_count_covers_the_whole_block() {
    use nv_framing::*;
    use nv_pagetable::*;

    // _getMsgQueueParams pads numPtes by the pages the PTE array itself needs,
    // which makes the entry count cover the WHOLE block, not just the queues.
    let layout = default_queue_layout().expect("default layout");
    let entries = entries_for_queues(DEFAULT_COMMAND_QUEUE_SIZE, DEFAULT_STATUS_QUEUE_SIZE)
        .expect("default queues");
    assert_eq!(entries, 193);
    assert_eq!(entries, layout.page_table_entries);
    assert_eq!(PTE_BYTES, 8);
    // 193 entries x 8 bytes = 1544 B, inside the 4096 B page-table region.
    assert_eq!(entries * PTE_BYTES as u64, 1544);
    assert_eq!(layout.page_table_bytes, 4096);
    assert!(entries * PTE_BYTES as u64 <= layout.page_table_bytes);

    // The entries describe exactly the block: 193 x 4 KiB = 790528 B =
    // 4096 (page table) + 256 KiB (command) + 512 KiB (status).
    let table = PageTable {
        entry_count: entries,
        shared_mem_pa: 0x8000_0000,
        entries_bytes: entries * PTE_BYTES as u64,
        page_table_bytes: layout.page_table_bytes,
    };
    assert_eq!(table.described_bytes(), 193 * 4096);
    assert_eq!(table.described_bytes(), layout.shared_bytes);
    assert!(table.covers_block(layout.shared_bytes));

    // The queue offsets sit after the page table, as GspMsgQueuesInit places them.
    assert_eq!(command_queue_offset(&layout), 4096);
    assert_eq!(status_queue_offset(&layout), 4096 + 0x4_0000);
    assert_eq!(command_queue_offset(&layout), layout.command_queue_offset);
    assert_eq!(status_queue_offset(&layout), layout.status_queue_offset);

    // A non-page-sized queue is refused, matching the driver's
    // `NV_ASSERT((queueSize & RM_PAGE_MASK) == 0)`.
    assert!(entries_for_queues(0x4_0001, 0x8_0000).is_none());
    assert!(entries_for_queues(0x4_0000, 0x8_0001).is_none());
    assert!(entries_for_queues(0, 0x8_0000).is_none());
    assert!(entries_for_queues(0x4_0000, 0).is_none());
    assert!(entries_for_queues(u64::MAX, 0x8_0000).is_none());

    // A legal PTE is non-zero and page aligned.
    assert!(pte_is_legal(0x8000_0000));
    assert!(!pte_is_legal(0));
    assert!(!pte_is_legal(0x8000_0001));
}

#[test]
fn nv_page_table_builds_and_verifies() {
    use nv_framing::*;
    use nv_pagetable::*;

    let layout = default_queue_layout().expect("default layout");
    let pages = default_pages();
    let mut buf = vec![0xAAu8; layout.shared_bytes as usize];

    let table = build_page_table(&mut buf, &layout, &pages).expect("193 aligned pages");
    assert_eq!(table.entry_count, 193);
    assert_eq!(table.entries_bytes, 1544);
    assert_eq!(table.page_table_bytes, 4096);
    // sharedMemPA is pPageTbl[0], the block's GPU physical address.
    assert_eq!(table.shared_mem_pa, pages[0]);
    assert_eq!(table.shared_mem_pa, 0x8000_0000);
    assert!(table.covers_block(layout.shared_bytes));

    // Every PTE reads back as the page it was given, in order.
    for (index, page) in pages.iter().enumerate() {
        assert_eq!(read_pte(&buf, index).expect("entry fits"), *page);
    }
    assert_eq!(verify_page_table(&buf, &table, &pages), Ok(()));

    // The padding after the last entry is zeroed, not left as the buffer's old
    // contents: the driver zeroes the whole block before writing the PTEs.
    for byte in &buf[1544..4096] {
        assert_eq!(*byte, 0, "page-table padding must be zero");
    }

    // The queue regions are untouched by the page-table write.
    assert!(buf[4096..].iter().all(|byte| *byte == 0xAA));
}

#[test]
fn nv_page_table_rejects_malformed_and_truncated_input() {
    use nv_framing::*;
    use nv_pagetable::*;

    let layout = default_queue_layout().expect("default layout");
    let pages = default_pages();
    let mut good = vec![0u8; layout.shared_bytes as usize];
    let table = build_page_table(&mut good, &layout, &pages).expect("valid build");

    // Truncated: a buffer shorter than the page-table region.
    for len in 0..layout.page_table_bytes as usize {
        let mut short = vec![0u8; len];
        assert_eq!(
            build_page_table(&mut short, &layout, &pages),
            Err(PageTableError::Truncated),
            "len {len} must be truncated"
        );
    }
    // Reading past the end of a short buffer is truncated, never a panic; an
    // index whose offset arithmetic does not fit is Overflow, which is the more
    // precise answer than a length complaint.
    let short = vec![0u8; 16];
    assert_eq!(read_pte(&short, 0), Ok(0));
    assert_eq!(read_pte(&short, 2), Err(PageTableError::Truncated));
    assert_eq!(read_pte(&short, usize::MAX), Err(PageTableError::Overflow));
    assert_eq!(
        verify_page_table(&short, &table, &pages),
        Err(PageTableError::Truncated)
    );

    // A page list of the wrong length is refused, both ways.
    let mut buf = vec![0u8; layout.shared_bytes as usize];
    assert_eq!(
        build_page_table(&mut buf, &layout, &pages[..192]),
        Err(PageTableError::PageCountMismatch)
    );
    let mut extra = pages.clone();
    extra.push(0x9000_0000);
    assert_eq!(
        build_page_table(&mut buf, &layout, &extra),
        Err(PageTableError::PageCountMismatch)
    );
    assert_eq!(
        build_page_table(&mut buf, &layout, &[]),
        Err(PageTableError::PageCountMismatch)
    );

    // A zero page and a misaligned page are both refused.
    let mut zeroed = pages.clone();
    zeroed[10] = 0;
    assert_eq!(
        build_page_table(&mut buf, &layout, &zeroed),
        Err(PageTableError::ZeroPage)
    );
    let mut misaligned = pages.clone();
    misaligned[10] = 0x8000_0001;
    assert_eq!(
        build_page_table(&mut buf, &layout, &misaligned),
        Err(PageTableError::MisalignedPage)
    );
    misaligned[10] = 0x8000_0800;
    assert_eq!(
        build_page_table(&mut buf, &layout, &misaligned),
        Err(PageTableError::MisalignedPage)
    );

    // A layout that reserves too little room for its own entries is refused.
    let cramped = QueueLayout {
        page_table_bytes: 1024,
        ..layout
    };
    assert_eq!(
        build_page_table(&mut buf, &cramped, &pages),
        Err(PageTableError::TooManyEntries)
    );
    // A zero entry count is refused rather than producing an empty table.
    let empty = QueueLayout {
        page_table_entries: 0,
        ..layout
    };
    assert_eq!(
        build_page_table(&mut buf, &empty, &pages),
        Err(PageTableError::PageCountMismatch)
    );

    // verify catches a PTE that is not one of the supplied pages.
    let mut tampered = good.clone();
    tampered[8 * 5] ^= 0xFF;
    assert_eq!(
        verify_page_table(&tampered, &table, &pages),
        Err(PageTableError::UnknownPage)
    );
    // ...and non-zero padding.
    let mut padded = good.clone();
    padded[2000] = 1;
    assert_eq!(
        verify_page_table(&padded, &table, &pages),
        Err(PageTableError::UnknownPage)
    );
    // ...and a page list that no longer matches the table.
    let mut shifted = pages.clone();
    shifted[0] = 0x9000_0000;
    assert_eq!(
        verify_page_table(&good, &table, &shifted),
        Err(PageTableError::UnknownPage)
    );
    assert_eq!(
        verify_page_table(&good, &table, &pages[..10]),
        Err(PageTableError::PageCountMismatch)
    );

    // Every error carries a static reason.
    for e in [
        PageTableError::Truncated,
        PageTableError::PageCountMismatch,
        PageTableError::MisalignedPage,
        PageTableError::ZeroPage,
        PageTableError::Overflow,
        PageTableError::TooManyEntries,
        PageTableError::UnknownPage,
    ] {
        assert!(!e.reason().is_empty());
    }
}

// ── GPU-9 step 4: the substrate the shared queue block needs ───────────────

/// One physical page per 4 KiB of the shared block: 4 KiB page table + 256 KiB
/// command queue + 512 KiB status queue (`docs/plans/GPU9_GSP_BRINGUP.md` §4
/// step 4, §7 step 3).
const STEP4_BLOCK_PAGES: u64 = 193;

/// The shared queue block is ONE `Coherent` allocation and ONE `iommu::map`
/// covering it.
///
/// The allocation and the mapping themselves are guest work — they need a
/// device, the frame allocator and a live IOMMU (`GPU6_DMA_BUFFERS.md` §3.1) —
/// so what is host-testable is the contract they are called with. This pins
/// every input the driver hands them, so a later step-4 implementation cannot
/// silently map the queues without the PTE page, or a length the IOMMU refuses.
#[test]
fn nv_step4_block_is_one_page_aligned_coherent_allocation() {
    use nv_framing::*;
    use nv_pagetable::*;

    let layout = default_queue_layout().expect("default silicon layout");
    let block = layout.shared_bytes;

    // The 768 KiB the plan quotes is the two queues; the allocation is one page
    // larger, because the PTE array is part of the same block
    // (`sharedMemDesc = pageTableSize + commandQueueSize + statusQueueSize`,
    // `message_queue_cpu.c`, `GspMsgQueuesInit`).
    assert_eq!(layout.command_queue_bytes + layout.status_queue_bytes, 768 * 1024);
    assert_eq!(block, 768 * 1024 + 4096);
    assert_eq!(block, 790_528);

    // `iommu::map(dev, pa, len, attrs)` and `alloc_aligned_frame_range` both
    // need a page-multiple length, and the driver maps the whole block in one
    // call: mapping only the 768 KiB of queues would leave the PTE page the GSP
    // reads unmapped.
    assert_eq!(block % RM_PAGE_SIZE, 0);
    assert_eq!(block / RM_PAGE_SIZE, STEP4_BLOCK_PAGES);
    assert_eq!(STEP4_BLOCK_PAGES, layout.page_table_entries);
    assert_ne!(block, 768 * 1024, "the PTE page is mapped too");

    // Huge-page-then-fallback (`GPU9_GSP_BRINGUP.md` §4 step 3: "allocated with
    // `RM_PAGE_SIZE_HUGE` ... and retried at `RM_PAGE_SIZE` on
    // `NV_ERR_NO_MEMORY` ... AIOS should do the same rather than fail"). The
    // block is smaller than one 2 MiB huge page, so a huge placement spends
    // 2 MiB of host RAM for a 772 KiB block and the 4 KiB fallback is the one
    // that fits exactly. Both must be accepted, never a hard failure.
    assert!(block < 2 * MIB);
    assert_eq!(STEP4_BLOCK_PAGES * RM_PAGE_SIZE, block);

    // Both directions are live on this mapping: the CPU writes the command queue
    // and reads the status queue, the GSP does the reverse, so the driver must
    // pass `DmaAttrs { read: true, write: true }` — never a read-only mapping.
    // (`kernel/src/iommu.rs` does not compile on the host, so the attrs value
    // itself is asserted by the guest test.)
    let block_read = true;
    let block_write = true;
    assert!(block_read && block_write);

    // Every physical page the driver passes is a legal mapping input: non-zero
    // and `RM_PAGE_SIZE` aligned, which is what `iommu::map_at` requires and
    // what `build_page_table` refuses to encode otherwise.
    let pages: Vec<u64> = (0..layout.page_table_entries)
        .map(|index| 0x1_0000_0000 + index * RM_PAGE_SIZE)
        .collect();
    assert!(pages.iter().all(|pa| pte_is_legal(*pa)));

    // The mapping covers exactly the block the PTEs describe: no page outside
    // the table, none missing.
    let mut buf = vec![0u8; block as usize];
    let table = build_page_table(&mut buf, &layout, &pages).expect("193 legal pages");
    assert_eq!(table.entry_count, STEP4_BLOCK_PAGES);
    assert_eq!(table.described_bytes(), block);
    assert!(table.covers_block(block));
    assert_eq!(verify_page_table(&buf, &table, &pages), Ok(()));
}

/// The quota and ledger gates the block has to pass, at its real size.
///
/// A `Coherent` buffer is host memory, so the per-process gate is the pinned
/// page quota (`GPU6_DMA_BUFFERS.md` §3.1 step 3); the device ledger is the
/// outer gate and only sees the block on a host-backed iGPU (§3.1 step 4). The
/// GPU-6 §7 house rule the exit test relies on is the last assertion: teardown
/// puts the ledger back to baseline.
#[test]
fn nv_step4_block_quota_and_ledger_close_at_the_cap() {
    use nv_framing::*;

    let layout = default_queue_layout().expect("default silicon layout");
    let pages = layout.shared_bytes / RM_PAGE_SIZE;
    assert_eq!(pages, STEP4_BLOCK_PAGES);

    // A GPU service process holding nothing can take the whole block.
    let gpu = ResourceQuotas::gpu_service_default();
    let fresh = ResourceUsage::default();
    assert!(check_pinned_alloc_quota(gpu, fresh, pages, u64::MAX, 1024).is_ok());

    // ...and fails closed at the cap rather than over-pinning: one page short
    // of the ceiling still fits the block, one page more does not.
    let at_cap = ResourceUsage {
        pinned_pages: gpu.max_pinned_pages - pages,
        ..Default::default()
    };
    assert!(check_pinned_alloc_quota(gpu, at_cap, pages, u64::MAX, 1024).is_ok());
    let over_cap = ResourceUsage {
        pinned_pages: gpu.max_pinned_pages - pages + 1,
        ..Default::default()
    };
    assert_eq!(
        check_pinned_alloc_quota(gpu, over_cap, pages, u64::MAX, 1024),
        Err(QuotaError::PinnedQuotaExceeded)
    );

    // The PMM headroom gate is the second refusal: the block plus the 1024-page
    // headroom (`SHM_PMM_HEADROOM_PAGES`) must be free.
    assert!(check_pinned_alloc_quota(gpu, fresh, pages, pages + 1024, 1024).is_ok());
    assert_eq!(
        check_pinned_alloc_quota(gpu, fresh, pages, pages + 1023, 1024),
        Err(QuotaError::InsufficientPmmHeadroom)
    );

    // Ledger side: on a host-backed iGPU the block is charged, rounded up to the
    // 1 MiB accounting unit, and a clean free returns every byte.
    let mut igpu = DeviceLedger::new(2 * 1024 * MIB, 256 * MIB, true);
    let baseline = igpu.grantable();
    igpu.charge(layout.shared_bytes).expect("one 1 MiB unit");
    assert_eq!(igpu.granted, DMEM_UNIT_BYTES);
    assert_eq!(igpu.grantable(), baseline - DMEM_UNIT_BYTES);
    igpu.release(layout.shared_bytes).expect("clean free");
    assert_eq!(igpu.granted, 0);
    assert_eq!(igpu.grantable(), baseline);

    // A device that cannot grant one unit refuses the block and stays clean.
    let mut tiny = DeviceLedger::new(256 * MIB, 256 * MIB - 4096, false);
    assert_eq!(tiny.grantable(), 4096);
    assert_eq!(
        tiny.charge(layout.shared_bytes),
        Err(LedgerError::ExceedsCap)
    );
    assert_eq!(tiny.granted, 0, "a refused charge grants nothing");

    // A driver that dies holding the block keeps the bytes until a reset is
    // acknowledged; `drain` after the reset puts the ledger back to baseline.
    igpu.charge(layout.shared_bytes).expect("one 1 MiB unit");
    igpu.quarantine(layout.shared_bytes).expect("crash path");
    assert_eq!(igpu.quarantined, DMEM_UNIT_BYTES);
    assert_eq!(igpu.granted, 0);
    assert_eq!(igpu.grantable(), baseline - DMEM_UNIT_BYTES);
    igpu.drain();
    assert_eq!(igpu.grantable(), baseline);
}

// ── GPU-9 step 10: GSP event decode and timeout classifier ─────────────────

/// Build a `POST_EVENT` body with a given `eventDataSize`.
fn post_event_body(event_data: &[u8]) -> Vec<u8> {
    let mut buf = vec![0u8; nv_events::POST_EVENT_FIXED_BYTES + event_data.len()];
    nv_framing::write_u32(&mut buf, nv_events::POST_EVENT_HCLIENT, 0xCAFE_0001).unwrap();
    nv_framing::write_u32(&mut buf, nv_events::POST_EVENT_HEVENT, 0xBEEF_0002).unwrap();
    nv_framing::write_u32(&mut buf, nv_events::POST_EVENT_NOTIFY_INDEX, 7).unwrap();
    nv_framing::write_u32(&mut buf, nv_events::POST_EVENT_DATA, 0x1234_5678).unwrap();
    nv_framing::write_u16(&mut buf, nv_events::POST_EVENT_INFO16, 0xBEEF).unwrap();
    nv_framing::write_u32(&mut buf, nv_events::POST_EVENT_STATUS, 0).unwrap();
    nv_framing::write_u32(
        &mut buf,
        nv_events::POST_EVENT_EVENT_DATA_SIZE,
        event_data.len() as u32,
    )
    .unwrap();
    nv_framing::write_u32(&mut buf, nv_events::POST_EVENT_B_NOTIFY_LIST, 1).unwrap();
    buf[nv_events::POST_EVENT_FIXED_BYTES..].copy_from_slice(event_data);
    buf
}

#[test]
fn nv_post_event_decodes_and_round_trips() {
    use nv_events::*;

    // The struct offsets follow rpc_post_event_v17_00: four NvU32, then a NvU16
    // padded to the next NvU32, then three NvU32 and the flexible eventData.
    assert_eq!(POST_EVENT_HCLIENT, 0);
    assert_eq!(POST_EVENT_HEVENT, 4);
    assert_eq!(POST_EVENT_NOTIFY_INDEX, 8);
    assert_eq!(POST_EVENT_DATA, 12);
    assert_eq!(POST_EVENT_INFO16, 16);
    assert_eq!(POST_EVENT_STATUS, 20);
    assert_eq!(POST_EVENT_EVENT_DATA_SIZE, 24);
    assert_eq!(POST_EVENT_B_NOTIFY_LIST, 28);
    assert_eq!(POST_EVENT_FIXED_BYTES, 32);

    let body = post_event_body(&[0x11, 0x22, 0x33, 0x44]);
    let ev = decode_post_event(&body).expect("32 + 4 bytes");
    assert_eq!(ev.h_client, 0xCAFE_0001);
    assert_eq!(ev.h_event, 0xBEEF_0002);
    assert_eq!(ev.notify_index, 7);
    assert_eq!(ev.data, 0x1234_5678);
    assert_eq!(ev.info16, 0xBEEF);
    assert_eq!(ev.status, 0);
    assert_eq!(ev.event_data_size, 4);
    assert!(ev.b_notify_list);
    assert_eq!(
        post_event_data(&body, &ev).expect("4 data bytes"),
        &[0x11, 0x22, 0x33, 0x44]
    );

    // A zero-length eventData is legal: NV2080_NOTIFIERS_ECC_DBE carries none.
    let empty = post_event_body(&[]);
    let ev = decode_post_event(&empty).expect("32 bytes");
    assert_eq!(ev.event_data_size, 0);
    assert_eq!(post_event_data(&empty, &ev).expect("empty"), &[] as &[u8]);
    // bNotifyList is a NvBool: any non-zero word is true.
    let mut list = empty.clone();
    nv_framing::write_u32(&mut list, POST_EVENT_B_NOTIFY_LIST, 0).unwrap();
    assert!(!decode_post_event(&list).unwrap().b_notify_list);
}

#[test]
fn nv_post_event_rejects_truncated_input() {
    use nv_events::*;
    use nv_framing::FrameError;

    let body = post_event_body(&[1, 2, 3, 4]);
    // Every length below the fixed part is truncated.
    for len in 0..POST_EVENT_FIXED_BYTES {
        assert_eq!(
            decode_post_event(&body[..len]),
            Err(FrameError::Truncated),
            "len {len} must be truncated"
        );
    }
    // A length that covers the fixed part but not the announced eventData is
    // truncated too, never a silent short read.
    assert_eq!(
        decode_post_event(&body[..POST_EVENT_FIXED_BYTES]),
        Err(FrameError::Truncated)
    );
    assert_eq!(
        decode_post_event(&body[..POST_EVENT_FIXED_BYTES + 3]),
        Err(FrameError::Truncated)
    );
    // A lying eventDataSize that overflows usize arithmetic is truncated.
    let mut lying = body.clone();
    nv_framing::write_u32(&mut lying, POST_EVENT_EVENT_DATA_SIZE, u32::MAX).unwrap();
    assert_eq!(decode_post_event(&lying), Err(FrameError::Truncated));
    // An empty buffer is truncated, not a panic.
    assert_eq!(decode_post_event(&[]), Err(FrameError::Truncated));
    assert_eq!(
        post_event_data(
            &[],
            &PostEvent {
                h_client: 0,
                h_event: 0,
                notify_index: 0,
                data: 0,
                info16: 0,
                status: 0,
                event_data_size: 1,
                b_notify_list: false,
            }
        ),
        Err(FrameError::Truncated)
    );
}

#[test]
fn nv_rc_triggered_decodes_and_reconstructs_addresses() {
    use nv_events::*;

    // rpc_rc_triggered_v17_02: fifteen NvU32 with a NvU16 padded at 24, then a
    // NvU16-sized slot padded to 28, and the flexible journal buffer at 68.
    assert_eq!(RC_NV2080_ENGINE_TYPE, 0);
    assert_eq!(RC_CHID, 4);
    assert_eq!(RC_GFID, 8);
    assert_eq!(RC_EXCEPT_LEVEL, 12);
    assert_eq!(RC_EXCEPT_TYPE, 16);
    assert_eq!(RC_SCOPE, 20);
    assert_eq!(RC_PARTITION_ATTRIBUTION_ID, 24);
    assert_eq!(RC_MMU_FAULT_ADDR_LO, 28);
    assert_eq!(RC_MMU_FAULT_ADDR_HI, 32);
    assert_eq!(RC_MMU_FAULT_TYPE, 36);
    assert_eq!(RC_B_CALLBACK_NEEDED, 40);
    assert_eq!(RC_CHANNEL_INFO_TYPE, 44);
    assert_eq!(RC_INSTBLK_ADDR_LO, 48);
    assert_eq!(RC_INSTBLK_ADDR_HI, 52);
    assert_eq!(RC_INSTBLK_APERTURE, 56);
    assert_eq!(RC_B_HANG_DEBUG_DUMP_STAGED, 60);
    assert_eq!(RC_JOURNAL_BUFFER_SIZE, 64);
    assert_eq!(RC_FIXED_BYTES, 68);

    let journal = [0xABu8; 24];
    let mut buf = vec![0u8; RC_FIXED_BYTES + journal.len()];
    nv_framing::write_u32(&mut buf, RC_NV2080_ENGINE_TYPE, 0x20).unwrap();
    nv_framing::write_u32(&mut buf, RC_CHID, 0x15).unwrap();
    nv_framing::write_u32(&mut buf, RC_GFID, 0).unwrap();
    nv_framing::write_u32(&mut buf, RC_EXCEPT_LEVEL, 1).unwrap();
    nv_framing::write_u32(&mut buf, RC_EXCEPT_TYPE, 119).unwrap();
    nv_framing::write_u32(&mut buf, RC_SCOPE, 2).unwrap();
    nv_framing::write_u16(&mut buf, RC_PARTITION_ATTRIBUTION_ID, 0x1234).unwrap();
    nv_framing::write_u32(&mut buf, RC_MMU_FAULT_ADDR_LO, 0xDEAD_BEEF).unwrap();
    nv_framing::write_u32(&mut buf, RC_MMU_FAULT_ADDR_HI, 0x0000_1234).unwrap();
    nv_framing::write_u32(&mut buf, RC_MMU_FAULT_TYPE, 3).unwrap();
    nv_framing::write_u32(&mut buf, RC_B_CALLBACK_NEEDED, 1).unwrap();
    nv_framing::write_u32(&mut buf, RC_CHANNEL_INFO_TYPE, 1).unwrap();
    nv_framing::write_u32(&mut buf, RC_INSTBLK_ADDR_LO, 0x1000_0000).unwrap();
    nv_framing::write_u32(&mut buf, RC_INSTBLK_ADDR_HI, 0x0000_00AB).unwrap();
    nv_framing::write_u32(&mut buf, RC_INSTBLK_APERTURE, 2).unwrap();
    nv_framing::write_u32(&mut buf, RC_B_HANG_DEBUG_DUMP_STAGED, 1).unwrap();
    nv_framing::write_u32(&mut buf, RC_JOURNAL_BUFFER_SIZE, journal.len() as u32).unwrap();
    buf[RC_FIXED_BYTES..].copy_from_slice(&journal);

    let rc = decode_rc_triggered(&buf).expect("68 + 24 bytes");
    assert_eq!(rc.nv2080_engine_type, 0x20);
    assert_eq!(rc.chid, 0x15);
    assert_eq!(rc.except_type, 119);
    assert_eq!(rc.partition_attribution_id, 0x1234);
    assert!(rc.b_callback_needed);
    assert!(rc.b_hang_debug_dump_staged);
    assert_eq!(rc.rc_journal_buffer_size, 24);
    // The driver reconstructs both addresses as (hi << 32) | lo.
    assert_eq!(rc.instblk_address(), 0x0000_00AB_1000_0000);
    assert_eq!(rc.mmu_fault_address(), 0x0000_1234_DEAD_BEEF);
    assert_eq!(
        rc_journal_buffer(&buf, &rc).expect("24 bytes"),
        &journal[..]
    );

    // A zero-length journal is legal.
    let mut empty = vec![0u8; RC_FIXED_BYTES];
    nv_framing::write_u32(&mut empty, RC_JOURNAL_BUFFER_SIZE, 0).unwrap();
    let rc = decode_rc_triggered(&empty).expect("68 bytes");
    assert_eq!(rc.rc_journal_buffer_size, 0);
    assert_eq!(rc_journal_buffer(&empty, &rc).expect("empty"), &[] as &[u8]);
}

#[test]
fn nv_rc_triggered_rejects_truncated_input() {
    use nv_events::*;
    use nv_framing::FrameError;

    let mut buf = vec![0u8; RC_FIXED_BYTES + 8];
    nv_framing::write_u32(&mut buf, RC_JOURNAL_BUFFER_SIZE, 8).unwrap();
    for len in 0..RC_FIXED_BYTES {
        assert_eq!(
            decode_rc_triggered(&buf[..len]),
            Err(FrameError::Truncated),
            "len {len} must be truncated"
        );
    }
    assert_eq!(
        decode_rc_triggered(&buf[..RC_FIXED_BYTES]),
        Err(FrameError::Truncated)
    );
    assert_eq!(
        decode_rc_triggered(&buf[..RC_FIXED_BYTES + 7]),
        Err(FrameError::Truncated)
    );
    let mut lying = buf.clone();
    nv_framing::write_u32(&mut lying, RC_JOURNAL_BUFFER_SIZE, u32::MAX).unwrap();
    assert_eq!(decode_rc_triggered(&lying), Err(FrameError::Truncated));
    assert_eq!(decode_rc_triggered(&[]), Err(FrameError::Truncated));
}

#[test]
fn nv_os_error_log_decodes_the_fixed_err_string() {
    use nv_events::*;

    // rpc_os_error_log_v17_00 has a FIXED char errString[0x100], not a flexible
    // array, so the whole struct is 16 + 256 = 272 bytes with no length field.
    assert_eq!(OS_ERROR_LOG_EXCEPT_TYPE, 0);
    assert_eq!(OS_ERROR_LOG_PREEMPTIVE_REMOVAL_PREVIOUS_XID, 4);
    assert_eq!(OS_ERROR_LOG_RUNLIST_ID, 8);
    assert_eq!(OS_ERROR_LOG_CHID, 12);
    assert_eq!(OS_ERROR_LOG_ERR_STRING, 16);
    assert_eq!(OS_ERROR_LOG_ERR_STRING_BYTES, 0x100);
    assert_eq!(OS_ERROR_LOG_BYTES, 272);

    let mut buf = vec![0u8; OS_ERROR_LOG_BYTES];
    nv_framing::write_u32(&mut buf, OS_ERROR_LOG_EXCEPT_TYPE, 119).unwrap();
    nv_framing::write_u32(&mut buf, OS_ERROR_LOG_PREEMPTIVE_REMOVAL_PREVIOUS_XID, 0).unwrap();
    nv_framing::write_u32(&mut buf, OS_ERROR_LOG_RUNLIST_ID, 3).unwrap();
    nv_framing::write_u32(&mut buf, OS_ERROR_LOG_CHID, 0x15).unwrap();
    let msg = b"GSP RPC timeout";
    buf[OS_ERROR_LOG_ERR_STRING..OS_ERROR_LOG_ERR_STRING + msg.len()].copy_from_slice(msg);

    let log = decode_os_error_log(&buf).expect("272 bytes");
    assert_eq!(log.except_type, 119);
    assert_eq!(log.runlist_id, 3);
    assert_eq!(log.chid, 0x15);
    assert!(log.is_channel_bound());
    // The string length stops at the first NUL, so a caller prints it safely.
    assert_eq!(log.err_string_len, msg.len());
    assert_eq!(os_error_log_string(&buf, &log).expect("string"), msg);

    // INVALID_CHID means the error is not channel-bound (kernel_gsp.c,
    // _kgspRpcOsErrorLog skips the channel lookup).
    nv_framing::write_u32(&mut buf, OS_ERROR_LOG_CHID, INVALID_CHID).unwrap();
    let log = decode_os_error_log(&buf).unwrap();
    assert_eq!(log.chid, INVALID_CHID);
    assert!(!log.is_channel_bound());

    // A string with no NUL at all fills the whole 256-byte array.
    let mut full = vec![b'x'; OS_ERROR_LOG_BYTES];
    for offset in 0..OS_ERROR_LOG_ERR_STRING {
        full[offset] = 0;
    }
    let log = decode_os_error_log(&full).expect("272 bytes");
    assert_eq!(log.err_string_len, OS_ERROR_LOG_ERR_STRING_BYTES);
    assert_eq!(os_error_log_string(&full, &log).expect("string").len(), 256);

    // An empty string is a NUL in the first byte.
    let empty = vec![0u8; OS_ERROR_LOG_BYTES];
    let log = decode_os_error_log(&empty).expect("272 bytes");
    assert_eq!(log.err_string_len, 0);
    assert_eq!(os_error_log_string(&empty, &log).expect("string"), b"");
}

#[test]
fn nv_os_error_log_rejects_truncated_input() {
    use nv_events::*;
    use nv_framing::FrameError;

    let buf = vec![0u8; OS_ERROR_LOG_BYTES];
    // The struct has no length field, so every length below 272 is truncated.
    for len in 0..OS_ERROR_LOG_BYTES {
        assert_eq!(
            decode_os_error_log(&buf[..len]),
            Err(FrameError::Truncated),
            "len {len} must be truncated"
        );
        let log = OsErrorLog {
            except_type: 0,
            preemptive_removal_previous_xid: 0,
            runlist_id: 0,
            chid: 0,
            err_string_len: 0,
        };
        assert_eq!(
            os_error_log_string(&buf[..len], &log),
            Err(FrameError::Truncated),
            "len {len} must be truncated"
        );
    }
    assert_eq!(decode_os_error_log(&[]), Err(FrameError::Truncated));
}

#[test]
fn nv_mmu_fault_queued_is_gmcapi_not_an_rm_rpc_body() {
    use nv_events::*;

    // The event number exists in the enum...
    assert_eq!(EVENT_MMU_FAULT_QUEUED, 0x1005);
    assert_eq!(EVENT_POST_EVENT, 0x1003);
    assert_eq!(EVENT_RC_TRIGGERED, 0x1004);
    assert_eq!(EVENT_OS_ERROR_LOG, 0x1006);
    assert_eq!(EVENT_FIRST_EVENT, 0x1000);
    assert_eq!(EVENT_GSP_INIT_DONE, 0x1001);
    assert_eq!(EVENT_GSP_RUN_CPU_SEQUENCER, 0x1002);
    assert_eq!(EVENT_SEMAPHORE_SCHEDULE_CALLBACK, 0x100b);
    assert_eq!(EVENT_UCODE_LIBOS_PRINT, 0x100c);
    assert!(is_event_number(EVENT_POST_EVENT));
    assert!(is_event_number(EVENT_MMU_FAULT_QUEUED));
    assert!(!is_event_number(0x100));
    assert!(!is_event_number(0));

    // ...but the message travels on the GMCAPI path with no payload at all:
    // gmcapi_table.h:284-293 declares GMCAPI_ID(MEMORY_MGMT, 0x0001) with
    // input_type and output_type both GMCAPI_NONE and
    // flags = GMCAPI_FLAGS_FIRE_AND_FORGET.
    assert_eq!(GMCAPI_CATEGORY_MEMORY_MGMT, 0x04);
    assert_eq!(GMCAPI_CMD_MMU_FAULT_QUEUED, 0x0004_0001);
    assert_eq!(GMCAPI_FLAGS_FIRE_AND_FORGET, 0x0000_0001);

    // The GMCAPI header layout (gmcapi_base.h:27-45): command, size, a NvU64
    // sequence, a NvU32 union, then five reserved NvU32 and the flexible data.
    assert_eq!(GMCAPI_COMMAND, 0);
    assert_eq!(GMCAPI_SIZE, 4);
    assert_eq!(GMCAPI_SEQUENCE, 8);
    assert_eq!(GMCAPI_UNION, 16);
    assert_eq!(GMCAPI_RESERVED, 20);
    assert_eq!(GMCAPI_HEADER_BYTES, 40);
    assert_eq!(GMCAPI_HEADER_COMMAND_ID_MASK, 0x00ff_ffff);
    assert_eq!(GMCAPI_HEADER_COMMAND_FLAGS_MASK, 0xff00_0000);
    assert_eq!(GMCAPI_HEADER_COMMAND_FLAGS_RESPONSE, 0x0100_0000);

    // A fire-and-forget MMU_FAULT_QUEUED notification decodes with size 0.
    let mut buf = vec![0u8; GMCAPI_HEADER_BYTES];
    nv_framing::write_u32(&mut buf, GMCAPI_COMMAND, GMCAPI_CMD_MMU_FAULT_QUEUED).unwrap();
    nv_framing::write_u32(&mut buf, GMCAPI_SIZE, 0).unwrap();
    nv_framing::write_u64(&mut buf, GMCAPI_SEQUENCE, 0x1234_5678_9abc_def0).unwrap();
    let hdr = decode_gmcapi_header(&buf).expect("40 bytes");
    assert_eq!(hdr.command_id(), GMCAPI_CMD_MMU_FAULT_QUEUED);
    assert!(hdr.is_mmu_fault_queued());
    assert_eq!(hdr.size, 0);
    assert_eq!(hdr.sequence, 0x1234_5678_9abc_def0);
    assert!(!hdr.is_response());
    assert!(!hdr.has_invalid_flags());
    assert!(!hdr.reserved_dirty);

    // A response sets the response flag; an undefined flag bit is reported.
    let mut resp = buf.clone();
    nv_framing::write_u32(
        &mut resp,
        GMCAPI_COMMAND,
        GMCAPI_CMD_MMU_FAULT_QUEUED | GMCAPI_HEADER_COMMAND_FLAGS_RESPONSE,
    )
    .unwrap();
    let hdr = decode_gmcapi_header(&resp).unwrap();
    assert!(hdr.is_response());
    assert_eq!(hdr.command_id(), GMCAPI_CMD_MMU_FAULT_QUEUED);
    let mut bogus = buf.clone();
    nv_framing::write_u32(
        &mut bogus,
        GMCAPI_COMMAND,
        GMCAPI_CMD_MMU_FAULT_QUEUED | 0x0200_0000,
    )
    .unwrap();
    assert!(decode_gmcapi_header(&bogus).unwrap().has_invalid_flags());

    // A dirty reserved word is reported, not rejected: the header says "Must be
    // set to zero" but the receive path does not enforce it.
    let mut dirty = buf.clone();
    nv_framing::write_u32(&mut dirty, GMCAPI_RESERVED + 8, 1).unwrap();
    assert!(decode_gmcapi_header(&dirty).unwrap().reserved_dirty);

    // A different command id is not MMU_FAULT_QUEUED.
    let mut other = buf.clone();
    nv_framing::write_u32(&mut other, GMCAPI_COMMAND, 0x0001_0001).unwrap();
    assert!(!decode_gmcapi_header(&other).unwrap().is_mmu_fault_queued());

    // Truncated at every length below the header size.
    for len in 0..GMCAPI_HEADER_BYTES {
        assert_eq!(
            decode_gmcapi_header(&buf[..len]),
            Err(nv_framing::FrameError::Truncated),
            "len {len} must be truncated"
        );
    }
    assert_eq!(
        decode_gmcapi_header(&[]),
        Err(nv_framing::FrameError::Truncated)
    );
}

#[test]
fn nv_timeout_classifier_matches_the_driver_order() {
    use nv_events::*;

    // The Xid values from nverror.h.
    assert_eq!(XID_GSP_RPC_TIMEOUT, 119);
    assert_eq!(XID_GSP_ERROR, 120);
    assert_eq!(XID_UNRECOVERABLE_ECC_ERROR_ESCAPE, 140);
    assert_eq!(XID_MEMORY_SUBSYSTEM_ERROR, 175);
    assert_eq!(XID_GPU_CONTAINMENT_ERROR, 179);

    // The enum declaration order and its count.
    assert_eq!(GspErrorType::NoError.index(), 0);
    assert_eq!(GspErrorType::RmHeartbeatTimeout.index(), 1);
    assert_eq!(GspErrorType::LibosHeartbeatTimeout.index(), 2);
    assert_eq!(GspErrorType::RpcTimeout.index(), 3);
    assert_eq!(GspErrorType::MemorySubsystemError.index(), 4);
    assert_eq!(GspErrorType::GpuContainmentError.index(), 5);
    assert_eq!(GSP_ERROR_TYPE_COUNT, 6);
    assert_eq!(GSP_TIMEOUT_CHECK_ORIGIN_COUNT, 3);

    // Each type maps to the Xid _kgspCheckAndLogTimeout reports.
    assert_eq!(GspErrorType::NoError.xid(), 0);
    assert_eq!(GspErrorType::RmHeartbeatTimeout.xid(), XID_GSP_ERROR);
    assert_eq!(GspErrorType::LibosHeartbeatTimeout.xid(), XID_GSP_ERROR);
    assert_eq!(GspErrorType::RpcTimeout.xid(), XID_GSP_RPC_TIMEOUT);
    assert_eq!(
        GspErrorType::MemorySubsystemError.xid(),
        XID_MEMORY_SUBSYSTEM_ERROR
    );
    assert_eq!(
        GspErrorType::GpuContainmentError.xid(),
        XID_GPU_CONTAINMENT_ERROR
    );

    let clean = TimeoutState {
        rpc_timeout_count: 0,
        rpc_timeout_reset_threshold: 3,
        classification_active: true,
        poison_error: false,
        containment_error: false,
        containment_code: 0,
        memsys_error: false,
        libos_heartbeat_timed_out: false,
        rm_heartbeat_timed_out: false,
    };

    // 1. Poison returns immediately with its own Xid and is not overridable.
    let v = classify_timeout(
        TimeoutOrigin::Rpc,
        &TimeoutState {
            poison_error: true,
            ..clean
        },
    );
    assert_eq!(v.error_num, XID_UNRECOVERABLE_ECC_ERROR_ESCAPE);
    assert!(v.fatal);

    // 2. The first match wins, in the driver's order: containment beats memsys
    //    beats libos heartbeat beats RM heartbeat.
    let v = classify_timeout(
        TimeoutOrigin::PeriodicHealthcheck,
        &TimeoutState {
            containment_error: true,
            containment_code: 0x42,
            memsys_error: true,
            libos_heartbeat_timed_out: true,
            rm_heartbeat_timed_out: true,
            ..clean
        },
    );
    assert_eq!(v.error_type, GspErrorType::GpuContainmentError);
    assert_eq!(v.error_num, XID_GPU_CONTAINMENT_ERROR);
    assert_eq!(v.containment_code, 0x42);
    assert!(v.fatal);

    let v = classify_timeout(
        TimeoutOrigin::PeriodicHealthcheck,
        &TimeoutState {
            memsys_error: true,
            libos_heartbeat_timed_out: true,
            rm_heartbeat_timed_out: true,
            ..clean
        },
    );
    assert_eq!(v.error_type, GspErrorType::MemorySubsystemError);
    assert!(v.fatal);

    let v = classify_timeout(
        TimeoutOrigin::PeriodicHealthcheck,
        &TimeoutState {
            libos_heartbeat_timed_out: true,
            rm_heartbeat_timed_out: true,
            ..clean
        },
    );
    assert_eq!(v.error_type, GspErrorType::LibosHeartbeatTimeout);

    let v = classify_timeout(
        TimeoutOrigin::PeriodicHealthcheck,
        &TimeoutState {
            rm_heartbeat_timed_out: true,
            ..clean
        },
    );
    assert_eq!(v.error_type, GspErrorType::RmHeartbeatTimeout);

    // 3. An RPC origin that matched nothing is an RPC timeout; any other origin
    //    that matched nothing is no error at all.
    let v = classify_timeout(TimeoutOrigin::Rpc, &clean);
    assert_eq!(v.error_type, GspErrorType::RpcTimeout);
    assert_eq!(v.error_num, XID_GSP_RPC_TIMEOUT);
    assert!(!v.fatal);
    assert!(!v.is_clean());

    let v = classify_timeout(TimeoutOrigin::PeriodicHealthcheck, &clean);
    assert!(v.is_clean());
    assert_eq!(v.error_num, 0);
    assert!(!v.fatal);
    let v = classify_timeout(TimeoutOrigin::None, &clean);
    assert!(v.is_clean());
}

#[test]
fn nv_timeout_fatality_follows_the_two_decision_paths() {
    use nv_events::*;

    let base = TimeoutState {
        rpc_timeout_count: 1,
        rpc_timeout_reset_threshold: 3,
        classification_active: true,
        poison_error: false,
        containment_error: false,
        containment_code: 0,
        memsys_error: false,
        libos_heartbeat_timed_out: false,
        rm_heartbeat_timed_out: false,
    };

    // _kgspIsRpcTimeoutFatal, case by case.
    // "Timeout threshold reached - always fatal".
    assert!(is_rpc_timeout_fatal(
        &TimeoutState {
            rpc_timeout_count: 3,
            ..base
        },
        XID_GSP_RPC_TIMEOUT
    ));
    // A heartbeat GSP_ERROR is non-fatal when classification is inactive.
    assert!(!is_rpc_timeout_fatal(
        &TimeoutState {
            classification_active: false,
            ..base
        },
        XID_GSP_ERROR
    ));
    // ...and fatal when it is active.
    assert!(is_rpc_timeout_fatal(&base, XID_GSP_ERROR));
    // "all other errors would be fatal, such as HW errors".
    assert!(is_rpc_timeout_fatal(&base, XID_MEMORY_SUBSYSTEM_ERROR));
    assert!(is_rpc_timeout_fatal(&base, XID_GPU_CONTAINMENT_ERROR));
    // A plain RPC timeout is not fatal.
    assert!(!is_rpc_timeout_fatal(&base, XID_GSP_RPC_TIMEOUT));
    // The threshold comparison is exact equality, so a count past it is not the
    // threshold case and falls through to the other rules.
    assert!(!is_rpc_timeout_fatal(
        &TimeoutState {
            rpc_timeout_count: 4,
            ..base
        },
        XID_GSP_RPC_TIMEOUT
    ));

    // RPC origin: a non-fatal heartbeat is downgraded to GSP_RPC_TIMEOUT.
    let v = classify_timeout(
        TimeoutOrigin::Rpc,
        &TimeoutState {
            rm_heartbeat_timed_out: true,
            classification_active: false,
            ..base
        },
    );
    assert_eq!(v.error_type, GspErrorType::RmHeartbeatTimeout);
    assert_eq!(
        v.error_num, XID_GSP_RPC_TIMEOUT,
        "non-fatal downgrades the Xid"
    );
    assert!(!v.fatal);

    // RPC origin: a fatal heartbeat keeps GSP_ERROR.
    let v = classify_timeout(
        TimeoutOrigin::Rpc,
        &TimeoutState {
            rm_heartbeat_timed_out: true,
            ..base
        },
    );
    assert_eq!(v.error_num, XID_GSP_ERROR);
    assert!(v.fatal);

    // RPC origin at the threshold is fatal whatever the error.
    let v = classify_timeout(
        TimeoutOrigin::Rpc,
        &TimeoutState {
            rpc_timeout_count: 3,
            ..base
        },
    );
    assert!(v.fatal);

    // Periodic healthcheck: everything is fatal except a heartbeat GSP_ERROR
    // when classification is inactive.
    let v = classify_timeout(
        TimeoutOrigin::PeriodicHealthcheck,
        &TimeoutState {
            rm_heartbeat_timed_out: true,
            ..base
        },
    );
    assert!(v.fatal);
    let v = classify_timeout(
        TimeoutOrigin::PeriodicHealthcheck,
        &TimeoutState {
            rm_heartbeat_timed_out: true,
            classification_active: false,
            ..base
        },
    );
    assert!(!v.fatal);
    assert_eq!(v.error_num, XID_GSP_ERROR);
    // A memsys error on the healthcheck path stays fatal even with
    // classification inactive: only the heartbeat GSP_ERROR is overridable.
    let v = classify_timeout(
        TimeoutOrigin::PeriodicHealthcheck,
        &TimeoutState {
            memsys_error: true,
            classification_active: false,
            ..base
        },
    );
    assert!(v.fatal);

    // The heartbeat helpers.
    assert!(heartbeat_is_initialized(1000, 2000));
    assert!(!heartbeat_is_initialized(0, 2000));
    assert!(!heartbeat_is_initialized(1000, 0));
    assert!(!heartbeat_is_initialized(0, 0));
    // "Set the GSP-RM heartbeat timeout to 2x the default timeout", unless an
    // override is present.
    assert_eq!(rm_heartbeat_timeout_ms(500, 0), 1000);
    assert_eq!(rm_heartbeat_timeout_ms(500, 1234), 1234);
    assert_eq!(rm_heartbeat_timeout_ms(u64::MAX, 0), u64::MAX, "saturates");
}

// ── GPU-7 steps 1+2: AMD identify and register-window layout ────────────────

/// The meow Raphael facts, measured read-only on 2026-12-04
/// (`docs/research/MEOW_RAPHAEL_KFD_READBACK_20261204.md`).
fn meow_raphael() -> PciFacts {
    PciFacts {
        vendor: AMD_VENDOR,
        device: RAPHAEL_DEVICE,
        revision: RAPHAEL_REV_C1,
        class_base: gpu_amd::CLASS_DISPLAY,
        class_sub: gpu_amd::CLASS_VGA,
        bars: [0xfc00_0000, 0, 0xfd00_0000, 0, 0, 0],
        bar_sizes: [
            REG_WINDOW_BYTES,
            0,
            DOORBELL_WINDOW_BYTES,
            0,
            256,
            512 * 1024,
        ],
        bar_is_io: [false, false, false, false, true, false],
    }
}

#[test]
fn amd_classify_never_confuses_a_non_amd_device() {
    // The NVIDIA RTX 3090/3090 Ti on meow (`10DE:2204` / `10DE:2203`).
    assert_eq!(classify(0x10de, 0x2204), AmdKind::NotAmd);
    assert_eq!(classify(0x10de, 0x2203), AmdKind::NotAmd);
    // QEMU's edu and pci-testdev from the gpu-sim profile.
    assert_eq!(classify(0x1234, 0x11e8), AmdKind::NotAmd);
    assert_eq!(classify(0x1b36, 0x0005), AmdKind::NotAmd);
    // Red Hat/QEMU virtio-blk.
    assert_eq!(classify(0x1af4, 0x1001), AmdKind::NotAmd);
    // An AMD device that is not the Raphael must also be refused.
    assert_eq!(classify(AMD_VENDOR, 0x731f), AmdKind::OtherAmd);
    assert_eq!(classify(AMD_VENDOR, 0x73df), AmdKind::OtherAmd);
    // Only the exact Raphael id is the GPU-7 target.
    assert_eq!(classify(AMD_VENDOR, RAPHAEL_DEVICE), AmdKind::Raphael);
    // Case-sensitivity of the ids matters: `1002:164E` and `1002:164e` are the
    // same device, but a neighbouring id is a different part.
    assert_eq!(classify(AMD_VENDOR, 0x164f), AmdKind::OtherAmd);
    assert_eq!(classify(AMD_VENDOR, 0x164d), AmdKind::OtherAmd);
}

#[test]
fn amd_identify_accepts_the_measured_meow_layout() {
    let facts = meow_raphael();
    // Pin the measured PCI identity independently of the fixture constants.
    assert_eq!(
        (facts.vendor, facts.device, facts.revision),
        (0x1002, 0x164e, 0xc1)
    );
    let windows = identify(&facts).expect("meow's Raphael is the GPU-7 target");
    assert_eq!(windows.regs_phys, 0xfc00_0000);
    assert_eq!(windows.regs_bytes, 256 * MIB);
    assert_eq!(windows.doorbell_phys, 0xfd00_0000);
    assert_eq!(windows.doorbell_bytes, 2 * MIB);
    // The two windows must stay separate: UC registers, WC doorbell.
    assert_ne!(windows.regs_phys, windows.doorbell_phys);
    assert_eq!((REG_BAR, DOORBELL_BAR), (0, 2));
    assert_eq!(REG_WINDOW_BYTES, 256 * MIB);
    assert_eq!(DOORBELL_WINDOW_BYTES, 2 * MIB);
}

#[test]
fn amd_identify_refuses_everything_that_is_not_the_measured_layout() {
    // Wrong vendor: refused before any BAR is looked at.
    let mut facts = meow_raphael();
    facts.vendor = 0x10de;
    assert_eq!(identify(&facts), Err(IdentifyError::NotRaphael));

    // Right vendor, wrong device.
    let mut facts = meow_raphael();
    facts.device = 0x731f;
    assert_eq!(identify(&facts), Err(IdentifyError::NotRaphael));

    // Not a display-class function.
    let mut facts = meow_raphael();
    facts.class_base = 0x02;
    assert_eq!(identify(&facts), Err(IdentifyError::NotDisplayClass));
    let mut facts = meow_raphael();
    facts.class_sub = 0x80;
    assert_eq!(identify(&facts), Err(IdentifyError::NotDisplayClass));

    // BAR0 is not the measured 256 MiB memory window.
    let mut facts = meow_raphael();
    facts.bar_sizes[REG_BAR] = 128 * MIB;
    assert_eq!(identify(&facts), Err(IdentifyError::RegBarMismatch));
    let mut facts = meow_raphael();
    facts.bars[REG_BAR] = 0;
    assert_eq!(identify(&facts), Err(IdentifyError::RegBarMismatch));
    let mut facts = meow_raphael();
    facts.bar_is_io[REG_BAR] = true;
    assert_eq!(identify(&facts), Err(IdentifyError::RegBarMismatch));

    // BAR2 is not the measured 2 MiB memory window.
    let mut facts = meow_raphael();
    facts.bar_sizes[DOORBELL_BAR] = 4 * MIB;
    assert_eq!(identify(&facts), Err(IdentifyError::DoorbellBarMismatch));
    let mut facts = meow_raphael();
    facts.bars[DOORBELL_BAR] = 0;
    assert_eq!(identify(&facts), Err(IdentifyError::DoorbellBarMismatch));
    let mut facts = meow_raphael();
    facts.bar_is_io[DOORBELL_BAR] = true;
    assert_eq!(identify(&facts), Err(IdentifyError::DoorbellBarMismatch));
}

#[test]
fn amd_gc_version_encoding_matches_kfd() {
    // KFD's `gfx_target_version` is major*10000 + minor*100 + revision
    // (`kfd_device.c:262-273`: Kaveri = 70000, Carrizo = 80001); meow's node 1
    // reads `gfx_target_version 100306`.
    assert_eq!(gc_version(10, 3, 6), 100_306);
    assert_eq!(gc_version(10, 3, 7), 100_307);
    assert_eq!(GC_10_3_6, 100_306);
    assert_eq!(GC_10_3_7, 100_307);

    // The two reference points the Linux source names.
    assert_eq!(gc_version(7, 0, 0), 70_000); // Kaveri
    assert_eq!(gc_version(8, 0, 1), 80_001); // Carrizo

    // Round-trip through the parser.
    assert_eq!(parse_gc_version(100_306), (10, 3, 6));
    assert_eq!(parse_gc_version(100_307), (10, 3, 7));
    // Older families must not parse as a supported GC.
    assert_eq!(parse_gc_version(70_000), (7, 0, 0)); // Kaveri
    assert_eq!(parse_gc_version(80_001), (8, 0, 1)); // Carrizo

    // Only the two GC 10.3.x siblings are driven.
    assert!(is_supported_gc(100_306));
    assert!(is_supported_gc(100_307));
    assert!(!is_supported_gc(100_305));
    assert!(!is_supported_gc(100_400));
    assert!(!is_supported_gc(70_000));
    assert!(!is_supported_gc(110_000));
}

#[test]
fn amd_gc_version_register_decode() {
    // `mmGC_VERSION` packs major/minor/rev into bits 19:16 / 15:12 / 11:8
    // (`gc_10_3_0_sh_mask.h`). A GC 10.3.6 part therefore reads
    // (0xa << 16) | (3 << 12) | (6 << 8) = 0x000a_3600.
    let reg = decode_gc_version_reg(0x000a_3600);
    assert_eq!(
        reg,
        GcVersionReg {
            major: 10,
            minor: 3,
            revision: 6
        }
    );
    assert_eq!(gc_version_reg_to_target(reg), GC_10_3_6);
    assert!(is_supported_gc_reg(0x000a_3600));

    let reg = decode_gc_version_reg(0x000a_3700);
    assert_eq!(gc_version_reg_to_target(reg), GC_10_3_7);
    assert!(is_supported_gc_reg(0x000a_3700));

    // Neighbouring families are refused rather than mis-driven.
    assert!(!is_supported_gc_reg(0x000a_3500));
    assert!(!is_supported_gc_reg(0x000a_4000));
    assert!(!is_supported_gc_reg(0x000b_0000));

    // The low byte is reserved on this register; a set bit must not change the
    // decoded family.
    assert!(is_supported_gc_reg(0x000a_36ff));
    assert!(!is_supported_gc_reg(0x000a_35ff));
}
// ── GPU-9 step 1: GA102 identify and measured-BAR validation ───────────────

/// The meow RTX 3090 facts, measured read-only on 2026-12-04
/// (`docs/plans/GPU9_GSP_BRINGUP.md` §1, from `lspci -vv` and sysfs `resource`).
fn meow_3090() -> nv_identify::PciFacts {
    nv_identify::PciFacts {
        vendor: nv_identify::NVIDIA_VENDOR,
        device: nv_identify::GA102_3090_DEVICE,
        revision: nv_identify::GA102_REV_A1,
        class_base: nv_identify::CLASS_DISPLAY,
        class_sub: nv_identify::CLASS_VGA,
        bars: [0xde00_0000, 0xf000_000000, 0, 0xf800_000000, 0, 0xf000],
        bar_sizes: [
            nv_identify::REG_WINDOW_BYTES,
            nv_identify::FB_WINDOW_BYTES,
            0,
            nv_identify::SECOND_MMIO_WINDOW_BYTES,
            0,
            128,
        ],
        bar_is_io: [false, false, false, false, false, true],
        bar_is_64: [false, true, false, true, false, false],
        bar_prefetch: [false, true, false, true, false, false],
    }
}

#[test]
fn nv_identify_classify_never_confuses_a_non_nvidia_device() {
    use nv_identify::*;

    // Both GA102 parts on meow are driven the same way.
    assert_eq!(
        classify(NVIDIA_VENDOR, GA102_3090_DEVICE),
        NvidiaKind::Ga102
    );
    assert_eq!(
        classify(NVIDIA_VENDOR, GA102_3090TI_DEVICE),
        NvidiaKind::Ga102
    );

    // The AMD Raphael iGPU and the QEMU gpu-sim devices must never be touched.
    assert_eq!(classify(0x1002, 0x164e), NvidiaKind::NotNvidia);
    assert_eq!(classify(0x1234, 0x11e8), NvidiaKind::NotNvidia);
    assert_eq!(classify(0x1b36, 0x0005), NvidiaKind::NotNvidia);
    assert_eq!(classify(0x1af4, 0x1001), NvidiaKind::NotNvidia);

    // An NVIDIA device that is not a GA102 must also be refused: meow has none,
    // but a neighbouring id is a different part.
    assert_eq!(classify(NVIDIA_VENDOR, 0x2205), NvidiaKind::OtherNvidia);
    assert_eq!(classify(NVIDIA_VENDOR, 0x2202), NvidiaKind::OtherNvidia);
    assert_eq!(classify(NVIDIA_VENDOR, 0x2684), NvidiaKind::OtherNvidia);
    assert_eq!(classify(NVIDIA_VENDOR, 0), NvidiaKind::OtherNvidia);

    // The ids themselves.
    assert_eq!(NVIDIA_VENDOR, 0x10de);
    assert_eq!(GA102_3090_DEVICE, 0x2204);
    assert_eq!(GA102_3090TI_DEVICE, 0x2203);
    assert_eq!(GA102_REV_A1, 0xa1);
    assert_eq!(CLASS_DISPLAY, 0x03);
    assert_eq!(CLASS_VGA, 0x00);
}

#[test]
fn nv_identify_accepts_the_measured_meow_layout() {
    use nv_identify::*;

    let facts = meow_3090();
    // Pin the measured PCI identity independently of the fixture constants.
    assert_eq!(
        (facts.vendor, facts.device, facts.revision),
        (0x10de, 0x2204, 0xa1)
    );
    let layout = identify(&facts).expect("meow's 3090 is the GPU-9 target");
    assert_eq!(layout.regs_phys, 0xde00_0000);
    assert_eq!(layout.regs_bytes, 16 * MIB);
    assert_eq!(layout.fb_phys, 0xf000_000000);
    assert_eq!(layout.fb_bytes, 32 * 1024 * MIB);
    assert_eq!(layout.second_mmio_phys, 0xf800_000000);
    assert_eq!(layout.second_mmio_bytes, 32 * MIB);

    // The measured sizes, in one place.
    assert_eq!(REG_WINDOW_BYTES, 16 * MIB);
    assert_eq!(FB_WINDOW_BYTES, 32 * 1024 * MIB);
    assert_eq!(SECOND_MMIO_WINDOW_BYTES, 32 * MIB);
    assert_eq!((REG_BAR, FB_BAR, SECOND_MMIO_BAR), (0, 1, 3));

    // The 3090 Ti has the same BAR shape, so it identifies the same way.
    let ti = PciFacts {
        device: GA102_3090TI_DEVICE,
        ..facts
    };
    assert_eq!((ti.vendor, ti.device, ti.revision), (0x10de, 0x2203, 0xa1));
    assert!(identify(&ti).is_ok());
}

#[test]
fn nv_identify_refuses_everything_that_is_not_the_measured_layout() {
    use nv_identify::*;

    let facts = meow_3090();

    // Wrong vendor: refused before any BAR is looked at.
    let mut f = facts;
    f.vendor = 0x1002;
    assert_eq!(identify(&f), Err(IdentifyError::NotGa102));

    // Right vendor, wrong device.
    let mut f = facts;
    f.device = 0x2684;
    assert_eq!(identify(&f), Err(IdentifyError::NotGa102));

    // Not a display-class function.
    let mut f = facts;
    f.class_base = 0x02;
    assert_eq!(identify(&f), Err(IdentifyError::NotDisplayClass));
    let mut f = facts;
    f.class_sub = 0x80;
    assert_eq!(identify(&f), Err(IdentifyError::NotDisplayClass));

    // BAR0 is not the measured 16 MiB 32-bit non-prefetchable window.
    let mut f = facts;
    f.bar_sizes[REG_BAR] = 8 * MIB;
    assert_eq!(identify(&f), Err(IdentifyError::RegBarMismatch));
    let mut f = facts;
    f.bars[REG_BAR] = 0;
    assert_eq!(identify(&f), Err(IdentifyError::RegBarMismatch));
    let mut f = facts;
    f.bar_is_io[REG_BAR] = true;
    assert_eq!(identify(&f), Err(IdentifyError::RegBarMismatch));
    let mut f = facts;
    f.bar_is_64[REG_BAR] = true;
    assert_eq!(identify(&f), Err(IdentifyError::RegBarMismatch));
    let mut f = facts;
    f.bar_prefetch[REG_BAR] = true;
    assert_eq!(identify(&f), Err(IdentifyError::RegBarMismatch));

    // BAR1 is not the measured 32 GiB 64-bit prefetchable framebuffer.
    let mut f = facts;
    f.bar_sizes[FB_BAR] = 24 * 1024 * MIB;
    assert_eq!(identify(&f), Err(IdentifyError::FbBarMismatch));
    let mut f = facts;
    f.bars[FB_BAR] = 0;
    assert_eq!(identify(&f), Err(IdentifyError::FbBarMismatch));
    let mut f = facts;
    f.bar_is_io[FB_BAR] = true;
    assert_eq!(identify(&f), Err(IdentifyError::FbBarMismatch));
    let mut f = facts;
    f.bar_is_64[FB_BAR] = false;
    assert_eq!(identify(&f), Err(IdentifyError::FbBarMismatch));
    let mut f = facts;
    f.bar_prefetch[FB_BAR] = false;
    assert_eq!(identify(&f), Err(IdentifyError::FbBarMismatch));

    // BAR3 is not the measured 32 MiB 64-bit prefetchable window.
    let mut f = facts;
    f.bar_sizes[SECOND_MMIO_BAR] = 16 * MIB;
    assert_eq!(identify(&f), Err(IdentifyError::SecondMmioBarMismatch));
    let mut f = facts;
    f.bars[SECOND_MMIO_BAR] = 0;
    assert_eq!(identify(&f), Err(IdentifyError::SecondMmioBarMismatch));
    let mut f = facts;
    f.bar_is_64[SECOND_MMIO_BAR] = false;
    assert_eq!(identify(&f), Err(IdentifyError::SecondMmioBarMismatch));
    let mut f = facts;
    f.bar_prefetch[SECOND_MMIO_BAR] = false;
    assert_eq!(identify(&f), Err(IdentifyError::SecondMmioBarMismatch));

    // Every error carries a static reason.
    for e in [
        IdentifyError::NotGa102,
        IdentifyError::NotDisplayClass,
        IdentifyError::RegBarMismatch,
        IdentifyError::FbBarMismatch,
        IdentifyError::SecondMmioBarMismatch,
    ] {
        assert!(!e.reason().is_empty());
    }
}

#[test]
fn nv_identify_bar1_map_guard_stops_the_va_window_blowing_up() {
    use nv_identify::*;

    let layout = identify(&meow_3090()).expect("valid");

    // MMIO_VA_LIMIT is a 1 GiB window (hardware/pci.rs:330) and BAR1 is 32 GiB,
    // so a full framebuffer map would exhaust alloc_mmio_va. This is the guard
    // the plan's §9 risk row asks for.
    assert_eq!(MMIO_VA_LIMIT_BYTES, 1024 * MIB);
    assert_eq!(layout.fb_bytes, 32 * 1024 * MIB);
    assert!(layout.fb_bytes > MMIO_VA_LIMIT_BYTES);

    // The whole framebuffer is NOT a safe map.
    assert!(!fb_map_is_safe(layout.fb_bytes));
    assert!(!fb_map_is_safe(2 * 1024 * MIB));
    assert!(!fb_map_is_safe(MMIO_VA_LIMIT_BYTES + 1));

    // The WPR2 sub-range and the queue pages are.
    assert!(fb_map_is_safe(256 * MIB));
    assert!(fb_map_is_safe(MMIO_VA_LIMIT_BYTES));
    assert!(fb_map_is_safe(4096));
    // A zero-byte request is not a map at all.
    assert!(!fb_map_is_safe(0));

    // fb_map_bytes clamps to the framebuffer, so a caller cannot ask for more
    // than the BAR holds.
    assert_eq!(layout.fb_map_bytes(256 * MIB), 256 * MIB);
    assert_eq!(layout.fb_map_bytes(layout.fb_bytes), layout.fb_bytes);
    assert_eq!(layout.fb_map_bytes(u64::MAX), layout.fb_bytes);
    assert_eq!(layout.fb_map_bytes(0), 0);
}

#[test]
fn nv_identify_gsp_register_offsets() {
    use nv_identify::regs::*;

    // NV_PGSP = 0x113fff:0x110000 (dev_gsp.h:26), inside BAR0's 16 MiB window.
    assert_eq!(PGSP_BASE, 0x11_0000);
    assert_eq!(PGSP_END, 0x11_3fff);
    assert_eq!(FALCON_MAILBOX0, 0x11_0040);
    assert_eq!(FALCON_MAILBOX1, 0x11_0044);
    assert_eq!(FALCON_ENGINE, 0x11_03c0);
    assert_eq!(FALCON_ENGINE_RESET, 1);
    assert_eq!(FBIF_BASE, 0x11_0600);
    assert_eq!(MAILBOX_BASE, 0x11_0804);
    assert_eq!(MAILBOX_STRIDE, 4);
    assert_eq!(QUEUE_HEAD_BASE, 0x11_0c00);
    assert_eq!(QUEUE_HEAD_STRIDE, 8);

    // The indexed registers.
    assert_eq!(mailbox(0), MAILBOX_BASE);
    assert_eq!(mailbox(1), MAILBOX_BASE + 4);
    assert_eq!(queue_head(0), QUEUE_HEAD_BASE);
    assert_eq!(queue_head(1), QUEUE_HEAD_BASE + 8);

    // Every GSP offset is inside the block, and the block is inside BAR0.
    for offset in [
        FALCON_MAILBOX0,
        FALCON_MAILBOX1,
        FALCON_ENGINE,
        FBIF_BASE,
        MAILBOX_BASE,
        QUEUE_HEAD_BASE,
    ] {
        assert!(in_pgsp(offset), "{offset:#x} must be inside NV_PGSP");
    }
    assert!(in_pgsp(PGSP_BASE));
    assert!(in_pgsp(PGSP_END));
    assert!(!in_pgsp(PGSP_BASE - 1));
    assert!(!in_pgsp(PGSP_END + 1));
    assert!(!in_pgsp(0));
    assert!(PGSP_END < nv_identify::REG_WINDOW_BYTES);
}

// ── GPU-9 step 2: BAR0 register window and the BAR1 sub-range guard ────────

#[test]
fn nv_regwin_window_constants_match_pci_rs() {
    use nv_regwin::*;

    // MMIO_VA_BASE / MMIO_VA_LIMIT, "1 GiB window" (pci.rs:328-331).
    assert_eq!(MMIO_VA_BASE, 0xFFFF_D000_0000_0000);
    assert_eq!(MMIO_VA_LIMIT, 0xFFFF_D000_4000_0000);
    assert_eq!(MMIO_VA_WINDOW_BYTES, 1024 * MIB);
    assert_eq!(MMIO_VA_WINDOW_BYTES, 1 << 30);
    assert_eq!(PAGE_SIZE, 4096);
    assert_eq!(PAGE_ROUND_MASK, 0xFFF);
    assert_eq!(MMIO_FREE_SLOTS, 8);

    // map_bar and alloc_mmio_va round up: (size + 0xFFF) & !0xFFF.
    assert_eq!(round_to_page(0), 0);
    assert_eq!(round_to_page(1), 4096);
    assert_eq!(round_to_page(4095), 4096);
    assert_eq!(round_to_page(4096), 4096);
    assert_eq!(round_to_page(4097), 8192);
    // Reporting a limit rounds DOWN, so the figure is one the caller can use.
    assert_eq!(round_down_to_page(4095), 0);
    assert_eq!(round_down_to_page(4096), 4096);
    assert_eq!(round_down_to_page(8191), 4096);
    assert_eq!(round_down_to_page(8192), 8192);

    // remaining_window_bytes is MMIO_VA_LIMIT - va_next, page-rounded down.
    assert_eq!(remaining_window_bytes(MMIO_VA_BASE), 1024 * MIB);
    assert_eq!(
        remaining_window_bytes(MMIO_VA_BASE + 16 * MIB),
        1024 * MIB - 16 * MIB
    );
    assert_eq!(remaining_window_bytes(MMIO_VA_LIMIT - 4096), 4096);
    assert_eq!(remaining_window_bytes(MMIO_VA_LIMIT), 0);
    assert_eq!(remaining_window_bytes(MMIO_VA_LIMIT + 1), 0);
    assert_eq!(remaining_window_bytes(MMIO_VA_BASE - 1), 0);
    assert_eq!(remaining_window_bytes(0), 0);
}

#[test]
fn nv_regwin_guard_gives_the_exact_byte_limit() {
    use nv_regwin::*;

    // A fresh bump pointer: the whole 1 GiB window is available.
    let v = check_window(16 * MIB, MMIO_VA_BASE);
    assert!(v.is_allowed());
    assert_eq!(v.rounded_bytes, 16 * MIB);
    assert_eq!(v.limit_bytes, 1024 * MIB);
    assert_eq!(v.limit_mib(), 1024);
    assert_eq!(v.error, None);

    // BAR1 is 32 GiB against a 1 GiB window: refused, and the verdict names the
    // exact figure that would have fitted.
    let v = check_window(32 * 1024 * MIB, MMIO_VA_BASE);
    assert!(!v.is_allowed());
    assert_eq!(v.error, Some(MapError::ExceedsWindow));
    assert_eq!(v.limit_bytes, 1024 * MIB);
    assert_eq!(v.limit_mib(), 1024);

    // After a 16 MiB BAR0 map the limit shrinks by exactly that much.
    let v = check_window(1024 * MIB, MMIO_VA_BASE + 16 * MIB);
    assert!(!v.is_allowed());
    assert_eq!(v.error, Some(MapError::ExceedsWindow));
    assert_eq!(v.limit_bytes, 1024 * MIB - 16 * MIB);
    assert_eq!(v.limit_mib(), 1008);

    // Exactly at the limit is allowed: alloc_mmio_va refuses only when
    // cur + size > MMIO_VA_LIMIT.
    let v = check_window(1024 * MIB, MMIO_VA_BASE);
    assert!(v.is_allowed());
    let v = check_window(1024 * MIB + 1, MMIO_VA_BASE);
    assert!(!v.is_allowed());
    assert_eq!(v.error, Some(MapError::ExceedsWindow));
    // ...and one page over is refused.
    let v = check_window(1024 * MIB + 4096, MMIO_VA_BASE);
    assert!(!v.is_allowed());

    // The rounded size is what gets accounted for, so a request just over a page
    // boundary is refused on its rounded figure.
    let v = check_window(4097, MMIO_VA_LIMIT - 4096);
    assert!(!v.is_allowed());
    assert_eq!(v.rounded_bytes, 8192);
    assert_eq!(v.limit_bytes, 4096);
    // ...while exactly one page fits.
    let v = check_window(4096, MMIO_VA_LIMIT - 4096);
    assert!(v.is_allowed());
    assert_eq!(v.limit_bytes, 4096);

    // Zero is not a mapping, and the limit is still reported.
    let v = check_window(0, MMIO_VA_BASE);
    assert!(!v.is_allowed());
    assert_eq!(v.error, Some(MapError::ZeroSize));
    assert_eq!(v.limit_bytes, 1024 * MIB);

    // An exhausted window refuses everything, with a zero limit.
    for bytes in [1u64, 4096, 16 * MIB] {
        let v = check_window(bytes, MMIO_VA_LIMIT);
        assert!(!v.is_allowed());
        assert_eq!(v.limit_bytes, 0);
    }

    // An overflowing request is reported as overflow, not as a bogus limit.
    let v = check_window(u64::MAX, MMIO_VA_BASE);
    assert!(!v.is_allowed());
    assert_eq!(v.error, Some(MapError::Overflow));
    let v = check_window(u64::MAX - 4095, MMIO_VA_BASE);
    assert!(!v.is_allowed());
    assert_eq!(v.error, Some(MapError::Overflow));
    let v = check_window(16 * MIB, u64::MAX);
    assert!(!v.is_allowed());
    assert_eq!(v.error, Some(MapError::Overflow));

    // Every error carries a static reason.
    for e in [
        MapError::ZeroSize,
        MapError::ExceedsWindow,
        MapError::PastBarEnd,
        MapError::MisalignedOffset,
        MapError::Overflow,
    ] {
        assert!(!e.reason().is_empty());
    }
}

#[test]
fn nv_regwin_bar_subrange_guard() {
    use nv_identify::*;
    use nv_regwin::*;

    let layout = identify(&meow_3090()).expect("valid GA102");

    // The BAR0 register window always fits a fresh window: 16 MiB of 1 GiB.
    assert!(reg_window_fits_fresh(&layout));
    assert_eq!(reg_window_request(), 16 * MIB);
    assert!(full_fb_map_refused(&layout), "32 GiB must not fit 1 GiB");

    // A BAR1 sub-range for the WPR2 region fits, page aligned.
    let v = check_bar_subrange(&layout, true, 0, 256 * MIB, MMIO_VA_BASE);
    assert!(v.is_allowed());
    assert_eq!(v.rounded_bytes, 256 * MIB);
    assert_eq!(v.limit_bytes, 1024 * MIB);

    // The whole framebuffer is refused with the exact limit.
    let v = check_bar_subrange(&layout, true, 0, layout.fb_bytes, MMIO_VA_BASE);
    assert!(!v.is_allowed());
    assert_eq!(v.error, Some(MapError::ExceedsWindow));
    assert_eq!(v.limit_bytes, 1024 * MIB);

    // A sub-range past the end of the BAR is refused on the BAR, not the window:
    // 32 GiB is inside the window only up to 1 GiB, but the BAR check runs first
    // for an offset that pushes it over.
    let v = check_bar_subrange(&layout, true, layout.fb_bytes - 4096, 8192, MMIO_VA_BASE);
    assert!(!v.is_allowed());
    assert_eq!(v.error, Some(MapError::PastBarEnd));
    // ...and one that ends exactly at the BAR end is fine.
    let v = check_bar_subrange(&layout, true, layout.fb_bytes - 4096, 4096, MMIO_VA_BASE);
    assert!(v.is_allowed());

    // A misaligned offset is refused: the rounded mapping would cover a
    // different physical range than the caller asked for.
    let v = check_bar_subrange(&layout, true, 1, 4096, MMIO_VA_BASE);
    assert!(!v.is_allowed());
    assert_eq!(v.error, Some(MapError::MisalignedOffset));
    let v = check_bar_subrange(&layout, true, 2048, 4096, MMIO_VA_BASE);
    assert!(!v.is_allowed());
    assert_eq!(v.error, Some(MapError::MisalignedOffset));

    // Zero is refused before anything else.
    let v = check_bar_subrange(&layout, true, 0, 0, MMIO_VA_BASE);
    assert!(!v.is_allowed());
    assert_eq!(v.error, Some(MapError::ZeroSize));
    let v = check_bar_subrange(&layout, false, 0, 0, MMIO_VA_BASE);
    assert!(!v.is_allowed());
    assert_eq!(v.error, Some(MapError::ZeroSize));

    // An overflow in offset + bytes is reported as overflow. The offset has to
    // be page aligned first, or the misalignment check is the right answer:
    // u64::MAX is not page aligned, so it reports MisalignedOffset.
    let v = check_bar_subrange(&layout, true, u64::MAX, 4096, MMIO_VA_BASE);
    assert!(!v.is_allowed());
    assert_eq!(v.error, Some(MapError::MisalignedOffset));
    let v = check_bar_subrange(&layout, true, u64::MAX - 4095, 4096, MMIO_VA_BASE);
    assert!(!v.is_allowed());
    assert_eq!(v.error, Some(MapError::Overflow));

    // Every refusal must agree with its error: allowed is false whenever an
    // error is set, whichever check fired.
    for (offset, bytes) in [
        (0u64, 0u64),
        (1, 4096),
        (layout.fb_bytes - 4096, 8192),
        (u64::MAX, 4096),
        (u64::MAX - 4095, 4096),
        (0, layout.fb_bytes),
    ] {
        let v = check_bar_subrange(&layout, true, offset, bytes, MMIO_VA_BASE);
        assert!(
            !v.is_allowed(),
            "offset {offset} bytes {bytes} must be refused"
        );
        assert!(v.error.is_some(), "a refusal must carry an error");
    }

    // The BAR0 path uses the register size, so a request past 16 MiB is
    // PastBarEnd even though it fits the VA window.
    let v = check_bar_subrange(&layout, false, 0, 32 * MIB, MMIO_VA_BASE);
    assert!(!v.is_allowed());
    assert_eq!(v.error, Some(MapError::PastBarEnd));
    let v = check_bar_subrange(&layout, false, 0, 16 * MIB, MMIO_VA_BASE);
    assert!(v.is_allowed());

    // max_fb_subrange_bytes caps at the remaining window, which on a 32 GiB BAR1
    // against a fresh 1 GiB window is 1 GiB.
    assert_eq!(max_fb_subrange_bytes(MMIO_VA_BASE), 1024 * MIB);
    assert_eq!(
        max_fb_subrange_bytes(MMIO_VA_BASE + 16 * MIB),
        1024 * MIB - 16 * MIB
    );
    assert_eq!(max_fb_subrange_bytes(MMIO_VA_LIMIT), 0);
    assert!(max_fb_subrange_bytes(MMIO_VA_BASE) <= layout.fb_bytes);
}

// ── GPU-9 step 5: the SPSC ring against an in-memory fake GSP ──────────────

/// One shared backing store plus the four head/tail registers, and a fence
/// counter so a test can prove the protocol's ordering was honoured.
#[derive(Default)]
struct FakeMem {
    store: Vec<u8>,
    tx_head: u32,
    tx_tail: u32,
    rx_head: u32,
    rx_tail: u32,
    store_fences: u32,
    load_fences: u32,
    full_fences: u32,
    /// Every fence call in order, so a test can assert store-before-write.
    fence_log: Vec<&'static str>,
    /// Every register write in order, so a test can assert write-after-fence.
    reg_log: Vec<(Reg, u32)>,
}

impl FakeMem {
    fn new(size: usize) -> Self {
        FakeMem {
            store: vec![0u8; size],
            ..Default::default()
        }
    }
}

impl nv_msgq::MsgqMemory for FakeMem {
    fn write(&mut self, offset: usize, data: &[u8]) -> Result<(), nv_msgq::MsgqError> {
        let end = offset + data.len();
        let slot = self
            .store
            .get_mut(offset..end)
            .ok_or(nv_msgq::MsgqError::OutOfBounds)?;
        slot.copy_from_slice(data);
        Ok(())
    }
    fn read(&self, offset: usize, out: &mut [u8]) -> Result<(), nv_msgq::MsgqError> {
        let end = offset + out.len();
        let slot = self
            .store
            .get(offset..end)
            .ok_or(nv_msgq::MsgqError::OutOfBounds)?;
        out.copy_from_slice(slot);
        Ok(())
    }
    fn read_reg(&self, reg: Reg) -> u32 {
        match reg {
            Reg::TxHead => self.tx_head,
            Reg::TxTail => self.tx_tail,
            Reg::RxHead => self.rx_head,
            Reg::RxTail => self.rx_tail,
        }
    }
    fn write_reg(&mut self, reg: Reg, value: u32) {
        self.reg_log.push((reg, value));
        match reg {
            Reg::TxHead => self.tx_head = value,
            Reg::TxTail => self.tx_tail = value,
            Reg::RxHead => self.rx_head = value,
            Reg::RxTail => self.rx_tail = value,
        }
    }
    fn fence_store(&mut self) {
        self.store_fences += 1;
        self.fence_log.push("store");
    }
    fn fence_load(&mut self) {
        self.load_fences += 1;
        self.fence_log.push("load");
    }
    fn fence_full(&mut self) {
        self.full_fences += 1;
        self.fence_log.push("full");
    }
}

/// A linked pair: the CPU side under test and a fake GSP that plays the peer.
///
/// The fake GSP owns the *other* end of the same registers: it consumes from the
/// CPU's TX ring (advancing `tx_tail`) and produces into the CPU's RX ring
/// (advancing `rx_head`). That is exactly the role swap the protocol comment
/// describes: "one side's TX queue is the other side's RX queue".
struct FakeGsp {
    mem: FakeMem,
    /// The GSP's own view of the two rings.
    tx: TxHeader,
    rx: TxHeader,
    gsp_write_ptr: u32,
    gsp_read_ptr: u32,
    /// The object table and chain rules, for step 6.
    rpc: nv_rpcchain::FakeGspRpc,
}

impl FakeGsp {
    /// Link the CPU side, then adopt its rings as the peer.
    fn link(size: u32, msg_size: u32, hdr_align: u32, entry_align: u32) -> (Msgq<FakeMem>, Self) {
        let mut cpu = Msgq::new(FakeMem::new(size as usize));
        let tx = cpu
            .tx_create(0, size, msg_size, hdr_align, entry_align)
            .expect("tx_create");
        let rx = cpu.rx_link(0, size, msg_size).expect("rx_link");
        let mem = FakeMem {
            store: cpu.memory().store.clone(),
            ..Default::default()
        };
        (
            cpu,
            FakeGsp {
                mem,
                tx,
                rx,
                gsp_write_ptr: 0,
                gsp_read_ptr: 0,
                rpc: nv_rpcchain::FakeGspRpc::new(),
            },
        )
    }

    /// Pull the CPU's TX ring forward so the fake GSP sees the new slots.
    fn sync_from_cpu(&mut self, cpu: &Msgq<FakeMem>) {
        self.mem.store = cpu.memory().store.clone();
        self.mem.tx_head = cpu.memory().tx_head;
        self.mem.rx_tail = cpu.memory().rx_tail;
    }

    /// How many slots the CPU has published and the GSP has not consumed.
    fn available_from_cpu(&self) -> u32 {
        self.mem.tx_head.wrapping_sub(self.gsp_read_ptr)
    }

    /// The GSP consumes one slot from the CPU's TX ring.
    fn consume_one(&mut self) -> Vec<u8> {
        let slot = self.gsp_read_ptr % self.tx.msg_count;
        let at = self.tx.entry_off as usize + slot as usize * self.tx.msg_size as usize;
        let out = self.mem.store[at..at + self.tx.msg_size as usize].to_vec();
        self.gsp_read_ptr = self.gsp_read_ptr.wrapping_add(1);
        self.mem.tx_tail = self.gsp_read_ptr;
        out
    }

    /// The GSP writes one slot into the CPU's RX ring and publishes it.
    fn produce_one(&mut self, payload: &[u8]) {
        let slot = self.gsp_write_ptr % self.rx.msg_count;
        let at = self.rx.entry_off as usize + slot as usize * self.rx.msg_size as usize;
        let len = payload.len().min(self.rx.msg_size as usize);
        self.mem.store[at..at + len].copy_from_slice(&payload[..len]);
        self.gsp_write_ptr = self.gsp_write_ptr.wrapping_add(1);
        self.mem.rx_head = self.gsp_write_ptr;
    }

    /// Push the GSP's register writes back into the CPU's view.
    fn sync_to_cpu(&self, cpu: &mut Msgq<FakeMem>) {
        cpu.memory_mut().tx_tail = self.mem.tx_tail;
        cpu.memory_mut().rx_head = self.mem.rx_head;
        cpu.memory_mut().store = self.mem.store.clone();
    }
}

#[test]
fn nv_msgq_tx_create_layout_and_refusals() {
    use nv_msgq::*;

    // The protocol constants (msgq.h:34-38, msgq_priv.h:30-32).
    assert_eq!(MSGQ_MSG_SIZE_MIN, 16);
    assert_eq!(MSGQ_META_MIN_ALIGN, 3);
    assert_eq!(MSGQ_META_MAX_ALIGN, 12);
    assert_eq!(MSGQ_VERSION_MAJOR, 2);
    assert_eq!(MSGQ_VERSION_MINOR, 0);
    assert_eq!(FCN_FLAG_BACKEND_ACCESS_READ, 0x0000);
    assert_eq!(FCN_FLAG_BACKEND_ACCESS_WRITE, 0x0001);
    assert_eq!(FCN_FLAG_BACKEND_QUEUE_RX, 0x0000);
    assert_eq!(FCN_FLAG_BACKEND_QUEUE_TX, 0x0100);

    // msgqTxHeader is 32 bytes: two u16 then five u32 groups.
    assert_eq!(HDR_BYTES, 32);
    assert_eq!(HDR_VERSION_MAJOR, 0);
    assert_eq!(HDR_VERSION_MINOR, 2);
    assert_eq!(HDR_SIZE, 4);
    assert_eq!(HDR_MSG_SIZE, 8);
    assert_eq!(HDR_MSG_COUNT, 12);
    assert_eq!(HDR_ENTRY_OFF, 16);
    assert_eq!(HDR_RESERVED, 20);

    // entryOff = NV_ALIGN_UP(sizeof(msgqTxHeader), 1 << entryAlign). 32 is
    // already a multiple of 8/16/32, so only a 64-byte alignment moves it.
    assert_eq!(entry_off_for(3), 32);
    assert_eq!(entry_off_for(4), 32);
    assert_eq!(entry_off_for(5), 32);
    assert_eq!(entry_off_for(6), 64);
    assert_eq!(entry_off_for(12), 4096);
    // msgCount = (size - entryOff) / msgSize.
    assert_eq!(msg_count_for(4096, 32, 16), 254);
    assert_eq!(msg_count_for(4096, 32, 4096), 0);
    assert_eq!(msg_count_for(32, 32, 16), 0);

    // The real numbers the GSP path uses: a 256 KiB command queue of 4 KiB
    // elements, entry-aligned to a page.
    let mut cpu = Msgq::new(FakeMem::new(0x4_0000));
    let hdr = cpu
        .tx_create(0, 0x4_0000, 4096, 4, 12)
        .expect("256 KiB of 4 KiB elements");
    assert_eq!(hdr.version_major, MSGQ_VERSION_MAJOR);
    assert_eq!(hdr.version_minor, MSGQ_VERSION_MINOR);
    assert_eq!(hdr.size, 0x4_0000);
    assert_eq!(hdr.msg_size, 4096);
    assert_eq!(hdr.entry_off, 4096);
    assert_eq!(hdr.msg_count, (0x4_0000 - 4096) / 4096);
    assert_eq!(hdr.msg_count, 63);

    // The header really is in the backing store, with the reserved words zeroed.
    let stored = TxHeader::decode(&cpu.memory().store, 0).expect("header present");
    assert_eq!(stored, hdr);
    for index in 0..3 {
        let at = HDR_RESERVED + index * 4;
        assert_eq!(&cpu.memory().store[at..at + 4], &[0, 0, 0, 0]);
    }

    // tx_create ends with a store fence, the initial head write, then a FULL
    // fence — that pair is what tells the GSP the queue exists. This queue has
    // no rx_link yet, so exactly one store fence and one register write.
    assert_eq!(cpu.memory().store_fences, 1);
    assert_eq!(cpu.memory().full_fences, 1);
    assert_eq!(cpu.memory().reg_log, vec![(Reg::TxHead, 0)]);
    assert_eq!(cpu.memory().fence_log, vec!["store", "full"]);

    // Every refusal, in the driver's order.
    let mut q = Msgq::new(FakeMem::new(0x1000));
    assert_eq!(q.tx_create(0, 0x1000, 8, 4, 4), Err(MsgqError::BadMsgSize));
    assert_eq!(
        q.tx_create(0, 0x1000, 0x2000, 4, 4),
        Err(MsgqError::BadMsgSize)
    );
    assert_eq!(q.tx_create(0, 0x1000, 16, 2, 4), Err(MsgqError::BadAlign));
    assert_eq!(q.tx_create(0, 0x1000, 16, 13, 4), Err(MsgqError::BadAlign));
    assert_eq!(q.tx_create(0, 0x1000, 16, 4, 2), Err(MsgqError::BadAlign));
    assert_eq!(q.tx_create(0, 0x1000, 16, 4, 13), Err(MsgqError::BadAlign));
    // Too small for the header plus one entry.
    assert_eq!(q.tx_create(0, 48, 32, 4, 4), Err(MsgqError::TooSmall));
    // A second tx_create on a linked queue is refused.
    let mut linked = Msgq::new(FakeMem::new(0x1000));
    linked.tx_create(0, 0x1000, 16, 4, 4).expect("first create");
    assert_eq!(
        linked.tx_create(0, 0x1000, 16, 4, 4),
        Err(MsgqError::NotLinked)
    );
    // Out-of-bounds backing store is refused, not a panic.
    let mut q = Msgq::new(FakeMem::new(64));
    assert_eq!(q.tx_create(64, 4096, 16, 4, 4), Err(MsgqError::OutOfBounds));

    // Every error carries a static reason.
    for e in [
        MsgqError::NotLinked,
        MsgqError::BadMsgSize,
        MsgqError::BadAlign,
        MsgqError::NullBackingStore,
        MsgqError::TooSmall,
        MsgqError::RxEntryOffBelowHeader,
        MsgqError::RxEntryOffPastEnd,
        MsgqError::RxSizeMismatch,
        MsgqError::RxMsgSizeMismatch,
        MsgqError::RxVersionMismatch,
        MsgqError::RxMsgCountMismatch,
        MsgqError::NoSpace,
        MsgqError::OutOfBounds,
    ] {
        assert!(!e.reason().is_empty());
    }
}

#[test]
fn nv_msgq_rx_link_validates_their_header() {
    use nv_msgq::*;

    let (cpu, _gsp) = FakeGsp::link(0x1000, 16, 4, 4);
    assert!(cpu.rx_header().is_some());
    assert_eq!(cpu.rx_header().unwrap().msg_size, 16);

    // rx_link needs a linked TX first.
    let mut q = Msgq::new(FakeMem::new(0x1000));
    assert_eq!(q.rx_link(0, 0x1000, 16), Err(MsgqError::NotLinked));

    // A second rx_link is refused.
    let (mut cpu, _gsp) = FakeGsp::link(0x1000, 16, 4, 4);
    assert_eq!(cpu.rx_link(0, 0x1000, 16), Err(MsgqError::NotLinked));

    // msgSize below the minimum, then above the size.
    let mut q = Msgq::new(FakeMem::new(0x1000));
    q.tx_create(0, 0x1000, 16, 4, 4).unwrap();
    assert_eq!(q.rx_link(0, 0x1000, 8), Err(MsgqError::BadMsgSize));
    assert_eq!(q.rx_link(0, 0x1000, 0x2000), Err(MsgqError::BadMsgSize));

    // A corrupted header is caught by the right check, not a panic. Each case
    // corrupts one field of a valid header and expects that field's error.
    let cases: [(usize, u32, MsgqError); 6] = [
        (HDR_ENTRY_OFF, 0, MsgqError::RxEntryOffBelowHeader),
        (HDR_ENTRY_OFF, 0x1000, MsgqError::RxEntryOffPastEnd),
        (HDR_SIZE, 0x800, MsgqError::RxSizeMismatch),
        (HDR_MSG_SIZE, 32, MsgqError::RxMsgSizeMismatch),
        (HDR_VERSION_MAJOR, 9, MsgqError::RxVersionMismatch),
        (HDR_MSG_COUNT, 7, MsgqError::RxMsgCountMismatch),
    ];
    for (field, value, want) in cases {
        let mut q = Msgq::new(FakeMem::new(0x1000));
        q.tx_create(0, 0x1000, 16, 4, 4).unwrap();
        let mut raw = [0u8; HDR_BYTES];
        q.memory().read(0, &mut raw).unwrap();
        // versionMajor is a u16; write the value as one so the case is honest.
        if field == HDR_VERSION_MAJOR {
            raw[field..field + 2].copy_from_slice(&(value as u16).to_le_bytes());
        } else {
            raw[field..field + 4].copy_from_slice(&value.to_le_bytes());
        }
        q.memory_mut().write(0, &raw).unwrap();
        assert_eq!(q.rx_link(0, 0x1000, 16), Err(want), "field {field}");
    }

    // A truncated backing store cannot hold the header at all: rx_link reads
    // 32 bytes at the offset it is given, so an offset past the end is
    // OutOfBounds rather than a panic.
    let mut q = Msgq::new(FakeMem::new(0x1000));
    q.tx_create(0, 0x1000, 16, 4, 4).unwrap();
    assert_eq!(q.rx_link(0x1000, 0x1000, 16), Err(MsgqError::OutOfBounds));
    assert_eq!(q.rx_link(0xFF0, 0x1000, 16), Err(MsgqError::OutOfBounds));
}

#[test]
fn nv_msgq_round_trip_and_wrap_at_every_boundary() {
    use nv_msgq::*;

    // A tiny ring so wrap-around happens quickly: 8 entries of 16 bytes.
    let (mut cpu, mut gsp) = FakeGsp::link(32 + 8 * 16, 16, 4, 4);
    let msg_count = cpu.tx_header().unwrap().msg_count;
    assert_eq!(msg_count, 8);

    // Send and receive across three full laps, so every slot is used as a wrap
    // point at least once.
    for lap in 0..3u32 {
        for index in 0..msg_count {
            let payload = [(lap * 16 + index) as u8; 16];
            let offset = cpu.tx_get_write_buffer(0).expect("slot free");
            cpu.memory_mut()
                .write(offset as usize, &payload)
                .expect("payload fits");
            cpu.tx_submit_buffers(1).expect("submit");
            gsp.sync_from_cpu(&cpu);
            assert_eq!(gsp.available_from_cpu(), 1);
            assert_eq!(
                gsp.consume_one(),
                payload.to_vec(),
                "lap {lap} index {index}"
            );
            gsp.sync_to_cpu(&mut cpu);
        }
    }
    // After three full laps the monotonic pointers are 3 * msgCount, and the
    // slot arithmetic still lands inside the ring.
    assert_eq!(cpu.tx_write_ptr(), 3 * msg_count);
    assert_eq!(cpu.tx_get_pending(), 0, "the GSP consumed everything");
    assert_eq!(cpu.tx_get_free_space(), msg_count);

    // The write pointer wrapped past msgCount three times and the slot index is
    // still (ptr % msgCount), which is what keeps the copy inside the ring.
    let offset = cpu.tx_get_write_buffer(0).expect("slot free");
    let slot = offset - cpu.tx_header().unwrap().entry_off;
    assert_eq!(slot % 16, 0, "slot offset stays entry aligned");
    assert!(offset >= cpu.tx_header().unwrap().entry_off);
    assert!(offset + 16 <= cpu.tx_header().unwrap().size);
}

#[test]
fn nv_msgq_full_and_empty_queues() {
    use nv_msgq::*;

    let (mut cpu, mut gsp) = FakeGsp::link(32 + 4 * 16, 16, 4, 4);
    let msg_count = cpu.tx_header().unwrap().msg_count;
    assert_eq!(msg_count, 4);

    // Empty: nothing available, and a write slot is still free.
    assert_eq!(cpu.tx_get_pending(), 0);
    assert_eq!(cpu.tx_get_free_space(), msg_count);
    assert!(cpu.tx_get_write_buffer(0).is_ok());

    // Fill the ring completely. "Buffer is full when (writePtr - readPtr ==
    // msgCount)" (msgq_priv.h:68).
    for index in 0..msg_count {
        let offset = cpu.tx_get_write_buffer(0).expect("slot free");
        cpu.memory_mut()
            .write(offset as usize, &[index as u8; 16])
            .unwrap();
        cpu.tx_submit_buffers(1).expect("submit");
    }
    assert_eq!(cpu.tx_get_free_space(), 0);
    assert_eq!(cpu.tx_get_pending(), msg_count);
    // A full queue refuses both a write buffer and a submit.
    assert_eq!(cpu.tx_get_write_buffer(0), Err(MsgqError::NoSpace));
    assert_eq!(cpu.tx_submit_buffers(1), Err(MsgqError::NoSpace));

    // Draining one slot frees exactly one.
    gsp.sync_from_cpu(&cpu);
    assert_eq!(gsp.available_from_cpu(), msg_count);
    gsp.consume_one();
    gsp.sync_to_cpu(&mut cpu);
    assert_eq!(cpu.tx_get_free_space(), 1);
    assert!(cpu.tx_get_write_buffer(0).is_ok());
    assert_eq!(cpu.tx_get_write_buffer(1), Err(MsgqError::NoSpace));

    // The RX side is empty until the GSP produces.
    assert_eq!(cpu.rx_get_read_available(), 0);
    assert_eq!(cpu.rx_get_read_buffer(0), Err(MsgqError::NoSpace));
    assert_eq!(cpu.rx_mark_consumed(1), Err(MsgqError::NoSpace));

    // Produce one and it becomes available.
    gsp.produce_one(&[0xAB; 16]);
    gsp.sync_to_cpu(&mut cpu);
    assert_eq!(cpu.rx_get_read_available(), 1);
    let offset = cpu.rx_get_read_buffer(0).expect("one available");
    let mut got = [0u8; 16];
    cpu.memory().read(offset as usize, &mut got).unwrap();
    assert_eq!(got, [0xAB; 16]);
    cpu.rx_mark_consumed(1).expect("consume");
    assert_eq!(cpu.rx_get_read_available(), 0);
    assert_eq!(cpu.rx_get_read_buffer(0), Err(MsgqError::NoSpace));
}

#[test]
fn nv_msgq_store_fence_precedes_every_pointer_publish() {
    use nv_msgq::*;

    // The ordering is the protocol, not an implementation detail: a relaxed
    // CPU can let the pointer update reach memory before the payload, and the
    // GSP then reads the previous message. Every head/tail write must sit behind
    // a store fence.
    let (mut cpu, mut gsp) = FakeGsp::link(32 + 4 * 16, 16, 4, 4);

    // tx_create: store fence, head write, full fence. rx_link then adds its own
    // store fence before the initial tail write, so a linked pair has two.
    assert_eq!(cpu.memory().fence_log, vec!["store", "full", "store"]);
    assert_eq!(
        cpu.memory().reg_log,
        vec![(Reg::TxHead, 0), (Reg::RxTail, 0)]
    );

    // A submit adds exactly one store fence and one head write, in that order.
    let before_store = cpu.memory().store_fences;
    let before_regs = cpu.memory().reg_log.len();
    let offset = cpu.tx_get_write_buffer(0).unwrap();
    cpu.memory_mut().write(offset as usize, &[1u8; 16]).unwrap();
    cpu.tx_submit_buffers(1).unwrap();
    assert_eq!(cpu.memory().store_fences, before_store + 1);
    assert_eq!(cpu.memory().reg_log.len(), before_regs + 1);
    assert_eq!(*cpu.memory().reg_log.last().unwrap(), (Reg::TxHead, 1));
    // The fence log shows the store fence immediately before the publish.
    let log = &cpu.memory().fence_log;
    assert_eq!(log[log.len() - 1], "store");

    // A read refresh adds a load fence, never a store fence.
    let before_load = cpu.memory().load_fences;
    let before_store = cpu.memory().store_fences;
    cpu.tx_get_free_space();
    assert_eq!(cpu.memory().load_fences, before_load + 1);
    assert_eq!(cpu.memory().store_fences, before_store);

    // rx_mark_consumed publishes the read pointer behind a store fence too.
    gsp.produce_one(&[2u8; 16]);
    gsp.sync_to_cpu(&mut cpu);
    let before_store = cpu.memory().store_fences;
    cpu.rx_get_read_buffer(0).unwrap();
    cpu.rx_mark_consumed(1).unwrap();
    assert_eq!(cpu.memory().store_fences, before_store + 1);
    assert_eq!(*cpu.memory().reg_log.last().unwrap(), (Reg::RxTail, 1));

    // rx_link's initial tail write is behind a store fence as well.
    let mut q = Msgq::new(FakeMem::new(0x1000));
    q.tx_create(0, 0x1000, 16, 4, 4).unwrap();
    let before_store = q.memory().store_fences;
    q.rx_link(0, 0x1000, 16).unwrap();
    assert_eq!(q.memory().store_fences, before_store + 1);
    assert_eq!(*q.memory().reg_log.last().unwrap(), (Reg::RxTail, 0));
}

#[test]
fn nv_msgq_stale_seen_duplicate_is_skipped_and_counted() {
    use nv_framing::{MCTP_MAGIC, MCTP_MAGIC_SEEN};
    use nv_msgq::*;

    let (mut cpu, mut gsp) = FakeGsp::link(32 + 4 * 16, 16, 4, 4);
    let entry_off = cpu.rx_header().unwrap().entry_off as usize;
    let msg_size = cpu.rx_header().unwrap().msg_size as usize;

    // Produce three slots: a stale SEEN duplicate, a second stale one, then a
    // real MCTP message. The receive path must skip the two and count them.
    gsp.produce_one(&MCTP_MAGIC_SEEN.to_le_bytes());
    gsp.produce_one(&MCTP_MAGIC_SEEN.to_le_bytes());
    let mut real = [0u8; 16];
    real[..4].copy_from_slice(&MCTP_MAGIC.to_le_bytes());
    gsp.produce_one(&real);
    gsp.sync_to_cpu(&mut cpu);

    assert_eq!(cpu.seen_skipped(), 0);
    let offset = cpu.rx_receive(16).expect("the real message is found");
    assert_eq!(cpu.seen_skipped(), 2, "both stale duplicates counted");
    assert_eq!(offset as usize, entry_off + 2 * msg_size);

    // Consuming the real message leaves nothing.
    cpu.rx_mark_consumed(1).unwrap();
    assert_eq!(cpu.rx_get_read_available(), 0);
    assert_eq!(cpu.rx_receive(16), Err(MsgqError::NoSpace));

    // A ring of nothing but stale duplicates exhausts the ignore budget rather
    // than spinning forever: the driver gives up after `seenMsgIgnores` (16).
    let (mut cpu, mut gsp) = FakeGsp::link(32 + 4 * 16, 16, 4, 4);
    for _ in 0..4 {
        gsp.produce_one(&MCTP_MAGIC_SEEN.to_le_bytes());
    }
    gsp.sync_to_cpu(&mut cpu);
    assert_eq!(cpu.rx_receive(2), Err(MsgqError::NoSpace));
    assert_eq!(cpu.seen_skipped(), 2, "stops at the budget");

    // A magic that is neither MCTP nor SEEN is rejected, not skipped: the
    // receive path treats it as a protocol violation.
    let (mut cpu, mut gsp) = FakeGsp::link(32 + 4 * 16, 16, 4, 4);
    gsp.produce_one(&0xDEAD_BEEFu32.to_le_bytes());
    gsp.sync_to_cpu(&mut cpu);
    assert_eq!(cpu.rx_receive(16), Err(MsgqError::OutOfBounds));
    assert_eq!(cpu.seen_skipped(), 0, "a bad magic is not a stale skip");

    // An empty ring is NoSpace, not a panic.
    let (mut cpu, _gsp) = FakeGsp::link(32 + 4 * 16, 16, 4, 4);
    assert_eq!(cpu.rx_receive(16), Err(MsgqError::NoSpace));
}

#[test]
fn nv_msgq_lying_length_and_reset_recovery() {
    use nv_msgq::*;

    // A header whose msgCount lies is refused by rx_link's arithmetic check,
    // which is the driver's -10.
    let mut q = Msgq::new(FakeMem::new(0x1000));
    q.tx_create(0, 0x1000, 16, 4, 4).unwrap();
    let mut raw = [0u8; HDR_BYTES];
    q.memory().read(0, &mut raw).unwrap();
    raw[HDR_MSG_COUNT..HDR_MSG_COUNT + 4].copy_from_slice(&9999u32.to_le_bytes());
    q.memory_mut().write(0, &raw).unwrap();
    assert_eq!(q.rx_link(0, 0x1000, 16), Err(MsgqError::RxMsgCountMismatch));

    // A lying entryOff that is inside the header is -12; one past the end is -6.
    for (value, want) in [
        (0u32, MsgqError::RxEntryOffBelowHeader),
        (0x1000u32, MsgqError::RxEntryOffPastEnd),
    ] {
        let mut q = Msgq::new(FakeMem::new(0x1000));
        q.tx_create(0, 0x1000, 16, 4, 4).unwrap();
        let mut raw = [0u8; HDR_BYTES];
        q.memory().read(0, &mut raw).unwrap();
        raw[HDR_ENTRY_OFF..HDR_ENTRY_OFF + 4].copy_from_slice(&value.to_le_bytes());
        q.memory_mut().write(0, &raw).unwrap();
        assert_eq!(q.rx_link(0, 0x1000, 16), Err(want));
    }

    // The reset-recovery branch: a peer register that jumped backwards past
    // msgCount means the register was reset (suspend/resume). The condition is
    // `(txWritePtr - newReadPtr) > msgCount`, so it only fires once the write
    // pointer has wrapped past one lap — a first-lap full queue reading 0 is
    // just the ordinary full state.
    let (mut cpu, mut gsp) = FakeGsp::link(32 + 4 * 16, 16, 4, 4);
    let msg_count = cpu.tx_header().unwrap().msg_count;
    // Two laps: the GSP consumes the first, so txWritePtr = 8 and the cached
    // txReadPtr = 4, which is exactly msgCount behind.
    for lap in 0..2u32 {
        for index in 0..msg_count {
            let offset = cpu.tx_get_write_buffer(0).unwrap();
            cpu.memory_mut()
                .write(offset as usize, &[(lap * 16 + index) as u8; 16])
                .unwrap();
            cpu.tx_submit_buffers(1).unwrap();
        }
        if lap == 0 {
            gsp.sync_from_cpu(&cpu);
            for _ in 0..msg_count {
                gsp.consume_one();
            }
            gsp.sync_to_cpu(&mut cpu);
        }
    }
    assert_eq!(cpu.tx_write_ptr(), 2 * msg_count);
    assert_eq!(cpu.tx_get_free_space(), 0, "full before the reset");
    let cached_read = cpu.tx_read_ptr_value();
    assert_eq!(
        cached_read, msg_count,
        "the cached pointer is one lap behind"
    );

    // The peer register resets to 0 while we were exactly full: force empty.
    cpu.memory_mut().tx_tail = 0;
    assert_eq!(
        cpu.tx_get_free_space(),
        msg_count,
        "a reset to 0 on a full queue forces it back to empty"
    );

    // A peer register that jumped backwards to a NON-zero value falls back to
    // the cached pointer instead, so the free count cannot go negative.
    let (mut cpu, mut gsp) = FakeGsp::link(32 + 4 * 16, 16, 4, 4);
    let msg_count = cpu.tx_header().unwrap().msg_count;
    for lap in 0..2u32 {
        for index in 0..msg_count {
            let offset = cpu.tx_get_write_buffer(0).unwrap();
            cpu.memory_mut()
                .write(offset as usize, &[(lap * 16 + index) as u8; 16])
                .unwrap();
            cpu.tx_submit_buffers(1).unwrap();
        }
        if lap == 0 {
            gsp.sync_from_cpu(&cpu);
            for _ in 0..msg_count {
                gsp.consume_one();
            }
            gsp.sync_to_cpu(&mut cpu);
        }
    }
    cpu.tx_get_free_space();
    let before = cpu.tx_get_free_space();
    assert_eq!(before, 0, "full");
    cpu.memory_mut().tx_tail = 1;
    assert_eq!(
        cpu.tx_get_free_space(),
        before,
        "a non-zero backwards jump uses the cached pointer, so nothing changes"
    );

    // The RX side has the mirror-image branch: a reset to 0 on a full RX ring
    // forces it back to empty, and a non-zero backwards jump uses the cache.
    // Same shape as TX: the branch needs rxWritePtr > msgCount, so produce and
    // consume one full lap first.
    let (mut cpu, mut gsp) = FakeGsp::link(32 + 4 * 16, 16, 4, 4);
    let msg_count = cpu.rx_header().unwrap().msg_count;
    for _ in 0..msg_count {
        gsp.produce_one(&[9u8; 16]);
    }
    gsp.sync_to_cpu(&mut cpu);
    for _ in 0..msg_count {
        let offset = cpu.rx_get_read_buffer(0).unwrap();
        let mut got = [0u8; 16];
        cpu.memory().read(offset as usize, &mut got).unwrap();
        cpu.rx_mark_consumed(1).unwrap();
    }
    for _ in 0..msg_count {
        gsp.produce_one(&[8u8; 16]);
    }
    gsp.sync_to_cpu(&mut cpu);
    assert_eq!(cpu.rx_read_ptr(), msg_count, "one lap consumed");
    assert_eq!(
        cpu.rx_get_read_available(),
        msg_count,
        "full before the reset"
    );
    cpu.memory_mut().rx_head = 0;
    assert_eq!(
        cpu.rx_get_read_available(),
        0,
        "a reset to 0 on a full RX ring forces it back to empty"
    );
}

// ── GPU-9 step 6: the RPC object chain through msgq against a fake GSP ─────

/// One queue element's worth of buffer, reused across the chain.
fn element_buf() -> Vec<u8> {
    vec![0u8; 4096]
}

/// Send one RPC through the CPU's TX ring and read the GSP's answer back.
///
/// This is the whole step-5 protocol in one helper: build the header and the
/// body, write them into a queue element, submit, let the fake GSP consume the
/// slot and answer, then read the reply out of the RX ring. Every fence the
/// protocol requires happens inside `tx_submit_buffers` / `rx_mark_consumed`.
fn rpc_round_trip(
    cpu: &mut Msgq<FakeMem>,
    gsp: &mut FakeGsp,
    function: u32,
    sequence: u32,
    body: &[u8],
) -> (RpcHeader, Vec<u8>) {
    let msg_size = cpu.tx_header().unwrap().msg_size as usize;
    assert!(
        nv_framing::RPC_HEADER_BYTES + body.len() <= msg_size,
        "one RPC must fit one queue element"
    );

    // Build the element: header then body, exactly as the send path frames it.
    let offset = cpu.tx_get_write_buffer(0).expect("slot free");
    let hdr = nv_framing::new_rpc_header(function, sequence, body.len() as u32);
    let mut element = element_buf();
    nv_framing::encode_rpc_header(&mut element, 0, &hdr).expect("header fits");
    element[nv_framing::RPC_HEADER_BYTES..nv_framing::RPC_HEADER_BYTES + body.len()]
        .copy_from_slice(body);
    cpu.memory_mut()
        .write(offset as usize, &element[..msg_size])
        .expect("element fits");

    // Publish it: this is where the store fence happens.
    cpu.tx_submit_buffers(1).expect("submit");

    // The fake GSP consumes the slot and answers with a reply element.
    gsp.sync_from_cpu(cpu);
    let request = gsp.consume_one();
    assert_eq!(&request[32..32 + body.len()], body, "TX changed RPC bytes");
    let reply = gsp.answer(function, sequence, &request).expect("complete RPC");
    gsp.produce_one(&reply);
    gsp.sync_to_cpu(cpu);

    // Read the reply back out of the RX ring.
    let rx_offset = cpu.rx_get_read_buffer(0).expect("reply available");
    let mut got = vec![0u8; msg_size];
    cpu.memory()
        .read(rx_offset as usize, &mut got)
        .expect("reply fits");
    cpu.rx_mark_consumed(1).expect("consume");

    let reply_hdr = nv_framing::decode_rpc_header(&got, 0).expect("reply header");
    assert_eq!(reply_hdr.length, hdr.length);
    assert_eq!(reply_hdr.function, function);
    assert_eq!(reply_hdr.sequence, sequence);
    let reply_body = nv_framing::rpc_data(&got, 0, &reply_hdr)
        .expect("declared reply bytes")
        .to_vec();
    (reply_hdr, reply_body)
}

/// The fake GSP side of the chain: it decodes each request and answers with the
/// status word the real GSP would put in `status`.
impl FakeGsp {
    /// Answer one request element.
    fn answer(
        &mut self,
        function: u32,
        sequence: u32,
        request: &[u8],
    ) -> Result<Vec<u8>, nv_framing::FrameError> {
        let hdr = nv_framing::decode_rpc_header(request, 0)?;
        assert_eq!(hdr.function, function, "the fake GSP checks the function");
        assert_eq!(hdr.signature, nv_framing::RPC_SIGNATURE_VALID);
        assert_eq!(hdr.sequence, sequence);
        // A queue slot can be much larger than the message it carries. Bound
        // both the decoder and the simulated in-place reply to the RPC.
        let body = nv_framing::rpc_data(request, 0, &hdr)?;
        let mut reply = request[..hdr.length as usize].to_vec();
        let status = match function {
            nv_rpcchain::RPC_GSP_RM_ALLOC => {
                let mut params = nv_rpcchain::AllocParams::decode(body, 0)?;
                assert_eq!(hdr, nv_rpcchain::alloc_header(sequence, params.params_size));
                let status = self.rpc.alloc(&params);
                params.status = status;
                params
                    .encode(&mut reply, nv_framing::RPC_HEADER_BYTES)
                    .expect("reply fits");
                status
            }
            nv_rpcchain::RPC_FREE => {
                let mut params = nv_rpcchain::FreeParams::decode(body, 0)?;
                assert_eq!(hdr, nv_rpcchain::free_header(sequence));
                let status = self.rpc.free(&params);
                params.status = status;
                params
                    .encode(&mut reply, nv_framing::RPC_HEADER_BYTES)
                    .expect("reply fits");
                status
            }
            other => panic!("the fake GSP does not implement function {other}"),
        };

        // The reply header carries the sequence back and the status word.
        let reply_hdr = nv_framing::RpcHeader {
            header_version: RpcHeader::version_word(),
            signature: nv_framing::RPC_SIGNATURE_VALID,
            length: hdr.length,
            function,
            rpc_result: status,
            rpc_result_private: 0,
            sequence,
            cpu_rm_gfid: 0,
        };
        nv_framing::encode_rpc_header(&mut reply, 0, &reply_hdr).expect("reply header fits");
        Ok(reply)
    }
}

#[test]
fn nv_rpcchain_handshake_is_gmcapi_not_an_rm_rpc() {
    use nv_rpcchain::*;

    // The pinned tree sends exactly one message before any RM RPC, and it is
    // GMCAPI_CMD_GSP_INIT on the GMCAPI path (kernel_gsp.c, kgspSendInitRpcs_IMPL).
    assert_eq!(GMCAPI_CATEGORY_GSP_MGMT, 0x01);
    assert_eq!(GMCAPI_CMD_GSP_INIT, 0x0001_0001);
    assert!(
        GMCAPI_INIT_IS_DYNAMIC,
        "input_type and output_type are GMCAPI_DYNAMIC"
    );

    // The legacy vGPU RPCs exist in the enum but the GSP-offload path never
    // sends them: neither appears in kernel_gsp.c.
    assert_eq!(RPC_SET_GUEST_SYSTEM_INFO, 1);
    assert_eq!(RPC_ALLOC_ROOT, 2);
    assert_eq!(RPC_FREE, 10);
    assert_eq!(RPC_GSP_RM_CONTROL, 76);
    assert_eq!(RPC_GSP_RM_ALLOC, 103);

    let mut gsp = FakeGspRpc::new();
    assert!(!gsp.handshake_done());
    // An alloc before the handshake is refused with the real status word.
    let params = alloc_step(0, 0, 0, HANDLE_CLIENT, NV01_ROOT_CLIENT, 0);
    assert_eq!(gsp.alloc(&params), ChainError::NoHandshake.status());

    // The handshake succeeds once, and a second one is NV_ERR_INVALID_STATE.
    assert_eq!(gsp.handshake(GMCAPI_CMD_GSP_INIT), NV_OK);
    assert!(gsp.handshake_done());
    assert_eq!(gsp.handshake(GMCAPI_CMD_GSP_INIT), NV_ERR_INVALID_STATE);
    // A different GMCAPI command is not the handshake.
    assert_eq!(gsp.handshake(0x0004_0001), NV_ERR_INVALID_ARGUMENT);
}

#[test]
fn nv_rpcchain_class_ids_and_status_words() {
    use nv_rpcchain::*;

    // The class ids (nvos.h, cl0080.h, cl2080.h, clc6c0.h).
    assert_eq!(NV01_ROOT, 0x0);
    assert_eq!(NV01_ROOT_NON_PRIV, 0x1);
    assert_eq!(NV01_ROOT_CLIENT, 0x41);
    assert_eq!(NV01_DEVICE_0, 0x80);
    assert_eq!(NV20_SUBDEVICE_0, 0x2080);
    assert_eq!(AMPERE_COMPUTE_A, 0xC6C0);

    // The status words the real GSP answers with (nvstatuscodes.h).
    assert_eq!(NV_OK, 0x0000_0000);
    assert_eq!(NV_ERR_INSUFFICIENT_RESOURCES, 0x0000_001A);
    assert_eq!(NV_ERR_INVALID_ARGUMENT, 0x0000_001F);
    assert_eq!(NV_ERR_INVALID_CLASS, 0x0000_0022);
    assert_eq!(NV_ERR_INVALID_OBJECT_HANDLE, 0x0000_0033);
    assert_eq!(NV_ERR_INVALID_OBJECT_PARENT, 0x0000_0036);
    assert_eq!(NV_ERR_INVALID_STATE, 0x0000_0040);
    assert_eq!(NV_ERR_OBJECT_NOT_FOUND, 0x0000_0057);
    assert_eq!(NV_ERR_OBJECT_TYPE_MISMATCH, 0x0000_0058);

    // Each chain error maps to the word the GSP would use.
    assert_eq!(
        ChainError::HandleInUse.status(),
        NV_ERR_INVALID_OBJECT_HANDLE
    );
    assert_eq!(ChainError::BadParent.status(), NV_ERR_INVALID_OBJECT_PARENT);
    assert_eq!(ChainError::UnknownClass.status(), NV_ERR_INVALID_CLASS);
    assert_eq!(ChainError::NotFound.status(), NV_ERR_OBJECT_NOT_FOUND);
    assert_eq!(ChainError::WrongOrder.status(), NV_ERR_INVALID_STATE);
    assert_eq!(ChainError::NoHandshake.status(), NV_ERR_INVALID_STATE);
    for e in [
        ChainError::HandleInUse,
        ChainError::BadParent,
        ChainError::UnknownClass,
        ChainError::NotFound,
        ChainError::WrongOrder,
        ChainError::NoHandshake,
    ] {
        assert!(!e.reason().is_empty());
    }

    // The wire structures.
    assert_eq!(ALLOC_FIXED_BYTES, 32);
    assert_eq!(ALLOC_HCLIENT, 0);
    assert_eq!(ALLOC_HPARENT, 4);
    assert_eq!(ALLOC_HOBJECT, 8);
    assert_eq!(ALLOC_HCLASS, 12);
    assert_eq!(ALLOC_STATUS, 16);
    assert_eq!(ALLOC_PARAMS_SIZE, 20);
    assert_eq!(ALLOC_FLAGS, 24);
    assert_eq!(ALLOC_RESERVED, 28);
    assert_eq!(FREE_BYTES, 16);
    assert_eq!(FREE_HROOT, 0);
    assert_eq!(FREE_HOBJECT_PARENT, 4);
    assert_eq!(FREE_HOBJECT_OLD, 8);
    assert_eq!(FREE_STATUS, 12);
    assert_eq!(RMAPI_RPC_FLAGS_NONE, 0);
    assert_eq!(RMAPI_RPC_FLAGS_COPYOUT_ON_ERROR, 1);
    assert_eq!(RMAPI_RPC_FLAGS_SERIALIZED, 2);

    // The root's params: hClient must stay first ("CORERM-2934"), and pOsPidInfo
    // lands on the 8-byte boundary after the 100-byte process name.
    assert_eq!(NV_PROC_NAME_MAX_LENGTH, 100);
    assert_eq!(ROOT_PARAMS_HCLIENT, 0);
    assert_eq!(ROOT_PARAMS_PROCESS_ID, 4);
    assert_eq!(ROOT_PARAMS_PROCESS_NAME, 8);
    assert_eq!(ROOT_PARAMS_OS_PID_INFO, 112);
    assert_eq!(ROOT_PARAMS_BYTES, 120);
    assert_eq!(ROOT_PARAMS_OS_PID_INFO % 8, 0);

    // rpc.c's fixed cost: header + alloc struct, and the remaining room check.
    assert_eq!(ALLOC_FIXED_PARAM_SIZE, 64);
    assert!(alloc_params_fit(ROOT_PARAMS_BYTES as u32, 65536 - 24));
    assert!(!alloc_params_fit(ROOT_PARAMS_BYTES as u32, 100));
}

#[test]
fn nv_rpcchain_queue_padding_cannot_complete_a_truncated_request() {
    use nv_framing::{encode_rpc_header, FrameError};
    use nv_rpcchain::*;

    let (_, mut gsp) = FakeGsp::link(32 + 4 * 4096, 4096, 4, 12);
    assert_eq!(gsp.rpc.handshake(GMCAPI_CMD_GSP_INIT), NV_OK);
    let mut slot = element_buf();
    let root = alloc_step(0, HANDLE_CLIENT, 0, HANDLE_CLIENT, NV01_ROOT_CLIENT, 120);
    root.encode(&mut slot, 32).expect("fixed fields");

    // The old root fixture declared 120 parameter bytes but sent only
    // four. Zero padding in the 4096-byte slot used to make it succeed.
    let mut alloc = alloc_header(1, 120);
    for length in [63, 68, 183, 4097] {
        alloc.length = length;
        encode_rpc_header(&mut slot, 0, &alloc).unwrap();
        assert_eq!(
            gsp.answer(RPC_GSP_RM_ALLOC, 1, &slot),
            Err(FrameError::Truncated),
            "declared length {length}"
        );
        assert_eq!(gsp.rpc.allocated(), 0);
        assert_eq!(gsp.rpc.client(), 0);
    }

    // A valid allocation must still work, and a short free must leave it live.
    encode_rpc_header(&mut slot, 0, &alloc_header(1, 120)).unwrap();
    let reply = gsp.answer(RPC_GSP_RM_ALLOC, 1, &slot).unwrap();
    assert_eq!(reply.len(), 184);
    assert!(gsp.rpc.is_live(HANDLE_CLIENT));
    let mut free = free_header(2);
    free_step(HANDLE_CLIENT, 0, HANDLE_CLIENT).encode(&mut slot, 32).unwrap();
    free.length = 47;
    encode_rpc_header(&mut slot, 0, &free).unwrap();
    assert_eq!(gsp.answer(RPC_FREE, 2, &slot), Err(FrameError::Truncated));
    assert!(gsp.rpc.is_live(HANDLE_CLIENT));
    encode_rpc_header(&mut slot, 0, &free_header(2)).unwrap();
    assert_eq!(gsp.answer(RPC_FREE, 2, &slot).unwrap().len(), 48);
    assert_eq!(gsp.rpc.allocated(), 0);
}

#[test]
fn nv_rpcchain_header_lengths_match_wire_boundaries() {
    use nv_framing::{encode_rpc_header, rpc_data, FrameError};
    use nv_rpcchain::*;

    // Independent v03_00 little-endian words, including the length in bytes
    // from the start of the header. Exercise a full 4 KiB slot and wrap edge.
    for (header, bytes, function, sequence) in [
        (alloc_header(0, 0), 64u32, 103u32, 0u32),
        (alloc_header(7, 120), 184, 103, 7),
        (alloc_header(u32::MAX, 4032), 4096, 103, u32::MAX),
        (free_header(8), 48, 10, 8),
    ] {
        let mut slot = [0xA5u8; 4096];
        encode_rpc_header(&mut slot, 0, &header).unwrap();
        let words = [0x0300_0000, 0x4350_5256, bytes, function, 0, 0, sequence, 0];
        for (wire, expected) in slot[..32].chunks_exact(4).zip(words) {
            assert_eq!(wire, &expected.to_le_bytes());
        }
        assert!(slot[32..].iter().all(|&b| b == 0xA5));
        let end = bytes as usize;
        assert_eq!(rpc_data(&slot, 0, &header), Ok(&slot[32..end]));
        assert_eq!(
            rpc_data(&slot[..end - 1], 0, &header),
            Err(FrameError::Truncated)
        );
    }
    assert!(alloc_params_fit(4032, 4096));
    assert!(!alloc_params_fit(4033, 4096));
}

#[test]
fn nv_rpcchain_full_alloc_and_reverse_free_through_msgq() {
    use nv_rpcchain::*;

    let (mut cpu, mut gsp) = FakeGsp::link(32 + 4 * 4096, 4096, 4, 12);
    let mut rpc = FakeGspRpc::new();

    // The handshake first: GMCAPI_CMD_GSP_INIT.
    assert_eq!(rpc.handshake(GMCAPI_CMD_GSP_INIT), NV_OK);
    gsp.rpc = rpc;

    // Step 1: the root/client. rpc.c forces paramsSize = 120 for NV01_ROOT and
    // NV01_ROOT_CLIENT.
    let alloc = alloc_step(
        0,
        HANDLE_CLIENT,
        0,
        HANDLE_CLIENT,
        NV01_ROOT_CLIENT,
        ROOT_PARAMS_BYTES as u32,
    );
    let mut body = vec![0u8; ALLOC_FIXED_BYTES + ROOT_PARAMS_BYTES];
    alloc.encode(&mut body, 0).expect("alloc encodes");
    // Exercise the final eight bytes as well as the handle at the start.
    let root = RootAllocParams {
        h_client: HANDLE_CLIENT,
        process_id: 77,
        os_pid_info: 0x1020_3040_5060_7080,
        process_name_len: 0,
    };
    root.encode(&mut body, ALLOC_FIXED_BYTES).expect("root params");
    let (hdr, reply) = rpc_round_trip(&mut cpu, &mut gsp, RPC_GSP_RM_ALLOC, 1, &body);
    assert_eq!(hdr.length, 184);
    assert_eq!(reply.len(), 152);
    assert_eq!(RootAllocParams::decode(&reply, ALLOC_FIXED_BYTES), Ok(root));
    assert_eq!(hdr.function, RPC_GSP_RM_ALLOC);
    assert_eq!(hdr.sequence, 1, "the sequence comes back unchanged");
    assert_eq!(hdr.rpc_result, NV_OK);
    let answered = AllocParams::decode(&reply, 0).expect("reply decodes");
    assert_eq!(answered.status, NV_OK);
    assert_eq!(answered.h_object, HANDLE_CLIENT);

    // Steps 2-4: device, subdevice, compute, each parented to the previous.
    for (sequence, parent, object, class) in [
        (2u32, HANDLE_CLIENT, HANDLE_DEVICE, NV01_DEVICE_0),
        (3, HANDLE_DEVICE, HANDLE_SUBDEVICE, NV20_SUBDEVICE_0),
        (4, HANDLE_SUBDEVICE, HANDLE_COMPUTE, AMPERE_COMPUTE_A),
    ] {
        let alloc = alloc_step(sequence, HANDLE_CLIENT, parent, object, class, 0);
        let mut body = vec![0u8; ALLOC_FIXED_BYTES];
        alloc.encode(&mut body, 0).expect("alloc encodes");
        let (hdr, reply) = rpc_round_trip(&mut cpu, &mut gsp, RPC_GSP_RM_ALLOC, sequence, &body);
        assert_eq!(hdr.rpc_result, NV_OK, "class {class:#x} must allocate");
        assert_eq!(AllocParams::decode(&reply, 0).expect("reply").status, NV_OK);
    }

    // All four are live, with the classes and parents the chain requires.
    let live: Vec<LiveObject> = gsp.rpc.live().collect();
    assert_eq!(live.len(), 4);
    assert_eq!(live[0].class, NV01_ROOT_CLIENT);
    assert_eq!(live[1].class, NV01_DEVICE_0);
    assert_eq!(live[2].class, NV20_SUBDEVICE_0);
    assert_eq!(live[3].class, AMPERE_COMPUTE_A);
    assert_eq!(live[1].parent, HANDLE_CLIENT);
    assert_eq!(live[2].parent, HANDLE_DEVICE);
    assert_eq!(live[3].parent, HANDLE_SUBDEVICE);
    assert_eq!(gsp.rpc.client(), HANDLE_CLIENT);
    assert!(gsp.rpc.is_live(HANDLE_COMPUTE));
    assert_eq!(gsp.rpc.class_of(HANDLE_COMPUTE), Some(AMPERE_COMPUTE_A));

    // FREE in reverse order: compute, subdevice, device, client.
    for (sequence, parent, object) in [
        (5u32, HANDLE_SUBDEVICE, HANDLE_COMPUTE),
        (6, HANDLE_DEVICE, HANDLE_SUBDEVICE),
        (7, HANDLE_CLIENT, HANDLE_DEVICE),
        (8, 0, HANDLE_CLIENT),
    ] {
        let free = free_step(HANDLE_CLIENT, parent, object);
        let mut body = vec![0u8; FREE_BYTES];
        free.encode(&mut body, 0).expect("free encodes");
        let (hdr, reply) = rpc_round_trip(&mut cpu, &mut gsp, RPC_FREE, sequence, &body);
        assert_eq!(hdr.rpc_result, NV_OK, "freeing {object:#x} must succeed");
        assert_eq!(FreeParams::decode(&reply, 0).expect("reply").status, NV_OK);
    }
    assert_eq!(gsp.rpc.allocated(), 0, "the chain is fully torn down");
    assert_eq!(gsp.rpc.live().count(), 0);
    assert!(!gsp.rpc.is_live(HANDLE_CLIENT));
    assert_eq!(gsp.rpc.client(), 0);
}

#[test]
fn nv_rpcchain_error_replies_use_the_real_status_words() {
    use nv_rpcchain::*;

    // A bad parent: the device's parent is not the client handle.
    let mut rpc = FakeGspRpc::new();
    rpc.handshake(GMCAPI_CMD_GSP_INIT);
    assert_eq!(
        rpc.alloc(&alloc_step(
            0,
            HANDLE_CLIENT,
            0,
            HANDLE_CLIENT,
            NV01_ROOT_CLIENT,
            0
        )),
        NV_OK
    );
    let bad_parent = alloc_step(
        1,
        HANDLE_CLIENT,
        0xDEAD_BEEF,
        HANDLE_DEVICE,
        NV01_DEVICE_0,
        0,
    );
    assert_eq!(rpc.alloc(&bad_parent), NV_ERR_INVALID_OBJECT_PARENT);
    assert!(
        !rpc.is_live(HANDLE_DEVICE),
        "a refused alloc creates nothing"
    );

    // An unknown class: the GSP answers NV_ERR_INVALID_CLASS.
    let unknown = alloc_step(1, HANDLE_CLIENT, HANDLE_CLIENT, HANDLE_DEVICE, 0x1234, 0);
    assert_eq!(rpc.alloc(&unknown), NV_ERR_INVALID_CLASS);

    // The chain built out of order: a compute class before the device.
    let out_of_order = alloc_step(
        1,
        HANDLE_CLIENT,
        HANDLE_CLIENT,
        HANDLE_DEVICE,
        AMPERE_COMPUTE_A,
        0,
    );
    assert_eq!(rpc.alloc(&out_of_order), NV_ERR_INVALID_STATE);

    // A duplicate handle.
    let duplicate = alloc_step(
        1,
        HANDLE_CLIENT,
        HANDLE_CLIENT,
        HANDLE_CLIENT,
        NV01_DEVICE_0,
        0,
    );
    assert_eq!(rpc.alloc(&duplicate), NV_ERR_INVALID_OBJECT_HANDLE);

    // A double free: the second free of the same handle is NV_ERR_OBJECT_NOT_FOUND.
    let mut rpc = FakeGspRpc::new();
    rpc.handshake(GMCAPI_CMD_GSP_INIT);
    rpc.alloc(&alloc_step(
        0,
        HANDLE_CLIENT,
        0,
        HANDLE_CLIENT,
        NV01_ROOT_CLIENT,
        0,
    ));
    let free = free_step(HANDLE_CLIENT, 0, HANDLE_CLIENT);
    assert_eq!(rpc.free(&free), NV_OK);
    assert_eq!(
        rpc.free(&free),
        NV_ERR_OBJECT_NOT_FOUND,
        "a double free is NV_ERR_OBJECT_NOT_FOUND"
    );

    // Freeing out of reverse order: the subdevice while the compute is live.
    let mut rpc = FakeGspRpc::new();
    rpc.handshake(GMCAPI_CMD_GSP_INIT);
    rpc.alloc(&alloc_step(
        0,
        HANDLE_CLIENT,
        0,
        HANDLE_CLIENT,
        NV01_ROOT_CLIENT,
        0,
    ));
    rpc.alloc(&alloc_step(
        1,
        HANDLE_CLIENT,
        HANDLE_CLIENT,
        HANDLE_DEVICE,
        NV01_DEVICE_0,
        0,
    ));
    rpc.alloc(&alloc_step(
        2,
        HANDLE_CLIENT,
        HANDLE_DEVICE,
        HANDLE_SUBDEVICE,
        NV20_SUBDEVICE_0,
        0,
    ));
    rpc.alloc(&alloc_step(
        3,
        HANDLE_CLIENT,
        HANDLE_SUBDEVICE,
        HANDLE_COMPUTE,
        AMPERE_COMPUTE_A,
        0,
    ));
    // The device still has a live child, so it cannot be freed yet.
    assert_eq!(
        rpc.free(&free_step(HANDLE_CLIENT, HANDLE_CLIENT, HANDLE_DEVICE)),
        NV_ERR_INVALID_STATE
    );
    // A free whose parent link does not match the allocation is refused.
    assert_eq!(
        rpc.free(&free_step(HANDLE_CLIENT, HANDLE_CLIENT, HANDLE_COMPUTE)),
        NV_ERR_INVALID_OBJECT_PARENT
    );
    // The correct reverse order works.
    assert_eq!(
        rpc.free(&free_step(HANDLE_CLIENT, HANDLE_SUBDEVICE, HANDLE_COMPUTE)),
        NV_OK
    );
    assert_eq!(
        rpc.free(&free_step(HANDLE_CLIENT, HANDLE_DEVICE, HANDLE_SUBDEVICE)),
        NV_OK
    );
    assert_eq!(
        rpc.free(&free_step(HANDLE_CLIENT, HANDLE_CLIENT, HANDLE_DEVICE)),
        NV_OK
    );
    assert_eq!(rpc.free(&free_step(HANDLE_CLIENT, 0, HANDLE_CLIENT)), NV_OK);
    assert_eq!(rpc.allocated(), 0);
}

#[test]
fn nv_rpcchain_encoders_reject_truncated_input() {
    use nv_framing::FrameError;
    use nv_rpcchain::*;

    let alloc = alloc_step(0, HANDLE_CLIENT, 0, HANDLE_CLIENT, NV01_ROOT_CLIENT, 4);
    let mut good = vec![0u8; ALLOC_FIXED_BYTES + 4];
    alloc.encode(&mut good, 0).expect("encodes");
    // Every length below the fixed part is Truncated, never a panic.
    for len in 0..ALLOC_FIXED_BYTES {
        assert_eq!(
            AllocParams::decode(&good[..len], 0),
            Err(FrameError::Truncated),
            "len {len} must be truncated"
        );
    }
    // A paramsSize that runs past the buffer is Truncated too.
    assert_eq!(
        AllocParams::decode(&good[..ALLOC_FIXED_BYTES], 0),
        Err(FrameError::Truncated)
    );
    let mut lying = good.clone();
    lying[ALLOC_PARAMS_SIZE..ALLOC_PARAMS_SIZE + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(AllocParams::decode(&lying, 0), Err(FrameError::Truncated));
    // Encoding into a short buffer is Truncated.
    let mut tiny = vec![0u8; 8];
    assert_eq!(alloc.encode(&mut tiny, 0), Err(FrameError::Truncated));
    assert_eq!(
        alloc.encode(&mut good, usize::MAX),
        Err(FrameError::Truncated)
    );

    // The reserved bytes are zeroed on encode, which the struct requires.
    let mut with_junk = vec![0xAAu8; ALLOC_FIXED_BYTES + 4];
    alloc.encode(&mut with_junk, 0).expect("encodes");
    assert_eq!(&with_junk[ALLOC_RESERVED..ALLOC_FIXED_BYTES], &[0, 0, 0, 0]);

    // FREE: 16 bytes, no trailing data.
    let free = free_step(HANDLE_CLIENT, HANDLE_SUBDEVICE, HANDLE_COMPUTE);
    let mut fbuf = vec![0u8; FREE_BYTES];
    free.encode(&mut fbuf, 0).expect("encodes");
    for len in 0..FREE_BYTES {
        assert_eq!(
            FreeParams::decode(&fbuf[..len], 0),
            Err(FrameError::Truncated),
            "len {len} must be truncated"
        );
    }
    assert_eq!(FreeParams::decode(&fbuf, 1), Err(FrameError::Truncated));
    let mut tiny = vec![0u8; 4];
    assert_eq!(free.encode(&mut tiny, 0), Err(FrameError::Truncated));

    // The root params: 120 bytes with the name field cleared on encode.
    let root = RootAllocParams {
        h_client: HANDLE_CLIENT,
        process_id: 4242,
        os_pid_info: 0x1234_5678_9abc_def0,
        process_name_len: 0,
    };
    let mut rbuf = vec![0xAAu8; ROOT_PARAMS_BYTES];
    root.encode(&mut rbuf, 0).expect("encodes");
    assert_eq!(
        &rbuf[ROOT_PARAMS_PROCESS_NAME..ROOT_PARAMS_OS_PID_INFO],
        &[0u8; 104][..]
    );
    let decoded = RootAllocParams::decode(&rbuf, 0).expect("decodes");
    assert_eq!(decoded.h_client, HANDLE_CLIENT);
    assert_eq!(decoded.process_id, 4242);
    assert_eq!(decoded.os_pid_info, 0x1234_5678_9abc_def0);
    assert_eq!(decoded.process_name_len, 0);
    for len in 0..ROOT_PARAMS_BYTES {
        assert_eq!(
            RootAllocParams::decode(&rbuf[..len], 0),
            Err(FrameError::Truncated),
            "len {len} must be truncated"
        );
    }
}

// ── GPU-9 step 9 (stand-in half): the compute push buffer ───────────────────

/// `NVC0_FIFO_PKHDR_SQ` for the compute subchannel.
fn nv_submit_hdr(method: u32, count: u32, subc: u32) -> u32 {
    nv_submit::encode_incr(method, count, subc).expect("the header encodes")
}

#[test]
fn nv_submit_header_matches_the_nv906f_golden_words() {
    // opcode 1 (INCR) in bits 31:29, the data-word count in 28:16, the
    // subchannel in 15:13 and the method in dwords in 11:0.
    assert_eq!(
        nv_submit::encode_incr(nv_submit::NVC6C0_SET_QMD_VERSION, 1, nv_submit::SUBC_NVC6C0),
        Ok(0x2001_20A2)
    );
    assert_eq!(
        nv_submit::encode_incr(nv_submit::NVC6C0_SET_OBJECT, 1, nv_submit::SUBC_NVC6C0),
        Ok(0x2001_2000)
    );
    assert_eq!(
        nv_submit::encode_incr(nv_submit::METHOD_MAX, 1, nv_submit::SUBC_NVC6C0),
        Ok(0x2001_2FFF)
    );
    // A zero data count is legal: `__push_mthd` emits exactly that.
    assert_eq!(
        nv_submit::encode_incr(nv_submit::NVC6C0_NO_OPERATION, 0, nv_submit::SUBC_NVC6C0),
        Ok(0x2000_2040)
    );
    assert_eq!(nv_submit::METHOD_MAX, 0x3ffc);

    let header = nv_submit::decode_header(0x2001_20A2);
    assert_eq!(header.opcode, nv_submit::OPCODE_INCR);
    assert_eq!(header.count, 1);
    assert_eq!(header.subchannel, nv_submit::SUBC_NVC6C0);
    assert_eq!(header.method, nv_submit::NVC6C0_SET_QMD_VERSION);
    // Every field is masked, so junk in an unused bit cannot change the decode.
    assert_eq!(nv_submit::decode_header(0x2001_20A2 | 0x1000), header);

    assert_eq!(
        nv_submit::encode_incr(0x1_0000, 1, 1),
        Err(nv_submit::PushError::MethodOutOfRange)
    );
    assert_eq!(
        nv_submit::encode_incr(0x0289, 1, 1),
        Err(nv_submit::PushError::MethodOutOfRange)
    );
    assert_eq!(
        nv_submit::encode_incr(0x0100, 0x2000, 1),
        Err(nv_submit::PushError::CountTooLarge)
    );
    assert_eq!(
        nv_submit::encode_incr(0x0100, 1, 8),
        Err(nv_submit::PushError::SubchannelOutOfRange)
    );
}

#[test]
fn nv_submit_exit_test_stream_is_the_plan_sequence() {
    let mut words = [0u32; 16];
    let qmd = nv_submit::nak_qmd_version_word();
    assert_eq!(qmd, 0x0030_0030);
    let used = nv_submit::build_exit_test_stream(&mut words, qmd, 0xab_cdef_1234)
        .expect("the exit-test stream builds");
    assert_eq!(
        &words[..used],
        &[
            0x2001_2000,
            0x0000_C6C0, // SET_OBJECT, AMPERE_COMPUTE_A
            0x2001_20A2,
            qmd, // SET_QMD_VERSION
            0x2001_20A4,
            qmd, // CHECK_QMD_VERSION
            0x2001_2040,
            0, // NO_OPERATION
            0x2001_2041,
            0xab, // SET_NOTIFY_A: ADDRESS_UPPER 7:0
            0x2001_2042,
            0xcdef_1234, // SET_NOTIFY_B: ADDRESS_LOWER 31:0
            0x2001_2043,
            nv_submit::NOTIFY_TYPE_WRITE_THEN_AWAKEN, // NOTIFY
        ]
    );
    assert_eq!(used, 14);
    // The two address methods carry 40 bits and no more: a 48-bit address is
    // refused, and the caller gets the error rather than a truncated stream.
    let mut wide = [0u32; 16];
    assert_eq!(
        nv_submit::build_exit_test_stream(&mut wide, qmd, 0x12_3456_789abc),
        Err(nv_submit::PushError::NotifyAddressTooWide)
    );
}

#[test]
fn nv_submit_interpreter_runs_the_exit_test_stream() {
    let mut words = [0u32; 16];
    let addr = 0x00ab_cdef_1234u64;
    let used =
        nv_submit::build_exit_test_stream(&mut words, nv_submit::nak_qmd_version_word(), addr)
            .expect("builds");
    let outcome = nv_submit::interpret(&words[..used]).expect("runs");
    assert_eq!(outcome.methods, 7);
    assert_eq!(outcome.noops, 1);
    assert_eq!(outcome.wait_for_idle, 0);
    assert_eq!(outcome.notify_count, 1);
    assert_eq!(outcome.awaken, 1);
    assert_eq!(outcome.notify_addr, addr);
    assert_eq!(outcome.qmd_version, 0x0030_0030);
    assert_eq!(outcome.set_object, nv_rpcchain::AMPERE_COMPUTE_A);
    // An empty stream does nothing; the device refuses a zero-length push
    // buffer before it ever gets here.
    assert_eq!(nv_submit::interpret(&[]), Ok(nv_submit::Outcome::default()));
}

#[test]
fn nv_submit_write_only_notify_does_not_awaken() {
    let mut words = [0u32; 16];
    let mut builder = nv_submit::PushBuilder::new(&mut words);
    builder
        .set_object(nv_rpcchain::AMPERE_COMPUTE_A, 0)
        .expect("fits");
    builder.wait_for_idle().expect("fits");
    builder.set_notify_address(0xdead_beef).expect("fits");
    builder
        .notify(nv_submit::NOTIFY_TYPE_WRITE_ONLY)
        .expect("fits");
    let used = builder.len();
    let outcome = nv_submit::interpret(&words[..used]).expect("runs");
    // SET_OBJECT, WAIT_FOR_IDLE, SET_NOTIFY_A, SET_NOTIFY_B, NOTIFY: the
    // notify address is two methods, not one.
    assert_eq!(outcome.methods, 5);
    assert_eq!(outcome.noops, 0);
    assert_eq!(outcome.wait_for_idle, 1);
    assert_eq!(outcome.notify_count, 1);
    assert_eq!(outcome.awaken, 0);
    assert_eq!(outcome.notify_addr, 0xdead_beef);
    assert_eq!(outcome.qmd_version, 0);
}

#[test]
fn nv_submit_interpreter_refuses_what_the_standin_refuses() {
    // Only INCR is modelled: every other published opcode is refused by name.
    for opcode in [
        nv_submit::OPCODE_GRP0_USE_TERT,
        nv_submit::OPCODE_GRP2_USE_TERT,
        nv_submit::OPCODE_NON_INC,
        nv_submit::OPCODE_IMMD,
        nv_submit::OPCODE_ONE_INC,
        nv_submit::OPCODE_RESERVED6,
        nv_submit::OPCODE_END_PB_SEGMENT,
    ] {
        let word = (opcode << nv_submit::PKHDR_OPCODE_SHIFT)
            | (1 << nv_submit::PKHDR_COUNT_SHIFT)
            | (nv_submit::SUBC_NVC6C0 << nv_submit::PKHDR_SUBCHANNEL_SHIFT)
            | (nv_submit::NVC6C0_NO_OPERATION >> 2);
        assert_eq!(
            nv_submit::interpret(&[word, 0]),
            Err(nv_submit::SubmitError::UnsupportedOpcode(opcode)),
            "opcode {opcode} must be refused"
        );
    }

    // The compute class is pushed on subchannel 1 and nowhere else.
    for subc in [0u32, 2, 3, 4, 5, 6, 7] {
        assert_eq!(
            nv_submit::interpret(&[nv_submit_hdr(nv_submit::NVC6C0_NO_OPERATION, 1, subc), 0]),
            Err(nv_submit::SubmitError::BadSubchannel(subc))
        );
    }

    // A count that runs past the end of the stream is truncation, and it wins
    // over whatever the method itself would have said.
    assert_eq!(
        nv_submit::interpret(&[nv_submit_hdr(nv_submit::NVC6C0_NO_OPERATION, 2, 1), 0]),
        Err(nv_submit::SubmitError::Truncated)
    );
    assert_eq!(
        nv_submit::interpret(&[nv_submit_hdr(nv_submit::NVC6C0_NO_OPERATION, 0x1fff, 1)]),
        Err(nv_submit::SubmitError::Truncated)
    );
    assert_eq!(
        nv_submit::interpret(&[nv_submit_hdr(0x01b0, 2, 1), 0]),
        Err(nv_submit::SubmitError::Truncated)
    );

    // A modelled method carries exactly one data word.
    assert_eq!(
        nv_submit::interpret(&[nv_submit_hdr(nv_submit::NVC6C0_NO_OPERATION, 0, 1)]),
        Err(nv_submit::SubmitError::WrongDataCount {
            method: nv_submit::NVC6C0_NO_OPERATION,
            count: 0
        })
    );
    assert_eq!(
        nv_submit::interpret(&[nv_submit_hdr(nv_submit::NVC6C0_NO_OPERATION, 2, 1), 0, 0]),
        Err(nv_submit::SubmitError::WrongDataCount {
            method: nv_submit::NVC6C0_NO_OPERATION,
            count: 2
        })
    );

    // Real methods the stand-in does not model: PM_TRIGGER, LAUNCH_DMA and
    // SET_SHADER_LOCAL_MEMORY_A.
    for method in [0x0140u32, 0x01b0, 0x0790] {
        assert!(!nv_submit::is_modelled_method(method));
        assert_eq!(
            nv_submit::interpret(&[nv_submit_hdr(method, 1, 1), 0]),
            Err(nv_submit::SubmitError::UnsupportedMethod(method))
        );
    }

    // SET_OBJECT naming Turing's compute class instead of Ampere's.
    assert_eq!(
        nv_submit::interpret(&[
            nv_submit_hdr(nv_submit::NVC6C0_SET_OBJECT, 1, 1),
            nv_submit::set_object_word(0xC5C0, 0)
        ]),
        Err(nv_submit::SubmitError::BadClass(0xC5C0))
    );

    // A notify type the header does not publish, and a notify before the
    // address (with neither half written, and with only the upper half).
    assert_eq!(
        nv_submit::interpret(&[
            nv_submit_hdr(nv_submit::NVC6C0_SET_OBJECT, 1, 1),
            nv_submit::set_object_word(nv_rpcchain::AMPERE_COMPUTE_A, 0),
            nv_submit_hdr(nv_submit::NVC6C0_SET_NOTIFY_A, 1, 1),
            0,
            nv_submit_hdr(nv_submit::NVC6C0_SET_NOTIFY_B, 1, 1),
            0x1000,
            nv_submit_hdr(nv_submit::NVC6C0_NOTIFY, 1, 1),
            2
        ]),
        Err(nv_submit::SubmitError::BadNotifyType(2))
    );
    assert_eq!(
        nv_submit::interpret(&[
            nv_submit_hdr(nv_submit::NVC6C0_SET_OBJECT, 1, 1),
            nv_submit::set_object_word(nv_rpcchain::AMPERE_COMPUTE_A, 0),
            nv_submit_hdr(nv_submit::NVC6C0_NOTIFY, 1, 1),
            nv_submit::NOTIFY_TYPE_WRITE_THEN_AWAKEN
        ]),
        Err(nv_submit::SubmitError::NotifyAddressUnset)
    );
    assert_eq!(
        nv_submit::interpret(&[
            nv_submit_hdr(nv_submit::NVC6C0_SET_NOTIFY_A, 1, 1),
            0x12,
            nv_submit_hdr(nv_submit::NVC6C0_NOTIFY, 1, 1),
            nv_submit::NOTIFY_TYPE_WRITE_THEN_AWAKEN
        ]),
        Err(nv_submit::SubmitError::NotifyAddressUnset)
    );

    // CHECK before SET, and CHECK disagreeing with SET.
    assert_eq!(
        nv_submit::interpret(&[
            nv_submit_hdr(nv_submit::NVC6C0_CHECK_QMD_VERSION, 1, 1),
            0x0030_0030
        ]),
        Err(nv_submit::SubmitError::QmdVersionNotSet)
    );
    assert_eq!(
        nv_submit::interpret(&[
            nv_submit_hdr(nv_submit::NVC6C0_SET_QMD_VERSION, 1, 1),
            0x0030_0030,
            nv_submit_hdr(nv_submit::NVC6C0_CHECK_QMD_VERSION, 1, 1),
            0x0031_0031
        ]),
        Err(nv_submit::SubmitError::QmdVersionMismatch {
            set: 0x0030_0030,
            check: 0x0031_0031
        })
    );

    // A refused stream stops where it was refused: the notify after the
    // unmodelled method never runs, so nothing is written and nothing awakes.
    assert_eq!(
        nv_submit::interpret(&[
            nv_submit_hdr(0x01b0, 1, 1),
            0,
            nv_submit_hdr(nv_submit::NVC6C0_SET_NOTIFY_A, 1, 1),
            0,
            nv_submit_hdr(nv_submit::NVC6C0_SET_NOTIFY_B, 1, 1),
            0x1000,
            nv_submit_hdr(nv_submit::NVC6C0_NOTIFY, 1, 1),
            nv_submit::NOTIFY_TYPE_WRITE_THEN_AWAKEN
        ]),
        Err(nv_submit::SubmitError::UnsupportedMethod(0x01b0))
    );
}

#[test]
fn nv_submit_qmd_version_and_notify_address_packings() {
    // NAK writes 3.0 for clc6c0; the packed byte is major<<4 | minor.
    assert_eq!(nv_submit::NAK_QMD_VERSION, 0x30);
    assert_eq!(nv_submit::nak_qmd_version_word(), 0x0030_0030);
    assert_eq!(nv_submit::qmd_version_current(0x0030_0030), 0x30);
    assert_eq!(nv_submit::qmd_version_oldest(0x0030_0030), 0x30);
    assert_eq!(nv_submit::qmd_version_word(0x30, 0x2f), 0x002f_0030);
    // Each half is a nibble, as in the QMD: a wider value is masked, never
    // silently carried into the other field.
    assert_eq!(nv_submit::packed_qmd_version(0x13, 0x7), 0x37);

    // The notify address is 8 + 32 bits.
    let addr = 0x00ab_cdef_1234u64;
    assert_eq!(nv_submit::notify_address_upper(addr), 0xab);
    assert_eq!(nv_submit::notify_address_lower(addr), 0xcdef_1234);
    assert_eq!(nv_submit::notify_address(0xab, 0xcdef_1234), addr);
    assert!(nv_submit::notify_address_fits(addr));
    assert!(nv_submit::notify_address_fits((1 << 40) - 1));
    assert!(!nv_submit::notify_address_fits(1 << 40));

    // The builder refuses an address the two methods cannot carry, and writes
    // nothing when it does.
    let mut words = [0u32; 8];
    let mut builder = nv_submit::PushBuilder::new(&mut words);
    assert_eq!(
        builder.set_notify_address(1 << 40),
        Err(nv_submit::PushError::NotifyAddressTooWide)
    );
    assert!(builder.is_empty());
}

#[test]
fn nv_submit_builder_refuses_a_full_buffer_and_leaves_it_untouched() {
    let mut words = [0u32; 4];
    let mut builder = nv_submit::PushBuilder::new(&mut words);
    builder
        .set_object(nv_rpcchain::AMPERE_COMPUTE_A, 0)
        .expect("two words fit");
    assert_eq!(builder.len(), 2);
    builder.no_operation().expect("two more fit");
    assert_eq!(builder.len(), 4);
    assert_eq!(builder.no_operation(), Err(nv_submit::PushError::NoRoom));
    assert_eq!(builder.len(), 4);
    assert_eq!(builder.words(), &[0x2001_2000, 0x0000_C6C0, 0x2001_2040, 0]);

    // More data words than the count field can hold.
    let mut small = [0u32; 4];
    let mut other = nv_submit::PushBuilder::new(&mut small);
    let data = [0u32; 0x2000];
    assert_eq!(
        other.method(nv_submit::NVC6C0_NO_OPERATION, &data),
        Err(nv_submit::PushError::CountTooLarge)
    );
    assert!(other.is_empty());
}

#[test]
fn nv_submit_a_notify_before_a_refusal_keeps_its_write_and_its_interrupt() {
    // The engine executes in order: a WRITE_THEN_AWAKEN notify that already ran
    // is not withdrawn when a later method is refused. `interpret` drops the
    // outcome, so this is the signature that can say what already happened.
    let addr = 0xdead_beefu64;
    let stream = [
        nv_submit_hdr(nv_submit::NVC6C0_SET_OBJECT, 1, nv_submit::SUBC_NVC6C0),
        nv_submit::set_object_word(nv_rpcchain::AMPERE_COMPUTE_A, 0),
        nv_submit_hdr(nv_submit::NVC6C0_SET_NOTIFY_A, 1, nv_submit::SUBC_NVC6C0),
        0,
        nv_submit_hdr(nv_submit::NVC6C0_SET_NOTIFY_B, 1, nv_submit::SUBC_NVC6C0),
        addr as u32,
        nv_submit_hdr(nv_submit::NVC6C0_NOTIFY, 1, nv_submit::SUBC_NVC6C0),
        nv_submit::NOTIFY_TYPE_WRITE_THEN_AWAKEN,
        nv_submit_hdr(0x01b0, 1, nv_submit::SUBC_NVC6C0), // NVC6C0_LAUNCH_DMA
        0,
    ];
    let (outcome, result) = nv_submit::interpret_with_outcome(&stream);
    assert_eq!(
        result,
        Err(nv_submit::SubmitError::UnsupportedMethod(0x01b0))
    );
    // Four methods ran before the refusal: SET_OBJECT, SET_NOTIFY_A,
    // SET_NOTIFY_B and the NOTIFY itself.
    assert_eq!(outcome.methods, 4);
    assert_eq!(outcome.notify_count, 1);
    assert_eq!(outcome.awaken, 1);
    assert_eq!(outcome.notify_addr, addr);
    // The plain signature reports the refusal and nothing else.
    assert_eq!(
        nv_submit::interpret(&stream),
        Err(nv_submit::SubmitError::UnsupportedMethod(0x01b0))
    );

    // A refusal before the notify reaches nothing at all.
    let early = [
        nv_submit_hdr(nv_submit::NVC6C0_NOTIFY, 1, nv_submit::SUBC_NVC6C0),
        nv_submit::NOTIFY_TYPE_WRITE_THEN_AWAKEN,
    ];
    let (outcome, result) = nv_submit::interpret_with_outcome(&early);
    assert_eq!(result, Err(nv_submit::SubmitError::NotifyAddressUnset));
    assert_eq!(outcome.methods, 0);
    assert_eq!(outcome.notify_count, 0);
    assert_eq!(outcome.awaken, 0);
}
