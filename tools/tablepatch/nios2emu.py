#!/usr/bin/env python3
"""A small Nios II (R1) user-mode emulator for the EQAM-420B's bFLT programs.

Purpose-built for docs/notes/corruption-48.md section 10 (the program-table patch): it runs the real
/bin/mux_sync, unmodified or patched, and the patch tool tools/tablepatch/pokeword.S, against
fake hardware. It is a library; prove.py, build.py and test_apply.py drive it.

What it models
  CPU      every R1 integer instruction (decode table checked against objdump by prove.py).
           No exceptions, no interrupts, no control registers: a program that needs one stops
           the run with EmuError.
  Caches   pessimistic: a decoded instruction stays cached until `flushi` names its 32-byte
           line, and a store into a text range stays in the data cache (not visible to
           instruction fetch) until `flushd`/`flushda` names its line. Real caches (8 KB each
           on this CPU, kernel 0x48a8) also evict by themselves; this model never does, so a
           code patch that works here does not depend on luck.
  Loader   Linux 2.6.26 fs/binfmt_flat.c for a RAM-loaded v4 bFLT: header and text at
           textpos, data at textpos + data_start + 4, relocations of the four Nios II kinds,
           stack and argv at the top of the block.
  Kernel   the system calls mux_sync makes, as stubs (class Kernel says what each does).
  Memory   one flat RAM array, as on the unit (no MMU): any process can write anywhere.
           Stores outside the storing process's own regions are counted in Process.wild.

Run with python3 -I. Nothing here talks to a device."""
import struct, sys

assert sys.byteorder == "little"
M32 = 0xFFFFFFFF
SIGN = 0x80000000


class EmuError(Exception):
    pass


class Stop(Exception):
    """Raised by a system call that hands control back to the caller (sleep, exit)."""
    def __init__(self, why, value=0):
        Exception.__init__(self, why, value)
        self.why, self.value = why, value


def s16(v):
    return v - 0x10000 if v & 0x8000 else v


def s32(v):
    return v - 0x100000000 if v & SIGN else v


# ---------------------------------------------------------------------------------------
# Decoding. OPS and OPX give the mnemonic of every R1 encoding; prove.py compares them with
# nios2-elf-objdump over the whole text of mux_sync.
OPS = {0x00: "call", 0x01: "jmpi", 0x03: "ldbu", 0x04: "addi", 0x05: "stb", 0x06: "br",
       0x07: "ldb", 0x08: "cmpgei", 0x0B: "ldhu", 0x0C: "andi", 0x0D: "sth", 0x0E: "bge",
       0x0F: "ldh", 0x10: "cmplti", 0x13: "initda", 0x14: "ori", 0x15: "stw", 0x16: "blt",
       0x17: "ldw", 0x18: "cmpnei", 0x1B: "flushda", 0x1C: "xori", 0x1E: "bne",
       0x20: "cmpeqi", 0x23: "ldbuio", 0x24: "muli", 0x25: "stbio", 0x26: "beq",
       0x27: "ldbio", 0x28: "cmpgeui", 0x2B: "ldhuio", 0x2C: "andhi", 0x2D: "sthio",
       0x2E: "bgeu", 0x2F: "ldhio", 0x30: "cmpltui", 0x33: "initd", 0x34: "orhi",
       0x35: "stwio", 0x36: "bltu", 0x37: "ldwio", 0x3B: "flushd", 0x3C: "xorhi"}
OPX = {0x01: "eret", 0x02: "roli", 0x03: "rol", 0x04: "flushp", 0x05: "ret", 0x06: "nor",
       0x07: "mulxuu", 0x08: "cmpge", 0x09: "bret", 0x0B: "ror", 0x0C: "flushi",
       0x0D: "jmp", 0x0E: "and", 0x10: "cmplt", 0x12: "slli", 0x13: "sll", 0x16: "or",
       0x17: "mulxsu", 0x18: "cmpne", 0x1A: "srli", 0x1B: "srl", 0x1C: "nextpc",
       0x1D: "callr", 0x1E: "xor", 0x1F: "mulxss", 0x20: "cmpeq", 0x24: "divu",
       0x25: "div", 0x26: "rdctl", 0x27: "mul", 0x28: "cmpgeu", 0x29: "initi",
       0x2D: "trap", 0x2E: "wrctl", 0x30: "cmpltu", 0x31: "add", 0x34: "break",
       0x36: "sync", 0x39: "sub", 0x3A: "srai", 0x3B: "sra"}


