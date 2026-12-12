//! GFX10.3 compute MQD (memory queue descriptor) builder — GPU-7 step 5.
//!
//! A compute queue on GFX10.3 is a 2 KiB descriptor the CP reads on queue
//! create. AIOS builds it in a `Coherent` DMA buffer (`docs/plans/GPU6_DMA_BUFFERS.md`
//! §3), the driver then loads it into the HQD register file the way Linux's
//! `hqd_load_v10_3` does (`drivers/gpu/drm/amd/amdgpu/amdgpu_amdkfd_gfx_v10_3.c:179-274`:
//! copy `cp_mqd_base_addr_lo..cp_hqd_pq_wptr_hi`, enable the doorbell, arm the
//! EOP fetcher, set `CP_HQD_ACTIVE`). This module owns only the *bytes*; the
//! register writes are GPU-7 step 7 and do not exist yet.
//!
//! Every field value below is derived from Linux sources by reading MIT/X11
//! amdgpu code — `drivers/gpu/drm/amd/amdkfd/kfd_mqd_manager_v10.c`
//! (`init_mqd` `:94-162`, `update_mqd` `:170-245`), the register bitfields in
//! `drivers/gpu/drm/amd/include/asic_reg/gc/gc_10_3_0_sh_mask.h`, and the field
//! order in `drivers/gpu/drm/amd/include/v10_structs.h` (`struct
//! v10_compute_mqd`). No firmware blob was read (their licence forbids
//! disassembly, `docs/research/GPU_LICENCES.md` §7.2) and no driver code text
//! is copied — the arithmetic is re-derived, constant by constant.
//!
//! Pure `no_std`: no `crate::` dependencies and no allocator, so
//! `xtask/src/gpu_tests.rs` compiles this exact file and checks it field by
//! field. The kernel does not wire it in yet (no `mod` declaration anywhere).

/// `sizeof(struct v10_compute_mqd)` = 512 u32 words (`v10_structs.h`,
/// `struct v10_compute_mqd` at `:675`, closing `};` at `:1188`).
pub const MQD_WORDS: usize = 512;
/// MQD size in bytes.
pub const MQD_BYTES: usize = MQD_WORDS * 4;

// ---- word offsets inside the struct (v10_structs.h file lines) ----------------

