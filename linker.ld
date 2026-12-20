OUTPUT_FORMAT(elf64-x86-64)
ENTRY(_start)

PHDRS
{
    text   PT_LOAD FLAGS((1 << 0) | (1 << 2)) ;  /* R+X */
    rodata PT_LOAD FLAGS((1 << 2)) ;             /* R   */
    data   PT_LOAD FLAGS((1 << 1) | (1 << 2)) ;  /* R+W */
}

SECTIONS
{
    /* Higher-half kernel, as required by the Limine protocol. */
    . = 0xffffffff80000000;

    /* The VMM remaps these ranges with W^X permissions, so every range
       starts on its own page. */
    PROVIDE(__kernel_text_start = .);
    .text : {
        *(.text .text.*)
    } :text
    PROVIDE(__kernel_text_end = .);

    . = ALIGN(CONSTANT(MAXPAGESIZE));

    PROVIDE(__kernel_rodata_start = .);
    .rodata : {
        *(.rodata .rodata.*)

        /* Limine requests (read-only for the kernel, the bootloader fills
           in the responses before jumping here). */
        . = ALIGN(8);
        KEEP(*(.requests_start_marker))
        KEEP(*(.requests))
        . = ALIGN(8);
        KEEP(*(.requests_end_marker))
    } :rodata
    PROVIDE(__kernel_rodata_end = .);

    . = ALIGN(CONSTANT(MAXPAGESIZE));

    PROVIDE(__kernel_data_start = .);
    .data : {
        *(.data .data.*)
    } :data

    .bss : {
        *(COMMON)
        *(.bss .bss.*)
    } :data
    PROVIDE(__kernel_data_end = .);

    /DISCARD/ : {
        *(.eh_frame*)
        *(.note .note.*)
        *(.comment)
    }
}
