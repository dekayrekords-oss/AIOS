/*
 * SPDX-License-Identifier: GPL-2.0-only
 *
 * QEMU stand-in for an NVIDIA GA102 GSP-RM — AIOS GPU-9 steps 4/5/6/9/10.
 *
 * Why GPL-2.0: this file is built into QEMU, which is GPL-2.0, so the combined
 * work is GPL-2.0. We license our addition the same way so the combined build
 * stays clean. The file is a QEMU-only device: it is never linked into the
 * AIOS kernel or any other AIOS artifact — the guest only sees guest-side
 * register semantics (BAR0 NV_PGSP window, queue head/tail, MSI-X), which are
 * hardware facts, not code. See tools/nv-gsp-standin/README.md in the AIOS
 * repo.
 *
 * What it emulates (the minimum to exercise the kernel's msgq + RPC chain
 * against a device instead of an in-memory fake):
 *   - a PCI function (1b36:0016, class "other") with BAR0, BAR1 and one MSI-X
 *     vector
 *   - BAR0: the NV_PGSP falcon registers the AIOS driver reads and writes
 *     (FALCON_MAILBOX0/1, FALCON_ENGINE, FBIF_BASE, MAILBOX(i)) and the two
 *     message-queue register pairs QUEUE_HEAD(i)/QUEUE_TAIL(i)
 *   - a DMA-backed command/status queue pair: the device reads the msgq header
 *     the driver wrote into guest memory, fetches every pending command
 *     element with pci_dma_read, answers each one into the status queue with
 *     pci_dma_write, publishes the pointers, and raises MSI-X vector 0 once
 *   - the GMCAPI GSP_INIT handshake and the RM RPC object chain
 *     (NV01_ROOT_CLIENT -> NV01_DEVICE_0 -> NV20_SUBDEVICE_0 ->
 *     AMPERE_COMPUTE_A, then FREE in reverse) with the real nvstatuscodes
 *     words, plus the GSP event path (POST_EVENT, RC_TRIGGERED, OS_ERROR_LOG)
 *   - one compute channel's submit path (step 9's stand-in half): a push
 *     buffer fetched with pci_dma_read, the NV906F incrementing method header
 *     on the compute subchannel, the eight NVC6C0 methods the exit test needs,
 *     a notify that writes the guest's fence word and raises MSI-X vector 0
 *
 * Deliberately NOT emulated: FWSEC/WPR2 boot, the GSP firmware itself, any
 * real compute (no QMD is read, no shader runs, no work is scheduled), and the
 * legacy vGPU RPC path. In particular
 * NV_VGPU_MSG_FUNCTION_SET_GUEST_SYSTEM_INFO (1) and ALLOC_ROOT (2) are
 * REFUSED, because the real GSP-RM on a GA102 never accepts them: a stand-in
 * that answered them would let a guest test pass on a path meow's card
 * refuses.
 *
 * BAR1 is a stand-in-only control window and is NOT a real NVIDIA register:
 * on hardware the queue base addresses reach the GSP through the boot
 * sequence we skip, so the stand-in takes them from the guest explicitly.
 */

#include "qemu/osdep.h"
#include "qemu/log.h"
#include "hw/pci/pci_device.h"
#include "hw/core/qdev-properties.h"
#include "hw/pci/msix.h"
#include "system/memory.h"
#include "system/dma.h"
#include "qemu/units.h"
#include "qemu/module.h"
#include "qom/object.h"

#define TYPE_NV_GSP_STANDIN "nv-gsp-standin"
typedef struct NvGspStandinState NvGspStandinState;
DECLARE_INSTANCE_CHECKER(NvGspStandinState, NV_GSP_STANDIN,
                         TYPE_NV_GSP_STANDIN)

/*
 * PCI id: 1b36 is Red Hat's donated QEMU range. docs/specs/pci-ids.rst in the
 * pinned QEMU 11.1.4 tree lists 1b36:0001..0014 and then "All other device IDs
 * are reserved", so 0015 (taken by amd-gfx-standin) and 0016 are the next
 * unassigned ids. The id is not an NVIDIA vendor id (0x10de) and the class is
 * not 0x0300, so AIOS's gpu.nvidia_identify still skips this device.
 */
#define NV_GSP_STANDIN_VENDOR_ID  PCI_VENDOR_ID_REDHAT /* 0x1b36 */
#define NV_GSP_STANDIN_DEVICE_ID  0x0016

/*
 * BAR0 has to cover the NV_PGSP block, which starts 1 MiB into the window
 * (0x110000..0x113fff) — a 64 KiB BAR0 cannot hold it. 2 MiB is the smallest
 * round size that does; a real GA102 exposes 16 MiB.
 */
#define BAR0_SIZE                  (2 * MiB)
#define BAR1_SIZE                  (4 * KiB)

/* ── BAR0: the NV_PGSP block (dev_gsp.h, BAR0-relative) ─────────────────── */
#define REG_FALCON_MAILBOX0        0x110040
#define REG_FALCON_MAILBOX1        0x110044
#define REG_FALCON_ENGINE          0x1103c0 /* bit 0 = RESET */
#define REG_FBIF_BASE              0x110600
#define REG_MAILBOX(i)             (0x110804 + (i) * 4)
#define REG_QUEUE_HEAD(i)          (0x110c00 + (i) * 8)

/*
 * ASSUMPTION (AIOS docs/plans/GPU9_GSP_BRINGUP.md §9): the queue TAIL offset
 * is not in the published GA102 dev_gsp.h — only NV_PGSP_QUEUE_HEAD(i) is,
 * while message_queue_cpu.c reads both through gpuGetGspMsgQueueRegisters.
 * We model TAIL(i) as HEAD(i) + 4, which is what the AIOS kernel's regwin.rs
 * assumes. Every register that depends on it is a stand-in assumption, not a
 * verified hardware fact; a root readback or a later header revision settles
 * it.
 */
#define REG_QUEUE_TAIL(i)          (REG_QUEUE_HEAD(i) + 4)

#define MAILBOX_COUNT              16
#define QUEUE_COUNT                2

/* Queue roles: 0 is the command queue (CPU -> GSP), 1 the status queue. */
#define QUEUE_COMMAND              0
#define QUEUE_STATUS               1

#define FBIF_BASE_VALUE            0x00001000

/* ── BAR1: the stand-in-only control window (NOT a real register) ────────── */
#define CTL_TX_BASE_LO             0x00
#define CTL_TX_BASE_HI             0x04
#define CTL_RX_BASE_LO             0x08
#define CTL_RX_BASE_HI             0x0c
#define CTL_TX_SIZE                0x10
#define CTL_RX_SIZE                0x14
#define CTL_STATUS                 0x18 /* read-only */
#define CTL_LAST_FUNCTION          0x1c /* read-only */
#define CTL_SEQ                    0x20 /* read-only */
#define CTL_DOORBELL               0x24 /* write 1 = process pending */
#define CTL_IRQ_COUNT              0x28 /* read-only */
#define CTL_EVENT_DOORBELL         0x2c /* write 1/2/3 = post one event */
#define CTL_EVENT_COUNT            0x30 /* read-only */
#define CTL_RESET                  0x34 /* write 1 = reset all device state */

/* CTL_STATUS bits. */
#define STATUS_ARMED                BIT(0)
#define STATUS_BAD_QUEUE_HEADER     BIT(1)
#define STATUS_BAD_MESSAGE          BIT(2)
#define STATUS_DMA_ERROR            BIT(3)
#define STATUS_RPC_REFUSED          BIT(4)
#define STATUS_UNSUPPORTED_FUNCTION BIT(5)
#define STATUS_RX_FULL              BIT(6)

/* ── the compute channel (GPU-9 step 9, stand-in half) ───────────────────── */
#define CTL_CHANNEL_HANDLE         0x38 /* the compute object this push is for */
#define CTL_PUSH_BASE_LO           0x3c
#define CTL_PUSH_BASE_HI           0x40
#define CTL_PUSH_SIZE              0x44 /* bytes, a multiple of 4 */
#define CTL_CHANNEL_DOORBELL       0x48 /* write 1 = fetch and execute */
#define CTL_FENCE_VALUE            0x4c /* the word a NOTIFY writes */
#define CTL_CHANNEL_METHODS        0x50 /* read-only, per submit */
#define CTL_CHANNEL_NOOPS          0x54 /* read-only, per submit */
#define CTL_CHANNEL_NOTIFY_ADDR_LO 0x58 /* read-only, per submit */
#define CTL_CHANNEL_NOTIFY_ADDR_HI 0x5c /* read-only, per submit */
#define CTL_CHANNEL_NOTIFY_COUNT   0x60 /* read-only, per submit */
#define CTL_CHANNEL_QMD_VERSION    0x64 /* read-only, per submit */
#define CTL_CHANNEL_COMPLETIONS    0x68 /* read-only, cumulative */
#define CTL_CHANNEL_CLEAR          0x6c /* write 1 = clear the channel status bits */

