/* MEOW OS x86-64 userspace. The loader needs the section and symbol tables.
 * Page-separate code, constants, and writable storage even for tiny programs. */
OUTPUT_FORMAT(elf64-x86-64)
ENTRY(_start)
PHDRS {
    code PT_LOAD FLAGS(5);
    ro   PT_LOAD FLAGS(4);
    rw   PT_LOAD FLAGS(6);
}
SECTIONS {
    . = 0x400000;
    .text : { KEEP(*(.text.entry)) *(.text .text.*) } :code
    . = ALIGN(4096);
    .rodata : { *(.rodata .rodata.*) } :ro
    . = ALIGN(4096);
    .data : { *(.data .data.*) } :rw
    .init_array ALIGN(8) : {
        __init_array_start = .;
        KEEP(*(SORT_BY_INIT_PRIORITY(.init_array.*)))
        KEEP(*(.init_array))
        __init_array_end = .;
    } :rw
    .fini_array ALIGN(8) : {
        __fini_array_start = .;
        KEEP(*(SORT_BY_INIT_PRIORITY(.fini_array.*)))
        KEEP(*(.fini_array))
        __fini_array_end = .;
    } :rw
    .bss (NOLOAD) : { *(.bss .bss.*) *(COMMON) } :rw
    .tdata : { KEEP(*(.tdata .tdata.*)) } :rw
    .tbss : { KEEP(*(.tbss .tbss.*)) } :rw
    ASSERT(SIZEOF(.tdata) == 0 && SIZEOF(.tbss) == 0, "native SDK does not support TLS")
    ASSERT(. <= 0x800000, "native image exceeds MEOW user window")
    /DISCARD/ : { *(.comment .note.GNU-stack .llvm_addrsig) }
}