/// `header` — `v10_structs.h:676`.
pub const W_HEADER: usize = 0;
/// `compute_pipelinestat_enable` — `v10_structs.h:687`.
pub const W_COMPUTE_PIPELINESTAT_ENABLE: usize = 11;
/// `compute_perfcount_enable` — `v10_structs.h:688`.
pub const W_COMPUTE_PERFCOUNT_ENABLE: usize = 12;
/// `compute_static_thread_mgmt_se0` — `v10_structs.h:699`.
pub const W_COMPUTE_STATIC_THREAD_MGMT_SE0: usize = 23;
/// `compute_static_thread_mgmt_se1` — `v10_structs.h:700`.
pub const W_COMPUTE_STATIC_THREAD_MGMT_SE1: usize = 24;
/// `compute_static_thread_mgmt_se2` — `v10_structs.h:702`.
pub const W_COMPUTE_STATIC_THREAD_MGMT_SE2: usize = 26;
/// `compute_static_thread_mgmt_se3` — `v10_structs.h:703`.
pub const W_COMPUTE_STATIC_THREAD_MGMT_SE3: usize = 27;
/// `disable_queue` — `v10_structs.h:782`.
pub const W_DISABLE_QUEUE: usize = 106;
/// `cp_mqd_base_addr_lo` — `v10_structs.h:804`.
pub const W_CP_MQD_BASE_ADDR_LO: usize = 128;
/// `cp_mqd_base_addr_hi` — `v10_structs.h:805`.
pub const W_CP_MQD_BASE_ADDR_HI: usize = 129;
/// `cp_hqd_active` — `v10_structs.h:806`.
pub const W_CP_HQD_ACTIVE: usize = 130;
/// `cp_hqd_vmid` — `v10_structs.h:807`.
pub const W_CP_HQD_VMID: usize = 131;
/// `cp_hqd_persistent_state` — `v10_structs.h:808`.
pub const W_CP_HQD_PERSISTENT_STATE: usize = 132;
/// `cp_hqd_pipe_priority` — `v10_structs.h:809`.
pub const W_CP_HQD_PIPE_PRIORITY: usize = 133;
/// `cp_hqd_queue_priority` — `v10_structs.h:810`.
pub const W_CP_HQD_QUEUE_PRIORITY: usize = 134;
/// `cp_hqd_quantum` — `v10_structs.h:811`.
pub const W_CP_HQD_QUANTUM: usize = 135;
/// `cp_hqd_pq_base_lo` — `v10_structs.h:812`.
pub const W_CP_HQD_PQ_BASE_LO: usize = 136;
/// `cp_hqd_pq_base_hi` — `v10_structs.h:813`.
pub const W_CP_HQD_PQ_BASE_HI: usize = 137;
/// `cp_hqd_pq_rptr` — `v10_structs.h:814`.
pub const W_CP_HQD_PQ_RPTR: usize = 138;
/// `cp_hqd_pq_rptr_report_addr_lo` — `v10_structs.h:815`.
pub const W_CP_HQD_PQ_RPTR_REPORT_ADDR_LO: usize = 139;
/// `cp_hqd_pq_rptr_report_addr_hi` — `v10_structs.h:816`.
pub const W_CP_HQD_PQ_RPTR_REPORT_ADDR_HI: usize = 140;
/// `cp_hqd_pq_wptr_poll_addr_lo` — `v10_structs.h:817`.
pub const W_CP_HQD_PQ_WPTR_POLL_ADDR_LO: usize = 141;
/// `cp_hqd_pq_wptr_poll_addr_hi` — `v10_structs.h:818`.
pub const W_CP_HQD_PQ_WPTR_POLL_ADDR_HI: usize = 142;
/// `cp_hqd_pq_doorbell_control` — `v10_structs.h:819`.
pub const W_CP_HQD_PQ_DOORBELL_CONTROL: usize = 143;
/// `cp_hqd_pq_control` — `v10_structs.h:821`.
pub const W_CP_HQD_PQ_CONTROL: usize = 145;
/// `cp_hqd_ib_base_addr_lo` — `v10_structs.h:822`.
pub const W_CP_HQD_IB_BASE_ADDR_LO: usize = 146;
/// `cp_hqd_ib_base_addr_hi` — `v10_structs.h:823`.
pub const W_CP_HQD_IB_BASE_ADDR_HI: usize = 147;
/// `cp_hqd_ib_rptr` — `v10_structs.h:824`.
pub const W_CP_HQD_IB_RPTR: usize = 148;
/// `cp_hqd_ib_control` — `v10_structs.h:825`.
pub const W_CP_HQD_IB_CONTROL: usize = 149;
/// `cp_hqd_iq_timer` — `v10_structs.h:826`.
pub const W_CP_HQD_IQ_TIMER: usize = 150;
/// `cp_hqd_hq_scheduler0` — `v10_structs.h:836`.
pub const W_CP_HQD_HQ_SCHEDULER0: usize = 160;
/// `cp_hqd_hq_scheduler1` — `v10_structs.h:837`.
pub const W_CP_HQD_HQ_SCHEDULER1: usize = 161;
/// `cp_mqd_control` — `v10_structs.h:838`.
pub const W_CP_MQD_CONTROL: usize = 162;
/// `cp_hqd_eop_base_addr_lo` — `v10_structs.h:841`.
pub const W_CP_HQD_EOP_BASE_ADDR_LO: usize = 165;
/// `cp_hqd_eop_base_addr_hi` — `v10_structs.h:842`.
pub const W_CP_HQD_EOP_BASE_ADDR_HI: usize = 166;
/// `cp_hqd_eop_control` — `v10_structs.h:843`.
pub const W_CP_HQD_EOP_CONTROL: usize = 167;
/// `cp_hqd_eop_rptr` — `v10_structs.h:844`.
pub const W_CP_HQD_EOP_RPTR: usize = 168;
/// `cp_hqd_eop_wptr` — `v10_structs.h:845`.
pub const W_CP_HQD_EOP_WPTR: usize = 169;
/// `cp_hqd_eop_done_events` — `v10_structs.h:846`.
pub const W_CP_HQD_EOP_DONE_EVENTS: usize = 170;
/// `cp_hqd_ctx_save_base_addr_lo` — `v10_structs.h:847`.
pub const W_CP_HQD_CTX_SAVE_BASE_ADDR_LO: usize = 171;
/// `cp_hqd_ctx_save_base_addr_hi` — `v10_structs.h:848`.
pub const W_CP_HQD_CTX_SAVE_BASE_ADDR_HI: usize = 172;
/// `cp_hqd_ctx_save_control` — `v10_structs.h:849`.
pub const W_CP_HQD_CTX_SAVE_CONTROL: usize = 173;
/// `cp_hqd_cntl_stack_offset` — `v10_structs.h:850`.
pub const W_CP_HQD_CNTL_STACK_OFFSET: usize = 174;
/// `cp_hqd_cntl_stack_size` — `v10_structs.h:851`.
pub const W_CP_HQD_CNTL_STACK_SIZE: usize = 175;
/// `cp_hqd_wg_state_offset` — `v10_structs.h:852`.
pub const W_CP_HQD_WG_STATE_OFFSET: usize = 176;
/// `cp_hqd_ctx_save_size` — `v10_structs.h:853`.
pub const W_CP_HQD_CTX_SAVE_SIZE: usize = 177;
/// `cp_hqd_aql_control` — `v10_structs.h:857`.
pub const W_CP_HQD_AQL_CONTROL: usize = 181;
/// `cp_hqd_pq_wptr_lo` — `v10_structs.h:858`.
pub const W_CP_HQD_PQ_WPTR_LO: usize = 182;
/// `cp_hqd_pq_wptr_hi` — `v10_structs.h:859`.
pub const W_CP_HQD_PQ_WPTR_HI: usize = 183;
/// Last word `hqd_load_v10_3` copies from the MQD into the HQD register file
/// (its loop runs `mmCP_MQD_BASE_ADDR ..= mmCP_HQD_PQ_WPTR_HI`,
/// `amdgpu_amdkfd_gfx_v10_3.c:206-214`), i.e. the CP block this file fills.
pub const W_CP_BLOCK_FIRST: usize = W_CP_MQD_BASE_ADDR_LO;
/// See [`W_CP_BLOCK_FIRST`].
pub const W_CP_BLOCK_LAST: usize = W_CP_HQD_PQ_WPTR_HI;