#define STATUS_BAD_PUSH            BIT(7)
#define STATUS_UNSUPPORTED_METHOD  BIT(8)
#define STATUS_QMD_VERSION_MISMATCH BIT(9)
#define STATUS_NOTIFY_UNSET        BIT(10)
#define STATUS_NO_CHANNEL          BIT(11)

#define PUSH_MAX_BYTES             (64 * KiB)

/* The NV906F push-buffer method header (class/cl906f.h). */
#define PKHDR_OPCODE_SHIFT         29
#define PKHDR_COUNT_SHIFT          16
#define PKHDR_COUNT_MASK           0x1fff
#define PKHDR_SUBCHANNEL_SHIFT     13
#define PKHDR_SUBCHANNEL_MASK      0x7
#define PKHDR_ADDRESS_MASK         0xfff /* in dwords: the method is this << 2 */
#define PKHDR_OPCODE_INCR          1
#define SUBC_NVC6C0                1 /* nv_push.h:87 */

/* The AMPERE_COMPUTE_A methods the exit test needs (class/clc6c0.h). */
#define NVC6C0_SET_OBJECT          0x0000
#define NVC6C0_NO_OPERATION        0x0100
#define NVC6C0_SET_NOTIFY_A        0x0104
#define NVC6C0_SET_NOTIFY_B        0x0108
#define NVC6C0_NOTIFY              0x010c
#define NVC6C0_WAIT_FOR_IDLE       0x0110
#define NVC6C0_SET_QMD_VERSION     0x0288
#define NVC6C0_CHECK_QMD_VERSION   0x0290

#define SET_OBJECT_CLASS_ID_MASK   0x0000ffffu
#define NOTIFY_ADDRESS_UPPER_MASK  0x000000ffu
#define NVC6C0_NOTIFY_TYPE_WRITE_ONLY        0x00000000u
#define NVC6C0_NOTIFY_TYPE_WRITE_THEN_AWAKEN 0x00000001u

/* ── msgq geometry (msgq_priv.h / msgq.c, as AIOS msgq.rs models it) ────── */
#define MSGQ_VERSION_MAJOR         2
#define MSGQ_HEADER_BYTES          32
#define MSGQ_MSG_SIZE_MIN          16
#define QHDR_VERSION_MAJOR_OFF     0  /* u16 */
#define QHDR_VERSION_MINOR_OFF     2  /* u16 */
#define QHDR_SIZE_OFF              4  /* u32: the whole backing store */
#define QHDR_MSG_SIZE_OFF          8  /* u32 */
#define QHDR_MSG_COUNT_OFF         12 /* u32 */
#define QHDR_ENTRY_OFF_OFF         16 /* u32 */
#define QHDR_RESERVED_OFF          20 /* u32[3], zero */

/* ── the queue element (message_queue_priv.h, unencrypted) ───────────────── */
#define QE_MAGIC_OFF               0
#define QE_MCTP_PAYLOAD_SIZE_OFF   4
#define QE_MCTP_HEADER_OFF         8
#define QE_NVDM_HEADER_OFF         12
#define QE_NVDM_PAYLOAD_SIZE_OFF   16
#define QE_RESERVED_OFF            20
#define QE_HEADER_BYTES            24
#define QE_PAYLOAD_OFF             24

#define MCTP_MAGIC                 0x4D435450u
#define MCTP_MAGIC_SEEN            0x5345454Eu
#define MCTP_HEADER_VERSION_1      0x1
#define MCTP_TYPE_VENDOR_PCI       0x7e
#define MCTP_VENDOR_ID_NV          0x10de
#define NVDM_TYPE_RM_RPC           0x25
#define NVDM_TYPE_GMCAPI           0x26
#define QUEUE_ELEMENT_SIZE_MAX     (16 * 4096)

/* ── the RM RPC header (rpc_message_header_v03_00) ───────────────────────── */
#define RPC_HEADER_BYTES           32
#define RPC_HEADER_VERSION         0x03000000u
#define RPC_SIGNATURE_VALID        0x43505256u
#define RPC_OFF_VERSION            0
#define RPC_OFF_SIGNATURE          4
#define RPC_OFF_LENGTH             8
#define RPC_OFF_FUNCTION           12
#define RPC_OFF_RESULT             16
#define RPC_OFF_RESULT_PRIVATE     20
#define RPC_OFF_SEQUENCE           24
#define RPC_OFF_CPU_RM_GFID        28

/* ── the GMCAPI header (gmcapi_base.h) ───────────────────────────────────── */
#define GMCAPI_HEADER_BYTES        40
#define GMCAPI_OFF_COMMAND         0
#define GMCAPI_OFF_SIZE            4
#define GMCAPI_OFF_SEQUENCE        8 /* u64 */
#define GMCAPI_OFF_UNION           16
#define GMCAPI_OFF_RESERVED        20 /* u32[5] */
#define GMCAPI_COMMAND_ID_MASK     0x00ffffffu
#define GMCAPI_CMD_GSP_INIT        0x00010001u /* GMCAPI_ID(GSP_MGMT, 1) */

/* ── RPC functions and classes (rpc_global_enums.h) ──────────────────────── */
#define RPC_NOP                    0
#define RPC_FREE                   10
#define RPC_GSP_RM_CONTROL         76
#define RPC_GSP_RM_ALLOC           103

#define NV01_ROOT_CLIENT           0x00000041u
#define NV01_DEVICE_0              0x00000080u
#define NV20_SUBDEVICE_0           0x00002080u
#define AMPERE_COMPUTE_A           0x0000C6C0u

/* ── status words (nvstatuscodes.h) ──────────────────────────────────────── */
#define NV_OK                      0x00000000u
#define NV_ERR_INSUFFICIENT_RESOURCES 0x0000001Au
#define NV_ERR_INVALID_ARGUMENT    0x0000001Fu
#define NV_ERR_INVALID_CLASS       0x00000022u
#define NV_ERR_INVALID_OBJECT_HANDLE 0x00000033u
#define NV_ERR_INVALID_OBJECT_PARENT 0x00000036u
#define NV_ERR_INVALID_STATE       0x00000040u
#define NV_ERR_OBJECT_NOT_FOUND    0x00000057u

/* ── GSP_RM_ALLOC / FREE parameters ──────────────────────────────────────── */
#define ALLOC_FIXED_BYTES          32
#define ALLOC_OFF_HCLIENT          0
#define ALLOC_OFF_HPARENT          4
#define ALLOC_OFF_HOBJECT          8
#define ALLOC_OFF_HCLASS           12
#define ALLOC_OFF_STATUS           16
#define ALLOC_OFF_PARAMS_SIZE      20
#define ALLOC_OFF_FLAGS            24
#define ALLOC_OFF_RESERVED         28

#define FREE_BYTES                 16
#define FREE_OFF_HROOT             0
#define FREE_OFF_HOBJECT_PARENT    4
#define FREE_OFF_HOBJECT_OLD       8
#define FREE_OFF_STATUS            12

/* ── events (rpc_global_enums.h + g_rpc-structures.h) ────────────────────── */
#define EVENT_POST_EVENT           0x1003
#define EVENT_RC_TRIGGERED         0x1004
#define EVENT_OS_ERROR_LOG         0x1006

#define POST_EVENT_FIXED_BYTES     32
#define RC_TRIGGERED_FIXED_BYTES   68
#define OS_ERROR_LOG_BYTES         272
#define OS_ERROR_LOG_ERR_STRING    16
#define INVALID_CHID               0xffffffffu

#define MAX_OBJECTS                16

typedef struct QueueGeom {
    uint64_t base;
    uint32_t size;
    uint32_t msg_size;
    uint32_t msg_count;
    uint32_t entry_off;
} QueueGeom;

typedef struct RmObject {
    uint32_t handle;
    uint32_t class_id;
    uint32_t parent;
} RmObject;

