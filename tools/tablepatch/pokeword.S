# pokeword: check, and if told to, replace one aligned 32-bit word of the EQAM-420B's RAM.
# For the program-table patch (docs/notes/corruption-48.md section 10): the box has no MMU, so
# a root process can read and write the text of the running mux_sync. apply.py fills in the
# parameter block below and uploads the file; nothing is built on or for a particular unit.
#
# What it does, in order:
#   1. every (address, value) pair of the parameter block must match RAM, else state C;
#   2. the word at the site must be OLD (state O) or NEW (state A), else state X;
#   3. only if the block says mode 1 AND the program was started with exactly one argument:
#      one `stw` of NEW to the site, then the kernel's own flush sequence for changed code
#      (flushda, flushi, flushp: vmlinux 0x4914-0x4958), then a read-back (state W, or F);
#   4. one line on standard output:
#        PKWD <state> <site word now> <aux> <probe word>...
#      aux is the index of the failed pair (state C, and the site-word field then holds what
#      was found there), or the site word before the write (state W), else 0.
# Exit status 0 for O, W and A, 1 for anything else.
# The single `stw` at `poke` is the only store outside this program's own stack. A single
# aligned word store cannot be seen half-done by another process on this one-CPU system.
# Syscalls as in the stock uClibc stubs: r2 = 0, r3 = number, args r4..r6, trap.
        .equ    NCHK, 20
        .equ    NPROBE, 24
        .text
        .global _start
_start:
        ldw     r23, 0(sp)              # argc
        nextpc  r16
1:      addi    r16, r16, params - 1b   # position-independent address of the parameters
        addi    sp, sp, -256            # the output line
        mov     r21, zero               # site word (or the word that failed a check)
        mov     r22, zero               # aux
        mov     r18, zero               # probes to print
        movi    r20, 'M'                # bad parameter block
        ldw     r2, 0(r16)
        movhi   r3, 0x504b              # 'PKWD'
        addi    r3, r3, 0x5744
        bne     r2, r3, report
        ldw     r2, 20(r16)             # number of check pairs
        movi    r3, NCHK
        bltu    r3, r2, report
        ldw     r3, 24(r16)             # number of probes
        movi    r4, NPROBE
        bltu    r4, r3, report
        mov     r18, r3

        movi    r20, 'C'                # the context checks
        addi    r4, r16, 28
check:  bgeu    r22, r2, checked
        ldw     r5, 0(r4)
        ldw     r6, 4(r4)
        ldw     r21, 0(r5)
        bne     r21, r6, report
        addi    r4, r4, 8
        addi    r22, r22, 1
        br      check
checked:
        mov     r22, zero
        ldw     r4, 8(r16)              # site
        ldw     r5, 12(r16)             # old word
        ldw     r6, 16(r16)             # new word
        ldw     r21, 0(r4)
        movi    r20, 'A'                # already the new word
        beq     r21, r6, report
        movi    r20, 'X'                # neither
        bne     r21, r5, report
        movi    r20, 'O'                # the old word; write only if asked twice
        ldw     r2, 4(r16)
        movi    r3, 1
        bne     r2, r3, report
        movi    r3, 2
        bne     r23, r3, report
        mov     r22, r21
poke:   stw     r6, 0(r4)               # the write
        flushda 0(r4)                   # data cache line to memory
        flushi  r4                      # drop the instruction cache line
        flushp
        ldw     r21, 0(r4)
        movi    r20, 'F'
        bne     r21, r6, report
        movi    r20, 'W'

report: mov     r17, sp                 # build the line
        movi    r2, 'P'
        stb     r2, 0(r17)
        movi    r2, 'K'
        stb     r2, 1(r17)
        movi    r2, 'W'
        stb     r2, 2(r17)
        movi    r2, 'D'
        stb     r2, 3(r17)
        movi    r2, ' '
        stb     r2, 4(r17)
        stb     r20, 5(r17)
        addi    r17, r17, 6
        mov     r4, r21
        nextpc  ra
        addi    ra, ra, 8
        br      puthex
        mov     r4, r22
        nextpc  ra
        addi    ra, ra, 8
        br      puthex
        addi    r19, r16, 28 + 8 * NCHK # probe addresses
probe:  beq     r18, zero, send
        ldw     r4, 0(r19)
        ldw     r4, 0(r4)
        nextpc  ra
        addi    ra, ra, 8
        br      puthex
        addi    r19, r19, 4
        addi    r18, r18, -1
        br      probe
send:   movi    r2, '\n'
        stb     r2, 0(r17)
        addi    r17, r17, 1
        movi    r4, 1
        mov     r5, sp
        sub     r6, r17, sp
        movi    r2, 0
        movi    r3, 4                   # write
        trap
        movi    r4, 0                   # exit status 0 for O, W, A
        movi    r2, 'O'
        beq     r20, r2, quit
        movi    r2, 'W'
        beq     r20, r2, quit
        movi    r2, 'A'
        beq     r20, r2, quit
        movi    r4, 1
quit:   movi    r2, 0
        movi    r3, 1                   # exit
        trap
        br      quit

puthex: movi    r2, ' '                 # a space and the 8 hex digits of r4
        stb     r2, 0(r17)
        addi    r17, r17, 1
        movi    r3, 8
1:      srli    r2, r4, 28
        slli    r4, r4, 4
        cmplti  r5, r2, 10
        addi    r2, r2, '0'
        bne     r5, zero, 2f
        addi    r2, r2, 'a' - '0' - 10
2:      stb     r2, 0(r17)
        addi    r17, r17, 1
        addi    r3, r3, -1
        bne     r3, zero, 1b
        ret

        .balign 4
params: .long   0x504b5744              # +0  magic
        .long   0                       # +4  mode: 0 = check only, 1 = may write
        .long   0                       # +8  site address
        .long   0                       # +12 old word
        .long   0                       # +16 new word
        .long   0                       # +20 number of check pairs, at most NCHK
        .long   0                       # +24 number of probes, at most NPROBE
        .fill   2 * NCHK, 4, 0          # +28 (address, expected word) pairs
        .fill   NPROBE, 4, 0            #     probe addresses
