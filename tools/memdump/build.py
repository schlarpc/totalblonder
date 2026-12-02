#!/usr/bin/env python3
"""Build tools/memdump/memdump.S into a bFLT v4 (RAM-loaded, no relocations) and check it.
Usage: python3 -I build.py OUTFILE BASE LEN   (hex, multiples of 0x10000; needs
       work/tools-build/inst/bin/nios2-elf-{as,ld,objcopy,objdump})
Checks: the disassembly has only the expected mnemonics, and no load or store at all (the
kernel's write() does the reading)."""
import os, struct, subprocess, sys, tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
BIN = os.path.join(HERE, "..", "..", "work", "tools-build", "inst", "bin")
out, base, length = sys.argv[1], int(sys.argv[2], 16), int(sys.argv[3], 16)
assert base % 0x10000 == 0 and length % 0x10000 == 0 and 0 < length <= 0x400000
tmp = tempfile.mkdtemp()
run = lambda *a: subprocess.run(a, check=True, capture_output=True, text=True).stdout
run(f"{BIN}/nios2-elf-as", "--defsym", f"BASE_HI={base >> 16}", "--defsym", f"LEN_HI={length >> 16}",
    "-o", f"{tmp}/e.o", f"{HERE}/memdump.S")
run(f"{BIN}/nios2-elf-ld", "-Ttext=0", "-e", "_start", "-o", f"{tmp}/e.elf", f"{tmp}/e.o")
run(f"{BIN}/nios2-elf-objcopy", "-O", "binary", "-j", ".text", f"{tmp}/e.elf", f"{tmp}/e.bin")
text = open(f"{tmp}/e.bin", "rb").read()
assert len(text) % 4 == 0
data = bytes(16)                                   # dummy data segment, as stock binaries have one
ds = 0x40 + len(text)
de = ds + len(data)
hdr = struct.pack(">4s9I", b"bFLT", 4, 0x40, ds, de, de + 16, 0x4000, de, 0, 1) + bytes(24)
assert len(hdr) == 0x40
open(out, "wb").write(hdr + text + data)

dis = run(f"{BIN}/nios2-elf-objdump", "-d", f"{tmp}/e.elf")
print(dis)
allowed = {"nextpc", "addi", "movi", "movhi", "trap", "blt", "mov", "cmpne", "br"}
ncode = text.index(b"/tmp/mem.bin")
for line in dis.splitlines():
    p = line.split("\t")
    if len(p) >= 3 and p[0].strip().endswith(":") and int(p[0].strip()[:-1], 16) < ncode:
        assert p[2].split()[0] in allowed, line
print(f"OK: {out}: {len(hdr) + len(text) + 16} bytes; writes {length:#x} bytes from {base:#x} to /tmp/mem.bin")