struct NvGspStandinState {
    PCIDevice parent_obj;

    MemoryRegion bar0;
    MemoryRegion bar1;

    /* BAR0 register file. */
    uint32_t falcon_mailbox0;
    uint32_t falcon_mailbox1;
    uint32_t mailbox[MAILBOX_COUNT];
    uint32_t queue_head[QUEUE_COUNT];
    uint32_t queue_tail[QUEUE_COUNT];

    /* BAR1 control window. */
    uint64_t tx_base;
    uint64_t rx_base;
    uint32_t tx_size;
    uint32_t rx_size;
    uint32_t status;
    uint32_t last_function;
    uint32_t seq;
    uint32_t irq_count;
    uint32_t event_count;

    /* The RM object table, in allocation order (LIFO on free). */
    RmObject objs[MAX_OBJECTS];
    uint32_t obj_count;
    bool handshake_done;

    /* The one compute channel (GPU-9 step 9, stand-in half). */
    uint32_t channel_handle;
    uint64_t push_base;
    uint32_t push_size;
    uint32_t fence_value;
    uint32_t channel_methods;
    uint32_t channel_noops;
    uint64_t channel_notify_addr;
    uint32_t channel_notify_count;
    uint32_t channel_qmd_version;
    uint32_t channel_completions;
};

/* ── little-endian accessors (no header assumptions) ─────────────────────── */
static uint16_t rd16(const uint8_t *p)
{
    return (uint16_t)(p[0] | ((uint16_t)p[1] << 8));
}

static uint32_t rd32(const uint8_t *p)
{
    return (uint32_t)p[0] | ((uint32_t)p[1] << 8) |
           ((uint32_t)p[2] << 16) | ((uint32_t)p[3] << 24);
}

static uint64_t rd64(const uint8_t *p)
{
    return (uint64_t)rd32(p) | ((uint64_t)rd32(p + 4) << 32);
}

static void wr16(uint8_t *p, uint16_t v)
{
    p[0] = (uint8_t)(v & 0xff);
    p[1] = (uint8_t)(v >> 8);
}

static void wr32(uint8_t *p, uint32_t v)
{
    p[0] = (uint8_t)(v & 0xff);
    p[1] = (uint8_t)((v >> 8) & 0xff);
    p[2] = (uint8_t)((v >> 16) & 0xff);
    p[3] = (uint8_t)((v >> 24) & 0xff);
}

static void wr64(uint8_t *p, uint64_t v)
{
    wr32(p, (uint32_t)v);
    wr32(p + 4, (uint32_t)(v >> 32));
}

/* ── DMA helpers ─────────────────────────────────────────────────────────── */
static bool gsp_dma_read(NvGspStandinState *s, uint64_t pa, void *buf,
                         size_t len)
{
    if (pci_dma_read(PCI_DEVICE(s), pa, buf, len) != MEMTX_OK) {
        s->status |= STATUS_DMA_ERROR;
        return false;
    }
    return true;
}

static bool gsp_dma_write(NvGspStandinState *s, uint64_t pa, const void *buf,
                          size_t len)
{
    if (pci_dma_write(PCI_DEVICE(s), pa, buf, len) != MEMTX_OK) {
        s->status |= STATUS_DMA_ERROR;
        return false;
    }
    return true;
}

/*
 * Read and validate one queue's msgq header, the same way the driver's
 * msgqRxLink does (msgq.c): version major, entryOff inside the ring, and
 * msgCount agreeing with the arithmetic. A refusal sets BAD_QUEUE_HEADER and
 * leaves the doorbell a no-op.
 */
static bool gsp_queue_geom(NvGspStandinState *s, uint64_t base, uint32_t size,
                           QueueGeom *out)
{
    uint8_t hdr[MSGQ_HEADER_BYTES];

    if (base == 0 || size < MSGQ_HEADER_BYTES + MSGQ_MSG_SIZE_MIN) {
        s->status |= STATUS_BAD_QUEUE_HEADER;
        return false;
    }
    if (!gsp_dma_read(s, base, hdr, sizeof(hdr))) {
        s->status |= STATUS_BAD_QUEUE_HEADER;
        return false;
    }

    out->base = base;
    out->size = size;
    out->msg_size = rd32(hdr + QHDR_MSG_SIZE_OFF);
    out->msg_count = rd32(hdr + QHDR_MSG_COUNT_OFF);
    out->entry_off = rd32(hdr + QHDR_ENTRY_OFF_OFF);

    if (rd16(hdr + QHDR_VERSION_MAJOR_OFF) != MSGQ_VERSION_MAJOR ||
        rd32(hdr + QHDR_SIZE_OFF) != size ||
        out->msg_size < QE_HEADER_BYTES ||
        out->msg_size > QUEUE_ELEMENT_SIZE_MAX ||
        out->msg_size > size ||
        out->entry_off < MSGQ_HEADER_BYTES ||
        out->entry_off > size - out->msg_size ||
        out->msg_count != (size - out->entry_off) / out->msg_size ||
        out->msg_count == 0) {
        s->status |= STATUS_BAD_QUEUE_HEADER;
        return false;
    }
    return true;
}

/*
 * Arm both queues: validate the command queue's header, then derive the
 * status queue's geometry from it and publish the status-queue header the way
 * the GSP does on hardware (the driver links the RX ring by reading it). The
 * element size and entry offset are shared by both queues
 * (`GspMsgQueuesInit` uses one queueElementSizeMin for the pair).
 */
static bool gsp_arm(NvGspStandinState *s, QueueGeom *tx, QueueGeom *rx)
{
    uint8_t hdr[MSGQ_HEADER_BYTES];

    if (s->tx_base == 0 || s->rx_base == 0 ||
        s->tx_size == 0 || s->rx_size == 0) {
        return false; /* not programmed yet */
    }
    if (!gsp_queue_geom(s, s->tx_base, s->tx_size, tx)) {
        return false;
    }

    rx->base = s->rx_base;
    rx->size = s->rx_size;
    rx->msg_size = tx->msg_size;
    rx->entry_off = tx->entry_off;
    if (rx->size < rx->entry_off + rx->msg_size) {
        s->status |= STATUS_BAD_QUEUE_HEADER;
        return false;
    }
    rx->msg_count = (rx->size - rx->entry_off) / rx->msg_size;
    if (rx->msg_count == 0) {
        s->status |= STATUS_BAD_QUEUE_HEADER;
        return false;
    }

    memset(hdr, 0, sizeof(hdr));
    wr16(hdr + QHDR_VERSION_MAJOR_OFF, MSGQ_VERSION_MAJOR);
    wr16(hdr + QHDR_VERSION_MINOR_OFF, 0);
    wr32(hdr + QHDR_SIZE_OFF, rx->size);
    wr32(hdr + QHDR_MSG_SIZE_OFF, rx->msg_size);
    wr32(hdr + QHDR_MSG_COUNT_OFF, rx->msg_count);
    wr32(hdr + QHDR_ENTRY_OFF_OFF, rx->entry_off);
    if (!gsp_dma_write(s, rx->base, hdr, sizeof(hdr))) {
        return false;
    }

    s->status |= STATUS_ARMED;
    return true;
}

/* Write one element into the status queue and publish it. */
static bool gsp_rx_push(NvGspStandinState *s, const QueueGeom *rx,
                        uint32_t mctp_header, uint32_t nvdm_header,
                        const uint8_t *payload, uint32_t payload_len)
{
    uint8_t *elem;
    uint64_t pa;
    uint32_t idx;

    if (payload_len > rx->msg_size - QE_HEADER_BYTES) {
        s->status |= STATUS_RX_FULL;
        return false;
    }
    if (s->queue_head[QUEUE_STATUS] - s->queue_tail[QUEUE_STATUS] >=
        rx->msg_count) {
        s->status |= STATUS_RX_FULL;
        return false;
    }

    elem = g_malloc0(rx->msg_size);
    wr32(elem + QE_MAGIC_OFF, MCTP_MAGIC);
    wr32(elem + QE_MCTP_PAYLOAD_SIZE_OFF, QE_HEADER_BYTES + payload_len);
    wr32(elem + QE_MCTP_HEADER_OFF, mctp_header);
    wr32(elem + QE_NVDM_HEADER_OFF, nvdm_header);
    wr32(elem + QE_NVDM_PAYLOAD_SIZE_OFF, payload_len);
    wr32(elem + QE_RESERVED_OFF, 0);
    memcpy(elem + QE_PAYLOAD_OFF, payload, payload_len);

    idx = s->queue_head[QUEUE_STATUS] % rx->msg_count;
    pa = rx->base + rx->entry_off + (uint64_t)idx * rx->msg_size;
    if (!gsp_dma_write(s, pa, elem, rx->msg_size)) {
        g_free(elem);
        return false;
    }
    g_free(elem);

    s->queue_head[QUEUE_STATUS]++;
    return true;
}

