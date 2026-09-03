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
        __text_start = .;
        *(.text .text.*)
        __text_end = .;
    }

    .rodata : ALIGN(4K)
    {
        __rodata_start = .;
        *(.rodata .rodata.*)
        __rodata_end = .;
    }

    .data : ALIGN(4K)
    {
        __data_start = .;
        *(.data .data.*)
        __data_end = .;
    }

    .bss : ALIGN(4K)
    {
        __bss_start = .;
        *(.bss .bss.*)
        *(COMMON)
        __bss_end = .;
    }

    __kernel_end = .;

    /DISCARD/ :
    {
        *(.eh_frame*)
        *(.note*)
        *(.comment*)
    }
}
