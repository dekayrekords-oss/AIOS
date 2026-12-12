/*
 * NAK build proof for GPU gate item 2 follow-up (card NAK-build).
 *
 * Builds the GPU-10 exit-test-shaped matmul kernel directly as NIR (no SPIR-V
 * toolchain on this host), runs it through the exact pipeline NVK uses
 * (nak_preprocess_nir -> nak_compile_shader) with a filled nv_device_info for
 * SM 8.6 / GA102 (RTX 3090), and reports the SASS binary size, GPR and spill
 * counts, and the QMD NAK packs for dispatch.
 *
 * Kernel: C[row, col] = sum_k A[row, k] * B[k, col], K fully unrolled (16),
 * 64x64 matrices, one thread per C element (local size 16x16). Global loads
 * with register addresses + immediate offsets (LDG form), FMA chain, STG.
 */

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "compiler/nir/nir.h"
#include "compiler/nir/nir_builder.h"
#include "compiler/shader_enums.h"
#include "nouveau/headers/nv_device_info.h"
#include "nouveau/compiler/nak.h"

#define K_UNROLL 16
#define N_DIM    64
#define SMEM_WG  32 /* local_size x */

/* nvk_nir_lower_descriptors.c:1148 feeds compute load_base_workgroup_id from
 * the driver's root-table constant (cs.base_group). This spike has no root
 * table, and a fresh dispatch has base_group = 0, so fold it to a zero
 * constant - the same value NVK's QMD would carry for the exit-test kernel.
 */
static bool
zero_base_workgroup_id(nir_builder *b, nir_intrinsic_instr *intrin, void *data)
{
   if (intrin->intrinsic != nir_intrinsic_load_base_workgroup_id)
      return false;
   b->cursor = nir_before_instr(&intrin->instr);
   nir_def_rewrite_uses(&intrin->def,
                        nir_imm_zero(b, intrin->def.num_components,
                                     intrin->def.bit_size));
   nir_instr_remove(&intrin->instr);
   return true;
}

/* In-tree, NVK (the Vulkan driver) defines these two tables and links them
 * against NAK (src/nouveau/vulkan/nvk_shader.c:43-58, using the NVK
 * root-descriptor layout). NAK's compiler reads them only when populating FS
 * sample/printf tables, which a compute kernel never uses; zeros keep the ABI
 * intact without replicating NVK's descriptor offsets. */
const struct nak_constant_offset_info nak_const_offsets_base = { 0 };
const struct nak_constant_offset_info nak_const_offsets_turing_graphics = { 0 };

static void
fill_ga102_info(struct nv_device_info *info)
{
   memset(info, 0, sizeof(*info));
   info->type = NV_DEVICE_TYPE_DIS;
   info->device_id = 0x2204;      /* verified: g_nv_name_released.h, "NVIDIA GeForce RTX 3090" */
   info->chipset = 0x160;         /* nouveau-style GA102 id; cosmetic only */
   snprintf(info->device_name, sizeof(info->device_name), "GA102");
   snprintf(info->chipset_name, sizeof(info->chipset_name), "GA102");
   info->pci.domain = 0;
   info->pci.bus = 1;
   info->pci.dev = 0;
   info->pci.func = 0;
   info->sm = 86;                 /* GA102 = SM 8.6 */
   info->gpc_count = 7;           /* GA102: 7 GPCs   */
   info->tpc_count = 84;          /* 84 SMs total   */
   info->mp_per_tpc = 1;
   info->max_warps_per_mp = 64;   /* Ampere: 64 warps/SM */
   info->max_blocks_per_mp = 32;  /* 2048 threads/SM */
   info->nc_atom_size_B = 4;
   info->cls_compute = 0xc6c0;    /* AMPERE_COMPUTE_A */
   info->vram_size_B = 24ULL << 30;
   info->max_smem_per_wg_kB = 100;
   /* GA102 shared-memory carveouts in KB, ascending, largest last (the QMD
    * emitter picks the smallest split that fits). GA102 = 100 KB/SM like
    * other consumer Ampere parts; multiples of 4 KB satisfy NAK's
    * gv100_smem_size_to_hw. Values approximate the kernel-reported table.
    */
   info->sm_smem_sizes_kB[0] = 16;
   info->sm_smem_sizes_kB[1] = 32;
   info->sm_smem_sizes_kB[2] = 64;
   info->sm_smem_sizes_kB[3] = 100;
   info->sm_smem_size_count = 4;
}