/* ── the RM object chain ─────────────────────────────────────────────────── */
static uint32_t expected_class(uint32_t step)
{
    switch (step) {
    case 0:
        return NV01_ROOT_CLIENT;
    case 1:
        return NV01_DEVICE_0;
    case 2:
        return NV20_SUBDEVICE_0;
    case 3:
        return AMPERE_COMPUTE_A;
    default:
        return 0; /* the chain is complete; nothing else is in order */
    }
}

static bool handle_is_live(NvGspStandinState *s, uint32_t handle)
{
    for (uint32_t i = 0; i < s->obj_count; i++) {
        if (s->objs[i].handle == handle) {
            return true;
        }
    }
    return false;
}

static uint32_t gsp_rm_alloc(NvGspStandinState *s, const uint8_t *params,
                             uint32_t params_len)
{
    uint32_t h_client, h_parent, h_object, h_class, want;

    if (!s->handshake_done) {
        return NV_ERR_INVALID_STATE;
    }
    if (params_len < ALLOC_FIXED_BYTES) {
        s->status |= STATUS_BAD_MESSAGE;
        return NV_ERR_INVALID_ARGUMENT;
    }

    h_client = rd32(params + ALLOC_OFF_HCLIENT);
    h_parent = rd32(params + ALLOC_OFF_HPARENT);
    h_object = rd32(params + ALLOC_OFF_HOBJECT);
    h_class = rd32(params + ALLOC_OFF_HCLASS);
    want = expected_class(s->obj_count);
    if (want == 0) {
        s->status |= STATUS_RPC_REFUSED;
        return NV_ERR_INVALID_STATE; /* the chain is complete */
    }
    if (h_class != want) {
        s->status |= STATUS_RPC_REFUSED;
        /*
         * An unknown class is INVALID_CLASS; a known class out of order is
         * INVALID_STATE, which is what the driver's chain-order check means.
         */
        if (h_class != NV01_ROOT_CLIENT && h_class != NV01_DEVICE_0 &&
            h_class != NV20_SUBDEVICE_0 && h_class != AMPERE_COMPUTE_A) {
            return NV_ERR_INVALID_CLASS;
        }
        return NV_ERR_INVALID_STATE;
    }
    if (handle_is_live(s, h_object)) {
        s->status |= STATUS_RPC_REFUSED;
        return NV_ERR_INVALID_OBJECT_HANDLE;
    }
    /*
     * The first allocation (the root client) has no previous object to parent
     * to — on hardware its parent is the RM root handle, which the stand-in
     * does not model — so any hParent is accepted there. Every later step must
     * name the handle the previous step created.
     */
    if (s->obj_count > 0 && h_parent != s->objs[s->obj_count - 1].handle) {
        s->status |= STATUS_RPC_REFUSED;
        return NV_ERR_INVALID_OBJECT_PARENT;
    }
    if (s->obj_count >= MAX_OBJECTS) {
        s->status |= STATUS_RPC_REFUSED;
        return NV_ERR_INSUFFICIENT_RESOURCES;
    }

    s->objs[s->obj_count].handle = h_object;
    s->objs[s->obj_count].class_id = h_class;
    s->objs[s->obj_count].parent = h_parent;
    s->obj_count++;
    (void)h_client;
    return NV_OK;
}

static uint32_t gsp_rm_free(NvGspStandinState *s, const uint8_t *params,
                            uint32_t params_len)
{
    uint32_t h_parent = rd32(params + FREE_OFF_HOBJECT_PARENT);
    uint32_t h_old = rd32(params + FREE_OFF_HOBJECT_OLD);
    uint32_t idx = MAX_OBJECTS;

    if (!s->handshake_done) {
        return NV_ERR_INVALID_STATE;
    }
    if (params_len < FREE_BYTES) {
        s->status |= STATUS_BAD_MESSAGE;
        return NV_ERR_INVALID_ARGUMENT;
    }
    for (uint32_t i = 0; i < s->obj_count; i++) {
        if (s->objs[i].handle == h_old) {
            idx = i;
            break;
        }
    }
    if (idx == MAX_OBJECTS) {
        s->status |= STATUS_RPC_REFUSED;
        return NV_ERR_OBJECT_NOT_FOUND; /* never allocated, or a double free */
    }
    if (s->objs[idx].parent != h_parent) {
        s->status |= STATUS_RPC_REFUSED;
        return NV_ERR_INVALID_OBJECT_PARENT;
    }
    if (idx != s->obj_count - 1) {
        s->status |= STATUS_RPC_REFUSED;
        return NV_ERR_INVALID_STATE; /* it still has a live child */
    }
    s->obj_count--;
    return NV_OK;
}

/* ── one command element ─────────────────────────────────────────────────── */
typedef struct Parsed {
    uint32_t mctp_header;
    uint32_t nvdm_header;
    uint32_t nvdm_type;
    const uint8_t *payload;
    uint32_t payload_len;
} Parsed;

static bool gsp_parse_element(NvGspStandinState *s, const uint8_t *buf,
                              uint32_t len, Parsed *out)
{
    uint32_t magic, mctp_payload_size, nvdm_payload_size, nvdm_header;

    if (len < QE_HEADER_BYTES) {
        s->status |= STATUS_BAD_MESSAGE;
        return false;
    }
    magic = rd32(buf + QE_MAGIC_OFF);
    mctp_payload_size = rd32(buf + QE_MCTP_PAYLOAD_SIZE_OFF);
    nvdm_header = rd32(buf + QE_NVDM_HEADER_OFF);
    nvdm_payload_size = rd32(buf + QE_NVDM_PAYLOAD_SIZE_OFF);

    if (magic == MCTP_MAGIC_SEEN) {
        return false; /* a stale duplicate: consumed, not answered */
    }
    if (magic != MCTP_MAGIC) {
        s->status |= STATUS_BAD_MESSAGE;
        return false;
    }
    if ((rd32(buf + QE_MCTP_HEADER_OFF) & 0xf) != MCTP_HEADER_VERSION_1 ||
        (nvdm_header & 0x7f) != MCTP_TYPE_VENDOR_PCI ||
        ((nvdm_header >> 8) & 0xffff) != MCTP_VENDOR_ID_NV) {
        s->status |= STATUS_BAD_MESSAGE;
        return false;
    }
    if (mctp_payload_size < QE_HEADER_BYTES ||
        mctp_payload_size > QUEUE_ELEMENT_SIZE_MAX) {
        s->status |= STATUS_BAD_MESSAGE;
        return false;
    }
    out->nvdm_type = (nvdm_header >> 24) & 0xff;
    if (out->nvdm_type != NVDM_TYPE_RM_RPC &&
        out->nvdm_type != NVDM_TYPE_GMCAPI) {
        s->status |= STATUS_BAD_MESSAGE;
        return false;
    }
    if (nvdm_payload_size > len - QE_PAYLOAD_OFF) {
        s->status |= STATUS_BAD_MESSAGE;
        return false;
    }

    out->mctp_header = rd32(buf + QE_MCTP_HEADER_OFF);
    out->nvdm_header = nvdm_header;
    out->payload = buf + QE_PAYLOAD_OFF;
    out->payload_len = nvdm_payload_size;
    return true;
}

/* Answer an RM RPC: echo function and sequence, carry the status word. */
static void gsp_answer_rpc(NvGspStandinState *s, const QueueGeom *rx,
                           const Parsed *in, uint32_t function,
                           uint32_t sequence, uint32_t status,
                           const uint8_t *params, uint32_t params_len)
{
    uint8_t *out = g_malloc0(RPC_HEADER_BYTES + params_len);

    wr32(out + RPC_OFF_VERSION, RPC_HEADER_VERSION);
    wr32(out + RPC_OFF_SIGNATURE, RPC_SIGNATURE_VALID);
    wr32(out + RPC_OFF_LENGTH, RPC_HEADER_BYTES + params_len);
    wr32(out + RPC_OFF_FUNCTION, function);
    wr32(out + RPC_OFF_RESULT, status);
    wr32(out + RPC_OFF_RESULT_PRIVATE, 0);
    wr32(out + RPC_OFF_SEQUENCE, sequence);
    wr32(out + RPC_OFF_CPU_RM_GFID, 0);
    if (params_len) {
        memcpy(out + RPC_HEADER_BYTES, params, params_len);
    }
    gsp_rx_push(s, rx, in->mctp_header, in->nvdm_header, out,
                RPC_HEADER_BYTES + params_len);
    g_free(out);
}

