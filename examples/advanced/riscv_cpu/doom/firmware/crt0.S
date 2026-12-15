    .section .text.init, "ax", @progbits
    .globl _start
    .type _start, @function
    .p2align 2
_start:
    /* Set up stack pointer near top of 32 MiB RAM (16-byte aligned) */
    li      sp, 0x01FFFFF0

    /* Clear .bss section (4-byte aligned by linker script) */
    la      t0, __bss_start
    la      t1, __bss_end
1:
    bgeu    t0, t1, 2f
    sw      zero, 0(t0)
    addi    t0, t0, 4
    j       1b
2:
    /* Call main(0, NULL) */
    li      a0, 0
    li      a1, 0
    call    main

    /* Halt via ecall if main ever returns */
.globl _halt
_halt:
    ecall
    j       _halt

    .size _start, . - _start
