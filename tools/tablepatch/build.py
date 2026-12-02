#!/usr/bin/env python3
"""Build tools/tablepatch/pokeword.S into a bFLT v4 (RAM-loaded, no relocations) and check it.
Usage: python3 -I build.py [--write]
       (needs work/tools-build/inst/bin/nios2-elf-{as,ld,objcopy,objdump}; EQAM_WORK names
       the work/ directory if it is not at the repository root)
Without --write the build must be byte-identical to the committed pokeword.bflt
(crates/tb-eqam/src/table_patch/pokeword.bflt), the one file that apply.py uploads and the
server embeds; the crate's tests hold its size and SHA-256, which this script prints. Checks:
  * the disassembly has only the expected mnemonics; exactly one `stw`, followed at once by
    flushda, flushi and flushp on the same register; every `stb` goes through r17 (the line
    buffer on the stack); no call;
  * in the emulator (nios2emu.py), against a fake victim, each state gives the right line
    and exit status, the write happens only in mode 1 with one argument, the only RAM the
    tool changes outside its own block is that word, and every instruction of the tool
    except the three named at the end ran in at least one of the cases."""
import os, struct, subprocess, sys, tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import apply as drv                                            # noqa: E402
from nios2emu import Machine, Kernel, Process                  # noqa: E402

WORK = os.environ.get("EQAM_WORK") or os.path.join(HERE, "..", "..", "work")
BIN = os.path.join(WORK, "tools-build", "inst", "bin")
OUT = drv.TOOL_FILE
tmp = tempfile.mkdtemp()
run = lambda *a: subprocess.run(a, check=True, capture_output=True, text=True).stdout
run(f"{BIN}/nios2-elf-as", "-o", f"{tmp}/e.o", f"{HERE}/pokeword.S")
run(f"{BIN}/nios2-elf-ld", "-Ttext=0", "-e", "_start", "-o", f"{tmp}/e.elf", f"{tmp}/e.o")
run(f"{BIN}/nios2-elf-objcopy", "-O", "binary", "-j", ".text", f"{tmp}/e.elf", f"{tmp}/e.bin")
text = open(f"{tmp}/e.bin", "rb").read()
assert len(text) % 4 == 0
ds = 0x40 + len(text)
de = ds + 16                                       # dummy data segment, as stock binaries have one
hdr = struct.pack(">4s9I", b"bFLT", 4, 0x40, ds, de, de + 16, 0x4000, de, 0, 1) + bytes(24)
tool = hdr + text + bytes(16)

dis = run(f"{BIN}/nios2-elf-objdump", "-d", f"{tmp}/e.elf")
print(dis)
ncode = text.index(struct.pack("<I", drv.MAGIC))
assert text.count(struct.pack("<I", drv.MAGIC)) == 1 and 0x40 + ncode == drv.params_offset(tool)
assert len(text) == ncode + 4 * (7 + 2 * drv.NCHK + drv.NPROBE)
allowed = {"ldw", "nextpc", "addi", "mov", "movi", "movhi", "bne", "bltu", "bgeu", "beq", "br",
           "stw", "flushda", "flushi", "flushp", "stb", "sub", "trap", "srli", "slli",
           "cmplti", "ret"}
ins = []
for line in dis.splitlines():
    p = line.split("\t")
    if len(p) >= 3 and p[0].strip().endswith(":") and int(p[0].strip()[:-1], 16) < ncode:
        ins.append((int(p[0].strip()[:-1], 16), p[2].split()[0], p[3].strip() if len(p) > 3 else ""))
assert len(ins) == ncode // 4
for a, mn, ops in ins:
    assert mn in allowed, (hex(a), mn)
    if mn == "stb":
        assert ops.endswith("(r17)"), (hex(a), ops)
names = [mn for _, mn, _ in ins]
i = names.index("stw")
assert names.count("stw") == 1 and ins[i][2] == "r6,0(r4)"
assert [(mn, ops) for _, mn, ops in ins[i + 1:i + 4]] == \
    [("flushda", "0(r4)"), ("flushi", "r4"), ("flushp", "")]
assert names.count("flushda") == names.count("flushi") == names.count("flushp") == 1
POKE = ins[i][0]

# ---- the tool in the emulator, against a fake victim -------------------------------------
VICTIM, TOOLPOS = 0x300000, 0x500000
OLD, NEW = 0x100C90BA, 0x11824224
GOOD = [0x11111111, 0x22222222, OLD, 0x44444444, 0x55555555]
SITE = VICTIM + 8
T = "/tmp/pokeword"
covered = set()