static void gsp_handle_rpc(NvGspStandinState *s, const QueueGeom *rx,
                           const Parsed *in)
{
    uint32_t function, sequence, status = NV_OK;
    uint8_t params[ALLOC_FIXED_BYTES];
    uint32_t params_len = 0;

    if (in->payload_len < RPC_HEADER_BYTES) {
        s->status |= STATUS_BAD_MESSAGE;
        return;
    }
    if (rd32(in->payload + RPC_OFF_VERSION) != RPC_HEADER_VERSION ||
        rd32(in->payload + RPC_OFF_SIGNATURE) != RPC_SIGNATURE_VALID) {
        s->status |= STATUS_BAD_MESSAGE;
        return;
    }
    function = rd32(in->payload + RPC_OFF_FUNCTION);
    sequence = rd32(in->payload + RPC_OFF_SEQUENCE);
    s->last_function = function;

    switch (function) {
    case RPC_NOP:
        break;
    case RPC_GSP_RM_ALLOC: {
        uint32_t body = in->payload_len - RPC_HEADER_BYTES;
        const uint8_t *req = in->payload + RPC_HEADER_BYTES;

        if (body < ALLOC_FIXED_BYTES) {
            s->status |= STATUS_BAD_MESSAGE;
            return;
        }
        status = gsp_rm_alloc(s, req, body);
        memset(params, 0, sizeof(params));
        wr32(params + ALLOC_OFF_HCLIENT, rd32(req + ALLOC_OFF_HCLIENT));
        wr32(params + ALLOC_OFF_HPARENT, rd32(req + ALLOC_OFF_HPARENT));
        wr32(params + ALLOC_OFF_HOBJECT, rd32(req + ALLOC_OFF_HOBJECT));
        wr32(params + ALLOC_OFF_HCLASS, rd32(req + ALLOC_OFF_HCLASS));
        wr32(params + ALLOC_OFF_STATUS, status);
        wr32(params + ALLOC_OFF_PARAMS_SIZE, 0);
        wr32(params + ALLOC_OFF_FLAGS, rd32(req + ALLOC_OFF_FLAGS));
        params_len = ALLOC_FIXED_BYTES;
        break;
    }
    case RPC_FREE: {
        uint32_t body = in->payload_len - RPC_HEADER_BYTES;
        const uint8_t *req = in->payload + RPC_HEADER_BYTES;

        if (body < FREE_BYTES) {
            s->status |= STATUS_BAD_MESSAGE;
            return;
        }
        status = gsp_rm_free(s, req, body);
        memset(params, 0, sizeof(params));
        wr32(params + FREE_OFF_HROOT, rd32(req + FREE_OFF_HROOT));
        wr32(params + FREE_OFF_HOBJECT_PARENT,
             rd32(req + FREE_OFF_HOBJECT_PARENT));
        wr32(params + FREE_OFF_HOBJECT_OLD, rd32(req + FREE_OFF_HOBJECT_OLD));
        wr32(params + FREE_OFF_STATUS, status);
        params_len = FREE_BYTES;
        break;
    }
    case RPC_GSP_RM_CONTROL:
        /* Whitelisted and minimal: the stand-in models no control call. */
        status = s->handshake_done ? NV_OK : NV_ERR_INVALID_STATE;
        if (status != NV_OK) {
            s->status |= STATUS_RPC_REFUSED;
        }
        break;
    default:
        /*
         * Everything else is refused, including the legacy vGPU
         * SET_GUEST_SYSTEM_INFO (1) and ALLOC_ROOT (2): the real GSP-RM on a
         * GA102 never accepts them, and a stand-in that did would let a guest
         * test pass on a path meow's card refuses.
         */
        s->status |= STATUS_UNSUPPORTED_FUNCTION;
        status = NV_ERR_INVALID_ARGUMENT;
        break;
    }

    gsp_answer_rpc(s, rx, in, function, sequence, status, params, params_len);
}

static void gsp_handle_gmcapi(NvGspStandinState *s, const QueueGeom *rx,
                              const Parsed *in)
{
    uint8_t out[GMCAPI_HEADER_BYTES];
    uint32_t command, union_field = 0;
    uint64_t sequence;

    if (in->payload_len < GMCAPI_HEADER_BYTES) {
        s->status |= STATUS_BAD_MESSAGE;
        return;
    }
    command = rd32(in->payload + GMCAPI_OFF_COMMAND) & GMCAPI_COMMAND_ID_MASK;
    sequence = rd64(in->payload + GMCAPI_OFF_SEQUENCE);
    s->last_function = command;

    if (command != GMCAPI_CMD_GSP_INIT) {
        s->status |= STATUS_UNSUPPORTED_FUNCTION;
        union_field = NV_ERR_INVALID_ARGUMENT;
    } else if (s->handshake_done) {
        /* A second handshake is out of order: the GSP is already up. */
        s->status |= STATUS_RPC_REFUSED;
        union_field = NV_ERR_INVALID_STATE;
    } else {
        s->handshake_done = true;
    }

    /*
     * The union field carries the refusal: GMCAPI has no status word of its
     * own, so the stand-in puts the nvstatuscodes value there. This is a
     * stand-in convention, documented in tools/nv-gsp-standin/README.md.
     */
    memset(out, 0, sizeof(out));
    wr32(out + GMCAPI_OFF_COMMAND, command);
    wr32(out + GMCAPI_OFF_SIZE, 0);
    wr64(out + GMCAPI_OFF_SEQUENCE, sequence);
    wr32(out + GMCAPI_OFF_UNION, union_field);
    gsp_rx_push(s, rx, in->mctp_header, in->nvdm_header, out, sizeof(out));
}

/* Post one event into the status queue (GPU-9 step 10). */
static void gsp_post_event(NvGspStandinState *s, const QueueGeom *rx,
                           uint32_t event)
{
    uint8_t out[RPC_HEADER_BYTES + OS_ERROR_LOG_BYTES];
    uint32_t body = 0;
    uint8_t *b = out + RPC_HEADER_BYTES;

    memset(out, 0, sizeof(out));
    switch (event) {
    case EVENT_POST_EVENT:
        body = POST_EVENT_FIXED_BYTES;
        wr32(b + 0, 0x1);  /* hClient */
        wr32(b + 4, 0x2);  /* hEvent */
        wr32(b + 8, 0);    /* notifyIndex */
        wr32(b + 12, 0);   /* data */
        wr16(b + 16, 0);   /* info16 */
        wr32(b + 20, NV_OK); /* status */
        wr32(b + 24, 0);   /* eventDataSize */
        wr32(b + 28, 0);   /* bNotifyList */
        break;
    case EVENT_RC_TRIGGERED:
        body = RC_TRIGGERED_FIXED_BYTES;
        wr32(b + 0, 0);            /* nv2080EngineType */
        wr32(b + 4, INVALID_CHID); /* chid: not tied to a channel */
        wr32(b + 8, 0);            /* gfid */
        wr32(b + 12, 0);           /* exceptLevel */
        wr32(b + 16, 0);           /* exceptType */
        wr32(b + 20, 0);           /* scope */
        wr16(b + 24, 0);           /* partitionAttributionId */
        wr32(b + 28, 0x1000);      /* mmuFaultAddrLo */
        wr32(b + 32, 0);           /* mmuFaultAddrHi */
        wr32(b + 36, 0);           /* mmuFaultType */
        wr32(b + 40, 0);           /* bCallbackNeeded */
        wr32(b + 44, 0);           /* rcChannelInfoType */
        wr32(b + 48, 0x2000);      /* instblkAddrLo */
        wr32(b + 52, 0);           /* instblkAddrHi */
        wr32(b + 56, 0);           /* instblkAperture */
        wr32(b + 60, 0);           /* bHangDebugDumpStaged */
        wr32(b + 64, 0);           /* rcJournalBufferSize */
        break;
    case EVENT_OS_ERROR_LOG:
        body = OS_ERROR_LOG_BYTES;
        wr32(b + 0, 119);          /* exceptType: Xid GSP_RPC_TIMEOUT */
        wr32(b + 4, 0);            /* preemptiveRemovalPreviousXid */
        wr32(b + 8, 0);            /* runlistId */
        wr32(b + 12, INVALID_CHID); /* chid */
        /* errString is a fixed char[0x100] at offset 16: leave it empty. */
        break;
    default:
        return;
    }

    wr32(out + RPC_OFF_VERSION, RPC_HEADER_VERSION);
    wr32(out + RPC_OFF_SIGNATURE, RPC_SIGNATURE_VALID);
    wr32(out + RPC_OFF_LENGTH, RPC_HEADER_BYTES + body);
    wr32(out + RPC_OFF_FUNCTION, event); /* the function field IS the event */
    wr32(out + RPC_OFF_RESULT, NV_OK);
    wr32(out + RPC_OFF_SEQUENCE, ++s->event_count);
    gsp_rx_push(s, rx, 0xC0000001u /* SOM|EOM|version 1 */,
                ((uint32_t)NVDM_TYPE_RM_RPC << 24) |
                ((uint32_t)MCTP_VENDOR_ID_NV << 8) | MCTP_TYPE_VENDOR_PCI,
                out, RPC_HEADER_BYTES + body);
}