/// `header` magic for a v10 compute MQD (`kfd_mqd_manager_v10.c:100`).
pub const MQD_HEADER_COMPUTE_V10: u32 = 0xC031_0800;

// ---- register bitfields (gc_10_3_0_sh_mask.h) --------------------------------

/// `CP_HQD_PERSISTENT_STATE__PRELOAD_REQ_MASK` — sh_mask `:18406`.
pub const PERSISTENT_STATE_PRELOAD_REQ: u32 = 0x0000_0001;
/// `CP_HQD_PERSISTENT_STATE__PRELOAD_SIZE__SHIFT` — sh_mask `:18393`.
pub const PERSISTENT_STATE_PRELOAD_SIZE_SHIFT: u32 = 8;
/// `CP_HQD_PERSISTENT_STATE__QSWITCH_MODE__SHIFT` — sh_mask `:18404`.
pub const PERSISTENT_STATE_QSWITCH_MODE_SHIFT: u32 = 30;
/// `CP_HQD_PQ_CONTROL__RPTR_BLOCK_SIZE__SHIFT` — sh_mask `:18476`.
pub const PQ_CONTROL_RPTR_BLOCK_SIZE_SHIFT: u32 = 8;
/// `CP_HQD_PQ_CONTROL__QUEUE_SIZE_MASK` — sh_mask `:18489` (shift 0, `:18473`).
pub const PQ_CONTROL_QUEUE_SIZE_MASK: u32 = 0x0000_003f;
/// `CP_HQD_PQ_CONTROL__UNORD_DISPATCH_MASK` — sh_mask `:18501`.
pub const PQ_CONTROL_UNORD_DISPATCH: u32 = 0x1000_0000;
/// `CP_HQD_PQ_CONTROL__NO_UPDATE_RPTR_MASK` — sh_mask `:18500`.
pub const PQ_CONTROL_NO_UPDATE_RPTR: u32 = 0x0800_0000;
/// `CP_HQD_PQ_CONTROL__SLOT_BASED_WPTR__SHIFT` — sh_mask `:18479`.
pub const PQ_CONTROL_SLOT_BASED_WPTR_SHIFT: u32 = 18;
/// `CP_HQD_PQ_CONTROL__QUEUE_FULL_EN_MASK` — sh_mask `:18493`.
pub const PQ_CONTROL_QUEUE_FULL_EN: u32 = 0x0000_4000;
/// `CP_MQD_CONTROL__PRIV_STATE__SHIFT` — sh_mask `:18644`.
pub const MQD_CONTROL_PRIV_STATE: u32 = 1 << 8;
/// `CP_HQD_QUANTUM__QUANTUM_EN__SHIFT` / `QUANTUM_SCALE__SHIFT` /
/// `QUANTUM_DURATION__SHIFT` — sh_mask `:18428-18430`.
pub const QUANTUM_EN: u32 = 1 << 0;
/// See [`QUANTUM_EN`].
pub const QUANTUM_SCALE: u32 = 1 << 4;
/// See [`QUANTUM_EN`].
pub const QUANTUM_DURATION: u32 = 1 << 8;
/// `CP_HQD_AQL_CONTROL__CONTROL0__SHIFT` — sh_mask `:18784`.
pub const AQL_CONTROL_CONTROL0: u32 = 1 << 0;
/// `CP_HQD_IB_CONTROL__MIN_IB_AVAIL_SIZE__SHIFT` — sh_mask `:18516`.
pub const IB_CONTROL_MIN_IB_AVAIL_SIZE_SHIFT: u32 = 20;
/// `CP_HQD_PQ_DOORBELL_CONTROL__DOORBELL_OFFSET__SHIFT` — sh_mask `:18460`.
pub const DOORBELL_CONTROL_OFFSET_SHIFT: u32 = 2;
/// `CP_HQD_PQ_DOORBELL_CONTROL__DOORBELL_BIF_DROP__SHIFT` — sh_mask `:18459`.
pub const DOORBELL_CONTROL_BIF_DROP: u32 = 1 << 1;
/// `CP_HQD_HQ_SCHEDULER0` DISPATCH_PTR bit — `kfd_mqd_manager_v10.c:124`.
pub const HQ_SCHEDULER0_DISPATCH_PTR: u32 = 1 << 14;
/// Preemption-preload size KFD programs: `0x53 << PRELOAD_SIZE__SHIFT`
/// (`kfd_mqd_manager_v10.c:107-108`).
pub const PERSISTENT_STATE_PRELOAD_SIZE_KFD: u32 = 0x53;