def mnemonic(w):
    op = w & 0x3F
    return OPX.get((w >> 11) & 0x3F) if op == 0x3A else OPS.get(op)


def enc_i(op, a, b, imm):
    return (a << 27) | (b << 22) | ((imm & 0xFFFF) << 6) | op


def enc_r(opx, a, b, c, imm5=0):
    return (a << 27) | (b << 22) | (c << 17) | (opx << 11) | (imm5 << 6) | 0x3A


class Machine:
    """RAM, the cache model and the fake hardware."""
    LINE = 32

    def __init__(self, hw=None, ram_size=0x1000000):
        self.size = ram_size
        self.ram = bytearray(ram_size)
        self.mw = memoryview(self.ram).cast("I")
        self.hw = hw
        self.cpus = []
        self.text = []          # (lo, hi): ranges whose stores stay in the data cache
        self.dirty = {}         # word address -> the word instruction fetch still sees
        self.flushes = []       # (mnemonic, address) of every flush executed

    def rd32(self, a):
        return struct.unpack_from("<I", self.ram, a)[0]

    def wr32(self, a, v):
        struct.pack_into("<I", self.ram, a, v & M32)

    def fetch(self, pc):
        """What instruction fetch reads: memory, without unflushed data-cache contents."""
        d = self.dirty.get(pc)
        return self.mw[pc >> 2] if d is None else d

    def note_text_store(self, addr):
        a = addr & ~3
        for lo, hi in self.text:
            if lo <= a < hi:
                self.dirty.setdefault(a, self.mw[a >> 2])
                return

    def flush_d(self, name, addr):
        self.flushes.append((name, addr))
        base = addr & ~(self.LINE - 1)
        for a in range(base, base + self.LINE, 4):
            self.dirty.pop(a, None)

    def flush_i(self, name, addr):
        self.flushes.append((name, addr))
        base = addr & ~(self.LINE - 1)
        for c in self.cpus:
            for a in range(base, base + self.LINE, 4):
                c.code.pop(a, None)