/*
 * Reset every piece of device state, so two guest tests can each start from a
 * known device. The BARs, the MSI-X capability and the register window stay
 * mapped; the queue pointers, the object table, the handshake and the counters
 * go back to zero, and the guest has to re-program the control window.
 */
static void gsp_reset(NvGspStandinState *s)
{
    memset(s->mailbox, 0, sizeof(s->mailbox));
    memset(s->queue_head, 0, sizeof(s->queue_head));
    memset(s->queue_tail, 0, sizeof(s->queue_tail));
    s->falcon_mailbox0 = 0;
    s->falcon_mailbox1 = 0;
    s->tx_base = 0;
    s->rx_base = 0;
    s->tx_size = 0;
    s->rx_size = 0;
    s->status = 0;
    s->last_function = 0;
    s->seq = 0;
    s->irq_count = 0;
    s->event_count = 0;
    s->obj_count = 0;
    s->handshake_done = false;

    s->channel_handle = 0;
    s->push_base = 0;
    s->push_size = 0;
    s->fence_value = 0;
    s->channel_methods = 0;
    s->channel_noops = 0;
    s->channel_notify_addr = 0;
    s->channel_notify_count = 0;
    s->channel_qmd_version = 0;
    s->channel_completions = 0;
}

/* Fetch and answer every pending command-queue message. */static void gsp_doorbell(NvGspStandinState *s)
{
    QueueGeom tx, rx;
    uint8_t *buf;
    uint32_t processed = 0;

    if (!gsp_arm(s, &tx, &rx)) {
        return;
    }

    buf = g_malloc(tx.msg_size);
    while (s->queue_tail[QUEUE_COMMAND] != s->queue_head[QUEUE_COMMAND]) {
        uint32_t idx = s->queue_tail[QUEUE_COMMAND] % tx.msg_count;
        uint64_t pa = tx.base + tx.entry_off + (uint64_t)idx * tx.msg_size;
        Parsed in;

        if (!gsp_dma_read(s, pa, buf, tx.msg_size)) {
            break;
        }
        if (gsp_parse_element(s, buf, tx.msg_size, &in)) {
            if (in.nvdm_type == NVDM_TYPE_GMCAPI) {
                gsp_handle_gmcapi(s, &rx, &in);
            } else {
                gsp_handle_rpc(s, &rx, &in);
            }
        }
        s->queue_tail[QUEUE_COMMAND]++;
        s->seq++;
        processed++;
        if (s->status & STATUS_RX_FULL) {
            break;
        }
    }
    g_free(buf);

    if (processed) {
        msix_notify(PCI_DEVICE(s), 0);
        s->irq_count++;
    }
}

static void gsp_event_doorbell(NvGspStandinState *s, uint64_t val)
{
    QueueGeom tx, rx;
    uint32_t event;

    switch (val) {
    case 1:
        event = EVENT_POST_EVENT;
        break;
    case 2:
        event = EVENT_RC_TRIGGERED;
        break;
    case 3:
        event = EVENT_OS_ERROR_LOG;
        break;
    default:
        return;
    }
    if (!gsp_arm(s, &tx, &rx)) {
        return;
    }
    gsp_post_event(s, &rx, event);
    msix_notify(PCI_DEVICE(s), 0);
    s->irq_count++;
}

/* ── the compute channel submit path (GPU-9 step 9, stand-in half) ───────────
 *
 * The stand-in models one compute channel: a push buffer in guest memory, a
 * doorbell, and the method stream the plan's §7 step 7 writes. It executes
 * only what the published headers justify, and it mirrors
 * `kernel/src/gpu/nvidia/submit.rs` method for method — the guest test asserts
 * the same refusals that module's host tests do.
 *
 *   - the NV906F incrementing method header (opcode 1, data-word count in
 *     28:16, subchannel in 15:13, method in dwords in 11:0) on subchannel 1
 *     (`SUBC_NVC6C0`, nv_push.h:87). Every other opcode is refused:
 *     `cl906f.h` publishes no field layout for NON_INC, IMMD's data is only 13
 *     bits wide while every method modelled here takes a full word, and the
 *     stand-in has a single segment for END_PB_SEGMENT to end;
 *   - the eight NVC6C0 methods the exit test needs, each with exactly one
 *     32-bit data word;
 *   - `SET_QMD_VERSION` followed by a `CHECK_QMD_VERSION` that must agree with
 *     it. The device checks that the two words agree and nothing more: the
 *     numeric encoding of a version in those words is not published (see the
 *     ASSUMPTION in submit.rs), so the stand-in does not pretend to know it;
 *   - `SET_NOTIFY_A` (upper 8 bits) + `SET_NOTIFY_B` (lower 32) naming the
 *     notify address, then `NOTIFY`.
 *
 * Two stand-in conventions, both labelled. What a NOTIFY writes is one: the
 * headers publish the address and the type, never the payload, so the device
 * writes the word the guest put in `CTL_FENCE_VALUE`, which is what lets a
 * test prove the write happened. The doorbell is the other: which BAR aperture
 * carries a compute doorbell on a GA102 is unverified (plan §9, step 11), so
 * the channel doorbell lives in this control window and guesses no aperture.
 *
 * A refused stream stops where it was refused: nothing after the offending
 * word runs, so a refusal can never reach a later NOTIFY. A notify that already
 * ran keeps its write and its completion interrupt — the engine executes
 * methods in order, and an interrupt already raised is not withdrawn — while
 * the refusal itself raises nothing: the status bits carry it.
 */
static bool channel_method_is_modelled(uint32_t method)
{
    switch (method) {
    case NVC6C0_SET_OBJECT:
    case NVC6C0_NO_OPERATION:
    case NVC6C0_SET_NOTIFY_A:
    case NVC6C0_SET_NOTIFY_B:
    case NVC6C0_NOTIFY:
    case NVC6C0_WAIT_FOR_IDLE:
    case NVC6C0_SET_QMD_VERSION:
    case NVC6C0_CHECK_QMD_VERSION:
        return true;
    default:
        return false;
    }
}

static bool channel_is_live(NvGspStandinState *s, uint32_t handle)
{
    for (uint32_t i = 0; i < s->obj_count; i++) {
        if (s->objs[i].handle == handle &&
            s->objs[i].class_id == AMPERE_COMPUTE_A) {
            return true;
        }
    }
    return false;
}

/* The per-submit read-backs start each submit at zero; the status bits and
 * the completion count are cumulative on purpose. */
static void gsp_channel_reset_counters(NvGspStandinState *s)
{
    s->channel_methods = 0;
    s->channel_noops = 0;
    s->channel_notify_addr = 0;
    s->channel_notify_count = 0;
    s->channel_qmd_version = 0;
}