/// Pipe priority levels — `kfd_priv.h:662-666` (`enum KFD_PIPE_PRIORITY`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipePriority {
    /// `KFD_PIPE_PRIORITY_CS_LOW = 0`.
    Low = 0,
    /// `KFD_PIPE_PRIORITY_CS_MEDIUM = 1`.
    Medium = 1,
    /// `KFD_PIPE_PRIORITY_CS_HIGH = 2`.
    High = 2,
}

/// Map a KFD queue-priority index (0..=15, `uapi/linux/kfd_ioctl.h:69`
/// `KFD_MAX_QUEUE_PRIORITY = 15`) to a pipe priority, replicating
/// `pipe_priority_map[]` (`kfd_mqd_manager.c:30-44`: 0-6 low, 7-10 medium,
/// 11-15 high).
#[must_use]
pub fn pipe_priority(priority: u8) -> PipePriority {
    match priority {
        0..=6 => PipePriority::Low,
        7..=10 => PipePriority::Medium,
        _ => PipePriority::High,
    }
}

/// Context save/restore (CWSR) area — KFD programs it when the process enabled
/// CWSR (`kfd_mqd_manager_v10.c:129-145`). meow's Raphael reports
/// `cwsr_size 700416` and `ctl_stack_size 4096` (measured 2026-12-04,
/// `docs/research/MEOW_RAPHAEL_KFD_READBACK_20261204.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cwsr {
    /// GPU address of the context save/restore area.
    pub base_addr: u64,
    /// Bytes of the CWSR area (`cp_hqd_ctx_save_size`).
    pub size_bytes: u32,
    /// Bytes of the control stack (`cp_hqd_cntl_stack_size/offset`).
    pub ctl_stack_bytes: u32,
}