class Cpu:
    def __init__(self, machine, proc):
        self.m = machine
        self.proc = proc
        self.R = [0] * 33            # R[32] takes writes to r0
        self.pc = 0
        self.code = {}
        self.hooks = {}
        self.steps = 0
        machine.cpus.append(self)

    def hook(self, pc, fn):
        """Call fn(cpu) before each execution of the instruction at pc."""
        self.hooks[pc] = fn
        self.code.pop(pc, None)

    def run(self, max_steps=1 << 62):
        """Run until a Stop; returns it. EmuError if max_steps pass first."""
        code, dec, pc = self.code, self.decode, self.pc
        i = -1
        try:
            for i in range(max_steps):
                try:
                    f = code[pc]
                except KeyError:
                    f = dec(pc)
                pc = f()
        except Stop as s:
            self.steps += i + 1
            return s                      # the raiser has set self.pc
        except Exception:
            self.pc = pc
            self.steps += i + 1
            raise
        self.pc = pc
        self.steps += max_steps
        raise EmuError(f"step limit at pc {pc:#x}")

    # -- slow paths --------------------------------------------------------------------
    def _load(self, pc, addr, n):
        m = self.m
        if addr < m.size:
            if addr & (n - 1):
                raise EmuError(f"unaligned load {addr:#x} at pc {pc:#x}")
            return int.from_bytes(m.ram[addr:addr + n], "little")
        if m.hw is None:
            raise EmuError(f"load from {addr:#x} at pc {pc:#x}")
        return m.hw.read(addr, n, pc) & ((1 << (8 * n)) - 1)

    def _store(self, pc, addr, n, v):
        m = self.m
        if addr < m.size:
            if addr & (n - 1):
                raise EmuError(f"unaligned store {addr:#x} at pc {pc:#x}")
            p = self.proc
            for lo, hi in p.regions:
                if lo <= addr < hi:
                    break
            else:
                p.wild.append((pc, addr, n, v))
            if m.text:
                m.note_text_store(addr)
            m.ram[addr:addr + n] = v.to_bytes(n, "little")
            return
        if m.hw is None:
            raise EmuError(f"store to {addr:#x} at pc {pc:#x}")
        m.hw.write(addr, n, v, pc)

    # -- decode ------------------------------------------------------------------------
    def decode(self, pc):
        m = self.m
        if pc & 3 or pc >= m.size:
            raise EmuError(f"jump to {pc:#x}")
        f = self.make(pc, m.fetch(pc))
        h = self.hooks.get(pc)
        if h is not None:
            g, cpu = f, self

            def f():
                h(cpu)
                return g()
        self.code[pc] = f
        return f

    def make(self, pc, w):
        R, m = self.R, self.m
        ram, mw, size = m.ram, m.mw, m.size
        load, store = self._load, self._store
        flo, fhi = self.proc.fast            # the process's own data, bss and stack
        op, a, b = w & 0x3F, w >> 27, (w >> 22) & 31
        imm = (w >> 6) & 0xFFFF
        simm = s16(imm)
        npc = pc + 4
        d = b or 32

        if op == 0x3A:
            c = ((w >> 17) & 31) or 32
            opx, sh = (w >> 11) & 0x3F, (w >> 6) & 31
            if opx == 0x31:
                def f(): R[c] = (R[a] + R[b]) & M32; return npc
            elif opx == 0x39:
                def f(): R[c] = (R[a] - R[b]) & M32; return npc
            elif opx == 0x0E:
                def f(): R[c] = R[a] & R[b]; return npc
            elif opx == 0x16:
                def f(): R[c] = R[a] | R[b]; return npc
            elif opx == 0x1E:
                def f(): R[c] = R[a] ^ R[b]; return npc
            elif opx == 0x06:
                def f(): R[c] = (R[a] | R[b]) ^ M32; return npc
            elif opx == 0x27:
                def f(): R[c] = (R[a] * R[b]) & M32; return npc
            elif opx == 0x07:
                def f(): R[c] = (R[a] * R[b]) >> 32; return npc
            elif opx == 0x17:
                def f(): R[c] = ((s32(R[a]) * R[b]) >> 32) & M32; return npc
            elif opx == 0x1F:
                def f(): R[c] = ((s32(R[a]) * s32(R[b])) >> 32) & M32; return npc
            elif opx == 0x24:
                def f():
                    if R[b] == 0: raise EmuError(f"divu by zero at {pc:#x}")
                    R[c] = R[a] // R[b]; return npc
            elif opx == 0x25:
                def f():
                    x, y = s32(R[a]), s32(R[b])
                    if y == 0: raise EmuError(f"div by zero at {pc:#x}")
                    q = abs(x) // abs(y)
                    R[c] = (-q if (x < 0) != (y < 0) else q) & M32; return npc
            elif opx == 0x12:
                def f(): R[c] = (R[a] << sh) & M32; return npc
            elif opx == 0x13:
                def f(): R[c] = (R[a] << (R[b] & 31)) & M32; return npc
            elif opx == 0x1A:
                def f(): R[c] = R[a] >> sh; return npc
            elif opx == 0x1B:
                def f(): R[c] = R[a] >> (R[b] & 31); return npc
            elif opx == 0x3A:
                def f(): R[c] = (s32(R[a]) >> sh) & M32; return npc
            elif opx == 0x3B:
                def f(): R[c] = (s32(R[a]) >> (R[b] & 31)) & M32; return npc
            elif opx == 0x02:
                def f(): v = R[a]; R[c] = ((v << sh) | (v >> (32 - sh))) & M32 if sh else v; return npc
            elif opx == 0x03:
                def f():
                    v, n = R[a], R[b] & 31
                    R[c] = ((v << n) | (v >> (32 - n))) & M32 if n else v; return npc
            elif opx == 0x0B:
                def f():
                    v, n = R[a], R[b] & 31
                    R[c] = ((v >> n) | (v << (32 - n))) & M32 if n else v; return npc
            elif opx == 0x20:
                def f(): R[c] = 1 if R[a] == R[b] else 0; return npc
            elif opx == 0x18:
                def f(): R[c] = 1 if R[a] != R[b] else 0; return npc
            elif opx == 0x08:
                def f(): R[c] = 1 if (R[a] ^ SIGN) >= (R[b] ^ SIGN) else 0; return npc
            elif opx == 0x10:
                def f(): R[c] = 1 if (R[a] ^ SIGN) < (R[b] ^ SIGN) else 0; return npc
            elif opx == 0x28:
                def f(): R[c] = 1 if R[a] >= R[b] else 0; return npc
            elif opx == 0x30:
                def f(): R[c] = 1 if R[a] < R[b] else 0; return npc
            elif opx == 0x1C:
                def f(): R[c] = npc; return npc
            elif opx == 0x1D:
                def f(): t = R[a]; R[31] = npc; return t
            elif opx in (0x0D, 0x05):
                def f(): return R[a]
            elif opx == 0x2D:
                cpu, sysc = self, self.proc.syscall
                def f():
                    cpu.pc = npc              # where a Stop resumes
                    sysc(cpu)
                    return npc
            elif opx == 0x0C:
                def f(): m.flush_i("flushi", R[a]); return npc
            elif opx == 0x04:
                def f(): m.flushes.append(("flushp", 0)); return npc
            elif opx == 0x36:
                def f(): return npc
            else:
                def f(): raise EmuError(f"{OPX.get(opx, hex(opx))} at {pc:#x} is not modeled")
            return f

        if op == 0x04:
            def f(): R[d] = (R[a] + simm) & M32; return npc
        elif op == 0x0C:
            def f(): R[d] = R[a] & imm; return npc
        elif op == 0x14:
            def f(): R[d] = R[a] | imm; return npc
        elif op == 0x1C:
            def f(): R[d] = R[a] ^ imm; return npc
        elif op == 0x2C:
            hi = imm << 16
            def f(): R[d] = R[a] & hi; return npc
        elif op == 0x34:
            hi = imm << 16
            def f(): R[d] = R[a] | hi; return npc
        elif op == 0x3C:
            hi = imm << 16
            def f(): R[d] = R[a] ^ hi; return npc
        elif op == 0x24:
            def f(): R[d] = (R[a] * simm) & M32; return npc
        elif op == 0x08:
            k = (simm & M32) ^ SIGN
            def f(): R[d] = 1 if (R[a] ^ SIGN) >= k else 0; return npc
        elif op == 0x10:
            k = (simm & M32) ^ SIGN
            def f(): R[d] = 1 if (R[a] ^ SIGN) < k else 0; return npc
        elif op == 0x18:
            k = simm & M32
            def f(): R[d] = 1 if R[a] != k else 0; return npc
        elif op == 0x20:
            k = simm & M32
            def f(): R[d] = 1 if R[a] == k else 0; return npc
        elif op == 0x28:
            def f(): R[d] = 1 if R[a] >= imm else 0; return npc
        elif op == 0x30:
            def f(): R[d] = 1 if R[a] < imm else 0; return npc
        elif op == 0x06:
            t = (npc + simm) & M32
            def f(): return t
        elif op == 0x26:
            t = (npc + simm) & M32
            def f(): return t if R[a] == R[b] else npc
        elif op == 0x1E:
            t = (npc + simm) & M32
            def f(): return t if R[a] != R[b] else npc
        elif op == 0x0E:
            t = (npc + simm) & M32
            def f(): return t if (R[a] ^ SIGN) >= (R[b] ^ SIGN) else npc
        elif op == 0x16:
            t = (npc + simm) & M32
            def f(): return t if (R[a] ^ SIGN) < (R[b] ^ SIGN) else npc
        elif op == 0x2E:
            t = (npc + simm) & M32
            def f(): return t if R[a] >= R[b] else npc
        elif op == 0x36:
            t = (npc + simm) & M32
            def f(): return t if R[a] < R[b] else npc
        elif op == 0x00:
            t = (pc & 0xF0000000) | ((w >> 6) << 2)
            def f(): R[31] = npc; return t
        elif op == 0x01:
            t = (pc & 0xF0000000) | ((w >> 6) << 2)
            def f(): return t
        elif op in (0x17, 0x37):
            def f():
                addr = (R[a] + simm) & M32
                if addr < size and not addr & 3: R[d] = mw[addr >> 2]
                else: R[d] = load(pc, addr, 4)
                return npc
        elif op in (0x03, 0x23):
            def f():
                addr = (R[a] + simm) & M32
                R[d] = ram[addr] if addr < size else load(pc, addr, 1)
                return npc
        elif op in (0x07, 0x27):
            def f():
                addr = (R[a] + simm) & M32
                v = ram[addr] if addr < size else load(pc, addr, 1)
                R[d] = v | 0xFFFFFF00 if v & 0x80 else v
                return npc
        elif op in (0x0B, 0x2B):
            def f(): R[d] = load(pc, (R[a] + simm) & M32, 2); return npc
        elif op in (0x0F, 0x2F):
            def f():
                v = load(pc, (R[a] + simm) & M32, 2)
                R[d] = v | 0xFFFF0000 if v & 0x8000 else v
                return npc
        elif op in (0x15, 0x35):
            def f():
                addr = (R[a] + simm) & M32
                if flo <= addr < fhi and not addr & 3: mw[addr >> 2] = R[b]
                else: store(pc, addr, 4, R[b])
                return npc
        elif op in (0x05, 0x25):
            def f():
                addr = (R[a] + simm) & M32
                if flo <= addr < fhi: ram[addr] = R[b] & 0xFF
                else: store(pc, addr, 1, R[b] & 0xFF)
                return npc
        elif op in (0x0D, 0x2D):
            def f(): store(pc, (R[a] + simm) & M32, 2, R[b] & 0xFFFF); return npc
        elif op in (0x3B, 0x1B):
            name = OPS[op]
            def f(): m.flush_d(name, (R[a] + simm) & M32); return npc
        else:
            def f(): raise EmuError(f"{OPS.get(op, hex(op))} at {pc:#x} is not modeled")
        return f