def case(mode, argv, victim_words, nprobe=3, magic_ok=True, nchk=None, flush=True):
    m = Machine()
    m.text.append((VICTIM, VICTIM + 64))
    for j, w in enumerate(victim_words):
        m.wr32(VICTIM + 4 * j, w)
    checks = [(VICTIM + 4 * j, GOOD[j]) for j in (0, 1, 3, 4)]
    probes = [VICTIM + 4 * (j % 5) for j in range(nprobe)]
    t = bytearray(drv.fill(tool, mode, SITE, OLD, NEW, checks, probes))
    if not magic_ok:
        t[drv.params_offset(tool)] ^= 1
    if nchk is not None:
        struct.pack_into("<I", t, drv.params_offset(tool) + 20, nchk)
    if not flush:                                   # negative control: the flushes as nops
        for k in (1, 2, 3):
            struct.pack_into("<I", t, 0x40 + POKE + 4 * k, 0x0001883A)
    k = Kernel(m)
    p = Process(m, k, bytes(t), TOOLPOS, argv=argv, pid=300)
    before = bytes(m.ram[:TOOLPOS])
    s = p.run(100000)
    assert s.why == "exit", s
    covered.update(a - TOOLPOS - 0x40 for a in p.cpu.code)
    changed = [a for a in range(0, TOOLPOS, 4) if m.ram[a:a + 4] != before[a:a + 4]]
    line = bytes(k.out).decode()
    return dict(line=line, status=s.value, wild=p.wild, changed=changed, flushes=m.flushes,
                m=m, parsed=drv.parse_line(line))


r = case(0, (T,), GOOD)                              # dry run: old word present
assert r["line"] == "PKWD O 100c90ba 00000000 11111111 22222222 100c90ba\n" and r["status"] == 0
assert not r["wild"] and not r["changed"] and not r["flushes"]
r = case(0, (T, "w"), GOOD)                          # mode 0 never writes, whatever the arguments
assert r["parsed"].state == "O" and not r["wild"] and not r["changed"]
r = case(1, (T,), GOOD)                              # mode 1 without the argument does not write
assert r["parsed"].state == "O" and not r["wild"] and not r["changed"]
r = case(1, (T, "w", "x"), GOOD)                     # nor with two
assert r["parsed"].state == "O" and not r["wild"] and not r["changed"]
r = case(1, (T, "w"), GOOD)                          # the write
assert r["line"] == "PKWD W 11824224 100c90ba 11111111 22222222 11824224\n" and r["status"] == 0
assert r["wild"] == [(TOOLPOS + 0x40 + POKE, SITE, 4, NEW)] and r["changed"] == [SITE]
assert r["flushes"] == [("flushda", SITE), ("flushi", SITE), ("flushp", 0)]
assert not r["m"].dirty                              # the store reached memory
r = case(1, (T, "w"), GOOD, flush=False)             # negative control for the cache model
assert r["m"].dirty == {SITE: OLD} and r["m"].fetch(SITE) == OLD
done = GOOD[:2] + [NEW] + GOOD[3:]
for mode, argv in ((0, (T,)), (1, (T, "w"))):        # already applied: nothing to do
    r = case(mode, argv, done)
    assert r["line"].startswith("PKWD A 11824224 00000000 ") and r["status"] == 0
    assert not r["wild"] and not r["changed"]
r = case(1, (T, "w"), GOOD[:2] + [0xDEADBEEF] + GOOD[3:])     # some other word at the site
assert r["line"].startswith("PKWD X deadbeef 00000000 ") and r["status"] == 1
assert not r["wild"] and not r["changed"]
for j, idx in ((0, 0), (1, 1), (3, 2), (4, 3)):      # each context check, alone
    bad = list(GOOD)
    bad[j] ^= 0x40
    r = case(1, (T, "w"), bad)
    assert r["line"].startswith(f"PKWD C {bad[j]:08x} {idx:08x} ") and r["status"] == 1
    assert not r["wild"] and not r["changed"]
r = case(1, (T, "w"), GOOD, magic_ok=False)          # damaged parameter block
assert r["line"] == "PKWD M 00000000 00000000\n" and r["status"] == 1 and not r["changed"]
r = case(1, (T, "w"), GOOD, nchk=drv.NCHK + 1)
assert r["line"] == "PKWD M 00000000 00000000\n" and not r["changed"]
r = case(1, (T, "w"), GOOD, nprobe=drv.NPROBE)       # the longest line fits the buffer
assert r["parsed"].state == "W" and len(r["parsed"].probes) == drv.NPROBE and len(r["line"]) < 256
# The read-back failure (state F) cannot happen on RAM: its `movi`, and the endless
# `br quit` after exit, are the code the cases do not reach.
unreached = [(hex(a), mn) for a, mn, _ in ins if a not in covered]
assert len(unreached) <= 3, unreached

if "--write" in sys.argv:
    open(OUT, "wb").write(tool)
else:
    assert open(OUT, "rb").read() == tool, "pokeword.bflt is stale: run build.py --write"
import hashlib                                                 # noqa: E402
print(f"OK: pokeword.bflt {len(tool)} bytes, {len(ins)} instructions, parameters at file offset "
      f"{0x40 + ncode:#x}, SHA-256 {hashlib.sha256(tool).hexdigest()}; not reached in emulation: "
      f"{unreached}")
