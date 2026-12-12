; GPU-8 spike: fp32 matmul kernel for AMD Raphael (gfx1036, GC 10.3.6).
; Written directly in LLVM IR so no C front end / clang is needed to produce
; the code object: the AMDGPU backend of llc does the whole device compile.
;
;   C[row][col] = sum_i A[row][i] * B[i][col]
;
; One work-item per output element, 16x16 workgroup, wave32-friendly row ids.
; Buffers are global (addrspace(1)); the kernel-arg ABI passes each pointer in
; a pair of SGPRs and the scalars in SGPRs, exactly what a gfx1036 code object
; expects.

target triple = "amdgcn-amd-amdhsa"

declare i32 @llvm.amdgcn.workgroup.id.x()
declare i32 @llvm.amdgcn.workgroup.id.y()
declare i32 @llvm.amdgcn.workitem.id.x()
declare i32 @llvm.amdgcn.workitem.id.y()

define amdgpu_kernel void @matmul_f32(
    float addrspace(1)* %a,
    float addrspace(1)* %b,
    float addrspace(1)* %c,
    i32 %m,
    i32 %n,
    i32 %k) {
entry:
  %wg.x = call i32 @llvm.amdgcn.workgroup.id.x()
  %wg.y = call i32 @llvm.amdgcn.workgroup.id.y()
  %wi.x = call i32 @llvm.amdgcn.workitem.id.x()
  %wi.y = call i32 @llvm.amdgcn.workitem.id.y()

  %col = mul i32 %wg.x, 16
  %col.1 = add i32 %col, %wi.x
  %row = mul i32 %wg.y, 16
  %row.1 = add i32 %row, %wi.y

  %row.ok = icmp ult i32 %row.1, %m
  %col.ok = icmp ult i32 %col.1, %n
  %ok = and i1 %row.ok, %col.ok
  br i1 %ok, label %body, label %done

body:
  br label %loop.head

loop.head:
  %i = phi i32 [ 0, %body ], [ %i.next, %loop.latch ]
  %acc = phi float [ 0.000000e+00, %body ], [ %acc.next, %loop.latch ]
  %go = icmp slt i32 %i, %k
  br i1 %go, label %loop.body, label %loop.store

loop.body:
  ; a[row * k + i]
  %a.row = mul i32 %row.1, %k
  %a.idx = add i32 %a.row, %i
  %a.ptr = getelementptr float, float addrspace(1)* %a, i32 %a.idx
  %a.val = load float, float addrspace(1)* %a.ptr, align 4
  ; b[i * n + col]
  %b.row = mul i32 %i, %n
  %b.idx = add i32 %b.row, %col.1
  %b.ptr = getelementptr float, float addrspace(1)* %b, i32 %b.idx
  %b.val = load float, float addrspace(1)* %b.ptr, align 4
  %prod = fmul float %a.val, %b.val
  %acc.next = fadd float %acc, %prod
  br label %loop.latch

loop.latch:
  %i.next = add i32 %i, 1
  br label %loop.head

loop.store:
  %c.idx = mul i32 %row.1, %n
  %c.idx.1 = add i32 %c.idx, %col.1
  %c.ptr = getelementptr float, float addrspace(1)* %c, i32 %c.idx.1
  store float %acc, float addrspace(1)* %c.ptr, align 4
  br label %done

done:
  ret void
}

!llvm.module.flags = !{!0}
!0 = !{i32 1, !"wchar_size", i32 4}