# ---------------------------------------------------------------------------------------
HDR = struct.Struct(">4s9I")


def bflt_header(raw):
    magic, rev, entry, data_start, data_end, bss_end, stack, reloc_start, nreloc, flags = \
        HDR.unpack_from(raw, 0)
    if magic != b"bFLT" or rev != 4 or flags != 1:
        raise EmuError("not an uncompressed RAM-loaded bFLT v4")
    return dict(entry=entry, data_start=data_start, data_end=data_end, bss_end=bss_end,
                stack=stack, reloc_start=reloc_start, nreloc=nreloc)


def bflt_image(raw, textpos):
    """The bytes binfmt_flat leaves at textpos for this file: (image, layout).
    image[0:data_start] is the file's header and text with text relocations applied;
    the data segment follows 4 bytes later (MAX_SHARED_LIBS = 1 word)."""
    h = bflt_header(raw)
    ds, de = h["data_start"], h["data_end"]
    datapos = textpos + ds + 4
    img = bytearray(ds + 4 + (de - ds))
    img[:ds] = raw[:ds]
    img[ds + 4:] = raw[ds:de]
    text_len = ds - 0x40

    def calc(r):                       # fs/binfmt_flat.c calc_reloc()
        if r > h["bss_end"] - 0x40 + h["stack"]:
            raise EmuError(f"reloc outside program: {r:#x}")
        return textpos + 0x40 + r if r < text_len else datapos + (r - text_len)

    for i in range(h["nreloc"]):
        rel = struct.unpack_from(">I", raw, h["reloc_start"] + 4 * i)[0]
        typ, off = rel >> 28, rel & 0x0FFFFFFF
        o = calc(off) - textpos
        if typ == 0:
            v = struct.unpack_from("<I", img, o)[0]
            if v:
                struct.pack_into("<I", img, o, calc(v))
        elif typ in (1, 2):
            i1, i2 = struct.unpack_from("<II", img, o)
            hi, lo = (i1 >> 6) & 0xFFFF, (i2 >> 6) & 0xFFFF
            v = ((hi << 16) | lo) if typ == 1 else ((hi << 16) + s16(lo)) & M32
            if v:
                v = calc(v)
                lo = v & 0xFFFF
                hi = (v >> 16) & 0xFFFF
                if typ == 2:
                    hi = (hi + ((v >> 15) & 1)) & 0xFFFF
                struct.pack_into("<II", img, o, (i1 & ~(0xFFFF << 6)) | (hi << 6),
                                 (i2 & ~(0xFFFF << 6)) | (lo << 6))
        elif typ == 4:
            i1 = struct.unpack_from("<I", img, o)[0]
            v = (i1 >> 6) << 2
            if v:
                struct.pack_into("<I", img, o, (((calc(v) >> 2) << 6) & M32) | (i1 & 0x3F))
        else:
            raise EmuError(f"reloc type {typ}")
    h.update(textpos=textpos, datapos=datapos, text_end=textpos + ds,
             bss_end_addr=datapos + (h["bss_end"] - ds))
    return bytes(img), h


