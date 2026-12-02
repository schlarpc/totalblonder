#!/usr/bin/env python3
"""The emulated evidence for the program-table patch (docs/notes/corruption-48.md section 10).

Usage: EQAM_WORK=.../work python3 -I tools/tablepatch/prove.py [--quick]
  full run   about 15 minutes: the unpatched binary to the pass count of the live unit's
             dump and a day beyond, the patched binary for the same 13,544 passes (5 days),
             the recovery from the emulated overrun, and the short cases.
  --quick    the same checks over a few hundred passes (under a minute); the live numbers
             of section 9 are then not reached and not checked.
Every check is an assert; the run prints the numbers the note quotes. It needs the firmware
files and, for the decode check, the nios2 binutils of work/tools-build.

What is real: the mux_sync binary, bit for bit, loaded and relocated as the kernel does, and
the pokeword binary. What is fake: the hardware and the kernel (muxsim.py and nios2emu.py
say how)."""
import os, struct, subprocess, sys, time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from nios2emu import mnemonic, OPS, OPX, bflt_image                       # noqa: E402
from muxsim import (Sim, clone, run_to, poke, io_digest, load_mux_sync, patched, work_dir,
                    LIVE_LINEUP, BARS, RECORD, TABLE_BYTES, OLD_WORD, NEW_WORD, SITE_IMAGE)  # noqa: E402

QUICK = "--quick" in sys.argv
T0 = time.time()
raw = load_mux_sync()
say = lambda s: print(f"[{time.time() - T0:6.0f}s] {s}", flush=True)

# ---- A. the decoder against objdump ------------------------------------------------------
objdump = os.path.join(work_dir(), "tools-build/inst/bin/nios2-elf-objdump")
if os.path.exists(objdump):
    import tempfile
    d = tempfile.mkdtemp()
    text = raw[0x40:struct.unpack_from(">I", raw, 12)[0]]
    open(f"{d}/t.bin", "wb").write(text)
    dis = subprocess.run([objdump, "-D", "-z", "-b", "binary", "-m", "nios2", f"{d}/t.bin"],
                         check=True, capture_output=True, text=True).stdout
    alias = {"nop": "add", "mov": "add", "movi": "addi", "movhi": "orhi", "movui": "ori"}
    n = same = other = 0
    for line in dis.splitlines():
        p = line.split("\t")
        if len(p) >= 3 and p[0].strip().endswith(":"):
            a = int(p[0].strip()[:-1], 16)
            w = struct.unpack_from("<I", text, a)[0]
            theirs = p[2].split()[0]
            theirs = alias.get(theirs, theirs)
            mine = mnemonic(w)
            n += 1
            if mine is None:
                assert theirs not in OPS.values() and theirs not in OPX.values(), (hex(a), theirs)
                other += 1
            else:
                assert mine == theirs, (hex(a), mine, theirs)
                same += 1
    assert n == len(text) // 4
    say(f"A. decode: {n} text words of mux_sync, {same} named as objdump names them, "
        f"{other} that neither decodes as an integer instruction")
else:
    say("A. decode check skipped: no objdump")

# ---- B. the loader and the line-up -------------------------------------------------------
img, h = bflt_image(raw, 0xEC0000)
assert struct.unpack_from("<I", img, 0x40 + 0x1494)[0] == OLD_WORD
assert struct.unpack_from("<I", patched(raw), 0x40 + 0x1494)[0] == NEW_WORD
assert [i for i, (a, b) in enumerate(zip(raw, patched(raw))) if a != b] == [0x14D4, 0x14D5, 0x14D6, 0x14D7]
# The line-up over time. Stream 1's two programs play from boot. Stream 9's history is
# not known; its counter in the live dump (0x817) is what the code gives if stream 9 began
# to play 971 passes before the dump (corruption-48 section 10), so that is what is run.
ONLY1 = {0: LIVE_LINEUP[0]}
N1 = 300 if QUICK else 10664              # passes at the live unit's first dump
N2 = 100 if QUICK else 2880               # a further day
NJOIN = N1 - (50 if QUICK else 971)       # stream 9 plays from the pass after this one
fresh = {}
for name, lineup in (("one", ONLY1), ("both", LIVE_LINEUP)):
    f = Sim(raw, lineup=lineup)
    fresh[name] = (f.run_pass()["es"], f.table_bytes(64))   # a new process's first pass
