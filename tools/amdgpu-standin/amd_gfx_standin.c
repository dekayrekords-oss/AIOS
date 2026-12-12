/*
 * SPDX-License-Identifier: GPL-2.0-only
 *
 * QEMU stand-in for an AMD Raphael iGPU (GFX10.3 / gfx1036) — AIOS GPU-7 step 6.
 *
 * Why GPL-2.0: this file is built into QEMU, which is GPL-2.0, so the combined
 * work is GPL-2.0. We license our addition the same way so the combined build
 * stays clean. The file is a QEMU-only device: it is never linked into the
 * AIOS kernel or any other AIOS artifact — the guest only sees guest-side
 * register semantics (BAR0 window, doorbell, MSI-X), which are hardware facts,
 * not code. See tools/amdgpu-standin/README.md in the AIOS repo.
 *
 * What it emulates (the minimum for GPU-7 steps 7+ with no real card):
 *   - a PCI function (1b36:0015, class "other") with BAR0 and one MSI-X vector
 *   - the CP/HQD register window: BAR0 dword n is compute-MQD word 128+n for
 *     n in 0..56 — exactly the range hqd_load_v10_3() copies on real hardware
 *     (drivers/gpu/drm/amd/amdgpu/amdgpu_amdkfd_gfx_v10_3.c:206-214)
 *   - a doorbell at BAR0+0x100: fetching and executing the queue's PM4 ring
 *   - the SH register file: the SH-space window [0xB000,0xC000) that
 *     PACKET3_SET_SH_REG addresses with the dword field (reg-0xB000)>>2
 *     (the same encoding Mesa's ac_cmdbuf.h:387 and Linux's
 *     PACKET3_SET_SH_REG_START=0x2c00 / END=0x3000, soc15d.h:436-437, use)
 *   - a PM4 interpreter for the packets GPU-7 step 7 needs: NOP, WRITE_DATA,
 *     RELEASE_MEM, SET_SH_REG, EVENT_WRITE, DISPATCH_DIRECT
 *   - EOP semantics: the fence word is written, the read pointer is reported
 *     to the rptr-report address, and MSI-X vector 0 is raised exactly once
 *
 * Deliberately NOT emulated: any actual shader execution (a DISPATCH_DIRECT is
 * acknowledged, not computed), GART/VMID translation, the PSP, and thermal or
 * clock behaviour. Those are real-hardware concerns for later steps.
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

#define TYPE_AMD_GFX_STANDIN "amd-gfx-standin"
typedef struct AmdGfxStandinState AmdGfxStandinState;
DECLARE_INSTANCE_CHECKER(AmdGfxStandinState, AMD_GFX_STANDIN,
                         TYPE_AMD_GFX_STANDIN)

/*
 * PCI id: 1b36 is Red Hat's donated QEMU range (docs/specs/pci-ids.rst); the
 * assigned list ends at 0014 (:101-104), so 0015 is the next unassigned id
 * (1b36:0006 is the Rocker switch, :73-74 — not ours). The id is not an AMD
 * vendor id (0x1002), so any "is this an AMD GPU?" guest check still skips
 * this device — the AIOS kernel's future gpu.amd_identify test included.
 */
#define AMD_GFX_STANDIN_VENDOR_ID  PCI_VENDOR_ID_REDHAT /* 0x1b36 */
#define AMD_GFX_STANDIN_DEVICE_ID  0x0015

/* BAR0 layout (4 KiB). */
#define BAR0_SIZE                  (4 * KiB)
#define BAR0_CP_MQD_BASE           0x0000  /* MQD words 128..183 -> dwords 0..55 */
#define BAR0_CP_MQD_LAST           0x00dc
#define BAR0_DOORBELL              0x0100  /* any write is a doorbell write */
#define BAR0_SH_BASE               0x0200  /* SH register window: dword k =
                                             SH (0xB000 + 4k), k in 0..0x3ff */
#define BAR0_SH_LAST               0x07fc
#define BAR0_STATUS                0x0f00  /* read-only status */
#define BAR0_ERR                   0x0f04  /* last error code */
#define BAR0_VERSION               0x0f08  /* stand-in "GC version" register */

/* BAR0_STATUS bits. */
#define STATUS_DOORBELL_WITHOUT_QUEUE  BIT(0)
#define STATUS_BAD_PACKET             BIT(1)
#define STATUS_RING_OVERRUN           BIT(2)