def pow2_block(n):
    """What kmalloc (SLAB, size-N caches) gives a nommu mmap of n bytes."""
    b = 4096
    while b < n:
        b <<= 1
    return b


class Kernel:
    """The uClinux side: mmap, time, System V IPC stubs, files.
    mmap    anonymous only; addresses come from `mmap_at` in order (to mirror a real
            /proc/pid/maps), then from a bump pointer. Memory is zeroed for the requested
            length only, as mm/nommu.c does; the rest of the power-of-two block keeps what
            it held.
    ipc     semget/semop/semctl succeed at once; msgget succeeds; msgsnd records the text
            (this is how mux_sync logs) in `log`.
    time    a virtual clock that only nanosleep advances.
    files   open() of a path in `files` reads it; other paths give ENOENT. Writes to
            fd 1 and 2 are collected in `out`."""

    def __init__(self, machine, mmap_at=(), bump=0x700000):
        self.m = machine
        self.mmap_at = list(mmap_at)
        self.bump = bump
        self.now = 1000000.0
        self.log = []
        self.out = bytearray()
        self.files = {}
        self.fds = {}
        self.calls = {}

    def alloc(self, length):
        block = pow2_block(length)
        if self.mmap_at:
            addr = self.mmap_at.pop(0)
        else:
            addr = (self.bump + block - 1) & ~(block - 1)
            self.bump = addr + block
        return addr, block

    def cstr(self, a):
        ram = self.m.ram
        return bytes(ram[a:ram.index(0, a)])

    def syscall(self, cpu, proc):
        R, m = cpu.R, self.m
        if R[2] != 0:
            raise EmuError(f"trap with r2={R[2]} at {cpu.pc - 4:#x}")
        n, a0, a1, a2, a3, a4, a5 = R[3], R[4], R[5], R[6], R[7], R[8], R[9]
        self.calls[n] = self.calls.get(n, 0) + 1
        r = 0
        if n == 1:                                      # exit
            proc.exit_status = a0
            raise Stop("exit", a0)
        elif n == 4:                                    # write
            if a0 in (1, 2):
                self.out += m.ram[a1:a1 + a2]
                r = a2
            elif a0 in self.fds:
                self.fds[a0][1].extend(m.ram[a1:a1 + a2])
                r = a2
            else:
                r = -9
        elif n == 3:                                    # read
            if a0 in self.fds:
                name, buf, pos = self.fds[a0]
                chunk = bytes(buf[pos:pos + a2])
                m.ram[a1:a1 + len(chunk)] = chunk
                self.fds[a0][2] = pos + len(chunk)
                r = len(chunk)
            else:
                r = -9
        elif n == 5:                                    # open
            name = self.cstr(a0).decode("latin-1")
            if name in self.files or a1 & 0x40:
                fd = 3 + len(self.fds)
                buf = self.files.setdefault(name, bytearray())
                if a1 & 0x200:
                    del buf[:]
                self.fds[fd] = [name, buf, 0]
                r = fd
            else:
                r = -2
        elif n == 6:                                    # close
            self.fds.pop(a0, None)
        elif n == 13:                                   # time
            r = int(self.now)
            if a0:
                m.wr32(a0, r)
        elif n == 20:                                   # getpid
            r = proc.pid
        elif n == 54:                                   # ioctl: no terminal
            r = -25
        elif n == 78:                                   # gettimeofday
            if a0:
                m.wr32(a0, int(self.now))
                m.wr32(a0 + 4, int((self.now % 1) * 1e6))
        elif n == 90:                                   # old mmap(struct *)
            addr, length, prot, flags, fd, off = struct.unpack_from("<6I", m.ram, a0)
            if not flags & 0x20:
                raise EmuError("file mmap")
            base, block = self.alloc(length)
            vlen = (length + 4095) & ~4095
            m.ram[base:base + length] = bytes(length)
            proc.maps.append([base, base + vlen, block])
            proc.regions.append((base, base + vlen))
            r = base
        elif n == 91:                                   # munmap
            for i, (lo, hi, block) in enumerate(proc.maps):
                if lo == a0:
                    del proc.maps[i]
                    proc.regions.remove((lo, hi))
                    break
            else:
                r = -22
        elif n == 117:                                  # ipc(call, first, second, third, ptr)
            call = a0 & 0xFFFF
            if call == 2:                               # semget
                r = 1
            elif call in (1, 3):                        # semop, semctl
                r = 0
            elif call == 13:                            # msgget
                r = 2
            elif call == 11:                            # msgsnd(first=id, second=size, ptr)
                self.log.append((self.now, bytes(m.ram[a4 + 4:a4 + 4 + a2]).split(b"\0")[0]
                                 .decode("latin-1")))
            else:
                raise EmuError(f"ipc call {call} at {cpu.pc - 4:#x}")
        elif n == 162:                                  # nanosleep
            sec, nsec = m.rd32(a0), m.rd32(a0 + 4)
            t = sec + nsec / 1e9
            self.now += t
            if a1:
                m.wr32(a1, 0); m.wr32(a1 + 4, 0)
            R[2] = 0
            raise Stop("sleep", t)
        elif n in (174, 175):                           # rt_sigaction, rt_sigprocmask
            if a2:
                m.ram[a2:a2 + (20 if n == 174 else 8)] = bytes(20 if n == 174 else 8)
        else:
            raise EmuError(f"system call {n} at {cpu.pc - 4:#x} is not modeled "
                           f"(args {a0:#x} {a1:#x} {a2:#x})")
        R[2] = r & M32


