/* User-space image layout for the AIOS kernel ELF loader.
 *
 * The kernel loads PT_LOAD segments at their virtual addresses (here a small,
 * fixed, address-space-local base far above the kernel's own boot region),
 * zeroes .bss, applies .rela relocations (binding `aios_*` symbols to kernel
 * exports), and calls `_start(argc, argv)`. Nothing here touches firmware.
 */
ENTRY(_start)

SECTIONS
{
    . = 0x00400000;

    .text : {
        *(.text .text.*)
    }
    .rodata : {
        *(.rodata .rodata.*)
    }
    .data : {
        *(.data .data.*)
    }
    .bss : {
        *(.bss .bss.*)
        *(COMMON)
    }
    . = ALIGN(16);
    PROVIDE(_end = .);
}