static nir_shader *
build_matmul_nir(const struct nak_compiler *nak)
{
   nir_builder b =
      nir_builder_init_simple_shader(MESA_SHADER_COMPUTE,
                                     nak_nir_options(nak),
                                     "matmul_64x64_k16");

   nir_shader *nir = b.shader;
   nir->info.workgroup_size[0] = 16;
   nir->info.workgroup_size[1] = 16;
   nir->info.workgroup_size[2] = 1;

   nir_def *gid = nir_load_global_invocation_id(&b, 32);
   nir_def *row = nir_channel(&b, gid, 0);
   nir_def *col = nir_channel(&b, gid, 1);

   nir_def *acc = nir_imm_float(&b, 0.0f);

   for (unsigned k = 0; k < K_UNROLL; k++) {
      /* a = A[row, k]:  byte offset (row * N_DIM + k) * 4 */
      nir_def *a_elem = nir_iadd(&b, nir_imul_imm(&b, row, N_DIM),
                                 nir_imm_int(&b, (int)k));
      nir_def *a = nir_load_global(&b, 1, 32,
                                   nir_u2u64(&b, nir_imul_imm(&b, a_elem, 4)),
                                   .align_mul = 4);

      /* bb = B[k, col]: byte offset (k * N_DIM + col) * 4 */
      nir_def *b_elem = nir_iadd(&b, nir_imm_int(&b, (int)(k * N_DIM)), col);
      nir_def *bb = nir_load_global(&b, 1, 32,
                                    nir_u2u64(&b, nir_imul_imm(&b, b_elem, 4)),
                                    .align_mul = 4);

      acc = nir_fadd(&b, acc, nir_fmul(&b, a, bb));
   }

   nir_def *c_elem = nir_iadd(&b, nir_imul_imm(&b, row, N_DIM), col);
   nir_def *c_off = nir_u2u64(&b, nir_imul_imm(&b, c_elem, 4));
   nir_store_global(&b, acc, c_off, .align_mul = 4);

   return nir;
}

static void
hexdump_word(const uint32_t *p, unsigned idx)
{
   if (idx % 8 == 0)
      printf("\n    ");
   printf("%08x ", *p);
}