static void gsp_channel_doorbell(NvGspStandinState *s)
{
    uint8_t *buf;
    uint32_t words, at = 0, data = 0;
    uint32_t upper = 0, lower = 0, qmd_word = 0, methods = 0, noops = 0;
    bool have_upper = false, have_lower = false, qmd_set = false;
    bool stop = false, awaken = false;

    gsp_channel_reset_counters(s);

    /* The channel has to be a live compute object, which means the handshake
     * and the whole object chain ran: that is the exit test's "the channel
     * handle is live". */
    if (!channel_is_live(s, s->channel_handle)) {
        s->status |= STATUS_NO_CHANNEL;
        return;
    }
    if (s->push_base == 0 || s->push_size == 0 ||
        (s->push_size % 4) != 0 || s->push_size > PUSH_MAX_BYTES) {
        s->status |= STATUS_BAD_PUSH;
        return;
    }

    buf = g_malloc(s->push_size);
    if (!gsp_dma_read(s, s->push_base, buf, s->push_size)) {
        g_free(buf);
        return; /* DMA_ERROR is already set */
    }

    words = s->push_size / 4;
    while (at < words && !stop) {
        uint32_t hdr = rd32(buf + (uint64_t)at * 4);
        uint32_t opcode = hdr >> PKHDR_OPCODE_SHIFT;
        uint32_t count = (hdr >> PKHDR_COUNT_SHIFT) & PKHDR_COUNT_MASK;
        uint32_t subc = (hdr >> PKHDR_SUBCHANNEL_SHIFT) & PKHDR_SUBCHANNEL_MASK;
        uint32_t method = (hdr & PKHDR_ADDRESS_MASK) << 2;

        at++;
        if (opcode != PKHDR_OPCODE_INCR) {
            s->status |= STATUS_BAD_PUSH;
            break;
        }
        if (subc != SUBC_NVC6C0) {
            s->status |= STATUS_BAD_PUSH;
            break;
        }
        if (count > words - at) {
            s->status |= STATUS_BAD_PUSH;
            break;
        }
        if (!channel_method_is_modelled(method)) {
            s->status |= STATUS_UNSUPPORTED_METHOD;
            break;
        }
        if (count != 1) {
            s->status |= STATUS_BAD_PUSH;
            break;
        }
        data = rd32(buf + (uint64_t)at * 4);
        at++;

        switch (method) {
        case NVC6C0_SET_OBJECT:
            /* ENGINE_ID is carried, never checked: the header publishes the
             * field and we have no citable value for a compute engine id. */
            if ((data & SET_OBJECT_CLASS_ID_MASK) != AMPERE_COMPUTE_A) {
                s->status |= STATUS_BAD_PUSH;
                stop = true;
            }
            break;
        case NVC6C0_NO_OPERATION:
            noops++;
            break;
        case NVC6C0_WAIT_FOR_IDLE:
            break;
        case NVC6C0_SET_NOTIFY_A:
            upper = data & NOTIFY_ADDRESS_UPPER_MASK;
            have_upper = true;
            break;
        case NVC6C0_SET_NOTIFY_B:
            lower = data;
            have_lower = true;
            break;
        case NVC6C0_NOTIFY: {
            uint8_t word[4];

            if (!have_upper || !have_lower) {
                s->status |= STATUS_NOTIFY_UNSET;
                stop = true;
                break;
            }
            if (data != NVC6C0_NOTIFY_TYPE_WRITE_ONLY &&
                data != NVC6C0_NOTIFY_TYPE_WRITE_THEN_AWAKEN) {
                s->status |= STATUS_BAD_PUSH;
                stop = true;
                break;
            }
            s->channel_notify_addr = ((uint64_t)upper << 32) | lower;
            wr32(word, s->fence_value);
            if (!gsp_dma_write(s, s->channel_notify_addr, word, sizeof(word))) {
                stop = true;
                break;
            }
            s->channel_notify_count++;
            if (data == NVC6C0_NOTIFY_TYPE_WRITE_THEN_AWAKEN) {
                awaken = true;
            }
            break;
        }
        case NVC6C0_SET_QMD_VERSION:
            qmd_set = true;
            qmd_word = data;
            s->channel_qmd_version = data;
            break;
        case NVC6C0_CHECK_QMD_VERSION:
            if (!qmd_set || data != qmd_word) {
                s->status |= STATUS_QMD_VERSION_MISMATCH;
                stop = true;
            }
            break;
        default:
            /* Unreachable: channel_method_is_modelled() is the guard. */
            s->status |= STATUS_UNSUPPORTED_METHOD;
            stop = true;
            break;
        }
        if (!stop) {
            methods++;
        }
    }
    g_free(buf);

    s->channel_methods = methods;
    s->channel_noops = noops;
    if (awaken) {
        msix_notify(PCI_DEVICE(s), 0);
        s->irq_count++;
        s->channel_completions++;
    }
}

/* ── BAR0: the NV_PGSP register window ───────────────────────────────────── */
static uint64_t nv_gsp_bar0_read(void *opaque, hwaddr addr, unsigned size)
{
    NvGspStandinState *s = opaque;
    uint64_t val = 0;

    if (addr == REG_FALCON_MAILBOX0) {
        val = s->falcon_mailbox0;
    } else if (addr == REG_FALCON_MAILBOX1) {
        val = s->falcon_mailbox1;
    } else if (addr == REG_FALCON_ENGINE) {
        val = 0; /* out of reset: the RESET bit reads clear */
    } else if (addr == REG_FBIF_BASE) {
        val = FBIF_BASE_VALUE;
    } else if (addr >= REG_MAILBOX(0) &&
               addr <= REG_MAILBOX(MAILBOX_COUNT - 1)) {
        val = s->mailbox[(addr - REG_MAILBOX(0)) >> 2];
    } else if (addr == REG_QUEUE_HEAD(QUEUE_COMMAND)) {
        val = s->queue_head[QUEUE_COMMAND];
    } else if (addr == REG_QUEUE_TAIL(QUEUE_COMMAND)) {
        val = s->queue_tail[QUEUE_COMMAND];
    } else if (addr == REG_QUEUE_HEAD(QUEUE_STATUS)) {
        val = s->queue_head[QUEUE_STATUS];
    } else if (addr == REG_QUEUE_TAIL(QUEUE_STATUS)) {
        val = s->queue_tail[QUEUE_STATUS];
    }
    return val;
}

static void nv_gsp_bar0_write(void *opaque, hwaddr addr, uint64_t val,
                              unsigned size)
{
    NvGspStandinState *s = opaque;

    if (addr == REG_FALCON_MAILBOX0) {
        s->falcon_mailbox0 = (uint32_t)val;
    } else if (addr == REG_FALCON_MAILBOX1) {
        s->falcon_mailbox1 = (uint32_t)val;
    } else if (addr >= REG_MAILBOX(0) &&
               addr <= REG_MAILBOX(MAILBOX_COUNT - 1)) {
        s->mailbox[(addr - REG_MAILBOX(0)) >> 2] = (uint32_t)val;
    } else if (addr == REG_QUEUE_HEAD(QUEUE_COMMAND)) {
        /* The CPU publishes its command-queue write pointer. */
        s->queue_head[QUEUE_COMMAND] = (uint32_t)val;
    } else if (addr == REG_QUEUE_TAIL(QUEUE_STATUS)) {
        /* The CPU publishes its status-queue read pointer. */
        s->queue_tail[QUEUE_STATUS] = (uint32_t)val;
    }
    /*
     * Everything else is read-only or device-owned: FALCON_ENGINE and
     * FBIF_BASE are constants here, and QUEUE_TAIL(0) / QUEUE_HEAD(1) belong
     * to the GSP side, so a guest write to them is ignored.
     */
}

