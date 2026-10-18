/* Kernel linker script: loaded at 1 MiB physical, mapped in the higher half. */

ENTRY(_start)

KERNEL_VBASE = 0xffffffff80000000;
PHYS_OFFSET = 1M;

SECTIONS
{
    . = KERNEL_VBASE + PHYS_OFFSET;

    __kernel_virt_base = .;
    __kernel_phys_base = PHYS_OFFSET;

    .text : ALIGN(4K)
    {
        *(.text .text.*)
    }

    .rodata : ALIGN(4K)
    {
        *(.rodata .rodata.*)
    }

    .data : ALIGN(4K)
    {
        *(.data .data.*)
    }

    .bss : ALIGN(4K)
    {
        *(.bss .bss.*)
        *(COMMON)
    }

    /* Section boundary symbols are assigned *outside* the output sections.
     * lld re-parses the script when `-T` is passed more than once (cargo
     * concatenates identical config files when a worktree is nested inside
     * another checkout); assignments inside an output section make that
     * re-parse produce a second, empty section and overlapping file offsets.
     * ADDR/SIZEOF keep the same values with an idempotent script. */
    __text_start = ADDR(.text);
    __text_end = ADDR(.text) + SIZEOF(.text);
    __rodata_start = ADDR(.rodata);
    __rodata_end = ADDR(.rodata) + SIZEOF(.rodata);
    __data_start = ADDR(.data);
    __data_end = ADDR(.data) + SIZEOF(.data);
    __bss_start = ADDR(.bss);
    __bss_end = ADDR(.bss) + SIZEOF(.bss);
    __kernel_end = ADDR(.bss) + SIZEOF(.bss);

    /DISCARD/ :
    {
        *(.eh_frame*)
        *(.note*)
        *(.comment*)
    }
}