U = Sim(raw, lineup=ONLY1,
        preload=open(os.path.join(work_dir(), "firmware/epcs1/vmlinux.bin"), "rb").read())
kernel_bytes = bytes(U.m.ram[0x3E9CDC:0x3E9CEC])
r = U.run_pass()
maps = sorted((lo, hi) for lo, hi, _ in U.p.maps)
assert maps == [(0x3C0000, 0x3E5000), (0x5F5000, 0x5F6000), (0x624000, 0x627000), (0xEC0000, 0xF00000)]
assert U.m.rd32(0x3C0000) == 0x24204 and U._table() == 0x3C0004
assert r["es"] == [0x3C00D0, 0x3C00D8, 0x3C0154, 0x3C015C] == fresh["one"][0]
assert fresh["both"][0] == r["es"] + [0x3C4910, 0x3C4918] and U.table_bytes(64) == fresh["one"][1]
FIRST_ES, FRESH = fresh["one"]
t_start = U.k.now
say("B. loaded as on the live unit: the four mappings of /proc/44/maps, the size word "
    "0x24204 at 0x3c0000, records from 0x3c0004")

# a line-up with an assigned stream that does not play: mux_sync must say so in its log
L = Sim(raw, lineup={0: LIVE_LINEUP[0]})
L.hw.ee[0x880 + 8 * 0x20:0x880 + 8 * 0x20 + 6] = bytes((239, 1, 1, 9, 0x13, 0x88))
for _ in range(12):
    L.run_pass()
assert sorted({t for _, t in L.k.log}) == [
    "0,1,ERROR: Stream 8 from UDP://239.1.1.9:5000 is assigned but not streaming.",
    "0,2,ERROR: Expected 2 streams, but found 1 stream."], L.k.log
say(f"   log check: an assigned stream without input makes mux_sync log {L.k.log[0][1]!r} "
    f"and {L.k.log[-1][1]!r}")