/* BAR0_ERR codes. */
#define ERR_NONE        0
#define ERR_NOT_ACTIVE  1
#define ERR_BAD_PACKET  2
#define ERR_RING_READ   3

/*
 * BAR0_VERSION: the GC 10.3.6 packing from the AIOS GPU-7 plan §2 —
 * major bits 19:16, minor 15:12, revision 11:8. 0xa<<16 | 0x3<<12 | 0x6<<8
 * = 0x000a_3600. AIOS's discovery parser has the real version on hardware;
 * this register is what the stand-in hands it in QEMU.
 */
#define AMD_GFX_STANDIN_GC_VERSION  0x000a3600

/* PM4 packet opcodes (Linux drivers/gpu/drm/amd/amdgpu/soc15d.h, MIT). */
#define PM4_NOP          0x10
#define PM4_DISPATCH     0x15
#define PM4_WRITE_DATA   0x37
#define PM4_EVENT_WRITE  0x46
#define PM4_RELEASE_MEM  0x49
#define PM4_SET_SH_REG   0x76

/* The SH register space: base 0xB000, 0x400 dwords (Mesa sid.h:18-19). */
#define SH_BASE          0xB000
#define SH_SIZE          (0x400)

/* The compute MQD CP block the HQD loader copies (mqd.rs word offsets). */
#define MQD_W_PQ_BASE_LO           136
#define MQD_W_PQ_BASE_HI           137
#define MQD_W_RPTR_REPORT_ADDR_LO  139
#define MQD_W_RPTR_REPORT_ADDR_HI  140
#define MQD_W_ACTIVE               130
#define MQD_W_PQ_WPTR_LO           175
#define MQD_W_PQ_WPTR_HI           176

#define RING_MAX_DWORDS (64 * KiB)

typedef struct AmdGfxStandinState {
    PCIDevice parent_obj;

    MemoryRegion bar0;
    MemoryRegion bar_sh;

    /* The CP/HQD register file: BAR0 dword n is MQD word 128+n. */
    uint32_t mqd_cp[56];
    /* The SH register file: dword k is SH-space register 0xB000 + 4k. */
    uint32_t sh[SH_SIZE];

    uint32_t status;
    uint32_t err;
} AmdGfxStandinState;

static uint32_t amd_gfx_cp_word_addr(hwaddr addr)
{
    /* addr -> MQD word index (128..183); 0xffffffff when out of the window. */
    if (addr > BAR0_CP_MQD_LAST) {
        return 0xffffffff;
    }
    return 128 + (addr >> 2);
}

static uint64_t amd_gfx_bar_read(void *opaque, hwaddr addr, unsigned size)
{
    AmdGfxStandinState *s = opaque;
    uint64_t val = 0;

    switch (addr) {
    case BAR0_STATUS:
        val = s->status;
        break;
    case BAR0_ERR:
        val = s->err;
        break;
    case BAR0_VERSION:
        val = AMD_GFX_STANDIN_GC_VERSION;
        break;
    default:
        if (addr <= BAR0_CP_MQD_LAST) {
            uint32_t word = amd_gfx_cp_word_addr(addr);
            val = word < 184 && word >= 128 ? s->mqd_cp[word - 128] : 0;
        } else if (addr >= BAR0_SH_BASE && addr <= BAR0_SH_LAST) {
            uint32_t k = (addr - BAR0_SH_BASE) >> 2;
            val = s->sh[k];
        } else {
            val = 0;
        }
        break;
    }
    return val;
}

/* Read `len` dwords of the guest's PM4 ring into buf via a PCI DMA read. */
static bool amd_gfx_ring_read(AmdGfxStandinState *s, uint64_t pa,
                              uint32_t *buf, uint32_t dwords)
{
    if (dwords > RING_MAX_DWORDS || dwords == 0) {
        return false;
    }
    return pci_dma_read(PCI_DEVICE(s), pa, buf, (size_t)dwords * 4) == MEMTX_OK;
}

/* Write the queue's read pointer back to its report address. */
static void amd_gfx_report_rptr(AmdGfxStandinState *s, uint32_t rptr)
{
    uint64_t pa = ((uint64_t)s->mqd_cp[MQD_W_RPTR_REPORT_ADDR_HI - 128] << 32) |
                  s->mqd_cp[MQD_W_RPTR_REPORT_ADDR_LO - 128];
    pci_dma_write(PCI_DEVICE(s), pa, &rptr, 4);
}

