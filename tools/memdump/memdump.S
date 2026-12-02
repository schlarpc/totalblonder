# memdump: bounded, read-only dump of a range of the EQAM-420B's RAM to /tmp/mem.bin.
# For mux_sync's table (defect D, docs/notes/corruption-48.md 2a): the box has no MMU, so the
# kernel writes the range straight from where it lies. BASE and LEN are set by build.py
# (movhi operands: both are multiples of 0x10000). No loads or stores of its own, no FPGA
# address, no data segment, no relocations.
# Exit status: 0 = all written, 1 = short write, 2 = open failed.
# Syscalls as in the stock uClibc stubs: r2 = 0, r3 = number, args r4..r6, trap, result in r2.
        .text
        .global _start
_start:
        nextpc  r4
1:      addi    r4, r4, path - 1b       # position-independent address of the file name
        movi    r5, 0x241               # O_WRONLY | O_CREAT | O_TRUNC
        movi    r6, 0x1a4               # 0644
        movi    r2, 0
        movi    r3, 5                   # open
        trap
        blt     r2, zero, 3f
        mov     r16, r2
        mov     r4, r16
        movhi   r5, BASE_HI             # the range
        movhi   r6, LEN_HI
        movi    r2, 0
        movi    r3, 4                   # write
        trap
        mov     r17, r2
        mov     r4, r16
        movi    r2, 0
        movi    r3, 6                   # close
        trap
        movhi   r6, LEN_HI
        cmpne   r4, r17, r6             # exit status 0 if the whole range was written
2:      movi    r2, 0
        movi    r3, 1                   # exit
        trap
        br      2b
3:      movi    r4, 2
        br      2b
path:   .asciz  "/tmp/mem.bin"
        .balign 4