int
main(void)
{
   struct nv_device_info info;
   fill_ga102_info(&info);

   struct nak_compiler *nak = nak_compiler_create(&info);
   if (!nak) {
      fprintf(stderr, "nak_compiler_create failed\n");
      return 1;
   }
   printf("== NAK host build proof ==\n");
   printf("device: %s (%s) device_id=0x%04x chipset=0x%04x sm=%u\n",
          info.device_name, info.chipset_name, info.device_id,
          info.chipset, info.sm);

   nir_shader *nir = build_matmul_nir(nak);

   nir_validate_shader(nir, "after construction");
   printf("NIR built: compute, local=(%u,%u,%u), K unrolled=%u\n",
          nir->info.workgroup_size[0], nir->info.workgroup_size[1],
          nir->info.workgroup_size[2], K_UNROLL);

   /* The NVK order (nvk_shader_lower -> nvk_preprocess_nir ->
    * nvk_compile_nir). This kernel is already in load_global form (no SPIR-V
    * vars on this host), so the explicit-io passes are no-ops, but they and
    * the io_lowered flag are what nak_postprocess_nir asserts on.
    */
   NIR_PASS(_, nir, nir_lower_explicit_io, nir_var_mem_global,
            nir_address_format_64bit_global);
   NIR_PASS(_, nir, nir_lower_explicit_io, nir_var_mem_ssbo,
            nir_address_format_64bit_global);
   NIR_PASS(_, nir, nir_lower_explicit_io, nir_var_mem_ubo,
            nir_address_format_64bit_global);
   nak_lower_nir_before_linking(nir, nak);
   nir->info.io_lowered = true;


   /* nvk_shader_lower runs the compute-sysval lowering with NVK's csv
    * options (nvk_shader.c:398); this spike mirrors it with zeroed options,
    * matching NAK's own nir_options defaults (has_cs_global_id = false), so
    * global_id becomes (workgroup_id + base_group) * workgroup_size +
    * local_id. The base_group term is then the NVK root-table constant the
    * pass above stands in for.
    */
   struct nir_lower_compute_system_values_options csv_opts;
   memset(&csv_opts, 0, sizeof(csv_opts));
   NIR_PASS(_, nir, nir_lower_compute_system_values, &csv_opts);
   nir_shader_intrinsics_pass(nir, zero_base_workgroup_id,
                              nir_metadata_none, NULL);

   nak_preprocess_nir(nir, nak);

   struct nak_shader_bin *bin =
      nak_compile_shader(nir, /* dump_asm */ true, nak,
                         /* robust2_modes */ 0,
                         /* fs_key */ NULL,
                         /* has_task_shader */ false);
   if (!bin) {
      fprintf(stderr, "nak_compile_shader failed\n");
      return 1;
   }

   printf("\n-- nak_shader_info --\n");
   printf("stage            = %s\n", _mesa_shader_stage_to_string(bin->info.stage));
   printf("sm               = %u\n", bin->info.sm);
   printf("code_size        = %u bytes\n", bin->code_size);
   printf("num_instrs       = %u\n", bin->info.num_instrs);
   printf("num_gprs         = %u\n", bin->info.num_gprs);
   printf("max_warps_per_sm = %u\n", bin->info.max_warps_per_sm);
   printf("num_control_barriers = %u\n", bin->info.num_control_barriers);
   printf("num_static_cycles   = %lu\n",
          (unsigned long)bin->info.num_static_cycles);
   printf("spills: to_mem=%u from_mem=%u to_reg=%u from_reg=%u\n",
          bin->info.num_spills_to_mem, bin->info.num_fills_from_mem,
          bin->info.num_spills_to_reg, bin->info.num_fills_from_reg);
   printf("slm_size         = %u bytes\n", bin->info.slm_size);
   printf("crs_size         = %u bytes\n", bin->info.crs_size);

   FILE *f = fopen("matmul_ga102.sass", "wb");
   if (f) {
      fwrite(bin->code, 1, bin->code_size, f);
      fclose(f);
      printf("\nwrote matmul_ga102.sass (%u bytes)\n", bin->code_size);
   }
   if (bin->asm_str && bin->asm_str[0]) {
      f = fopen("matmul_ga102.asm", "w");
      if (f) {
         fputs(bin->asm_str, f);
         fclose(f);
         printf("wrote matmul_ga102.asm (%zu bytes)\n", strlen(bin->asm_str));
      }
   }

   printf("\n-- first SASS words --");
   for (unsigned i = 0; i < bin->code_size / 4 && i < 32; i++)
      hexdump_word(((const uint32_t *)bin->code) + i, i);
   printf("\n");

   /* QMD: what NAK packs for the compute dispatch. */
   uint32_t qmd_size = nak_qmd_size_B(&info);
   struct nak_qmd_info qmd;
   memset(&qmd, 0, sizeof(qmd));
   qmd.addr = 0; /* placeholder device address */
   qmd.smem_size = bin->info.slm_size;
   qmd.global_size[0] = N_DIM;
   qmd.global_size[1] = N_DIM;
   qmd.global_size[2] = 1;
   qmd.num_cbufs = 0;
   qmd.dependence_counter = 0;
   qmd.hw_dependence_counter = 0;
   void *qmd_buf = calloc(1, qmd_size);
   nak_fill_qmd(&info, &bin->info, &qmd, qmd_buf, qmd_size);
   printf("\n-- QMD --\nsize = %u bytes (NAK_MAX_QMD_SIZE_B=%d)\nfirst words:",
          qmd_size, NAK_MAX_QMD_SIZE_B);
   for (unsigned i = 0; i < qmd_size / 4 && i < 8; i++)
      hexdump_word((const uint32_t *)qmd_buf + i, i);
   printf("\n");

   nak_shader_bin_destroy(bin);
   free(qmd_buf);
   return 0;
}