/// Everything per-queue a compute MQD carries. All addresses are device-visible
/// (IOMMU-mapped) GPU addresses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueueGeometry {
    /// GPU address of the MQD buffer itself (`cp_mqd_base_addr`).
    pub mqd_addr: u64,
    /// Ring buffer GPU address, byte address (`cp_hqd_pq_base`).
    pub pq_base: u64,
    /// Ring size in dwords; a power of two, and what the HW
    /// `CP_HQD_PQ_CONTROL::QUEUE_SIZE` field encodes.
    pub pq_size_dwords: u32,
    /// Read-pointer report address (`cp_hqd_pq_rptr_report_addr`).
    pub rptr_report_addr: u64,
    /// Write-pointer poll address (`cp_hqd_pq_wptr_poll_addr`).
    pub wptr_poll_addr: u64,
    /// Doorbell index (`cp_hqd_pq_doorbell_control::DOORBELL_OFFSET`).
    pub doorbell_off: u32,
    /// Queue's VMID (`cp_hqd_vmid`).
    pub vmid: u32,
    /// Pipe priority (`cp_hqd_pipe_priority`).
    pub pipe_priority: PipePriority,
    /// AQL queue format (`cp_hqd_aql_control` + the AQL-only control bits).
    pub aql: bool,
    /// EOP ring base + size in dwords; `None` leaves the EOP fields zero
    /// (`kfd_mqd_manager_v10.c:206-211` writes 0 when the size is 0).
    pub eop: Option<(u64, u32)>,
    /// CWSR area, when the driver process enabled it.
    pub cwsr: Option<Cwsr>,
}

/// `ffs(x) - 1`: the log2 of a power of two, 0 when `x == 0`. Linux uses the
/// kernel's `ffs` for exactly this (`kfd_mqd_manager_v10.c:178`).
#[must_use]
pub fn log2_pow2(x: u32) -> u32 {
    if x == 0 {
        0
    } else {
        31 - x.leading_zeros()
    }
}