/* ── BAR1: the stand-in-only control window ──────────────────────────────── */
static uint64_t nv_gsp_bar1_read(void *opaque, hwaddr addr, unsigned size)
{
    NvGspStandinState *s = opaque;
    uint64_t val = 0;

    switch (addr) {
    case CTL_TX_BASE_LO:
        val = (uint32_t)s->tx_base;
        break;
    case CTL_TX_BASE_HI:
        val = (uint32_t)(s->tx_base >> 32);
        break;
    case CTL_RX_BASE_LO:
        val = (uint32_t)s->rx_base;
        break;
    case CTL_RX_BASE_HI:
        val = (uint32_t)(s->rx_base >> 32);
        break;
    case CTL_TX_SIZE:
        val = s->tx_size;
        break;
    case CTL_RX_SIZE:
        val = s->rx_size;
        break;
    case CTL_STATUS:
        val = s->status;
        break;
    case CTL_LAST_FUNCTION:
        val = s->last_function;
        break;
    case CTL_SEQ:
        val = s->seq;
        break;
    case CTL_IRQ_COUNT:
        val = s->irq_count;
        break;
    case CTL_EVENT_COUNT:
        val = s->event_count;
        break;
    case CTL_CHANNEL_HANDLE:
        val = s->channel_handle;
        break;
    case CTL_PUSH_BASE_LO:
        val = (uint32_t)s->push_base;
        break;
    case CTL_PUSH_BASE_HI:
        val = (uint32_t)(s->push_base >> 32);
        break;
    case CTL_PUSH_SIZE:
        val = s->push_size;
        break;
    case CTL_FENCE_VALUE:
        val = s->fence_value;
        break;
    case CTL_CHANNEL_METHODS:
        val = s->channel_methods;
        break;
    case CTL_CHANNEL_NOOPS:
        val = s->channel_noops;
        break;
    case CTL_CHANNEL_NOTIFY_ADDR_LO:
        val = (uint32_t)s->channel_notify_addr;
        break;
    case CTL_CHANNEL_NOTIFY_ADDR_HI:
        val = (uint32_t)(s->channel_notify_addr >> 32);
        break;
    case CTL_CHANNEL_NOTIFY_COUNT:
        val = s->channel_notify_count;
        break;
    case CTL_CHANNEL_QMD_VERSION:
        val = s->channel_qmd_version;
        break;
    case CTL_CHANNEL_COMPLETIONS:
        val = s->channel_completions;
        break;
    default:
        break;
    }
    return val;
}

static void nv_gsp_bar1_write(void *opaque, hwaddr addr, uint64_t val,
                              unsigned size)
{
    NvGspStandinState *s = opaque;

    switch (addr) {
    case CTL_TX_BASE_LO:
        s->tx_base = (s->tx_base & 0xffffffff00000000ull) | (uint32_t)val;
        break;
    case CTL_TX_BASE_HI:
        s->tx_base = (s->tx_base & 0xffffffffull) |
                     ((uint64_t)(uint32_t)val << 32);
        break;
    case CTL_RX_BASE_LO:
        s->rx_base = (s->rx_base & 0xffffffff00000000ull) | (uint32_t)val;
        break;
    case CTL_RX_BASE_HI:
        s->rx_base = (s->rx_base & 0xffffffffull) |
                     ((uint64_t)(uint32_t)val << 32);
        break;
    case CTL_TX_SIZE:
        s->tx_size = (uint32_t)val;
        break;
    case CTL_RX_SIZE:
        s->rx_size = (uint32_t)val;
        break;
    case CTL_DOORBELL:
        if (val == 1) {
            gsp_doorbell(s);
        }
        break;
    case CTL_EVENT_DOORBELL:
        gsp_event_doorbell(s, val);
        break;
    case CTL_RESET:
        if (val == 1) {
            gsp_reset(s);
        }
        break;
    case CTL_CHANNEL_HANDLE:
        s->channel_handle = (uint32_t)val;
        break;
    case CTL_PUSH_BASE_LO:
        s->push_base = (s->push_base & 0xffffffff00000000ull) | (uint32_t)val;
        break;
    case CTL_PUSH_BASE_HI:
        s->push_base = (s->push_base & 0xffffffffull) |
                       ((uint64_t)(uint32_t)val << 32);
        break;
    case CTL_PUSH_SIZE:
        s->push_size = (uint32_t)val;
        break;
    case CTL_FENCE_VALUE:
        s->fence_value = (uint32_t)val;
        break;
    case CTL_CHANNEL_DOORBELL:
        if (val == 1) {
            gsp_channel_doorbell(s);
        }
        break;
    case CTL_CHANNEL_CLEAR:
        /*
         * The status bits are sticky so one submit's refusal is still visible
         * after the next one starts; this clears the five channel bits, and
         * only those, so a guest test can prove each refusal on its own.
         */
        if (val == 1) {
            s->status &= ~(STATUS_BAD_PUSH | STATUS_UNSUPPORTED_METHOD |
                           STATUS_QMD_VERSION_MISMATCH | STATUS_NOTIFY_UNSET |
                           STATUS_NO_CHANNEL);
        }
        break;
    default:
        /*
         * Read-only: STATUS, LAST_FUNCTION, SEQ, IRQ_COUNT, EVENT_COUNT and
         * the channel read-backs (METHODS, NOOPS, NOTIFY_ADDR_LO/HI,
         * NOTIFY_COUNT, QMD_VERSION, COMPLETIONS).
         */
        break;
    }

    /*
     * Arm on every control write, so the status-queue header is published as
     * soon as the four base/size registers are programmed — the driver links
     * the RX ring by reading that header, and it does so before it rings the
     * doorbell for the first time.
     */
    if (addr <= CTL_RX_SIZE) {
        QueueGeom tx, rx;

        gsp_arm(s, &tx, &rx);
    }
}

static const MemoryRegionOps nv_gsp_bar0_ops = {
    .read = nv_gsp_bar0_read,
    .write = nv_gsp_bar0_write,
    .endianness = DEVICE_LITTLE_ENDIAN,
    .impl = {
        .min_access_size = 4,
        .max_access_size = 4,
    },
};

static const MemoryRegionOps nv_gsp_bar1_ops = {
    .read = nv_gsp_bar1_read,
    .write = nv_gsp_bar1_write,
    .endianness = DEVICE_LITTLE_ENDIAN,
    .impl = {
        .min_access_size = 4,
        .max_access_size = 4,
    },
};

static void nv_gsp_realize(PCIDevice *pci_dev, Error **errp)
{
    NvGspStandinState *s = NV_GSP_STANDIN(pci_dev);
    uint8_t *conf = pci_dev->config;

    conf[PCI_INTERRUPT_PIN] = 0;

    memory_region_init_io(&s->bar0, OBJECT(s), &nv_gsp_bar0_ops, s,
                          "nv-gsp-standin-bar0", BAR0_SIZE);
    memory_region_init_io(&s->bar1, OBJECT(s), &nv_gsp_bar1_ops, s,
                          "nv-gsp-standin-bar1", BAR1_SIZE);

    pci_register_bar(pci_dev, 0, PCI_BASE_ADDRESS_SPACE_MEMORY, &s->bar0);
    pci_register_bar(pci_dev, 1, PCI_BASE_ADDRESS_SPACE_MEMORY, &s->bar1);

    /* One MSI-X vector, table and PBA at the top of the control BAR. */
    if (msix_init(pci_dev, 1, &s->bar1, 1, BAR1_SIZE - 32, &s->bar1, 1,
                  BAR1_SIZE - 16, 0, errp) != 0) {
        return;
    }
    /*
     * QEMU drops `msix_notify()` for an entry that was never marked used, and
     * a stand-in has no driver-side allocation to do it: without this the
     * device would raise its interrupt and nothing would ever arrive.
     */
    msix_vector_use(pci_dev, 0);

    conf[PCI_CLASS_DEVICE] = PCI_CLASS_OTHERS & 0xff;
    conf[PCI_CLASS_DEVICE + 1] = (PCI_CLASS_OTHERS >> 8) & 0xff;
    pci_dev->cap_present |= QEMU_PCI_CAP_MSIX;
}

static void nv_gsp_class_init(ObjectClass *klass, const void *data)
{
    DeviceClass *dc = DEVICE_CLASS(klass);
    PCIDeviceClass *k = PCI_DEVICE_CLASS(klass);

    k->realize = nv_gsp_realize;
    k->vendor_id = NV_GSP_STANDIN_VENDOR_ID;
    k->device_id = NV_GSP_STANDIN_DEVICE_ID;
    k->class_id = PCI_CLASS_OTHERS;
    set_bit(DEVICE_CATEGORY_MISC, dc->categories);
    dc->desc = "NVIDIA GA102 GSP-RM stand-in for AIOS GPU-9 tests";
}

static const TypeInfo nv_gsp_standin_info = {
    .name = TYPE_NV_GSP_STANDIN,
    .parent = TYPE_PCI_DEVICE,
    .instance_size = sizeof(NvGspStandinState),
    .class_init = nv_gsp_class_init,
    .interfaces = (const InterfaceInfo[]) {
        { INTERFACE_PCIE_DEVICE },
        { INTERFACE_CONVENTIONAL_PCI_DEVICE },
        { },
    },
};

static void nv_gsp_register_types(void)
{
    type_register_static(&nv_gsp_standin_info);
}

type_init(nv_gsp_register_types)