/*
 * Execute one PM4 packet starting at buf[0]. Returns the number of dwords the
 * packet occupies, or 0 when the packet is unknown (the caller sets the
 * error state). *eop is set when the packet ends a pipe.
 */
static uint32_t amd_gfx_pm4(AmdGfxStandinState *s, const uint32_t *buf,
                            uint32_t avail, bool *eop)
{
    uint32_t type = buf[0] >> 30;
    uint32_t count = (buf[0] >> 8) & 0x3fff;
    uint32_t op = buf[0] & 0xff;
    uint32_t n = 0; /* dwords consumed after the header */

    if (type != 3 || count == 0) {
        return 0;
    }
    switch (op) {
    case PM4_NOP:
        /* A no-op: count+1 dwords total, nothing to do. */
        n = count;
        break;
    case PM4_SET_SH_REG:
        /* reg = ((reg_field - 0) << 2) + SH_BASE; one dword per register. */
        if (count < 1) {
            return 0;
        }
        for (uint32_t i = 0; i < count; i++) {
            uint32_t reg = buf[1 + 2 * i];
            uint32_t val = buf[2 + 2 * i];
            if ((reg & 0xffff0000) || (reg >> 2) >= SH_SIZE) {
                return 0;
            }
            s->sh[reg >> 2] = val;
        }
        n = count * 2;
        break;
    case PM4_WRITE_DATA:
    case PM4_RELEASE_MEM: {
        /* Write a value to guest memory; RELEASE_MEM is the EOP event. */
        if (op == PM4_RELEASE_MEM && count == 6) {
            /* dw1 = event control, dw2/3 = addr, dw4/5 = data (gfx_v10_0.c:8721) */
            uint64_t pa = ((uint64_t)buf[3] << 32) | buf[2];
            uint64_t v = ((uint64_t)buf[5] << 32) | buf[4];
            if (pci_dma_write(PCI_DEVICE(s), pa, &v, 8) != MEMTX_OK) {
                s->status |= STATUS_BAD_PACKET;
                s->err = ERR_RING_READ;
                return 0;
            }
            *eop = true;
            n = 6;
        } else if (op == PM4_WRITE_DATA && count == 3) {
            /* dw1 = DST_SEL|ADDR_INCR, dw2 = addr lo, dw3 = addr hi, dw4 = data */
            uint64_t pa = ((uint64_t)buf[3] << 32) | buf[2];
            uint32_t v = buf[4];
            if ((buf[1] & 0xf) != 0) {
                return 0; /* only memory (DST_SEL=0) is modelled */
            }
            if (pci_dma_write(PCI_DEVICE(s), pa, &v, 4) != MEMTX_OK) {
                s->status |= STATUS_BAD_PACKET;
                s->err = ERR_RING_READ;
                return 0;
            }
            n = 4;
        } else {
            return 0;
        }
        break;
    }
    case PM4_EVENT_WRITE:
        /* End of pipe: raise the MSI-X vector. */
        *eop = true;
        n = count;
        break;
    case PM4_DISPATCH:
        /* Acknowledged, not computed: the stand-in runs no shader. */
        n = count;
        break;
    default:
        return 0;
    }

    if (1 + n > avail) {
        return 0;
    }
    return 1 + n;
}

static void amd_gfx_doorbell(AmdGfxStandinState *s)
{
    uint64_t ring_pa;
    uint32_t wptr, dwords, off = 0;
    uint32_t *ring;
    bool eop = false;

    if (!s->mqd_cp[MQD_W_ACTIVE - 128]) {
        s->status |= STATUS_DOORBELL_WITHOUT_QUEUE;
        s->err = ERR_NOT_ACTIVE;
        return;
    }

    ring_pa = ((uint64_t)s->mqd_cp[MQD_W_PQ_BASE_HI - 128] << 32) |
              ((uint64_t)s->mqd_cp[MQD_W_PQ_BASE_LO - 128] << 8);
    wptr = ((uint64_t)s->mqd_cp[MQD_W_PQ_WPTR_HI - 128] << 32) |
           s->mqd_cp[MQD_W_PQ_WPTR_LO - 128];
    dwords = wptr & 0xffffffffu;

    ring = g_malloc(RING_MAX_DWORDS * 4);
    if (!amd_gfx_ring_read(s, ring_pa, ring, dwords)) {
        s->status |= STATUS_RING_OVERRUN;
        s->err = ERR_RING_READ;
        g_free(ring);
        return;
    }

    while (off < dwords) {
        uint32_t used = amd_gfx_pm4(s, ring + off, dwords - off, &eop);
        if (used == 0) {
            s->status |= STATUS_BAD_PACKET;
            s->err = ERR_BAD_PACKET;
            break;
        }
        off += used;
        if (eop) {
            break;
        }
    }

    /* Report how far the CP got, then raise the interrupt on EOP. */
    amd_gfx_report_rptr(s, off);
    if (eop) {
        msix_notify(PCI_DEVICE(s), 0);
    }
    g_free(ring);
}