/// Build a GFX10.3 compute MQD into `out` (which must be [`MQD_WORDS`] long).
///
/// `out` is fully zeroed first, matching KFD's `memset(m, 0,
/// sizeof(struct v10_compute_mqd))` (`kfd_mqd_manager_v10.c:98`), then the
/// fields KFD sets are derived from `geom`. The builder is pure arithmetic:
/// it touches no hardware and allocates nothing.
pub fn build_compute_mqd(geom: &QueueGeometry, out: &mut [u32]) {
    for word in out.iter_mut() {
        *word = 0;
    }

    // `init_mqd` (`kfd_mqd_manager_v10.c:100-162`).
    out[W_HEADER] = MQD_HEADER_COMPUTE_V10; // :100
    out[W_COMPUTE_PIPELINESTAT_ENABLE] = 1; // :101
    out[W_COMPUTE_STATIC_THREAD_MGMT_SE0] = 0xffff_ffff; // :102 — all CUs
    out[W_COMPUTE_STATIC_THREAD_MGMT_SE1] = 0xffff_ffff; // :103
    out[W_COMPUTE_STATIC_THREAD_MGMT_SE2] = 0xffff_ffff; // :104
    out[W_COMPUTE_STATIC_THREAD_MGMT_SE3] = 0xffff_ffff; // :105

    // PRELOAD_REQ | 0x53 << PRELOAD_SIZE (`:107-108`); CWSR adds bit 30 (`:131-132`).
    out[W_CP_HQD_PERSISTENT_STATE] = PERSISTENT_STATE_PRELOAD_REQ
        | (PERSISTENT_STATE_PRELOAD_SIZE_KFD << PERSISTENT_STATE_PRELOAD_SIZE_SHIFT);
    if geom.cwsr.is_some() {
        out[W_CP_HQD_PERSISTENT_STATE] |= 1 << PERSISTENT_STATE_QSWITCH_MODE_SHIFT;
    }

    // RPTR_BLOCK_SIZE 5 | UNORD_DISPATCH (`:110-111`); AQL adds NO_UPDATE_RPTR,
    // SLOT_BASED_WPTR 2, QUEUE_FULL_EN (`:219-221`).
    let mut pq_control = (5 << PQ_CONTROL_RPTR_BLOCK_SIZE_SHIFT) | PQ_CONTROL_UNORD_DISPATCH;
    // `ffs(queue_size / 4) - 1 - 1` with queue_size in bytes (`:177-179`) is
    // `log2(ring dwords) - 1`.
    let queue_size = log2_pow2(geom.pq_size_dwords).saturating_sub(1);
    pq_control =
        (pq_control & !PQ_CONTROL_QUEUE_SIZE_MASK) | (queue_size & PQ_CONTROL_QUEUE_SIZE_MASK);
    if geom.aql {
        pq_control |= PQ_CONTROL_NO_UPDATE_RPTR
            | (2 << PQ_CONTROL_SLOT_BASED_WPTR_SHIFT)
            | PQ_CONTROL_QUEUE_FULL_EN;
    }
    out[W_CP_HQD_PQ_CONTROL] = pq_control;

    out[W_CP_MQD_CONTROL] = MQD_CONTROL_PRIV_STATE; // :112

    // The MQD points at itself: `cp_mqd_base_addr` is this buffer's address
    // (`:114-115`).
    out[W_CP_MQD_BASE_ADDR_LO] = geom.mqd_addr as u32;
    out[W_CP_MQD_BASE_ADDR_HI] = (geom.mqd_addr >> 32) as u32;

    // QUANTUM_EN | QUANTUM_SCALE | QUANTUM_DURATION, all 1 (`:117-119`).
    out[W_CP_HQD_QUANTUM] = QUANTUM_EN | QUANTUM_SCALE | QUANTUM_DURATION;
    out[W_CP_HQD_HQ_SCHEDULER0] = HQ_SCHEDULER0_DISPATCH_PTR; // :124
    if geom.aql {
        out[W_CP_HQD_AQL_CONTROL] = AQL_CONTROL_CONTROL0; // :126-127
    }
    out[W_CP_HQD_PIPE_PRIORITY] = geom.pipe_priority as u32; // :69-73 set_priority

    if let Some(cwsr) = geom.cwsr {
        out[W_CP_HQD_CTX_SAVE_BASE_ADDR_LO] = cwsr.base_addr as u32; // :136-137
        out[W_CP_HQD_CTX_SAVE_BASE_ADDR_HI] = (cwsr.base_addr >> 32) as u32;
        out[W_CP_HQD_CTX_SAVE_SIZE] = cwsr.size_bytes; // :138
        out[W_CP_HQD_CNTL_STACK_SIZE] = cwsr.ctl_stack_bytes; // :139
        out[W_CP_HQD_CNTL_STACK_OFFSET] = cwsr.ctl_stack_bytes; // :140
        out[W_CP_HQD_WG_STATE_OFFSET] = cwsr.ctl_stack_bytes; // :141
    }

    // `update_mqd` (`kfd_mqd_manager_v10.c:170-245`).
    let pq_base = geom.pq_base >> 8; // :183-184 — dword-aligned base
    out[W_CP_HQD_PQ_BASE_LO] = pq_base as u32;
    out[W_CP_HQD_PQ_BASE_HI] = (pq_base >> 32) as u32;
    out[W_CP_HQD_PQ_RPTR_REPORT_ADDR_LO] = geom.rptr_report_addr as u32; // :186-187
    out[W_CP_HQD_PQ_RPTR_REPORT_ADDR_HI] = (geom.rptr_report_addr >> 32) as u32;
    out[W_CP_HQD_PQ_WPTR_POLL_ADDR_LO] = geom.wptr_poll_addr as u32; // :188-189
    out[W_CP_HQD_PQ_WPTR_POLL_ADDR_HI] = (geom.wptr_poll_addr >> 32) as u32;

    let mut doorbell = geom.doorbell_off << DOORBELL_CONTROL_OFFSET_SHIFT; // :191-192
    if geom.aql {
        doorbell |= DOORBELL_CONTROL_BIF_DROP; // :222-223
    }
    out[W_CP_HQD_PQ_DOORBELL_CONTROL] = doorbell;

    out[W_CP_HQD_IB_CONTROL] = 3 << IB_CONTROL_MIN_IB_AVAIL_SIZE_SHIFT; // :197

    match geom.eop {
        Some((base, size_dwords)) => {
            // `min(0xA, ffs(eop_bytes / 4 / 4))` (`:206-207`), i.e.
            // `min(0xA, log2(eop_dwords / 4) + 1)`, 0 when the ring is
            // smaller than 16 dwords.
            let eop_control = if size_dwords / 4 == 0 {
                0
            } else {
                (log2_pow2(size_dwords / 4) + 1).min(0xa)
            };
            out[W_CP_HQD_EOP_CONTROL] = eop_control;
            let eop_base = base >> 8; // :208-211
            out[W_CP_HQD_EOP_BASE_ADDR_LO] = eop_base as u32;
            out[W_CP_HQD_EOP_BASE_ADDR_HI] = (eop_base >> 32) as u32;
        }
        None => {
            out[W_CP_HQD_EOP_CONTROL] = 0; // :206 — no EOP ring
        }
    }

    out[W_CP_HQD_IQ_TIMER] = 0; // :213
    out[W_CP_HQD_VMID] = geom.vmid; // :215

    if geom.cwsr.is_some() {
        out[W_CP_HQD_CTX_SAVE_CONTROL] = 0; // :223-224
    }
}

/// Which CP-block words this builder ever fills. The loader
/// (`hqd_load_v10_3`-style) copies [`W_CP_BLOCK_FIRST`..=`W_CP_BLOCK_LAST`];
/// every other word stays at the memset zero, exactly as in KFD.
#[must_use]
pub fn cp_block(out: &[u32]) -> &[u32] {
    let end = (W_CP_BLOCK_LAST + 1).min(out.len());
    &out[W_CP_BLOCK_FIRST..end]
}
