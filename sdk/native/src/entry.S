/* Ring 3 arrives with argc/argv in RDI/RSI. There is no caller return
 * address. Establish the System V pre-call alignment even at a raw entry. */
.section .text.entry,"ax",@progbits
.globl _start
.type _start,@function
_start:
    cld
    xorl %ebp, %ebp
    andq $-16, %rsp
    call meow_start
    ud2
.size _start, .-_start

/* SysV (number, a0, a1, a2) -> MEOW (rax, rdi, rsi, rdx).
 * Match user/userlib exactly, including the live stack in r9. */
.text
.globl meow_raw3
.hidden meow_raw3
.type meow_raw3,@function
meow_raw3:
    movq %rdi, %rax
    movq %rsi, %rdi
    movq %rdx, %rsi
    movq %rcx, %rdx
    xorl %r10d, %r10d
    xorl %r8d, %r8d
    movq %rsp, %r9
    syscall
    ret
.size meow_raw3, .-meow_raw3
.section .note.GNU-stack,"",@progbits