static void amd_gfx_bar_write(void *opaque, hwaddr addr, uint64_t val,
                              unsigned size)
{
    AmdGfxStandinState *s = opaque;

    switch (addr) {
    case BAR0_DOORBELL:
        amd_gfx_doorbell(s);
        break;
    case BAR0_STATUS:
    case BAR0_ERR:
    case BAR0_VERSION:
        /* read-only */
        break;
    default:
        if (addr <= BAR0_CP_MQD_LAST) {
            uint32_t word = amd_gfx_cp_word_addr(addr);
            if (word >= 128 && word < 184) {
                s->mqd_cp[word - 128] = (uint32_t)val;
            }
        } else if (addr >= BAR0_SH_BASE && addr <= BAR0_SH_LAST) {
            uint32_t k = (addr - BAR0_SH_BASE) >> 2;
            s->sh[k] = (uint32_t)val;
        }
        break;
    }
}

static const MemoryRegionOps amd_gfx_bar_ops = {
    .read = amd_gfx_bar_read,
    .write = amd_gfx_bar_write,
    .endianness = DEVICE_LITTLE_ENDIAN,
    .impl = {
        .min_access_size = 4,
        .max_access_size = 4,
    },
};

static void amd_gfx_realize(PCIDevice *pci_dev, Error **errp)
{
    AmdGfxStandinState *s = AMD_GFX_STANDIN(pci_dev);
    uint8_t *conf = pci_dev->config;

    conf[PCI_INTERRUPT_PIN] = 0;

    memory_region_init_io(&s->bar0, OBJECT(s), &amd_gfx_bar_ops, s,
                          "amd-gfx-standin-bar0", BAR0_SIZE);

    /* BAR0 + one MSI-X vector whose table lives in BAR0 itself. */
    pci_register_bar(pci_dev, 0, PCI_BASE_ADDRESS_SPACE_MEMORY, &s->bar0);
    if (msix_init(pci_dev, 1, &s->bar0, 0, BAR0_SIZE - 32, &s->bar0, 0,
                  BAR0_SIZE - 16, 0, errp) != 0) {
        return;
    }

    conf[PCI_CLASS_DEVICE] = PCI_CLASS_OTHERS & 0xff;
    conf[PCI_CLASS_DEVICE + 1] = (PCI_CLASS_OTHERS >> 8) & 0xff;
    pci_dev->cap_present |= QEMU_PCI_CAP_MSIX;
}

static void amd_gfx_class_init(ObjectClass *klass, const void *data)
{
    DeviceClass *dc = DEVICE_CLASS(klass);
    PCIDeviceClass *k = PCI_DEVICE_CLASS(klass);

    k->realize = amd_gfx_realize;
    k->vendor_id = AMD_GFX_STANDIN_VENDOR_ID;
    k->device_id = AMD_GFX_STANDIN_DEVICE_ID;
    k->class_id = PCI_CLASS_OTHERS;
    set_bit(DEVICE_CATEGORY_MISC, dc->categories);
    dc->desc = "AMD Raphael iGPU (GFX10.3) stand-in for AIOS GPU-7 tests";
}

static const TypeInfo amd_gfx_standin_info = {
    .name = TYPE_AMD_GFX_STANDIN,
    .parent = TYPE_PCI_DEVICE,
    .instance_size = sizeof(AmdGfxStandinState),
    .class_init = amd_gfx_class_init,
    .interfaces = (const InterfaceInfo[]) {
        { INTERFACE_PCIE_DEVICE },
        { INTERFACE_CONVENTIONAL_PCI_DEVICE },
        { },
    },
};

static void amd_gfx_register_types(void)
{
    type_register_static(&amd_gfx_standin_info);
}

type_init(amd_gfx_register_types)