# ---- C. unpatched, D. patched from the start, in step ------------------------------------
P = Sim(patched(raw), lineup=ONLY1)
udig, events = [io_digest(r["io"])], []
rp = P.run_pass()
assert io_digest(rp["io"]) == udig[0] and rp["es"] == FIRST_ES and not rp["wild"]
assert P.table_bytes(64) == FRESH
prev = {(0, 0): 2, (0, 1): 2, (8, 0): 0}
first_wild = None
R = None
for n in range(2, N1 + N2 + 1):
    if n == NJOIN + 1:                    # stream 9 begins to play, for both processes
        U.hw.set_lineup(LIVE_LINEUP)
        P.hw.set_lineup(LIVE_LINEUP)
        FIRST_ES, FRESH = fresh["both"]
    r = U.run_pass()
    udig.append(io_digest(r["io"]))
    assert len(r["es"]) == (4 if n <= NJOIN else 6)
    for key in prev:                      # each program: two entries, 16 bytes, per pass
        c = U.counter(*key)
        if c != prev[key] + (2 if key[0] == 0 or n > NJOIN else 0):
            events.append((n, key, prev[key], c))
        prev[key] = c
    assert U.counter(0, 0) == 2 * n       # program 1 of stream 1 is never disturbed
    if r["wild"] and first_wild is None:
        first_wild = (n, r["wild"][0][1], (U.k.now - t_start) / 3600)
        assert all(U.p.addr(0x10001628) <= pc <= U.p.addr(0x1000163C) for pc, _, _, _ in r["wild"])
    rp = P.run_pass()
    assert io_digest(rp["io"]) == udig[-1], f"hardware accesses differ in pass {n}"
    assert rp["es"] == FIRST_ES and not rp["wild"], f"patched pass {n}"
    assert P.table_bytes(64) == FRESH, f"patched table differs from a fresh one in pass {n}"
    if n == N1:
        hours = (U.k.now - t_start) / 3600
        say(f"C. unpatched, pass {n} ({hours:.1f} h of sleeps, {(U.k.now - t_start) / n:.2f} s "
            f"per pass): counters {U.counter(0, 0):#x} {U.counter(0, 1):#x}, next entries at "
            f"{U.front(0, 0):#x} {U.front(0, 1):#x}; stream 9 counter {U.counter(8, 0):#x}, "
            f"next entry at {U.front(8, 0):#x}")
        if not QUICK:                     # corruption-48 section 9, first dump
            assert (U.counter(0, 0), U.counter(0, 1)) == (0x5350, 0x5371)
            assert (U.front(0, 0), U.front(0, 1)) == (0x3E9B50, 0x3E9CDC)
            assert (U.counter(8, 0), U.front(8, 0)) == (0x817, 0x3C89C8)
            assert bytes(U.m.ram[0x3E9CDC:0x3E9CEC]) == kernel_bytes
            assert kernel_bytes[:8] == struct.pack("<II", 0xD62E6CE6, 0x171B01B7)
            pairs = [struct.unpack_from("<II", U.m.ram, a) for a in range(0x3E5000, 0x3E9B50, 8)]
            assert pairs.count((0x31, 2)) == pairs.count((0x34, 0x81)) == 1205 == len(pairs) // 2
            say("   as dumped from the live unit: 0x5350 and 0x5371, 0x3e9b50 and 0x3e9cdc; "
                "0x817 and 0x3c89c8; "
                "1,205 pairs each of (0x31,2) and (0x34,0x81) from 0x3e5000; the 16 bytes at "
                "0x3e9cdc still the kernel image's")
    if n == N1 + 1:
        if not QUICK:                     # second dump, one pass later
            assert (U.counter(0, 0), U.counter(0, 1)) == (0x5352, 0x5373)
            assert struct.unpack_from("<4I", U.m.ram, 0x3E9CDC) == (0x41, 2, 0x44, 0x81)
            say("   one pass later: 0x5352 and 0x5373, and (0x41,2),(0x44,0x81) at 0x3e9cdc")
        R = clone(U)                      # the recovery case starts here
        line = poke(R)
        assert line.state == "W" and R.site_word() == NEW_WORD
        over = [(a, c) for a, c in zip(range(len(line.probes)), line.probes) if c > 16]
        say(f"E. recovery: pokeword applied to the overrun process after pass {n}: state W; "
            f"{len(over)} probed counters above 16 before")
        rec_stale = R.table_bytes(64)[16 * RECORD:]
    if R is not None and n > N1 + 1:
        rr = R.run_pass()
        assert io_digest(rr["io"]) == udig[-1], f"recovery: hardware accesses differ in pass {n}"
        assert rr["es"] == FIRST_ES and not rr["wild"], f"recovery pass {n}: {rr['es']}"
        assert R.table_bytes(16) == FRESH[:16 * RECORD]
        assert R.table_bytes(64)[16 * RECORD:] == rec_stale      # records 17-64: untouched
    if n % 2000 == 0:
        say(f"   ... pass {n}")
n_block0 = (0x400000 - 0x3C00D0 + 15) // 16
n_block1 = (0x400000 - 0x3C0154 - 8 * 0x21 + 15) // 16
per = (U.k.now - t_start) / (N1 + N2)
say(f"C. unpatched: every pass adds 2 entries (16 bytes) per program. Counter jumps: "
    + "; ".join(f"pass {n} record {k[0]} slot {k[1]} {a:#x}->{b:#x}" for n, k, a, b in events))
if not QUICK:
    assert first_wild is not None
    say(f"   first entry outside the mapping in pass {first_wild[0]} at {first_wild[1]:#x} "
        f"({first_wild[2]:.1f} h); the fronts reach 0x400000, the end of the 256 KB block, in "
        f"pass {n_block1} (program 2) and {n_block0} (program 1), "
        f"{n_block1 * per / 3600:.1f} h and {n_block0 * per / 3600:.1f} h of sleeps")