class Process:
    """One bFLT program loaded into the machine's RAM."""

    def __init__(self, machine, kernel, raw, textpos, argv=("prog",), pid=44, block=None):
        self.m, self.k, self.pid = machine, kernel, pid
        img, h = bflt_image(raw, textpos)
        self.h = h
        extra = max(h["bss_end"] - h["data_end"] + h["stack"], 4 * h["nreloc"])
        need = h["data_start"] + (h["data_end"] - h["data_start"]) + extra + 4
        self.block = block or pow2_block(need)      # binfmt_flat mremaps to the whole block
        end = textpos + self.block
        if end > machine.size:
            raise EmuError("program does not fit")
        machine.ram[textpos:textpos + need] = bytes(need)
        machine.ram[textpos:textpos + len(img)] = img
        self.textpos, self.end = textpos, end
        self.text = (textpos + 0x40, h["text_end"])
        self.fast = (h["datapos"], end)
        self.regions = [(h["datapos"], end)]
        self.maps = [[textpos, end, self.block]]
        self.wild = []
        self.exit_status = None
        self.cpu = Cpu(machine, self)
        # fs/binfmt_flat.c create_flat_tables(): strings, envp, argv, then envp, argv, argc
        sp = end - 4
        ptrs = []
        for s in reversed(argv):
            b = s.encode() + b"\0"
            sp -= len(b)
            machine.ram[sp:sp + len(b)] = b
            ptrs.insert(0, sp)
        sp &= ~3
        sp -= 4; machine.wr32(sp, 0); envp = sp
        sp -= 4; machine.wr32(sp, 0)
        for p in reversed(ptrs):
            sp -= 4; machine.wr32(sp, p)
        argvp = sp
        for v in (envp, argvp, len(argv)):
            sp -= 4; machine.wr32(sp, v)
        self.cpu.R[27] = sp
        self.cpu.pc = textpos + h["entry"]

    def addr(self, image_addr):
        """Run-time address of a text address given as in tools/bflt.py (base 0x10000000)."""
        return self.textpos + 0x40 + (image_addr - 0x10000000)

    def syscall(self, cpu):
        self.k.syscall(cpu, self)

    def run(self, max_steps=1 << 62):
        return self.cpu.run(max_steps)