say(f"D. patched from the start: {N1 + N2} passes ({(P.k.now - t_start) / 86400:.1f} days), "
    f"no store outside the process's mappings, entries always at "
    f"{', '.join(hex(a) for a in FIRST_ES)}, the table equal to a fresh process's after "
    f"every pass, hardware accesses equal to the unpatched run's in every pass")
say(f"E. recovery: {N2 - 1} passes after the patch: counters back to 2 in the first pass, "
    f"no store outside the mappings, records 1-16 equal to a fresh table, records 17-64 "
    f"left as they were, hardware accesses equal to the unpatched run's")
assert (R.counter(0, 0), R.counter(0, 1), R.counter(8, 0)) == (2, 2, 2)
FIRST_ES = fresh["both"][0]

# ---- F. the patch arriving at other moments, and the controls ----------------------------
base = Sim(raw)
for _ in range(20):
    base.run_pass()
for where, same_pass in ((SITE_IMAGE, True), (SITE_IMAGE + 4, False), (0x1000163C, False),
                         (0x1000C364, False)):
    s = clone(base)
    run_to(s, where)                       # mux_sync stopped inside a pass
    assert poke(s).state == "W"
    r1 = s.run_pass()                      # the rest of that pass
    r2 = s.run_pass()
    assert (r1["es"] == FIRST_ES) == same_pass, (hex(where), r1["es"])
    assert s.counter(0, 0) == 2 and r2["es"] == FIRST_ES and not r2["wild"]
    assert poke(s).state == "A"            # a second application does nothing
s = clone(base)                            # control: the patch without the cache flushes
s.run_pass()
line = poke(s, noflush=True)
assert line.state == "W" and s.m.rd32(s.site) == NEW_WORD
s.run_pass()
assert s.counter(0, 0) == 44               # still the old instruction: 22 passes of growth
s = clone(base)                            # revert
assert poke(s).state == "W" and poke(s, revert=True).state == "W" and s.site_word() == OLD_WORD
s.run_pass()
s.run_pass()
assert s.counter(0, 0) == 44
say("F. the write landing while mux_sync is at the patched instruction, just past it, in the "
    "middle of the walk and inside memset: correct from the next pass at the latest. Without "
    "the flushes the cache model keeps executing the old instruction (control). Revert works.")

# ---- G. SPTS mode (64 records) -----------------------------------------------------------
spts = {s: ((1, 0x30, 0x31, BARS),) for s in (0, 1, 31, 32, 62, 63)}
SU, SP = Sim(raw, lineup=spts, mpts=False), Sim(patched(raw), lineup=spts, mpts=False)
ru, rp = SU.run_pass(), SP.run_pass()
sfresh, sfirst = SU.table_bytes(64), ru["es"]
assert len(sfirst) == 12
swild = None
for n in range(2, (150 if QUICK else 600) + 1):
    ru, rp = SU.run_pass(), SP.run_pass()
    assert io_digest(ru["io"]) == io_digest(rp["io"]), f"SPTS pass {n}"
    assert rp["es"] == sfirst and not rp["wild"] and SP.table_bytes(64) == sfresh
    if ru["wild"] and swild is None:
        swild = (n, n * per / 3600)
assert QUICK or swild is not None
say(f"G. SPTS, streams 1, 2, 32, 33, 63, 64: unpatched leaves the mapping in pass "
    f"{swild and swild[0]} ({swild and round(swild[1], 2)} h); patched: {n} passes, table equal to a fresh one, no stray store, "
    f"hardware accesses equal")

# ---- H. what a restart of mux_sync sends that a running one does not ----------------------
A = Sim(raw)
first = A.run_pass()["io"]
steady = set()
for _ in range(60):
    steady.update((k, a, v) for k, a, v in A.run_pass()["io"])
only = sorted({(a, v) for k, a, v in first if k == "w" and ("w", a, v) not in steady})
say("H. hardware writes of a first pass that no later pass repeats: "
    + (", ".join(f"{a:#x}={v:#x}" for a, v in only) or "none"))
say("all checks passed")
